use std::path::Path;

use crate::error::HostError;
use crate::types::{
    AudioConfig, CursorInfo, FdFlags, GuiSize, HostEvent, KeyModifier, LoopCommand, MouseButton,
    ParamInfo, ParamValue, PluginDescriptor, Region, TimerId, TransportState, X11ParentHandle,
};
use crate::visual::ImageBuffer;

/// Format-agnostic plugin backend implemented by CLAP (Phase 1) and VST3 (Phase 2).
/// Runs on the host's main thread (matching CLAP/VST3/X11 main-thread requirements).
pub trait PluginBackend {
    fn descriptor(&self) -> PluginDescriptor;
    fn preferred_audio_config(&self) -> AudioConfig {
        AudioConfig::default()
    }
    fn list_params(&self) -> Vec<ParamInfo>;
    fn get_param_value(&mut self, param_id: &str) -> Result<f64, HostError>;
    fn set_param_value(&mut self, param_id: &str, value: f64) -> Result<(), HostError>;
    fn format_param_value(&mut self, param_id: &str, value: f64) -> Result<String, HostError>;
    fn parse_param_text(&mut self, param_id: &str, text: &str) -> Result<f64, HostError>;

    /// Convert a [`ParamValue`] to this backend's plain domain.
    /// Defaults to linear mapping over `[min_value, max_value]`; formats with non-linear
    /// curves (such as VST3) override this using the plugin's native conversion API.
    fn param_to_plain(&mut self, param_id: &str, value: ParamValue) -> Result<f64, HostError> {
        let lower = param_id.to_ascii_lowercase();
        let params = self.list_params();
        let info = params
            .iter()
            .find(|p| p.id == param_id || p.name == param_id)
            .or_else(|| params.iter().find(|p| p.name.to_ascii_lowercase() == lower));
        Ok(match info {
            Some(p) => p.to_plain(value),
            None => match value {
                ParamValue::Plain(v) | ParamValue::Normalized(v) => v,
            },
        })
    }

    /// Convert a plain value to normalized `0.0..=1.0` range.
    /// Formats with non-linear curves (such as VST3) override this using the plugin's API.
    fn param_to_normalized(&mut self, param_id: &str, plain: f64) -> Result<f64, HostError> {
        let lower = param_id.to_ascii_lowercase();
        let params = self.list_params();
        let info = params
            .iter()
            .find(|p| p.id == param_id || p.name == param_id)
            .or_else(|| params.iter().find(|p| p.name.to_ascii_lowercase() == lower));
        Ok(match info {
            Some(p) => p.to_normalized(plain),
            None => plain.clamp(0.0, 1.0),
        })
    }

    fn activate(&mut self, config: AudioConfig) -> Result<(), HostError>;
    fn deactivate(&mut self) -> Result<(), HostError>;
    fn is_active(&self) -> bool;

    fn process_block(
        &mut self,
        input: &[&[f32]],
        output: &mut [&mut [f32]],
        events: &[HostEvent],
        transport: TransportState,
    ) -> Result<(), HostError>;

    fn save_state(&mut self) -> Result<Vec<u8>, HostError>;
    fn load_state(&mut self, bytes: &[u8]) -> Result<(), HostError>;

    fn gui_open(&mut self, parent: X11ParentHandle, scale: f64) -> Result<GuiSize, HostError>;
    fn gui_resize(&mut self, width: u32, height: u32) -> Result<GuiSize, HostError>;
    fn gui_close(&mut self) -> Result<(), HostError>;

    /// Invoked on the main thread to process pending plugin callbacks (such as
    /// `CLAP host.request_callback`) and return any FD/timer/window commands
    /// that need to be applied to the host's unified event loop.
    fn poll_main_thread(&mut self) -> Vec<LoopCommand> {
        Vec::new()
    }

    /// Invoked when a timer previously registered via `LoopCommand::RegisterTimer` fires.
    fn on_timer(&mut self, _timer_id: TimerId) {}

    /// Invoked when a POSIX FD previously registered via `LoopCommand::RegisterFd` is ready.
    fn on_fd(&mut self, _fd: i32, _flags: FdFlags) {}
}

