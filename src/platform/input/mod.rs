pub mod clipboard;
pub mod keys;
pub mod release_guard;
pub mod takeover;

pub use keys::{
    InputMode, MouseButton, ParsedKeyChord, is_extended_vk, parse_input_mode, parse_key_chord,
    parse_modifier_keys, parse_mouse_button, parse_single_vk,
};
pub use release_guard::InputReleaseGuard;
pub use takeover::{
    SendInputFailure, SessionInputPrefs, Tier3ProcessMutex, TurnCleanupReport, TurnInputLease,
    check_esc_key, dispatch_send_input, is_emergency_stopped, is_esc_suppressed,
    reset_emergency_stop,
};

use crate::error::{AppError, AppResult};
use crate::platform::window::{OcclusionState, check_input_occlusion, hwnd_from_isize, win_guard};
use crate::types::{ActionResult, CancelToken, Rect, format_hwnd};
use keys::{
    TypedCharPlan, button_dblclk_msg, button_msgs, is_alt_vk, is_caps_lock_on,
    keyboard_layout_for_thread, make_key_input, make_mouse_input, make_unicode_input,
    mk_modifier_flags, plan_typed_text, sendinput_mouse_flags,
};
use release_guard::HeldInputEntry;
use std::time::{Duration, Instant};
use takeover::{
    EscSuppressionGuard, ForegroundSession, ensure_not_stopped_with_cancel,
    sleep_checking_esc_and_cancel,
};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MAPVK_VK_TO_VSC, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MapVirtualKeyW, VIRTUAL_KEY, VK_CONTROL, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CWP_SKIPDISABLED, CWP_SKIPINVISIBLE, CWP_SKIPTRANSPARENT, ChildWindowFromPointEx,
    GCL_STYLE, GUITHREADINFO, GetClassLongPtrW, GetGUIThreadInfo, GetSystemMetrics, GetWindowRect,
    GetWindowThreadProcessId, IsChild, IsWindow, PostMessageW, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WM_CHAR, WM_KEYDOWN, WM_KEYUP,
    WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PASTE, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

/// Normalizes a physical screen coordinate `(px, py)` into `0..=65535` across the virtual desktop
/// `(vx, vy, vw, vh)` for `SendInput` with `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`.
pub fn normalize_virtual_screen_coord(
    px: i32,
    py: i32,
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
) -> (i32, i32) {
    let denom_x = (vw - 1).max(1) as i64;
    let denom_y = (vh - 1).max(1) as i64;
    let rel_x = (px as i64) - (vx as i64);
    let rel_y = (py as i64) - (vy as i64);

    let nx = ((rel_x * 65535 + denom_x / 2) / denom_x).clamp(0, 65535) as i32;
    let ny = ((rel_y * 65535 + denom_y / 2) / denom_y).clamp(0, 65535) as i32;
    (nx, ny)
}

fn current_virtual_screen_bounds() -> (i32, i32, i32, i32) {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        (vx, vy, vw, vh)
    }
}

#[inline]
fn make_lparam(low: i32, high: i32) -> LPARAM {
    let lo = (low as i16 as u16) as usize;
    let hi = (high as i16 as u16) as usize;
    LPARAM((lo | (hi << 16)) as isize)
}

#[inline]
fn make_wparam_i16_high(low: u16, high: i16) -> WPARAM {
    let lo = low as usize;
    let hi = (high as u16) as usize;
    WPARAM(lo | (hi << 16))
}

fn append_cleanup_to_err(mut err: AppError, cleanup_errors: &[String]) -> AppError {
    if !cleanup_errors.is_empty() {
        err.message = format!(
            "{}; cleanup_errors: [{}]",
            err.message,
            cleanup_errors.join("; ")
        );
    }
    err
}

fn append_cleanup_to_detail(detail: Option<String>, cleanup_errors: &[String]) -> Option<String> {
    if cleanup_errors.is_empty() {
        return detail;
    }
    let joined = format!("cleanup_errors=[{}]", cleanup_errors.join("; "));
    match detail {
        Some(d) if !d.is_empty() => Some(format!("{d}; {joined}")),
        _ => Some(joined),
    }
}

fn guard_before_action(
    hwnd: isize,
    expected_title: Option<&str>,
    allow_occluded: bool,
) -> AppResult<()> {
    let status = win_guard(hwnd, expected_title, allow_occluded)?;
    if !status.ok {
        let code = match status.reason.as_deref() {
            Some("window_closed") => "window_closed",
            Some("window_cloaked_or_other_desktop") => "window_cloaked_or_other_desktop",
            Some("window_minimized") => "window_minimized",
            Some("modal_blocking") => "modal_blocking",
            Some("title_mismatch") => "title_mismatch",
            Some("window_occluded") => "window_occluded",
            _ => "guardrail_refused",
        };
        let msg = match status.reason.as_deref() {
            Some("modal_blocking") => format!(
                "Window {} is blocked by modal {} ('{}')",
                format_hwnd(hwnd),
                status.blocker_hwnd.map(format_hwnd).unwrap_or_default(),
                status.blocker_title.unwrap_or_default()
            ),
            Some("window_occluded") => format!(
                "Window {} is occluded by {} ('{}')",
                format_hwnd(hwnd),
                status.blocker_hwnd.map(format_hwnd).unwrap_or_default(),
                status.blocker_title.unwrap_or_default()
            ),
            Some(r) => format!("Guardrail '{r}' refused action on {}", format_hwnd(hwnd)),
            None => format!("Guardrail refused action on {}", format_hwnd(hwnd)),
        };
        return Err(AppError::guardrail(code, msg));
    }
    Ok(())
}

/// Converts window-local physical `(win_x, win_y)` to screen `(sx, sy)` and performs recursive
/// `ChildWindowFromPointEx` hit-testing strictly inside `hwnd` so occluded background windows
/// resolve their exact child HWND without hitting top-level occluders.
fn resolve_child_at_window_point(
    hwnd: HWND,
    win_x: i32,
    win_y: i32,
) -> AppResult<(HWND, i32, i32, i32, i32)> {
    unsafe {
        let mut wr = RECT::default();
        GetWindowRect(hwnd, &mut wr)
            .map_err(|e| AppError::win32(format!("GetWindowRect failed: {e}")))?;
        let sx = wr.left + win_x;
        let sy = wr.top + win_y;

        let mut cur = hwnd;
        let flags = CWP_SKIPINVISIBLE | CWP_SKIPDISABLED | CWP_SKIPTRANSPARENT;
        for _ in 0..32 {
            let mut pt = POINT { x: sx, y: sy };
            if !ScreenToClient(cur, &mut pt).as_bool() {
                break;
            }
            let child = ChildWindowFromPointEx(cur, pt, flags);
            if child.is_invalid() || child == cur {
                break;
            }
            cur = child;
        }

        let mut client_pt = POINT { x: sx, y: sy };
        let _ = ScreenToClient(cur, &mut client_pt);
        Ok((cur, client_pt.x, client_pt.y, sx, sy))
    }
}

fn window_point_to_screen(hwnd: HWND, win_x: i32, win_y: i32) -> AppResult<(i32, i32)> {
    unsafe {
        let mut wr = RECT::default();
        GetWindowRect(hwnd, &mut wr)
            .map_err(|e| AppError::win32(format!("GetWindowRect failed: {e}")))?;
        Ok((wr.left + win_x, wr.top + win_y))
    }
}

