use crate::platform::capabilities::{enumerate_monitors, init_dpi_awareness, query_system_dpi};
use crate::platform::desktop::try_switch_thread_desktop_to_default;
use crate::platform::input::takeover::{is_esc_suppressed, set_esc_suppressed_override};
use crate::types::CancelToken;
use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, RwLock, mpsc};
use std::time::Duration;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreatePen, CreateRoundRectRgn,
    CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH, DT_CALCRECT, DT_LEFT, DT_SINGLELINE,
    DT_VCENTER, DeleteObject, DrawTextW, Ellipse, EndPaint, FF_SWISS, FW_SEMIBOLD, FillRect,
    GetStockObject, HGDIOBJ, InvalidateRect, NULL_PEN, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID,
    RoundRect, SelectObject, SetBkMode, SetTextColor, SetWindowRgn, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, GWL_EXSTYLE, GetMessageW, GetSystemMetrics, GetWindowDisplayAffinity,
    GetWindowLongW, HHOOK, HWND_TOPMOST, KBDLLHOOKSTRUCT, KillTimer, LWA_ALPHA, LWA_COLORKEY, MSG,
    PostThreadMessageW, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOWNA,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetLayeredWindowAttributes, SetTimer,
    SetWindowDisplayAffinity, SetWindowPos, SetWindowsHookExW, ShowWindow, TranslateMessage,
    UnhookWindowsHookEx, WH_KEYBOARD_LL, WINDOW_DISPLAY_AFFINITY, WM_APP, WM_ERASEBKGND,
    WM_KEYDOWN, WM_KEYUP, WM_PAINT, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WNDCLASSEXW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

const WDA_EXCLUDEFROMCAPTURE_VAL: u32 = 0x0000_0011;
const TRANSPARENT_COLOR_KEY: COLORREF = COLORREF(0x0001_0203);
const BASE_BORDER_THICKNESS_96DPI: f64 = 5.0;
const BASE_BANNER_WIDTH_96DPI: f64 = 560.0;
const BASE_BANNER_HEIGHT_96DPI: f64 = 52.0;
const BASE_BANNER_TOP_MARGIN_96DPI: f64 = 16.0;
const BASE_BANNER_FONT_PX_96DPI: f64 = 20.0;
const BANNER_BG_COLOR: COLORREF = COLORREF(0x0024_1B16); // #161B24 deep slate

fn dpi_scale_for_hwnd(hwnd: HWND) -> f64 {
    let dpi = unsafe {
        let win_dpi = if !hwnd.is_invalid() {
            GetDpiForWindow(hwnd)
        } else {
            0
        };
        if win_dpi > 0 {
            win_dpi
        } else {
            let sys_dpi = GetDpiForSystem();
            if sys_dpi > 0 { sys_dpi } else { 96 }
        }
    };
    (dpi as f64 / 96.0).clamp(1.0, 3.0)
}

fn system_dpi_scale() -> f64 {
    let dpi = unsafe { GetDpiForSystem() };
    let eff = if dpi > 0 { dpi } else { 96 };
    (eff as f64 / 96.0).clamp(1.0, 3.0)
}

#[inline]
fn scale_px(base_96dpi: f64, scale: f64) -> i32 {
    (base_96dpi * scale).round().max(1.0) as i32
}

const WM_APP_SET_STATE: u32 = WM_APP + 1;
const TIMER_EMERGENCY_TOAST_HIDE: usize = 1;
const EMERGENCY_TOAST_DURATION_MS: u32 = 1_500;

const ESC_MODE_DISABLED: u8 = 0;
const ESC_MODE_WH_KEYBOARD_LL: u8 = 1;
const ESC_MODE_POLLING_FALLBACK: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum OverlayVisualState {
    Idle = 0,
    BackgroundActive = 1,
    ForegroundTakeover = 2,
    EmergencyStopped = 3,
}

