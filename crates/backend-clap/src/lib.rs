use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::io::Cursor;
use std::os::unix::io::RawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread::{self, JoinHandle};

use clack_extensions::audio_ports::{AudioPortInfoBuffer, PluginAudioPorts};
use clack_extensions::gui::{
    GuiApiType, GuiConfiguration, GuiSize as ClapGuiSize, HostGui, HostGuiImpl, PluginGui, Window,
};
use clack_extensions::log::{HostLog, HostLogImpl, LogSeverity};
use clack_extensions::params::{
    HostParams, HostParamsImplMainThread, HostParamsImplShared, ParamClearFlags, ParamInfoBuffer,
    ParamInfoFlags, ParamRescanFlags, PluginParams,
};
use clack_extensions::posix_fd::{
    FdFlags as ClapFdFlags, HostPosixFd, HostPosixFdImpl, PluginPosixFd,
};
use clack_extensions::state::{HostState, HostStateImpl, PluginState};
use clack_extensions::timer::{HostTimer, HostTimerImpl, PluginTimer, TimerId as ClapTimerId};
use clack_host::events::event_types::{
    MidiEvent, NoteExpressionEvent, NoteExpressionType, NoteOffEvent, NoteOnEvent, ParamValueEvent,
    TransportEvent, TransportFlags,
};
use clack_host::events::{EventFlags, Match};
use clack_host::prelude::*;
use clack_host::utils::{BeatTime, SecondsTime};
use host_core::{
    AudioConfig, FdFlags, GuiSize, HostError, HostEvent, LoopCommand, NoteExprKind, ParamInfo,
    PluginBackend, PluginDescriptor, PluginFormat, PluginLoader, TimerId, TransportState,
    X11ParentHandle,
};

type ClackHostError = clack_host::host::HostError;

struct ClapHostShared {
    pending_commands: Mutex<Vec<LoopCommand>>,
    callback_requested: AtomicBool,
    flush_requested: AtomicBool,
    params_rescan_requested: AtomicBool,
    next_timer_id: AtomicU32,
}

impl ClapHostShared {
    fn new() -> Self {
        Self {
            pending_commands: Mutex::new(Vec::new()),
            callback_requested: AtomicBool::new(false),
            flush_requested: AtomicBool::new(false),
            params_rescan_requested: AtomicBool::new(false),
            next_timer_id: AtomicU32::new(1),
        }
    }

    fn push_command(&self, cmd: LoopCommand) {
        if let Ok(mut q) = self.pending_commands.lock() {
            q.push(cmd);
        }
    }

    fn drain_commands(&self) -> Vec<LoopCommand> {
        self.pending_commands
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default()
    }
}

impl<'a> SharedHandler<'a> for ClapHostShared {
    fn request_restart(&self) {
        tracing::debug!("CLAP plugin requested restart");
    }

    fn request_process(&self) {
        tracing::trace!("CLAP plugin requested process");
    }

    fn request_callback(&self) {
        self.callback_requested.store(true, Ordering::Release);
    }
}

impl HostLogImpl for ClapHostShared {
    fn log(&self, severity: LogSeverity, message: &str) {
        match severity {
            LogSeverity::Debug => tracing::debug!(target: "clap_plugin", "{message}"),
            LogSeverity::Info => tracing::info!(target: "clap_plugin", "{message}"),
            LogSeverity::Warning => tracing::warn!(target: "clap_plugin", "{message}"),
            LogSeverity::Error
            | LogSeverity::Fatal
            | LogSeverity::HostMisbehaving
            | LogSeverity::PluginMisbehaving => {
                tracing::error!(target: "clap_plugin", "{message}")
            }
        }
    }
}

impl HostParamsImplShared for ClapHostShared {
    fn request_flush(&self) {
        self.flush_requested.store(true, Ordering::Release);
    }
}

impl HostGuiImpl for ClapHostShared {
    fn resize_hints_changed(&self) {}

    fn request_resize(&self, new_size: ClapGuiSize) -> Result<(), ClackHostError> {
        self.push_command(LoopCommand::ResizeParent {
            width: new_size.width,
            height: new_size.height,
        });
        Ok(())
    }

    fn request_show(&self) -> Result<(), ClackHostError> {
        Ok(())
    }

    fn request_hide(&self) -> Result<(), ClackHostError> {
        Ok(())
    }

    fn closed(&self, _was_destroyed: bool) {
        self.push_command(LoopCommand::GuiClosed);
    }
}

struct ClapHostMainThread<'a> {
    shared: &'a ClapHostShared,
}

impl<'a> MainThreadHandler<'a> for ClapHostMainThread<'a> {
    fn initialized(&self, _instance: InitializedPluginHandle<'a>) {}
}

impl<'a> HostParamsImplMainThread for ClapHostMainThread<'a> {
    fn rescan(&self, _flags: ParamRescanFlags) {
        self.shared
            .params_rescan_requested
            .store(true, Ordering::Release);
    }

    fn clear(&self, _param_id: ClapId, _flags: ParamClearFlags) {}
}

impl<'a> HostStateImpl for ClapHostMainThread<'a> {
    fn mark_dirty(&self) {}
}

impl<'a> HostTimerImpl for ClapHostMainThread<'a> {
    fn register_timer(&self, period_ms: u32) -> Result<ClapTimerId, ClackHostError> {
        let raw_id = self.shared.next_timer_id.fetch_add(1, Ordering::Relaxed);
        self.shared.push_command(LoopCommand::RegisterTimer {
            id: TimerId(raw_id),
            period_ms,
        });
        Ok(ClapTimerId(raw_id))
    }