fn post_msg(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> AppResult<()> {
    unsafe {
        PostMessageW(Some(hwnd), msg, wparam, lparam).map_err(|e| {
            let uipi_hint = if e.code().0 as u32 == 0x8007_0005 {
                " (UIPI access denied: target window is elevated/admin while this process is non-elevated)"
            } else {
                ""
            };
            AppError::win32(format!(
                "PostMessageW(0x{msg:04x}) failed: {e}{uipi_hint}"
            ))
        })
    }
}

fn window_supports_dblclk(hwnd: HWND) -> bool {
    let style = unsafe { GetClassLongPtrW(hwnd, GCL_STYLE) };
    (style & (CS_DBLCLKS.0 as usize)) != 0
}

pub fn win_click(
    hwnd: isize,
    x: i32,
    y: i32,
    button: &str,
    clicks: u32,
    mode: &str,
    expected_title: Option<&str>,
) -> AppResult<ActionResult> {
    let mut cleanup_sink = Vec::new();
    win_click_with_context(
        hwnd,
        x,
        y,
        button,
        clicks,
        mode,
        None,
        expected_title,
        None,
        None,
        None,
        &mut cleanup_sink,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn win_click_with_context(
    hwnd: isize,
    x: i32,
    y: i32,
    button: &str,
    clicks: u32,
    mode: &str,
    modifiers: Option<&str>,
    expected_title: Option<&str>,
    deadline: Option<Instant>,
    cancel: Option<&CancelToken>,
    lease: Option<&mut TurnInputLease>,
    cleanup_sink: &mut Vec<String>,
) -> AppResult<ActionResult> {
    ensure_not_stopped_with_cancel(deadline, cancel)?;
    let btn = parse_mouse_button(button)?;
    let parsed_mode = parse_input_mode(mode)?;
    let mod_vks = match modifiers {
        Some(m) => parse_modifier_keys(m)?,
        None => Vec::new(),
    };
    if parsed_mode == InputMode::Background && !mod_vks.is_empty() {
        return Err(AppError::guardrail(
            "background_modifiers_unsupported",
            "win_click with modifiers is unreliable in explicit mode='background' because apps check synchronous GetKeyState(); use mode='auto' or mode='foreground'",
        ));
    }
    let clicks = clicks.min(3);

    let use_tier3 = match parsed_mode {
        InputMode::Foreground => true,
        InputMode::Background => false,
        InputMode::Auto => !mod_vks.is_empty(),
    };
    guard_before_action(hwnd, expected_title, true)?;

    let h = hwnd_from_isize(hwnd);
    let mut release_guard = InputReleaseGuard::new();

    if !use_tier3 {
        let (child, cx, cy, _sx, _sy) = resolve_child_at_window_point(h, x, y)?;
        let lp = make_lparam(cx, cy);
        let child_isize = child.0 as isize;

        if clicks == 0 {
            ensure_not_stopped_with_cancel(deadline, cancel)?;
            post_msg(child, WM_MOUSEMOVE, WPARAM(0), lp)?;
            return Ok(ActionResult {
                ok: true,
                tier: 2,
                method: "win32_bg_hover".to_string(),
                hwnd,
                hwnd_hex: format_hwnd(hwnd),
                takeover_used: false,
                takeover_ms: 0,
                x: Some(x),
                y: Some(y),
                detail: Some(format!("child={}", format_hwnd(child_isize))),
                verified: None,
                changed_pixels: None,
                popups: Vec::new(),
                matched_text: None,
                matched_bbox: None,
            });
        }

        let (down_msg, up_msg, mk_flag) = button_msgs(btn);
        let dblclk_msg = button_dblclk_msg(btn);
        let supports_dblclk = clicks >= 2 && window_supports_dblclk(child);
        let mut used_dblclk = false;

        for i in 0..clicks {
            let press_msg = if i == 1 && supports_dblclk {
                used_dblclk = true;
                dblclk_msg
            } else {
                down_msg
            };
            if let Err(err) = ensure_not_stopped_with_cancel(deadline, cancel)
                .and_then(|_| post_msg(child, WM_MOUSEMOVE, WPARAM(0), lp))
                .and_then(|_| {
                    post_msg(child, press_msg, WPARAM(mk_flag), lp)?;
                    release_guard.record_tier2_mouse(child_isize, btn, cx, cy);
                    Ok(())
                })
                .and_then(|_| sleep_checking_esc_and_cancel(15, deadline, cancel))
                .and_then(|_| {
                    post_msg(child, up_msg, WPARAM(0), lp)?;
                    release_guard.mark_mouse_released(btn);
                    Ok(())
                })
            {
                let errs = release_guard.release_all();
                cleanup_sink.extend(errs.iter().cloned());
                return Err(append_cleanup_to_err(err, &errs));
            }
            if i + 1 < clicks
                && let Err(err) = sleep_checking_esc_and_cancel(25, deadline, cancel)
            {
                let errs = release_guard.release_all();
                cleanup_sink.extend(errs.iter().cloned());
                return Err(append_cleanup_to_err(err, &errs));
            }
        }

        let detail = if used_dblclk {
            format!("child={} dblclk=true", format_hwnd(child_isize))
        } else {
            format!("child={}", format_hwnd(child_isize))
        };

        return Ok(ActionResult {
            ok: true,
            tier: 2,
            method: "win32_bg_click".to_string(),
            hwnd,
            hwnd_hex: format_hwnd(hwnd),
            takeover_used: false,
            takeover_ms: 0,
            x: Some(x),
            y: Some(y),
            detail: Some(detail),
            verified: None,
            changed_pixels: None,
            popups: Vec::new(),
            matched_text: None,
            matched_bbox: None,
        });
    }

    let (sx, sy) = window_point_to_screen(h, x, y)?;
    let guard = ForegroundSession::enter(h, false, deadline, cancel, lease, cleanup_sink)?;
    match check_input_occlusion(h, Rect::new(sx, sy, 1, 1)) {
        OcclusionState::Clear => {}
        OcclusionState::Occluded {
            hwnd: occ_hwnd,
            title: occ_title,
        } => {
            let errs = guard.finish();
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(
                AppError::guardrail(
                    "window_occluded",
                    format!(
                        "Target point ({sx}, {sy}) on {} remains occluded by {} ('{}')",
                        format_hwnd(hwnd),
                        format_hwnd(occ_hwnd),
                        occ_title
                    ),
                ),
                &errs,
            ));
        }
        OcclusionState::Unknown { reason } => {
            let errs = guard.finish();
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(
                AppError::guardrail(
                    "window_occluded",
                    format!(
                        "Target point ({sx}, {sy}) on {} occlusion unknown ({reason})",
                        format_hwnd(hwnd),
                    ),
                ),
                &errs,
            ));
        }
    }

    if guard.switched_foreground()
        && let Err(err) = sleep_checking_esc_and_cancel(40, deadline, cancel)
    {
        let errs = guard.finish();
        cleanup_sink.extend(errs.iter().cloned());
        return Err(append_cleanup_to_err(err, &errs));
    }

    let (vx, vy, vw, vh) = current_virtual_screen_bounds();
    let (nx, ny) = normalize_virtual_screen_coord(sx, sy, vx, vy, vw, vh);
    let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;

    if clicks == 0 {
        if let Err(err) = ensure_not_stopped_with_cancel(deadline, cancel) {
            let errs = guard.finish();
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }
        if let Err(fail) = dispatch_send_input(&[make_mouse_input(nx, ny, 0, move_flags)]) {
            let errs = guard.finish();
            cleanup_sink.extend(errs.iter().cloned());
            return Err(fail.into_app_error(&errs));
        }
        if let Err(err) = sleep_checking_esc_and_cancel(15, deadline, cancel) {
            let errs = guard.finish();
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }
        let takeover_ms = guard.elapsed_ms();
        let cleanup_errors = guard.finish();
        cleanup_sink.extend(cleanup_errors.iter().cloned());
        return Ok(ActionResult {
            ok: true,
            tier: 3,
            method: "win32_fg_hover".to_string(),
            hwnd,
            hwnd_hex: format_hwnd(hwnd),
            takeover_used: true,
            takeover_ms,
            x: Some(x),
            y: Some(y),
            detail: append_cleanup_to_detail(None, &cleanup_errors),
            verified: None,
            changed_pixels: None,
            popups: Vec::new(),
            matched_text: None,
            matched_bbox: None,
        });
    }

    if !mod_vks.is_empty() {
        let mod_downs: Vec<_> = mod_vks
            .iter()
            .map(|&vk| make_key_input(vk, false))
            .collect();
        match dispatch_send_input(&mod_downs) {
            Ok(_) => {
                for &vk in &mod_vks {
                    release_guard.record_tier3_key(vk.0);
                }
            }
            Err(fail) => {
                for &vk in mod_vks.iter().take(fail.sent) {
                    release_guard.record_tier3_key(vk.0);
                }
                let mut errs = release_guard.release_all();
                errs.extend(guard.finish());
                cleanup_sink.extend(errs.iter().cloned());
                return Err(fail.into_app_error(&errs));
            }
        }
        if let Err(err) = sleep_checking_esc_and_cancel(12, deadline, cancel) {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }
    }

    let (down_flag, up_flag) = sendinput_mouse_flags(btn);

    for i in 0..clicks {
        if let Err(err) = ensure_not_stopped_with_cancel(deadline, cancel) {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }

        let down_batch = [
            make_mouse_input(nx, ny, 0, move_flags),
            make_mouse_input(
                nx,
                ny,
                0,
                down_flag | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            ),
        ];
        match dispatch_send_input(&down_batch) {
            Ok(_) => release_guard.record_tier3_mouse(btn, nx, ny),
            Err(fail) => {
                if fail.sent >= 2 {
                    release_guard.record_tier3_mouse(btn, nx, ny);
                }
                let mut errs = release_guard.release_all();
                errs.extend(guard.finish());
                cleanup_sink.extend(errs.iter().cloned());
                return Err(fail.into_app_error(&errs));
            }
        }

        if let Err(err) = sleep_checking_esc_and_cancel(15, deadline, cancel) {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }

        let up_batch = [make_mouse_input(
            nx,
            ny,
            0,
            up_flag | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        )];
        match dispatch_send_input(&up_batch) {
            Ok(_) => release_guard.mark_mouse_released(btn),
            Err(fail) => {
                let mut errs = release_guard.release_all();
                errs.extend(guard.finish());
                cleanup_sink.extend(errs.iter().cloned());
                return Err(fail.into_app_error(&errs));
            }
        }

        if i + 1 < clicks
            && let Err(err) = sleep_checking_esc_and_cancel(25, deadline, cancel)
        {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }
    }

    if !mod_vks.is_empty() {
        if let Err(err) = sleep_checking_esc_and_cancel(8, deadline, cancel) {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }
        let mod_ups: Vec<_> = mod_vks
            .iter()
            .rev()
            .map(|&vk| make_key_input(vk, true))
            .collect();
        match dispatch_send_input(&mod_ups) {
            Ok(_) => {
                for &vk in mod_vks.iter().rev() {
                    release_guard.mark_key_released(vk.0);
                }
            }
            Err(fail) => {
                for &vk in mod_vks.iter().rev().take(fail.sent) {
                    release_guard.mark_key_released(vk.0);
                }
                let mut errs = release_guard.release_all();
                errs.extend(guard.finish());
                cleanup_sink.extend(errs.iter().cloned());
                return Err(fail.into_app_error(&errs));
            }
        }
    }

    if let Err(err) = sleep_checking_esc_and_cancel(15, deadline, cancel) {
        let mut errs = release_guard.release_all();
        errs.extend(guard.finish());
        cleanup_sink.extend(errs.iter().cloned());
        return Err(append_cleanup_to_err(err, &errs));
    }

    let takeover_ms = guard.elapsed_ms();
    let cleanup_errors = guard.finish();
    cleanup_sink.extend(cleanup_errors.iter().cloned());

    let base_detail = modifiers
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|m| format!("modifiers={m}"));

    Ok(ActionResult {
        ok: true,
        tier: 3,
        method: "win32_fg_click".to_string(),
        hwnd,
        hwnd_hex: format_hwnd(hwnd),
        takeover_used: true,
        takeover_ms,
        x: Some(x),
        y: Some(y),
        detail: append_cleanup_to_detail(base_detail, &cleanup_errors),
        verified: None,
        changed_pixels: None,
        popups: Vec::new(),
        matched_text: None,
        matched_bbox: None,
    })
}