impl OverlayVisualState {
    fn from_u8(val: u8) -> Self {
        match val {
            1 => Self::BackgroundActive,
            2 => Self::ForegroundTakeover,
            3 => Self::EmergencyStopped,
            _ => Self::Idle,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayWindowSnapshot {
    pub hwnd: isize,
    pub ex_style: u32,
    pub display_affinity: u32,
    pub self_excluded: bool,
    pub state: OverlayVisualState,
    pub banner_text: String,
}

static GLOBAL_STATE_TEST_LOCK: Mutex<()> = Mutex::new(());

#[doc(hidden)]
pub fn acquire_global_state_test_lock() -> MutexGuard<'static, ()> {
    GLOBAL_STATE_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

static ACTIVE_TASK: AtomicBool = AtomicBool::new(false);
static ESC_WAS_DOWN: AtomicBool = AtomicBool::new(false);
static ESC_TRIGGER_SEQ: AtomicU64 = AtomicU64::new(0);
static ESC_MONITOR_MODE: AtomicU8 = AtomicU8::new(ESC_MODE_DISABLED);
static CURRENT_VISUAL_STATE: AtomicU8 = AtomicU8::new(OverlayVisualState::Idle as u8);
static OVERLAY_THREAD_ID: AtomicU64 = AtomicU64::new(0);

static ACTIVE_CANCEL_TOKEN: Mutex<Option<CancelToken>> = Mutex::new(None);
static OVERLAY_HWNDS: OnceLock<RwLock<OverlayRegistry>> = OnceLock::new();
static OVERLAY_INIT_ONCE: OnceLock<()> = OnceLock::new();

#[derive(Default)]
struct OverlayRegistry {
    ordered: Vec<isize>,
    set: HashSet<isize>,
}

fn overlay_registry() -> &'static RwLock<OverlayRegistry> {
    OVERLAY_HWNDS.get_or_init(|| RwLock::new(OverlayRegistry::default()))
}

pub fn current_esc_monitor_mode() -> &'static str {
    match ESC_MONITOR_MODE.load(Ordering::Acquire) {
        ESC_MODE_WH_KEYBOARD_LL => "wh_keyboard_ll",
        ESC_MODE_POLLING_FALLBACK => "polling_fallback",
        _ => "disabled",
    }
}

pub fn current_overlay_state() -> OverlayVisualState {
    OverlayVisualState::from_u8(CURRENT_VISUAL_STATE.load(Ordering::Acquire))
}

pub fn banner_text_for_state(state: OverlayVisualState) -> &'static str {
    match state {
        OverlayVisualState::Idle => "",
        OverlayVisualState::BackgroundActive => "Computer Use · 后台控制中 · 按 Esc 停止",
        OverlayVisualState::ForegroundTakeover => "Computer Use · 前台接管中 · 按 Esc 停止",
        OverlayVisualState::EmergencyStopped => "Computer Use · 已由 Esc 急停",
    }
}

pub fn overlay_hwnds() -> Vec<isize> {
    overlay_registry()
        .read()
        .map(|g| g.ordered.clone())
        .unwrap_or_default()
}

pub fn is_overlay_hwnd(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    overlay_registry()
        .read()
        .map(|g| g.set.contains(&hwnd))
        .unwrap_or(false)
}

pub fn overlay_snapshot() -> Vec<OverlayWindowSnapshot> {
    let state = current_overlay_state();
    let banner_text = banner_text_for_state(state).to_string();
    let hwnds = overlay_hwnds();
    let mut out = Vec::with_capacity(hwnds.len());
    for hwnd in hwnds {
        let h = HWND(hwnd as *mut c_void);
        let ex_style = unsafe { GetWindowLongW(h, GWL_EXSTYLE) as u32 };
        let mut affinity = 0u32;
        let _ = unsafe { GetWindowDisplayAffinity(h, &mut affinity) };
        out.push(OverlayWindowSnapshot {
            hwnd,
            ex_style,
            display_affinity: affinity,
            self_excluded: is_overlay_hwnd(hwnd),
            state,
            banner_text: banner_text.clone(),
        });
    }
    out
}

/// Pure single-press `VK_ESCAPE` edge evaluator.
pub fn process_esc_event(
    active_task: bool,
    suppressed: bool,
    is_key_down: bool,
    was_down: bool,
) -> bool {
    active_task && !suppressed && is_key_down && !was_down
}

pub fn esc_trigger_seq() -> u64 {
    ESC_TRIGGER_SEQ.load(Ordering::Acquire)
}

#[doc(hidden)]
pub fn is_active_task() -> bool {
    ACTIVE_TASK.load(Ordering::Acquire)
}

