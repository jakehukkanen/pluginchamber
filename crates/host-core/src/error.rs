use thiserror::Error;

#[derive(Debug, Error)]
pub enum HostError {
    #[error("plugin load failed: {0}")]
    LoadFailed(String),

    #[error("instance not found: {0}")]
    InstanceNotFound(String),

    #[error("parameter not found: {0}")]
    ParamNotFound(String),

    #[error("unsupported operation: {0}")]
    Unsupported(String),

    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("audio processing error: {0}")]
    AudioError(String),

    #[error("state serialization error: {0}")]
    StateError(String),

    #[error("GUI / X11 error: {0}")]
    GuiError(String),

    #[error("UI inspector error: {0}")]
    InspectorError(String),

    #[error("screenshot not found: {0}")]
    ScreenshotNotFound(String),

    #[error("assertion failed: {0}")]
    AssertionFailed(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