/// Turn-scoped low-level mouse action: `"move"` (hover or drag-move), `"down"`, or `"up"`.
/// All held buttons/modifiers are recorded in `lease` and guaranteed auto-released on turn exit.
#[allow(clippy::too_many_arguments)]
pub fn win_mouse_with_context(
    hwnd: isize,
    x: i32,
    y: i32,
    action: &str,
    button: &str,
    mode: &str,
    modifiers: Option<&str>,
    expected_title: Option<&str>,
    deadline: Option<Instant>,
    cancel: Option<&CancelToken>,
    lease: &mut TurnInputLease,
    cleanup_sink: &mut Vec<String>,
) -> AppResult<ActionResult> {
    ensure_not_stopped_with_cancel(deadline, cancel)?;
    lease.check_mouse_hold_timeout(cleanup_sink)?;

    let act = match action.trim().to_ascii_lowercase().as_str() {
        "" | "move" | "hover" => "move",
        "down" | "press" => "down",
        "up" | "release" => "up",
        other => {
            return Err(AppError::invalid_arg(format!(
                "Invalid win_mouse action '{other}'; expected 'move', 'down', or 'up'"
            )));
        }
    };
    let btn = parse_mouse_button(button)?;
    let parsed_mode = parse_input_mode(mode)?;
    let mod_vks = match modifiers {
        Some(m) => parse_modifier_keys(m)?,
        None => Vec::new(),
    };
    if parsed_mode == InputMode::Background && !mod_vks.is_empty() {
        return Err(AppError::guardrail(
            "background_modifiers_unsupported",
            "win_mouse with modifiers is unreliable in explicit mode='background'; use mode='auto' or mode='foreground'",
        ));
    }
    guard_before_action(hwnd, expected_title, true)?;
    let h = hwnd_from_isize(hwnd);

    match act {
        "move" => {
            let held = lease.held_inputs().last_held_mouse();
            let use_tier3 = match held {
                Some(HeldInputEntry::Tier3Mouse { .. }) => true,
                Some(HeldInputEntry::Tier2Mouse { .. }) => false,
                _ => matches!(parsed_mode, InputMode::Foreground),
            };
            if !use_tier3 {
                let (child, cx, cy, _sx, _sy) = if let Some(HeldInputEntry::Tier2Mouse {
                    hwnd: held_child,
                    ..
                }) = held
                {
                    let (sx, sy) = window_point_to_screen(h, x, y)?;
                    let ch = hwnd_from_isize(held_child);
                    let mut pt = POINT { x: sx, y: sy };
                    unsafe {
                        let _ = ScreenToClient(ch, &mut pt);
                    }
                    (ch, pt.x, pt.y, sx, sy)
                } else {
                    resolve_child_at_window_point(h, x, y)?
                };
                let mut wparam_flags = 0usize;
                if let Some(HeldInputEntry::Tier2Mouse { button: b, .. }) = held {
                    let (_, _, mk_flag) = button_msgs(b);
                    wparam_flags |= mk_flag;
                    wparam_flags |= mk_modifier_flags(&lease.held_inputs().held_tier2_mod_vks());
                    lease.held_inputs_mut().update_held_mouse_pos(b, cx, cy);
                }
                post_msg(
                    child,
                    WM_MOUSEMOVE,
                    WPARAM(wparam_flags),
                    make_lparam(cx, cy),
                )?;
                return Ok(ActionResult {
                    ok: true,
                    tier: 2,
                    method: "win32_bg_mouse_move".to_string(),
                    hwnd,
                    hwnd_hex: format_hwnd(hwnd),
                    takeover_used: false,
                    takeover_ms: 0,
                    x: Some(x),
                    y: Some(y),
                    detail: Some(format!("child={}", format_hwnd(child.0 as isize))),
                    verified: None,
                    changed_pixels: None,
                    popups: Vec::new(),
                    matched_text: None,
                    matched_bbox: None,
                });
            }

            let (sx, sy) = window_point_to_screen(h, x, y)?;
            let guard =
                ForegroundSession::enter(h, false, deadline, cancel, Some(lease), cleanup_sink)?;
            let (vx, vy, vw, vh) = current_virtual_screen_bounds();
            let (nx, ny) = normalize_virtual_screen_coord(sx, sy, vx, vy, vw, vh);
            let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
            if let Err(fail) = dispatch_send_input(&[make_mouse_input(nx, ny, 0, move_flags)]) {
                let errs = guard.finish();
                cleanup_sink.extend(errs.iter().cloned());
                return Err(fail.into_app_error(&errs));
            }
            if let Some(HeldInputEntry::Tier3Mouse { button: b, .. }) = held {
                lease.held_inputs_mut().update_held_mouse_pos(b, nx, ny);
            }
            let takeover_ms = guard.elapsed_ms();
            let cleanup_errors = guard.finish();
            cleanup_sink.extend(cleanup_errors.iter().cloned());
            Ok(ActionResult {
                ok: true,
                tier: 3,
                method: "win32_fg_mouse_move".to_string(),
                hwnd,
                hwnd_hex: format_hwnd(hwnd),
                takeover_used: true,
                takeover_ms,
                x: Some(x),
                y: Some(y),
                detail: append_cleanup_to_detail(None, &cleanup_errors),
                verified: None,
                changed_pixels: None,
                popups: Vec::new(),
                matched_text: None,
                matched_bbox: None,
            })
        }
        "down" => {
            let use_tier3 = match parsed_mode {
                InputMode::Foreground => true,
                InputMode::Background => false,
                InputMode::Auto => !mod_vks.is_empty(),
            };
            if !use_tier3 {
                let (child, cx, cy, _sx, _sy) = resolve_child_at_window_point(h, x, y)?;
                let child_isize = child.0 as isize;
                let (down_msg, _, mk_flag) = button_msgs(btn);
                let lp = make_lparam(cx, cy);
                post_msg(child, WM_MOUSEMOVE, WPARAM(0), lp)?;
                post_msg(child, down_msg, WPARAM(mk_flag), lp)?;
                lease
                    .held_inputs_mut()
                    .record_tier2_mouse(child_isize, btn, cx, cy);
                lease.mark_mouse_hold_started(hwnd);
                return Ok(ActionResult {
                    ok: true,
                    tier: 2,
                    method: "win32_bg_mouse_down".to_string(),
                    hwnd,
                    hwnd_hex: format_hwnd(hwnd),
                    takeover_used: false,
                    takeover_ms: 0,
                    x: Some(x),
                    y: Some(y),
                    detail: Some(format!("child={}", format_hwnd(child_isize))),
                    verified: None,
                    changed_pixels: None,
                    popups: Vec::new(),
                    matched_text: None,
                    matched_bbox: None,
                });
            }

            let (sx, sy) = window_point_to_screen(h, x, y)?;
            let guard =
                ForegroundSession::enter(h, false, deadline, cancel, Some(lease), cleanup_sink)?;
            match check_input_occlusion(h, Rect::new(sx, sy, 1, 1)) {
                OcclusionState::Clear => {}
                OcclusionState::Occluded {
                    hwnd: occ_hwnd,
                    title: occ_title,
                } => {
                    let errs = guard.finish();
                    cleanup_sink.extend(errs.iter().cloned());
                    return Err(append_cleanup_to_err(
                        AppError::guardrail(
                            "window_occluded",
                            format!(
                                "Target point ({sx}, {sy}) on {} remains occluded by {} ('{}')",
                                format_hwnd(hwnd),
                                format_hwnd(occ_hwnd),
                                occ_title
                            ),
                        ),
                        &errs,
                    ));
                }
                OcclusionState::Unknown { reason } => {
                    let errs = guard.finish();
                    cleanup_sink.extend(errs.iter().cloned());
                    return Err(append_cleanup_to_err(
                        AppError::guardrail(
                            "window_occluded",
                            format!(
                                "Target point ({sx}, {sy}) on {} occlusion unknown ({reason})",
                                format_hwnd(hwnd)
                            ),
                        ),
                        &errs,
                    ));
                }
            }
            if guard.switched_foreground() {
                sleep_checking_esc_and_cancel(40, deadline, cancel)?;
            }
            if !mod_vks.is_empty() {
                let mod_downs: Vec<_> = mod_vks
                    .iter()
                    .map(|&vk| make_key_input(vk, false))
                    .collect();
                match dispatch_send_input(&mod_downs) {
                    Ok(_) => {
                        for &vk in &mod_vks {
                            lease.held_inputs_mut().record_tier3_key(vk.0);
                        }
                    }
                    Err(fail) => {
                        for &vk in mod_vks.iter().take(fail.sent) {
                            lease.held_inputs_mut().record_tier3_key(vk.0);
                        }
                        return Err(fail.into_app_error(&[]));
                    }
                }
                sleep_checking_esc_and_cancel(12, deadline, cancel)?;
            }
            let (vx, vy, vw, vh) = current_virtual_screen_bounds();
            let (nx, ny) = normalize_virtual_screen_coord(sx, sy, vx, vy, vw, vh);
            let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
            let (down_flag, _) = sendinput_mouse_flags(btn);
            let batch = [
                make_mouse_input(nx, ny, 0, move_flags),
                make_mouse_input(
                    nx,
                    ny,
                    0,
                    down_flag | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ),
            ];
            match dispatch_send_input(&batch) {
                Ok(_) => {
                    lease.held_inputs_mut().record_tier3_mouse(btn, nx, ny);
                    lease.mark_mouse_hold_started(hwnd);
                }
                Err(fail) => {
                    if fail.sent >= 2 {
                        lease.held_inputs_mut().record_tier3_mouse(btn, nx, ny);
                        lease.mark_mouse_hold_started(hwnd);
                    }
                    return Err(fail.into_app_error(&[]));
                }
            }
            let takeover_ms = guard.elapsed_ms();
            let cleanup_errors = guard.finish();
            cleanup_sink.extend(cleanup_errors.iter().cloned());
            Ok(ActionResult {
                ok: true,
                tier: 3,
                method: "win32_fg_mouse_down".to_string(),
                hwnd,
                hwnd_hex: format_hwnd(hwnd),
                takeover_used: true,
                takeover_ms,
                x: Some(x),
                y: Some(y),
                detail: append_cleanup_to_detail(
                    modifiers
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|m| format!("modifiers={m}")),
                    &cleanup_errors,
                ),
                verified: None,
                changed_pixels: None,
                popups: Vec::new(),
                matched_text: None,
                matched_bbox: None,
            })
        }
        "up" => {
            let held = lease.held_inputs().held_mouse_entry(btn);
            let use_tier3 = match held {
                Some(HeldInputEntry::Tier3Mouse { .. }) => true,
                Some(HeldInputEntry::Tier2Mouse { .. }) => false,
                _ => matches!(parsed_mode, InputMode::Foreground),
            };
            if !use_tier3 {
                let (child, cx, cy, _sx, _sy) = if let Some(HeldInputEntry::Tier2Mouse {
                    hwnd: held_child,
                    ..
                }) = held
                {
                    let (sx, sy) = window_point_to_screen(h, x, y)?;
                    let ch = hwnd_from_isize(held_child);
                    let mut pt = POINT { x: sx, y: sy };
                    unsafe {
                        let _ = ScreenToClient(ch, &mut pt);
                    }
                    (ch, pt.x, pt.y, sx, sy)
                } else {
                    resolve_child_at_window_point(h, x, y)?
                };
                let (_, up_msg, _) = button_msgs(btn);
                post_msg(child, up_msg, WPARAM(0), make_lparam(cx, cy))?;
                lease.held_inputs_mut().mark_mouse_released(btn);
                lease.clear_mouse_hold_if_none();
                return Ok(ActionResult {
                    ok: true,
                    tier: 2,
                    method: "win32_bg_mouse_up".to_string(),
                    hwnd,
                    hwnd_hex: format_hwnd(hwnd),
                    takeover_used: false,
                    takeover_ms: 0,
                    x: Some(x),
                    y: Some(y),
                    detail: Some(format!("child={}", format_hwnd(child.0 as isize))),
                    verified: None,
                    changed_pixels: None,
                    popups: Vec::new(),
                    matched_text: None,
                    matched_bbox: None,
                });
            }

            let (sx, sy) = window_point_to_screen(h, x, y)?;
            let guard =
                ForegroundSession::enter(h, false, deadline, cancel, Some(lease), cleanup_sink)?;
            let (vx, vy, vw, vh) = current_virtual_screen_bounds();
            let (nx, ny) = normalize_virtual_screen_coord(sx, sy, vx, vy, vw, vh);
            let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
            let (_, up_flag) = sendinput_mouse_flags(btn);
            let batch = [
                make_mouse_input(nx, ny, 0, move_flags),
                make_mouse_input(
                    nx,
                    ny,
                    0,
                    up_flag | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ),
            ];
            if let Err(fail) = dispatch_send_input(&batch) {
                let errs = guard.finish();
                cleanup_sink.extend(errs.iter().cloned());
                return Err(fail.into_app_error(&errs));
            }
            lease.held_inputs_mut().mark_mouse_released(btn);
            lease.clear_mouse_hold_if_none();
            // If no more mouse buttons are held, release any modifiers held by win_mouse(down).
            if !lease.has_held_mouse() && !lease.held_inputs().is_empty() {
                let mod_errs = lease.held_inputs_mut().release_all();
                cleanup_sink.extend(mod_errs);
            }
            let takeover_ms = guard.elapsed_ms();
            let cleanup_errors = guard.finish();
            cleanup_sink.extend(cleanup_errors.iter().cloned());
            Ok(ActionResult {
                ok: true,
                tier: 3,
                method: "win32_fg_mouse_up".to_string(),
                hwnd,
                hwnd_hex: format_hwnd(hwnd),
                takeover_used: true,
                takeover_ms,
                x: Some(x),
                y: Some(y),
                detail: append_cleanup_to_detail(None, &cleanup_errors),
                verified: None,
                changed_pixels: None,
                popups: Vec::new(),
                matched_text: None,
                matched_bbox: None,
            })
        }
        _ => unreachable!(),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn win_drag(
    hwnd: isize,
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    button: &str,
    steps: u32,
    step_delay_ms: u64,
    mode: &str,
    expected_title: Option<&str>,
) -> AppResult<ActionResult> {
    let mut cleanup_sink = Vec::new();
    win_drag_with_context(
        hwnd,
        x1,
        y1,
        x2,
        y2,
        button,
        steps,
        step_delay_ms,
        mode,
        None,
        expected_title,
        None,
        None,
        None,
        &mut cleanup_sink,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn win_drag_with_context(
    hwnd: isize,
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    button: &str,
    steps: u32,
    step_delay_ms: u64,
    mode: &str,
    modifiers: Option<&str>,
    expected_title: Option<&str>,
    deadline: Option<Instant>,
    cancel: Option<&CancelToken>,
    lease: Option<&mut TurnInputLease>,
    cleanup_sink: &mut Vec<String>,
) -> AppResult<ActionResult> {
    ensure_not_stopped_with_cancel(deadline, cancel)?;
    let btn = parse_mouse_button(button)?;
    let parsed_mode = parse_input_mode(mode)?;
    let mod_vks = match modifiers {
        Some(m) => parse_modifier_keys(m)?,
        None => Vec::new(),
    };
    let steps = steps.clamp(1, 200);
    let step_delay_ms = step_delay_ms.min(200);

    // In "auto" mode, modifier drags (e.g. Alt+drag orbit, Ctrl+drag copy) escalate to Tier 3
    // because most Win32/Qt/3D/Chromium apps check synchronous GetKeyState() for held modifiers.
    let use_tier3 = match parsed_mode {
        InputMode::Foreground => true,
        InputMode::Background => false,
        InputMode::Auto => !mod_vks.is_empty(),
    };
    guard_before_action(hwnd, expected_title, true)?;

    let h = hwnd_from_isize(hwnd);
    let mut release_guard = InputReleaseGuard::new();

    if !use_tier3 {
        let (child, cx1, cy1, sx1, sy1) = resolve_child_at_window_point(h, x1, y1)?;
        let (sx2, sy2) = window_point_to_screen(h, x2, y2)?;
        // Convert destination relative to the *same* target child window so drags across
        // viewport boundaries stay coherent on the captured control.
        let (cx2, cy2) = (cx1 + (sx2 - sx1), cy1 + (sy2 - sy1));
        let (down_msg, up_msg, mk_flag) = button_msgs(btn);
        let mod_mk = mk_modifier_flags(&mod_vks);
        let child_isize = child.0 as isize;

        let lp1 = make_lparam(cx1, cy1);
        for &m in &mod_vks {
            if let Err(err) = post_key_event(child, m, false) {
                let errs = release_guard.release_all();
                cleanup_sink.extend(errs.iter().cloned());
                return Err(append_cleanup_to_err(err, &errs));
            }
            release_guard.record_tier2_key(child_isize, m.0);
        }

        // Pre-hover + 30ms settle so custom/GPU canvas controls highlight the target before press.
        if let Err(err) = post_msg(child, WM_MOUSEMOVE, WPARAM(mod_mk), lp1)
            .and_then(|_| sleep_checking_esc_and_cancel(30, deadline, cancel))
            .and_then(|_| {
                post_msg(child, down_msg, WPARAM(mk_flag | mod_mk), lp1)?;
                release_guard.record_tier2_mouse(child_isize, btn, cx1, cy1);
                Ok(())
            })
        {
            let errs = release_guard.release_all();
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }

        for s in 1..=steps {
            if let Err(err) = ensure_not_stopped_with_cancel(deadline, cancel) {
                let errs = release_guard.release_all();
                cleanup_sink.extend(errs.iter().cloned());
                return Err(append_cleanup_to_err(err, &errs));
            }
            let t = (s as f64) / (steps as f64);
            let ix = (cx1 as f64 + (cx2 - cx1) as f64 * t).round() as i32;
            let iy = (cy1 as f64 + (cy2 - cy1) as f64 * t).round() as i32;
            if let Err(err) = post_msg(
                child,
                WM_MOUSEMOVE,
                WPARAM(mk_flag | mod_mk),
                make_lparam(ix, iy),
            ) {
                let errs = release_guard.release_all();
                cleanup_sink.extend(errs.iter().cloned());
                return Err(append_cleanup_to_err(err, &errs));
            }
            if step_delay_ms > 0
                && let Err(err) = sleep_checking_esc_and_cancel(step_delay_ms, deadline, cancel)
            {
                let errs = release_guard.release_all();
                cleanup_sink.extend(errs.iter().cloned());
                return Err(append_cleanup_to_err(err, &errs));
            }
        }

        if let Err(err) = post_msg(child, up_msg, WPARAM(mod_mk), make_lparam(cx2, cy2)) {
            let errs = release_guard.release_all();
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }
        release_guard.mark_mouse_released(btn);

        for &m in mod_vks.iter().rev() {
            if let Err(err) = post_key_event(child, m, true) {
                let errs = release_guard.release_all();
                cleanup_sink.extend(errs.iter().cloned());
                return Err(append_cleanup_to_err(err, &errs));
            }
            release_guard.mark_key_released(m.0);
        }

        let mut detail = format!("child={} steps={steps}", format_hwnd(child_isize));
        if let Some(m) = modifiers.filter(|s| !s.trim().is_empty()) {
            detail.push_str(&format!(" modifiers={}", m.trim()));
        }

        return Ok(ActionResult {
            ok: true,
            tier: 2,
            method: "win32_bg_drag".to_string(),
            hwnd,
            hwnd_hex: format_hwnd(hwnd),
            takeover_used: false,
            takeover_ms: 0,
            x: Some(x2),
            y: Some(y2),
            detail: Some(detail),
            verified: None,
            changed_pixels: None,
            popups: Vec::new(),
            matched_text: None,
            matched_bbox: None,
        });
    }

    let (sx1, sy1) = window_point_to_screen(h, x1, y1)?;
    let (sx2, sy2) = window_point_to_screen(h, x2, y2)?;
    let guard = ForegroundSession::enter(h, false, deadline, cancel, lease, cleanup_sink)?;
    match check_input_occlusion(h, Rect::new(sx1, sy1, 1, 1)) {
        OcclusionState::Clear => {}
        OcclusionState::Occluded {
            hwnd: occ_hwnd,
            title: occ_title,
        } => {
            let errs = guard.finish();
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(
                AppError::guardrail(
                    "window_occluded",
                    format!(
                        "Drag start ({sx1}, {sy1}) on {} remains occluded by {} ('{}')",
                        format_hwnd(hwnd),
                        format_hwnd(occ_hwnd),
                        occ_title
                    ),
                ),
                &errs,
            ));
        }
        OcclusionState::Unknown { reason } => {
            let errs = guard.finish();
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(
                AppError::guardrail(
                    "window_occluded",
                    format!(
                        "Drag start ({sx1}, {sy1}) on {} occlusion unknown ({reason})",
                        format_hwnd(hwnd),
                    ),
                ),
                &errs,
            ));
        }
    }

    let (vx, vy, vw, vh) = current_virtual_screen_bounds();
    let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    let (down_flag, up_flag) = sendinput_mouse_flags(btn);
    let (nx1, ny1) = normalize_virtual_screen_coord(sx1, sy1, vx, vy, vw, vh);
    let (nx2, ny2) = normalize_virtual_screen_coord(sx2, sy2, vx, vy, vw, vh);

    if guard.switched_foreground()
        && let Err(err) = sleep_checking_esc_and_cancel(45, deadline, cancel)
    {
        let errs = guard.finish();
        cleanup_sink.extend(errs.iter().cloned());
        return Err(append_cleanup_to_err(err, &errs));
    }

    if !mod_vks.is_empty() {
        let mod_downs: Vec<_> = mod_vks
            .iter()
            .map(|&vk| make_key_input(vk, false))
            .collect();
        match dispatch_send_input(&mod_downs) {
            Ok(_) => {
                for &vk in &mod_vks {
                    release_guard.record_tier3_key(vk.0);
                }
            }
            Err(fail) => {
                for &vk in mod_vks.iter().take(fail.sent) {
                    release_guard.record_tier3_key(vk.0);
                }
                let mut errs = release_guard.release_all();
                errs.extend(guard.finish());
                cleanup_sink.extend(errs.iter().cloned());
                return Err(fail.into_app_error(&errs));
            }
        }
        if let Err(err) = sleep_checking_esc_and_cancel(12, deadline, cancel) {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }
    }

    if let Err(fail) = dispatch_send_input(&[make_mouse_input(nx1, ny1, 0, move_flags)]) {
        let mut errs = release_guard.release_all();
        errs.extend(guard.finish());
        cleanup_sink.extend(errs.iter().cloned());
        return Err(fail.into_app_error(&errs));
    }
    if let Err(err) = sleep_checking_esc_and_cancel(30, deadline, cancel) {
        let mut errs = release_guard.release_all();
        errs.extend(guard.finish());
        cleanup_sink.extend(errs.iter().cloned());
        return Err(append_cleanup_to_err(err, &errs));
    }

    match dispatch_send_input(&[make_mouse_input(
        nx1,
        ny1,
        0,
        down_flag | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    )]) {
        Ok(_) => release_guard.record_tier3_mouse(btn, nx1, ny1),
        Err(fail) => {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(fail.into_app_error(&errs));
        }
    }

    for s in 1..=steps {
        if let Err(err) = ensure_not_stopped_with_cancel(deadline, cancel) {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }
        let t = (s as f64) / (steps as f64);
        let ix = (sx1 as f64 + (sx2 - sx1) as f64 * t).round() as i32;
        let iy = (sy1 as f64 + (sy2 - sy1) as f64 * t).round() as i32;
        let (nix, niy) = normalize_virtual_screen_coord(ix, iy, vx, vy, vw, vh);
        if let Err(fail) = dispatch_send_input(&[make_mouse_input(nix, niy, 0, move_flags)]) {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(fail.into_app_error(&errs));
        }
        if step_delay_ms > 0
            && let Err(err) = sleep_checking_esc_and_cancel(step_delay_ms, deadline, cancel)
        {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }
    }

    match dispatch_send_input(&[make_mouse_input(
        nx2,
        ny2,
        0,
        up_flag | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    )]) {
        Ok(_) => release_guard.mark_mouse_released(btn),
        Err(fail) => {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(fail.into_app_error(&errs));
        }
    }

    if !mod_vks.is_empty() {
        if let Err(err) = sleep_checking_esc_and_cancel(8, deadline, cancel) {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }
        let mod_ups: Vec<_> = mod_vks
            .iter()
            .rev()
            .map(|&vk| make_key_input(vk, true))
            .collect();
        match dispatch_send_input(&mod_ups) {
            Ok(_) => {
                for &vk in mod_vks.iter().rev() {
                    release_guard.mark_key_released(vk.0);
                }
            }
            Err(fail) => {
                for &vk in mod_vks.iter().rev().take(fail.sent) {
                    release_guard.mark_key_released(vk.0);
                }
                let mut errs = release_guard.release_all();
                errs.extend(guard.finish());
                cleanup_sink.extend(errs.iter().cloned());
                return Err(fail.into_app_error(&errs));
            }
        }
    }

    if let Err(err) = sleep_checking_esc_and_cancel(15, deadline, cancel) {
        let mut errs = release_guard.release_all();
        errs.extend(guard.finish());
        cleanup_sink.extend(errs.iter().cloned());
        return Err(append_cleanup_to_err(err, &errs));
    }

    let takeover_ms = guard.elapsed_ms();
    let cleanup_errors = guard.finish();
    cleanup_sink.extend(cleanup_errors.iter().cloned());

    let mut base_detail = format!("steps={steps}");
    if let Some(m) = modifiers.filter(|s| !s.trim().is_empty()) {
        base_detail.push_str(&format!(" modifiers={}", m.trim()));
    }

    Ok(ActionResult {
        ok: true,
        tier: 3,
        method: "win32_fg_drag".to_string(),
        hwnd,
        hwnd_hex: format_hwnd(hwnd),
        takeover_used: true,
        takeover_ms,
        x: Some(x2),
        y: Some(y2),
        detail: append_cleanup_to_detail(Some(base_detail), &cleanup_errors),
        verified: None,
        changed_pixels: None,
        popups: Vec::new(),
        matched_text: None,
        matched_bbox: None,
    })
}

pub fn win_scroll(
    hwnd: isize,
    x: i32,
    y: i32,
    delta_y: i32,
    delta_x: i32,
    mode: &str,
    expected_title: Option<&str>,
) -> AppResult<ActionResult> {
    let mut cleanup_sink = Vec::new();
    win_scroll_with_context(
        hwnd,
        x,
        y,
        delta_y,
        delta_x,
        mode,
        expected_title,
        None,
        None,
        None,
        &mut cleanup_sink,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn win_scroll_with_context(
    hwnd: isize,
    x: i32,
    y: i32,
    delta_y: i32,
    delta_x: i32,
    mode: &str,
    expected_title: Option<&str>,
    deadline: Option<Instant>,
    cancel: Option<&CancelToken>,
    lease: Option<&mut TurnInputLease>,
    cleanup_sink: &mut Vec<String>,
) -> AppResult<ActionResult> {
    ensure_not_stopped_with_cancel(deadline, cancel)?;
    let parsed_mode = parse_input_mode(mode)?;
    let use_tier3 = matches!(parsed_mode, InputMode::Foreground);
    guard_before_action(hwnd, expected_title, true)?;

    let h = hwnd_from_isize(hwnd);
    if !use_tier3 {
        let (child, _cx, _cy, sx, sy) = resolve_child_at_window_point(h, x, y)?;
        // Win32 WM_MOUSEWHEEL / WM_MOUSEHWHEEL lParam carries screen coordinates.
        let lp = make_lparam(sx, sy);
        if delta_y != 0 {
            let dy = delta_y.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            post_msg(child, WM_MOUSEWHEEL, make_wparam_i16_high(0, dy), lp)?;
        }
        if delta_x != 0 {
            let dx = delta_x.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            post_msg(child, WM_MOUSEHWHEEL, make_wparam_i16_high(0, dx), lp)?;
        }
        return Ok(ActionResult {
            ok: true,
            tier: 2,
            method: "win32_bg_scroll".to_string(),
            hwnd,
            hwnd_hex: format_hwnd(hwnd),
            takeover_used: false,
            takeover_ms: 0,
            x: Some(x),
            y: Some(y),
            detail: Some(format!("child={}", format_hwnd(child.0 as isize))),
            verified: None,
            changed_pixels: None,
            popups: Vec::new(),
            matched_text: None,
            matched_bbox: None,
        });
    }

    let (sx, sy) = window_point_to_screen(h, x, y)?;
    let guard = ForegroundSession::enter(h, false, deadline, cancel, lease, cleanup_sink)?;
    let (vx, vy, vw, vh) = current_virtual_screen_bounds();
    let (nx, ny) = normalize_virtual_screen_coord(sx, sy, vx, vy, vw, vh);
    let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;

    let mut events = vec![make_mouse_input(nx, ny, 0, move_flags)];
    if delta_y != 0 {
        events.push(make_mouse_input(nx, ny, delta_y as u32, MOUSEEVENTF_WHEEL));
    }
    if delta_x != 0 {
        events.push(make_mouse_input(nx, ny, delta_x as u32, MOUSEEVENTF_HWHEEL));
    }
    if let Err(fail) = dispatch_send_input(&events) {
        let errs = guard.finish();
        cleanup_sink.extend(errs.iter().cloned());
        return Err(fail.into_app_error(&errs));
    }
    if let Err(err) = sleep_checking_esc_and_cancel(15, deadline, cancel) {
        let errs = guard.finish();
        cleanup_sink.extend(errs.iter().cloned());
        return Err(append_cleanup_to_err(err, &errs));
    }
    let takeover_ms = guard.elapsed_ms();
    let cleanup_errors = guard.finish();
    cleanup_sink.extend(cleanup_errors.iter().cloned());

    Ok(ActionResult {
        ok: true,
        tier: 3,
        method: "win32_fg_scroll".to_string(),
        hwnd,
        hwnd_hex: format_hwnd(hwnd),
        takeover_used: true,
        takeover_ms,
        x: Some(x),
        y: Some(y),
        detail: append_cleanup_to_detail(None, &cleanup_errors),
        verified: None,
        changed_pixels: None,
        popups: Vec::new(),
        matched_text: None,
        matched_bbox: None,
    })
}

/// Global virtual-desktop Tier 3 click (`scope="screen"`) at absolute physical screen `(sx, sy)`.
#[allow(clippy::too_many_arguments)]
pub fn screen_click_with_context(
    sx: i32,
    sy: i32,
    button: &str,
    clicks: u32,
    modifiers: Option<&str>,
    deadline: Option<Instant>,
    cancel: Option<&CancelToken>,
    lease: Option<&mut TurnInputLease>,
    cleanup_sink: &mut Vec<String>,
) -> AppResult<ActionResult> {
    ensure_not_stopped_with_cancel(deadline, cancel)?;
    let btn = parse_mouse_button(button)?;
    let mod_vks = match modifiers {
        Some(m) => parse_modifier_keys(m)?,
        None => Vec::new(),
    };
    let guard = ForegroundSession::enter_screen(deadline, cancel, lease, cleanup_sink)?;
    let (vx, vy, vw, vh) = current_virtual_screen_bounds();
    let (nx, ny) = normalize_virtual_screen_coord(sx, sy, vx, vy, vw, vh);
    let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    let (down_flag, up_flag) = sendinput_mouse_flags(btn);
    let mut release_guard = InputReleaseGuard::new();

    if !mod_vks.is_empty() {
        let mod_downs: Vec<_> = mod_vks
            .iter()
            .map(|&vk| make_key_input(vk, false))
            .collect();
        match dispatch_send_input(&mod_downs) {
            Ok(_) => {
                for &vk in &mod_vks {
                    release_guard.record_tier3_key(vk.0);
                }
            }
            Err(fail) => {
                for &vk in mod_vks.iter().take(fail.sent) {
                    release_guard.record_tier3_key(vk.0);
                }
                let mut errs = release_guard.release_all();
                errs.extend(guard.finish());
                cleanup_sink.extend(errs.iter().cloned());
                return Err(fail.into_app_error(&errs));
            }
        }
        if let Err(err) = sleep_checking_esc_and_cancel(12, deadline, cancel) {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }
    }

    if clicks == 0 {
        if let Err(fail) = dispatch_send_input(&[make_mouse_input(nx, ny, 0, move_flags)]) {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(fail.into_app_error(&errs));
        }
    } else {
        for idx in 0..clicks {
            if let Err(err) = ensure_not_stopped_with_cancel(deadline, cancel) {
                let mut errs = release_guard.release_all();
                errs.extend(guard.finish());
                cleanup_sink.extend(errs.iter().cloned());
                return Err(append_cleanup_to_err(err, &errs));
            }
            let batch = [
                make_mouse_input(nx, ny, 0, move_flags),
                make_mouse_input(
                    nx,
                    ny,
                    0,
                    down_flag | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ),
                make_mouse_input(
                    nx,
                    ny,
                    0,
                    up_flag | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ),
            ];
            if let Err(fail) = dispatch_send_input(&batch) {
                if fail.sent == 2 {
                    release_guard.record_tier3_mouse(btn, nx, ny);
                }
                let mut errs = release_guard.release_all();
                errs.extend(guard.finish());
                cleanup_sink.extend(errs.iter().cloned());
                return Err(fail.into_app_error(&errs));
            }
            if idx + 1 < clicks
                && let Err(err) = sleep_checking_esc_and_cancel(35, deadline, cancel)
            {
                let mut errs = release_guard.release_all();
                errs.extend(guard.finish());
                cleanup_sink.extend(errs.iter().cloned());
                return Err(append_cleanup_to_err(err, &errs));
            }
        }
    }

    if !mod_vks.is_empty() {
        if let Err(err) = sleep_checking_esc_and_cancel(8, deadline, cancel) {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }
        let mod_ups: Vec<_> = mod_vks
            .iter()
            .rev()
            .map(|&vk| make_key_input(vk, true))
            .collect();
        match dispatch_send_input(&mod_ups) {
            Ok(_) => {
                for &vk in mod_vks.iter().rev() {
                    release_guard.mark_key_released(vk.0);
                }
            }
            Err(fail) => {
                for &vk in mod_vks.iter().rev().take(fail.sent) {
                    release_guard.mark_key_released(vk.0);
                }
                let mut errs = release_guard.release_all();
                errs.extend(guard.finish());
                cleanup_sink.extend(errs.iter().cloned());
                return Err(fail.into_app_error(&errs));
            }
        }
    }

    if let Err(err) = sleep_checking_esc_and_cancel(15, deadline, cancel) {
        let mut errs = release_guard.release_all();
        errs.extend(guard.finish());
        cleanup_sink.extend(errs.iter().cloned());
        return Err(append_cleanup_to_err(err, &errs));
    }

    let takeover_ms = guard.elapsed_ms();
    let cleanup_errors = guard.finish();
    cleanup_sink.extend(cleanup_errors.iter().cloned());

    let mut detail_parts = vec!["scope=screen".to_string()];
    if let Some(m) = modifiers.filter(|s| !s.trim().is_empty()) {
        detail_parts.push(format!("modifiers={}", m.trim()));
    }
    Ok(ActionResult {
        ok: true,
        tier: 3,
        method: "win32_screen_click".to_string(),
        hwnd: 0,
        hwnd_hex: format_hwnd(0),
        takeover_used: true,
        takeover_ms,
        x: Some(sx),
        y: Some(sy),
        detail: append_cleanup_to_detail(Some(detail_parts.join("; ")), &cleanup_errors),
        verified: None,
        changed_pixels: None,
        popups: Vec::new(),
        matched_text: None,
        matched_bbox: None,
    })
}

/// Global virtual-desktop Tier 3 low-level mouse action (`"move"`, `"down"`, `"up"`) at absolute
/// physical screen `(sx, sy)` without stealing focus or interrupting active drags.
#[allow(clippy::too_many_arguments)]
pub fn screen_mouse_with_context(
    sx: i32,
    sy: i32,
    action: &str,
    button: &str,
    modifiers: Option<&str>,
    deadline: Option<Instant>,
    cancel: Option<&CancelToken>,
    lease: &mut TurnInputLease,
    cleanup_sink: &mut Vec<String>,
) -> AppResult<ActionResult> {
    ensure_not_stopped_with_cancel(deadline, cancel)?;
    lease.check_mouse_hold_timeout(cleanup_sink)?;

    let act = match action.trim().to_ascii_lowercase().as_str() {
        "" | "move" | "hover" => "move",
        "down" | "press" => "down",
        "up" | "release" => "up",
        other => {
            return Err(AppError::invalid_arg(format!(
                "Invalid win_mouse action '{other}'; expected 'move', 'down', or 'up'"
            )));
        }
    };
    let btn = parse_mouse_button(button)?;
    let mod_vks = match modifiers {
        Some(m) => parse_modifier_keys(m)?,
        None => Vec::new(),
    };
    let (vx, vy, vw, vh) = current_virtual_screen_bounds();
    let (nx, ny) = normalize_virtual_screen_coord(sx, sy, vx, vy, vw, vh);
    let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;

    match act {
        "move" => {
            let held = lease.held_inputs().last_held_mouse();
            let guard =
                ForegroundSession::enter_screen(deadline, cancel, Some(lease), cleanup_sink)?;
            if let Err(fail) = dispatch_send_input(&[make_mouse_input(nx, ny, 0, move_flags)]) {
                let errs = guard.finish();
                cleanup_sink.extend(errs.iter().cloned());
                return Err(fail.into_app_error(&errs));
            }
            if let Some(HeldInputEntry::Tier3Mouse { button: b, .. }) = held {
                lease.held_inputs_mut().update_held_mouse_pos(b, nx, ny);
            }
            let takeover_ms = guard.elapsed_ms();
            let cleanup_errors = guard.finish();
            cleanup_sink.extend(cleanup_errors.iter().cloned());
            Ok(ActionResult {
                ok: true,
                tier: 3,
                method: "win32_screen_mouse_move".to_string(),
                hwnd: 0,
                hwnd_hex: format_hwnd(0),
                takeover_used: true,
                takeover_ms,
                x: Some(sx),
                y: Some(sy),
                detail: append_cleanup_to_detail(Some("scope=screen".to_string()), &cleanup_errors),
                verified: None,
                changed_pixels: None,
                popups: Vec::new(),
                matched_text: None,
                matched_bbox: None,
            })
        }
        "down" => {
            let guard =
                ForegroundSession::enter_screen(deadline, cancel, Some(lease), cleanup_sink)?;
            if !mod_vks.is_empty() {
                let mod_downs: Vec<_> = mod_vks
                    .iter()
                    .map(|&vk| make_key_input(vk, false))
                    .collect();
                match dispatch_send_input(&mod_downs) {
                    Ok(_) => {
                        for &vk in &mod_vks {
                            lease.held_inputs_mut().record_tier3_key(vk.0);
                        }
                    }
                    Err(fail) => {
                        for &vk in mod_vks.iter().take(fail.sent) {
                            lease.held_inputs_mut().record_tier3_key(vk.0);
                        }
                        return Err(fail.into_app_error(&[]));
                    }
                }
                sleep_checking_esc_and_cancel(12, deadline, cancel)?;
            }
            let (down_flag, _) = sendinput_mouse_flags(btn);
            let batch = [
                make_mouse_input(nx, ny, 0, move_flags),
                make_mouse_input(
                    nx,
                    ny,
                    0,
                    down_flag | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ),
            ];
            match dispatch_send_input(&batch) {
                Ok(_) => {
                    lease.held_inputs_mut().record_tier3_mouse(btn, nx, ny);
                    lease.mark_mouse_hold_started(0);
                }
                Err(fail) => {
                    if fail.sent >= 2 {
                        lease.held_inputs_mut().record_tier3_mouse(btn, nx, ny);
                        lease.mark_mouse_hold_started(0);
                    }
                    return Err(fail.into_app_error(&[]));
                }
            }
            let takeover_ms = guard.elapsed_ms();
            let cleanup_errors = guard.finish();
            cleanup_sink.extend(cleanup_errors.iter().cloned());
            let mut detail_parts = vec!["scope=screen".to_string()];
            if let Some(m) = modifiers.filter(|s| !s.trim().is_empty()) {
                detail_parts.push(format!("modifiers={}", m.trim()));
            }
            Ok(ActionResult {
                ok: true,
                tier: 3,
                method: "win32_screen_mouse_down".to_string(),
                hwnd: 0,
                hwnd_hex: format_hwnd(0),
                takeover_used: true,
                takeover_ms,
                x: Some(sx),
                y: Some(sy),
                detail: append_cleanup_to_detail(Some(detail_parts.join("; ")), &cleanup_errors),
                verified: None,
                changed_pixels: None,
                popups: Vec::new(),
                matched_text: None,
                matched_bbox: None,
            })
        }
        "up" => {
            let guard =
                ForegroundSession::enter_screen(deadline, cancel, Some(lease), cleanup_sink)?;
            let (_, up_flag) = sendinput_mouse_flags(btn);
            let batch = [
                make_mouse_input(nx, ny, 0, move_flags),
                make_mouse_input(
                    nx,
                    ny,
                    0,
                    up_flag | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ),
            ];
            if let Err(fail) = dispatch_send_input(&batch) {
                let errs = guard.finish();
                cleanup_sink.extend(errs.iter().cloned());
                return Err(fail.into_app_error(&errs));
            }
            lease.held_inputs_mut().mark_mouse_released(btn);
            lease.clear_mouse_hold_if_none();
            if !lease.has_held_mouse() && !lease.held_inputs().is_empty() {
                let mod_errs = lease.held_inputs_mut().release_all();
                cleanup_sink.extend(mod_errs);
            }
            let takeover_ms = guard.elapsed_ms();
            let cleanup_errors = guard.finish();
            cleanup_sink.extend(cleanup_errors.iter().cloned());
            Ok(ActionResult {
                ok: true,
                tier: 3,
                method: "win32_screen_mouse_up".to_string(),
                hwnd: 0,
                hwnd_hex: format_hwnd(0),
                takeover_used: true,
                takeover_ms,
                x: Some(sx),
                y: Some(sy),
                detail: append_cleanup_to_detail(Some("scope=screen".to_string()), &cleanup_errors),
                verified: None,
                changed_pixels: None,
                popups: Vec::new(),
                matched_text: None,
                matched_bbox: None,
            })
        }
        _ => unreachable!(),
    }
}

/// Global virtual-desktop Tier 3 interpolated drag (`scope="screen"`) from `(sx1, sy1)` to `(sx2, sy2)`.
#[allow(clippy::too_many_arguments)]
pub fn screen_drag_with_context(
    sx1: i32,
    sy1: i32,
    sx2: i32,
    sy2: i32,
    button: &str,
    steps: u32,
    step_delay_ms: u64,
    modifiers: Option<&str>,
    deadline: Option<Instant>,
    cancel: Option<&CancelToken>,
    lease: Option<&mut TurnInputLease>,
    cleanup_sink: &mut Vec<String>,
) -> AppResult<ActionResult> {
    ensure_not_stopped_with_cancel(deadline, cancel)?;
    let btn = parse_mouse_button(button)?;
    let mod_vks = match modifiers {
        Some(m) => parse_modifier_keys(m)?,
        None => Vec::new(),
    };
    let steps = steps.clamp(1, 200);
    let step_delay_ms = step_delay_ms.min(200);

    let guard = ForegroundSession::enter_screen(deadline, cancel, lease, cleanup_sink)?;
    let (vx, vy, vw, vh) = current_virtual_screen_bounds();
    let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    let (down_flag, up_flag) = sendinput_mouse_flags(btn);
    let (nx1, ny1) = normalize_virtual_screen_coord(sx1, sy1, vx, vy, vw, vh);
    let (nx2, ny2) = normalize_virtual_screen_coord(sx2, sy2, vx, vy, vw, vh);
    let mut release_guard = InputReleaseGuard::new();

    if !mod_vks.is_empty() {
        let mod_downs: Vec<_> = mod_vks
            .iter()
            .map(|&vk| make_key_input(vk, false))
            .collect();
        match dispatch_send_input(&mod_downs) {
            Ok(_) => {
                for &vk in &mod_vks {
                    release_guard.record_tier3_key(vk.0);
                }
            }
            Err(fail) => {
                for &vk in mod_vks.iter().take(fail.sent) {
                    release_guard.record_tier3_key(vk.0);
                }
                let mut errs = release_guard.release_all();
                errs.extend(guard.finish());
                cleanup_sink.extend(errs.iter().cloned());
                return Err(fail.into_app_error(&errs));
            }
        }
        if let Err(err) = sleep_checking_esc_and_cancel(12, deadline, cancel) {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }
    }

    if let Err(fail) = dispatch_send_input(&[make_mouse_input(nx1, ny1, 0, move_flags)]) {
        let mut errs = release_guard.release_all();
        errs.extend(guard.finish());
        cleanup_sink.extend(errs.iter().cloned());
        return Err(fail.into_app_error(&errs));
    }
    if let Err(err) = sleep_checking_esc_and_cancel(30, deadline, cancel) {
        let mut errs = release_guard.release_all();
        errs.extend(guard.finish());
        cleanup_sink.extend(errs.iter().cloned());
        return Err(append_cleanup_to_err(err, &errs));
    }

    match dispatch_send_input(&[make_mouse_input(
        nx1,
        ny1,
        0,
        down_flag | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    )]) {
        Ok(_) => release_guard.record_tier3_mouse(btn, nx1, ny1),
        Err(fail) => {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(fail.into_app_error(&errs));
        }
    }

    for s in 1..=steps {
        if let Err(err) = ensure_not_stopped_with_cancel(deadline, cancel) {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }
        let t = (s as f64) / (steps as f64);
        let ix = (sx1 as f64 + (sx2 - sx1) as f64 * t).round() as i32;
        let iy = (sy1 as f64 + (sy2 - sy1) as f64 * t).round() as i32;
        let (nix, niy) = normalize_virtual_screen_coord(ix, iy, vx, vy, vw, vh);
        if let Err(fail) = dispatch_send_input(&[make_mouse_input(nix, niy, 0, move_flags)]) {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(fail.into_app_error(&errs));
        }
        if step_delay_ms > 0
            && let Err(err) = sleep_checking_esc_and_cancel(step_delay_ms, deadline, cancel)
        {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }
    }

    match dispatch_send_input(&[make_mouse_input(
        nx2,
        ny2,
        0,
        up_flag | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    )]) {
        Ok(_) => release_guard.mark_mouse_released(btn),
        Err(fail) => {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(fail.into_app_error(&errs));
        }
    }

    if !mod_vks.is_empty() {
        if let Err(err) = sleep_checking_esc_and_cancel(8, deadline, cancel) {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }
        let mod_ups: Vec<_> = mod_vks
            .iter()
            .rev()
            .map(|&vk| make_key_input(vk, true))
            .collect();
        match dispatch_send_input(&mod_ups) {
            Ok(_) => {
                for &vk in mod_vks.iter().rev() {
                    release_guard.mark_key_released(vk.0);
                }
            }
            Err(fail) => {
                for &vk in mod_vks.iter().rev().take(fail.sent) {
                    release_guard.mark_key_released(vk.0);
                }
                let mut errs = release_guard.release_all();
                errs.extend(guard.finish());
                cleanup_sink.extend(errs.iter().cloned());
                return Err(fail.into_app_error(&errs));
            }
        }
    }

    if let Err(err) = sleep_checking_esc_and_cancel(15, deadline, cancel) {
        let mut errs = release_guard.release_all();
        errs.extend(guard.finish());
        cleanup_sink.extend(errs.iter().cloned());
        return Err(append_cleanup_to_err(err, &errs));
    }

    let takeover_ms = guard.elapsed_ms();
    let cleanup_errors = guard.finish();
    cleanup_sink.extend(cleanup_errors.iter().cloned());

    let mut detail = format!("scope=screen; steps={steps}");
    if let Some(m) = modifiers.filter(|s| !s.trim().is_empty()) {
        detail.push_str(&format!(" modifiers={}", m.trim()));
    }
    Ok(ActionResult {
        ok: true,
        tier: 3,
        method: "win32_screen_drag".to_string(),
        hwnd: 0,
        hwnd_hex: format_hwnd(0),
        takeover_used: true,
        takeover_ms,
        x: Some(sx2),
        y: Some(sy2),
        detail: append_cleanup_to_detail(Some(detail), &cleanup_errors),
        verified: None,
        changed_pixels: None,
        popups: Vec::new(),
        matched_text: None,
        matched_bbox: None,
    })
}

/// Global virtual-desktop Tier 3 wheel scroll (`scope="screen"`) at absolute physical screen `(sx, sy)`.
#[allow(clippy::too_many_arguments)]
pub fn screen_scroll_with_context(
    sx: i32,
    sy: i32,
    delta_y: i32,
    delta_x: i32,
    deadline: Option<Instant>,
    cancel: Option<&CancelToken>,
    lease: Option<&mut TurnInputLease>,
    cleanup_sink: &mut Vec<String>,
) -> AppResult<ActionResult> {
    ensure_not_stopped_with_cancel(deadline, cancel)?;
    let guard = ForegroundSession::enter_screen(deadline, cancel, lease, cleanup_sink)?;
    let (vx, vy, vw, vh) = current_virtual_screen_bounds();
    let (nx, ny) = normalize_virtual_screen_coord(sx, sy, vx, vy, vw, vh);
    let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;

    let mut events = vec![make_mouse_input(nx, ny, 0, move_flags)];
    if delta_y != 0 {
        events.push(make_mouse_input(nx, ny, delta_y as u32, MOUSEEVENTF_WHEEL));
    }
    if delta_x != 0 {
        events.push(make_mouse_input(nx, ny, delta_x as u32, MOUSEEVENTF_HWHEEL));
    }
    if let Err(fail) = dispatch_send_input(&events) {
        let errs = guard.finish();
        cleanup_sink.extend(errs.iter().cloned());
        return Err(fail.into_app_error(&errs));
    }
    if let Err(err) = sleep_checking_esc_and_cancel(15, deadline, cancel) {
        let errs = guard.finish();
        cleanup_sink.extend(errs.iter().cloned());
        return Err(append_cleanup_to_err(err, &errs));
    }
    let takeover_ms = guard.elapsed_ms();
    let cleanup_errors = guard.finish();
    cleanup_sink.extend(cleanup_errors.iter().cloned());

    Ok(ActionResult {
        ok: true,
        tier: 3,
        method: "win32_screen_scroll".to_string(),
        hwnd: 0,
        hwnd_hex: format_hwnd(0),
        takeover_used: true,
        takeover_ms,
        x: Some(sx),
        y: Some(sy),
        detail: append_cleanup_to_detail(Some("scope=screen".to_string()), &cleanup_errors),
        verified: None,
        changed_pixels: None,
        popups: Vec::new(),
        matched_text: None,
        matched_bbox: None,
    })
}

/// Resolves the best background keyboard target inside `top_hwnd` without stealing focus.
/// Uses read-only `GetGUIThreadInfo` so posted `WM_KEYDOWN`/`WM_CHAR` reach the focused child
/// control (e.g. an Edit/RichEdit/canvas widget) when one exists inside `top_hwnd`.
fn resolve_bg_keyboard_target(top_hwnd: HWND) -> HWND {
    unsafe {
        let tid = GetWindowThreadProcessId(top_hwnd, None);
        if tid == 0 {
            return top_hwnd;
        }
        let mut gui = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(tid, &mut gui).is_ok() {
            let focus = gui.hwndFocus;
            if !focus.is_invalid()
                && IsWindow(Some(focus)).as_bool()
                && (focus == top_hwnd || IsChild(top_hwnd, focus).as_bool())
            {
                return focus;
            }
        }
        top_hwnd
    }
}

fn post_key_event(hwnd: HWND, vk: VIRTUAL_KEY, up: bool) -> AppResult<()> {
    let scan = unsafe { MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC) & 0xFF };
    let mut lparam_bits: u32 = 1 | (scan << 16);
    if is_extended_vk(vk) {
        lparam_bits |= 1 << 24;
    }
    if up {
        lparam_bits |= (1 << 30) | (1 << 31);
    }
    let msg = if is_alt_vk(vk) {
        if up { WM_SYSKEYUP } else { WM_SYSKEYDOWN }
    } else if up {
        WM_KEYUP
    } else {
        WM_KEYDOWN
    };
    post_msg(
        hwnd,
        msg,
        WPARAM(vk.0 as usize),
        LPARAM(lparam_bits as i32 as isize),
    )
}

pub fn win_press(
    hwnd: isize,
    keys: &str,
    mode: &str,
    force_ime_off: bool,
    expected_title: Option<&str>,
) -> AppResult<ActionResult> {
    let mut cleanup_sink = Vec::new();
    win_press_with_context(
        hwnd,
        keys,
        mode,
        force_ime_off,
        expected_title,
        None,
        None,
        None,
        &mut cleanup_sink,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn win_press_with_context(
    hwnd: isize,
    keys: &str,
    mode: &str,
    force_ime_off: bool,
    expected_title: Option<&str>,
    deadline: Option<Instant>,
    cancel: Option<&CancelToken>,
    lease: Option<&mut TurnInputLease>,
    cleanup_sink: &mut Vec<String>,
) -> AppResult<ActionResult> {
    ensure_not_stopped_with_cancel(deadline, cancel)?;
    let chord = parse_key_chord(keys)?;
    let parsed_mode = parse_input_mode(mode)?;
    guard_before_action(hwnd, expected_title, true)?;

    // In "auto" mode, modifier chords (e.g. Ctrl+Shift+S) route to Tier 3 because most Win32/Qt
    // apps check synchronous GetKeyState() rather than posted modifier WM_KEYDOWNs.
    let use_tier3 = match parsed_mode {
        InputMode::Foreground => true,
        InputMode::Background => false,
        InputMode::Auto => chord.has_modifiers(),
    };

    let h = hwnd_from_isize(hwnd);
    let mut release_guard = InputReleaseGuard::new();

    if !use_tier3 {
        let target_h = resolve_bg_keyboard_target(h);
        let target_isize = target_h.0 as isize;
        for &m in &chord.modifiers {
            if let Err(err) = post_key_event(target_h, m, false) {
                let errs = release_guard.release_all();
                cleanup_sink.extend(errs.iter().cloned());
                return Err(append_cleanup_to_err(err, &errs));
            }
            release_guard.record_tier2_key(target_isize, m.0);
        }
        if let Err(err) = post_key_event(target_h, chord.key, false) {
            let errs = release_guard.release_all();
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }
        release_guard.record_tier2_key(target_isize, chord.key.0);

        if let Err(err) = sleep_checking_esc_and_cancel(12, deadline, cancel) {
            let errs = release_guard.release_all();
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }

        if let Err(err) = post_key_event(target_h, chord.key, true) {
            let errs = release_guard.release_all();
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }
        release_guard.mark_key_released(chord.key.0);

        for &m in chord.modifiers.iter().rev() {
            if let Err(err) = post_key_event(target_h, m, true) {
                let errs = release_guard.release_all();
                cleanup_sink.extend(errs.iter().cloned());
                return Err(append_cleanup_to_err(err, &errs));
            }
            release_guard.mark_key_released(m.0);
        }

        let detail = if target_isize != hwnd {
            format!("{keys} child={}", format_hwnd(target_isize))
        } else {
            keys.to_string()
        };

        return Ok(ActionResult {
            ok: true,
            tier: 2,
            method: "win32_bg_press".to_string(),
            hwnd,
            hwnd_hex: format_hwnd(hwnd),
            takeover_used: false,
            takeover_ms: 0,
            x: None,
            y: None,
            detail: Some(detail),
            verified: None,
            changed_pixels: None,
            popups: Vec::new(),
            matched_text: None,
            matched_bbox: None,
        });
    }

    let guard = ForegroundSession::enter(h, force_ime_off, deadline, cancel, lease, cleanup_sink)?;
    let includes_esc = chord.includes_escape();
    let _esc_guard = if includes_esc {
        Some(EscSuppressionGuard::enter())
    } else {
        None
    };

    let sleep_step = |ms: u64| -> AppResult<()> {
        if includes_esc {
            std::thread::sleep(Duration::from_millis(ms));
            Ok(())
        } else {
            sleep_checking_esc_and_cancel(ms, deadline, cancel)
        }
    };

    let abort_with_cleanup = |err: AppError,
                              release_guard: &mut InputReleaseGuard,
                              guard: ForegroundSession,
                              cleanup_sink: &mut Vec<String>|
     -> AppError {
        let mut errs = release_guard.release_all();
        errs.extend(guard.finish());
        cleanup_sink.extend(errs.iter().cloned());
        append_cleanup_to_err(err, &errs)
    };

    // When TakeoverGuard switched focus from another window, wait briefly so heavy
    // Qt/Electron/WPF event loops complete WM_ACTIVATE/WM_SETFOCUS before SendInput fires.
    if guard.switched_foreground()
        && let Err(err) = sleep_step(55)
    {
        return Err(abort_with_cleanup(
            err,
            &mut release_guard,
            guard,
            cleanup_sink,
        ));
    }

    // Staged chord pacing (modifiers down -> 12ms -> key down -> 15ms -> key up -> 8ms ->
    // modifiers up -> 55ms settle) ensures Qt/Electron/Chromium/WPF event loops observe held
    // modifiers and open triggered dialogs before TakeoverGuard restores prior focus.
    if chord.has_modifiers() {
        let mod_downs: Vec<_> = chord
            .modifiers
            .iter()
            .map(|&vk| make_key_input(vk, false))
            .collect();
        match dispatch_send_input(&mod_downs) {
            Ok(_) => {
                for &vk in &chord.modifiers {
                    release_guard.record_tier3_key(vk.0);
                }
            }
            Err(fail) => {
                for &vk in chord.modifiers.iter().take(fail.sent) {
                    release_guard.record_tier3_key(vk.0);
                }
                let mut errs = release_guard.release_all();
                errs.extend(guard.finish());
                cleanup_sink.extend(errs.iter().cloned());
                return Err(fail.into_app_error(&errs));
            }
        }
        if let Err(err) = sleep_step(12) {
            return Err(abort_with_cleanup(
                err,
                &mut release_guard,
                guard,
                cleanup_sink,
            ));
        }
    }

    if let Err(fail) = dispatch_send_input(&[make_key_input(chord.key, false)]) {
        let mut errs = release_guard.release_all();
        errs.extend(guard.finish());
        cleanup_sink.extend(errs.iter().cloned());
        return Err(fail.into_app_error(&errs));
    }
    release_guard.record_tier3_key(chord.key.0);

    if let Err(err) = sleep_step(if chord.has_modifiers() { 15 } else { 12 }) {
        return Err(abort_with_cleanup(
            err,
            &mut release_guard,
            guard,
            cleanup_sink,
        ));
    }

    if let Err(fail) = dispatch_send_input(&[make_key_input(chord.key, true)]) {
        let mut errs = release_guard.release_all();
        errs.extend(guard.finish());
        cleanup_sink.extend(errs.iter().cloned());
        return Err(fail.into_app_error(&errs));
    }
    release_guard.mark_key_released(chord.key.0);

    if chord.has_modifiers() {
        if let Err(err) = sleep_step(8) {
            return Err(abort_with_cleanup(
                err,
                &mut release_guard,
                guard,
                cleanup_sink,
            ));
        }
        let mod_ups: Vec<_> = chord
            .modifiers
            .iter()
            .rev()
            .map(|&vk| make_key_input(vk, true))
            .collect();
        match dispatch_send_input(&mod_ups) {
            Ok(_) => {
                for &vk in chord.modifiers.iter().rev() {
                    release_guard.mark_key_released(vk.0);
                }
            }
            Err(fail) => {
                for &vk in chord.modifiers.iter().rev().take(fail.sent) {
                    release_guard.mark_key_released(vk.0);
                }
                let mut errs = release_guard.release_all();
                errs.extend(guard.finish());
                cleanup_sink.extend(errs.iter().cloned());
                return Err(fail.into_app_error(&errs));
            }
        }
    }

    let settle_ms = if chord.has_modifiers() { 55 } else { 30 };
    if let Err(err) = sleep_step(settle_ms) {
        return Err(abort_with_cleanup(
            err,
            &mut release_guard,
            guard,
            cleanup_sink,
        ));
    }

    let takeover_ms = guard.elapsed_ms();
    let cleanup_errors = guard.finish();
    cleanup_sink.extend(cleanup_errors.iter().cloned());

    Ok(ActionResult {
        ok: true,
        tier: 3,
        method: "win32_fg_press".to_string(),
        hwnd,
        hwnd_hex: format_hwnd(hwnd),
        takeover_used: true,
        takeover_ms,
        x: None,
        y: None,
        detail: append_cleanup_to_detail(Some(keys.to_string()), &cleanup_errors),
        verified: None,
        changed_pixels: None,
        popups: Vec::new(),
        matched_text: None,
        matched_bbox: None,
    })
}

pub fn win_type(
    hwnd: isize,
    text: &str,
    mode: &str,
    force_ime_off: bool,
    expected_title: Option<&str>,
) -> AppResult<ActionResult> {
    let mut cleanup_sink = Vec::new();
    win_type_with_context(
        hwnd,
        text,
        mode,
        force_ime_off,
        false,
        expected_title,
        None,
        None,
        None,
        &mut cleanup_sink,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn win_type_with_context(
    hwnd: isize,
    text: &str,
    mode: &str,
    force_ime_off: bool,
    paste: bool,
    expected_title: Option<&str>,
    deadline: Option<Instant>,
    cancel: Option<&CancelToken>,
    lease: Option<&mut TurnInputLease>,
    cleanup_sink: &mut Vec<String>,
) -> AppResult<ActionResult> {
    ensure_not_stopped_with_cancel(deadline, cancel)?;
    let parsed_mode = parse_input_mode(mode)?;
    guard_before_action(hwnd, expected_title, true)?;

    let h = hwnd_from_isize(hwnd);

    if paste {
        let clip_guard = clipboard::PrivateClipboardGuard::stage_text(text)?;
        if matches!(parsed_mode, InputMode::Background) {
            let target_h = resolve_bg_keyboard_target(h);
            let target_isize = target_h.0 as isize;
            if let Err(err) = post_msg(target_h, WM_PASTE, WPARAM(0), LPARAM(0))
                .and_then(|_| sleep_checking_esc_and_cancel(45, deadline, cancel))
            {
                let clip_errs = clip_guard.restore();
                cleanup_sink.extend(clip_errs.iter().cloned());
                return Err(append_cleanup_to_err(err, &clip_errs));
            }
            let clip_errs = clip_guard.restore();
            cleanup_sink.extend(clip_errs.iter().cloned());
            let base_detail = if target_isize != hwnd {
                format!(
                    "chars={} paste=true child={}",
                    text.chars().count(),
                    format_hwnd(target_isize)
                )
            } else {
                format!("chars={} paste=true", text.chars().count())
            };
            return Ok(ActionResult {
                ok: true,
                tier: 2,
                method: "win32_bg_paste".to_string(),
                hwnd,
                hwnd_hex: format_hwnd(hwnd),
                takeover_used: false,
                takeover_ms: 0,
                x: None,
                y: None,
                detail: append_cleanup_to_detail(Some(base_detail), &clip_errs),
                verified: None,
                changed_pixels: None,
                popups: Vec::new(),
                matched_text: None,
                matched_bbox: None,
            });
        }

        let guard =
            match ForegroundSession::enter(h, force_ime_off, deadline, cancel, lease, cleanup_sink)
            {
                Ok(g) => g,
                Err(err) => {
                    let clip_errs = clip_guard.restore();
                    cleanup_sink.extend(clip_errs.iter().cloned());
                    return Err(append_cleanup_to_err(err, &clip_errs));
                }
            };
        let mut release_guard = InputReleaseGuard::new();
        let abort_paste = |err: AppError,
                           release_guard: &mut InputReleaseGuard,
                           clip_guard: clipboard::PrivateClipboardGuard,
                           guard: ForegroundSession,
                           cleanup_sink: &mut Vec<String>|
         -> AppError {
            let mut errs = release_guard.release_all();
            errs.extend(clip_guard.restore());
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            append_cleanup_to_err(err, &errs)
        };

        if guard.switched_foreground()
            && let Err(err) = sleep_checking_esc_and_cancel(55, deadline, cancel)
        {
            return Err(abort_paste(
                err,
                &mut release_guard,
                clip_guard,
                guard,
                cleanup_sink,
            ));
        }

        let vk_v = VIRTUAL_KEY(b'V' as u16);
        if let Err(fail) = dispatch_send_input(&[make_key_input(VK_CONTROL, false)]) {
            let mut errs = clip_guard.restore();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(fail.into_app_error(&errs));
        }
        release_guard.record_tier3_key(VK_CONTROL.0);

        if let Err(err) = sleep_checking_esc_and_cancel(12, deadline, cancel) {
            return Err(abort_paste(
                err,
                &mut release_guard,
                clip_guard,
                guard,
                cleanup_sink,
            ));
        }
        if let Err(fail) = dispatch_send_input(&[make_key_input(vk_v, false)]) {
            let mut errs = release_guard.release_all();
            errs.extend(clip_guard.restore());
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(fail.into_app_error(&errs));
        }
        release_guard.record_tier3_key(vk_v.0);

        if let Err(err) = sleep_checking_esc_and_cancel(15, deadline, cancel) {
            return Err(abort_paste(
                err,
                &mut release_guard,
                clip_guard,
                guard,
                cleanup_sink,
            ));
        }
        if let Err(fail) = dispatch_send_input(&[make_key_input(vk_v, true)]) {
            let mut errs = release_guard.release_all();
            errs.extend(clip_guard.restore());
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(fail.into_app_error(&errs));
        }
        release_guard.mark_key_released(vk_v.0);

        if let Err(err) = sleep_checking_esc_and_cancel(8, deadline, cancel) {
            return Err(abort_paste(
                err,
                &mut release_guard,
                clip_guard,
                guard,
                cleanup_sink,
            ));
        }
        if let Err(fail) = dispatch_send_input(&[make_key_input(VK_CONTROL, true)]) {
            let mut errs = release_guard.release_all();
            errs.extend(clip_guard.restore());
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(fail.into_app_error(&errs));
        }
        release_guard.mark_key_released(VK_CONTROL.0);

        // Give the target app time to read CF_UNICODETEXT before restoring prior clipboard.
        if let Err(err) = sleep_checking_esc_and_cancel(65, deadline, cancel) {
            return Err(abort_paste(
                err,
                &mut release_guard,
                clip_guard,
                guard,
                cleanup_sink,
            ));
        }

        let takeover_ms = guard.elapsed_ms();
        let mut cleanup_errors = clip_guard.restore();
        cleanup_errors.extend(guard.finish());
        cleanup_sink.extend(cleanup_errors.iter().cloned());

        return Ok(ActionResult {
            ok: true,
            tier: 3,
            method: "win32_fg_paste".to_string(),
            hwnd,
            hwnd_hex: format_hwnd(hwnd),
            takeover_used: true,
            takeover_ms,
            x: None,
            y: None,
            detail: append_cleanup_to_detail(
                Some(format!("chars={} paste=true", text.chars().count())),
                &cleanup_errors,
            ),
            verified: None,
            changed_pixels: None,
            popups: Vec::new(),
            matched_text: None,
            matched_bbox: None,
        });
    }

    let use_tier3 = matches!(parsed_mode, InputMode::Foreground);

    if !use_tier3 {
        let target_h = resolve_bg_keyboard_target(h);
        let target_isize = target_h.0 as isize;
        for unit in text.encode_utf16() {
            ensure_not_stopped_with_cancel(deadline, cancel)?;
            post_msg(target_h, WM_CHAR, WPARAM(unit as usize), LPARAM(1))?;
        }
        let detail = if target_isize != hwnd {
            format!(
                "chars={} child={}",
                text.chars().count(),
                format_hwnd(target_isize)
            )
        } else {
            format!("chars={}", text.chars().count())
        };
        return Ok(ActionResult {
            ok: true,
            tier: 2,
            method: "win32_bg_type".to_string(),
            hwnd,
            hwnd_hex: format_hwnd(hwnd),
            takeover_used: false,
            takeover_ms: 0,
            x: None,
            y: None,
            detail: Some(detail),
            verified: None,
            changed_pixels: None,
            popups: Vec::new(),
            matched_text: None,
            matched_bbox: None,
        });
    }

    let guard = ForegroundSession::enter(h, force_ime_off, deadline, cancel, lease, cleanup_sink)?;
    if guard.switched_foreground()
        && let Err(err) = sleep_checking_esc_and_cancel(45, deadline, cancel)
    {
        let errs = guard.finish();
        cleanup_sink.extend(errs.iter().cloned());
        return Err(append_cleanup_to_err(err, &errs));
    }

    let target_tid = unsafe { GetWindowThreadProcessId(h, None) };
    let hkl = keyboard_layout_for_thread(target_tid);
    let caps_on = is_caps_lock_on();
    let plans = plan_typed_text(text, hkl, caps_on);
    let mut release_guard = InputReleaseGuard::new();
    let total_plans = plans.len();
    let mut vk_count = 0usize;
    let mut unicode_count = 0usize;

    for (idx, plan) in plans.into_iter().enumerate() {
        if let Err(err) = ensure_not_stopped_with_cancel(deadline, cancel) {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }

        match plan {
            TypedCharPlan::Vk { vk, shift } => {
                vk_count += 1;
                if shift {
                    if let Err(fail) = dispatch_send_input(&[make_key_input(VK_SHIFT, false)]) {
                        let mut errs = release_guard.release_all();
                        errs.extend(guard.finish());
                        cleanup_sink.extend(errs.iter().cloned());
                        return Err(fail.into_app_error(&errs));
                    }
                    release_guard.record_tier3_key(VK_SHIFT.0);
                }
                let key_pair = [make_key_input(vk, false), make_key_input(vk, true)];
                if let Err(fail) = dispatch_send_input(&key_pair) {
                    if fail.sent == 1 {
                        release_guard.record_tier3_key(vk.0);
                    }
                    let mut errs = release_guard.release_all();
                    errs.extend(guard.finish());
                    cleanup_sink.extend(errs.iter().cloned());
                    return Err(fail.into_app_error(&errs));
                }
                if shift {
                    if let Err(fail) = dispatch_send_input(&[make_key_input(VK_SHIFT, true)]) {
                        let mut errs = release_guard.release_all();
                        errs.extend(guard.finish());
                        cleanup_sink.extend(errs.iter().cloned());
                        return Err(fail.into_app_error(&errs));
                    }
                    release_guard.mark_key_released(VK_SHIFT.0);
                }
            }
            TypedCharPlan::Unicode(units) => {
                unicode_count += 1;
                let mut inputs = Vec::with_capacity(units.len() * 2);
                for &unit in &units {
                    inputs.push(make_unicode_input(unit, false));
                    inputs.push(make_unicode_input(unit, true));
                }
                if let Err(fail) = dispatch_send_input(&inputs) {
                    if fail.sent % 2 == 1 {
                        release_guard.record_tier3_unicode(units[fail.sent / 2]);
                    }
                    let mut errs = release_guard.release_all();
                    errs.extend(guard.finish());
                    cleanup_sink.extend(errs.iter().cloned());
                    return Err(fail.into_app_error(&errs));
                }
            }
        }

        // Brief inter-character pacing on multi-char text prevents polled GPU/custom event
        // loops (e.g. Blender GHOST) from coalescing or dropping rapid adjacent digits/chars.
        if idx + 1 < total_plans
            && total_plans <= 128
            && let Err(err) = sleep_checking_esc_and_cancel(2, deadline, cancel)
        {
            let mut errs = release_guard.release_all();
            errs.extend(guard.finish());
            cleanup_sink.extend(errs.iter().cloned());
            return Err(append_cleanup_to_err(err, &errs));
        }
    }

    if let Err(err) = sleep_checking_esc_and_cancel(15, deadline, cancel) {
        let errs = guard.finish();
        cleanup_sink.extend(errs.iter().cloned());
        return Err(append_cleanup_to_err(err, &errs));
    }
    let takeover_ms = guard.elapsed_ms();
    let cleanup_errors = guard.finish();
    cleanup_sink.extend(cleanup_errors.iter().cloned());

    let detail_str = if unicode_count == 0 && vk_count > 0 {
        format!("chars={} vk={vk_count}", text.chars().count())
    } else if vk_count > 0 {
        format!(
            "chars={} vk={vk_count} unicode={unicode_count}",
            text.chars().count()
        )
    } else {
        format!("chars={}", text.chars().count())
    };

    Ok(ActionResult {
        ok: true,
        tier: 3,
        method: "win32_fg_type".to_string(),
        hwnd,
        hwnd_hex: format_hwnd(hwnd),
        takeover_used: true,
        takeover_ms,
        x: None,
        y: None,
        detail: append_cleanup_to_detail(Some(detail_str), &cleanup_errors),
        verified: None,
        changed_pixels: None,
        popups: Vec::new(),
        matched_text: None,
        matched_bbox: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_screen_coord_normalization_bounds_and_negative_origins() {
        // Single 3840x2160 monitor at (0, 0).
        assert_eq!(
            normalize_virtual_screen_coord(0, 0, 0, 0, 3840, 2160),
            (0, 0)
        );
        assert_eq!(
            normalize_virtual_screen_coord(3839, 2159, 0, 0, 3840, 2160),
            (65535, 65535)
        );
        let (mx, my) = normalize_virtual_screen_coord(1920, 1080, 0, 0, 3840, 2160);
        assert!((mx - 32776).abs() <= 10);
        assert!((my - 32783).abs() <= 20);

        // Multi-monitor with negative left origin (-1920, 0, 3840, 1080).
        assert_eq!(
            normalize_virtual_screen_coord(-1920, 0, -1920, 0, 3840, 1080),
            (0, 0)
        );
        assert_eq!(
            normalize_virtual_screen_coord(1919, 1079, -1920, 0, 3840, 1080),
            (65535, 65535)
        );
        // Out-of-bounds clamping.
        assert_eq!(
            normalize_virtual_screen_coord(-5000, 99999, 0, 0, 1920, 1080),
            (0, 65535)
        );
    }

    #[test]
    fn resolve_bg_keyboard_target_falls_back_cleanly_for_invalid_hwnds() {
        let null_h = HWND(std::ptr::null_mut());
        assert_eq!(resolve_bg_keyboard_target(null_h), null_h);
        let fake_h = hwnd_from_isize(0x7FFF_1234);
        assert_eq!(resolve_bg_keyboard_target(fake_h), fake_h);
    }
}