    fn unregister_timer(&self, timer_id: ClapTimerId) -> Result<(), ClackHostError> {
        self.shared.push_command(LoopCommand::UnregisterTimer {
            id: TimerId(timer_id.0),
        });
        Ok(())
    }
}

impl<'a> HostPosixFdImpl for ClapHostMainThread<'a> {
    fn register_fd(&self, fd: RawFd, flags: ClapFdFlags) -> Result<(), ClackHostError> {
        self.shared.push_command(LoopCommand::RegisterFd {
            fd,
            interest: clap_fd_to_core(flags),
        });
        Ok(())
    }

    fn modify_fd(&self, fd: RawFd, flags: ClapFdFlags) -> Result<(), ClackHostError> {
        self.shared.push_command(LoopCommand::ModifyFd {
            fd,
            interest: clap_fd_to_core(flags),
        });
        Ok(())
    }

    fn unregister_fd(&self, fd: RawFd) -> Result<(), ClackHostError> {
        self.shared.push_command(LoopCommand::UnregisterFd { fd });
        Ok(())
    }
}

struct ClapHost;

impl HostHandlers for ClapHost {
    type Shared<'a> = ClapHostShared;
    type MainThread<'a> = ClapHostMainThread<'a>;
    type AudioProcessor<'a> = ();

    fn declare_extensions(builder: &mut HostExtensions<Self>, _shared: &Self::Shared<'_>) {
        builder
            .register::<HostLog>()
            .register::<HostParams>()
            .register::<HostState>()
            .register::<HostGui>()
            .register::<HostTimer>()
            .register::<HostPosixFd>();
    }
}

fn clap_fd_to_core(flags: ClapFdFlags) -> FdFlags {
    FdFlags {
        read: flags.contains(ClapFdFlags::READ),
        write: flags.contains(ClapFdFlags::WRITE),
        error: flags.contains(ClapFdFlags::ERROR),
        hangup: false,
    }
}

fn core_fd_to_clap(flags: FdFlags) -> ClapFdFlags {
    let mut out = ClapFdFlags::empty();
    if flags.read {
        out |= ClapFdFlags::READ;
    }
    if flags.write {
        out |= ClapFdFlags::WRITE;
    }
    if flags.error {
        out |= ClapFdFlags::ERROR;
    }
    out
}

/// Pre-resolved event passed across to the dedicated audio worker thread so the
/// audio thread never touches HashMaps or allocates strings.
enum AudioThreadEvent {
    NoteOn {
        sample_offset: u32,
        channel: u8,
        note: u8,
        velocity: f32,
        note_id: Option<i32>,
    },
    NoteOff {
        sample_offset: u32,
        channel: u8,
        note: u8,
        velocity: f32,
        note_id: Option<i32>,
    },
    MidiPitchBend {
        sample_offset: u32,
        channel: u8,
        value_bipolar: f32,
    },
    MidiCc {
        sample_offset: u32,
        channel: u8,
        cc: u8,
        value: f32,
    },
    ChannelPressure {
        sample_offset: u32,
        channel: u8,
        pressure: f32,
    },
    NoteExpression {
        sample_offset: u32,
        channel: u8,
        note: u8,
        note_id: Option<i32>,
        kind: NoteExprKind,
        value: f64,
    },
    ParamAutomate {
        sample_offset: u32,
        clap_id: ClapId,
        plain_value: f64,
    },
}

enum AudioWorkerCmd {
    Process {
        frames: usize,
        in_bufs: Vec<Vec<f32>>,
        out_bufs: Vec<Vec<f32>>,
        events: Vec<AudioThreadEvent>,
        transport: TransportState,
    },
    FlushActive {
        params_ext: PluginParams,
        param_change: Option<(ClapId, f64)>,
    },
    Shutdown,
}

enum AudioWorkerReply {
    Processed {
        in_bufs: Vec<Vec<f32>>,
        out_bufs: Vec<Vec<f32>>,
        result: Result<(), String>,
    },
    Flushed,
    Shutdown(StoppedPluginAudioProcessor<ClapHost>),
}

/// Dedicated parked audio worker thread guaranteeing `audio_thread != main_thread`
/// while remaining 100% deterministic (synchronous request/reply per block) and
/// zero-allocation inside `process()`.
struct ClapAudioWorker {
    cmd_tx: mpsc::SyncSender<AudioWorkerCmd>,
    reply_rx: mpsc::Receiver<AudioWorkerReply>,
    join_handle: Option<JoinHandle<()>>,
    /// Reusable ping-pong buffers owned on the main side between blocks.
    in_bufs: Vec<Vec<f32>>,
    out_bufs: Vec<Vec<f32>>,
}

impl ClapAudioWorker {
    fn spawn(
        stopped: StoppedPluginAudioProcessor<ClapHost>,
        config: AudioConfig,
    ) -> Result<Self, HostError> {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<AudioWorkerCmd>(1);
        let (reply_tx, reply_rx) = mpsc::sync_channel::<AudioWorkerReply>(1);
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), String>>(1);

        let block_size = config.block_size.max(1);
        let num_in = config.num_inputs;
        let num_out = config.num_outputs.max(1);

