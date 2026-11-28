use std::path::Path;

use rustfft::{FftPlanner, num_complex::Complex};
use serde::{Deserialize, Serialize};

use crate::backend::PluginBackend;
use crate::error::HostError;
use crate::types::{AudioConfig, HostEvent, NoteExprKind, TransportState};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioStats {
    pub sample_rate: f64,
    pub channels: usize,
    pub total_frames: usize,
    pub duration_ms: f64,
    pub rms_db: f64,
    pub peak_db: f64,
    pub rms_linear: f64,
    pub peak_linear: f64,
    pub dc_offset: f64,
    pub nan_count: usize,
    pub inf_count: usize,
    pub is_finite: bool,
    pub is_silent: bool,
    pub fundamental_hz: Option<f64>,
    pub spectral_centroid_hz: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WavDumpInfo {
    pub path: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub total_frames: usize,
    pub duration_ms: f64,
}

fn default_sine_freq() -> f64 {
    440.0
}
fn default_level_db() -> f64 {
    -12.0
}
fn default_noise_seed() -> u64 {
    0x5EED_CAFE_1234_5678
}

/// Deterministic audio input generator specification for testing FX plugins.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum InputSignalSpec {
    #[default]
    Silence,
    Sine {
        #[serde(default = "default_sine_freq")]
        freq_hz: f64,
        #[serde(default = "default_level_db")]
        level_db: f64,
    },
    Noise {
        #[serde(default = "default_level_db")]
        level_db: f64,
        #[serde(default = "default_noise_seed")]
        seed: u64,
    },
    Impulse {
        #[serde(default)]
        level_db: f64,
        #[serde(default)]
        period_ms: Option<f64>,
    },
    Wav {
        path: String,
        #[serde(default)]
        looping: bool,
    },
}

struct InputSignalGenerator {
    spec: InputSignalSpec,
    phase: f64,
    rng_state: u64,
    sample_counter: u64,
    wav_channels: Vec<Vec<f32>>,
    wav_cursor: usize,
}

impl Default for InputSignalGenerator {
    fn default() -> Self {
        Self {
            spec: InputSignalSpec::Silence,
            phase: 0.0,
            rng_state: default_noise_seed(),
            sample_counter: 0,
            wav_channels: Vec::new(),
            wav_cursor: 0,
        }
    }
}

impl InputSignalGenerator {
    fn from_spec(spec: InputSignalSpec) -> Result<Self, HostError> {
        let mut generator = Self {
            rng_state: match &spec {
                InputSignalSpec::Noise { seed, .. } => (*seed).max(1),
                _ => default_noise_seed(),
            },
            spec: spec.clone(),
            phase: 0.0,
            sample_counter: 0,
            wav_channels: Vec::new(),
            wav_cursor: 0,
        };

        if let InputSignalSpec::Wav { path, .. } = &spec {
            let mut reader = hound::WavReader::open(path)
                .map_err(|e| HostError::AudioError(format!("failed to open WAV '{path}': {e}")))?;
            let wav_spec = reader.spec();
            let ch_count = (wav_spec.channels as usize).max(1);
            let mut channels = vec![Vec::new(); ch_count];

            match wav_spec.sample_format {
                hound::SampleFormat::Float => {
                    for (idx, s) in reader.samples::<f32>().enumerate() {
                        let val = s.map_err(|e| {
                            HostError::AudioError(format!("WAV float read error: {e}"))
                        })?;
                        channels[idx % ch_count].push(val);
                    }
                }
                hound::SampleFormat::Int => {
                    let scale = match wav_spec.bits_per_sample {
                        8 => i8::MAX as f32,
                        16 => i16::MAX as f32,
                        24 => ((1i32 << 23) - 1) as f32,
                        _ => i32::MAX as f32,
                    };
                    for (idx, s) in reader.samples::<i32>().enumerate() {
                        let val = s.map_err(|e| {
                            HostError::AudioError(format!("WAV int read error: {e}"))
                        })?;
                        channels[idx % ch_count].push((val as f32) / scale);
                    }
                }
            }
            generator.wav_channels = channels;
        }

        Ok(generator)
    }

