pub mod audio;
pub mod backend;
pub mod error;
pub mod inspector;
pub mod scenario;
pub mod session;
pub mod types;
pub mod visual;

pub use audio::{AudioEngine, AudioStats, InputSignalSpec, WavDumpInfo, analyze_audio};
pub use backend::{
    ChildDetachTimeout, DispatchedLoopEvent, DisplayDriver, PluginBackend, PluginLoader,
};
pub use error::HostError;
pub use inspector::InspectorServer;
pub use pluginchamber_inspector_protocol as inspector_protocol;
pub use scenario::{Scenario, ScenarioReport, ScenarioStep, StepOutcome};
pub use session::{
    LoadedInstanceInfo, ScreenshotInfo, Session, UiClickResult, UiDragResult, UiDumpPage,
};
pub use types::{
    AudioConfig, CursorInfo, FdFlags, GuiSize, HostEvent, KeyModifier, LoopCommand, MouseButton,
    NoteExprKind, ParamInfo, ParamListPage, ParamReadout, ParamValue, PluginDescriptor,
    PluginFormat, Region, TimerId, TransportState, X11ParentHandle,
};
pub use visual::{ImageBuffer, PixelDiffResult, ScreenshotStore, pixel_diff};

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// Minimal deterministic sine-wave mock plugin for unit-testing AudioEngine & Session.
    struct SineMockPlugin {
        active: bool,
        sample_rate: f64,
        phase: f64,
        freq_hz: f64,
        gain: f64,
        gate: bool,
        bend_semitones: f64,
    }

    impl SineMockPlugin {
        fn new() -> Self {
            Self {
                active: false,
                sample_rate: 48_000.0,
                phase: 0.0,
                freq_hz: 440.0,
                gain: 0.5,
                gate: false,
                bend_semitones: 0.0,
            }
        }
    }

    impl PluginBackend for SineMockPlugin {
        fn descriptor(&self) -> PluginDescriptor {
            PluginDescriptor {
                id: "org.pluginchamber.mock.sine".into(),
                name: "Mock Sine".into(),
                vendor: "pluginchamber".into(),
                version: "0.1.0".into(),
                format: PluginFormat::Mock,
                description: "Test sine synth".into(),
                features: vec!["instrument".into()],
            }
        }

        fn list_params(&self) -> Vec<ParamInfo> {
            vec![ParamInfo {
                id: "gain".into(),
                name: "Gain".into(),
                module: "Main".into(),
                min_value: 0.0,
                max_value: 1.0,
                default_value: 0.5,
                is_automatable: true,
                is_stepped: false,
                is_readonly: false,
                is_hidden: false,
                is_modulatable: true,
            }]
        }

        fn get_param_value(&mut self, param_id: &str) -> Result<f64, HostError> {
            if param_id == "gain" {
                Ok(self.gain)
            } else {
                Err(HostError::ParamNotFound(param_id.into()))
            }
        }

        fn set_param_value(&mut self, param_id: &str, value: f64) -> Result<(), HostError> {
            if param_id == "gain" {
                self.gain = value.clamp(0.0, 1.0);
                Ok(())
            } else {
                Err(HostError::ParamNotFound(param_id.into()))
            }
        }

        fn format_param_value(&mut self, _param_id: &str, value: f64) -> Result<String, HostError> {
            Ok(format!("{:.1}%", value * 100.0))
        }

        fn parse_param_text(&mut self, _param_id: &str, text: &str) -> Result<f64, HostError> {
            let trimmed = text.trim().trim_end_matches('%');
            let v: f64 = trimmed
                .parse()
                .map_err(|e| HostError::InvalidArgument(format!("bad number: {e}")))?;
            Ok((v / 100.0).clamp(0.0, 1.0))
        }

        fn activate(&mut self, config: AudioConfig) -> Result<(), HostError> {
            self.sample_rate = config.sample_rate;
            self.active = true;
            Ok(())
        }

        fn deactivate(&mut self) -> Result<(), HostError> {
            self.active = false;
            Ok(())
        }

        fn is_active(&self) -> bool {
            self.active
        }

        fn process_block(
            &mut self,
            input: &[&[f32]],
            output: &mut [&mut [f32]],
            events: &[HostEvent],
            _transport: TransportState,
        ) -> Result<(), HostError> {
            let frames = output.first().map(|c| c.len()).unwrap_or(0);
            let mut ev_idx = 0usize;
            for i in 0..frames {
                while ev_idx < events.len() && events[ev_idx].sample_offset() as usize <= i {
                    match &events[ev_idx] {
                        HostEvent::NoteOn { note, .. } => {
                            self.freq_hz = 440.0 * 2.0f64.powf((*note as f64 - 69.0) / 12.0);
                            self.gate = true;
                        }
                        HostEvent::NoteOff { .. } => {
                            self.gate = false;
                        }
                        HostEvent::MidiPitchBend { value_bipolar, .. } => {
                            self.bend_semitones = (*value_bipolar as f64) * 48.0;
                        }
                        HostEvent::ParamAutomate {
                            param_id,
                            plain_value,
                            ..
                        } if param_id == "gain" => {
                            self.gain = plain_value.clamp(0.0, 1.0);
                        }
                        _ => {}
                    }
                    ev_idx += 1;
                }
                let eff_freq = self.freq_hz * 2.0f64.powf(self.bend_semitones / 12.0);
                let osc = if self.gate {
                    let s = (self.phase * std::f64::consts::TAU).sin() * self.gain;
                    self.phase = (self.phase + eff_freq / self.sample_rate).fract();
                    s as f32
                } else {
                    0.0
                };
                for (ch_idx, ch) in output.iter_mut().enumerate() {
                    let in_s = input
                        .get(ch_idx)
                        .and_then(|c| c.get(i))
                        .copied()
                        .unwrap_or(0.0);
                    ch[i] = osc + in_s * (self.gain as f32);
                }
            }
            Ok(())
        }

        fn save_state(&mut self) -> Result<Vec<u8>, HostError> {
            Ok(self.gain.to_le_bytes().to_vec())
        }

        fn load_state(&mut self, bytes: &[u8]) -> Result<(), HostError> {
            let arr: [u8; 8] = bytes
                .try_into()
                .map_err(|_| HostError::StateError("expected 8 bytes".into()))?;
            self.gain = f64::from_le_bytes(arr);
            Ok(())
        }

        fn gui_open(
            &mut self,
            _parent: X11ParentHandle,
            _scale: f64,
        ) -> Result<GuiSize, HostError> {
            Ok(GuiSize {
                width: 640,
                height: 480,
            })
        }

        fn gui_resize(&mut self, width: u32, height: u32) -> Result<GuiSize, HostError> {
            Ok(GuiSize { width, height })
        }

        fn gui_close(&mut self) -> Result<(), HostError> {
            Ok(())
        }
    }

    struct MockLoader;
    impl PluginLoader for MockLoader {
        fn load(
            &self,
            _path: &Path,
            _plugin_id: Option<&str>,
        ) -> Result<Box<dyn PluginBackend>, HostError> {
            Ok(Box::new(SineMockPlugin::new()))
        }
    }

    #[test]
    fn test_audio_stats_and_mpe_pitch_shift() {
        let mut session = Session::new(Box::new(MockLoader), None);
        session
            .load_plugin(Path::new("mock.clap"), Some("synth".into()), None)
            .unwrap();

        // A4 (440 Hz) + 2 semitones MPE pitch bend -> B4 (~493.88 Hz)
        session
            .send_mpe_note(
                Some("synth"),
                2,
                69,
                0.9,
                2.0,
                48.0,
                0.5,
                0.7,
                None,
                Some(1),
            )
            .unwrap();
        let stats = session
            .advance_audio(Some("synth"), 250.0, Some(120.0), Some(true))
            .unwrap();

        assert!(stats.is_finite);
        assert!(!stats.is_silent);
        let f0 = stats.fundamental_hz.expect("fundamental frequency");
        assert!(
            (f0 - 493.88).abs() < 4.0,
            "expected ~493.88 Hz after +2st bend, got {f0:.2} Hz"
        );
    }

    #[test]
    fn test_param_ramp_state_and_scenario_roundtrip() {
        let mut session = Session::new(Box::new(MockLoader), None);
        session
            .load_plugin(Path::new("mock.clap"), Some("s1".into()), None)
            .unwrap();
        session.save_state(Some("s1"), Some("init".into())).unwrap();
        session
            .automate_ramp(
                Some("s1"),
                "gain",
                ParamValue::Normalized(0.1),
                ParamValue::Normalized(0.9),
                50.0,
            )
            .unwrap();
        session
            .step(Some("s1"), 60.0, Some(60.0), Some(false), None, None)
            .unwrap();

        let readout = session.get_param(Some("s1"), "gain").unwrap();
        assert!(
            (readout.plain - 0.9).abs() < 1e-3 && (readout.normalized - 0.9).abs() < 1e-3,
            "expected ramped gain ~0.9, got {readout:?}"
        );

        session.load_state(Some("s1"), Some("init")).unwrap();
        let restored = session.get_param(Some("s1"), "gain").unwrap();
        assert!((restored.plain - 0.5).abs() < 1e-6);

        let page = session
            .list_params(Some("s1"), Some("gain"), 0, 50)
            .unwrap();
        assert_eq!(page.total_count, 1);
        assert!(!page.truncated);

        // Verify deterministic sine input injection through FX path
        session
            .set_input_signal(
                Some("s1"),
                InputSignalSpec::Sine {
                    freq_hz: 1000.0,
                    level_db: -6.0,
                },
            )
            .unwrap();
        let fx_stats = session
            .advance_audio(Some("s1"), 100.0, None, None)
            .unwrap();
        assert!(fx_stats.is_finite && !fx_stats.is_silent);
        let fx_f0 = fx_stats.fundamental_hz.expect("sine input f0");
        assert!(
            (fx_f0 - 1000.0).abs() < 10.0,
            "expected ~1000 Hz, got {fx_f0}"
        );

        let tmp = std::env::temp_dir().join("pluginchamber_test_scenario.toml");
        let n_steps = session.export_scenario(&tmp, Some("test".into())).unwrap();
        assert!(n_steps >= 5);

        let parsed = Scenario::from_file(&tmp).unwrap();
        assert_eq!(parsed.steps.len(), n_steps);

        let mut replay = Session::new(Box::new(MockLoader), None);
        let report = replay.run_scenario(&parsed);
        assert!(report.passed, "replay failed: {report:?}");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn test_pixel_diff_and_png_encoding() {
        let mut a = vec![20u8; 4 * 4 * 4];
        let mut b = a.clone();
        // Change pixel (2, 1)
        let idx = (4 + 2) * 4;
        b[idx] = 220;
        b[idx + 1] = 100;
        b[idx + 2] = 50;
        // Ensure alpha is opaque
        for px in a.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        for px in b.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }

        let img_a = ImageBuffer::new(4, 4, a).unwrap();
        let img_b = ImageBuffer::new(4, 4, b).unwrap();
        assert!(img_a.is_uniform_color());
        assert!(!img_b.is_uniform_color());

        let diff = pixel_diff(&img_a, &img_b, None, 0).unwrap();
        assert_eq!(diff.changed_pixels, 1);
        assert_eq!(diff.total_pixels, 16);
        assert_eq!(diff.max_channel_diff, 200);
        assert_eq!(
            diff.changed_bbox,
            Some(Region {
                x: 2,
                y: 1,
                width: 1,
                height: 1
            })
        );

        let png_bytes = img_b.to_png_bytes().unwrap();
        assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    struct RecordingDisplayDriver {
        log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl DisplayDriver for RecordingDisplayDriver {
        fn create_window(
            &mut self,
            _instance_id: &str,
            _title: &str,
            _width: u32,
            _height: u32,
        ) -> Result<X11ParentHandle, HostError> {
            Ok(X11ParentHandle {
                window_id: 1,
                display_name: Some(":99".into()),
            })
        }

        fn resize_window(
            &mut self,
            _instance_id: &str,
            width: u32,
            height: u32,
        ) -> Result<GuiSize, HostError> {
            Ok(GuiSize { width, height })
        }

        fn window_size(&self, _instance_id: &str) -> Result<GuiSize, HostError> {
            Ok(GuiSize {
                width: 640,
                height: 480,
            })
        }

        fn destroy_window(
            &mut self,
            _instance_id: &str,
        ) -> Result<Option<ChildDetachTimeout>, HostError> {
            Ok(None)
        }

        fn apply_loop_command(
            &mut self,
            _instance_id: &str,
            _cmd: LoopCommand,
        ) -> Result<(), HostError> {
            Ok(())
        }

        fn clear_instance_loop_sources(&mut self, _instance_id: &str) {}

        fn pump(&mut self, duration_ms: u64) -> Result<Vec<DispatchedLoopEvent>, HostError> {
            self.log.lock().unwrap().push("pump".into());
            if duration_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(duration_ms));
            }
            Ok(Vec::new())
        }

        fn focus_window(&mut self, _instance_id: &str) -> Result<(), HostError> {
            self.log.lock().unwrap().push("focus".into());
            Ok(())
        }

        fn mouse_move(&mut self, _instance_id: &str, x: i32, y: i32) -> Result<(), HostError> {
            self.log.lock().unwrap().push(format!("move:{x},{y}"));
            Ok(())
        }

        fn mouse_button(
            &mut self,
            _instance_id: &str,
            x: i32,
            y: i32,
            _button: MouseButton,
            pressed: bool,
        ) -> Result<(), HostError> {
            let kind = if pressed { "down" } else { "up" };
            self.log.lock().unwrap().push(format!("{kind}:{x},{y}"));
            Ok(())
        }

        fn mouse_scroll(
            &mut self,
            _instance_id: &str,
            _x: i32,
            _y: i32,
            _delta_y: i32,
        ) -> Result<(), HostError> {
            Ok(())
        }

        fn key_press(
            &mut self,
            _instance_id: &str,
            _key: &str,
            _mods: &[KeyModifier],
        ) -> Result<(), HostError> {
            Ok(())
        }

        fn capture_window(
            &mut self,
            _instance_id: &str,
            _region: Option<Region>,
        ) -> Result<ImageBuffer, HostError> {
            ImageBuffer::new(1, 1, vec![0, 0, 0, 255])
        }

        fn get_cursor(&mut self, instance_id: Option<&str>) -> Result<CursorInfo, HostError> {
            self.log
                .lock()
                .unwrap()
                .push(format!("cursor:{}", instance_id.unwrap_or("none")));
            Ok(CursorInfo {
                name: Some("ew-resize".into()),
                serial: 42,
                x: 10,
                y: 20,
                root_x: 10,
                root_y: 20,
                width: 24,
                height: 24,
                xhot: 12,
                yhot: 12,
                image_hash: "0123456789abcdef".into(),
            })
        }
    }

    #[test]
    fn test_mouse_click_and_down_up_sequencing() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let display = RecordingDisplayDriver {
            log: std::sync::Arc::clone(&log),
        };
        let mut session = Session::new(Box::new(MockLoader), Some(Box::new(display)));
        session
            .load_plugin(Path::new("mock.clap"), Some("s1".into()), None)
            .unwrap();

        session
            .mouse_click(Some("s1"), 100, 200, MouseButton::Left)
            .unwrap();
        let click_events = std::mem::take(&mut *log.lock().unwrap());
        assert_eq!(
            click_events,
            vec![
                "focus",
                "move:100,200",
                "pump",
                "pump",
                "down:100,200",
                "pump",
                "pump",
                "up:100,200",
                "pump",
                "pump",
            ]
        );

        session
            .mouse_down(Some("s1"), 50, 60, MouseButton::Left)
            .unwrap();
        session
            .mouse_up(Some("s1"), 70, 80, MouseButton::Left)
            .unwrap();
        let split_events = std::mem::take(&mut *log.lock().unwrap());
        assert_eq!(
            split_events,
            vec![
                "focus",
                "move:50,60",
                "pump",
                "pump",
                "down:50,60",
                "pump",
                "pump",
                "move:70,80",
                "pump",
                "up:70,80",
                "pump",
                "pump",
            ]
        );

        session
            .mouse_drag(Some("s1"), 10, 20, 30, 40, 2, MouseButton::Left)
            .unwrap();
        let drag_events = std::mem::take(&mut *log.lock().unwrap());
        assert_eq!(
            drag_events,
            vec![
                "focus",
                "move:10,20",
                "pump",
                "pump",
                "down:10,20",
                "pump",
                "pump",
                "move:20,30",
                "pump",
                "move:30,40",
                "pump",
                "up:30,40",
                "pump",
                "pump",
            ]
        );

        let cursor = session.get_cursor(None).unwrap();
        assert_eq!(cursor.name.as_deref(), Some("ew-resize"));
        assert_eq!(cursor.serial, 42);
        assert!(session.get_cursor(Some("nonexistent")).is_err());
        let cursor_events = std::mem::take(&mut *log.lock().unwrap());
        assert_eq!(cursor_events, vec!["cursor:s1"]);
    }
}