        let join_handle = thread::Builder::new()
            .name("pluginchamber-audio".into())
            .spawn(move || {
                let mut proc = match stopped.start_processing() {
                    Ok(started) => {
                        let _ = init_tx.send(Ok(()));
                        started
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(format!("CLAP start_processing failed: {e}")));
                        return;
                    }
                };

                // Pre-allocate all CLAP event and audio port structures ONCE before processing
                // so `process()` performs zero heap allocations (satisfies `assert_process_allocs`).
                let mut input_audio_ports = AudioPorts::with_capacity(num_in.max(1), 1);
                let mut output_audio_ports = AudioPorts::with_capacity(num_out.max(1), 1);
                let mut input_events = EventBuffer::with_capacity(256);
                let mut output_events = EventBuffer::with_capacity(256);

                let note_match = |note_id: Option<i32>| -> Match<u32> {
                    match note_id {
                        Some(id) if id >= 0 => Match::Specific(id as u32),
                        _ => Match::All,
                    }
                };

                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        AudioWorkerCmd::Process {
                            frames,
                            mut in_bufs,
                            mut out_bufs,
                            events,
                            transport,
                        } => {
                            input_events.clear();
                            output_events.clear();

                            for ev in &events {
                                match ev {
                                    AudioThreadEvent::NoteOn {
                                        sample_offset,
                                        channel,
                                        note,
                                        velocity,
                                        note_id,
                                    } => {
                                        let pckn = Pckn::new(
                                            0u16,
                                            *channel as u16,
                                            *note as u16,
                                            note_match(*note_id),
                                        );
                                        input_events.push(&NoteOnEvent::new(
                                            *sample_offset,
                                            pckn,
                                            *velocity as f64,
                                        ));
                                    }
                                    AudioThreadEvent::NoteOff {
                                        sample_offset,
                                        channel,
                                        note,
                                        velocity,
                                        note_id,
                                    } => {
                                        let pckn = Pckn::new(
                                            0u16,
                                            *channel as u16,
                                            *note as u16,
                                            note_match(*note_id),
                                        );
                                        input_events.push(&NoteOffEvent::new(
                                            *sample_offset,
                                            pckn,
                                            *velocity as f64,
                                        ));
                                    }
                                    AudioThreadEvent::MidiPitchBend {
                                        sample_offset,
                                        channel,
                                        value_bipolar,
                                    } => {
                                        let raw14 = (((value_bipolar.clamp(-1.0, 1.0) + 1.0)
                                            * 8191.5)
                                            .round()
                                            as u16)
                                            .min(16383);
                                        let lsb = (raw14 & 0x7f) as u8;
                                        let msb = ((raw14 >> 7) & 0x7f) as u8;
                                        let status = 0xE0 | (*channel & 0x0f);
                                        input_events.push(&MidiEvent::new(
                                            *sample_offset,
                                            0,
                                            [status, lsb, msb],
                                        ));
                                    }
                                    AudioThreadEvent::MidiCc {
                                        sample_offset,
                                        channel,
                                        cc,
                                        value,
                                    } => {
                                        let val7 = (value.clamp(0.0, 1.0) * 127.0).round() as u8;
                                        let status = 0xB0 | (*channel & 0x0f);
                                        input_events.push(&MidiEvent::new(
                                            *sample_offset,
                                            0,
                                            [status, *cc & 0x7f, val7],
                                        ));
                                    }
                                    AudioThreadEvent::ChannelPressure {
                                        sample_offset,
                                        channel,
                                        pressure,
                                    } => {
                                        let val7 = (pressure.clamp(0.0, 1.0) * 127.0).round() as u8;
                                        let status = 0xD0 | (*channel & 0x0f);
                                        input_events.push(&MidiEvent::new(
                                            *sample_offset,
                                            0,
                                            [status, val7, 0],
                                        ));
                                    }
                                    AudioThreadEvent::NoteExpression {
                                        sample_offset,
                                        channel,
                                        note,
                                        note_id,
                                        kind,
                                        value,
                                    } => {
                                        let expr_type = match kind {
                                            NoteExprKind::Volume => NoteExpressionType::Volume,
                                            NoteExprKind::Pan => NoteExpressionType::Pan,
                                            NoteExprKind::Tuning => NoteExpressionType::Tuning,
                                            NoteExprKind::Vibrato => NoteExpressionType::Vibrato,
                                            NoteExprKind::Expression => {
                                                NoteExpressionType::Expression
                                            }
                                            NoteExprKind::Brightness => {
                                                NoteExpressionType::Brightness
                                            }
                                            NoteExprKind::Pressure => NoteExpressionType::Pressure,
                                        };
                                        let pckn = Pckn::new(
                                            0u16,
                                            *channel as u16,
                                            *note as u16,
                                            note_match(*note_id),
                                        );
                                        input_events.push(&NoteExpressionEvent::new(
                                            *sample_offset,
                                            pckn,
                                            expr_type,
                                            *value,
                                        ));
                                    }
                                    AudioThreadEvent::ParamAutomate {
                                        sample_offset,
                                        clap_id,
                                        plain_value,
                                    } => {
                                        input_events.push(&ParamValueEvent::new(
                                            *sample_offset,
                                            *clap_id,
                                            Pckn::match_all(),
                                            *plain_value,
                                        ));
                                    }
                                }
                            }

                            let in_buffers = if in_bufs.is_empty() {
                                InputAudioBuffers::empty()
                            } else {
                                input_audio_ports.with_input_buffers([AudioPortBuffer {
                                    latency: 0,
                                    channels: AudioPortBufferType::f32_input_only(
                                        in_bufs
                                            .iter_mut()
                                            .map(|c| InputChannel::variable(&mut c[..frames])),
                                    ),
                                }])
                            };

                            let mut out_buffers =
                                output_audio_ports.with_output_buffers([AudioPortBuffer {
                                    latency: 0,
                                    channels: AudioPortBufferType::f32_output_only(
                                        out_bufs.iter_mut().map(|c| &mut c[..frames]),
                                    ),
                                }]);

                            let mut flags = TransportFlags::HAS_TEMPO
                                | TransportFlags::HAS_BEATS_TIMELINE
                                | TransportFlags::HAS_SECONDS_TIMELINE
                                | TransportFlags::HAS_TIME_SIGNATURE;
                            if transport.playing {
                                flags |= TransportFlags::IS_PLAYING;
                            }
                            let secs = if config.sample_rate > 0.0 {
                                transport.sample_position as f64 / config.sample_rate
                            } else {
                                0.0
                            };
                            let transport_ev = TransportEvent {
                                header: EventHeader::new_core(0, EventFlags::empty()),
                                flags,
                                song_pos_beats: BeatTime::from_float(transport.song_pos_beats),
                                song_pos_seconds: SecondsTime::from_float(secs),
                                tempo: transport.tempo_bpm,
                                tempo_inc: 0.0,
                                loop_start_beats: BeatTime::from_float(0.0),
                                loop_end_beats: BeatTime::from_float(0.0),
                                loop_start_seconds: SecondsTime::from_float(0.0),
                                loop_end_seconds: SecondsTime::from_float(0.0),
                                bar_start: BeatTime::from_float(transport.bar_start_beats),
                                bar_number: 0,
                                time_signature_numerator: transport.time_sig_num,
                                time_signature_denominator: transport.time_sig_den,
                            };

                            let in_ev = InputEvents::from_buffer(&input_events);
                            let mut out_ev = OutputEvents::from_buffer(&mut output_events);

                            let res = proc
                                .process(
                                    &in_buffers,
                                    &mut out_buffers,
                                    &in_ev,
                                    &mut out_ev,
                                    Some(transport.sample_position),
                                    Some(&transport_ev),
                                )
                                .map(|_| ())
                                .map_err(|e| format!("CLAP process failed: {e}"));

                            let _ = reply_tx.send(AudioWorkerReply::Processed {
                                in_bufs,
                                out_bufs,
                                result: res,
                            });
                        }
                        AudioWorkerCmd::FlushActive {
                            params_ext,
                            param_change,
                        } => {
                            input_events.clear();
                            output_events.clear();
                            if let Some((clap_id, val)) = param_change {
                                input_events.push(&ParamValueEvent::new(
                                    0,
                                    clap_id,
                                    Pckn::match_all(),
                                    val,
                                ));
                            }
                            let in_ev = InputEvents::from_buffer(&input_events);
                            let mut out_ev = OutputEvents::from_buffer(&mut output_events);
                            let mut audio_handle = proc.plugin_handle();
                            params_ext.flush_active(&mut audio_handle, &in_ev, &mut out_ev);
                            let _ = reply_tx.send(AudioWorkerReply::Flushed);
                        }
                        AudioWorkerCmd::Shutdown => {
                            let stopped = proc.stop_processing();
                            let _ = reply_tx.send(AudioWorkerReply::Shutdown(stopped));
                            break;
                        }
                    }
                }
            })
            .map_err(|e| HostError::AudioError(format!("failed to spawn audio worker: {e}")))?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                cmd_tx,
                reply_rx,
                join_handle: Some(join_handle),
                in_bufs: vec![vec![0.0f32; block_size]; num_in],
                out_bufs: vec![vec![0.0f32; block_size]; num_out],
            }),
            Ok(Err(msg)) => {
                let _ = join_handle.join();
                Err(HostError::AudioError(msg))
            }
            Err(_) => {
                let _ = join_handle.join();
                Err(HostError::AudioError(
                    "audio worker terminated during startup".into(),
                ))
            }
        }
    }

    fn process(
        &mut self,
        input: &[&[f32]],
        output: &mut [&mut [f32]],
        events: Vec<AudioThreadEvent>,
        transport: TransportState,
    ) -> Result<(), HostError> {
        let frames = output.first().map(|c| c.len()).unwrap_or(0);
        if frames == 0 {
            return Ok(());
        }

        // Prepare ping-pong buffers on main thread (no allocations on audio thread).
        let mut in_bufs = std::mem::take(&mut self.in_bufs);
        let mut out_bufs = std::mem::take(&mut self.out_bufs);

        for (ch_idx, dst) in in_bufs.iter_mut().enumerate() {
            if dst.len() < frames {
                dst.resize(frames, 0.0);
            }
            if let Some(src) = input.get(ch_idx) {
                dst[..frames].copy_from_slice(&src[..frames]);
            } else {
                dst[..frames].fill(0.0);
            }
        }
        for dst in out_bufs.iter_mut() {
            if dst.len() < frames {
                dst.resize(frames, 0.0);
            }
            dst[..frames].fill(0.0);
        }

        self.cmd_tx
            .send(AudioWorkerCmd::Process {
                frames,
                in_bufs,
                out_bufs,
                events,
                transport,
            })
            .map_err(|_| HostError::AudioError("audio worker channel closed".into()))?;

        match self.reply_rx.recv() {
            Ok(AudioWorkerReply::Processed {
                in_bufs,
                out_bufs,
                result,
            }) => {
                for (ch_idx, dst) in output.iter_mut().enumerate() {
                    if let Some(src) = out_bufs.get(ch_idx) {
                        dst[..frames].copy_from_slice(&src[..frames]);
                    }
                }
                self.in_bufs = in_bufs;
                self.out_bufs = out_bufs;
                result.map_err(HostError::AudioError)
            }
            _ => Err(HostError::AudioError("audio worker failed to reply".into())),
        }
    }

    fn flush_active(
        &mut self,
        params_ext: PluginParams,
        param_change: Option<(ClapId, f64)>,
    ) -> Result<(), HostError> {
        self.cmd_tx
            .send(AudioWorkerCmd::FlushActive {
                params_ext,
                param_change,
            })
            .map_err(|_| HostError::AudioError("audio worker channel closed".into()))?;
        match self.reply_rx.recv() {
            Ok(AudioWorkerReply::Flushed) => Ok(()),
            _ => Err(HostError::AudioError(
                "audio worker failed to reply to flush".into(),
            )),
        }
    }

    fn shutdown(mut self) -> Option<StoppedPluginAudioProcessor<ClapHost>> {
        let _ = self.cmd_tx.send(AudioWorkerCmd::Shutdown);
        let stopped = match self.reply_rx.recv() {
            Ok(AudioWorkerReply::Shutdown(s)) => Some(s),
            _ => None,
        };
        if let Some(jh) = self.join_handle.take() {
            let _ = jh.join();
        }
        stopped
    }
}

