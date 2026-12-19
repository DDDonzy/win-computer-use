pub use crate::types::{ActionScope, CaptureSource, StoredImageSummary, format_hwnd};

#[derive(Debug, Clone)]
pub struct StoredImage {
    pub id: String,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub hwnd: isize,
    pub origin_screen_x: i32,
    pub origin_screen_y: i32,
    pub window_offset_x: i32,
    pub window_offset_y: i32,
    pub dpi: u32,
    pub client_only: bool,
    pub source: CaptureSource,
    pub pid: u32,
    pub win_w: u32,
    pub win_h: u32,
    pub client_offset: [i32; 2],
    pub scope: ActionScope,
}

impl StoredImage {
    pub fn byte_len(&self) -> usize {
        self.rgba.len()
    }

    pub fn summary(&self) -> StoredImageSummary {
        StoredImageSummary {
            img_id: self.id.clone(),
            width: self.width,
            height: self.height,
            hwnd: self.hwnd,
            hwnd_hex: format_hwnd(self.hwnd),
            origin_screen_x: self.origin_screen_x,
            origin_screen_y: self.origin_screen_y,
            window_offset_x: self.window_offset_x,
            window_offset_y: self.window_offset_y,
            dpi: self.dpi,
            byte_len: self.rgba.len(),
            source: self.source.clone(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct NewImageParams {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub hwnd: isize,
    pub origin_screen_x: i32,
    pub origin_screen_y: i32,
    pub window_offset_x: i32,
    pub window_offset_y: i32,
    pub dpi: u32,
    pub client_only: bool,
    pub source: CaptureSource,
    pub pid: u32,
    pub win_w: u32,
    pub win_h: u32,
    pub client_offset: [i32; 2],
    pub scope: ActionScope,
}

#[derive(Debug, Clone)]
pub struct PreviewView {
    pub view_id: String,
    pub img_id: String,
    pub hwnd: isize,
    pub pid: u32,
    pub win_w: u32,
    pub win_h: u32,
    pub client_offset: [i32; 2],
    pub dpi: u32,
    pub source: CaptureSource,
    pub scope: ActionScope,
    /// Virtual-desktop screen origin of the capture canvas (`mon_x, mon_y` for `scope="screen"`).
    pub base_screen_x: i32,
    pub base_screen_y: i32,
    pub src_win_x: i32,
    pub src_win_y: i32,
    pub src_w: u32,
    pub src_h: u32,
    pub out_w: u32,
    pub out_h: u32,
    pub ruler_right: u32,
    pub ruler_bottom: u32,
    pub path: String,
    pub summary: String,
}