    fn next_xorshift_f32(&mut self) -> f32 {
        // xorshift64* deterministic PRNG mapped to [-1.0, 1.0].
        let mut x = self.rng_state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng_state = x;
        let out = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        let unit = (out >> 40) as f64 / ((1u64 << 24) as f64);
        (unit * 2.0 - 1.0) as f32
    }

    fn fill(&mut self, buffers: &mut [Vec<f32>], frames: usize, sample_rate: f64) {
        if buffers.is_empty() || frames == 0 {
            return;
        }
        match &self.spec {
            InputSignalSpec::Silence => {
                for ch in buffers.iter_mut() {
                    ch[..frames].fill(0.0);
                }
            }
            InputSignalSpec::Sine { freq_hz, level_db } => {
                let amp = 10.0f64.powf(*level_db / 20.0);
                let step = if sample_rate > 0.0 {
                    *freq_hz / sample_rate
                } else {
                    0.0
                };
                for i in 0..frames {
                    let s = ((self.phase * std::f64::consts::TAU).sin() * amp) as f32;
                    self.phase = (self.phase + step).fract();
                    for ch in buffers.iter_mut() {
                        ch[i] = s;
                    }
                }
            }
            InputSignalSpec::Noise { level_db, .. } => {
                let amp = 10.0f64.powf(*level_db / 20.0) as f32;
                for i in 0..frames {
                    for ch in buffers.iter_mut() {
                        ch[i] = self.next_xorshift_f32() * amp;
                    }
                }
            }
            InputSignalSpec::Impulse {
                level_db,
                period_ms,
            } => {
                let amp = 10.0f64.powf(*level_db / 20.0) as f32;
                let period_samples = period_ms
                    .map(|ms| ((ms.max(0.0) / 1000.0) * sample_rate).round().max(1.0) as u64);
                for i in 0..frames {
                    let fire = match period_samples {
                        Some(p) => self.sample_counter.is_multiple_of(p),
                        None => self.sample_counter == 0,
                    };
                    let s = if fire { amp } else { 0.0 };
                    for ch in buffers.iter_mut() {
                        ch[i] = s;
                    }
                    self.sample_counter = self.sample_counter.saturating_add(1);
                }
            }
            InputSignalSpec::Wav { looping, .. } => {
                let wav_len = self.wav_channels.first().map(|c| c.len()).unwrap_or(0);
                let wav_ch = self.wav_channels.len();
                if wav_len == 0 || wav_ch == 0 {
                    for ch in buffers.iter_mut() {
                        ch[..frames].fill(0.0);
                    }
                    return;
                }
                let looping = *looping;
                for i in 0..frames {
                    if self.wav_cursor >= wav_len {
                        if looping {
                            self.wav_cursor = 0;
                        } else {
                            for ch in buffers.iter_mut() {
                                ch[i] = 0.0;
                            }
                            continue;
                        }
                    }
                    for (ch_idx, ch) in buffers.iter_mut().enumerate() {
                        let src_ch = ch_idx % wav_ch;
                        ch[i] = self.wav_channels[src_ch][self.wav_cursor];
                    }
                    self.wav_cursor += 1;
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
struct ScheduledEvent {
    sample_time: u64,
    event: HostEvent,
}

#[derive(Debug, Clone)]
struct ParamRamp {
    param_id: String,
    from: f64,
    to: f64,
    start_sample: u64,
    end_sample: u64,
    step_samples: u64,
    next_emit_sample: u64,
}

/// Deterministic offline audio clock, event scheduler, input generator, and PCM analyzer.
pub struct AudioEngine {
    config: AudioConfig,
    transport: TransportState,
    input_gen: InputSignalGenerator,
    scheduled_events: Vec<ScheduledEvent>,
    ramps: Vec<ParamRamp>,
    /// Captured planar output channels (`captured[ch][frame]`).
    captured: Vec<Vec<f32>>,
    /// Maximum frames retained in capture buffer (default: 60s at 48 kHz).
    max_capture_frames: usize,
}

impl AudioEngine {
    pub fn new(config: AudioConfig) -> Self {
        let captured = vec![Vec::new(); config.num_outputs.max(1)];
        Self {
            config,
            transport: TransportState::default(),
            input_gen: InputSignalGenerator::default(),
            scheduled_events: Vec::new(),
            ramps: Vec::new(),
            captured,
            max_capture_frames: (config.sample_rate as usize).saturating_mul(60).max(48_000),
        }
    }

    pub fn config(&self) -> AudioConfig {
        self.config
    }

    pub fn transport(&self) -> TransportState {
        self.transport
    }

    pub fn set_input_signal(&mut self, spec: InputSignalSpec) -> Result<(), HostError> {
        self.input_gen = InputSignalGenerator::from_spec(spec)?;
        Ok(())
    }

    pub fn reconfigure(&mut self, config: AudioConfig) {
        self.config = config;
        self.captured = vec![Vec::new(); config.num_outputs.max(1)];
        self.max_capture_frames = (config.sample_rate as usize).saturating_mul(60).max(48_000);
    }

    pub fn clear_capture(&mut self) {
        for ch in &mut self.captured {
            ch.clear();
        }
    }

    pub fn ms_to_samples(&self, ms: f64) -> u64 {
        ((ms.max(0.0) / 1000.0) * self.config.sample_rate).round() as u64
    }

    pub fn queue_event_at_offset_ms(&mut self, delay_ms: f64, event: HostEvent) {
        let sample_time = self.transport.sample_position + self.ms_to_samples(delay_ms);
        self.scheduled_events
            .push(ScheduledEvent { sample_time, event });
    }

    pub fn queue_note(
        &mut self,
        channel: u8,
        note: u8,
        velocity: f32,
        duration_ms: Option<f64>,
        note_id: Option<i32>,
    ) {
        let start = self.transport.sample_position;
        self.scheduled_events.push(ScheduledEvent {
            sample_time: start,
            event: HostEvent::NoteOn {
                sample_offset: 0,
                channel,
                note,
                velocity: velocity.clamp(0.0, 1.0),
                note_id,
            },
        });
        if let Some(dur) = duration_ms {
            let end = start + self.ms_to_samples(dur).max(1);
            self.scheduled_events.push(ScheduledEvent {
                sample_time: end,
                event: HostEvent::NoteOff {
                    sample_offset: 0,
                    channel,
                    note,
                    velocity: 0.0,
                    note_id,
                },
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn queue_mpe_note(
        &mut self,
        channel: u8,
        note: u8,
        velocity: f32,
        bend_semitones: f32,
        bend_range_semitones: f32,
        slide: f32,
        pressure: f32,
        duration_ms: Option<f64>,
        note_id: Option<i32>,
    ) {
        let start = self.transport.sample_position;
        let range = bend_range_semitones.abs().max(1.0);
        let bend_bipolar = (bend_semitones / range).clamp(-1.0, 1.0);

        self.scheduled_events.push(ScheduledEvent {
            sample_time: start,
            event: HostEvent::MidiPitchBend {
                sample_offset: 0,
                channel,
                value_bipolar: bend_bipolar,
            },
        });
        self.scheduled_events.push(ScheduledEvent {
            sample_time: start,
            event: HostEvent::MidiCc {
                sample_offset: 0,
                channel,
                cc: 74,
                value: slide.clamp(0.0, 1.0),
            },
        });
        self.scheduled_events.push(ScheduledEvent {
            sample_time: start,
            event: HostEvent::ChannelPressure {
                sample_offset: 0,
                channel,
                pressure: pressure.clamp(0.0, 1.0),
            },
        });
        self.scheduled_events.push(ScheduledEvent {
            sample_time: start,
            event: HostEvent::NoteOn {
                sample_offset: 0,
                channel,
                note,
                velocity: velocity.clamp(0.0, 1.0),
                note_id,
            },
        });

        if let Some(dur) = duration_ms {
            let end = start + self.ms_to_samples(dur).max(1);
            self.scheduled_events.push(ScheduledEvent {
                sample_time: end,
                event: HostEvent::NoteOff {
                    sample_offset: 0,
                    channel,
                    note,
                    velocity: 0.0,
                    note_id,
                },
            });
        }
    }

    pub fn queue_note_expression(
        &mut self,
        channel: u8,
        note: u8,
        note_id: Option<i32>,
        kind: NoteExprKind,
        value: f64,
        delay_ms: f64,
    ) {
        self.queue_event_at_offset_ms(
            delay_ms,
            HostEvent::NoteExpression {
                sample_offset: 0,
                channel,
                note,
                note_id,
                kind,
                value,
            },
        );
    }

    pub fn queue_param_automate(&mut self, param_id: String, plain_value: f64, delay_ms: f64) {
        self.queue_event_at_offset_ms(
            delay_ms,
            HostEvent::ParamAutomate {
                sample_offset: 0,
                param_id,
                plain_value,
            },
        );
    }

    pub fn queue_param_ramp(&mut self, param_id: String, from: f64, to: f64, duration_ms: f64) {
        let start = self.transport.sample_position;
        let len_samples = self.ms_to_samples(duration_ms);
        if len_samples == 0 {
            self.queue_param_automate(param_id, to, 0.0);
            return;
        }
        let step_samples = 32u64.min(len_samples.max(1));
        self.ramps.push(ParamRamp {
            param_id,
            from,
            to,
            start_sample: start,
            end_sample: start + len_samples,
            step_samples,
            next_emit_sample: start,
        });
    }

    /// Process `duration_ms` of deterministic audio through `backend` and append output
    /// into `segment_out` (planar channels), returning stats for this slice.
    pub fn advance_into(
        &mut self,
        backend: &mut dyn PluginBackend,
        duration_ms: f64,
        tempo_bpm: Option<f64>,
        playing: Option<bool>,
        mut segment_out: Option<&mut Vec<Vec<f32>>>,
    ) -> Result<AudioStats, HostError> {
        if duration_ms < 0.0 {
            return Err(HostError::InvalidArgument(
                "duration_ms must be non-negative".into(),
            ));
        }
        if let Some(bpm) = tempo_bpm {
            if bpm <= 0.0 {
                return Err(HostError::InvalidArgument(
                    "tempo_bpm must be positive".into(),
                ));
            }
            self.transport.tempo_bpm = bpm;
        }
        if let Some(p) = playing {
            self.transport.playing = p;
        }

        if !backend.is_active() {
            backend.activate(self.config)?;
        }

        let total_samples = self.ms_to_samples(duration_ms) as usize;
        let block_size = self.config.block_size.max(1);
        let num_in = self.config.num_inputs;
        let num_out = self.config.num_outputs.max(1);

        if self.captured.len() != num_out {
            self.captured = vec![Vec::new(); num_out];
        }
        if let Some(seg) = segment_out.as_deref_mut()
            && seg.len() != num_out
        {
            *seg = vec![Vec::new(); num_out];
        }

        let mut local_segment = vec![Vec::with_capacity(total_samples); num_out];
        let mut in_bufs: Vec<Vec<f32>> = vec![vec![0.0f32; block_size]; num_in];
        let mut out_bufs: Vec<Vec<f32>> = vec![vec![0.0f32; block_size]; num_out];

        let mut processed = 0usize;
        while processed < total_samples {
            let frames = (total_samples - processed).min(block_size);
            let block_start = self.transport.sample_position;
            let block_end = block_start + frames as u64;

            let mut block_events = self.drain_events_for_block(block_start, block_end);
            block_events.sort_by_key(|e| e.sample_offset());

            if num_in > 0 {
                self.input_gen
                    .fill(&mut in_bufs, frames, self.config.sample_rate);
            }
            for ch in &mut out_bufs {
                ch[..frames].fill(0.0);
            }

            let in_slices: Vec<&[f32]> = in_bufs.iter().map(|b| &b[..frames]).collect();
            let mut out_slices: Vec<&mut [f32]> =
                out_bufs.iter_mut().map(|b| &mut b[..frames]).collect();

            backend.process_block(&in_slices, &mut out_slices, &block_events, self.transport)?;

            for (ch_idx, buf) in out_bufs.iter().enumerate() {
                local_segment[ch_idx].extend_from_slice(&buf[..frames]);
                self.captured[ch_idx].extend_from_slice(&buf[..frames]);
                if let Some(seg) = segment_out.as_deref_mut() {
                    seg[ch_idx].extend_from_slice(&buf[..frames]);
                }
            }

            self.transport
                .advance(frames as u64, self.config.sample_rate);
            processed += frames;
        }

        for ch in &mut self.captured {
            if ch.len() > self.max_capture_frames {
                let excess = ch.len() - self.max_capture_frames;
                ch.drain(0..excess);
            }
        }

        Ok(analyze_audio(&local_segment, self.config.sample_rate))
    }

    pub fn advance(
        &mut self,
        backend: &mut dyn PluginBackend,
        duration_ms: f64,
        tempo_bpm: Option<f64>,
        playing: Option<bool>,
    ) -> Result<AudioStats, HostError> {
        self.advance_into(backend, duration_ms, tempo_bpm, playing, None)
    }

    fn drain_events_for_block(&mut self, block_start: u64, block_end: u64) -> Vec<HostEvent> {
        let mut out = Vec::new();

        let mut remaining = Vec::with_capacity(self.scheduled_events.len());
        for ev in self.scheduled_events.drain(..) {
            if ev.sample_time < block_end {
                let offset = ev.sample_time.saturating_sub(block_start) as u32;
                out.push(ev.event.with_sample_offset(offset));
            } else {
                remaining.push(ev);
            }
        }
        self.scheduled_events = remaining;

        let mut active_ramps = Vec::with_capacity(self.ramps.len());
        for mut ramp in self.ramps.drain(..) {
            while ramp.next_emit_sample < block_end {
                let t_sample = ramp.next_emit_sample.min(ramp.end_sample);
                let span = (ramp.end_sample - ramp.start_sample).max(1) as f64;
                let frac = ((t_sample - ramp.start_sample) as f64 / span).clamp(0.0, 1.0);
                let val = ramp.from + (ramp.to - ramp.from) * frac;
                let offset = t_sample.saturating_sub(block_start) as u32;
                out.push(HostEvent::ParamAutomate {
                    sample_offset: offset,
                    param_id: ramp.param_id.clone(),
                    plain_value: val,
                });

                if t_sample >= ramp.end_sample {
                    ramp.next_emit_sample = u64::MAX;
                    break;
                }
                let next = ramp.next_emit_sample.saturating_add(ramp.step_samples);
                ramp.next_emit_sample = next.min(ramp.end_sample);
            }
            if ramp.next_emit_sample != u64::MAX {
                active_ramps.push(ramp);
            }
        }
        self.ramps = active_ramps;

        out
    }

    pub fn stats(&self) -> AudioStats {
        analyze_audio(&self.captured, self.config.sample_rate)
    }

    pub fn dump_wav(&self, path: &Path) -> Result<WavDumpInfo, HostError> {
        let channels = self.captured.len();
        let total_frames = self.captured.first().map(|c| c.len()).unwrap_or(0);
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        let spec = hound::WavSpec {
            channels: channels as u16,
            sample_rate: self.config.sample_rate.round() as u32,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut writer = hound::WavWriter::create(path, spec)
            .map_err(|e| HostError::AudioError(format!("failed to create WAV: {e}")))?;

        for frame in 0..total_frames {
            for ch in &self.captured {
                let s = ch.get(frame).copied().unwrap_or(0.0);
                let safe = if s.is_finite() { s } else { 0.0 };
                writer.write_sample(safe).map_err(|e| {
                    HostError::AudioError(format!("failed to write WAV sample: {e}"))
                })?;
            }
        }
        writer
            .finalize()
            .map_err(|e| HostError::AudioError(format!("failed to finalize WAV: {e}")))?;

        Ok(WavDumpInfo {
            path: path.display().to_string(),
            sample_rate: spec.sample_rate,
            channels: spec.channels,
            total_frames,
            duration_ms: if self.config.sample_rate > 0.0 {
                (total_frames as f64 / self.config.sample_rate) * 1000.0
            } else {
                0.0
            },
        })
    }
}

pub fn analyze_audio(channels: &[Vec<f32>], sample_rate: f64) -> AudioStats {
    let num_channels = channels.len();
    let total_frames = channels.first().map(|c| c.len()).unwrap_or(0);
    let duration_ms = if sample_rate > 0.0 {
        (total_frames as f64 / sample_rate) * 1000.0
    } else {
        0.0
    };

    let mut nan_count = 0usize;
    let mut inf_count = 0usize;
    let mut sum_sq = 0.0f64;
    let mut sum = 0.0f64;
    let mut peak = 0.0f64;
    let mut finite_count = 0usize;

    for ch in channels {
        for &s in ch {
            if s.is_nan() {
                nan_count += 1;
            } else if s.is_infinite() {
                inf_count += 1;
            } else {
                let v = s as f64;
                sum += v;
                sum_sq += v * v;
                let abs = v.abs();
                if abs > peak {
                    peak = abs;
                }
                finite_count += 1;
            }
        }
    }

    let rms_linear = if finite_count > 0 {
        (sum_sq / finite_count as f64).sqrt()
    } else {
        0.0
    };
    let dc_offset = if finite_count > 0 {
        sum / finite_count as f64
    } else {
        0.0
    };

    let to_db = |amp: f64| -> f64 {
        if amp <= 1e-12 {
            -144.0
        } else {
            20.0 * amp.log10()
        }
    };

    let is_finite = nan_count == 0 && inf_count == 0;
    let is_silent = peak < 1e-6;

    let (fundamental_hz, spectral_centroid_hz) =
        if !is_silent && total_frames >= 256 && sample_rate > 0.0 {
            let mut mono = vec![0.0f32; total_frames];
            let inv_ch = 1.0 / (num_channels.max(1) as f32);
            for ch in channels {
                for (i, &s) in ch.iter().enumerate().take(total_frames) {
                    if s.is_finite() {
                        mono[i] += s * inv_ch;
                    }
                }
            }
            analyze_spectrum(&mono, sample_rate)
        } else {
            (None, None)
        };

    AudioStats {
        sample_rate,
        channels: num_channels,
        total_frames,
        duration_ms,
        rms_db: to_db(rms_linear),
        peak_db: to_db(peak),
        rms_linear,
        peak_linear: peak,
        dc_offset,
        nan_count,
        inf_count,
        is_finite,
        is_silent,
        fundamental_hz,
        spectral_centroid_hz,
    }
}

fn analyze_spectrum(mono: &[f32], sample_rate: f64) -> (Option<f64>, Option<f64>) {
    let max_n = 8192usize;
    let n = mono.len().min(max_n).next_power_of_two() / 2;
    let fft_len = if n >= 256 { n } else { return (None, None) };

    let start = mono.len().saturating_sub(fft_len);
    let slice = &mono[start..start + fft_len];

    let mut buffer: Vec<Complex<f32>> = slice
        .iter()
        .enumerate()
        .map(|(i, &x)| {
            let w =
                0.5 * (1.0 - (2.0 * std::f64::consts::PI * i as f64 / (fft_len - 1) as f64).cos());
            Complex::new((x as f64 * w) as f32, 0.0)
        })
        .collect();

    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(fft_len);
    fft.process(&mut buffer);

    let half = fft_len / 2;
    let bin_hz = sample_rate / fft_len as f64;

    let mut mags = vec![0.0f64; half];
    let mut mag_sum = 0.0f64;
    let mut weighted_freq_sum = 0.0f64;
    let mut peak_bin = 0usize;
    let mut peak_mag = 0.0f64;

    for (i, c) in buffer.iter().enumerate().take(half).skip(1) {
        let m = (c.re as f64).hypot(c.im as f64);
        mags[i] = m;
        mag_sum += m;
        weighted_freq_sum += m * (i as f64 * bin_hz);
        if m > peak_mag {
            peak_mag = m;
            peak_bin = i;
        }
    }

    let centroid = if mag_sum > 1e-9 {
        Some(weighted_freq_sum / mag_sum)
    } else {
        None
    };

    let fundamental = if peak_bin > 0 && peak_bin + 1 < half && peak_mag > 1e-6 {
        let alpha = mags[peak_bin - 1];
        let beta = mags[peak_bin];
        let gamma = mags[peak_bin + 1];
        let denom = alpha - 2.0 * beta + gamma;
        let delta = if denom.abs() > 1e-12 {
            0.5 * (alpha - gamma) / denom
        } else {
            0.0
        };
        Some(((peak_bin as f64) + delta.clamp(-0.5, 0.5)) * bin_hz)
    } else {
        None
    };

    (fundamental, centroid)
}