pub struct ClapBackend {
    // Field drop order matters: audio_worker -> instance -> _entry.
    audio_worker: Option<ClapAudioWorker>,
    instance: PluginInstance<ClapHost>,
    _entry: PluginEntry,
    descriptor: PluginDescriptor,
    params_cache: Vec<ParamInfo>,
    param_lookup: HashMap<String, ClapId>,
    audio_config: AudioConfig,
    inactive_input_events: EventBuffer,
    inactive_output_events: EventBuffer,
    gui_open: bool,
    gui_size: GuiSize,
}

impl ClapBackend {
    pub fn load(path: &Path, requested_plugin_id: Option<&str>) -> Result<Self, HostError> {
        // SAFETY: Loading a dynamic CLAP plugin library via clack-host.
        let entry = unsafe { PluginEntry::load(path) }
            .map_err(|e| HostError::LoadFailed(format!("{}: {e}", path.display())))?;

        let factory = entry
            .get_plugin_factory()
            .ok_or_else(|| HostError::LoadFailed("CLAP entry has no plugin factory".into()))?;

        let chosen = if let Some(req_id) = requested_plugin_id {
            factory
                .plugin_descriptors()
                .find(|d| d.id().and_then(|s| s.to_str().ok()) == Some(req_id))
                .ok_or_else(|| {
                    HostError::LoadFailed(format!(
                        "plugin id '{req_id}' not found in {}",
                        path.display()
                    ))
                })?
        } else {
            factory.plugin_descriptors().next().ok_or_else(|| {
                HostError::LoadFailed(format!("no plugins found in {}", path.display()))
            })?
        };

        let cstr_to_string = |opt: Option<&CStr>| -> String {
            opt.map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        };

        let clap_plugin_id = chosen
            .id()
            .ok_or_else(|| HostError::LoadFailed("CLAP descriptor missing plugin id".into()))?;

        let descriptor = PluginDescriptor {
            id: clap_plugin_id.to_string_lossy().into_owned(),
            name: cstr_to_string(chosen.name()),
            vendor: cstr_to_string(chosen.vendor()),
            version: cstr_to_string(chosen.version()),
            format: PluginFormat::Clap,
            description: cstr_to_string(chosen.description()),
            features: chosen
                .features()
                .map(|f| f.to_string_lossy().into_owned())
                .collect(),
        };

        let host_info = HostInfo::new(
            "pluginchamber",
            "pluginchamber",
            "https://github.com/jakehukkanen/pluginchamber",
            env!("CARGO_PKG_VERSION"),
        )
        .map_err(|e| HostError::LoadFailed(format!("HostInfo error: {e}")))?;

        let instance = PluginInstance::<ClapHost>::new(
            |_| ClapHostShared::new(),
            |shared| ClapHostMainThread { shared },
            &entry,
            clap_plugin_id,
            &host_info,
        )
        .map_err(|e| HostError::LoadFailed(format!("PluginInstance::new failed: {e}")))?;

        let mut backend = Self {
            audio_worker: None,
            instance,
            _entry: entry,
            descriptor,
            params_cache: Vec::new(),
            param_lookup: HashMap::new(),
            audio_config: AudioConfig::default(),
            inactive_input_events: EventBuffer::new(),
            inactive_output_events: EventBuffer::new(),
            gui_open: false,
            gui_size: GuiSize {
                width: 800,
                height: 600,
            },
        };
        backend.refresh_params();
        backend.detect_audio_ports();
        Ok(backend)
    }

