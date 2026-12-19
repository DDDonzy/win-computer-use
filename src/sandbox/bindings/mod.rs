pub mod capture_vision;
pub mod input_uia;
pub mod system;
pub mod window;

use crate::error::{AppError, AppResult};
use crate::platform::{
    input::{InputMode, SessionInputPrefs, TurnInputLease},
    overlay,
    uia::UiaClient,
    window::{hwnd_from_isize, rect_from_win32},
};
use crate::sandbox::args::{ArgExtractor, round_f64_to_i32};
use crate::sandbox::bridge::{SandboxCallArgs, SharedStdoutBuffer};
use crate::sandbox::registry::{HostFunction, find_spec};
use crate::types::{ActionScope, CancelToken, ExecutionState, Rect, Telemetry, format_hwnd};
use crate::vision::image::PreviewView;
use crate::vision::store::{ImageRegistry, ViewRegistry};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Instant;
use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetWindowRect, GetWindowThreadProcessId, IsWindow,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveWindowGeometry {
    pub exists: bool,
    pub pid: u32,
    pub rect: Rect,
    pub client_offset: [i32; 2],
    pub dpi: u32,
}

pub fn query_live_window_geometry(hwnd: isize) -> LiveWindowGeometry {
    if hwnd == 0 {
        return LiveWindowGeometry {
            exists: false,
            pid: 0,
            rect: Rect::default(),
            client_offset: [0, 0],
            dpi: 96,
        };
    }
    let h = hwnd_from_isize(hwnd);
    unsafe {
        if !IsWindow(Some(h)).as_bool() {
            return LiveWindowGeometry {
                exists: false,
                pid: 0,
                rect: Rect::default(),
                client_offset: [0, 0],
                dpi: 96,
            };
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(h, Some(&mut pid));
        let mut wr = RECT::default();
        let rect = if GetWindowRect(h, &mut wr).is_ok() {
            rect_from_win32(wr)
        } else {
            Rect::default()
        };
        let mut cr = RECT::default();
        let mut pt = POINT { x: 0, y: 0 };
        let client_offset =
            if GetClientRect(h, &mut cr).is_ok() && ClientToScreen(h, &mut pt).as_bool() {
                [pt.x - wr.left, pt.y - wr.top]
            } else {
                [0, 0]
            };
        let dpi_raw = GetDpiForWindow(h);
        let dpi = if dpi_raw == 0 { 96 } else { dpi_raw };
        LiveWindowGeometry {
            exists: true,
            pid,
            rect,
            client_offset,
            dpi,
        }
    }
}

pub fn check_view_freshness(view: &PreviewView, live: &LiveWindowGeometry) -> AppResult<()> {
    if !live.exists {
        return Err(AppError::guardrail(
            "view_stale",
            format!(
                "Preview view '{}' is stale: window {} no longer exists",
                view.view_id,
                format_hwnd(view.hwnd)
            ),
        ));
    }
    if live.pid != view.pid {
        return Err(AppError::guardrail(
            "view_stale",
            format!(
                "Preview view '{}' is stale: window {} PID changed ({} -> {})",
                view.view_id,
                format_hwnd(view.hwnd),
                view.pid,
                live.pid
            ),
        ));
    }
    if live.rect.w != view.win_w || live.rect.h != view.win_h {
        return Err(AppError::guardrail(
            "view_stale",
            format!(
                "Preview view '{}' is stale: window {} size changed ({}x{} -> {}x{})",
                view.view_id,
                format_hwnd(view.hwnd),
                view.win_w,
                view.win_h,
                live.rect.w,
                live.rect.h
            ),
        ));
    }
    if live.dpi != view.dpi {
        return Err(AppError::guardrail(
            "view_stale",
            format!(
                "Preview view '{}' is stale: window {} DPI changed ({} -> {})",
                view.view_id,
                format_hwnd(view.hwnd),
                view.dpi,
                live.dpi
            ),
        ));
    }
    if live.client_offset != view.client_offset {
        return Err(AppError::guardrail(
            "view_stale",
            format!(
                "Preview view '{}' is stale: window {} client offset changed ({:?} -> {:?})",
                view.view_id,
                format_hwnd(view.hwnd),
                view.client_offset,
                live.client_offset
            ),
        ));
    }
    Ok(())
}

pub fn resolve_view_action_point(
    view: &PreviewView,
    px: f64,
    py: f64,
    mode: InputMode,
    live: &LiveWindowGeometry,
) -> AppResult<(i32, i32)> {
    if !view.source.trusted_for_background
        && matches!(mode, InputMode::Auto | InputMode::Background)
    {
        return Err(AppError::guardrail(
            "untrusted_background_source",
            format!(
                "Preview view '{}' from capture method '{}' is untrusted for background/auto input; re-capture with print_window/window_bitblt or pass mode='foreground'",
                view.view_id, view.source.method
            ),
        ));
    }
    if !px.is_finite()
        || !py.is_finite()
        || px < -1.0
        || px > view.out_w as f64
        || py < -1.0
        || py > view.out_h as f64
    {
        return Err(AppError::guardrail(
            "out_of_bounds",
            format!(
                "Preview coordinates ({px}, {py}) out of bounds [-1.0, {}] x [-1.0, {}] for '{}'",
                view.out_w, view.out_h, view.view_id
            ),
        ));
    }
    check_view_freshness(view, live)?;

    if view.src_w == 0 || view.src_h == 0 || view.out_w == 0 || view.out_h == 0 {
        return Err(AppError::internal("Preview view has zero dimensions"));
    }
    let max_x = view.src_win_x.saturating_add(view.src_w as i32 - 1);
    let max_y = view.src_win_y.saturating_add(view.src_h as i32 - 1);

    let phys_x = if view.out_w == view.src_w && view.out_h == view.src_h {
        view.src_win_x
            .saturating_add(px.round() as i32)
            .clamp(view.src_win_x, max_x)
    } else {
        let mapped =
            (((px + 0.5) * (view.src_w as f64) / (view.out_w as f64)) - 0.5).round() as i32;
        view.src_win_x
            .saturating_add(mapped)
            .clamp(view.src_win_x, max_x)
    };
    let phys_y = if view.out_w == view.src_w && view.out_h == view.src_h {
        view.src_win_y
            .saturating_add(py.round() as i32)
            .clamp(view.src_win_y, max_y)
    } else {
        let mapped =
            (((py + 0.5) * (view.src_h as f64) / (view.out_h as f64)) - 0.5).round() as i32;
        view.src_win_y
            .saturating_add(mapped)
            .clamp(view.src_win_y, max_y)
    };

    if phys_x < 0 || phys_y < 0 || (phys_x as u32) >= live.rect.w || (phys_y as u32) >= live.rect.h
    {
        return Err(AppError::guardrail(
            "out_of_bounds",
            format!(
                "Resolved physical point ({phys_x}, {phys_y}) is outside live window bounds {}x{}",
                live.rect.w, live.rect.h
            ),
        ));
    }

    Ok((phys_x, phys_y))
}

pub(crate) struct StorageHostContext<'a> {
    pub read_only: bool,
    pub no_foreground: bool,
    pub allow_screen_fallback: bool,
    pub max_turn_ms: u64,
    pub previews_dir: &'a Path,
    pub saved_dir: &'a Path,
    pub allowed_roots: &'a [PathBuf],
}

