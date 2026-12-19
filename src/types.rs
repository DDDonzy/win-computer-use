use crate::error::AppError;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Default)]
struct CancelTokenInner {
    client_cancelled: AtomicBool,
    esc_cancelled: AtomicBool,
}

#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<CancelTokenInner>);

impl CancelToken {
    pub fn new() -> Self {
        Self(Arc::new(CancelTokenInner::default()))
    }

    pub fn cancel(&self) {
        self.0.client_cancelled.store(true, Ordering::Release);
    }

    pub fn cancel_from_emergency_stop(&self) {
        self.0.esc_cancelled.store(true, Ordering::Release);
    }

    pub fn is_client_cancelled(&self) -> bool {
        self.0.client_cancelled.load(Ordering::Acquire)
    }

    pub fn is_esc_cancelled(&self) -> bool {
        self.0.esc_cancelled.load(Ordering::Acquire)
    }

    pub fn is_cancelled(&self) -> bool {
        self.is_client_cancelled() || self.is_esc_cancelled()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ExecutionState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_completed_action: Option<String>,
    pub effects: String,
    pub retry: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cleanup_errors: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auto_released: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancel_unclean: bool,
}

impl ExecutionState {
    pub fn clean(request_id: Option<serde_json::Value>) -> Self {
        Self {
            request_id,
            status: None,
            last_completed_action: None,
            effects: "none".to_string(),
            retry: "safe".to_string(),
            cleanup_errors: Vec::new(),
            auto_released: Vec::new(),
            cancel_unclean: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    pub const fn right(&self) -> i32 {
        self.x.saturating_add(self.w as i32)
    }

    pub const fn bottom(&self) -> i32 {
        self.y.saturating_add(self.h as i32)
    }

    pub const fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }

    pub const fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && py >= self.y && px < self.right() && py < self.bottom()
    }