    fn detect_audio_ports(&mut self) {
        let handle = self.instance.plugin_handle();
        let Some(ports_ext) = handle.get_extension::<PluginAudioPorts>() else {
            return;
        };

        let mut buf = AudioPortInfoBuffer::new();
        let in_count = ports_ext.count(&handle, true);
        let num_inputs = if in_count > 0 {
            ports_ext
                .get(&handle, 0, true, &mut buf)
                .map(|p| p.channel_count as usize)
                .unwrap_or(2)
        } else {
            0
        };

        let out_count = ports_ext.count(&handle, false);
        let num_outputs = if out_count > 0 {
            ports_ext
                .get(&handle, 0, false, &mut buf)
                .map(|p| p.channel_count as usize)
                .unwrap_or(2)
        } else {
            2
        };

        self.audio_config.num_inputs = num_inputs;
        self.audio_config.num_outputs = num_outputs.max(1);
    }

    fn refresh_params(&mut self) {
        self.params_cache.clear();
        self.param_lookup.clear();

        let handle = self.instance.plugin_handle();
        let Some(params_ext) = handle.get_extension::<PluginParams>() else {
            return;
        };

        let count = params_ext.count(&handle);
        let mut buf = ParamInfoBuffer::new();
        for idx in 0..count {
            if let Some(info) = params_ext.get_info(&handle, idx, &mut buf) {
                let id_str = info.id.get().to_string();
                let name = String::from_utf8_lossy(info.name).into_owned();
                let module = String::from_utf8_lossy(info.module).into_owned();
                let flags = info.flags;
                self.param_lookup.insert(id_str.clone(), info.id);
                self.param_lookup.entry(name.clone()).or_insert(info.id);
                self.param_lookup
                    .entry(name.to_ascii_lowercase())
                    .or_insert(info.id);
                if !module.is_empty() {
                    let full = format!("{module}/{name}");
                    self.param_lookup
                        .entry(full.to_ascii_lowercase())
                        .or_insert(info.id);
                }

                self.params_cache.push(ParamInfo {
                    id: id_str,
                    name,
                    module,
                    min_value: info.min_value,
                    max_value: info.max_value,
                    default_value: info.default_value,
                    is_automatable: flags.contains(ParamInfoFlags::IS_AUTOMATABLE),
                    is_stepped: flags.contains(ParamInfoFlags::IS_STEPPED),
                    is_readonly: flags.contains(ParamInfoFlags::IS_READONLY),
                    is_hidden: flags.contains(ParamInfoFlags::IS_HIDDEN),
                    is_modulatable: flags.contains(ParamInfoFlags::IS_MODULATABLE),
                });
            }
        }
    }

