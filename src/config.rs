use std::path::PathBuf;

pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
pub const MIN_TIMEOUT_MS: u64 = 100;
pub const MAX_TIMEOUT_MS: u64 = 300_000;
pub const DEFAULT_MAX_TURN_MS: u64 = 2_000;

pub const MAX_INLINE_IMAGES: usize = 4;
pub const MAX_MCP_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
pub const TARGET_DESKTOP_NAME: &str = "WinSta0\\Default";

pub const MAX_ORPHANED_WORKERS_PER_KIND: usize = 1;
pub const MAX_ORPHANED_UIA_READ_WORKERS: usize = 3;
pub const WORKER_OP_TIMEOUT_MS: u64 = 5_000;
pub const UIA_TRANSACTION_TIMEOUT_MS: u32 = 3_000;
pub const UIA_DEFAULT_SOFT_TIMEOUT_MS: u64 = 3_500;
pub const UIA_SOFT_TIMEOUT_MARGIN_MS: u64 = 1_000;
pub const MAX_MOUSE_HOLD_MS: u64 = 10_000;
pub const MAX_FOCUS_LEASE_IDLE_MS: u64 = 5_000;
pub const TIER3_MUTEX_NAME: &str = "Local\\win-computer-use-tier3-input";
pub const MAX_POPUPS_REPORTED: usize = 8;
pub const CAPABILITIES_OCR_PROBE_TIMEOUT_MS: u64 = 300;

pub const MAX_IMAGE_MEMORY_BYTES: usize = 512 * 1024 * 1024;
pub const MAX_IMAGE_HANDLES: usize = 64;
pub const MAX_PREVIEW_VIEWS: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeConfig {
    pub read_only: bool,
    pub no_foreground: bool,
    pub max_turn_ms: u64,
    pub allow_screen_fallback: bool,
    pub export_dirs: Vec<PathBuf>,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            read_only: false,
            no_foreground: false,
            max_turn_ms: DEFAULT_MAX_TURN_MS,
            allow_screen_fallback: true,
            export_dirs: Vec::new(),
        }
    }
}