fn trigger_emergency_stop_and_cancel() {
    // Stateless one-shot Esc abort: immediately interrupt the running call (and any already-queued
    // calls captured at the previous esc_trigger_seq) without persisting a cross-call lock or popup.
    ESC_TRIGGER_SEQ.fetch_add(1, Ordering::AcqRel);
    if let Ok(guard) = ACTIVE_CANCEL_TOKEN.lock()
        && let Some(ref token) = *guard
    {
        token.cancel_from_emergency_stop();
    }
    set_overlay_state(OverlayVisualState::EmergencyStopped);
}

pub(crate) fn trigger_emergency_stop_from_polling() {
    trigger_emergency_stop_and_cancel();
}

pub(crate) fn poll_esc_if_active() {
    if !is_active_task() || current_esc_monitor_mode() == "wh_keyboard_ll" || is_esc_suppressed() {
        return;
    }
    let state = unsafe { GetAsyncKeyState(VK_ESCAPE.0 as i32) as u16 };
    if (state & 0x8000) != 0 {
        trigger_emergency_stop_from_polling();
    }
}

#[doc(hidden)]
pub fn handle_ll_esc_key_event(is_key_down: bool) -> bool {
    let was_down = ESC_WAS_DOWN.swap(is_key_down, Ordering::AcqRel);
    let active = ACTIVE_TASK.load(Ordering::Acquire);
    let suppressed = is_esc_suppressed();
    if process_esc_event(active, suppressed, is_key_down, was_down) {
        trigger_emergency_stop_and_cancel();
        true
    } else {
        false
    }
}

#[doc(hidden)]
pub fn set_active_task_for_test(active: bool, cancel_token: Option<CancelToken>) {
    if let Ok(mut guard) = ACTIVE_CANCEL_TOKEN.lock() {
        *guard = if active { cancel_token } else { None };
    }
    ACTIVE_TASK.store(active, Ordering::Release);
    if !active {
        ESC_WAS_DOWN.store(false, Ordering::Release);
    }
}

#[doc(hidden)]
pub fn set_esc_suppressed_for_test(suppressed: bool) {
    set_esc_suppressed_override(suppressed);
}

pub(crate) struct ActiveTaskGuard;

impl ActiveTaskGuard {
    pub(crate) fn enter(cancel_token: CancelToken) -> Self {
        ensure_overlay_initialized();
        if let Ok(mut guard) = ACTIVE_CANCEL_TOKEN.lock() {
            *guard = Some(cancel_token);
        }
        ACTIVE_TASK.store(true, Ordering::Release);
        set_overlay_state(OverlayVisualState::BackgroundActive);
        Self
    }
}

impl Drop for ActiveTaskGuard {
    fn drop(&mut self) {
        ACTIVE_TASK.store(false, Ordering::Release);
        if let Ok(mut guard) = ACTIVE_CANCEL_TOKEN.lock() {
            *guard = None;
        }
        if current_overlay_state() != OverlayVisualState::EmergencyStopped {
            set_overlay_state(OverlayVisualState::Idle);
        }
    }
}

pub fn set_overlay_state(state: OverlayVisualState) {
    CURRENT_VISUAL_STATE.store(state as u8, Ordering::Release);
    let tid = OVERLAY_THREAD_ID.load(Ordering::Acquire) as u32;
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_APP_SET_STATE, WPARAM(state as usize), LPARAM(0));
        }
    }
}

pub fn ensure_overlay_initialized() {
    OVERLAY_INIT_ONCE.get_or_init(|| {
        let (ready_tx, ready_rx) = mpsc::channel::<()>();
        let spawned = std::thread::Builder::new()
            .name("wcu-overlay-ui".to_string())
            .spawn(move || {
                run_overlay_ui_thread(ready_tx);
            });
        if spawned.is_ok() {
            let _ = ready_rx.recv_timeout(Duration::from_millis(500));
        } else {
            ESC_MONITOR_MODE.store(ESC_MODE_POLLING_FALLBACK, Ordering::Release);
        }
    });
}

fn state_accent_colorref(state: OverlayVisualState) -> COLORREF {
    // Win32 COLORREF is 0x00BBGGRR
    match state {
        OverlayVisualState::BackgroundActive => COLORREF(0x00D8_B400), // #00B4D8 cyan-blue
        OverlayVisualState::ForegroundTakeover => COLORREF(0x0000_98FF), // #FF9800 amber-orange
        OverlayVisualState::EmergencyStopped => COLORREF(0x0044_44EF), // #EF4444 crimson red
        OverlayVisualState::Idle => COLORREF(0x0000_0000),
    }
}