pub(crate) struct EscGuard {
    pub esc_seq_at_start: u64,
}

impl EscGuard {
    pub(crate) fn esc_fired_this_exec(&self) -> bool {
        overlay::poll_esc_if_active();
        overlay::esc_trigger_seq() != self.esc_seq_at_start
    }

    pub(crate) fn check_not_aborted(&self) -> AppResult<()> {
        if self.esc_fired_this_exec() {
            return Err(AppError::emergency_stop());
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_host_call(
    func: HostFunction,
    call_args: &SandboxCallArgs,
    deadline: Instant,
    timeout_ms: u64,
    cancel: &CancelToken,
    esc_guard: &EscGuard,
    storage_ctx: &StorageHostContext<'_>,
    telemetry: &mut Telemetry,
    exec_state: &mut ExecutionState,
    turn_lease: &mut TurnInputLease,
    stdout_buf: &SharedStdoutBuffer,
    images: &mut ImageRegistry,
    views: &mut ViewRegistry,
    input_prefs: &mut SessionInputPrefs,
    uia: &UiaClient,
) -> AppResult<Value> {
    turn_lease.check_mouse_hold_timeout(&mut exec_state.cleanup_errors)?;
    turn_lease.release_focus_if_idle(&mut exec_state.cleanup_errors);

    if storage_ctx.read_only && func.is_side_effecting() {
        return Err(AppError::guardrail(
            "read_only_mode",
            format!(
                "Host function '{}' is disabled because --read-only is active",
                func.as_str()
            ),
        ));
    }

    let spec = find_spec(func);
    let ext = ArgExtractor::new(spec, call_args)?;

    match func {
        HostFunction::WinList
        | HostFunction::WinInfo
        | HostFunction::WinChildren
        | HostFunction::WinFocus
        | HostFunction::WaitForWindow
        | HostFunction::AppLaunch => window::dispatch(
            func,
            ext,
            deadline,
            timeout_ms,
            cancel,
            esc_guard,
            storage_ctx.no_foreground,
            telemetry,
            exec_state,
            turn_lease,
            input_prefs,
        ),

        HostFunction::Snap
        | HostFunction::WinCapture
        | HostFunction::ImgSave
        | HostFunction::ImgForAi
        | HostFunction::ImgPixel
        | HostFunction::ImgDiff
        | HostFunction::ImgFindColor
        | HostFunction::ImgOcr
        | HostFunction::FindText
        | HostFunction::WaitForChange => capture_vision::dispatch(
            func,
            ext,
            deadline,
            timeout_ms,
            cancel,
            esc_guard,
            storage_ctx,
            exec_state,
            turn_lease,
            images,
            views,
        ),

        HostFunction::UiTree
        | HostFunction::UiInvoke
        | HostFunction::UiSetValue
        | HostFunction::WinClick
        | HostFunction::ClickText
        | HostFunction::WinMouse
        | HostFunction::WinDrag
        | HostFunction::WinScroll
        | HostFunction::WinPress
        | HostFunction::WinType => input_uia::dispatch(
            func,
            ext,
            deadline,
            timeout_ms,
            cancel,
            esc_guard,
            storage_ctx.no_foreground,
            storage_ctx.allow_screen_fallback,
            telemetry,
            exec_state,
            turn_lease,
            stdout_buf,
            images,
            views,
            input_prefs,
            uia,
        ),

        HostFunction::SysPaths | HostFunction::Help => {
            system::dispatch(func, ext, storage_ctx.max_turn_ms)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedInputPoint {
    /// Window-local physical `(x, y)` relative to `hwnd` top-left.
    WindowLocal { hwnd: isize, x: i32, y: i32 },
    /// Global virtual-desktop physical screen `(x, y)`.
    Screen {
        x: i32,
        y: i32,
        anchor_hwnd: Option<isize>,
        inside_anchor: bool,
    },
}

/// Linearly maps preview coordinates `(px, py)` into capture-local physical pixels without
/// clamping or rejecting out-of-window points (used when `scope="screen"` extrapolates from a
/// window or monitor preview).
pub fn map_preview_point_unclamped(view: &PreviewView, px: f64, py: f64) -> AppResult<(i32, i32)> {
    if !px.is_finite() || !py.is_finite() {
        return Err(AppError::invalid_arg("Coordinates must be finite numbers"));
    }
    if view.src_w == 0 || view.src_h == 0 || view.out_w == 0 || view.out_h == 0 {
        return Err(AppError::internal("Preview view has zero dimensions"));
    }
    let mx = if view.out_w == view.src_w && view.out_h == view.src_h {
        round_f64_to_i32(px, "x")?
    } else {
        let mapped = ((px + 0.5) * (view.src_w as f64) / (view.out_w as f64)) - 0.5;
        round_f64_to_i32(mapped, "x")?
    };
    let my = if view.out_w == view.src_w && view.out_h == view.src_h {
        round_f64_to_i32(py, "y")?
    } else {
        let mapped = ((py + 0.5) * (view.src_h as f64) / (view.out_h as f64)) - 0.5;
        round_f64_to_i32(mapped, "y")?
    };
    Ok((
        view.src_win_x.saturating_add(mx),
        view.src_win_y.saturating_add(my),
    ))
}

/// Resolves `(x, y)` for `win_click`/`win_mouse`/`win_drag`/`win_scroll` under `scope="window"`
/// (strict window bounds) or `scope="screen"` (global screen coords or unclamped extrapolation).
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_input_point_with_scope(
    views: &ViewRegistry,
    view_id: Option<&str>,
    hwnd: Option<isize>,
    x: f64,
    y: f64,
    mode: InputMode,
    scope: ActionScope,
    fn_name: &str,
) -> AppResult<ResolvedInputPoint> {
    if !x.is_finite() || !y.is_finite() {
        return Err(AppError::invalid_arg("Coordinates must be finite numbers"));
    }
    let non_zero_hwnd = hwnd.filter(|&h| h != 0);

    // If caller passed a screen-scoped preview with hwnd=None, honor its screen scope directly.
    let effective_scope = if scope == ActionScope::Window
        && non_zero_hwnd.is_none()
        && let Some(vid) = view_id
        && views.get(vid).is_ok_and(|v| v.scope == ActionScope::Screen)
    {
        ActionScope::Screen
    } else {
        scope
    };

    match effective_scope {
        ActionScope::Window => {
            let Some(h) = non_zero_hwnd else {
                return Err(AppError::invalid_arg(format!(
                    "{fn_name}() with scope='window' requires a target hwnd (pass scope='screen' for global screen coordinates)"
                )));
            };
            if let Some(vid) = view_id {
                let view = views.get(vid)?;
                if view.scope == ActionScope::Screen {
                    return Err(AppError::guardrail(
                        "view_hwnd_mismatch",
                        format!(
                            "Preview view '{vid}' has scope='screen' and cannot be used with scope='window'; pass scope='screen'"
                        ),
                    ));
                }
            }
            let [px, py] = resolve_point_with_view(views, view_id, h, x, y, mode)?;
            Ok(ResolvedInputPoint::WindowLocal {
                hwnd: h,
                x: px,
                y: py,
            })
        }
        ActionScope::Screen => {
            if let Some(vid) = view_id {
                let view = views.get(vid)?;
                if view.scope == ActionScope::Screen {
                    let (rel_x, rel_y) = map_preview_point_unclamped(view, x, y)?;
                    let sx = view.base_screen_x.saturating_add(rel_x);
                    let sy = view.base_screen_y.saturating_add(rel_y);
                    return Ok(ResolvedInputPoint::Screen {
                        x: sx,
                        y: sy,
                        anchor_hwnd: non_zero_hwnd,
                        inside_anchor: false,
                    });
                }
                let anchor_h = match non_zero_hwnd {
                    Some(h) => {
                        if view.hwnd != h {
                            return Err(AppError::guardrail(
                                "view_hwnd_mismatch",
                                format!(
                                    "Preview view '{vid}' belongs to hwnd {}, not {}",
                                    format_hwnd(view.hwnd),
                                    format_hwnd(h)
                                ),
                            ));
                        }
                        h
                    }
                    None => view.hwnd,
                };
                let live = query_live_window_geometry(anchor_h);
                check_view_freshness(view, &live)?;
                let (phys_x, phys_y) = map_preview_point_unclamped(view, x, y)?;
                let sx = live.rect.x.saturating_add(phys_x);
                let sy = live.rect.y.saturating_add(phys_y);
                let inside_anchor = phys_x >= 0
                    && phys_y >= 0
                    && (phys_x as u32) < live.rect.w
                    && (phys_y as u32) < live.rect.h;
                Ok(ResolvedInputPoint::Screen {
                    x: sx,
                    y: sy,
                    anchor_hwnd: Some(anchor_h),
                    inside_anchor,
                })
            } else if let Some(h) = non_zero_hwnd {
                let live = query_live_window_geometry(h);
                if !live.exists {
                    return Err(AppError::guardrail(
                        "window_closed",
                        format!("Window {} is closed or invalid", format_hwnd(h)),
                    ));
                }
                let phys_x = round_f64_to_i32(x, "x")?;
                let phys_y = round_f64_to_i32(y, "y")?;
                let sx = live.rect.x.saturating_add(phys_x);
                let sy = live.rect.y.saturating_add(phys_y);
                let inside_anchor = phys_x >= 0
                    && phys_y >= 0
                    && (phys_x as u32) < live.rect.w
                    && (phys_y as u32) < live.rect.h;
                Ok(ResolvedInputPoint::Screen {
                    x: sx,
                    y: sy,
                    anchor_hwnd: Some(h),
                    inside_anchor,
                })
            } else {
                let sx = round_f64_to_i32(x, "x")?;
                let sy = round_f64_to_i32(y, "y")?;
                Ok(ResolvedInputPoint::Screen {
                    x: sx,
                    y: sy,
                    anchor_hwnd: None,
                    inside_anchor: false,
                })
            }
        }
    }
}

pub(crate) fn resolve_point_with_view(
    views: &ViewRegistry,
    view_id: Option<&str>,
    hwnd: isize,
    x: f64,
    y: f64,
    mode: InputMode,
) -> AppResult<[i32; 2]> {
    if !x.is_finite() || !y.is_finite() {
        return Err(AppError::invalid_arg("Coordinates must be finite numbers"));
    }
    if let Some(vid) = view_id {
        let view = views.get(vid)?;
        if view.hwnd != hwnd {
            return Err(AppError::guardrail(
                "view_hwnd_mismatch",
                format!(
                    "Preview view '{vid}' belongs to hwnd {}, not {}",
                    format_hwnd(view.hwnd),
                    format_hwnd(hwnd)
                ),
            ));
        }
        let live = query_live_window_geometry(hwnd);
        let (phys_x, phys_y) = resolve_view_action_point(view, x, y, mode, &live)?;
        Ok([phys_x, phys_y])
    } else {
        Ok([round_f64_to_i32(x, "x")?, round_f64_to_i32(y, "y")?])
    }
}