    pub const fn to_array(&self) -> [i32; 4] {
        [self.x, self.y, self.w as i32, self.h as i32]
    }
}

pub fn format_hwnd(hwnd: isize) -> String {
    format!("0x{:x}", hwnd as usize)
}

pub fn parse_hwnd_str(raw: &str) -> Result<isize, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::new("invalid_hwnd", "HWND string is empty"));
    }
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        if hex.is_empty() {
            return Err(AppError::new(
                "invalid_hwnd",
                format!("Invalid HWND hex string: {raw}"),
            ));
        }
        let val = u64::from_str_radix(hex, 16).map_err(|_| {
            AppError::new("invalid_hwnd", format!("Invalid HWND hex string: {raw}"))
        })?;
        return Ok(val as usize as isize);
    }
    if let Ok(signed) = trimmed.parse::<isize>() {
        return Ok(signed);
    }
    let unsigned = trimmed
        .parse::<usize>()
        .map_err(|_| AppError::new("invalid_hwnd", format!("Invalid HWND string: {raw}")))?;
    Ok(unsigned as isize)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
    pub sandbox: String,
    pub max_turn_ms: u64,
    pub esc_monitor: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub handle: String,
    pub primary: bool,
    pub bounds: Rect,
    pub work_area: Rect,
    pub dpi: u32,
    pub scale: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DpiInfo {
    pub awareness: String,
    pub system_dpi: u32,
    pub monitors: Vec<MonitorInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopInfo {
    pub thread_desktop: String,
    pub launch_target_desktop: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImeInfo {
    pub foreground_hwnd: String,
    pub ime_open: bool,
    pub layout_klid: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrInfo {
    pub available: bool,
    pub languages: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TiersInfo {
    pub tier1_uia: bool,
    pub tier2_win32_bg: bool,
    pub tier3_takeover: bool,
    pub app_launch: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SessionInfo {
    pub exec_count: u64,
    pub image_handles: usize,
    pub preview_views: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_execution: Option<ExecutionState>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapabilitiesReport {
    pub server: ServerInfo,
    pub dpi: DpiInfo,
    pub desktop: DesktopInfo,
    pub ime: ImeInfo,
    pub ocr: OcrInfo,
    pub tiers: TiersInfo,
    pub session: SessionInfo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub hwnd_hex: String,
    pub pid: u32,
    pub tid: u32,
    pub title: String,
    pub class_name: String,
    pub process_name: String,
    pub rect: Rect,
    pub client_rect: Rect,
    pub extended_bounds: Rect,
    pub dpi: u32,
    pub visible: bool,
    pub minimized: bool,
    pub maximized: bool,
    pub cloaked: bool,
    pub foreground: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occluded: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker_hwnd: Option<isize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elevated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_hwnd: Option<isize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MinimalWindowInfo {
    pub hwnd: isize,
    pub hwnd_hex: String,
    pub title: String,
    pub class_name: String,
    pub rect: Rect,
    pub foreground: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elevated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_hwnd: Option<isize>,
}

impl From<WindowInfo> for MinimalWindowInfo {
    fn from(w: WindowInfo) -> Self {
        Self {
            hwnd: w.hwnd,
            hwnd_hex: w.hwnd_hex,
            title: w.title,
            class_name: w.class_name,
            rect: w.rect,
            foreground: w.foreground,
            elevated: w.elevated,
            owner_hwnd: w.owner_hwnd,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PopupInfo {
    pub hwnd: isize,
    pub hwnd_hex: String,
    pub title: String,
    pub class_name: String,
    pub rect: Rect,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_hwnd: Option<isize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardStatus {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub hwnd: isize,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker_hwnd: Option<isize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker_title: Option<String>,
    pub occluded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureSource {
    pub method: String,
    pub trusted_for_background: bool,
}

impl Default for CaptureSource {
    fn default() -> Self {
        Self {
            method: "synthetic".to_string(),
            trusted_for_background: true,
        }
    }
}

impl CaptureSource {
    pub fn new(method: impl Into<String>, trusted_for_background: bool) -> Self {
        Self {
            method: method.into(),
            trusted_for_background,
        }
    }

    pub fn synthetic() -> Self {
        Self::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActionScope {
    #[default]
    Window,
    Screen,
}

impl ActionScope {
    pub fn parse(raw: &str) -> Result<Self, AppError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "window" => Ok(Self::Window),
            "screen" => Ok(Self::Screen),
            other => Err(AppError::invalid_arg(format!(
                "Invalid scope '{other}'; expected 'window' or 'screen'"
            ))),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Window => "window",
            Self::Screen => "screen",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureInfo {
    pub img_id: String,
    pub width: u32,
    pub height: u32,
    pub hwnd: isize,
    pub hwnd_hex: String,
    pub rect: Rect,
    pub client_offset: [i32; 2],
    pub dpi: u32,
    pub method: String,
    pub trusted_for_background: bool,
    #[serde(default)]
    pub scope: ActionScope,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredImageSummary {
    pub img_id: String,
    pub width: u32,
    pub height: u32,
    pub hwnd: isize,
    pub hwnd_hex: String,
    pub origin_screen_x: i32,
    pub origin_screen_y: i32,
    pub window_offset_x: i32,
    pub window_offset_y: i32,
    pub dpi: u32,
    pub byte_len: usize,
    #[serde(flatten)]
    pub source: CaptureSource,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreviewInfo {
    pub view_id: String,
    pub img_id: String,
    pub path: String,
    pub width: u32,
    pub height: u32,
    pub hwnd: String,
    pub src_rect: [i32; 4],
    pub scale_x: f64,
    pub scale_y: f64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base64_png: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    pub inlined: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_omitted_reason: Option<String>,
    pub method: String,
    pub trusted_for_background: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub popups: Vec<PopupInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid_step: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ruler_step: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ruler_margin: Option<[u32; 2]>,
    #[serde(default)]
    pub scope: ActionScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_origin: Option<[i32; 2]>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffResult {
    pub changed_ratio: f64,
    pub changed_pixels: u64,
    pub total_pixels: u64,
    pub mean_delta: f64,
    pub bbox: Option<[u32; 4]>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColorCluster {
    pub count: u64,
    pub centroid: [f64; 2],
    pub bbox: [u32; 4],
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColorSearchResult {
    pub count: u64,
    pub centroid: Option<[f64; 2]>,
    pub bbox: Option<[u32; 4]>,
    pub clusters: Vec<ColorCluster>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundsResult {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
    pub width: u32,
    pub height: u32,
    pub bbox: [u32; 4],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrWord {
    pub text: String,
    pub bbox: [u32; 4],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrLine {
    pub text: String,
    pub bbox: [u32; 4],
    pub words: Vec<OcrWord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrResult {
    pub text: String,
    pub lang: String,
    pub lines: Vec<OcrLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextMatch {
    pub text: String,
    pub bbox: [i32; 4],
    pub center: [i32; 2],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindTextResult {
    pub matches: Vec<TextMatch>,
    pub coord_space: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
}

fn is_zero_isize(v: &isize) -> bool {
    *v == 0
}

fn is_zero_hwnd_hex(s: &str) -> bool {
    s.is_empty() || s == "0x0"
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiaElement {
    pub ref_id: String,
    pub name: String,
    pub control_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub automation_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub class_name: String,
    pub rect: Rect,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "is_zero_isize")]
    pub native_hwnd: isize,
    #[serde(default, skip_serializing_if = "is_zero_hwnd_hex")]
    pub native_hwnd_hex: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patterns: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toggle_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expanded: Option<bool>,
    pub depth: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionResult {
    pub ok: bool,
    pub tier: u8,
    pub method: String,
    pub hwnd: isize,
    pub hwnd_hex: String,
    pub takeover_used: bool,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub takeover_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_pixels: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub popups: Vec<PopupInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_bbox: Option<[i32; 4]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchResult {
    pub ok: bool,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hwnd: Option<isize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hwnd_hex: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rect: Option<Rect>,
    pub desktop: String,
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Telemetry {
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub actions_count: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub takeover_used: bool,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub takeover_ms: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub aborted_by_user: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecError {
    pub kind: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traceback: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecOutput {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stdout: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<PreviewInfo>,
    pub telemetry: Telemetry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ExecError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<ExecutionState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilitiesArgs {
    #[serde(default = "default_true")]
    pub include_monitors: bool,
    #[serde(default = "default_true")]
    pub include_ocr_languages: bool,
}

impl Default for CapabilitiesArgs {
    fn default() -> Self {
        Self {
            include_monitors: true,
            include_ocr_languages: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecArgs {
    pub code: String,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub return_image: bool,
    #[serde(default)]
    pub reset_session: bool,
}

const fn default_true() -> bool {
    true
}

const fn default_timeout_ms() -> u64 {
    30_000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hwnd_format_and_parse_roundtrip() {
        assert_eq!(format_hwnd(0x1234), "0x1234");
        assert_eq!(parse_hwnd_str("0x1234").unwrap(), 0x1234);
        assert_eq!(parse_hwnd_str("0X1A2B").unwrap(), 0x1A2B);
        assert_eq!(parse_hwnd_str("4660").unwrap(), 4660);
        assert!(parse_hwnd_str("").is_err());
        assert!(parse_hwnd_str("0x").is_err());
        assert!(parse_hwnd_str("not_an_hwnd").is_err());
    }

    #[test]
    fn preview_info_skips_none_base64() {
        let p = PreviewInfo {
            view_id: "view_1".into(),
            img_id: "img_1".into(),
            path: "C:\\temp\\preview_1.png".into(),
            width: 1280,
            height: 720,
            hwnd: "0x1234".into(),
            src_rect: [0, 0, 2560, 1440],
            scale_x: 0.5,
            scale_y: 0.5,
            summary: "test".into(),
            base64_png: None,
            mime_type: None,
            inlined: false,
            inline_omitted_reason: Some("return_image_false".into()),
            method: "synthetic".into(),
            trusted_for_background: true,
            popups: Vec::new(),
            grid_step: None,
            ruler_step: None,
            ruler_margin: None,
            scope: ActionScope::Window,
            screen_origin: None,
        };
        let v = serde_json::to_value(&p).unwrap();
        assert!(v.get("base64_png").is_none());
        assert!(v.get("mime_type").is_none());
    }

    #[test]
    fn uia_element_and_action_result_skip_empty_noise_fields() {
        let el = UiaElement {
            ref_id: "42.1".into(),
            name: "Save".into(),
            control_type: "Button".into(),
            automation_id: String::new(),
            class_name: String::new(),
            rect: Rect::new(10, 20, 80, 24),
            enabled: true,
            native_hwnd: 0,
            native_hwnd_hex: "0x0".into(),
            patterns: Vec::new(),
            value: None,
            toggle_state: None,
            selected: None,
            expanded: None,
            depth: 2,
        };
        let v = serde_json::to_value(&el).unwrap();
        assert!(v.get("automation_id").is_none());
        assert!(v.get("class_name").is_none());
        assert!(v.get("patterns").is_none());
        assert!(v.get("native_hwnd").is_none());
        assert!(v.get("value").is_none());
        assert!(v.get("toggle_state").is_none());
        assert!(v.get("selected").is_none());
        assert!(v.get("expanded").is_none());
        let roundtrip: UiaElement = serde_json::from_value(v).unwrap();
        assert_eq!(roundtrip.name, "Save");
        assert!(roundtrip.automation_id.is_empty());
        assert!(roundtrip.patterns.is_empty());

        // Stateful CheckBox / TabItem / TreeItem emit only populated state fields.
        let checkbox = UiaElement {
            ref_id: "42.2".into(),
            name: "Auto start".into(),
            control_type: "CheckBox".into(),
            automation_id: String::new(),
            class_name: String::new(),
            rect: Rect::new(10, 50, 120, 20),
            enabled: true,
            native_hwnd: 0,
            native_hwnd_hex: "0x0".into(),
            patterns: vec!["Toggle".into()],
            value: None,
            toggle_state: Some("on".into()),
            selected: None,
            expanded: None,
            depth: 3,
        };
        let cv = serde_json::to_value(&checkbox).unwrap();
        assert_eq!(cv["toggle_state"], serde_json::json!("on"));
        assert!(cv.get("selected").is_none());
        assert!(cv.get("expanded").is_none());

        let tab_or_tree = UiaElement {
            ref_id: "42.3".into(),
            name: "General".into(),
            control_type: "TabItem".into(),
            automation_id: String::new(),
            class_name: String::new(),
            rect: Rect::new(10, 10, 80, 24),
            enabled: true,
            native_hwnd: 0,
            native_hwnd_hex: "0x0".into(),
            patterns: vec!["SelectionItem".into(), "ExpandCollapse".into()],
            value: None,
            toggle_state: None,
            selected: Some(true),
            expanded: Some(false),
            depth: 2,
        };
        let tv = serde_json::to_value(&tab_or_tree).unwrap();
        assert!(tv.get("toggle_state").is_none());
        assert_eq!(tv["selected"], serde_json::json!(true));
        assert_eq!(tv["expanded"], serde_json::json!(false));

        let act = ActionResult {
            ok: true,
            tier: 2,
            method: "win32_bg_click".into(),
            hwnd: 1,
            hwnd_hex: "0x1".into(),
            takeover_used: false,
            takeover_ms: 0,
            x: Some(10),
            y: Some(20),
            detail: None,
            verified: None,
            changed_pixels: None,
            popups: Vec::new(),
            matched_text: None,
            matched_bbox: None,
        };
        let av = serde_json::to_value(&act).unwrap();
        assert_eq!(av["takeover_used"], serde_json::json!(false));
        assert!(av.get("takeover_ms").is_none());
    }
}
