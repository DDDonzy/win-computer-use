use serde::Serialize;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppError {
    pub code: &'static str,
    pub message: String,
}

impl AppError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn invalid_arg(message: impl Into<String>) -> Self {
        Self::new("invalid_argument", message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new("not_found", message)
    }

    pub fn guardrail(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(code, message)
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new("timeout", message)
    }

    pub fn emergency_stop() -> Self {
        Self::new("emergency_stop", "Aborted by global Esc emergency stop")
    }

    pub fn win32(message: impl Into<String>) -> Self {
        Self::new("win32_error", message)
    }

    pub fn io(message: impl Into<String>) -> Self {
        Self::new("io_error", message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new("internal_error", message)
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for AppError {}

impl From<std::io::Error> for AppError {
    fn from(err: std::io::Error) -> Self {
        Self::new("io_error", err.to_string())
    }
}

impl From<serde_json::Error> for AppError {
    fn from(err: serde_json::Error) -> Self {
        Self::new("json_error", err.to_string())
    }
}

impl From<windows::core::Error> for AppError {
    fn from(err: windows::core::Error) -> Self {
        Self::new(
            "win32_error",
            format!("{} (0x{:08x})", err.message(), err.code().0 as u32),
        )
    }
}

pub type AppResult<T> = Result<T, AppError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_display_and_serialize() {
        let err = AppError::new("window_minimized", "Target window is minimized");
        assert_eq!(
            err.to_string(),
            "[window_minimized] Target window is minimized"
        );
        let val = serde_json::to_value(&err).unwrap();
        assert_eq!(val["code"], "window_minimized");
        assert_eq!(val["message"], "Target window is minimized");
    }

    #[test]
    fn io_error_conversion() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "missing file");
        let app_err: AppError = io_err.into();
        assert_eq!(app_err.code, "io_error");
        assert!(app_err.message.contains("missing file"));
    }
}
