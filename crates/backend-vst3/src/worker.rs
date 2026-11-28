use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use host_core::{AudioConfig, HostError, NoteExprKind, TransportState};
use vst3::Steinberg::Vst::Event_::{EventFlags_, EventTypes_};
use vst3::Steinberg::Vst::ProcessContext_::StatesAndFlags_;
use vst3::Steinberg::Vst::{
    AudioBusBuffers, AudioBusBuffers__type0, Chord, Event, Event__type0, FrameRate,
    IAudioProcessor, IAudioProcessorTrait, IEventList, IParameterChanges, NoteExpressionTypeIDs_,
    NoteExpressionValueEvent, NoteOffEvent, NoteOnEvent, ParamID, PolyPressureEvent,
    ProcessContext, ProcessData, ProcessModes_, SymbolicSampleSizes_,
};
use vst3::Steinberg::{int16, int32, kResultOk};
use vst3::{ComPtr, ComWrapper};

use crate::audio_data::{Vst3EventList, Vst3ParameterChanges};

/// Pre-resolved event passed to the dedicated VST3 audio worker thread so the audio
/// thread never touches `HashMap`s or allocates strings.
pub enum Vst3AudioEvent {
    NoteOn {
        sample_offset: u32,
        channel: u8,
        note: u8,
        velocity: f32,
        note_id: i32,
    },
    NoteOff {
        sample_offset: u32,
        channel: u8,
        note: u8,
        velocity: f32,
        note_id: i32,
    },
    PolyPressure {
        sample_offset: u32,
        channel: u8,
        note: u8,
        pressure: f32,
        note_id: i32,
    },
    NoteExpression {
        sample_offset: u32,
        note_id: i32,
        kind: NoteExprKind,
        value: f64,
    },
    ParamNormalized {
        sample_offset: u32,
        param_id: ParamID,
        value_normalized: f64,
    },
}

enum WorkerCmd {
    Process {
        frames: usize,
        in_bufs: Vec<Vec<f32>>,
        out_bufs: Vec<Vec<f32>>,
        out_param_updates: Vec<(ParamID, f64)>,
        events: Vec<Vst3AudioEvent>,
        transport: TransportState,
    },
    Shutdown,
}

enum WorkerReply {
    Processed {
        in_bufs: Vec<Vec<f32>>,
        out_bufs: Vec<Vec<f32>>,
        out_param_updates: Vec<(ParamID, f64)>,
        result: Result<(), String>,
    },
    Shutdown,
}

/// Dedicated parked audio worker thread for VST3 `IAudioProcessor::process()`.
///
/// Guarantees `audio_thread != main_thread`, synchronous request/reply determinism,
/// and zero heap allocations inside `processor.process()`.
pub struct Vst3AudioWorker {
    cmd_tx: mpsc::SyncSender<WorkerCmd>,
    reply_rx: mpsc::Receiver<WorkerReply>,
    join_handle: Option<JoinHandle<()>>,
    in_bufs: Vec<Vec<f32>>,
    out_bufs: Vec<Vec<f32>>,
    out_param_updates: Vec<(ParamID, f64)>,
}

impl Vst3AudioWorker {
    pub fn spawn(
        processor: ComPtr<IAudioProcessor>,
        config: AudioConfig,
    ) -> Result<Self, HostError> {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<WorkerCmd>(1);
        let (reply_tx, reply_rx) = mpsc::sync_channel::<WorkerReply>(1);
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), String>>(1);

        let block_size = config.block_size.max(1);
        let num_in = config.num_inputs;
        let num_out = config.num_outputs.max(1);