    fn resolve_param_id(&self, param_id: &str) -> Result<ClapId, HostError> {
        if let Some(&id) = self.param_lookup.get(param_id) {
            return Ok(id);
        }
        if let Some(&id) = self.param_lookup.get(&param_id.to_ascii_lowercase()) {
            return Ok(id);
        }
        if let Ok(num) = param_id.parse::<u32>()
            && let Some(id) = ClapId::from_raw(num)
        {
            return Ok(id);
        }
        Err(HostError::ParamNotFound(param_id.to_string()))
    }
}

impl Drop for ClapBackend {
    fn drop(&mut self) {
        if self.gui_open {
            let _ = self.gui_close();
        }
        if self.audio_worker.is_some() {
            let _ = self.deactivate();
        }
    }
}

impl PluginBackend for ClapBackend {
    fn descriptor(&self) -> PluginDescriptor {
        self.descriptor.clone()
    }

    fn preferred_audio_config(&self) -> AudioConfig {
        self.audio_config
    }

    fn list_params(&self) -> Vec<ParamInfo> {
        self.params_cache.clone()
    }

    fn get_param_value(&mut self, param_id: &str) -> Result<f64, HostError> {
        let clap_id = self.resolve_param_id(param_id)?;
        let handle = self.instance.plugin_handle();
        let params_ext = handle
            .get_extension::<PluginParams>()
            .ok_or_else(|| HostError::Unsupported("CLAP plugin does not support params".into()))?;
        params_ext
            .get_value(&handle, clap_id)
            .ok_or_else(|| HostError::ParamNotFound(param_id.to_string()))
    }

    fn set_param_value(&mut self, param_id: &str, value: f64) -> Result<(), HostError> {
        let clap_id = self.resolve_param_id(param_id)?;
        let params_ext = self
            .instance
            .plugin_handle()
            .get_extension::<PluginParams>()
            .ok_or_else(|| HostError::Unsupported("CLAP plugin does not support params".into()))?;

        if let Some(worker) = self.audio_worker.as_mut() {
            worker.flush_active(params_ext, Some((clap_id, value)))?;
        } else if let Some(mut inactive) = self.instance.inactive_plugin_handle() {
            self.inactive_input_events.clear();
            self.inactive_output_events.clear();
            self.inactive_input_events.push(&ParamValueEvent::new(
                0,
                clap_id,
                Pckn::match_all(),
                value,
            ));
            let input = InputEvents::from_buffer(&self.inactive_input_events);
            let mut output = OutputEvents::from_buffer(&mut self.inactive_output_events);
            params_ext.flush(&mut inactive, &input, &mut output);
        }
        Ok(())
    }

    fn format_param_value(&mut self, param_id: &str, value: f64) -> Result<String, HostError> {
        let clap_id = self.resolve_param_id(param_id)?;
        let handle = self.instance.plugin_handle();
        let Some(params_ext) = handle.get_extension::<PluginParams>() else {
            return Ok(format!("{value:.4}"));
        };
        let mut buf = [0u8; 256];
        match params_ext.value_to_text(&handle, clap_id, value, &mut buf) {
            Ok(slice) => Ok(String::from_utf8_lossy(slice).into_owned()),
            Err(_) => Ok(format!("{value:.4}")),
        }
    }

    fn parse_param_text(&mut self, param_id: &str, text: &str) -> Result<f64, HostError> {
        let clap_id = self.resolve_param_id(param_id)?;
        let handle = self.instance.plugin_handle();
        if let Some(params_ext) = handle.get_extension::<PluginParams>()
            && let Ok(cstr) = CString::new(text)
            && let Some(val) = params_ext.text_to_value(&handle, clap_id, &cstr)
        {
            return Ok(val);
        }
        text.trim()
            .parse::<f64>()
            .map_err(|e| HostError::InvalidArgument(format!("cannot parse '{text}': {e}")))
    }

