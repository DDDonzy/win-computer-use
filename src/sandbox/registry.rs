use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostFunction {
    // Window
    WinList,
    WinInfo,
    WinChildren,
    WinFocus,
    WaitForWindow,
    // Launcher
    AppLaunch,
    // Capture & Preview
    Snap,
    WinCapture,
    ImgSave,
    ImgForAi,
    // Pure-Rust Vision & OCR
    ImgPixel,
    ImgDiff,
    ImgFindColor,
    ImgOcr,
    FindText,
    WaitForChange,
    // Tier 1 UIA
    UiTree,
    UiInvoke,
    UiSetValue,
    // Tier 2/3 Input
    WinClick,
    ClickText,
    WinMouse,
    WinDrag,
    WinScroll,
    WinPress,
    WinType,
    // System & Discoverability
    SysPaths,
    Help,
}

impl HostFunction {
    pub fn from_name(name: &str) -> Option<Self> {
        HOST_FUNCTIONS
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.func)
    }

    pub fn as_str(self) -> &'static str {
        find_spec(self).name
    }

    pub fn is_side_effecting(self) -> bool {
        matches!(
            self,
            Self::AppLaunch
                | Self::WinFocus
                | Self::UiInvoke
                | Self::UiSetValue
                | Self::WinClick
                | Self::ClickText
                | Self::WinMouse
                | Self::WinDrag
                | Self::WinScroll
                | Self::WinPress
                | Self::WinType
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamType {
    Hwnd,
    Target,
    Str,
    Bool,
    I32,
    U32,
    U64,
    U8,
    Usize,
    F64,
    Rect,
    Rgb,
    StrList,
    Grid,
}

impl ParamType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hwnd => "hwnd",
            Self::Target => "hwnd|img_id",
            Self::Str => "str",
            Self::Bool => "bool",
            Self::I32 => "i32",
            Self::U32 => "u32",
            Self::U64 => "u64",
            Self::U8 => "u8",
            Self::Usize => "usize",
            Self::F64 => "f64",
            Self::Rect => "rect",
            Self::Rgb => "rgb",
            Self::StrList => "list[str]",
            Self::Grid => "bool|u32",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DefaultValue {
    None,
    Bool(bool),
    I32(i32),
    U32(u32),
    U64(u64),
    U8(u8),
    Usize(usize),
    F64(f64),
    Str(&'static str),
}

impl DefaultValue {
    pub fn render_py(self) -> String {
        match self {
            Self::None => "None".to_string(),
            Self::Bool(true) => "True".to_string(),
            Self::Bool(false) => "False".to_string(),
            Self::I32(v) => v.to_string(),
            Self::U32(v) => v.to_string(),
            Self::U64(v) => v.to_string(),
            Self::U8(v) => v.to_string(),
            Self::Usize(v) => v.to_string(),
            Self::F64(v) => {
                if v.fract() == 0.0 {
                    format!("{v:.1}")
                } else {
                    v.to_string()
                }
            }
            Self::Str(s) => format!("\"{s}\""),
        }
    }

    pub fn as_json(self) -> Value {
        match self {
            Self::None => Value::Null,
            Self::Bool(b) => Value::Bool(b),
            Self::I32(v) => json!(v),
            Self::U32(v) => json!(v),
            Self::U64(v) => json!(v),
            Self::U8(v) => json!(v),
            Self::Usize(v) => json!(v),
            Self::F64(v) => json!(v),
            Self::Str(s) => Value::String(s.to_string()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParamSpec {
    pub name: &'static str,
    pub ty: ParamType,
    pub required: bool,
    pub default: DefaultValue,
    pub description: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HostFnSpec {
    pub func: HostFunction,
    pub name: &'static str,
    pub group: &'static str,
    pub summary: &'static str,
    pub params: &'static [ParamSpec],
    pub returns: &'static str,
}

impl HostFnSpec {
    pub fn param(&self, name: &str) -> Option<&'static ParamSpec> {
        self.params.iter().find(|p| p.name == name)
    }

    pub fn param_index(&self, name: &str) -> Option<(usize, &'static ParamSpec)> {
        self.params.iter().enumerate().find(|(_, p)| p.name == name)
    }

    pub fn render_signature(&self) -> String {
        let mut args = Vec::with_capacity(self.params.len());
        for p in self.params {
            if p.required {
                args.push(p.name.to_string());
            } else {
                args.push(format!("{}={}", p.name, p.default.render_py()));
            }
        }
        format!("{}({})", self.name, args.join(", "))
    }
}

const fn req(name: &'static str, ty: ParamType, description: &'static str) -> ParamSpec {
    ParamSpec {
        name,
        ty,
        required: true,
        default: DefaultValue::None,
        description,
    }
}

const fn opt(
    name: &'static str,
    ty: ParamType,
    default: DefaultValue,
    description: &'static str,
) -> ParamSpec {
    ParamSpec {
        name,
        ty,
        required: false,
        default,
        description,
    }
}

pub static HOST_FUNCTIONS: &[HostFnSpec] = &[
    // Window
    HostFnSpec {
        func: HostFunction::WinList,
        name: "win_list",
        group: "window",
        summary: "List top-level windows on WinSta0\\Default matching optional filters.",
        params: &[
            opt(
                "title",
                ParamType::Str,
                DefaultValue::None,
                "Case-insensitive title substring filter.",
            ),
            opt(
                "class_name",
                ParamType::Str,
                DefaultValue::None,
                "Case-insensitive window class substring filter.",
            ),
            opt(
                "process",
                ParamType::Str,
                DefaultValue::None,
                "Case-insensitive process name substring filter.",
            ),
            opt(
                "visible_only",
                ParamType::Bool,
                DefaultValue::Bool(true),
                "Exclude hidden/cloaked/empty windows.",
            ),
            opt(
                "pid",
                ParamType::U32,
                DefaultValue::None,
                "Optional exact process ID filter.",
            ),
            opt(
                "minimal",
                ParamType::Bool,
                DefaultValue::Bool(false),
                "If True, return compact {hwnd, hwnd_hex, title, class_name, rect, foreground, elevated?, owner_hwnd?} dicts.",
            ),
        ],
        returns: "list[{hwnd, hwnd_hex, title, class_name, rect:{x,y,w,h}, foreground, ...}]",
    },
    HostFnSpec {
        func: HostFunction::WinInfo,
        name: "win_info",
        group: "window",
        summary: "Inspect geometry, DPI, PID/TID, title, visibility, modal blocker, and visual occlusion state of a window HWND (occluded does not block Tier 1 UIA or Tier 2 background actions).",
        params: &[req(
            "hwnd",
            ParamType::Hwnd,
            "Target window HWND (int or '0x...' str).",
        )],
        returns: "{hwnd, hwnd_hex, pid, tid, title, class_name, process_name, rect:{x,y,w,h}, client_rect:{x,y,w,h}, extended_bounds:{x,y,w,h}, dpi, visible, minimized, maximized, cloaked, foreground, occluded?, blocker_hwnd?, blocker_title?, elevated?, owner_hwnd?}",
    },
    HostFnSpec {
        func: HostFunction::WinChildren,
        name: "win_children",
        group: "window",
        summary: "Enumerate child HWNDs under a parent window up to max_depth (filtering hidden and tiny splitter bars by default).",
        params: &[
            req("hwnd", ParamType::Hwnd, "Parent window HWND."),
            opt(
                "max_depth",
                ParamType::U32,
                DefaultValue::U32(4),
                "Maximum child traversal depth.",
            ),
            opt(
                "visible_only",
                ParamType::Bool,
                DefaultValue::Bool(true),
                "Exclude hidden/cloaked child windows.",
            ),
            opt(
                "min_size",
                ParamType::U32,
                DefaultValue::U32(10),
                "Minimum width and height in pixels (0 to include all).",
            ),
        ],
        returns: "list[{hwnd, hwnd_hex, pid, title, class_name, rect:{x,y,w,h}, visible}]",
    },
    HostFnSpec {
        func: HostFunction::WinFocus,
        name: "win_focus",
        group: "window",
        summary: "Restore if minimized and bring target window to foreground focus; keeps sticky foreground across turns when sticky=True. With sticky=False, releases sticky focus idempotently (returns False without error if the window is already closed).",
        params: &[
            req("hwnd", ParamType::Hwnd, "Target window HWND."),
            opt(
                "sticky",
                ParamType::Bool,
                DefaultValue::Bool(true),
                "Keep foreground focus across turns when True; pass False to release sticky focus (idempotent on closed windows, returning False).",
            ),
        ],
        returns: "bool",
    },
    HostFnSpec {
        func: HostFunction::WaitForWindow,
        name: "wait_for_window",
        group: "window",
        summary: "Wait for a matching visible window to appear (or disappear when gone=True) in cancellable poll slices.",
        params: &[
            opt(
                "title",
                ParamType::Str,
                DefaultValue::None,
                "Case-insensitive title substring filter.",
            ),
            opt(
                "class_name",
                ParamType::Str,
                DefaultValue::None,
                "Case-insensitive window class substring filter.",
            ),
            opt(
                "process",
                ParamType::Str,
                DefaultValue::None,
                "Case-insensitive process name substring filter.",
            ),
            opt(
                "pid",
                ParamType::U32,
                DefaultValue::None,
                "Optional exact process ID filter.",
            ),
            opt(
                "exclude_hwnd",
                ParamType::Hwnd,
                DefaultValue::None,
                "Optional window HWND to ignore (e.g. main window when waiting for a child dialog).",
            ),
            opt(
                "gone",
                ParamType::Bool,
                DefaultValue::Bool(false),
                "If True, wait until no matching visible window exists and return bool.",
            ),
            opt(
                "timeout_ms",
                ParamType::U64,
                DefaultValue::U64(5_000),
                "Maximum wait duration in milliseconds.",
            ),
            opt(
                "poll_ms",
                ParamType::U64,
                DefaultValue::U64(50),
                "Polling interval in milliseconds (clamped 20..=500).",
            ),
        ],
        returns: "{hwnd, hwnd_hex, pid, title, class_name, process_name, rect:{x,y,w,h}, ...} | None (or bool when gone=True)",
    },
    // Launcher
    HostFnSpec {
        func: HostFunction::AppLaunch,
        name: "app_launch",
        group: "launcher",
        summary: "Launch a visible GUI executable, script, or URL onto WinSta0\\Default.",
        params: &[
            req(
                "target",
                ParamType::Str,
                "Executable path, command, script, or URL.",
            ),
            opt(
                "args",
                ParamType::StrList,
                DefaultValue::None,
                "Optional command-line arguments.",
            ),
            opt(
                "cwd",
                ParamType::Str,
                DefaultValue::None,
                "Optional working directory.",
            ),
            opt(
                "wait_window",
                ParamType::Bool,
                DefaultValue::Bool(true),
                "Wait for a visible top-level window to appear.",
            ),
            opt(
                "title_hint",
                ParamType::Str,
                DefaultValue::None,
                "Preferred window title substring when matching.",
            ),
            opt(
                "timeout_ms",
                ParamType::U64,
                DefaultValue::U64(10_000),
                "Maximum wait duration in milliseconds.",
            ),
        ],
        returns: "{ok, pid, hwnd?, hwnd_hex?, title, rect?:{x,y,w,h}, desktop}",
    },
    // Capture & Preview
    HostFnSpec {
        func: HostFunction::Snap,
        name: "snap",
        group: "capture",
        summary: "Capture a window or full monitor (scope='screen') at 1:1 and export a preview.",
        params: &[
            opt(
                "hwnd",
                ParamType::Hwnd,
                DefaultValue::None,
                "Target window HWND (or window dict). Required for scope='window'; optional for scope='screen' (selects the monitor hosting hwnd, or primary monitor if None).",
            ),
            opt(
                "region",
                ParamType::Rect,
                DefaultValue::None,
                "Optional ROI [x, y, w, h] within captured window or monitor.",
            ),
            opt(
                "max_dim",
                ParamType::U32,
                DefaultValue::U32(960),
                "Maximum width or height of exported preview.",
            ),
            opt(
                "path",
                ParamType::Str,
                DefaultValue::None,
                "Optional explicit output path (defaults to session temp file; unrestricted unless --export-dir is configured).",
            ),
            opt(
                "overwrite",
                ParamType::Bool,
                DefaultValue::Bool(false),
                "Allow overwriting an existing file.",
            ),
            opt(
                "view",
                ParamType::Str,
                DefaultValue::None,
                "Optional preview dict or view_id to interpret region in preview coords (or reuse its crop if region is None).",
            ),
            opt(
                "grid",
                ParamType::Grid,
                DefaultValue::Bool(true),
                "Overlay subtle dashed coordinate grid lines inside the preview (True=auto 50/100/200px, False=hide interior lines, or int step 20..=2000; does not alter stored 1:1 image).",
            ),
            opt(
                "ruler",
                ParamType::Bool,
                DefaultValue::Bool(true),
                "Attach outer bottom+right coordinate ruler strips outside the window content (True=on by default, False=off; exported width/height include ruler pixels and view=p maps back 1:1).",
            ),
            opt(
                "scope",
                ParamType::Str,
                DefaultValue::Str("window"),
                "Capture scope: 'window' (default, single window) or 'screen' (entire monitor hosting hwnd, or primary monitor if hwnd=None).",
            ),
        ],
        returns: "{view_id, img_id, path, width, height, hwnd:'0x...', scope:'window'|'screen', screen_origin?:[x,y], src_rect:[x,y,w,h], scale_x, scale_y, grid_step?, ruler_step?, ruler_margin?, popups?, summary?, method?, trusted_for_background?}",
    },
    HostFnSpec {
        func: HostFunction::WinCapture,
        name: "win_capture",
        group: "capture",
        summary: "Capture a 1:1 physical snapshot of a window or full monitor (scope='screen') into memory.",
        params: &[
            opt(
                "hwnd",
                ParamType::Hwnd,
                DefaultValue::None,
                "Target window HWND. Required for scope='window'; optional for scope='screen' (selects monitor hosting hwnd, or primary monitor if None).",
            ),
            opt(
                "region",
                ParamType::Rect,
                DefaultValue::None,
                "Optional capture-relative crop [x, y, w, h].",
            ),
            opt(
                "client_only",
                ParamType::Bool,
                DefaultValue::Bool(false),
                "Restrict capture to window client area (scope='window' only).",
            ),
            opt(
                "method",
                ParamType::Str,
                DefaultValue::Str("auto"),
                "Capture method: 'auto', 'print_window', 'wgc', 'window_bitblt', 'bitblt', or 'screen_bitblt'.",
            ),
            opt(
                "scope",
                ParamType::Str,
                DefaultValue::Str("window"),
                "Capture scope: 'window' (default) or 'screen' (full monitor).",
            ),
        ],
        returns: "{img_id, width, height, hwnd, hwnd_hex, scope:'window'|'screen', rect:{x,y,w,h}, client_offset:[x,y], dpi, method, trusted_for_background}",
    },
    HostFnSpec {
        func: HostFunction::ImgSave,
        name: "img_save",
        group: "capture",
        summary: "Save an in-memory image handle (or optional cropped region) losslessly as PNG to a path.",
        params: &[
            req(
                "img_id",
                ParamType::Str,
                "Source image handle ID (or win_capture dict).",
            ),
            opt(
                "path",
                ParamType::Str,
                DefaultValue::None,
                "Optional explicit output path (defaults to session temp file; unrestricted unless --export-dir is configured).",
            ),
            opt(
                "region",
                ParamType::Rect,
                DefaultValue::None,
                "Optional crop ROI [x, y, w, h] within source image before saving.",
            ),
            opt(
                "overwrite",
                ParamType::Bool,
                DefaultValue::Bool(false),
                "Allow overwriting an existing file.",
            ),
        ],
        returns: "{path, width, height, bytes}",
    },
    HostFnSpec {
        func: HostFunction::ImgForAi,
        name: "img_for_ai",
        group: "capture",
        summary: "Export a cropped/downscaled preview (JPEG by default, PNG if path ends with .png) and register a view_id for coordinate inverse mapping.",
        params: &[
            req(
                "img_id",
                ParamType::Str,
                "Source image handle ID (or win_capture dict).",
            ),
            opt(
                "region",
                ParamType::Rect,
                DefaultValue::None,
                "Optional ROI [x, y, w, h] within source image.",
            ),
            opt(
                "max_dim",
                ParamType::U32,
                DefaultValue::U32(960),
                "Maximum width or height of exported preview.",
            ),
            opt(
                "path",
                ParamType::Str,
                DefaultValue::None,
                "Optional explicit output path (defaults to session temp file; unrestricted unless --export-dir is configured).",
            ),
            opt(
                "summary",
                ParamType::Str,
                DefaultValue::None,
                "Short label attached to preview metadata.",
            ),
            opt(
                "overwrite",
                ParamType::Bool,
                DefaultValue::Bool(false),
                "Allow overwriting an existing file.",
            ),
            opt(
                "view",
                ParamType::Str,
                DefaultValue::None,
                "Optional preview dict or view_id to interpret region in preview coords (or reuse its crop if region is None).",
            ),
            opt(
                "grid",
                ParamType::Grid,
                DefaultValue::Bool(true),
                "Overlay subtle dashed coordinate grid lines inside the preview (True=auto 50/100/200px, False=hide interior lines, or int step 20..=2000; does not alter stored 1:1 image).",
            ),
            opt(
                "ruler",
                ParamType::Bool,
                DefaultValue::Bool(true),
                "Attach outer bottom+right coordinate ruler strips outside the window content (True=on by default, False=off; exported width/height include ruler pixels and view=p maps back 1:1).",
            ),
        ],
        returns: "{view_id, img_id, path, width, height, hwnd:'0x...', src_rect:[x,y,w,h], scale_x, scale_y, grid_step?, ruler_step?, ruler_margin?, popups?, summary?, method?, trusted_for_background?}",
    },
    // Pure-Rust Vision & OCR
    HostFnSpec {
        func: HostFunction::ImgPixel,
        name: "img_pixel",
        group: "vision",
        summary: "Read [r, g, b, a] pixel value at (x, y) in an in-memory image handle.",
        params: &[
            req(
                "img_id",
                ParamType::Str,
                "Image handle ID (or win_capture dict).",
            ),
            req("x", ParamType::U32, "Pixel X coordinate."),
            req("y", ParamType::U32, "Pixel Y coordinate."),
        ],
        returns: "[int, int, int, int]",
    },
    HostFnSpec {
        func: HostFunction::ImgDiff,
        name: "img_diff",
        group: "vision",
        summary: "Compare two equal-sized images and compute changed pixel ratio, mean delta, and bounding box.",
        params: &[
            req(
                "img_a",
                ParamType::Str,
                "Baseline image handle ID (or win_capture dict).",
            ),
            req(
                "img_b",
                ParamType::Str,
                "Comparison image handle ID (or win_capture dict).",
            ),
            opt(
                "region",
                ParamType::Rect,
                DefaultValue::None,
                "Optional comparison ROI [x, y, w, h].",
            ),
            opt(
                "threshold",
                ParamType::U8,
                DefaultValue::U8(12),
                "Per-channel difference threshold (0..255).",
            ),
        ],
        returns: "{changed_ratio, changed_pixels, total_pixels, mean_delta, bbox:[x,y,w,h] | None}",
    },
    HostFnSpec {
        func: HostFunction::ImgFindColor,
        name: "img_find_color",
        group: "vision",
        summary: "Find connected pixel clusters matching an [r, g, b] color within tolerance, optionally merging nearby fragments.",
        params: &[
            req(
                "img_id",
                ParamType::Str,
                "Image handle ID (or win_capture dict).",
            ),
            req(
                "rgb",
                ParamType::Rgb,
                "Target [r, g, b] or '#RRGGBB' color.",
            ),
            opt(
                "tolerance",
                ParamType::U8,
                DefaultValue::U8(15),
                "Per-channel color tolerance.",
            ),
            opt(
                "region",
                ParamType::Rect,
                DefaultValue::None,
                "Optional search ROI [x, y, w, h].",
            ),
            opt(
                "min_pixels",
                ParamType::Usize,
                DefaultValue::Usize(1),
                "Minimum cluster pixel count.",
            ),
            opt(
                "max_clusters",
                ParamType::Usize,
                DefaultValue::Usize(10),
                "Maximum clusters returned (sorted largest first).",
            ),
            opt(
                "merge_distance",
                ParamType::U32,
                DefaultValue::U32(0),
                "Optional pixel gap threshold (>0) to merge nearby fragmented clusters into one target.",
            ),
        ],
        returns: "{count, centroid:[x,y] | None, bbox:[x,y,w,h] | None, clusters:list[{count, centroid:[x,y], bbox:[x,y,w,h]}]}",
    },
    HostFnSpec {
        func: HostFunction::ImgOcr,
        name: "img_ocr",
        group: "vision",
        summary: "Run offline WinRT OCR on an image handle (optionally cropped to region) and return text/lines/words.",
        params: &[
            req(
                "img_id",
                ParamType::Str,
                "Image handle ID (or win_capture dict).",
            ),
            opt(
                "region",
                ParamType::Rect,
                DefaultValue::None,
                "Optional OCR ROI [x, y, w, h].",
            ),
            opt(
                "lang",
                ParamType::Str,
                DefaultValue::None,
                "Optional BCP-47 OCR language tag (e.g. 'en-US').",
            ),
        ],
        returns: "{text, lang, lines:list[{text, bbox:[x,y,w,h], words:list[{text, bbox:[x,y,w,h]}]}]}",
    },
    HostFnSpec {
        func: HostFunction::WaitForChange,
        name: "wait_for_change",
        group: "vision",
        summary: "Poll window captures until pixels in region differ from base_img_id (or initial capture), storing only the final image.",
        params: &[
            req("hwnd", ParamType::Hwnd, "Target window HWND."),
            opt(
                "base_img_id",
                ParamType::Str,
                DefaultValue::None,
                "Optional baseline image handle ID (or win_capture dict); captures one automatically if omitted.",
            ),
            opt(
                "region",
                ParamType::Rect,
                DefaultValue::None,
                "Optional comparison ROI [x, y, w, h].",
            ),
            opt(
                "threshold",
                ParamType::U8,
                DefaultValue::U8(12),
                "Per-channel pixel difference threshold (0..255).",
            ),
            opt(
                "min_pixels",
                ParamType::U64,
                DefaultValue::U64(20),
                "Minimum changed pixels required to consider the view changed.",
            ),
            opt(
                "timeout_ms",
                ParamType::U64,
                DefaultValue::U64(2_000),
                "Maximum wait duration in milliseconds.",
            ),
            opt(
                "poll_ms",
                ParamType::U64,
                DefaultValue::U64(60),
                "Polling interval in milliseconds (clamped 25..=500).",
            ),
            opt(
                "stable_ms",
                ParamType::U64,
                DefaultValue::U64(0),
                "Optional stability window in ms after change (use min_pixels=0 to wait purely for stability).",
            ),
        ],
        returns: "{changed, stable?, img_id, elapsed_ms, diff:{changed_ratio, changed_pixels, total_pixels, mean_delta, bbox:[x,y,w,h] | None}}",
    },
    HostFnSpec {
        func: HostFunction::FindText,
        name: "find_text",
        group: "vision",
        summary: "Find phrase matches via offline WinRT OCR in window-local physical coordinates (supports multi-word phrases, CJK, and optional polling timeout).",
        params: &[
            req(
                "target",
                ParamType::Target,
                "Window HWND (captures live) or existing img_id / preview dict.",
            ),
            req("text", ParamType::Str, "Target text phrase to match."),
            opt(
                "region",
                ParamType::Rect,
                DefaultValue::None,
                "Optional ROI [x, y, w, h] (in preview coords when view is supplied).",
            ),
            opt(
                "lang",
                ParamType::Str,
                DefaultValue::None,
                "Optional BCP-47 OCR language tag.",
            ),
            opt(
                "exact",
                ParamType::Bool,
                DefaultValue::Bool(false),
                "Require exact phrase match rather than substring match.",
            ),
            opt(
                "timeout_ms",
                ParamType::U64,
                DefaultValue::U64(0),
                "Optional wait timeout in ms when target is an HWND (0 = single check).",
            ),
            opt(
                "poll_ms",
                ParamType::U64,
                DefaultValue::U64(100),
                "Polling interval in ms when timeout_ms > 0 (clamped 40..=500).",
            ),
            opt(
                "view",
                ParamType::Str,
                DefaultValue::None,
                "Optional preview dict/view_id to interpret region in preview coords.",
            ),
        ],
        returns: "{matches:list[{text, bbox:[x,y,w,h], center:[cx,cy]}], coord_space:'window_physical', timed_out?}",
    },
    // Tier 1 UIA
    HostFnSpec {
        func: HostFunction::UiTree,
        name: "ui_tree",
        group: "uia",
        summary: "Inspect the COM UI Automation control tree for a window, including cached pattern states (toggle_state for TogglePattern, selected for SelectionItemPattern, expanded for ExpandCollapsePattern).",
        params: &[
            req("hwnd", ParamType::Hwnd, "Target window HWND."),
            opt(
                "max_depth",
                ParamType::U32,
                DefaultValue::U32(16),
                "Maximum UIA traversal depth.",
            ),
            opt(
                "max_nodes",
                ParamType::Usize,
                DefaultValue::Usize(300),
                "Maximum UIA nodes returned.",
            ),
            opt(
                "filter",
                ParamType::Str,
                DefaultValue::None,
                "Optional substring filter on name/automation_id/control_type.",
            ),
            opt(
                "interactive_only",
                ParamType::Bool,
                DefaultValue::Bool(false),
                "If True, keep only interactive/actionable controls and cap repetitive list items to 8 per container.",
            ),
            opt(
                "control_types",
                ParamType::StrList,
                DefaultValue::None,
                "Optional list of exact UIA control_type names to collect (e.g. ['Edit', 'Button']).",
            ),
            opt(
                "timeout_ms",
                ParamType::U64,
                DefaultValue::U64(3_500),
                "Soft BFS traversal budget in ms; returns partial collected nodes with diagnostic notice on timeout.",
            ),
        ],
        returns: "list[{ref_id, name, control_type, rect:{x,y,w,h}, enabled, depth, automation_id?, class_name?, patterns?, value?, toggle_state?:'on'|'off'|'indeterminate', selected?:bool, expanded?:bool}]",
    },
    HostFnSpec {
        func: HostFunction::UiInvoke,
        name: "ui_invoke",
        group: "uia",
        summary: "Invoke a UIA element (Tier 1 semantic control) matching ref_id or selector attributes.",
        params: &[
            req("hwnd", ParamType::Hwnd, "Target window HWND."),
            opt(
                "ref_id",
                ParamType::Str,
                DefaultValue::None,
                "Element ref_id from ui_tree.",
            ),
            opt(
                "name",
                ParamType::Str,
                DefaultValue::None,
                "Element Name selector.",
            ),
            opt(
                "automation_id",
                ParamType::Str,
                DefaultValue::None,
                "Element AutomationId selector.",
            ),
            opt(
                "control_type",
                ParamType::Str,
                DefaultValue::None,
                "Element ControlType selector.",
            ),
            opt(
                "expected_title",
                ParamType::Str,
                DefaultValue::None,
                "Expected target window title substring guardrail.",
            ),
            opt(
                "wait_ms",
                ParamType::U64,
                DefaultValue::U64(0),
                "Optional post-action settle delay in ms (cancellable).",
            ),
        ],
        returns: "{ok, tier, method, hwnd, hwnd_hex, takeover_used, takeover_ms, detail?}",
    },
    HostFnSpec {
        func: HostFunction::UiSetValue,
        name: "ui_set_value",
        group: "uia",
        summary: "Set text value on a UIA text/value control (Tier 1 semantic control).",
        params: &[
            req("hwnd", ParamType::Hwnd, "Target window HWND."),
            req("text", ParamType::Str, "Text value to assign."),
            opt(
                "ref_id",
                ParamType::Str,
                DefaultValue::None,
                "Element ref_id from ui_tree.",
            ),
            opt(
                "name",
                ParamType::Str,
                DefaultValue::None,
                "Element Name selector.",
            ),
            opt(
                "automation_id",
                ParamType::Str,
                DefaultValue::None,
                "Element AutomationId selector.",
            ),
            opt(
                "control_type",
                ParamType::Str,
                DefaultValue::None,
                "Element ControlType selector.",
            ),
            opt(
                "expected_title",
                ParamType::Str,
                DefaultValue::None,
                "Expected target window title substring guardrail.",
            ),
            opt(
                "wait_ms",
                ParamType::U64,
                DefaultValue::U64(0),
                "Optional post-action settle delay in ms (cancellable).",
            ),
        ],
        returns: "{ok, tier, method, hwnd, hwnd_hex, takeover_used, takeover_ms, detail?}",
    },
    // Tier 2/3 Input
    HostFnSpec {
        func: HostFunction::WinClick,
        name: "win_click",
        group: "input",
        summary: "Click at window-local (scope='window') or global screen (scope='screen') coordinates.",
        params: &[
            req(
                "hwnd",
                ParamType::Hwnd,
                "Target window HWND (or None when scope='screen').",
            ),
            req(
                "x",
                ParamType::F64,
                "Window-local X (or global screen X when hwnd=None & scope='screen', or preview X when view is supplied).",
            ),
            req(
                "y",
                ParamType::F64,
                "Window-local Y (or global screen Y when hwnd=None & scope='screen', or preview Y when view is supplied).",
            ),
            opt(
                "button",
                ParamType::Str,
                DefaultValue::Str("left"),
                "Mouse button: 'left', 'right', or 'middle'.",
            ),
            opt(
                "clicks",
                ParamType::U32,
                DefaultValue::U32(1),
                "Number of clicks (0 = hover/move only without pressing).",
            ),
            opt(
                "mode",
                ParamType::Str,
                DefaultValue::Str("auto"),
                "Input tier: 'auto' (default, background-first without stealing focus), 'background', or 'foreground' (fallback when target ignores background messages).",
            ),
            opt(
                "view",
                ParamType::Str,
                DefaultValue::None,
                "Preview dict or view_id from snap/img_for_ai for inverse mapping.",
            ),
            opt(
                "expected_title",
                ParamType::Str,
                DefaultValue::None,
                "Optional target window title substring guardrail.",
            ),
            opt(
                "verify_region",
                ParamType::Rect,
                DefaultValue::None,
                "Optional window-local ROI [x, y, w, h] to verify visual change and auto-fallback from background to foreground when mode='auto'.",
            ),
            opt(
                "wait_ms",
                ParamType::U64,
                DefaultValue::U64(0),
                "Optional post-action settle delay in ms (cancellable).",
            ),
            opt(
                "modifiers",
                ParamType::Str,
                DefaultValue::None,
                "Optional held modifier keys during click as string or list (e.g. 'ctrl', 'ctrl+shift', ['ctrl', 'shift']); auto-escalates in mode='auto'.",
            ),
            opt(
                "scope",
                ParamType::Str,
                DefaultValue::Str("window"),
                "Coordinate/action scope: 'window' (default, bounded to target window) or 'screen' (global screen coords, screen view, or unclamped extrapolation outside window).",
            ),
        ],
        returns: "{ok, tier, method, hwnd, hwnd_hex, takeover_used, takeover_ms?, x?, y?, detail?, verified?, changed_pixels?, popups?}",
    },
    HostFnSpec {
        func: HostFunction::ClickText,
        name: "click_text",
        group: "input",
        summary: "Locate text via offline OCR and click its center (window or full screen).",
        params: &[
            req(
                "hwnd",
                ParamType::Hwnd,
                "Target window HWND (or None when scope='screen').",
            ),
            req(
                "text",
                ParamType::Str,
                "Target text phrase to find and click.",
            ),
            opt(
                "region",
                ParamType::Rect,
                DefaultValue::None,
                "Optional ROI [x, y, w, h] (in preview coords when view is supplied).",
            ),
            opt(
                "button",
                ParamType::Str,
                DefaultValue::Str("left"),
                "Mouse button: 'left', 'right', or 'middle'.",
            ),
            opt(
                "clicks",
                ParamType::U32,
                DefaultValue::U32(1),
                "Number of clicks (0 = hover only).",
            ),
            opt(
                "index",
                ParamType::Usize,
                DefaultValue::Usize(0),
                "Zero-based match index when multiple matches exist.",
            ),
            opt(
                "mode",
                ParamType::Str,
                DefaultValue::Str("auto"),
                "Input tier: 'auto' (default), 'background', or 'foreground'.",
            ),
            opt(
                "modifiers",
                ParamType::Str,
                DefaultValue::None,
                "Optional held modifier keys as string or list (e.g. 'ctrl', ['ctrl', 'shift']).",
            ),
            opt(
                "lang",
                ParamType::Str,
                DefaultValue::None,
                "Optional BCP-47 OCR language tag.",
            ),
            opt(
                "exact",
                ParamType::Bool,
                DefaultValue::Bool(false),
                "Require exact phrase match rather than substring match.",
            ),
            opt(
                "timeout_ms",
                ParamType::U64,
                DefaultValue::U64(0),
                "Optional wait timeout in ms until text appears.",
            ),
            opt(
                "wait_ms",
                ParamType::U64,
                DefaultValue::U64(0),
                "Optional post-click settle delay in ms.",
            ),
            opt(
                "view",
                ParamType::Str,
                DefaultValue::None,
                "Optional preview dict/view_id to interpret region in preview coords.",
            ),
            opt(
                "scope",
                ParamType::Str,
                DefaultValue::Str("window"),
                "Search/click scope: 'window' (default) or 'screen' (full monitor).",
            ),
        ],
        returns: "{ok, tier, method, hwnd, hwnd_hex, x, y, matched_text, matched_bbox, popups?, ...}",
    },
    HostFnSpec {
        func: HostFunction::WinMouse,
        name: "win_mouse",
        group: "input",
        summary: "Turn-scoped mouse move/down/up with auto-release (scope='screen' for out-of-window/cross-window drags).",
        params: &[
            req(
                "hwnd",
                ParamType::Hwnd,
                "Target window HWND (or None when scope='screen').",
            ),
            req(
                "x",
                ParamType::F64,
                "Window-local X (or global screen X when hwnd=None & scope='screen', or preview X when view is supplied).",
            ),
            req(
                "y",
                ParamType::F64,
                "Window-local Y (or global screen Y when hwnd=None & scope='screen', or preview Y when view is supplied).",
            ),
            opt(
                "action",
                ParamType::Str,
                DefaultValue::Str("move"),
                "Mouse action: 'move' (hover or drag-move), 'down', or 'up'.",
            ),
            opt(
                "button",
                ParamType::Str,
                DefaultValue::Str("left"),
                "Mouse button for down/up: 'left', 'right', or 'middle'.",
            ),
            opt(
                "mode",
                ParamType::Str,
                DefaultValue::Str("auto"),
                "Input tier: 'auto', 'background', or 'foreground'.",
            ),
            opt(
                "view",
                ParamType::Str,
                DefaultValue::None,
                "Preview dict or view_id from snap/img_for_ai for inverse mapping.",
            ),
            opt(
                "modifiers",
                ParamType::Str,
                DefaultValue::None,
                "Optional held modifier keys on 'down' as string or list.",
            ),
            opt(
                "expected_title",
                ParamType::Str,
                DefaultValue::None,
                "Optional target window title substring guardrail.",
            ),
            opt(
                "wait_ms",
                ParamType::U64,
                DefaultValue::U64(0),
                "Optional post-action settle delay in ms.",
            ),
            opt(
                "scope",
                ParamType::Str,
                DefaultValue::Str("window"),
                "Coordinate/action scope: 'window' (default) or 'screen' (allows out-of-window extrapolation, cross-window drags without breaking capture, and global screen coordinates).",
            ),
        ],
        returns: "{ok, tier, method, hwnd, hwnd_hex, takeover_used, takeover_ms?, x?, y?, detail?}",
    },
    HostFnSpec {
        func: HostFunction::WinDrag,
        name: "win_drag",
        group: "input",
        summary: "Interpolated drag from (x1, y1) to (x2, y2) with auto-release (scope='screen' allows leaving window).",
        params: &[
            req(
                "hwnd",
                ParamType::Hwnd,
                "Target window HWND (or None when scope='screen').",
            ),
            req(
                "x1",
                ParamType::F64,
                "Start X (window-local, screen X, or preview X).",
            ),
            req(
                "y1",
                ParamType::F64,
                "Start Y (window-local, screen Y, or preview Y).",
            ),
            req(
                "x2",
                ParamType::F64,
                "End X (window-local, screen X, or preview X).",
            ),
            req(
                "y2",
                ParamType::F64,
                "End Y (window-local, screen Y, or preview Y).",
            ),
            opt(
                "button",
                ParamType::Str,
                DefaultValue::Str("left"),
                "Mouse button: 'left', 'right', or 'middle'.",
            ),
            opt(
                "steps",
                ParamType::U32,
                DefaultValue::U32(20),
                "Number of interpolated drag steps.",
            ),
            opt(
                "step_delay_ms",
                ParamType::U64,
                DefaultValue::U64(8),
                "Delay per drag step in milliseconds.",
            ),
            opt(
                "mode",
                ParamType::Str,
                DefaultValue::Str("auto"),
                "Input tier: 'auto' (default, background-first without stealing focus), 'background', or 'foreground' (fallback when target ignores background messages).",
            ),
            opt(
                "view",
                ParamType::Str,
                DefaultValue::None,
                "Preview dict or view_id from snap/img_for_ai for inverse mapping.",
            ),
            opt(
                "expected_title",
                ParamType::Str,
                DefaultValue::None,
                "Optional target window title substring guardrail.",
            ),
            opt(
                "verify_region",
                ParamType::Rect,
                DefaultValue::None,
                "Optional window-local ROI [x, y, w, h] to verify visual change and auto-fallback from background to foreground when mode='auto'.",
            ),
            opt(
                "wait_ms",
                ParamType::U64,
                DefaultValue::U64(0),
                "Optional post-action settle delay in ms (cancellable).",
            ),
            opt(
                "modifiers",
                ParamType::Str,
                DefaultValue::None,
                "Optional held modifier keys during drag as string or list (e.g. 'alt', 'ctrl+shift', ['ctrl', 'shift']).",
            ),
            opt(
                "scope",
                ParamType::Str,
                DefaultValue::Str("window"),
                "Coordinate/action scope: 'window' (default) or 'screen' (allows dragging outside window bounds via unclamped view extrapolation or global screen coords).",
            ),
        ],
        returns: "{ok, tier, method, hwnd, hwnd_hex, takeover_used, takeover_ms, x?, y?, detail?, verified?, changed_pixels?}",
    },
    HostFnSpec {
        func: HostFunction::WinScroll,
        name: "win_scroll",
        group: "input",
        summary: "Send vertical/horizontal mouse wheel events at (x, y) in window or screen scope.",
        params: &[
            req(
                "hwnd",
                ParamType::Hwnd,
                "Target window HWND (or None when scope='screen').",
            ),
            req(
                "x",
                ParamType::F64,
                "Target X (window-local, screen X, or preview X).",
            ),
            req(
                "y",
                ParamType::F64,
                "Target Y (window-local, screen Y, or preview Y).",
            ),
            opt(
                "delta_y",
                ParamType::I32,
                DefaultValue::I32(-120),
                "Vertical wheel delta (multiples of 120; negative scrolls down).",
            ),
            opt(
                "delta_x",
                ParamType::I32,
                DefaultValue::I32(0),
                "Horizontal wheel delta.",
            ),
            opt(
                "mode",
                ParamType::Str,
                DefaultValue::Str("auto"),
                "Input tier: 'auto' (default, background-first without stealing focus), 'background', or 'foreground' (fallback when target ignores background messages).",
            ),
            opt(
                "view",
                ParamType::Str,
                DefaultValue::None,
                "Preview dict or view_id from snap/img_for_ai for inverse mapping.",
            ),
            opt(
                "expected_title",
                ParamType::Str,
                DefaultValue::None,
                "Optional target window title substring guardrail.",
            ),
            opt(
                "wait_ms",
                ParamType::U64,
                DefaultValue::U64(0),
                "Optional post-action settle delay in ms (cancellable).",
            ),
            opt(
                "scope",
                ParamType::Str,
                DefaultValue::Str("window"),
                "Coordinate/action scope: 'window' (default) or 'screen' (global screen coords or screen view).",
            ),
        ],
        returns: "{ok, tier, method, hwnd, hwnd_hex, takeover_used, takeover_ms, x?, y?, detail?}",
    },
    HostFnSpec {
        func: HostFunction::WinPress,
        name: "win_press",
        group: "input",
        summary: "Press a single key or modifier chord (e.g. 'ctrl+s', 'enter', 'f5').",
        params: &[
            req("hwnd", ParamType::Hwnd, "Target window HWND."),
            req("keys", ParamType::Str, "Key name or '+'-joined chord."),
            opt(
                "mode",
                ParamType::Str,
                DefaultValue::Str("auto"),
                "Input tier: 'auto' (default, background for plain keys, foreground for modifier chords), 'background', or 'foreground'.",
            ),
            opt(
                "force_ime_off",
                ParamType::Bool,
                DefaultValue::Bool(true),
                "Disable IME open state during foreground takeover.",
            ),
            opt(
                "expected_title",
                ParamType::Str,
                DefaultValue::None,
                "Optional target window title substring guardrail.",
            ),
            opt(
                "verify_region",
                ParamType::Rect,
                DefaultValue::None,
                "Optional window-local ROI [x, y, w, h] to verify visual change and auto-fallback from background to foreground when mode='auto'.",
            ),
            opt(
                "wait_ms",
                ParamType::U64,
                DefaultValue::U64(0),
                "Optional post-action settle delay in ms (cancellable).",
            ),
        ],
        returns: "{ok, tier, method, hwnd, hwnd_hex, takeover_used, takeover_ms, detail?, verified?, changed_pixels?}",
    },
    HostFnSpec {
        func: HostFunction::WinType,
        name: "win_type",
        group: "input",
        summary: "Type a text string into target window via Tier 2 WM_CHAR or Tier 3 SendInput (physical VK+scancode for ASCII, KEYEVENTF_UNICODE for non-ASCII, or private clipboard paste).",
        params: &[
            req("hwnd", ParamType::Hwnd, "Target window HWND."),
            req("text", ParamType::Str, "Text string to type."),
            opt(
                "mode",
                ParamType::Str,
                DefaultValue::Str("auto"),
                "Input tier: 'auto' (default, background-first without stealing focus), 'background', or 'foreground' (fallback when target ignores background messages).",
            ),
            opt(
                "force_ime_off",
                ParamType::Bool,
                DefaultValue::Bool(true),
                "Disable IME open state during foreground takeover.",
            ),
            opt(
                "expected_title",
                ParamType::Str,
                DefaultValue::None,
                "Optional target window title substring guardrail.",
            ),
            opt(
                "wait_ms",
                ParamType::U64,
                DefaultValue::U64(0),
                "Optional post-action settle delay in ms (cancellable).",
            ),
            opt(
                "paste",
                ParamType::Bool,
                DefaultValue::Bool(false),
                "If True, stage text in an atomic private clipboard (hidden from Win+V history, prior clipboard restored) and paste via WM_PASTE/Ctrl+V.",
            ),
        ],
        returns: "{ok, tier, method, hwnd, hwnd_hex, takeover_used, takeover_ms, detail?}",
    },
    // System & Discoverability
    HostFnSpec {
        func: HostFunction::SysPaths,
        name: "sys_paths",
        group: "system",
        summary: "Return common local user directory paths (desktop, documents, downloads, home, temp).",
        params: &[],
        returns: "{desktop, documents, downloads, home, temp}",
    },
    HostFnSpec {
        func: HostFunction::Help,
        name: "help",
        group: "system",
        summary: "Inspect available computer_exec functions, signatures, defaults, and runtime limits.",
        params: &[opt(
            "name",
            ParamType::Str,
            DefaultValue::None,
            "Optional host function name to inspect in detail.",
        )],
        returns: "{count, max_turn_ms, max_inline_images, groups, functions} | {name, group, signature, summary, returns, params}",
    },
];

pub fn find_spec(func: HostFunction) -> &'static HostFnSpec {
    HOST_FUNCTIONS
        .iter()
        .find(|s| s.func == func)
        .expect("Every HostFunction variant must exist in HOST_FUNCTIONS")
}

pub fn find_spec_by_name(name: &str) -> Option<&'static HostFnSpec> {
    HOST_FUNCTIONS.iter().find(|s| s.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn host_function_registry_covers_all_28_specs_and_invariants() {
        assert_eq!(HOST_FUNCTIONS.len(), 28);

        let mut seen_names = HashSet::new();
        for spec in HOST_FUNCTIONS {
            assert!(
                seen_names.insert(spec.name),
                "Duplicate spec name: {}",
                spec.name
            );
            assert_eq!(HostFunction::from_name(spec.name), Some(spec.func));
            assert_eq!(spec.func.as_str(), spec.name);
            assert!(!spec.summary.is_empty());
            assert!(!spec.returns.is_empty());

            let mut seen_params = HashSet::new();
            let mut saw_optional = false;
            for p in spec.params {
                assert!(
                    seen_params.insert(p.name),
                    "Duplicate param '{}' in {}",
                    p.name,
                    spec.name
                );
                assert!(!p.description.is_empty());
                if p.required {
                    assert!(
                        !saw_optional,
                        "Required param '{}' after optional param in {}",
                        p.name, spec.name
                    );
                    assert_eq!(p.default, DefaultValue::None);
                } else {
                    saw_optional = true;
                    match (p.ty, p.default) {
                        (_, DefaultValue::None)
                        | (ParamType::Bool, DefaultValue::Bool(_))
                        | (ParamType::Grid, DefaultValue::Bool(_))
                        | (ParamType::I32, DefaultValue::I32(_))
                        | (ParamType::U32, DefaultValue::U32(_))
                        | (ParamType::U64, DefaultValue::U64(_))
                        | (ParamType::U8, DefaultValue::U8(_))
                        | (ParamType::Usize, DefaultValue::Usize(_))
                        | (ParamType::F64, DefaultValue::F64(_))
                        | (ParamType::Str, DefaultValue::Str(_)) => {}
                        other => panic!(
                            "DefaultValue mismatch for {}.{}: {:?}",
                            spec.name, p.name, other
                        ),
                    }
                }
            }
            let sig = spec.render_signature();
            assert!(sig.starts_with(spec.name));
            assert!(sig.contains('(') && sig.ends_with(')'));
        }
        assert!(HostFunction::from_name("nonexistent_fn").is_none());
        assert!(find_spec_by_name("help").is_some());
    }

    #[test]
    fn skill_md_matches_host_functions_registry() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let skill_md = std::fs::read_to_string(root.join("plugin/skills/computer-use/SKILL.md"))
            .expect("SKILL.md should exist");
        let agents_md = std::fs::read_to_string(root.join("plugin/rules/AGENTS.md"))
            .expect("AGENTS.md should exist");

        for spec in HOST_FUNCTIONS {
            let expected_cell = format!("| `{}` |", spec.render_signature());
            assert!(
                skill_md.contains(&expected_cell),
                "SKILL.md missing exact signature row for '{}': {expected_cell}",
                spec.name
            );
        }
        assert!(!agents_md.contains("Maya"));
        assert!(!agents_md.contains("<300ms"));
        assert!(!skill_md.contains("Maya"));
        assert!(!skill_md.contains("<300ms"));
    }
}
