use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use pluginchamber_inspector_protocol::{
    LintConfig, LintReport, Selector, UiNode, UiTreeSnapshot, lint_snapshot,
};
use serde::{Deserialize, Serialize};

use crate::audio::{AudioEngine, AudioStats, InputSignalSpec, WavDumpInfo, analyze_audio};
use crate::backend::{
    ChildDetachTimeout, DispatchedLoopEvent, DisplayDriver, PluginBackend, PluginLoader,
};
use crate::error::HostError;
use crate::inspector::InspectorServer;
use crate::scenario::{Scenario, ScenarioReport, ScenarioStep, StepOutcome};
use crate::types::{
    CursorInfo, GuiSize, KeyModifier, LoopCommand, MouseButton, NoteExprKind, ParamInfo,
    ParamListPage, ParamReadout, ParamValue, PluginDescriptor, Region,
};
use crate::visual::{ImageBuffer, PixelDiffResult, ScreenshotStore, pixel_diff};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadedInstanceInfo {
    pub instance_id: String,
    pub descriptor: PluginDescriptor,
    pub param_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScreenshotInfo {
    pub screenshot_id: String,
    pub width: u32,
    pub height: u32,
    pub is_uniform_color: bool,
    pub saved_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiDumpPage {
    pub plugin_id: String,
    pub parent_window_id: u32,
    pub scale_factor: f64,
    pub window_size_physical: [u32; 2],
    pub window_size_logical: [f32; 2],
    pub nodes: Vec<UiNode>,
    pub total_count: usize,
    pub offset: usize,
    pub limit: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiClickResult {
    pub selector: String,
    pub node_id: String,
    pub role: String,
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiDragResult {
    pub from_selector: String,
    pub to_selector: String,
    pub from_node_id: String,
    pub to_node_id: String,
    pub from_xy: [i32; 2],
    pub to_xy: [i32; 2],
}

struct PluginInstanceEntry {
    backend: Box<dyn PluginBackend>,
    audio: AudioEngine,
    gui_open: bool,
    gui_size: Option<GuiSize>,
    parent_window_id: Option<u32>,
    saved_states: HashMap<String, Vec<u8>>,
}

impl PluginInstanceEntry {
    fn resolve_param_plain(&mut self, param_id: &str, value: ParamValue) -> Result<f64, HostError> {
        self.backend.param_to_plain(param_id, value)
    }

    fn compute_normalized(&mut self, param_id: &str, plain: f64) -> f64 {
        self.backend
            .param_to_normalized(param_id, plain)
            .unwrap_or_else(|_| plain.clamp(0.0, 1.0))
    }
}

/// Central session coordinator managing one or more loaded plugin instances,
/// deterministic audio/MIDI/automation streams, virtual X11 display windows,
/// screenshots, and scenario recording/playback.
pub struct Session {
    loader: Box<dyn PluginLoader>,
    display: Option<Box<dyn DisplayDriver>>,
    instances: HashMap<String, PluginInstanceEntry>,
    default_instance: Option<String>,
    next_instance_num: u64,
    screenshots: ScreenshotStore,
    recorded_steps: Vec<ScenarioStep>,
    recording: bool,
    teardown_warnings: Vec<ChildDetachTimeout>,
    inspector: Option<InspectorServer>,
}

impl Session {
    pub fn new(loader: Box<dyn PluginLoader>, display: Option<Box<dyn DisplayDriver>>) -> Self {
        Self::with_inspector(loader, display, InspectorServer::bind_unique().ok())
    }

    pub fn with_inspector(
        loader: Box<dyn PluginLoader>,
        display: Option<Box<dyn DisplayDriver>>,
        inspector: Option<InspectorServer>,
    ) -> Self {
        Self {
            loader,
            display,
            instances: HashMap::new(),
            default_instance: None,
            next_instance_num: 0,
            screenshots: ScreenshotStore::default(),
            recorded_steps: Vec::new(),
            recording: true,
            teardown_warnings: Vec::new(),
            inspector,
        }
    }

    pub fn inspector_socket_path(&self) -> Option<&Path> {
        self.inspector.as_ref().map(|s| s.socket_path())
    }

    pub fn set_recording(&mut self, enabled: bool) {
        self.recording = enabled;
    }

    fn record(&mut self, step: ScenarioStep) {
        if self.recording {
            self.recorded_steps.push(step);
        }
    }

    pub fn resolve_instance_id(&self, instance_id: Option<&str>) -> Result<String, HostError> {
        if let Some(id) = instance_id {
            if self.instances.contains_key(id) {
                return Ok(id.to_string());
            }
            return Err(HostError::InstanceNotFound(id.to_string()));
        }
        if let Some(def) = &self.default_instance
            && self.instances.contains_key(def)
        {
            return Ok(def.clone());
        }
        if let Some(first) = self.instances.keys().next() {
            return Ok(first.clone());
        }
        Err(HostError::InstanceNotFound(
            "no plugin instance loaded".into(),
        ))
    }

    pub fn list_instances(&self) -> Vec<LoadedInstanceInfo> {
        self.instances
            .iter()
            .map(|(id, entry)| LoadedInstanceInfo {
                instance_id: id.clone(),
                descriptor: entry.backend.descriptor(),
                param_count: entry.backend.list_params().len(),
            })
            .collect()
    }

    pub fn load_plugin(
        &mut self,
        path: &Path,
        instance_id: Option<String>,
        plugin_id: Option<String>,
    ) -> Result<LoadedInstanceInfo, HostError> {
        let id = match instance_id {
            Some(id) => {
                if self.instances.contains_key(&id) {
                    return Err(HostError::InvalidArgument(format!(
                        "instance_id '{id}' already exists"
                    )));
                }
                id
            }
            None => {
                self.next_instance_num += 1;
                format!("inst_{}", self.next_instance_num)
            }
        };

        let mut backend = self.loader.load(path, plugin_id.as_deref())?;
        let audio_config = backend.preferred_audio_config();
        backend.activate(audio_config)?;
        let descriptor = backend.descriptor();
        let param_count = backend.list_params().len();

        self.instances.insert(
            id.clone(),
            PluginInstanceEntry {
                backend,
                audio: AudioEngine::new(audio_config),
                gui_open: false,
                gui_size: None,
                parent_window_id: None,
                saved_states: HashMap::new(),
            },
        );
        self.default_instance = Some(id.clone());

        self.record(ScenarioStep::LoadPlugin {
            path: path.display().to_string(),
            instance_id: Some(id.clone()),
            plugin_id,
        });

        Ok(LoadedInstanceInfo {
            instance_id: id,
            descriptor,
            param_count,
        })
    }

    pub fn unload_plugin(&mut self, instance_id: Option<&str>) -> Result<String, HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let teardown = self.teardown_gui(&id);
        if let Some(mut entry) = self.instances.remove(&id)
            && entry.backend.is_active()
        {
            let _ = entry.backend.deactivate();
        }
        if self.default_instance.as_deref() == Some(id.as_str()) {
            self.default_instance = self.instances.keys().next().cloned();
        }
        teardown?;
        self.record(ScenarioStep::UnloadPlugin {
            instance_id: Some(id.clone()),
        });
        Ok(id)
    }

    pub fn list_params(
        &self,
        instance_id: Option<&str>,
        filter: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<ParamListPage, HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let entry = self
            .instances
            .get(&id)
            .ok_or(HostError::InstanceNotFound(id))?;
        let mut params = entry.backend.list_params();
        if let Some(f) = filter {
            let needle = f.to_ascii_lowercase();
            params.retain(|p| {
                p.id.to_ascii_lowercase().contains(&needle)
                    || p.name.to_ascii_lowercase().contains(&needle)
                    || p.module.to_ascii_lowercase().contains(&needle)
            });
        }
        let total_count = params.len();
        let page: Vec<ParamInfo> = if limit == 0 {
            params.into_iter().skip(offset).collect()
        } else {
            params.into_iter().skip(offset).take(limit).collect()
        };
        let truncated = offset.saturating_add(page.len()) < total_count;
        Ok(ParamListPage {
            params: page,
            total_count,
            offset,
            limit,
            truncated,
        })
    }

    pub fn get_param(
        &mut self,
        instance_id: Option<&str>,
        param_id: &str,
    ) -> Result<ParamReadout, HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let entry = self
            .instances
            .get_mut(&id)
            .ok_or(HostError::InstanceNotFound(id))?;
        let plain = entry.backend.get_param_value(param_id)?;
        let normalized = entry.compute_normalized(param_id, plain);
        let formatted = entry
            .backend
            .format_param_value(param_id, plain)
            .unwrap_or_else(|_| format!("{plain:.4}"));
        Ok(ParamReadout {
            param_id: param_id.to_string(),
            plain,
            normalized,
            formatted,
        })
    }

    pub fn set_param(
        &mut self,
        instance_id: Option<&str>,
        param_id: &str,
        value: ParamValue,
    ) -> Result<ParamReadout, HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let readout = {
            let entry = self
                .instances
                .get_mut(&id)
                .ok_or_else(|| HostError::InstanceNotFound(id.clone()))?;
            let plain_target = entry.resolve_param_plain(param_id, value)?;
            entry.backend.set_param_value(param_id, plain_target)?;
            entry
                .audio
                .queue_param_automate(param_id.to_string(), plain_target, 0.0);
            let actual = entry
                .backend
                .get_param_value(param_id)
                .unwrap_or(plain_target);
            let normalized = entry.compute_normalized(param_id, actual);
            let formatted = entry
                .backend
                .format_param_value(param_id, actual)
                .unwrap_or_else(|_| format!("{actual:.4}"));
            ParamReadout {
                param_id: param_id.to_string(),
                plain: actual,
                normalized,
                formatted,
            }
        };
        self.sync_backend_loop_commands(&id)?;
        let (rec_val, rec_norm) = match value {
            ParamValue::Plain(v) => (Some(v), None),
            ParamValue::Normalized(n) => (None, Some(n)),
        };
        self.record(ScenarioStep::SetParam {
            instance_id: Some(id),
            param_id: param_id.to_string(),
            value: rec_val,
            normalized: rec_norm,
        });
        Ok(readout)
    }

    pub fn automate_ramp(
        &mut self,
        instance_id: Option<&str>,
        param_id: &str,
        from: ParamValue,
        to: ParamValue,
        duration_ms: f64,
    ) -> Result<(), HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let (from_plain, to_plain) = {
            let entry = self
                .instances
                .get_mut(&id)
                .ok_or_else(|| HostError::InstanceNotFound(id.clone()))?;
            let f = entry.resolve_param_plain(param_id, from)?;
            let t = entry.resolve_param_plain(param_id, to)?;
            entry
                .audio
                .queue_param_ramp(param_id.to_string(), f, t, duration_ms);
            (f, t)
        };
        let (rec_from, rec_to, is_norm) = match (from, to) {
            (ParamValue::Normalized(f), ParamValue::Normalized(t)) => (f, t, true),
            _ => (from_plain, to_plain, false),
        };
        self.record(ScenarioStep::AutomateRamp {
            instance_id: Some(id),
            param_id: param_id.to_string(),
            from: rec_from,
            to: rec_to,
            normalized: is_norm,
            duration_ms,
        });
        Ok(())
    }

    pub fn set_input_signal(
        &mut self,
        instance_id: Option<&str>,
        spec: InputSignalSpec,
    ) -> Result<(), HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let entry = self
            .instances
            .get_mut(&id)
            .ok_or_else(|| HostError::InstanceNotFound(id.clone()))?;
        entry.audio.set_input_signal(spec.clone())?;
        self.record(ScenarioStep::SetInputSignal {
            instance_id: Some(id),
            signal: spec,
        });
        Ok(())
    }

    pub fn save_state(
        &mut self,
        instance_id: Option<&str>,
        slot: Option<String>,
    ) -> Result<(String, usize), HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let slot_name = slot.unwrap_or_else(|| "default".to_string());
        let len = {
            let entry = self
                .instances
                .get_mut(&id)
                .ok_or_else(|| HostError::InstanceNotFound(id.clone()))?;
            let bytes = entry.backend.save_state()?;
            let len = bytes.len();
            entry.saved_states.insert(slot_name.clone(), bytes);
            len
        };
        self.record(ScenarioStep::SaveState {
            instance_id: Some(id),
            slot: slot_name.clone(),
        });
        Ok((slot_name, len))
    }

    pub fn load_state(
        &mut self,
        instance_id: Option<&str>,
        slot: Option<&str>,
    ) -> Result<usize, HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let slot_name = slot.unwrap_or("default").to_string();
        let len = {
            let entry = self
                .instances
                .get_mut(&id)
                .ok_or_else(|| HostError::InstanceNotFound(id.clone()))?;
            let bytes = entry
                .saved_states
                .get(&slot_name)
                .ok_or_else(|| {
                    HostError::StateError(format!("no saved state in slot '{slot_name}'"))
                })?
                .clone();
            let len = bytes.len();
            entry.backend.load_state(&bytes)?;
            len
        };
        self.sync_backend_loop_commands(&id)?;
        self.record(ScenarioStep::LoadState {
            instance_id: Some(id),
            slot: slot_name,
        });
        Ok(len)
    }

    pub fn send_note(
        &mut self,
        instance_id: Option<&str>,
        channel: u8,
        note: u8,
        velocity: f32,
        duration_ms: Option<f64>,
        note_id: Option<i32>,
    ) -> Result<(), HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let entry = self
            .instances
            .get_mut(&id)
            .ok_or_else(|| HostError::InstanceNotFound(id.clone()))?;
        entry
            .audio
            .queue_note(channel, note, velocity, duration_ms, note_id);
        self.record(ScenarioStep::SendNote {
            instance_id: Some(id),
            channel,
            note,
            velocity,
            duration_ms,
            note_id,
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn send_mpe_note(
        &mut self,
        instance_id: Option<&str>,
        channel: u8,
        note: u8,
        velocity: f32,
        bend_st: f32,
        bend_range_st: f32,
        slide: f32,
        pressure: f32,
        duration_ms: Option<f64>,
        note_id: Option<i32>,
    ) -> Result<(), HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let entry = self
            .instances
            .get_mut(&id)
            .ok_or_else(|| HostError::InstanceNotFound(id.clone()))?;
        entry.audio.queue_mpe_note(
            channel,
            note,
            velocity,
            bend_st,
            bend_range_st,
            slide,
            pressure,
            duration_ms,
            note_id,
        );
        self.record(ScenarioStep::SendMpeNote {
            instance_id: Some(id),
            channel,
            note,
            velocity,
            bend_st,
            bend_range_st,
            slide,
            pressure,
            duration_ms,
            note_id,
        });
        Ok(())
    }

    pub fn send_note_expression(
        &mut self,
        instance_id: Option<&str>,
        channel: u8,
        note: u8,
        note_id: Option<i32>,
        kind: NoteExprKind,
        value: f64,
    ) -> Result<(), HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let entry = self
            .instances
            .get_mut(&id)
            .ok_or_else(|| HostError::InstanceNotFound(id.clone()))?;
        entry
            .audio
            .queue_note_expression(channel, note, note_id, kind, value, 0.0);
        self.record(ScenarioStep::SendNoteExpression {
            instance_id: Some(id),
            channel,
            note,
            note_id,
            kind,
            value,
        });
        Ok(())
    }

    pub fn advance_audio(
        &mut self,
        instance_id: Option<&str>,
        ms: f64,
        tempo_bpm: Option<f64>,
        playing: Option<bool>,
    ) -> Result<AudioStats, HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let stats = {
            let entry = self
                .instances
                .get_mut(&id)
                .ok_or_else(|| HostError::InstanceNotFound(id.clone()))?;
            entry
                .audio
                .advance(entry.backend.as_mut(), ms, tempo_bpm, playing)?
        };
        self.sync_backend_loop_commands(&id)?;
        self.record(ScenarioStep::AdvanceAudio {
            instance_id: Some(id),
            ms,
            tempo_bpm,
            playing,
        });
        Ok(stats)
    }

    /// Interleaved audio + GUI stepping: alternates `1000 / fps` ms audio slices
    /// with GUI event/timer pumps and optional wall-clock pacing so render threads
    /// (such as `nih_plug_vizia` / `baseview` at 60 Hz) can consume scope/meter
    /// ringbuffers and run timers smoothly.
    pub fn step(
        &mut self,
        instance_id: Option<&str>,
        ms: f64,
        fps: Option<f64>,
        realtime_pacing: Option<bool>,
        tempo_bpm: Option<f64>,
        playing: Option<bool>,
    ) -> Result<AudioStats, HostError> {
        if ms < 0.0 {
            return Err(HostError::InvalidArgument("ms must be non-negative".into()));
        }
        let id = self.resolve_instance_id(instance_id)?;
        let fps_val = fps.unwrap_or(60.0).clamp(1.0, 240.0);
        let pace = realtime_pacing.unwrap_or(true);
        let slice_ms = 1000.0 / fps_val;
        let sample_rate = self
            .instances
            .get(&id)
            .ok_or_else(|| HostError::InstanceNotFound(id.clone()))?
            .audio
            .config()
            .sample_rate;

        let mut combined: Vec<Vec<f32>> = Vec::new();
        let mut remaining_ms = ms;

        while remaining_ms > 1e-6 {
            let slice_start = Instant::now();
            let chunk_ms = remaining_ms.min(slice_ms);

            {
                let entry = self
                    .instances
                    .get_mut(&id)
                    .ok_or_else(|| HostError::InstanceNotFound(id.clone()))?;
                entry.audio.advance_into(
                    entry.backend.as_mut(),
                    chunk_ms,
                    tempo_bpm,
                    playing,
                    Some(&mut combined),
                )?;
            }
            self.sync_backend_loop_commands(&id)?;

            let target = Duration::from_secs_f64(chunk_ms / 1000.0);
            let pump_ms = if pace {
                target.saturating_sub(slice_start.elapsed()).as_millis() as u64
            } else {
                0
            };

            if self.display.is_some() {
                self.pump_frames_internal(1, pump_ms)?;
            } else if pace && pump_ms > 0 {
                std::thread::sleep(Duration::from_millis(pump_ms));
            }

            // If calloop woke early during real-time pacing, sleep out the remainder
            // of the frame slice so baseview's own 60 Hz XCB thread can draw.
            if pace {
                let elapsed = slice_start.elapsed();
                if elapsed < target {
                    std::thread::sleep(target - elapsed);
                }
            }

            remaining_ms -= chunk_ms;
        }

        self.record(ScenarioStep::Step {
            instance_id: Some(id),
            ms,
            fps,
            realtime_pacing,
            tempo_bpm,
            playing,
        });

        Ok(analyze_audio(&combined, sample_rate))
    }

    pub fn audio_stats(&self, instance_id: Option<&str>) -> Result<AudioStats, HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let entry = self
            .instances
            .get(&id)
            .ok_or(HostError::InstanceNotFound(id))?;
        Ok(entry.audio.stats())
    }

    pub fn dump_wav(
        &mut self,
        instance_id: Option<&str>,
        path: &Path,
    ) -> Result<WavDumpInfo, HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let info = {
            let entry = self
                .instances
                .get(&id)
                .ok_or_else(|| HostError::InstanceNotFound(id.clone()))?;
            entry.audio.dump_wav(path)?
        };
        self.record(ScenarioStep::DumpWav {
            instance_id: Some(id),
            path: path.display().to_string(),
        });
        Ok(info)
    }

    pub fn open_gui(
        &mut self,
        instance_id: Option<&str>,
        scale: f64,
    ) -> Result<GuiSize, HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let title = {
            let entry = self
                .instances
                .get(&id)
                .ok_or_else(|| HostError::InstanceNotFound(id.clone()))?;
            if entry.gui_open {
                return Ok(entry.gui_size.unwrap_or(GuiSize {
                    width: 800,
                    height: 600,
                }));
            }
            format!("pluginchamber — {} ({id})", entry.backend.descriptor().name)
        };

        let parent = {
            let display = self.display.as_mut().ok_or_else(|| {
                HostError::GuiError(
                    "no X11 display driver configured (set DISPLAY or run inside Xvfb)".into(),
                )
            })?;
            display.create_window(&id, &title, 800, 600)?
        };

        let parent_win_id = parent.window_id;
        let size = {
            let entry = self
                .instances
                .get_mut(&id)
                .ok_or_else(|| HostError::InstanceNotFound(id.clone()))?;
            // Even partial attachment can leave a backend editor and parent to release.
            entry.parent_window_id = Some(parent_win_id);
            entry.gui_open = true;
            let size = match entry.backend.gui_open(parent, scale) {
                Ok(size) => size,
                Err(err) => {
                    if let Err(cleanup) = self.teardown_gui(&id) {
                        tracing::error!(instance_id = %id, %cleanup, "cleanup after GUI open failure failed");
                    }
                    return Err(err);
                }
            };
            entry.gui_size = Some(size);
            size
        };

        if let Some(display) = self.display.as_mut() {
            display.resize_window(&id, size.width, size.height)?;
        }
        self.sync_backend_loop_commands(&id)?;
        self.pump_frames_internal(4, 16)?;
        if let Some(inspector) = self.inspector.as_mut() {
            inspector.poll_accept();
        }

        self.record(ScenarioStep::OpenGui {
            instance_id: Some(id),
            scale,
        });
        Ok(size)
    }

    pub fn take_teardown_warnings(&mut self) -> Vec<ChildDetachTimeout> {
        std::mem::take(&mut self.teardown_warnings)
    }

    fn teardown_gui(&mut self, id: &str) -> Result<(), HostError> {
        let entry = self
            .instances
            .get_mut(id)
            .ok_or_else(|| HostError::InstanceNotFound(id.into()))?;
        if let Some(display) = self.display.as_mut() {
            display.release_all_inputs();
            // The backend can close borrowed FDs inside gui_close.
            display.clear_instance_loop_sources(id);
        }
        let parent = entry.parent_window_id.take();
        entry.gui_size = None;
        let mut failures = Vec::new();
        if std::mem::take(&mut entry.gui_open) {
            tracing::debug!(instance_id = id, ?parent, "requesting editor close");
            if let Err(err) = entry.backend.gui_close() {
                failures.push(format!("backend close failed ({err})"));
            }
            // Discard callbacks queued by the retiring editor before a reopen.
            let _ = entry.backend.poll_main_thread();
        }
        if let Some(display) = self.display.as_mut() {
            match display.destroy_window(id) {
                Ok(Some(warning)) => self.teardown_warnings.push(warning),
                Ok(None) => (),
                Err(err) => failures.push(err.to_string()),
            }
        }
        if let Some(window) = parent
            && let Some(inspector) = self.inspector.as_mut()
        {
            inspector.poll_accept();
            inspector.disconnect_window(window);
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(HostError::GuiError(format!(
                "{id}: editor teardown failed: {}",
                failures.join(", ")
            )))
        }
    }

    pub fn close_gui(&mut self, instance_id: Option<&str>) -> Result<(), HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        self.teardown_gui(&id)?;
        self.record(ScenarioStep::CloseGui {
            instance_id: Some(id),
        });
        Ok(())
    }

    pub fn resize_gui(
        &mut self,
        instance_id: Option<&str>,
        width: u32,
        height: u32,
    ) -> Result<GuiSize, HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let actual = {
            let entry = self
                .instances
                .get_mut(&id)
                .ok_or_else(|| HostError::InstanceNotFound(id.clone()))?;
            if !entry.gui_open {
                return Err(HostError::GuiError("GUI is not open".into()));
            }
            let size = entry.backend.gui_resize(width, height)?;
            entry.gui_size = Some(size);
            size
        };
        if let Some(display) = self.display.as_mut() {
            display.resize_window(&id, actual.width, actual.height)?;
        }
        self.sync_backend_loop_commands(&id)?;
        self.pump_frames_internal(2, 16)?;
        self.record(ScenarioStep::ResizeGui {
            instance_id: Some(id),
            width: actual.width,
            height: actual.height,
        });
        Ok(actual)
    }

    pub fn window_size(&self, instance_id: Option<&str>) -> Result<GuiSize, HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        if let Some(display) = self.display.as_ref()
            && let Ok(sz) = display.window_size(&id)
        {
            return Ok(sz);
        }
        let entry = self
            .instances
            .get(&id)
            .ok_or(HostError::InstanceNotFound(id))?;
        entry
            .gui_size
            .ok_or_else(|| HostError::GuiError("GUI is not open".into()))
    }

    pub fn pump_frames(&mut self, count: u32, frame_ms: u64) -> Result<(), HostError> {
        self.pump_frames_internal(count, frame_ms)?;
        self.record(ScenarioStep::PumpFrames { count, frame_ms });
        Ok(())
    }

    fn pump_frames_internal(&mut self, count: u32, frame_ms: u64) -> Result<(), HostError> {
        let ids: Vec<String> = self.instances.keys().cloned().collect();
        for _ in 0..count {
            let frame_deadline = Instant::now() + Duration::from_millis(frame_ms);
            loop {
                for id in &ids {
                    self.sync_backend_loop_commands(id)?;
                }
                let Some(display) = self.display.as_mut() else {
                    break;
                };
                let remaining_ms = if frame_ms == 0 {
                    0
                } else {
                    let rem = frame_deadline.saturating_duration_since(Instant::now());
                    (rem.as_nanos() as u64).div_ceil(1_000_000)
                };
                let events = display.pump(remaining_ms)?;
                for ev in events {
                    match ev {
                        DispatchedLoopEvent::TimerFired {
                            instance_id,
                            timer_id,
                        } => {
                            if let Some(entry) = self.instances.get_mut(&instance_id) {
                                entry.backend.on_timer(timer_id);
                            }
                            self.sync_backend_loop_commands(&instance_id)?;
                        }
                        DispatchedLoopEvent::FdReady {
                            instance_id,
                            fd,
                            flags,
                        } => {
                            if let Some(entry) = self.instances.get_mut(&instance_id) {
                                entry.backend.on_fd(fd, flags);
                            }
                            self.sync_backend_loop_commands(&instance_id)?;
                        }
                        DispatchedLoopEvent::WindowResized { instance_id, size } => {
                            if let Some(entry) = self.instances.get_mut(&instance_id)
                                && entry.gui_open
                            {
                                entry.gui_size = Some(size);
                            }
                        }
                    }
                }
                if frame_ms == 0 {
                    break;
                }
                let now = Instant::now();
                if now >= frame_deadline {
                    break;
                }
                let left = frame_deadline - now;
                if left < Duration::from_millis(1) {
                    std::thread::sleep(left);
                    break;
                }
            }
        }
        Ok(())
    }

    fn sync_backend_loop_commands(&mut self, instance_id: &str) -> Result<(), HostError> {
        let commands = {
            let Some(entry) = self.instances.get_mut(instance_id) else {
                return Ok(());
            };
            entry.backend.poll_main_thread()
        };

        for cmd in commands {
            match &cmd {
                LoopCommand::ResizeParent { width, height } => {
                    if let Some(entry) = self.instances.get_mut(instance_id) {
                        entry.gui_size = Some(GuiSize {
                            width: *width,
                            height: *height,
                        });
                    }
                    if let Some(display) = self.display.as_mut() {
                        display.resize_window(instance_id, *width, *height)?;
                    }
                }
                // Ignore any remaining registrations from the retiring editor.
                LoopCommand::GuiClosed => return self.teardown_gui(instance_id),
                _ => {
                    if let Some(display) = self.display.as_mut() {
                        display.apply_loop_command(instance_id, cmd)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub fn mouse_move(
        &mut self,
        instance_id: Option<&str>,
        x: i32,
        y: i32,
    ) -> Result<(), HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let display = self
            .display
            .as_mut()
            .ok_or_else(|| HostError::GuiError("no X11 display driver configured".into()))?;
        display.mouse_move(&id, x, y)?;
        self.pump_frames_internal(1, 8)?;
        self.record(ScenarioStep::MouseMove {
            instance_id: Some(id),
            x,
            y,
        });
        Ok(())
    }

    pub fn get_cursor(&mut self, instance_id: Option<&str>) -> Result<CursorInfo, HostError> {
        let resolved_id = match instance_id {
            Some(id) => Some(self.resolve_instance_id(Some(id))?),
            None => self.resolve_instance_id(None).ok(),
        };
        let display = self
            .display
            .as_mut()
            .ok_or_else(|| HostError::GuiError("no X11 display driver configured".into()))?;
        display.get_cursor(resolved_id.as_deref())
    }

    pub fn mouse_click(
        &mut self,
        instance_id: Option<&str>,
        x: i32,
        y: i32,
        button: MouseButton,
    ) -> Result<(), HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let res = (|| -> Result<(), HostError> {
            {
                let display = self.display.as_mut().ok_or_else(|| {
                    HostError::GuiError("no X11 display driver configured".into())
                })?;
                display.focus_window(&id)?;
                display.mouse_move(&id, x, y)?;
            }
            // Let :hover and focus transitions settle before ButtonPress.
            self.pump_frames_internal(2, 16)?;
            {
                let display = self.display.as_mut().ok_or_else(|| {
                    HostError::GuiError("no X11 display driver configured".into())
                })?;
                display.mouse_button(&id, x, y, button, true)?;
            }
            self.pump_frames_internal(2, 16)?;
            {
                let display = self.display.as_mut().ok_or_else(|| {
                    HostError::GuiError("no X11 display driver configured".into())
                })?;
                display.mouse_button(&id, x, y, button, false)?;
            }
            self.pump_frames_internal(2, 16)?;
            Ok(())
        })();
        if res.is_err()
            && let Some(display) = self.display.as_mut()
        {
            display.release_all_inputs();
        }
        res?;
        self.record(ScenarioStep::MouseClick {
            instance_id: Some(id),
            x,
            y,
            button,
        });
        Ok(())
    }

    pub fn mouse_down(
        &mut self,
        instance_id: Option<&str>,
        x: i32,
        y: i32,
        button: MouseButton,
    ) -> Result<(), HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let res = (|| -> Result<(), HostError> {
            {
                let display = self.display.as_mut().ok_or_else(|| {
                    HostError::GuiError("no X11 display driver configured".into())
                })?;
                display.focus_window(&id)?;
                display.mouse_move(&id, x, y)?;
            }
            self.pump_frames_internal(2, 16)?;
            {
                let display = self.display.as_mut().ok_or_else(|| {
                    HostError::GuiError("no X11 display driver configured".into())
                })?;
                display.mouse_button(&id, x, y, button, true)?;
            }
            self.pump_frames_internal(2, 16)?;
            Ok(())
        })();
        if res.is_err()
            && let Some(display) = self.display.as_mut()
        {
            display.release_all_inputs();
        }
        res?;
        self.record(ScenarioStep::MouseDown {
            instance_id: Some(id),
            x,
            y,
            button,
        });
        Ok(())
    }

    pub fn mouse_up(
        &mut self,
        instance_id: Option<&str>,
        x: i32,
        y: i32,
        button: MouseButton,
    ) -> Result<(), HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let res = (|| -> Result<(), HostError> {
            {
                let display = self.display.as_mut().ok_or_else(|| {
                    HostError::GuiError("no X11 display driver configured".into())
                })?;
                display.mouse_move(&id, x, y)?;
            }
            self.pump_frames_internal(1, 16)?;
            {
                let display = self.display.as_mut().ok_or_else(|| {
                    HostError::GuiError("no X11 display driver configured".into())
                })?;
                display.mouse_button(&id, x, y, button, false)?;
            }
            self.pump_frames_internal(2, 16)?;
            Ok(())
        })();
        if res.is_err()
            && let Some(display) = self.display.as_mut()
        {
            display.release_all_inputs();
        }
        res?;
        self.record(ScenarioStep::MouseUp {
            instance_id: Some(id),
            x,
            y,
            button,
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn mouse_drag(
        &mut self,
        instance_id: Option<&str>,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        steps: u32,
        button: MouseButton,
    ) -> Result<(), HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let steps = steps.max(1);
        let res = (|| -> Result<(), HostError> {
            {
                let display = self.display.as_mut().ok_or_else(|| {
                    HostError::GuiError("no X11 display driver configured".into())
                })?;
                display.focus_window(&id)?;
                display.mouse_move(&id, x1, y1)?;
            }
            self.pump_frames_internal(2, 16)?;
            {
                let display = self.display.as_mut().ok_or_else(|| {
                    HostError::GuiError("no X11 display driver configured".into())
                })?;
                display.mouse_button(&id, x1, y1, button, true)?;
            }
            self.pump_frames_internal(2, 16)?;

            for i in 1..=steps {
                let t = i as f64 / steps as f64;
                let cx = (x1 as f64 + (x2 - x1) as f64 * t).round() as i32;
                let cy = (y1 as f64 + (y2 - y1) as f64 * t).round() as i32;
                if let Some(display) = self.display.as_mut() {
                    display.mouse_move(&id, cx, cy)?;
                }
                self.pump_frames_internal(1, 16)?;
            }

            if let Some(display) = self.display.as_mut() {
                display.mouse_button(&id, x2, y2, button, false)?;
            }
            self.pump_frames_internal(2, 16)?;
            Ok(())
        })();

        if res.is_err()
            && let Some(display) = self.display.as_mut()
        {
            display.release_all_inputs();
        }
        res?;

        self.record(ScenarioStep::MouseDrag {
            instance_id: Some(id),
            x1,
            y1,
            x2,
            y2,
            steps,
            button,
        });
        Ok(())
    }

    pub fn mouse_scroll(
        &mut self,
        instance_id: Option<&str>,
        x: i32,
        y: i32,
        dy: i32,
    ) -> Result<(), HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        {
            let display = self
                .display
                .as_mut()
                .ok_or_else(|| HostError::GuiError("no X11 display driver configured".into()))?;
            display.mouse_scroll(&id, x, y, dy)?;
        }
        self.pump_frames_internal(2, 16)?;
        self.record(ScenarioStep::MouseScroll {
            instance_id: Some(id),
            x,
            y,
            dy,
        });
        Ok(())
    }

    pub fn key_press(
        &mut self,
        instance_id: Option<&str>,
        key: &str,
        mods: &[KeyModifier],
    ) -> Result<(), HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let res = {
            let display = self
                .display
                .as_mut()
                .ok_or_else(|| HostError::GuiError("no X11 display driver configured".into()))?;
            display.key_press(&id, key, mods)
        };
        if res.is_err()
            && let Some(display) = self.display.as_mut()
        {
            display.release_all_inputs();
        }
        res?;
        self.pump_frames_internal(2, 16)?;
        self.record(ScenarioStep::KeyPress {
            instance_id: Some(id),
            key: key.to_string(),
            mods: mods.to_vec(),
        });
        Ok(())
    }

    pub fn screenshot(
        &mut self,
        instance_id: Option<&str>,
        custom_id: Option<String>,
        region: Option<Region>,
        save_path: Option<&Path>,
    ) -> Result<(ScreenshotInfo, ImageBuffer), HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let img = {
            let display = self
                .display
                .as_mut()
                .ok_or_else(|| HostError::GuiError("no X11 display driver configured".into()))?;
            display.capture_window(&id, region)?
        };

        let is_uniform_color = img.is_uniform_color();
        let saved_path = if let Some(path) = save_path {
            img.save_png(path)?;
            Some(path.display().to_string())
        } else {
            None
        };

        let screenshot_id = self.screenshots.insert(custom_id, img.clone());
        let info = ScreenshotInfo {
            screenshot_id: screenshot_id.clone(),
            width: img.width,
            height: img.height,
            is_uniform_color,
            saved_path: saved_path.clone(),
        };

        self.record(ScenarioStep::Screenshot {
            instance_id: Some(id),
            id: Some(screenshot_id),
            region,
            save_path: saved_path,
        });

        Ok((info, img))
    }

    pub fn pixel_diff(
        &self,
        before_id: &str,
        after_id: &str,
        region: Option<Region>,
        channel_threshold: u8,
    ) -> Result<PixelDiffResult, HostError> {
        let before = self.screenshots.get(before_id)?;
        let after = self.screenshots.get(after_id)?;
        pixel_diff(before, after, region, channel_threshold)
    }

    pub fn export_scenario(
        &self,
        out_path: &Path,
        name: Option<String>,
    ) -> Result<usize, HostError> {
        let scenario = Scenario {
            name: name.unwrap_or_else(|| "exported_session".to_string()),
            description: "Exported from pluginchamber session".to_string(),
            steps: self.recorded_steps.clone(),
        };
        scenario.save_to_file(out_path)?;
        Ok(scenario.steps.len())
    }

    pub fn run_scenario(&mut self, scenario: &Scenario) -> ScenarioReport {
        let prev_recording = self.recording;
        self.recording = false;
        let mut outcomes = Vec::with_capacity(scenario.steps.len());
        let mut all_passed = true;

        for (index, step) in scenario.steps.iter().enumerate() {
            let result = self.execute_step(step);
            let passed = result.is_ok();
            let mut detail = result.unwrap_or_else(|err| err.to_string());
            for warning in self.take_teardown_warnings() {
                detail.push_str(&format!(" Warning: {warning}"));
            }
            outcomes.push(StepOutcome {
                index,
                action: step_action_name(step),
                passed,
                detail,
            });
            if !passed {
                all_passed = false;
                break;
            }
        }

        self.recording = prev_recording;
        ScenarioReport {
            name: scenario.name.clone(),
            passed: all_passed,
            steps_run: outcomes.len(),
            outcomes,
        }
    }

    fn execute_step(&mut self, step: &ScenarioStep) -> Result<String, HostError> {
        match step {
            ScenarioStep::LoadPlugin {
                path,
                instance_id,
                plugin_id,
            } => {
                let info =
                    self.load_plugin(Path::new(path), instance_id.clone(), plugin_id.clone())?;
                Ok(format!(
                    "loaded {} ({}) as {}",
                    info.descriptor.name, info.descriptor.id, info.instance_id
                ))
            }
            ScenarioStep::UnloadPlugin { instance_id } => {
                let id = self.unload_plugin(instance_id.as_deref())?;
                Ok(format!("unloaded {id}"))
            }
            ScenarioStep::SaveState { instance_id, slot } => {
                let (slot, len) = self.save_state(instance_id.as_deref(), Some(slot.clone()))?;
                Ok(format!("saved {len} bytes to slot '{slot}'"))
            }
            ScenarioStep::LoadState { instance_id, slot } => {
                let len = self.load_state(instance_id.as_deref(), Some(slot.as_str()))?;
                Ok(format!("loaded {len} bytes from slot '{slot}'"))
            }
            ScenarioStep::SetParam {
                instance_id,
                param_id,
                value,
                normalized,
            } => {
                let pv = match (value, normalized) {
                    (Some(v), None) => ParamValue::Plain(*v),
                    (None, Some(n)) => ParamValue::Normalized(*n),
                    (Some(_), Some(_)) => {
                        return Err(HostError::InvalidArgument(
                            "specify either 'value' (plain) or 'normalized', not both".into(),
                        ));
                    }
                    (None, None) => {
                        return Err(HostError::InvalidArgument(
                            "set_param requires 'value' or 'normalized'".into(),
                        ));
                    }
                };
                let r = self.set_param(instance_id.as_deref(), param_id, pv)?;
                Ok(format!(
                    "{param_id} = {} (norm={:.4}, {})",
                    r.plain, r.normalized, r.formatted
                ))
            }
            ScenarioStep::AutomateRamp {
                instance_id,
                param_id,
                from,
                to,
                normalized,
                duration_ms,
            } => {
                let (f, t) = if *normalized {
                    (ParamValue::Normalized(*from), ParamValue::Normalized(*to))
                } else {
                    (ParamValue::Plain(*from), ParamValue::Plain(*to))
                };
                self.automate_ramp(instance_id.as_deref(), param_id, f, t, *duration_ms)?;
                Ok(format!(
                    "ramped {param_id}: {from} -> {to} ({}) over {duration_ms}ms",
                    if *normalized { "normalized" } else { "plain" }
                ))
            }
            ScenarioStep::SetInputSignal {
                instance_id,
                signal,
            } => {
                self.set_input_signal(instance_id.as_deref(), signal.clone())?;
                Ok(format!("configured input signal {signal:?}"))
            }
            ScenarioStep::SendNote {
                instance_id,
                channel,
                note,
                velocity,
                duration_ms,
                note_id,
            } => {
                self.send_note(
                    instance_id.as_deref(),
                    *channel,
                    *note,
                    *velocity,
                    *duration_ms,
                    *note_id,
                )?;
                Ok(format!(
                    "queued note ch={channel} note={note} vel={velocity}"
                ))
            }
            ScenarioStep::SendMpeNote {
                instance_id,
                channel,
                note,
                velocity,
                bend_st,
                bend_range_st,
                slide,
                pressure,
                duration_ms,
                note_id,
            } => {
                self.send_mpe_note(
                    instance_id.as_deref(),
                    *channel,
                    *note,
                    *velocity,
                    *bend_st,
                    *bend_range_st,
                    *slide,
                    *pressure,
                    *duration_ms,
                    *note_id,
                )?;
                Ok(format!(
                    "queued MPE note ch={channel} note={note} bend={bend_st}st slide={slide} pressure={pressure}"
                ))
            }
            ScenarioStep::SendNoteExpression {
                instance_id,
                channel,
                note,
                note_id,
                kind,
                value,
            } => {
                self.send_note_expression(
                    instance_id.as_deref(),
                    *channel,
                    *note,
                    *note_id,
                    *kind,
                    *value,
                )?;
                Ok(format!("queued note expression {kind:?}={value}"))
            }
            ScenarioStep::AdvanceAudio {
                instance_id,
                ms,
                tempo_bpm,
                playing,
            } => {
                let stats =
                    self.advance_audio(instance_id.as_deref(), *ms, *tempo_bpm, *playing)?;
                Ok(format!(
                    "advanced {ms}ms: rms={:.2}dB peak={:.2}dB finite={}",
                    stats.rms_db, stats.peak_db, stats.is_finite
                ))
            }
            ScenarioStep::Step {
                instance_id,
                ms,
                fps,
                realtime_pacing,
                tempo_bpm,
                playing,
            } => {
                let stats = self.step(
                    instance_id.as_deref(),
                    *ms,
                    *fps,
                    *realtime_pacing,
                    *tempo_bpm,
                    *playing,
                )?;
                Ok(format!(
                    "stepped {ms}ms (fps={:?}): rms={:.2}dB peak={:.2}dB finite={}",
                    fps.unwrap_or(60.0),
                    stats.rms_db,
                    stats.peak_db,
                    stats.is_finite
                ))
            }
            ScenarioStep::DumpWav { instance_id, path } => {
                let info = self.dump_wav(instance_id.as_deref(), Path::new(path))?;
                Ok(format!(
                    "wrote {} frames to {}",
                    info.total_frames, info.path
                ))
            }
            ScenarioStep::OpenGui { instance_id, scale } => {
                let sz = self.open_gui(instance_id.as_deref(), *scale)?;
                Ok(format!(
                    "opened GUI {}x{} @ scale {scale}",
                    sz.width, sz.height
                ))
            }
            ScenarioStep::CloseGui { instance_id } => {
                self.close_gui(instance_id.as_deref())?;
                Ok("closed GUI".into())
            }
            ScenarioStep::ResizeGui {
                instance_id,
                width,
                height,
            } => {
                let sz = self.resize_gui(instance_id.as_deref(), *width, *height)?;
                Ok(format!("resized GUI to {}x{}", sz.width, sz.height))
            }
            ScenarioStep::PumpFrames { count, frame_ms } => {
                self.pump_frames(*count, *frame_ms)?;
                Ok(format!("pumped {count} frames ({frame_ms}ms each)"))
            }
            ScenarioStep::MouseMove { instance_id, x, y } => {
                self.mouse_move(instance_id.as_deref(), *x, *y)?;
                Ok(format!("moved mouse to ({x}, {y})"))
            }
            ScenarioStep::MouseClick {
                instance_id,
                x,
                y,
                button,
            } => {
                self.mouse_click(instance_id.as_deref(), *x, *y, *button)?;
                Ok(format!("clicked {button:?} at ({x}, {y})"))
            }
            ScenarioStep::MouseDown {
                instance_id,
                x,
                y,
                button,
            } => {
                self.mouse_down(instance_id.as_deref(), *x, *y, *button)?;
                Ok(format!("pressed {button:?} at ({x}, {y})"))
            }
            ScenarioStep::MouseUp {
                instance_id,
                x,
                y,
                button,
            } => {
                self.mouse_up(instance_id.as_deref(), *x, *y, *button)?;
                Ok(format!("released {button:?} at ({x}, {y})"))
            }
            ScenarioStep::MouseDrag {
                instance_id,
                x1,
                y1,
                x2,
                y2,
                steps,
                button,
            } => {
                self.mouse_drag(instance_id.as_deref(), *x1, *y1, *x2, *y2, *steps, *button)?;
                Ok(format!("dragged ({x1},{y1}) -> ({x2},{y2})"))
            }
            ScenarioStep::MouseScroll {
                instance_id,
                x,
                y,
                dy,
            } => {
                self.mouse_scroll(instance_id.as_deref(), *x, *y, *dy)?;
                Ok(format!("scrolled dy={dy} at ({x}, {y})"))
            }
            ScenarioStep::KeyPress {
                instance_id,
                key,
                mods,
            } => {
                self.key_press(instance_id.as_deref(), key, mods)?;
                Ok(format!("pressed key '{key}'"))
            }
            ScenarioStep::Screenshot {
                instance_id,
                id,
                region,
                save_path,
            } => {
                let (info, _) = self.screenshot(
                    instance_id.as_deref(),
                    id.clone(),
                    *region,
                    save_path.as_deref().map(Path::new),
                )?;
                Ok(format!(
                    "captured '{}' ({}x{}, uniform={})",
                    info.screenshot_id, info.width, info.height, info.is_uniform_color
                ))
            }
            ScenarioStep::AssertAudio {
                instance_id,
                expect_finite,
                expect_silent,
                min_rms_db,
                max_rms_db,
                min_peak_db,
                max_peak_db,
                min_fundamental_hz,
                max_fundamental_hz,
            } => {
                let stats = self.audio_stats(instance_id.as_deref())?;
                if let Some(exp) = expect_finite
                    && stats.is_finite != *exp
                {
                    return Err(HostError::AssertionFailed(format!(
                        "expected is_finite={exp}, got {} (nans={}, infs={})",
                        stats.is_finite, stats.nan_count, stats.inf_count
                    )));
                }
                if let Some(exp) = expect_silent
                    && stats.is_silent != *exp
                {
                    return Err(HostError::AssertionFailed(format!(
                        "expected is_silent={exp}, got {} (peak_db={:.2})",
                        stats.is_silent, stats.peak_db
                    )));
                }
                if let Some(min) = min_rms_db
                    && stats.rms_db < *min
                {
                    return Err(HostError::AssertionFailed(format!(
                        "rms_db {:.2} < min_rms_db {:.2}",
                        stats.rms_db, min
                    )));
                }
                if let Some(max) = max_rms_db
                    && stats.rms_db > *max
                {
                    return Err(HostError::AssertionFailed(format!(
                        "rms_db {:.2} > max_rms_db {:.2}",
                        stats.rms_db, max
                    )));
                }
                if let Some(min) = min_peak_db
                    && stats.peak_db < *min
                {
                    return Err(HostError::AssertionFailed(format!(
                        "peak_db {:.2} < min_peak_db {:.2}",
                        stats.peak_db, min
                    )));
                }
                if let Some(max) = max_peak_db
                    && stats.peak_db > *max
                {
                    return Err(HostError::AssertionFailed(format!(
                        "peak_db {:.2} > max_peak_db {:.2}",
                        stats.peak_db, max
                    )));
                }
                if let Some(min_f) = min_fundamental_hz {
                    let f = stats.fundamental_hz.ok_or_else(|| {
                        HostError::AssertionFailed("no fundamental frequency detected".into())
                    })?;
                    if f < *min_f {
                        return Err(HostError::AssertionFailed(format!(
                            "fundamental_hz {f:.2} < min_fundamental_hz {min_f:.2}"
                        )));
                    }
                }
                if let Some(max_f) = max_fundamental_hz {
                    let f = stats.fundamental_hz.ok_or_else(|| {
                        HostError::AssertionFailed("no fundamental frequency detected".into())
                    })?;
                    if f > *max_f {
                        return Err(HostError::AssertionFailed(format!(
                            "fundamental_hz {f:.2} > max_fundamental_hz {max_f:.2}"
                        )));
                    }
                }
                Ok(format!(
                    "audio ok (rms={:.2}dB peak={:.2}dB f0={:?})",
                    stats.rms_db, stats.peak_db, stats.fundamental_hz
                ))
            }
            ScenarioStep::AssertParam {
                instance_id,
                param_id,
                expected,
                tolerance,
            } => {
                let r = self.get_param(instance_id.as_deref(), param_id)?;
                if (r.plain - expected).abs() > *tolerance {
                    return Err(HostError::AssertionFailed(format!(
                        "param '{param_id}' expected {expected} (±{tolerance}), got {}",
                        r.plain
                    )));
                }
                Ok(format!("param '{param_id}' = {} (ok)", r.plain))
            }
            ScenarioStep::AssertPixelDiff {
                before_id,
                after_id,
                region,
                min_changed_pixels,
                max_changed_pixels,
                min_changed_ratio,
                max_changed_ratio,
            } => {
                let diff = self.pixel_diff(before_id, after_id, *region, 0)?;
                if let Some(min) = min_changed_pixels
                    && diff.changed_pixels < *min
                {
                    return Err(HostError::AssertionFailed(format!(
                        "changed_pixels {} < min_changed_pixels {}",
                        diff.changed_pixels, min
                    )));
                }
                if let Some(max) = max_changed_pixels
                    && diff.changed_pixels > *max
                {
                    return Err(HostError::AssertionFailed(format!(
                        "changed_pixels {} > max_changed_pixels {}",
                        diff.changed_pixels, max
                    )));
                }
                if let Some(min) = min_changed_ratio
                    && diff.changed_ratio < *min
                {
                    return Err(HostError::AssertionFailed(format!(
                        "changed_ratio {:.6} < min_changed_ratio {:.6}",
                        diff.changed_ratio, min
                    )));
                }
                if let Some(max) = max_changed_ratio
                    && diff.changed_ratio > *max
                {
                    return Err(HostError::AssertionFailed(format!(
                        "changed_ratio {:.6} > max_changed_ratio {:.6}",
                        diff.changed_ratio, max
                    )));
                }
                Ok(format!(
                    "pixel_diff ok: {} / {} ({:.2}%)",
                    diff.changed_pixels,
                    diff.total_pixels,
                    diff.changed_ratio * 100.0
                ))
            }
            ScenarioStep::AssertNotBlank { screenshot_id } => {
                let img = self.screenshots.get(screenshot_id)?;
                if img.is_uniform_color() {
                    return Err(HostError::AssertionFailed(format!(
                        "screenshot '{screenshot_id}' is uniform/blank"
                    )));
                }
                Ok(format!("screenshot '{screenshot_id}' is non-blank"))
            }
            ScenarioStep::AssertWindowSize {
                instance_id,
                width,
                height,
            } => {
                let sz = self.window_size(instance_id.as_deref())?;
                if sz.width != *width || sz.height != *height {
                    return Err(HostError::AssertionFailed(format!(
                        "window size expected {}x{}, got {}x{}",
                        width, height, sz.width, sz.height
                    )));
                }
                Ok(format!("window size {}x{} ok", sz.width, sz.height))
            }
            ScenarioStep::UiClick {
                instance_id,
                selector,
                button,
            } => {
                let res = self.ui_click(instance_id.as_deref(), selector, *button)?;
                Ok(format!(
                    "ui_click '{}' -> {} ({}) at ({}, {})",
                    res.selector, res.node_id, res.role, res.x, res.y
                ))
            }
            ScenarioStep::UiDrag {
                instance_id,
                from_selector,
                to_selector,
                steps,
                button,
            } => {
                let res = self.ui_drag(
                    instance_id.as_deref(),
                    from_selector,
                    to_selector,
                    *steps,
                    *button,
                )?;
                Ok(format!(
                    "ui_drag '{}' ({:?}) -> '{}' ({:?})",
                    res.from_node_id, res.from_xy, res.to_node_id, res.to_xy
                ))
            }
            ScenarioStep::AssertUiNode {
                instance_id,
                selector,
                expect_visible,
                expect_enabled,
                min_opacity,
                max_opacity,
                expect_text_contains,
            } => {
                let snap = self.fetch_ui_snapshot(instance_id.as_deref())?;
                let parsed = Selector::parse(selector)
                    .map_err(|e| HostError::InvalidArgument(e.to_string()))?;
                let node = parsed
                    .select_unique(&snap.nodes)
                    .map_err(|e| HostError::AssertionFailed(e.to_string()))?;
                if let Some(vis) = expect_visible
                    && node.visible != *vis
                {
                    return Err(HostError::AssertionFailed(format!(
                        "node '{}' visible={} (expected {vis})",
                        node.id, node.visible
                    )));
                }
                if let Some(en) = expect_enabled
                    && node.enabled != *en
                {
                    return Err(HostError::AssertionFailed(format!(
                        "node '{}' enabled={} (expected {en})",
                        node.id, node.enabled
                    )));
                }
                if let Some(min_op) = min_opacity
                    && node.opacity < *min_op
                {
                    return Err(HostError::AssertionFailed(format!(
                        "node '{}' opacity={:.3} < min_opacity {:.3}",
                        node.id, node.opacity, min_op
                    )));
                }
                if let Some(max_op) = max_opacity
                    && node.opacity > *max_op
                {
                    return Err(HostError::AssertionFailed(format!(
                        "node '{}' opacity={:.3} > max_opacity {:.3}",
                        node.id, node.opacity, max_op
                    )));
                }
                if let Some(needle) = expect_text_contains {
                    let hay = node.text.as_deref().unwrap_or("");
                    if !hay
                        .to_ascii_lowercase()
                        .contains(&needle.to_ascii_lowercase())
                    {
                        return Err(HostError::AssertionFailed(format!(
                            "node '{}' text {:?} does not contain {:?}",
                            node.id, hay, needle
                        )));
                    }
                }
                Ok(format!(
                    "ui node '{}' ok (visible={}, enabled={}, opacity={:.2})",
                    node.id, node.visible, node.enabled, node.opacity
                ))
            }
            ScenarioStep::AssertUiLintClean {
                instance_id,
                ignore_roles,
                fail_on_warnings,
            } => {
                let report = self.ui_lint_layout(instance_id.as_deref(), ignore_roles.clone())?;
                let failed = if *fail_on_warnings {
                    !report.clean
                } else {
                    report.error_count > 0
                };
                if failed {
                    let summary: Vec<String> = report
                        .issues
                        .iter()
                        .take(5)
                        .map(|i| format!("[{:?}] {}", i.kind, i.message))
                        .collect();
                    return Err(HostError::AssertionFailed(format!(
                        "UI layout lint failed ({} errors, {} warnings): {}",
                        report.error_count,
                        report.warning_count,
                        summary.join("; ")
                    )));
                }
                Ok(format!(
                    "ui_lint_layout clean ({} nodes checked, {} warnings)",
                    report.checked_nodes, report.warning_count
                ))
            }
        }
    }

    fn fetch_ui_snapshot(
        &mut self,
        instance_id: Option<&str>,
    ) -> Result<UiTreeSnapshot, HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let parent_window_id = {
            let entry = self
                .instances
                .get(&id)
                .ok_or_else(|| HostError::InstanceNotFound(id.clone()))?;
            if !entry.gui_open {
                return Err(HostError::GuiError(format!(
                    "GUI is not open for instance '{id}'"
                )));
            }
            entry.parent_window_id.ok_or_else(|| {
                HostError::InspectorError(format!(
                    "instance '{id}' has no X11 parent window ID for UI inspection"
                ))
            })?
        };

        let mut inspector = self.inspector.take().ok_or_else(|| {
            HostError::InspectorError("UI inspector server is not initialized".into())
        })?;
        let res = inspector.dump_tree(parent_window_id, Duration::from_millis(1500), || {
            self.pump_frames_internal(1, 5)?;
            if self.instances[&id].parent_window_id != Some(parent_window_id) {
                return Err(HostError::GuiError(format!(
                    "{id}: editor closed during inspection"
                )));
            }
            Ok(())
        });
        // GUI callbacks can close any instance while dump_tree owns the inspector.
        inspector.retain_windows(|window| {
            self.instances
                .values()
                .any(|entry| entry.parent_window_id == Some(window))
        });
        self.inspector = Some(inspector);
        res
    }

    /// Fetch a paginated Tier 1 semantic UI tree snapshot from an instrumented plugin editor.
    pub fn ui_dump(
        &mut self,
        instance_id: Option<&str>,
        filter: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<UiDumpPage, HostError> {
        let snap = self.fetch_ui_snapshot(instance_id)?;
        let filtered: Vec<UiNode> = match filter.map(str::trim).filter(|s| !s.is_empty()) {
            Some(f) => {
                let needle = f.to_ascii_lowercase();
                snap.nodes
                    .into_iter()
                    .filter(|n| {
                        n.id.to_ascii_lowercase().contains(&needle)
                            || n.role.to_ascii_lowercase().contains(&needle)
                            || n.param_id
                                .as_deref()
                                .is_some_and(|p| p.to_ascii_lowercase().contains(&needle))
                            || n.text
                                .as_deref()
                                .is_some_and(|t| t.to_ascii_lowercase().contains(&needle))
                    })
                    .collect()
            }
            None => snap.nodes,
        };
        let total_count = filtered.len();
        let cap = limit.max(1);
        let page: Vec<UiNode> = filtered.into_iter().skip(offset).take(cap).collect();
        let truncated = offset.saturating_add(page.len()) < total_count;
        Ok(UiDumpPage {
            plugin_id: snap.plugin_id,
            parent_window_id: snap.parent_window_id,
            scale_factor: snap.scale_factor,
            window_size_physical: snap.window_size_physical,
            window_size_logical: snap.window_size_logical,
            nodes: page,
            total_count,
            offset,
            limit: cap,
            truncated,
        })
    }

    /// Find all UI nodes matching a Tier 1 selector (`id:`, `param:`, `role:`, `text:`, `&`, `[N]`).
    pub fn ui_find(
        &mut self,
        instance_id: Option<&str>,
        selector: &str,
    ) -> Result<Vec<UiNode>, HostError> {
        let parsed =
            Selector::parse(selector).map_err(|e| HostError::InvalidArgument(e.to_string()))?;
        let snap = self.fetch_ui_snapshot(instance_id)?;
        Ok(parsed
            .select_matches(&snap.nodes)
            .into_iter()
            .cloned()
            .collect())
    }

    /// Resolve a unique Tier 1 node via `selector` and click its physical center via `XTest`.
    pub fn ui_click(
        &mut self,
        instance_id: Option<&str>,
        selector: &str,
        button: MouseButton,
    ) -> Result<UiClickResult, HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let parsed =
            Selector::parse(selector).map_err(|e| HostError::InvalidArgument(e.to_string()))?;
        let snap = self.fetch_ui_snapshot(Some(&id))?;
        let node = parsed
            .select_unique(&snap.nodes)
            .map_err(|e| HostError::InspectorError(e.to_string()))?
            .clone();
        if !node.visible {
            return Err(HostError::InspectorError(format!(
                "cannot click hidden node '{}' (visible=false)",
                node.id
            )));
        }
        if node.bounds_physical.is_empty() {
            return Err(HostError::InspectorError(format!(
                "cannot click node '{}' with empty physical bounds",
                node.id
            )));
        }
        let (x, y) = node.bounds_physical.center_i32();
        let prev_rec = self.recording;
        self.recording = false;
        let click_res = self.mouse_click(Some(&id), x, y, button);
        self.recording = prev_rec;
        click_res?;
        self.record(ScenarioStep::UiClick {
            instance_id: Some(id),
            selector: selector.to_string(),
            button,
        });
        Ok(UiClickResult {
            selector: selector.to_string(),
            node_id: node.id,
            role: node.role,
            x,
            y,
        })
    }

    /// Resolve two unique Tier 1 nodes and drag from `from_selector`'s physical center to `to_selector`'s physical center.
    pub fn ui_drag(
        &mut self,
        instance_id: Option<&str>,
        from_selector: &str,
        to_selector: &str,
        steps: u32,
        button: MouseButton,
    ) -> Result<UiDragResult, HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let from_parsed = Selector::parse(from_selector)
            .map_err(|e| HostError::InvalidArgument(e.to_string()))?;
        let to_parsed =
            Selector::parse(to_selector).map_err(|e| HostError::InvalidArgument(e.to_string()))?;
        let snap = self.fetch_ui_snapshot(Some(&id))?;
        let from_node = from_parsed
            .select_unique(&snap.nodes)
            .map_err(|e| HostError::InspectorError(e.to_string()))?
            .clone();
        let to_node = to_parsed
            .select_unique(&snap.nodes)
            .map_err(|e| HostError::InspectorError(e.to_string()))?
            .clone();
        if !from_node.visible {
            return Err(HostError::InspectorError(format!(
                "cannot drag from hidden node '{}' (visible=false)",
                from_node.id
            )));
        }
        if !to_node.visible {
            return Err(HostError::InspectorError(format!(
                "cannot drag to hidden node '{}' (visible=false)",
                to_node.id
            )));
        }
        if from_node.bounds_physical.is_empty() || to_node.bounds_physical.is_empty() {
            return Err(HostError::InspectorError(
                "cannot drag between nodes with empty physical bounds".into(),
            ));
        }
        let (x1, y1) = from_node.bounds_physical.center_i32();
        let (x2, y2) = to_node.bounds_physical.center_i32();
        let prev_rec = self.recording;
        self.recording = false;
        let drag_res = self.mouse_drag(Some(&id), x1, y1, x2, y2, steps, button);
        self.recording = prev_rec;
        drag_res?;
        self.record(ScenarioStep::UiDrag {
            instance_id: Some(id),
            from_selector: from_selector.to_string(),
            to_selector: to_selector.to_string(),
            steps,
            button,
        });
        Ok(UiDragResult {
            from_selector: from_selector.to_string(),
            to_selector: to_selector.to_string(),
            from_node_id: from_node.id,
            to_node_id: to_node.id,
            from_xy: [x1, y1],
            to_xy: [x2, y2],
        })
    }

    /// Run automated Tier 1 layout lint checks on an instrumented plugin editor.
    pub fn ui_lint_layout(
        &mut self,
        instance_id: Option<&str>,
        ignore_roles: Option<Vec<String>>,
    ) -> Result<LintReport, HostError> {
        let id = self.resolve_instance_id(instance_id)?;
        let snap = self.fetch_ui_snapshot(Some(&id))?;
        let host_win = self
            .window_size(Some(&id))
            .ok()
            .map(|sz| [sz.width, sz.height]);
        let mut cfg = LintConfig::default();
        if let Some(extra) = ignore_roles {
            cfg.ignore_roles.extend(extra);
        }
        Ok(lint_snapshot(&snap, host_win, &cfg))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let ids: Vec<String> = self.instances.keys().cloned().collect();
        for id in ids {
            if let Err(err) = self.unload_plugin(Some(&id)) {
                tracing::error!(%err, "session shutdown failed to unload plugin cleanly");
            }
        }
    }
}