/// Interactive preview helper used by `--preview-overlay`: displays BackgroundActive (blue),
/// ForegroundTakeover (amber-orange), and EmergencyStopped (red) in sequence on the live desktop.
/// Pressing Esc exits early.
pub fn preview_overlay_demo(secs_per_state: u64) {
    ensure_overlay_initialized();
    let per_state_ms = secs_per_state.clamp(1, 15) * 1000;
    let stages = [
        (OverlayVisualState::BackgroundActive, per_state_ms),
        (OverlayVisualState::ForegroundTakeover, per_state_ms),
        (
            OverlayVisualState::EmergencyStopped,
            per_state_ms.min(EMERGENCY_TOAST_DURATION_MS as u64 + 250),
        ),
    ];

    for (state, duration_ms) in stages {
        set_overlay_state(state);
        let steps = (duration_ms / 50).max(1);
        for _ in 0..steps {
            let esc_down = (unsafe { GetAsyncKeyState(VK_ESCAPE.0 as i32) as u16 } & 0x8000) != 0;
            if esc_down {
                set_overlay_state(OverlayVisualState::Idle);
                std::thread::sleep(Duration::from_millis(80));
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    set_overlay_state(OverlayVisualState::Idle);
    std::thread::sleep(Duration::from_millis(80));
}

unsafe extern "system" fn ll_keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && lparam.0 != 0 {
        let msg = wparam.0 as u32;
        let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        if kb.vkCode == VK_ESCAPE.0 as u32 {
            match msg {
                WM_KEYDOWN | WM_SYSKEYDOWN => {
                    let _ = handle_ll_esc_key_event(true);
                }
                WM_KEYUP | WM_SYSKEYUP => {
                    let _ = handle_ll_esc_key_event(false);
                }
                _ => {}
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn overlay_border_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => unsafe {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if !hdc.is_invalid() {
                let mut rc = RECT::default();
                let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rc);
                let key_brush = CreateSolidBrush(TRANSPARENT_COLOR_KEY);
                let _ = FillRect(hdc, &rc, key_brush);
                let _ = DeleteObject(HGDIOBJ(key_brush.0));

                let state = current_overlay_state();
                if state != OverlayVisualState::Idle {
                    let scale = dpi_scale_for_hwnd(hwnd);
                    let border_px = scale_px(BASE_BORDER_THICKNESS_96DPI, scale).max(4);
                    let accent = CreateSolidBrush(state_accent_colorref(state));
                    let top = RECT {
                        left: 0,
                        top: 0,
                        right: rc.right,
                        bottom: border_px.min(rc.bottom),
                    };
                    let bottom = RECT {
                        left: 0,
                        top: (rc.bottom - border_px).max(0),
                        right: rc.right,
                        bottom: rc.bottom,
                    };
                    let left = RECT {
                        left: 0,
                        top: 0,
                        right: border_px.min(rc.right),
                        bottom: rc.bottom,
                    };
                    let right = RECT {
                        left: (rc.right - border_px).max(0),
                        top: 0,
                        right: rc.right,
                        bottom: rc.bottom,
                    };
                    let _ = FillRect(hdc, &top, accent);
                    let _ = FillRect(hdc, &bottom, accent);
                    let _ = FillRect(hdc, &left, accent);
                    let _ = FillRect(hdc, &right, accent);
                    let _ = DeleteObject(HGDIOBJ(accent.0));
                }
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        },
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn overlay_banner_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => unsafe {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if !hdc.is_invalid() {
                let mut rc = RECT::default();
                let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rc);
                let scale = dpi_scale_for_hwnd(hwnd);
                let state = current_overlay_state();
                let accent_color = state_accent_colorref(state);

                let bg_brush = CreateSolidBrush(BANNER_BG_COLOR);
                let _ = FillRect(hdc, &rc, bg_brush);

                // Crisp capsule outline in the current state's accent color.
                let pen_width = scale_px(2.5, scale).max(2);
                let inset = (pen_width / 2).max(1);
                let corner = (rc.bottom - rc.top).max(16);
                let border_pen = CreatePen(PS_SOLID, pen_width, accent_color);
                let old_pen = SelectObject(hdc, HGDIOBJ(border_pen.0));
                let old_brush = SelectObject(hdc, HGDIOBJ(bg_brush.0));
                let _ = RoundRect(
                    hdc,
                    inset,
                    inset,
                    rc.right - inset,
                    rc.bottom - inset,
                    corner,
                    corner,
                );
                let _ = SelectObject(hdc, old_brush);
                let _ = SelectObject(hdc, old_pen);
                let _ = DeleteObject(HGDIOBJ(border_pen.0));
                let _ = DeleteObject(HGDIOBJ(bg_brush.0));

                let text = banner_text_for_state(state);
                if !text.is_empty() {
                    let font_px = scale_px(BASE_BANNER_FONT_PX_96DPI, scale);
                    let font = CreateFontW(
                        -font_px,
                        0,
                        0,
                        0,
                        FW_SEMIBOLD.0 as i32,
                        0,
                        0,
                        0,
                        DEFAULT_CHARSET,
                        OUT_DEFAULT_PRECIS,
                        CLIP_DEFAULT_PRECIS,
                        CLEARTYPE_QUALITY,
                        (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
                        w!("Microsoft YaHei UI"),
                    );
                    let old_font = SelectObject(hdc, HGDIOBJ(font.0));
                    let _ = SetBkMode(hdc, TRANSPARENT);
                    let _ = SetTextColor(hdc, COLORREF(0x00FF_FFFF));

                    let mut wide: Vec<u16> = text.encode_utf16().collect();
                    let mut calc_rc = RECT::default();
                    let _ = DrawTextW(
                        hdc,
                        &mut wide,
                        &mut calc_rc,
                        DT_CALCRECT | DT_LEFT | DT_SINGLELINE,
                    );
                    let text_w = (calc_rc.right - calc_rc.left).max(0);
                    let dot_diam = scale_px(13.0, scale);
                    let dot_gap = scale_px(13.0, scale);
                    let min_margin = scale_px(22.0, scale);
                    let group_w = dot_diam + dot_gap + text_w;
                    let pill_w = (rc.right - rc.left).max(1);
                    let group_left = ((pill_w - group_w) / 2).max(min_margin);
                    let dot_top = ((rc.bottom - rc.top) - dot_diam) / 2;

                    // Status indicator dot centered vertically alongside the label.
                    let accent_brush = CreateSolidBrush(accent_color);
                    let null_pen = GetStockObject(NULL_PEN);
                    let old_dot_pen = SelectObject(hdc, null_pen);
                    let old_dot_brush = SelectObject(hdc, HGDIOBJ(accent_brush.0));
                    let _ = Ellipse(
                        hdc,
                        group_left,
                        dot_top,
                        group_left + dot_diam + 1,
                        dot_top + dot_diam + 1,
                    );
                    let _ = SelectObject(hdc, old_dot_brush);
                    let _ = SelectObject(hdc, old_dot_pen);
                    let _ = DeleteObject(HGDIOBJ(accent_brush.0));

                    let mut text_rc = RECT {
                        left: group_left + dot_diam + dot_gap,
                        top: 0,
                        right: rc.right - min_margin,
                        bottom: rc.bottom,
                    };
                    let _ = DrawTextW(
                        hdc,
                        &mut wide,
                        &mut text_rc,
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                    );
                    let _ = SelectObject(hdc, old_font);
                    let _ = DeleteObject(HGDIOBJ(font.0));
                }
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        },
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct MonitorOverlayLayout {
    border_x: i32,
    border_y: i32,
    border_w: i32,
    border_h: i32,
    banner_x: i32,
    banner_y: i32,
    banner_w: i32,
    banner_h: i32,
}

fn compute_monitor_overlay_layout(
    mon_x: i32,
    mon_y: i32,
    mon_w: i32,
    mon_h: i32,
    scale: f64,
) -> MonitorOverlayLayout {
    let eff_scale = scale.clamp(1.0, 3.0);
    let safe_w = mon_w.max(320);
    let safe_h = mon_h.max(240);
    let side_margin = scale_px(48.0, eff_scale);
    let max_banner_w = (safe_w - side_margin).max(240).min(safe_w);
    let banner_w = scale_px(BASE_BANNER_WIDTH_96DPI, eff_scale).min(max_banner_w);
    let banner_h = scale_px(BASE_BANNER_HEIGHT_96DPI, eff_scale).min(safe_h);
    let banner_x = mon_x + (safe_w - banner_w) / 2;
    let banner_y = mon_y + scale_px(BASE_BANNER_TOP_MARGIN_96DPI, eff_scale);
    MonitorOverlayLayout {
        border_x: mon_x,
        border_y: mon_y,
        border_w: safe_w,
        border_h: safe_h,
        banner_x,
        banner_y,
        banner_w,
        banner_h,
    }
}

fn collect_monitor_overlay_layouts() -> Vec<MonitorOverlayLayout> {
    let mut monitors = enumerate_monitors(query_system_dpi());
    monitors.retain(|m| m.bounds.w > 0 && m.bounds.h > 0);
    // Keep primary monitor first for deterministic ordering and timer anchoring.
    monitors.sort_by_key(|m| (!m.primary, m.bounds.x, m.bounds.y));

    if monitors.is_empty() {
        let sw = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(640);
        let sh = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(480);
        return vec![compute_monitor_overlay_layout(
            0,
            0,
            sw,
            sh,
            system_dpi_scale(),
        )];
    }

    monitors
        .into_iter()
        .map(|m| {
            compute_monitor_overlay_layout(
                m.bounds.x,
                m.bounds.y,
                m.bounds.w as i32,
                m.bounds.h as i32,
                m.scale,
            )
        })
        .collect()
}

fn create_overlay_windows_for_monitor(
    hinst: HINSTANCE,
    border_cls: windows::core::PCWSTR,
    banner_cls: windows::core::PCWSTR,
    layout: MonitorOverlayLayout,
) -> Option<(HWND, HWND)> {
    unsafe {
        let ex_style =
            WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;

        let border_hwnd = CreateWindowExW(
            ex_style,
            border_cls,
            w!(""),
            WS_POPUP,
            layout.border_x,
            layout.border_y,
            layout.border_w,
            layout.border_h,
            None,
            None,
            Some(hinst),
            None,
        )
        .ok()?;

        let banner_hwnd = CreateWindowExW(
            ex_style,
            banner_cls,
            w!(""),
            WS_POPUP,
            layout.banner_x,
            layout.banner_y,
            layout.banner_w,
            layout.banner_h,
            None,
            None,
            Some(hinst),
            None,
        )
        .ok();

        let Some(banner_hwnd) = banner_hwnd else {
            let _ = DestroyWindow(border_hwnd);
            return None;
        };

        // Re-assert exact physical bounds after creation so mixed-DPI secondary monitors stay crisp.
        let _ = SetWindowPos(
            border_hwnd,
            None,
            layout.border_x,
            layout.border_y,
            layout.border_w,
            layout.border_h,
            SWP_NOACTIVATE | SWP_NOZORDER,
        );
        let _ = SetWindowPos(
            banner_hwnd,
            None,
            layout.banner_x,
            layout.banner_y,
            layout.banner_w,
            layout.banner_h,
            SWP_NOACTIVATE | SWP_NOZORDER,
        );

        let _ = SetLayeredWindowAttributes(
            border_hwnd,
            TRANSPARENT_COLOR_KEY,
            235,
            LWA_COLORKEY | LWA_ALPHA,
        );
        let _ = SetLayeredWindowAttributes(banner_hwnd, COLORREF(0), 242, LWA_ALPHA);
        let rgn = CreateRoundRectRgn(
            0,
            0,
            layout.banner_w + 1,
            layout.banner_h + 1,
            layout.banner_h,
            layout.banner_h,
        );
        if !rgn.is_invalid() {
            // SetWindowRgn takes ownership of rgn on non-zero return.
            if SetWindowRgn(banner_hwnd, Some(rgn), false) == 0 {
                let _ = DeleteObject(HGDIOBJ(rgn.0));
            }
        }

        let _ = SetWindowDisplayAffinity(
            border_hwnd,
            WINDOW_DISPLAY_AFFINITY(WDA_EXCLUDEFROMCAPTURE_VAL),
        );
        let _ = SetWindowDisplayAffinity(
            banner_hwnd,
            WINDOW_DISPLAY_AFFINITY(WDA_EXCLUDEFROMCAPTURE_VAL),
        );

        let _ = ShowWindow(border_hwnd, SW_HIDE);
        let _ = ShowWindow(banner_hwnd, SW_HIDE);

        Some((border_hwnd, banner_hwnd))
    }
}

fn create_overlay_windows(hinst: HINSTANCE) -> Vec<(HWND, HWND)> {
    unsafe {
        let border_cls = w!("AgyOverlayBorderClass");
        let banner_cls = w!("AgyOverlayBannerClass");

        let wc_border = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(overlay_border_wndproc),
            hInstance: hinst,
            lpszClassName: border_cls,
            ..Default::default()
        };
        let wc_banner = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(overlay_banner_wndproc),
            hInstance: hinst,
            lpszClassName: banner_cls,
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc_border);
        let _ = RegisterClassExW(&wc_banner);

        let layouts = collect_monitor_overlay_layouts();
        let mut pairs = Vec::with_capacity(layouts.len());
        for layout in layouts {
            if let Some(pair) =
                create_overlay_windows_for_monitor(hinst, border_cls, banner_cls, layout)
            {
                pairs.push(pair);
            }
        }
        pairs
    }
}

fn apply_overlay_visual_state(pairs: &[(HWND, HWND)], state: OverlayVisualState) {
    unsafe {
        let timer_hwnd = pairs.first().map(|(b, _)| *b).filter(|h| !h.is_invalid());
        if let Some(th) = timer_hwnd {
            let _ = KillTimer(Some(th), TIMER_EMERGENCY_TOAST_HIDE);
        }
        if state == OverlayVisualState::Idle {
            for &(border_hwnd, banner_hwnd) in pairs {
                if !border_hwnd.is_invalid() {
                    let _ = ShowWindow(border_hwnd, SW_HIDE);
                }
                if !banner_hwnd.is_invalid() {
                    let _ = ShowWindow(banner_hwnd, SW_HIDE);
                }
            }
            return;
        }
        for &(border_hwnd, banner_hwnd) in pairs {
            if !border_hwnd.is_invalid() {
                let _ = SetWindowPos(
                    border_hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                let _ = ShowWindow(border_hwnd, SW_SHOWNA);
                let _ = InvalidateRect(Some(border_hwnd), None, false);
            }
            if !banner_hwnd.is_invalid() {
                let _ = SetWindowPos(
                    banner_hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                let _ = ShowWindow(banner_hwnd, SW_SHOWNA);
                let _ = InvalidateRect(Some(banner_hwnd), None, false);
            }
        }
        if state == OverlayVisualState::EmergencyStopped
            && let Some(th) = timer_hwnd
        {
            let _ = SetTimer(
                Some(th),
                TIMER_EMERGENCY_TOAST_HIDE,
                EMERGENCY_TOAST_DURATION_MS,
                None,
            );
        }
    }
}

fn run_overlay_ui_thread(ready_tx: mpsc::Sender<()>) {
    init_dpi_awareness();
    let _ = try_switch_thread_desktop_to_default();
    let tid = unsafe { GetCurrentThreadId() };
    OVERLAY_THREAD_ID.store(tid as u64, Ordering::Release);

    let hinst = unsafe {
        GetModuleHandleW(None)
            .map(|m| HINSTANCE(m.0))
            .unwrap_or_default()
    };

    let pairs = create_overlay_windows(hinst);
    if !pairs.is_empty()
        && let Ok(mut reg) = overlay_registry().write()
    {
        reg.ordered.clear();
        reg.set.clear();
        for &(b, p) in &pairs {
            let b_val = b.0 as isize;
            let p_val = p.0 as isize;
            reg.ordered.push(b_val);
            reg.ordered.push(p_val);
            reg.set.insert(b_val);
            reg.set.insert(p_val);
        }
    }

    let hook: Option<HHOOK> =
        unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), Some(hinst), 0).ok() };

    if hook.is_some() {
        ESC_MONITOR_MODE.store(ESC_MODE_WH_KEYBOARD_LL, Ordering::Release);
    } else {
        ESC_MONITOR_MODE.store(ESC_MODE_POLLING_FALLBACK, Ordering::Release);
    }

    let _ = ready_tx.send(());

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_APP_SET_STATE {
                let state = OverlayVisualState::from_u8(msg.wParam.0 as u8);
                apply_overlay_visual_state(&pairs, state);
                continue;
            }
            if msg.message == WM_TIMER
                && msg.wParam.0 == TIMER_EMERGENCY_TOAST_HIDE
                && !ACTIVE_TASK.load(Ordering::Acquire)
                && current_overlay_state() == OverlayVisualState::EmergencyStopped
            {
                CURRENT_VISUAL_STATE.store(OverlayVisualState::Idle as u8, Ordering::Release);
                apply_overlay_visual_state(&pairs, OverlayVisualState::Idle);
                continue;
            }
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
        if let Some(hh) = hook {
            let _ = UnhookWindowsHookEx(hh);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_esc_event_requires_active_unsuppressed_rising_edge() {
        // Active task, unsuppressed, rising edge (down && !was_down) -> triggers.
        assert!(process_esc_event(true, false, true, false));
        // Auto-repeat while held (was_down == true) -> ignored.
        assert!(!process_esc_event(true, false, true, true));
        // Key up -> ignored.
        assert!(!process_esc_event(true, false, false, true));
        // Idle (active_task == false) -> ignored.
        assert!(!process_esc_event(false, false, true, false));
        // Suppressed (synthetic Escape) -> ignored.
        assert!(!process_esc_event(true, true, true, false));
    }

    #[test]
    fn idle_esc_does_not_trigger_or_advance_seq() {
        let _lock = acquire_global_state_test_lock();
        set_active_task_for_test(false, None);
        set_esc_suppressed_for_test(false);

        let before = esc_trigger_seq();
        assert!(!handle_ll_esc_key_event(true));
        assert!(!handle_ll_esc_key_event(false));
        assert_eq!(esc_trigger_seq(), before);
    }

    #[test]
    fn active_esc_cancels_active_token_statelessly_without_global_lock() {
        let _lock = acquire_global_state_test_lock();
        let token = CancelToken::new();
        set_active_task_for_test(true, Some(token.clone()));
        set_esc_suppressed_for_test(false);

        let before = esc_trigger_seq();
        assert!(handle_ll_esc_key_event(true));
        assert_eq!(esc_trigger_seq(), before + 1);
        assert!(token.is_esc_cancelled());
        // Stateless: global emergency stop flag is never locked across calls.
        assert!(!crate::platform::input::is_emergency_stopped());
        // Auto-repeat while held does not re-trigger.
        assert!(!handle_ll_esc_key_event(true));
        let _ = handle_ll_esc_key_event(false);

        set_active_task_for_test(false, None);
    }

    #[test]
    fn monitor_overlay_layout_centers_per_monitor_dpi_and_handles_negative_origins() {
        // Primary landscape 4K @ 150% DPI
        let primary = compute_monitor_overlay_layout(0, 0, 3840, 2160, 1.5);
        assert_eq!(primary.border_x, 0);
        assert_eq!(primary.border_y, 0);
        assert_eq!(primary.border_w, 3840);
        assert_eq!(primary.border_h, 2160);
        assert_eq!(primary.banner_w, 840);
        assert_eq!(primary.banner_h, 78);
        assert_eq!(primary.banner_x, 1500);
        assert_eq!(primary.banner_y, 24);

        // Secondary portrait 4K @ 150% DPI with negative top offset
        let portrait = compute_monitor_overlay_layout(3840, -1094, 2160, 3840, 1.5);
        assert_eq!(portrait.border_x, 3840);
        assert_eq!(portrait.border_y, -1094);
        assert_eq!(portrait.banner_w, 840);
        assert_eq!(portrait.banner_h, 78);
        assert_eq!(portrait.banner_x, 3840 + (2160 - 840) / 2);
        assert_eq!(portrait.banner_y, -1094 + 24);

        // Left-side 1080p @ 100% DPI with negative X origin
        let left_hd = compute_monitor_overlay_layout(-1920, 0, 1920, 1080, 1.0);
        assert_eq!(left_hd.banner_w, 560);
        assert_eq!(left_hd.banner_h, 52);
        assert_eq!(left_hd.banner_x, -1920 + (1920 - 560) / 2);
        assert_eq!(left_hd.banner_y, 16);
    }
}