    fn activate(&mut self, config: AudioConfig) -> Result<(), HostError> {
        if self.audio_worker.is_some() {
            self.deactivate()?;
        }
        self.audio_config = config;
        let clap_cfg = PluginAudioConfiguration {
            sample_rate: config.sample_rate,
            min_frames_count: 1,
            max_frames_count: config.block_size.max(1) as u32,
        };
        let stopped = self
            .instance
            .activate(|_, _| (), clap_cfg)
            .map_err(|e| HostError::AudioError(format!("CLAP activate failed: {e}")))?;
        let worker = ClapAudioWorker::spawn(stopped, config)?;
        self.audio_worker = Some(worker);
        Ok(())
    }

    fn deactivate(&mut self) -> Result<(), HostError> {
        if let Some(worker) = self.audio_worker.take()
            && let Some(stopped) = worker.shutdown()
        {
            self.instance.deactivate(stopped);
        }
        Ok(())
    }

    fn is_active(&self) -> bool {
        self.audio_worker.is_some()
    }

    fn process_block(
        &mut self,
        input: &[&[f32]],
        output: &mut [&mut [f32]],
        events: &[HostEvent],
        transport: TransportState,
    ) -> Result<(), HostError> {
        let mut resolved = Vec::with_capacity(events.len());
        for ev in events {
            match ev {
                HostEvent::NoteOn {
                    sample_offset,
                    channel,
                    note,
                    velocity,
                    note_id,
                } => resolved.push(AudioThreadEvent::NoteOn {
                    sample_offset: *sample_offset,
                    channel: *channel,
                    note: *note,
                    velocity: *velocity,
                    note_id: *note_id,
                }),
                HostEvent::NoteOff {
                    sample_offset,
                    channel,
                    note,
                    velocity,
                    note_id,
                } => resolved.push(AudioThreadEvent::NoteOff {
                    sample_offset: *sample_offset,
                    channel: *channel,
                    note: *note,
                    velocity: *velocity,
                    note_id: *note_id,
                }),
                HostEvent::MidiPitchBend {
                    sample_offset,
                    channel,
                    value_bipolar,
                } => resolved.push(AudioThreadEvent::MidiPitchBend {
                    sample_offset: *sample_offset,
                    channel: *channel,
                    value_bipolar: *value_bipolar,
                }),
                HostEvent::MidiCc {
                    sample_offset,
                    channel,
                    cc,
                    value,
                } => resolved.push(AudioThreadEvent::MidiCc {
                    sample_offset: *sample_offset,
                    channel: *channel,
                    cc: *cc,
                    value: *value,
                }),
                HostEvent::ChannelPressure {
                    sample_offset,
                    channel,
                    pressure,
                } => resolved.push(AudioThreadEvent::ChannelPressure {
                    sample_offset: *sample_offset,
                    channel: *channel,
                    pressure: *pressure,
                }),
                HostEvent::NoteExpression {
                    sample_offset,
                    channel,
                    note,
                    note_id,
                    kind,
                    value,
                } => resolved.push(AudioThreadEvent::NoteExpression {
                    sample_offset: *sample_offset,
                    channel: *channel,
                    note: *note,
                    note_id: *note_id,
                    kind: *kind,
                    value: *value,
                }),
                HostEvent::ParamAutomate {
                    sample_offset,
                    param_id,
                    plain_value,
                } => {
                    if let Ok(clap_id) = self.resolve_param_id(param_id) {
                        resolved.push(AudioThreadEvent::ParamAutomate {
                            sample_offset: *sample_offset,
                            clap_id,
                            plain_value: *plain_value,
                        });
                    }
                }
            }
        }

        let worker = self
            .audio_worker
            .as_mut()
            .ok_or_else(|| HostError::AudioError("CLAP audio worker is not active".into()))?;
        worker.process(input, output, resolved, transport)
    }

    fn save_state(&mut self) -> Result<Vec<u8>, HostError> {
        let handle = self.instance.plugin_handle();
        let state_ext = handle
            .get_extension::<PluginState>()
            .ok_or_else(|| HostError::Unsupported("CLAP plugin does not support state".into()))?;
        let mut bytes = Vec::new();
        state_ext
            .save(&handle, &mut bytes)
            .map_err(|e| HostError::StateError(format!("CLAP state save failed: {e}")))?;
        Ok(bytes)
    }

    fn load_state(&mut self, bytes: &[u8]) -> Result<(), HostError> {
        {
            let handle = self.instance.plugin_handle();
            let state_ext = handle.get_extension::<PluginState>().ok_or_else(|| {
                HostError::Unsupported("CLAP plugin does not support state".into())
            })?;
            let mut cursor = Cursor::new(bytes);
            state_ext
                .load(&handle, &mut cursor)
                .map_err(|e| HostError::StateError(format!("CLAP state load failed: {e}")))?;
        }
        // Workaround for upstream `nih-plug` omitting `host_params.rescan(VALUES)`
        // after `ext_state_load`: proactively refresh parameter metadata/values.
        self.refresh_params();
        if let Some(params_ext) = self
            .instance
            .plugin_handle()
            .get_extension::<PluginParams>()
        {
            if let Some(worker) = self.audio_worker.as_mut() {
                let _ = worker.flush_active(params_ext, None);
            } else if let Some(mut inactive) = self.instance.inactive_plugin_handle() {
                self.inactive_input_events.clear();
                self.inactive_output_events.clear();
                let input = InputEvents::from_buffer(&self.inactive_input_events);
                let mut output = OutputEvents::from_buffer(&mut self.inactive_output_events);
                params_ext.flush(&mut inactive, &input, &mut output);
            }
        }
        Ok(())
    }