        let join_handle = thread::Builder::new()
            .name("pluginchamber-vst3-audio".into())
            .spawn(move || {
                // SAFETY: `processor` is a valid activated `IAudioProcessor` owned by this thread.
                let start_res = unsafe { processor.setProcessing(1) };
                // VST3 allows `kNotImplemented` from `setProcessing` for plugins that don't need it.
                if start_res != kResultOk && start_res != vst3::Steinberg::kNotImplemented {
                    let _ = init_tx.send(Err(format!(
                        "VST3 IAudioProcessor::setProcessing(true) failed: {start_res}"
                    )));
                    return;
                }
                let _ = init_tx.send(Ok(()));

                // Pre-allocate all COM event/parameter containers and channel pointer arrays ONCE
                // before processing so `process()` performs zero heap allocations.
                let input_params = ComWrapper::new(Vst3ParameterChanges::new());
                let output_params = ComWrapper::new(Vst3ParameterChanges::new());
                let input_events = ComWrapper::new(Vst3EventList::new());
                let output_events = ComWrapper::new(Vst3EventList::new());
                let mut in_ptrs: Vec<*mut f32> = Vec::with_capacity(num_in.max(1));
                let mut out_ptrs: Vec<*mut f32> = Vec::with_capacity(num_out.max(1));

                let in_params_ptr = input_params
                    .as_com_ref::<IParameterChanges>()
                    .map(|r| r.as_ptr())
                    .unwrap_or(std::ptr::null_mut());
                let out_params_ptr = output_params
                    .as_com_ref::<IParameterChanges>()
                    .map(|r| r.as_ptr())
                    .unwrap_or(std::ptr::null_mut());
                let in_events_ptr = input_events
                    .as_com_ref::<IEventList>()
                    .map(|r| r.as_ptr())
                    .unwrap_or(std::ptr::null_mut());
                let out_events_ptr = output_events
                    .as_com_ref::<IEventList>()
                    .map(|r| r.as_ptr())
                    .unwrap_or(std::ptr::null_mut());

                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        WorkerCmd::Process {
                            frames,
                            mut in_bufs,
                            mut out_bufs,
                            mut out_param_updates,
                            events,
                            transport,
                        } => {
                            // SAFETY: Exclusive single-thread access on the audio worker thread.
                            unsafe {
                                input_params.clear();
                                output_params.clear();
                                input_events.clear();
                                output_events.clear();
                            }

                            for ev in &events {
                                match *ev {
                                    Vst3AudioEvent::NoteOn {
                                        sample_offset,
                                        channel,
                                        note,
                                        velocity,
                                        note_id,
                                    } => {
                                        let vst_ev = Event {
                                            busIndex: 0,
                                            sampleOffset: sample_offset as int32,
                                            ppqPosition: transport.song_pos_beats,
                                            flags: EventFlags_::kIsLive as u16,
                                            r#type: EventTypes_::kNoteOnEvent as u16,
                                            __field0: Event__type0 {
                                                noteOn: NoteOnEvent {
                                                    channel: channel as int16,
                                                    pitch: note as int16,
                                                    tuning: 0.0,
                                                    velocity,
                                                    length: 0,
                                                    noteId: note_id,
                                                },
                                            },
                                        };
                                        // SAFETY: Exclusive single-thread access on the audio worker.
                                        unsafe {
                                            let _ = input_events.push_no_alloc(vst_ev);
                                        }
                                    }
                                    Vst3AudioEvent::NoteOff {
                                        sample_offset,
                                        channel,
                                        note,
                                        velocity,
                                        note_id,
                                    } => {
                                        let vst_ev = Event {
                                            busIndex: 0,
                                            sampleOffset: sample_offset as int32,
                                            ppqPosition: transport.song_pos_beats,
                                            flags: EventFlags_::kIsLive as u16,
                                            r#type: EventTypes_::kNoteOffEvent as u16,
                                            __field0: Event__type0 {
                                                noteOff: NoteOffEvent {
                                                    channel: channel as int16,
                                                    pitch: note as int16,
                                                    velocity,
                                                    noteId: note_id,
                                                    tuning: 0.0,
                                                },
                                            },
                                        };
                                        // SAFETY: Exclusive single-thread access on the audio worker.
                                        unsafe {
                                            let _ = input_events.push_no_alloc(vst_ev);
                                        }
                                    }
                                    Vst3AudioEvent::PolyPressure {
                                        sample_offset,
                                        channel,
                                        note,
                                        pressure,
                                        note_id,
                                    } => {
                                        let vst_ev = Event {
                                            busIndex: 0,
                                            sampleOffset: sample_offset as int32,
                                            ppqPosition: transport.song_pos_beats,
                                            flags: EventFlags_::kIsLive as u16,
                                            r#type: EventTypes_::kPolyPressureEvent as u16,
                                            __field0: Event__type0 {
                                                polyPressure: PolyPressureEvent {
                                                    channel: channel as int16,
                                                    pitch: note as int16,
                                                    pressure,
                                                    noteId: note_id,
                                                },
                                            },
                                        };
                                        // SAFETY: Exclusive single-thread access on the audio worker.
                                        unsafe {
                                            let _ = input_events.push_no_alloc(vst_ev);
                                        }
                                    }
                                    Vst3AudioEvent::NoteExpression {
                                        sample_offset,
                                        note_id,
                                        kind,
                                        value,
                                    } => {
                                        let type_id = match kind {
                                            NoteExprKind::Volume => {
                                                NoteExpressionTypeIDs_::kVolumeTypeID
                                            }
                                            NoteExprKind::Pan => NoteExpressionTypeIDs_::kPanTypeID,
                                            NoteExprKind::Tuning => {
                                                NoteExpressionTypeIDs_::kTuningTypeID
                                            }
                                            NoteExprKind::Vibrato => {
                                                NoteExpressionTypeIDs_::kVibratoTypeID
                                            }
                                            NoteExprKind::Expression => {
                                                NoteExpressionTypeIDs_::kExpressionTypeID
                                            }
                                            NoteExprKind::Brightness => {
                                                NoteExpressionTypeIDs_::kBrightnessTypeID
                                            }
                                            NoteExprKind::Pressure => {
                                                NoteExpressionTypeIDs_::kExpressionTypeID
                                            }
                                        };
                                        let vst_ev = Event {
                                            busIndex: 0,
                                            sampleOffset: sample_offset as int32,
                                            ppqPosition: transport.song_pos_beats,
                                            flags: EventFlags_::kIsLive as u16,
                                            r#type: EventTypes_::kNoteExpressionValueEvent as u16,
                                            __field0: Event__type0 {
                                                noteExpressionValue: NoteExpressionValueEvent {
                                                    typeId: type_id,
                                                    noteId: note_id,
                                                    value,
                                                },
                                            },
                                        };
                                        // SAFETY: Exclusive single-thread access on the audio worker.
                                        unsafe {
                                            let _ = input_events.push_no_alloc(vst_ev);
                                        }
                                    }
                                    Vst3AudioEvent::ParamNormalized {
                                        sample_offset,
                                        param_id,
                                        value_normalized,
                                    } => {
                                        // SAFETY: Exclusive single-thread access on the audio worker.
                                        unsafe {
                                            input_params.add_param_point(
                                                param_id,
                                                sample_offset as int32,
                                                value_normalized,
                                            );
                                        }
                                    }
                                }
                            }

                            in_ptrs.clear();
                            for ch in &mut in_bufs {
                                in_ptrs.push(ch.as_mut_ptr());
                            }
                            out_ptrs.clear();
                            for ch in &mut out_bufs {
                                out_ptrs.push(ch.as_mut_ptr());
                            }

                            let mut in_bus = AudioBusBuffers {
                                numChannels: in_ptrs.len() as int32,
                                silenceFlags: 0,
                                __field0: AudioBusBuffers__type0 {
                                    channelBuffers32: in_ptrs.as_mut_ptr(),
                                },
                            };
                            let mut out_bus = AudioBusBuffers {
                                numChannels: out_ptrs.len() as int32,
                                silenceFlags: 0,
                                __field0: AudioBusBuffers__type0 {
                                    channelBuffers32: out_ptrs.as_mut_ptr(),
                                },
                            };

                            let mut ctx_state = StatesAndFlags_::kTempoValid
                                | StatesAndFlags_::kProjectTimeMusicValid
                                | StatesAndFlags_::kBarPositionValid
                                | StatesAndFlags_::kTimeSigValid;
                            if transport.playing {
                                ctx_state |= StatesAndFlags_::kPlaying;
                            }
                            let mut ctx = ProcessContext {
                                state: ctx_state,
                                sampleRate: config.sample_rate,
                                projectTimeSamples: transport.sample_position as i64,
                                systemTime: 0,
                                continousTimeSamples: transport.sample_position as i64,
                                projectTimeMusic: transport.song_pos_beats,
                                barPositionMusic: transport.bar_start_beats,
                                cycleStartMusic: 0.0,
                                cycleEndMusic: 0.0,
                                tempo: transport.tempo_bpm,
                                timeSigNumerator: transport.time_sig_num as int32,
                                timeSigDenominator: transport.time_sig_den as int32,
                                chord: Chord {
                                    keyNote: 0,
                                    rootNote: 0,
                                    chordMask: 0,
                                },
                                smpteOffsetSubframes: 0,
                                frameRate: FrameRate {
                                    framesPerSecond: 30,
                                    flags: 0,
                                },
                                samplesToNextClock: 0,
                            };

                            let mut data = ProcessData {
                                processMode: ProcessModes_::kRealtime as int32,
                                symbolicSampleSize: SymbolicSampleSizes_::kSample32 as int32,
                                numSamples: frames as int32,
                                numInputs: if in_ptrs.is_empty() { 0 } else { 1 },
                                numOutputs: if out_ptrs.is_empty() { 0 } else { 1 },
                                inputs: if in_ptrs.is_empty() {
                                    std::ptr::null_mut()
                                } else {
                                    &mut in_bus
                                },
                                outputs: if out_ptrs.is_empty() {
                                    std::ptr::null_mut()
                                } else {
                                    &mut out_bus
                                },
                                inputParameterChanges: in_params_ptr,
                                outputParameterChanges: out_params_ptr,
                                inputEvents: in_events_ptr,
                                outputEvents: out_events_ptr,
                                processContext: &mut ctx,
                            };

                            // SAFETY: All pointers in `data` point to live buffers with at least
                            // `frames` samples and valid COM objects for the duration of `process`.
                            let status = unsafe { processor.process(&mut data) };
                            // SAFETY: Audio-thread exclusive access after `process()` returns.
                            unsafe {
                                output_params.collect_latest(&mut out_param_updates);
                            }
                            let result = if status == kResultOk {
                                Ok(())
                            } else {
                                Err(format!("VST3 IAudioProcessor::process failed: {status}"))
                            };

                            let _ = reply_tx.send(WorkerReply::Processed {
                                in_bufs,
                                out_bufs,
                                out_param_updates,
                                result,
                            });
                        }
                        WorkerCmd::Shutdown => {
                            // SAFETY: Stopping processing on the audio thread before exit.
                            unsafe {
                                let _ = processor.setProcessing(0);
                            }
                            let _ = reply_tx.send(WorkerReply::Shutdown);
                            break;
                        }
                    }
                }
            })
            .map_err(|e| {
                HostError::AudioError(format!("failed to spawn VST3 audio worker: {e}"))
            })?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                cmd_tx,
                reply_rx,
                join_handle: Some(join_handle),
                in_bufs: vec![vec![0.0f32; block_size]; num_in],
                out_bufs: vec![vec![0.0f32; block_size]; num_out],
                out_param_updates: Vec::with_capacity(64),
            }),
            Ok(Err(msg)) => {
                let _ = join_handle.join();
                Err(HostError::AudioError(msg))
            }
            Err(_) => {
                let _ = join_handle.join();
                Err(HostError::AudioError(
                    "VST3 audio worker terminated during startup".into(),
                ))
            }
        }
    }

    pub fn process(
        &mut self,
        input: &[&[f32]],
        output: &mut [&mut [f32]],
        events: Vec<Vst3AudioEvent>,
        transport: TransportState,
        out_param_sink: &mut Vec<(ParamID, f64)>,
    ) -> Result<(), HostError> {
        let frames = output.first().map(|c| c.len()).unwrap_or(0);

        let mut in_bufs = std::mem::take(&mut self.in_bufs);
        let mut out_bufs = std::mem::take(&mut self.out_bufs);
        let mut out_param_updates = std::mem::take(&mut self.out_param_updates);
        out_param_updates.clear();

        for (ch_idx, dst) in in_bufs.iter_mut().enumerate() {
            if dst.len() < frames {
                dst.resize(frames, 0.0);
            }
            if let Some(src) = input.get(ch_idx) {
                let copy_len = src.len().min(frames);
                dst[..copy_len].copy_from_slice(&src[..copy_len]);
                dst[copy_len..frames].fill(0.0);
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
            .send(WorkerCmd::Process {
                frames,
                in_bufs,
                out_bufs,
                out_param_updates,
                events,
                transport,
            })
            .map_err(|_| HostError::AudioError("VST3 audio worker channel closed".into()))?;

        match self.reply_rx.recv() {
            Ok(WorkerReply::Processed {
                in_bufs,
                out_bufs,
                out_param_updates,
                result,
            }) => {
                for (ch_idx, dst) in output.iter_mut().enumerate() {
                    if let Some(src) = out_bufs.get(ch_idx) {
                        dst[..frames].copy_from_slice(&src[..frames]);
                    }
                }
                out_param_sink.clear();
                out_param_sink.extend_from_slice(&out_param_updates);
                self.in_bufs = in_bufs;
                self.out_bufs = out_bufs;
                self.out_param_updates = out_param_updates;
                result.map_err(HostError::AudioError)
            }
            _ => Err(HostError::AudioError(
                "VST3 audio worker failed to reply".into(),
            )),
        }
    }

    pub fn shutdown(mut self) {
        let _ = self.cmd_tx.send(WorkerCmd::Shutdown);
        let _ = self.reply_rx.recv();
        if let Some(jh) = self.join_handle.take() {
            let _ = jh.join();
        }
    }
}
