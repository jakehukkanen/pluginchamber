use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginFormat {
    Clap,
    Vst3,
    Mock,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginDescriptor {
    pub id: String,
    pub name: String,
    pub vendor: String,
    pub version: String,
    pub format: PluginFormat,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub features: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParamInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub module: String,
    pub min_value: f64,
    pub max_value: f64,
    pub default_value: f64,
    #[serde(default)]
    pub is_automatable: bool,
    #[serde(default)]
    pub is_stepped: bool,
    #[serde(default)]
    pub is_readonly: bool,
    #[serde(default)]
    pub is_hidden: bool,
    #[serde(default)]
    pub is_modulatable: bool,
}

impl ParamInfo {
    /// Convert a [`ParamValue`] to this parameter's plain domain `[min_value, max_value]`.
    pub fn to_plain(&self, val: ParamValue) -> f64 {
        match val {
            ParamValue::Plain(v) => v.clamp(self.min_value, self.max_value),
            ParamValue::Normalized(n) => {
                let norm = n.clamp(0.0, 1.0);
                self.min_value + (self.max_value - self.min_value) * norm
            }
        }
    }

    /// Convert a plain value into normalized `0.0..=1.0` range for VST3 / cross-format parity.
    pub fn to_normalized(&self, plain: f64) -> f64 {
        let span = self.max_value - self.min_value;
        if span.abs() <= f64::EPSILON {
            0.0
        } else {
            ((plain - self.min_value) / span).clamp(0.0, 1.0)
        }
    }
}

/// Parameter value expressed either in the plugin's plain domain or normalized `0.0..=1.0`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "lowercase")]
pub enum ParamValue {
    Plain(f64),
    Normalized(f64),
}

/// Complete parameter readout returning plain, normalized, and plugin-formatted display values.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParamReadout {
    pub param_id: String,
    pub plain: f64,
    pub normalized: f64,
    pub formatted: String,
}

/// Paginated parameter listing response (prevents flooding MCP context on 1,000+ param plugins).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParamListPage {
    pub params: Vec<ParamInfo>,
    pub total_count: usize,
    pub offset: usize,
    pub limit: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct AudioConfig {
    pub sample_rate: f64,
    pub block_size: usize,
    pub num_inputs: usize,
    pub num_outputs: usize,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000.0,
            block_size: 256,
            num_inputs: 2,
            num_outputs: 2,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TransportState {
    pub playing: bool,
    pub tempo_bpm: f64,
    pub sample_position: u64,
    pub time_sig_num: u16,
    pub time_sig_den: u16,
    pub bar_start_beats: f64,
    pub song_pos_beats: f64,
}

impl Default for TransportState {
    fn default() -> Self {
        Self {
            playing: true,
            tempo_bpm: 120.0,
            sample_position: 0,
            time_sig_num: 4,
            time_sig_den: 4,
            bar_start_beats: 0.0,
            song_pos_beats: 0.0,
        }
    }
}

impl TransportState {
    pub fn advance(&mut self, samples: u64, sample_rate: f64) {
        self.sample_position = self.sample_position.saturating_add(samples);
        if self.playing && sample_rate > 0.0 && self.tempo_bpm > 0.0 {
            let secs = samples as f64 / sample_rate;
            let beats = secs * (self.tempo_bpm / 60.0);
            self.song_pos_beats += beats;
            let beats_per_bar = self.time_sig_num as f64 * (4.0 / self.time_sig_den.max(1) as f64);
            if beats_per_bar > 0.0 {
                self.bar_start_beats =
                    (self.song_pos_beats / beats_per_bar).floor() * beats_per_bar;
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoteExprKind {
    Volume,
    Pan,
    Tuning,
    Vibrato,
    Expression,
    Brightness,
    Pressure,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostEvent {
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
        /// Bipolar pitch bend in range `-1.0..=1.0`.
        value_bipolar: f32,
    },
    MidiCc {
        sample_offset: u32,
        channel: u8,
        cc: u8,
        /// Normalized CC value in range `0.0..=1.0`.
        value: f32,
    },
    ChannelPressure {
        sample_offset: u32,
        channel: u8,
        /// Pressure in range `0.0..=1.0`.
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
        param_id: String,
        plain_value: f64,
    },
}

impl HostEvent {
    pub fn sample_offset(&self) -> u32 {
        match self {
            HostEvent::NoteOn { sample_offset, .. }
            | HostEvent::NoteOff { sample_offset, .. }
            | HostEvent::MidiPitchBend { sample_offset, .. }
            | HostEvent::MidiCc { sample_offset, .. }
            | HostEvent::ChannelPressure { sample_offset, .. }
            | HostEvent::NoteExpression { sample_offset, .. }
            | HostEvent::ParamAutomate { sample_offset, .. } => *sample_offset,
        }
    }

    pub fn with_sample_offset(&self, offset: u32) -> Self {
        let mut cloned = self.clone();
        match &mut cloned {
            HostEvent::NoteOn { sample_offset, .. }
            | HostEvent::NoteOff { sample_offset, .. }
            | HostEvent::MidiPitchBend { sample_offset, .. }
            | HostEvent::MidiCc { sample_offset, .. }
            | HostEvent::ChannelPressure { sample_offset, .. }
            | HostEvent::NoteExpression { sample_offset, .. }
            | HostEvent::ParamAutomate { sample_offset, .. } => *sample_offset = offset,
        }
        cloned
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct X11ParentHandle {
    pub window_id: u32,
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuiSize {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Active X11 cursor metadata returned by `DisplayDriver::get_cursor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorInfo {
    /// Cursor name reported by XFixes `GetCursorImageAndName` (e.g., `"left_ptr"`,
    /// `"hand2"`, `"ew-resize"`, `"grabbing"`), or `None` when the cursor is unnamed.
    pub name: Option<String>,
    /// XFixes cursor serial number (changes whenever the active cursor changes).
    pub serial: u32,
    /// Pointer X coordinate (window-local when an instance window is resolved, otherwise root).
    pub x: i32,
    /// Pointer Y coordinate (window-local when an instance window is resolved, otherwise root).
    pub y: i32,
    /// Root-window pointer X coordinate.
    pub root_x: i32,
    /// Root-window pointer Y coordinate.
    pub root_y: i32,
    /// Cursor sprite width in pixels.
    pub width: u16,
    /// Cursor sprite height in pixels.
    pub height: u16,
    /// Cursor hotspot X offset in pixels.
    pub xhot: u16,
    /// Cursor hotspot Y offset in pixels.
    pub yhot: u16,
    /// Deterministic 64-bit FNV-1a hex hash of the ARGB cursor sprite pixels, useful
    /// for comparing unnamed or glyph-font cursors.
    pub image_hash: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    #[default]
    Left,
    Middle,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyModifier {
    Shift,
    Ctrl,
    Alt,
    Super,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FdFlags {
    pub read: bool,
    pub write: bool,
    pub error: bool,
    pub hangup: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TimerId(pub u32);

/// Commands emitted by a plugin backend on the main thread that must be
/// synchronized with the host's unified `calloop` / X11 event loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopCommand {
    RegisterFd { fd: i32, interest: FdFlags },
    ModifyFd { fd: i32, interest: FdFlags },
    UnregisterFd { fd: i32 },
    RegisterTimer { id: TimerId, period_ms: u32 },
    UnregisterTimer { id: TimerId },
    ResizeParent { width: u32, height: u32 },
    GuiClosed,
}
