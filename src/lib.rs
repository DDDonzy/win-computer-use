pub mod backend;
pub mod config;
pub mod error;
#[path = "mcp/mod.rs"]
mod mcp_impl;
pub mod platform;
pub mod sandbox;
pub mod types;
pub mod vision;

pub mod mcp {
    pub use crate::backend::LiveMcpBackend;
    pub use crate::mcp_impl::*;
}

pub use platform::capabilities;
pub use platform::capture;
pub use platform::input;
pub use platform::launcher;
pub use platform::uia;
pub use platform::window as win32_window;
pub use vision::ocr;

pub mod image_store {
    pub use crate::vision::image::*;
    pub use crate::vision::store::*;
}
