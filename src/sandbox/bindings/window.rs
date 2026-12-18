use crate::error::{AppError, AppResult};
use crate::platform::{
    input::{SessionInputPrefs, TurnInputLease},
    launcher, window as win32_window,
};
use crate::sandbox::args::ArgExtractor;
use crate::sandbox::bindings::{EscGuard, system::sleep_bounded_checking_esc};
use crate::sandbox::bridge::serialize_to_json;
use crate::sandbox::registry::HostFunction;
use crate::types::{CancelToken, ExecutionState, MinimalWindowInfo, Telemetry, format_hwnd};
use serde_json::Value;
use std::time::{Duration, Instant};

#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch(
    func: HostFunction,
    mut ext: ArgExtractor<'_>,
    deadline: Instant,
    timeout_ms: u64,
    cancel: &CancelToken,
    esc_guard: &EscGuard,
    no_foreground: bool,
    telemetry: &mut Telemetry,
    exec_state: &mut ExecutionState,
    turn_lease: &mut TurnInputLease,
    input_prefs: &mut SessionInputPrefs,
) -> AppResult<Value> {
    match func {
        HostFunction::WinList => {
            let title = ext.opt_str("title")?;
            let class_name = ext.opt_str("class_name")?;
            let process = ext.opt_str("process")?;
            let visible_only = ext.default_bool("visible_only")?;
            let pid = ext.opt_u32_rounded("pid")?;
            let minimal = ext.default_bool("minimal")?;
            ext.finish()?;
            let wins = win32_window::win_list_filtered(
                title.as_deref(),
                class_name.as_deref(),
                process.as_deref(),
                visible_only,
                pid,
            )?;
            if minimal {
                let slim: Vec<MinimalWindowInfo> =
                    wins.into_iter().map(MinimalWindowInfo::from).collect();
                serialize_to_json(&slim)
            } else {
                serialize_to_json(&wins)
            }
        }
        HostFunction::WinInfo => {
            let hwnd = ext.req_hwnd("hwnd")?;
            ext.finish()?;
            let info = win32_window::win_info(hwnd)?;
            serialize_to_json(&info)
        }
        HostFunction::WinChildren => {
            let hwnd = ext.req_hwnd("hwnd")?;
            let max_depth = ext.default_u32("max_depth")?;
            let visible_only = ext.default_bool("visible_only")?;
            let min_size = ext.default_u32("min_size")?;
            ext.finish()?;
            let children =
                win32_window::win_children_filtered(hwnd, max_depth, visible_only, min_size)?;
            let compact: Vec<Value> = children
                .into_iter()
                .map(|c| {
                    serde_json::json!({
                        "hwnd": c.hwnd,
                        "hwnd_hex": c.hwnd_hex,
                        "pid": c.pid,
                        "title": c.title,
                        "class_name": c.class_name,
                        "rect": c.rect,
                        "visible": c.visible,
                    })
                })
                .collect();
            Ok(Value::Array(compact))
        }
        HostFunction::WinFocus => {
            let hwnd = ext.req_hwnd("hwnd")?;
            let sticky = ext.default_bool("sticky")?;
            ext.finish()?;
            esc_guard.check_not_aborted()?;
            turn_lease.set_keep_focus(false);
            turn_lease.release_focus_lease(&mut exec_state.cleanup_errors);
            if !sticky {
                // Always clear sticky state first; if the window already closed, release is idempotent.
                input_prefs.set_sticky_focus(hwnd, false);
                if !win32_window::is_valid_window(hwnd) {
                    return Ok(Value::Bool(false));
                }
            }
            if no_foreground {
                return Err(AppError::guardrail(
                    "foreground_disabled",
                    "win_focus() is disabled because --no-foreground is active",
                ));
            }
            exec_state.effects = "possible".to_string();
            exec_state.retry = "inspect_first".to_string();
            let ok = match win32_window::win_focus(hwnd) {
                Ok(focused) => focused,
                Err(err) if !sticky && err.code == "window_closed" => {
                    input_prefs.set_sticky_focus(hwnd, false);
                    return Ok(Value::Bool(false));
                }
                Err(err) => {
                    if err.code == "window_closed" {
                        input_prefs.set_sticky_focus(hwnd, false);
                    }
                    return Err(err);
                }
            };
            telemetry.actions_count += 1;
            if ok {
                input_prefs.set_sticky_focus(hwnd, sticky);
                turn_lease.set_keep_focus(sticky);
                exec_state.last_completed_action =
                    Some(format!("win_focus(hwnd={})", format_hwnd(hwnd)));
            }
            Ok(Value::Bool(ok))
        }
        HostFunction::WaitForWindow => {
            let title = ext.opt_str("title")?;
            let class_name = ext.opt_str("class_name")?;
            let process = ext.opt_str("process")?;
            let pid = ext.opt_u32_rounded("pid")?;
            let exclude_hwnd = ext.opt_hwnd("exclude_hwnd")?;
            let gone = ext.default_bool("gone")?;
            let wait_timeout_ms = ext.default_u64("timeout_ms")?;
            let poll_ms = ext.default_u64("poll_ms")?.clamp(20, 500);
            ext.finish()?;
            if wait_timeout_ms > 500 {
                turn_lease.release_focus_before_long_wait(&mut exec_state.cleanup_errors);
            }

            let wait_end = (Instant::now() + Duration::from_millis(wait_timeout_ms)).min(deadline);
            loop {
                sleep_bounded_checking_esc(
                    Duration::ZERO,
                    deadline,
                    timeout_ms,
                    cancel,
                    esc_guard.esc_seq_at_start,
                )?;
                let mut wins = win32_window::win_list_filtered(
                    title.as_deref(),
                    class_name.as_deref(),
                    process.as_deref(),
                    true,
                    pid,
                )?;
                if let Some(ex) = exclude_hwnd {
                    wins.retain(|w| w.hwnd != ex);
                }
                if !gone {
                    if let Some(first) = wins.into_iter().next() {
                        return serialize_to_json(&first);
                    }
                } else if wins.is_empty() {
                    return Ok(Value::Bool(true));
                }

                let now = Instant::now();
                if now >= deadline {
                    return Err(AppError::timeout(format!(
                        "Execution timed out after {timeout_ms}ms"
                    )));
                }
                if now >= wait_end {
                    return Ok(if gone {
                        Value::Bool(false)
                    } else {
                        Value::Null
                    });
                }
                let slice =
                    Duration::from_millis(poll_ms).min(wait_end.saturating_duration_since(now));
                sleep_bounded_checking_esc(
                    slice,
                    deadline,
                    timeout_ms,
                    cancel,
                    esc_guard.esc_seq_at_start,
                )?;
            }
        }
        HostFunction::AppLaunch => {
            let target = ext.req_str("target")?;
            let args_vec = ext.opt_str_list("args")?;
            let cwd = ext.opt_str("cwd")?;
            let wait_window = ext.default_bool("wait_window")?;
            let title_hint = ext.opt_str("title_hint")?;
            let launch_timeout_ms = ext.default_u64("timeout_ms")?;
            ext.finish()?;
            esc_guard.check_not_aborted()?;
            turn_lease.release_focus_lease(&mut exec_state.cleanup_errors);
            exec_state.effects = "possible".to_string();
            exec_state.retry = "inspect_first".to_string();
            let remaining_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u64;
            let effective_timeout = launch_timeout_ms.min(remaining_ms.max(100));
            let res = launcher::app_launch_with_cancel(
                &target,
                args_vec.as_deref(),
                cwd.as_deref(),
                wait_window,
                title_hint.as_deref(),
                effective_timeout,
                Some(deadline),
                Some(cancel),
            )?;
            telemetry.actions_count += 1;
            exec_state.last_completed_action = Some(match res.hwnd_hex.as_deref() {
                Some(h) => format!("app_launch(pid={},hwnd={h})", res.pid),
                None => format!("app_launch(pid={})", res.pid),
            });
            serialize_to_json(&res)
        }
        _ => unreachable!("non-window function routed to window::dispatch"),
    }
}