fn step_action_name(step: &ScenarioStep) -> String {
    match step {
        ScenarioStep::LoadPlugin { .. } => "load_plugin",
        ScenarioStep::UnloadPlugin { .. } => "unload_plugin",
        ScenarioStep::SaveState { .. } => "save_state",
        ScenarioStep::LoadState { .. } => "load_state",
        ScenarioStep::SetParam { .. } => "set_param",
        ScenarioStep::AutomateRamp { .. } => "automate_ramp",
        ScenarioStep::SetInputSignal { .. } => "set_input_signal",
        ScenarioStep::SendNote { .. } => "send_note",
        ScenarioStep::SendMpeNote { .. } => "send_mpe_note",
        ScenarioStep::SendNoteExpression { .. } => "send_note_expression",
        ScenarioStep::AdvanceAudio { .. } => "advance_audio",
        ScenarioStep::Step { .. } => "step",
        ScenarioStep::DumpWav { .. } => "dump_wav",
        ScenarioStep::OpenGui { .. } => "open_gui",
        ScenarioStep::CloseGui { .. } => "close_gui",
        ScenarioStep::ResizeGui { .. } => "resize_gui",
        ScenarioStep::PumpFrames { .. } => "pump_frames",
        ScenarioStep::MouseMove { .. } => "mouse_move",
        ScenarioStep::MouseClick { .. } => "mouse_click",
        ScenarioStep::MouseDown { .. } => "mouse_down",
        ScenarioStep::MouseUp { .. } => "mouse_up",
        ScenarioStep::MouseDrag { .. } => "mouse_drag",
        ScenarioStep::MouseScroll { .. } => "mouse_scroll",
        ScenarioStep::KeyPress { .. } => "key_press",
        ScenarioStep::Screenshot { .. } => "screenshot",
        ScenarioStep::AssertAudio { .. } => "assert_audio",
        ScenarioStep::AssertParam { .. } => "assert_param",
        ScenarioStep::AssertPixelDiff { .. } => "assert_pixel_diff",
        ScenarioStep::AssertNotBlank { .. } => "assert_not_blank",
        ScenarioStep::AssertWindowSize { .. } => "assert_window_size",
        ScenarioStep::UiClick { .. } => "ui_click",
        ScenarioStep::UiDrag { .. } => "ui_drag",
        ScenarioStep::AssertUiNode { .. } => "assert_ui_node",
        ScenarioStep::AssertUiLintClean { .. } => "assert_ui_lint_clean",
    }
    .to_string()
}
