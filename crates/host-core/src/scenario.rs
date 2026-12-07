use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::audio::InputSignalSpec;
use crate::error::HostError;
use crate::types::{KeyModifier, MouseButton, NoteExprKind, Region};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scenario {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub steps: Vec<ScenarioStep>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ScenarioStep {
    LoadPlugin {
        path: String,
        #[serde(default)]
        instance_id: Option<String>,
        #[serde(default)]
        plugin_id: Option<String>,
    },
    UnloadPlugin {
        #[serde(default)]
        instance_id: Option<String>,
    },
    SaveState {
        #[serde(default)]
        instance_id: Option<String>,
        slot: String,
    },
    LoadState {
        #[serde(default)]
        instance_id: Option<String>,
        slot: String,
    },
    SetParam {
        #[serde(default)]
        instance_id: Option<String>,
        param_id: String,
        #[serde(default)]
        value: Option<f64>,
        #[serde(default)]
        normalized: Option<f64>,
    },
    AutomateRamp {
        #[serde(default)]
        instance_id: Option<String>,
        param_id: String,
        from: f64,
        to: f64,
        #[serde(default)]
        normalized: bool,
        duration_ms: f64,
    },
    SetInputSignal {
        #[serde(default)]
        instance_id: Option<String>,
        #[serde(flatten)]
        signal: InputSignalSpec,
    },
    SendNote {
        #[serde(default)]
        instance_id: Option<String>,
        #[serde(default)]
        channel: u8,
        note: u8,
        #[serde(default = "default_velocity")]
        velocity: f32,
        #[serde(default)]
        duration_ms: Option<f64>,
        #[serde(default)]
        note_id: Option<i32>,
    },
    SendMpeNote {
        #[serde(default)]
        instance_id: Option<String>,
        channel: u8,
        note: u8,
        #[serde(default = "default_velocity")]
        velocity: f32,
        #[serde(default)]
        bend_st: f32,
        #[serde(default = "default_bend_range")]
        bend_range_st: f32,
        #[serde(default)]
        slide: f32,
        #[serde(default)]
        pressure: f32,
        #[serde(default)]
        duration_ms: Option<f64>,
        #[serde(default)]
        note_id: Option<i32>,
    },
    SendNoteExpression {
        #[serde(default)]
        instance_id: Option<String>,
        #[serde(default)]
        channel: u8,
        note: u8,
        #[serde(default)]
        note_id: Option<i32>,
        kind: NoteExprKind,
        value: f64,
    },
    AdvanceAudio {
        #[serde(default)]
        instance_id: Option<String>,
        ms: f64,
        #[serde(default)]
        tempo_bpm: Option<f64>,
        #[serde(default)]
        playing: Option<bool>,
    },
    Step {
        #[serde(default)]
        instance_id: Option<String>,
        ms: f64,
        #[serde(default)]
        fps: Option<f64>,
        #[serde(default)]
        realtime_pacing: Option<bool>,
        #[serde(default)]
        tempo_bpm: Option<f64>,
        #[serde(default)]
        playing: Option<bool>,
    },
    DumpWav {
        #[serde(default)]
        instance_id: Option<String>,
        path: String,
    },
    OpenGui {
        #[serde(default)]
        instance_id: Option<String>,
        #[serde(default = "default_scale")]
        scale: f64,
    },
    CloseGui {
        #[serde(default)]
        instance_id: Option<String>,
    },
    ResizeGui {
        #[serde(default)]
        instance_id: Option<String>,
        width: u32,
        height: u32,
    },
    PumpFrames {
        count: u32,
        #[serde(default = "default_frame_ms")]
        frame_ms: u64,
    },
    MouseMove {
        #[serde(default)]
        instance_id: Option<String>,
        x: i32,
        y: i32,
    },
    MouseClick {
        #[serde(default)]
        instance_id: Option<String>,
        x: i32,
        y: i32,
        #[serde(default)]
        button: MouseButton,
    },
    MouseDown {
        #[serde(default)]
        instance_id: Option<String>,
        x: i32,
        y: i32,
        #[serde(default)]
        button: MouseButton,
    },
    MouseUp {
        #[serde(default)]
        instance_id: Option<String>,
        x: i32,
        y: i32,
        #[serde(default)]
        button: MouseButton,
    },
    MouseDrag {
        #[serde(default)]
        instance_id: Option<String>,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        #[serde(default = "default_drag_steps")]
        steps: u32,
        #[serde(default)]
        button: MouseButton,
    },
    MouseScroll {
        #[serde(default)]
        instance_id: Option<String>,
        x: i32,
        y: i32,
        dy: i32,
    },
    KeyPress {
        #[serde(default)]
        instance_id: Option<String>,
        key: String,
        #[serde(default)]
        mods: Vec<KeyModifier>,
    },
    Screenshot {
        #[serde(default)]
        instance_id: Option<String>,
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        region: Option<Region>,
        #[serde(default)]
        save_path: Option<String>,
    },
    AssertAudio {
        #[serde(default)]
        instance_id: Option<String>,
        #[serde(default)]
        expect_finite: Option<bool>,
        #[serde(default)]
        expect_silent: Option<bool>,
        #[serde(default)]
        min_rms_db: Option<f64>,
        #[serde(default)]
        max_rms_db: Option<f64>,
        #[serde(default)]
        min_peak_db: Option<f64>,
        #[serde(default)]
        max_peak_db: Option<f64>,
        #[serde(default)]
        min_fundamental_hz: Option<f64>,
        #[serde(default)]
        max_fundamental_hz: Option<f64>,
    },
    AssertParam {
        #[serde(default)]
        instance_id: Option<String>,
        param_id: String,
        expected: f64,
        #[serde(default = "default_epsilon")]
        tolerance: f64,
    },
    AssertPixelDiff {
        before_id: String,
        after_id: String,
        #[serde(default)]
        region: Option<Region>,
        #[serde(default)]
        min_changed_pixels: Option<usize>,
        #[serde(default)]
        max_changed_pixels: Option<usize>,
        #[serde(default)]
        min_changed_ratio: Option<f64>,
        #[serde(default)]
        max_changed_ratio: Option<f64>,
    },
    AssertNotBlank {
        screenshot_id: String,
    },
    AssertWindowSize {
        #[serde(default)]
        instance_id: Option<String>,
        width: u32,
        height: u32,
    },
    UiClick {
        #[serde(default)]
        instance_id: Option<String>,
        selector: String,
        #[serde(default)]
        button: MouseButton,
    },
    UiDrag {
        #[serde(default)]
        instance_id: Option<String>,
        from_selector: String,
        to_selector: String,
        #[serde(default = "default_drag_steps")]
        steps: u32,
        #[serde(default)]
        button: MouseButton,
    },
    AssertUiNode {
        #[serde(default)]
        instance_id: Option<String>,
        selector: String,
        #[serde(default)]
        expect_visible: Option<bool>,
        #[serde(default)]
        expect_enabled: Option<bool>,
        #[serde(default)]
        min_opacity: Option<f32>,
        #[serde(default)]
        max_opacity: Option<f32>,
        #[serde(default)]
        expect_text_contains: Option<String>,
    },
    AssertUiLintClean {
        #[serde(default)]
        instance_id: Option<String>,
        #[serde(default)]
        ignore_roles: Option<Vec<String>>,
        #[serde(default)]
        fail_on_warnings: bool,
    },
}

fn default_velocity() -> f32 {
    0.8
}
fn default_bend_range() -> f32 {
    48.0
}
fn default_scale() -> f64 {
    1.0
}
fn default_frame_ms() -> u64 {
    16
}
fn default_drag_steps() -> u32 {
    12
}
fn default_epsilon() -> f64 {
    1e-4
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepOutcome {
    pub index: usize,
    pub action: String,
    pub passed: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenarioReport {
    pub name: String,
    pub passed: bool,
    pub steps_run: usize,
    pub outcomes: Vec<StepOutcome>,
}

impl Scenario {
    pub fn from_file(path: &Path) -> Result<Self, HostError> {
        let content = std::fs::read_to_string(path)?;
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "json" {
            serde_json::from_str(&content)
                .map_err(|e| HostError::InvalidArgument(format!("invalid JSON scenario: {e}")))
        } else {
            toml::from_str(&content)
                .map_err(|e| HostError::InvalidArgument(format!("invalid TOML scenario: {e}")))
        }
    }

    pub fn to_toml_string(&self) -> Result<String, HostError> {
        toml::to_string_pretty(self)
            .map_err(|e| HostError::StateError(format!("failed to serialize scenario TOML: {e}")))
    }

    pub fn save_to_file(&self, path: &Path) -> Result<(), HostError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("toml")
            .to_ascii_lowercase();
        let text = if ext == "json" {
            serde_json::to_string_pretty(self)
                .map_err(|e| HostError::StateError(format!("JSON serialize failed: {e}")))?
        } else {
            self.to_toml_string()?
        };
        std::fs::write(path, text)?;
        Ok(())
    }
}