    fn gui_open(&mut self, parent: X11ParentHandle, scale: f64) -> Result<GuiSize, HostError> {
        let handle = self.instance.plugin_handle();
        let gui_ext = handle
            .get_extension::<PluginGui>()
            .ok_or_else(|| HostError::Unsupported("CLAP plugin does not support GUI".into()))?;

        let cfg = GuiConfiguration {
            api_type: GuiApiType::X11,
            is_floating: false,
        };
        if !gui_ext.is_api_supported(&handle, cfg) {
            return Err(HostError::Unsupported(
                "CLAP plugin does not support embedded X11 GUI".into(),
            ));
        }

        gui_ext
            .create(&handle, cfg)
            .map_err(|e| HostError::GuiError(format!("CLAP gui.create failed: {e}")))?;
        self.gui_open = true;

        let _ = gui_ext.set_scale(&handle, scale);
        let size = gui_ext.get_size(&handle).unwrap_or(ClapGuiSize {
            width: 800,
            height: 600,
        });

        let window = Window::from_x11_handle(parent.window_id as _);
        // SAFETY: `parent.window_id` is a valid mapped X11 window owned by X11Driver until gui_close().
        unsafe {
            gui_ext
                .set_parent(&handle, window)
                .map_err(|e| HostError::GuiError(format!("CLAP gui.set_parent failed: {e}")))?;
        }
        // Many embedded CLAP plugins (including all `nih-plug` plugins) map their child
        // window inside `set_parent` and return `false` from `gui.show()` because they
        // do not support separate show/hide toggling. Treat `gui.show()` as best-effort.
        if let Err(e) = gui_ext.show(&handle) {
            tracing::debug!("CLAP gui.show returned error (non-fatal for embedded GUIs): {e}");
        }

        let final_size = gui_ext.get_size(&handle).unwrap_or(size);
        self.gui_size = GuiSize {
            width: final_size.width,
            height: final_size.height,
        };
        Ok(self.gui_size)
    }

    fn gui_resize(&mut self, width: u32, height: u32) -> Result<GuiSize, HostError> {
        let handle = self.instance.plugin_handle();
        let gui_ext = handle
            .get_extension::<PluginGui>()
            .ok_or_else(|| HostError::Unsupported("CLAP plugin does not support GUI".into()))?;

        let mut req = ClapGuiSize { width, height };
        if let Some(adjusted) = gui_ext.adjust_size(&handle, req) {
            req = adjusted;
        }
        gui_ext
            .set_size(&handle, req)
            .map_err(|e| HostError::GuiError(format!("CLAP gui.set_size failed: {e}")))?;
        self.gui_size = GuiSize {
            width: req.width,
            height: req.height,
        };
        Ok(self.gui_size)
    }

    fn gui_close(&mut self) -> Result<(), HostError> {
        if !self.gui_open {
            return Ok(());
        }
        let handle = self.instance.plugin_handle();
        if let Some(gui_ext) = handle.get_extension::<PluginGui>() {
            let _ = gui_ext.hide(&handle);
            gui_ext.destroy(&handle);
        }
        self.gui_open = false;
        Ok(())
    }

    fn poll_main_thread(&mut self) -> Vec<LoopCommand> {
        let (needs_cb, needs_flush, needs_rescan) = self.instance.access_shared_handler(|s| {
            (
                s.callback_requested.swap(false, Ordering::AcqRel),
                s.flush_requested.swap(false, Ordering::AcqRel),
                s.params_rescan_requested.swap(false, Ordering::AcqRel),
            )
        });
        if needs_cb {
            self.instance.call_on_main_thread_callback();
        }
        if needs_flush {
            let params_ext = self
                .instance
                .plugin_handle()
                .get_extension::<PluginParams>();
            if let Some(params_ext) = params_ext {
                if let Some(worker) = self.audio_worker.as_mut() {
                    let _ = worker.flush_active(params_ext, None);
                } else if let Some(mut inactive) = self.instance.inactive_plugin_handle() {
                    self.inactive_input_events.clear();
                    self.inactive_output_events.clear();
                    let input = InputEvents::from_buffer(&self.inactive_input_events);
                    let mut output = OutputEvents::from_buffer(&mut self.inactive_output_events);
                    params_ext.flush(&mut inactive, &input, &mut output);
                }
            }
        }
        if needs_rescan {
            self.refresh_params();
        }
        self.instance.access_shared_handler(|s| s.drain_commands())
    }

    fn on_timer(&mut self, timer_id: TimerId) {
        let handle = self.instance.plugin_handle();
        if let Some(timer_ext) = handle.get_extension::<PluginTimer>() {
            timer_ext.on_timer(&handle, ClapTimerId(timer_id.0));
        }
    }

    fn on_fd(&mut self, fd: i32, flags: FdFlags) {
        let handle = self.instance.plugin_handle();
        if let Some(fd_ext) = handle.get_extension::<PluginPosixFd>() {
            fd_ext.on_fd(&handle, fd, core_fd_to_clap(flags));
        }
    }
}

pub struct ClapPluginLoader;

impl PluginLoader for ClapPluginLoader {
    fn load(
        &self,
        path: &Path,
        plugin_id: Option<&str>,
    ) -> Result<Box<dyn PluginBackend>, HostError> {
        let backend = ClapBackend::load(path, plugin_id)?;
        Ok(Box::new(backend))
    }
}