/// Loader factory capable of opening plugin binaries (`.clap`, `.vst3`, etc.).
pub trait PluginLoader: Send + Sync {
    fn load(
        &self,
        path: &Path,
        plugin_id: Option<&str>,
    ) -> Result<Box<dyn PluginBackend>, HostError>;
}

/// Events produced by the display / `calloop` event loop that should be dispatched
/// back to a plugin instance on the main thread.
#[derive(Debug, Clone)]
pub enum DispatchedLoopEvent {
    TimerFired {
        instance_id: String,
        timer_id: TimerId,
    },
    FdReady {
        instance_id: String,
        fd: i32,
        flags: FdFlags,
    },
    WindowResized {
        instance_id: String,
        size: GuiSize,
    },
}

/// The parent was destroyed with children still attached at the deadline.
#[derive(Debug, serde::Serialize)]
pub struct ChildDetachTimeout {
    pub instance_id: String,
    pub timeout_ms: u64,
    pub remaining_children: usize,
}

impl std::fmt::Display for ChildDetachTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} child detachment timed out after {} ms ({} attached)",
            self.instance_id, self.timeout_ms, self.remaining_children
        )
    }
}

/// Virtual display & unified `calloop` event-loop driver abstraction.
/// Implemented by `x11-driver` using `x11rb` + `calloop` + `XTest` on the main thread.
pub trait DisplayDriver {
    fn create_window(
        &mut self,
        instance_id: &str,
        title: &str,
        width: u32,
        height: u32,
    ) -> Result<X11ParentHandle, HostError>;

    fn resize_window(
        &mut self,
        instance_id: &str,
        width: u32,
        height: u32,
    ) -> Result<GuiSize, HostError>;

    fn window_size(&self, instance_id: &str) -> Result<GuiSize, HostError>;

    /// Wait briefly for asynchronous child teardown, then destroy the parent.
    fn destroy_window(
        &mut self,
        instance_id: &str,
    ) -> Result<Option<ChildDetachTimeout>, HostError>;

    fn apply_loop_command(&mut self, instance_id: &str, cmd: LoopCommand) -> Result<(), HostError>;

    fn clear_instance_loop_sources(&mut self, instance_id: &str);

    /// Pump the X11 connection and `calloop` FD/timer event loop for `duration_ms`.
    fn pump(&mut self, duration_ms: u64) -> Result<Vec<DispatchedLoopEvent>, HostError>;

    /// Raise and grant X11 input focus to the instance's embedded child window
    /// (or host parent window if no viewable child exists).
    fn focus_window(&mut self, _instance_id: &str) -> Result<(), HostError> {
        Ok(())
    }

    fn mouse_move(&mut self, instance_id: &str, x: i32, y: i32) -> Result<(), HostError>;

    fn mouse_button(
        &mut self,
        instance_id: &str,
        x: i32,
        y: i32,
        button: MouseButton,
        pressed: bool,
    ) -> Result<(), HostError>;

    fn mouse_scroll(
        &mut self,
        instance_id: &str,
        x: i32,
        y: i32,
        delta_y: i32,
    ) -> Result<(), HostError>;

    fn key_press(
        &mut self,
        instance_id: &str,
        key: &str,
        mods: &[KeyModifier],
    ) -> Result<(), HostError>;

    /// Release any held synthetic mouse buttons and modifier keys so a failed
    /// gesture or abrupt unload never poisons the virtual X11 display.
    fn release_all_inputs(&mut self) {}

    fn capture_window(
        &mut self,
        instance_id: &str,
        region: Option<Region>,
    ) -> Result<ImageBuffer, HostError>;

    /// Query the currently active X11 cursor shape, serial, position, and pixel hash.
    /// When `instance_id` is provided and has an open window, `x`/`y` are returned in
    /// window-local coordinates; otherwise they match `root_x`/`root_y`.
    fn get_cursor(&mut self, _instance_id: Option<&str>) -> Result<CursorInfo, HostError> {
        Err(HostError::Unsupported(
            "display driver does not support cursor inspection".into(),
        ))
    }
}
