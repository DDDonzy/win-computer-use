use crate::error::{AppError, AppResult};
use crate::platform::{
    capture,
    input::{self, InputMode, SessionInputPrefs, TurnInputLease},
    uia::UiaClient,
    window::{diff_new_popups, list_popups_for_window},
};
use crate::sandbox::args::{ArgExtractor, TargetHandle};
use crate::sandbox::bindings::{
    EscGuard, ResolvedInputPoint,
    capture_vision::{find_text_on_screen, find_text_on_target},
    query_live_window_geometry, resolve_input_point_with_scope,
    system::sleep_bounded_checking_esc,
};
use crate::sandbox::bridge::{SharedStdoutBuffer, serialize_to_json};
use crate::sandbox::registry::HostFunction;
use crate::types::{ActionResult, ActionScope, CancelToken, ExecutionState, Rect, Telemetry};
use crate::vision::{
    self,
    ops::resolve_region,
    store::{ImageRegistry, ViewRegistry},
};
use serde_json::Value;
use std::time::{Duration, Instant};

fn resolve_verify_region_with_view(
    views: &ViewRegistry,
    view_id: Option<&str>,
    hwnd: isize,
    verify_region: Option<Rect>,
) -> AppResult<Option<Rect>> {
    match (verify_region, view_id) {
        (Some(r), Some(vid)) => Ok(Some(views.view_rect_to_physical(
            vid,
            Some(hwnd),
            Some(r),
        )?)),
        (other, _) => Ok(other),
    }
}

const VERIFY_POLL_MAX_MS: u64 = 350;
const VERIFY_POLL_SLICE_MS: u64 = 50;
const VERIFY_DIFF_THRESHOLD: u8 = 12;
const VERIFY_MIN_CHANGED_PIXELS: u64 = 15;

struct VerifyBaseline {
    rgba: Vec<u8>,
    width: u32,
    height: u32,
    region: Rect,
}

fn capture_verify_baseline(
    hwnd: isize,
    verify_region: Option<Rect>,
    allow_screen_fallback: bool,
    deadline: Instant,
    cancel: &CancelToken,
) -> AppResult<Option<VerifyBaseline>> {
    let Some(region) = verify_region else {
        return Ok(None);
    };
    let params = capture::capture_window_params(
        hwnd,
        None,
        false,
        "auto",
        allow_screen_fallback,
        deadline,
        cancel,
    )?;
    let _ = resolve_region(params.width, params.height, Some(region))?;
    Ok(Some(VerifyBaseline {
        rgba: params.rgba,
        width: params.width,
        height: params.height,
        region,
    }))
}

#[allow(clippy::too_many_arguments)]
fn poll_verify_change(
    hwnd: isize,
    baseline: &VerifyBaseline,
    allow_screen_fallback: bool,
    deadline: Instant,
    timeout_ms: u64,
    cancel: &CancelToken,
    esc_seq_at_start: u64,
) -> AppResult<(bool, u64)> {
    let wait_end = (Instant::now() + Duration::from_millis(VERIFY_POLL_MAX_MS)).min(deadline);
    let mut last_changed = 0u64;
    loop {
        let now = Instant::now();
        let slice = Duration::from_millis(VERIFY_POLL_SLICE_MS)
            .min(wait_end.saturating_duration_since(now));
        if !slice.is_zero() {
            sleep_bounded_checking_esc(slice, deadline, timeout_ms, cancel, esc_seq_at_start)?;
        }
        let curr = match capture::capture_window_params(
            hwnd,
            None,
            false,
            "auto",
            allow_screen_fallback,
            deadline,
            cancel,
        ) {
            Ok(c) => c,
            Err(err) if err.code == "window_closed" => {
                // Closing the target dialog/window is itself a definitive effect.
                return Ok((true, last_changed));
            }
            Err(err) => return Err(err),
        };
        let changed_pixels = if curr.width == baseline.width && curr.height == baseline.height {
            vision::diff_rgba_buffers(
                &baseline.rgba,
                &curr.rgba,
                baseline.width,
                baseline.height,
                Some(baseline.region),
                VERIFY_DIFF_THRESHOLD,
            )?
            .changed_pixels
        } else {
            (curr.width as u64) * (curr.height as u64)
        };
        last_changed = changed_pixels;
        if changed_pixels >= VERIFY_MIN_CHANGED_PIXELS {
            return Ok((true, changed_pixels));
        }
        if Instant::now() >= wait_end {
            return Ok((false, last_changed));
        }
    }
}

fn mark_effects_possible(exec_state: &mut ExecutionState) {
    exec_state.effects = "possible".to_string();
    exec_state.retry = "inspect_first".to_string();
}

fn record_completed_action(exec_state: &mut ExecutionState, res: &ActionResult) {
    exec_state.last_completed_action = Some(format!(
        "{}(hwnd={},tier={})",
        res.method, res.hwnd_hex, res.tier
    ));
}

fn record_action_telemetry(
    telemetry: &mut Telemetry,
    exec_state: &mut ExecutionState,
    res: &ActionResult,
) {
    telemetry.actions_count += 1;
    if res.takeover_used {
        telemetry.takeover_used = true;
        telemetry.takeover_ms = telemetry.takeover_ms.saturating_add(res.takeover_ms);
    }
    record_completed_action(exec_state, res);
}

fn wait_post_action(
    wait_ms: u64,
    deadline: Instant,
    timeout_ms: u64,
    cancel: &CancelToken,
    esc_seq_at_start: u64,
) -> AppResult<()> {
    if wait_ms == 0 {
        return Ok(());
    }
    sleep_bounded_checking_esc(
        Duration::from_millis(wait_ms),
        deadline,
        timeout_ms,
        cancel,
        esc_seq_at_start,
    )
}

fn resolve_effective_input_mode(
    parsed_mode: InputMode,
    hwnd: isize,
    no_foreground: bool,
    input_prefs: &mut SessionInputPrefs,
    turn_lease: &mut TurnInputLease,
) -> (InputMode, &'static str, bool) {
    match parsed_mode {
        InputMode::Background => (InputMode::Background, "background", false),
        InputMode::Foreground => {
            input_prefs.record_explicit_foreground(hwnd);
            turn_lease.set_keep_focus(input_prefs.should_keep_focus(hwnd));
            (InputMode::Foreground, "foreground", false)
        }
        InputMode::Auto => {
            let (eff, adaptive_fg) = input_prefs.resolve_auto_mode(hwnd, no_foreground);
            if adaptive_fg {
                turn_lease.set_keep_focus(true);
                (eff, "foreground", true)
            } else {
                turn_lease.set_keep_focus(input_prefs.should_keep_focus(hwnd));
                (InputMode::Auto, "auto", false)
            }
        }
    }
}

fn tag_adaptive_fg(res: &mut ActionResult, adaptive_fg: bool) {
    if adaptive_fg {
        match res.detail {
            Some(ref mut d) if !d.is_empty() => d.push_str("; adaptive_fg=true"),
            _ => res.detail = Some("adaptive_fg=true".to_string()),
        }
    }
}

fn clear_sticky_if_foreground_lost<T>(
    res: AppResult<T>,
    hwnd: isize,
    input_prefs: &mut SessionInputPrefs,
) -> AppResult<T> {
    if let Err(ref err) = res
        && matches!(err.code, "foreground_lost" | "window_closed")
    {
        input_prefs.on_foreground_lost(hwnd);
    }
    res
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch(
    func: HostFunction,
    mut ext: ArgExtractor<'_>,
    deadline: Instant,
    timeout_ms: u64,
    cancel: &CancelToken,
    esc_guard: &EscGuard,
    no_foreground: bool,
    allow_screen_fallback: bool,
    telemetry: &mut Telemetry,
    exec_state: &mut ExecutionState,
    turn_lease: &mut TurnInputLease,
    stdout_buf: &SharedStdoutBuffer,
    images: &mut ImageRegistry,
    views: &ViewRegistry,
    input_prefs: &mut SessionInputPrefs,
    uia: &UiaClient,
) -> AppResult<Value> {
    match func {
        HostFunction::UiTree => {
            let hwnd = ext.req_hwnd("hwnd")?;
            let max_depth = ext.default_u32("max_depth")?;
            let max_nodes = ext.default_usize("max_nodes")?;
            let filter = ext.opt_str("filter")?;
            let interactive_only = ext.default_bool("interactive_only")?;
            let control_types = ext.opt_str_list("control_types")?;
            let tree_timeout_ms = ext.default_u64("timeout_ms")?;
            ext.finish()?;
            turn_lease.release_focus_before_long_wait(&mut exec_state.cleanup_errors);
            let outcome = uia.ui_tree_streaming_with_timeout(
                hwnd,
                max_depth,
                max_nodes,
                filter.as_deref(),
                interactive_only,
                control_types.as_deref(),
                Some(tree_timeout_ms),
                deadline,
                cancel,
            )?;
            if outcome.truncated || outcome.timed_out {
                stdout_buf.append_str(&format!(
                    "[ui_tree] partial=true truncated={} timed_out={} nodes={}\n",
                    outcome.truncated,
                    outcome.timed_out,
                    outcome.elements.len()
                ));
            }
            serialize_to_json(&outcome.elements)
        }
        HostFunction::UiInvoke => {
            let hwnd = ext.req_hwnd("hwnd")?;
            let ref_id = ext.opt_str("ref_id")?;
            let name = ext.opt_str("name")?;
            let automation_id = ext.opt_str("automation_id")?;
            let control_type = ext.opt_str("control_type")?;
            let expected_title = ext.opt_str("expected_title")?;
            let wait_ms = ext.default_u64("wait_ms")?;
            ext.finish()?;
            esc_guard.check_not_aborted()?;
            mark_effects_possible(exec_state);
            let res = uia.ui_invoke_with_cancel(
                hwnd,
                ref_id.as_deref(),
                name.as_deref(),
                automation_id.as_deref(),
                control_type.as_deref(),
                expected_title.as_deref(),
                deadline,
                cancel,
            )?;
            telemetry.actions_count += 1;
            record_completed_action(exec_state, &res);
            wait_post_action(
                wait_ms,
                deadline,
                timeout_ms,
                cancel,
                esc_guard.esc_seq_at_start,
            )?;
            serialize_to_json(&res)
        }
        HostFunction::UiSetValue => {
            let hwnd = ext.req_hwnd("hwnd")?;
            let text = ext.req_str("text")?;
            let ref_id = ext.opt_str("ref_id")?;
            let name = ext.opt_str("name")?;
            let automation_id = ext.opt_str("automation_id")?;
            let control_type = ext.opt_str("control_type")?;
            let expected_title = ext.opt_str("expected_title")?;
            let wait_ms = ext.default_u64("wait_ms")?;
            ext.finish()?;
            esc_guard.check_not_aborted()?;
            mark_effects_possible(exec_state);
            let res = uia.ui_set_value_with_cancel(
                hwnd,
                &text,
                ref_id.as_deref(),
                name.as_deref(),
                automation_id.as_deref(),
                control_type.as_deref(),
                expected_title.as_deref(),
                deadline,
                cancel,
            )?;
            telemetry.actions_count += 1;
            record_completed_action(exec_state, &res);
            wait_post_action(
                wait_ms,
                deadline,
                timeout_ms,
                cancel,
                esc_guard.esc_seq_at_start,
            )?;
            serialize_to_json(&res)
        }
        HostFunction::WinClick => {
            let hwnd_opt = ext.req_nullable_hwnd("hwnd")?;
            let x_f = ext.req_f64("x")?;
            let y_f = ext.req_f64("y")?;
            let button = ext.default_str("button")?;
            let clicks = ext.default_u32("clicks")?;
            let mode = ext.default_str("mode")?;
            let view = ext.opt_view_id("view")?;
            let expected_title = ext.opt_str("expected_title")?;
            let verify_region = ext.opt_rect("verify_region")?;
            let wait_ms = ext.default_u64("wait_ms")?;
            let modifiers = ext.opt_str_or_str_list("modifiers")?;
            let scope_raw = ext.default_str("scope")?;
            ext.finish()?;

            let scope = ActionScope::parse(&scope_raw)?;
            let parsed_mode = input::parse_input_mode(&mode)?;
            let has_modifiers = match modifiers.as_deref() {
                Some(m) => !input::parse_modifier_keys(m)?.is_empty(),
                None => false,
            };
            if no_foreground
                && (scope == ActionScope::Screen
                    || parsed_mode == InputMode::Foreground
                    || (parsed_mode == InputMode::Auto && has_modifiers))
            {
                return Err(AppError::guardrail(
                    "foreground_disabled",
                    "Foreground takeover mode is disabled because --no-foreground is active",
                ));
            }
            let (effective_mode, effective_mode_str, adaptive_fg) = if let Some(h) =
                hwnd_opt.filter(|_| scope == ActionScope::Window)
            {
                resolve_effective_input_mode(parsed_mode, h, no_foreground, input_prefs, turn_lease)
            } else {
                (InputMode::Foreground, "foreground", false)
            };
            let resolved = resolve_input_point_with_scope(
                views,
                view.as_deref(),
                hwnd_opt,
                x_f,
                y_f,
                effective_mode,
                scope,
                "win_click",
            )?;
            match resolved {
                ResolvedInputPoint::WindowLocal { hwnd, x: px, y: py } => {
                    let phys_verify = resolve_verify_region_with_view(
                        views,
                        view.as_deref(),
                        hwnd,
                        verify_region,
                    )?;
                    let baseline = capture_verify_baseline(
                        hwnd,
                        phys_verify,
                        allow_screen_fallback,
                        deadline,
                        cancel,
                    )?;
                    let before_popups = list_popups_for_window(hwnd);
                    esc_guard.check_not_aborted()?;
                    mark_effects_possible(exec_state);
                    let mut res = clear_sticky_if_foreground_lost(
                        input::win_click_with_context(
                            hwnd,
                            px,
                            py,
                            &button,
                            clicks,
                            effective_mode_str,
                            modifiers.as_deref(),
                            expected_title.as_deref(),
                            Some(deadline),
                            Some(cancel),
                            Some(turn_lease),
                            &mut exec_state.cleanup_errors,
                        ),
                        hwnd,
                        input_prefs,
                    )?;
                    tag_adaptive_fg(&mut res, adaptive_fg);
                    record_action_telemetry(telemetry, exec_state, &res);

                    if let Some(ref base) = baseline {
                        let (mut verified, mut changed_px) = poll_verify_change(
                            hwnd,
                            base,
                            allow_screen_fallback,
                            deadline,
                            timeout_ms,
                            cancel,
                            esc_guard.esc_seq_at_start,
                        )?;
                        if !verified
                            && parsed_mode == InputMode::Auto
                            && res.tier == 2
                            && !no_foreground
                        {
                            esc_guard.check_not_aborted()?;
                            res = clear_sticky_if_foreground_lost(
                                input::win_click_with_context(
                                    hwnd,
                                    px,
                                    py,
                                    &button,
                                    clicks,
                                    "foreground",
                                    modifiers.as_deref(),
                                    expected_title.as_deref(),
                                    Some(deadline),
                                    Some(cancel),
                                    Some(turn_lease),
                                    &mut exec_state.cleanup_errors,
                                ),
                                hwnd,
                                input_prefs,
                            )?;
                            record_action_telemetry(telemetry, exec_state, &res);
                            let (fg_verified, fg_changed) = poll_verify_change(
                                hwnd,
                                base,
                                allow_screen_fallback,
                                deadline,
                                timeout_ms,
                                cancel,
                                esc_guard.esc_seq_at_start,
                            )?;
                            verified = fg_verified;
                            changed_px = fg_changed;
                            if fg_verified {
                                input_prefs.record_foreground_fallback(hwnd);
                                turn_lease.set_keep_focus(true);
                            }
                        }
                        res.verified = Some(verified);
                        res.changed_pixels = Some(changed_px);
                    }
                    wait_post_action(
                        wait_ms,
                        deadline,
                        timeout_ms,
                        cancel,
                        esc_guard.esc_seq_at_start,
                    )?;
                    res.popups = diff_new_popups(&before_popups, &list_popups_for_window(hwnd));
                    serialize_to_json(&res)
                }
                ResolvedInputPoint::Screen {
                    x: sx,
                    y: sy,
                    anchor_hwnd,
                    inside_anchor,
                } => {
                    if no_foreground {
                        return Err(AppError::guardrail(
                            "foreground_disabled",
                            "Foreground takeover mode is disabled because --no-foreground is active",
                        ));
                    }
                    if let (Some(hwnd), true) = (anchor_hwnd, inside_anchor) {
                        input_prefs.record_explicit_foreground(hwnd);
                        turn_lease.set_keep_focus(input_prefs.should_keep_focus(hwnd));
                        let live = query_live_window_geometry(hwnd);
                        let px = sx.saturating_sub(live.rect.x);
                        let py = sy.saturating_sub(live.rect.y);
                        let phys_verify = resolve_verify_region_with_view(
                            views,
                            view.as_deref(),
                            hwnd,
                            verify_region,
                        )?;
                        let baseline = capture_verify_baseline(
                            hwnd,
                            phys_verify,
                            allow_screen_fallback,
                            deadline,
                            cancel,
                        )?;
                        let before_popups = list_popups_for_window(hwnd);
                        esc_guard.check_not_aborted()?;
                        mark_effects_possible(exec_state);
                        let mut res = clear_sticky_if_foreground_lost(
                            input::win_click_with_context(
                                hwnd,
                                px,
                                py,
                                &button,
                                clicks,
                                "foreground",
                                modifiers.as_deref(),
                                expected_title.as_deref(),
                                Some(deadline),
                                Some(cancel),
                                Some(turn_lease),
                                &mut exec_state.cleanup_errors,
                            ),
                            hwnd,
                            input_prefs,
                        )?;
                        record_action_telemetry(telemetry, exec_state, &res);
                        if let Some(ref base) = baseline {
                            let (verified, changed_px) = poll_verify_change(
                                hwnd,
                                base,
                                allow_screen_fallback,
                                deadline,
                                timeout_ms,
                                cancel,
                                esc_guard.esc_seq_at_start,
                            )?;
                            res.verified = Some(verified);
                            res.changed_pixels = Some(changed_px);
                        }
                        wait_post_action(
                            wait_ms,
                            deadline,
                            timeout_ms,
                            cancel,
                            esc_guard.esc_seq_at_start,
                        )?;
                        res.popups = diff_new_popups(&before_popups, &list_popups_for_window(hwnd));
                        return serialize_to_json(&res);
                    }
                    if verify_region.is_some() {
                        return Err(AppError::invalid_arg(
                            "win_click(verify_region=...) requires a target window inside bounds",
                        ));
                    }
                    esc_guard.check_not_aborted()?;
                    mark_effects_possible(exec_state);
                    let res = input::screen_click_with_context(
                        sx,
                        sy,
                        &button,
                        clicks,
                        modifiers.as_deref(),
                        Some(deadline),
                        Some(cancel),
                        Some(turn_lease),
                        &mut exec_state.cleanup_errors,
                    )?;
                    record_action_telemetry(telemetry, exec_state, &res);
                    wait_post_action(
                        wait_ms,
                        deadline,
                        timeout_ms,
                        cancel,
                        esc_guard.esc_seq_at_start,
                    )?;
                    serialize_to_json(&res)
                }
            }
        }
        HostFunction::ClickText => {
            let hwnd_opt = ext.req_nullable_hwnd("hwnd")?;
            let text = ext.req_str("text")?;
            let region = ext.opt_rect("region")?;
            let button = ext.default_str("button")?;
            let clicks = ext.default_u32("clicks")?;
            let index = ext.default_usize("index")?;
            let mode = ext.default_str("mode")?;
            let modifiers = ext.opt_str_or_str_list("modifiers")?;
            let lang = ext.opt_str("lang")?;
            let exact = ext.default_bool("exact")?;
            let wait_timeout_ms = ext.default_u64("timeout_ms")?;
            let wait_ms = ext.default_u64("wait_ms")?;
            let view = ext.opt_view_id("view")?;
            let scope_raw = ext.default_str("scope")?;
            ext.finish()?;

            let parsed_scope = ActionScope::parse(&scope_raw)?;
            let effective_scope = if parsed_scope == ActionScope::Window
                && hwnd_opt.is_none()
                && let Some(ref vid) = view
                && views.get(vid).is_ok_and(|v| v.scope == ActionScope::Screen)
            {
                ActionScope::Screen
            } else {
                parsed_scope
            };
            let parsed_mode = input::parse_input_mode(&mode)?;
            let has_modifiers = match modifiers.as_deref() {
                Some(m) => !input::parse_modifier_keys(m)?.is_empty(),
                None => false,
            };
            if no_foreground
                && (effective_scope == ActionScope::Screen
                    || parsed_mode == InputMode::Foreground
                    || (parsed_mode == InputMode::Auto && has_modifiers))
            {
                return Err(AppError::guardrail(
                    "foreground_disabled",
                    "Foreground takeover mode is disabled because --no-foreground is active",
                ));
            }
            match effective_scope {
                ActionScope::Window => {
                    let Some(hwnd) = hwnd_opt else {
                        return Err(AppError::invalid_arg(
                            "click_text() with scope='window' requires 'hwnd' (pass scope='screen' to locate and click text on the full screen)",
                        ));
                    };
                    let found = find_text_on_target(
                        TargetHandle::Hwnd(hwnd),
                        &text,
                        region,
                        lang.as_deref(),
                        exact,
                        wait_timeout_ms,
                        100,
                        view.as_deref(),
                        allow_screen_fallback,
                        deadline,
                        timeout_ms,
                        cancel,
                        esc_guard,
                        images,
                        views,
                    )?;
                    let Some(chosen) = found.matches.get(index) else {
                        let reason = if found.timed_out {
                            format!(
                                "click_text timed out after {wait_timeout_ms}ms waiting for '{text}' (found {} matches)",
                                found.matches.len()
                            )
                        } else {
                            format!(
                                "click_text could not find match index {index} for '{text}' (found {} matches)",
                                found.matches.len()
                            )
                        };
                        return Err(AppError::not_found(reason));
                    };
                    let [px, py] = chosen.center;
                    let before_popups = list_popups_for_window(hwnd);
                    let (_, effective_mode_str, adaptive_fg) = resolve_effective_input_mode(
                        parsed_mode,
                        hwnd,
                        no_foreground,
                        input_prefs,
                        turn_lease,
                    );
                    esc_guard.check_not_aborted()?;
                    mark_effects_possible(exec_state);
                    let mut res = clear_sticky_if_foreground_lost(
                        input::win_click_with_context(
                            hwnd,
                            px,
                            py,
                            &button,
                            clicks,
                            effective_mode_str,
                            modifiers.as_deref(),
                            None,
                            Some(deadline),
                            Some(cancel),
                            Some(turn_lease),
                            &mut exec_state.cleanup_errors,
                        ),
                        hwnd,
                        input_prefs,
                    )?;
                    tag_adaptive_fg(&mut res, adaptive_fg);
                    record_action_telemetry(telemetry, exec_state, &res);
                    wait_post_action(
                        wait_ms,
                        deadline,
                        timeout_ms,
                        cancel,
                        esc_guard.esc_seq_at_start,
                    )?;
                    res.matched_text = Some(chosen.text.clone());
                    res.matched_bbox = Some(chosen.bbox);
                    res.popups = diff_new_popups(&before_popups, &list_popups_for_window(hwnd));
                    serialize_to_json(&res)
                }
                ActionScope::Screen => {
                    let found = find_text_on_screen(
                        hwnd_opt,
                        &text,
                        region,
                        lang.as_deref(),
                        exact,
                        wait_timeout_ms,
                        100,
                        view.as_deref(),
                        allow_screen_fallback,
                        deadline,
                        timeout_ms,
                        cancel,
                        esc_guard,
                        images,
                        views,
                    )?;
                    let Some(chosen) = found.matches.get(index) else {
                        let reason = if found.timed_out {
                            format!(
                                "click_text timed out after {wait_timeout_ms}ms waiting for '{text}' (found {} matches)",
                                found.matches.len()
                            )
                        } else {
                            format!(
                                "click_text could not find match index {index} for '{text}' (found {} matches)",
                                found.matches.len()
                            )
                        };
                        return Err(AppError::not_found(reason));
                    };
                    let [sx, sy] = chosen.center;
                    esc_guard.check_not_aborted()?;
                    mark_effects_possible(exec_state);
                    let mut res = input::screen_click_with_context(
                        sx,
                        sy,
                        &button,
                        clicks,
                        modifiers.as_deref(),
                        Some(deadline),
                        Some(cancel),
                        Some(turn_lease),
                        &mut exec_state.cleanup_errors,
                    )?;
                    record_action_telemetry(telemetry, exec_state, &res);
                    wait_post_action(
                        wait_ms,
                        deadline,
                        timeout_ms,
                        cancel,
                        esc_guard.esc_seq_at_start,
                    )?;
                    res.matched_text = Some(chosen.text.clone());
                    res.matched_bbox = Some(chosen.bbox);
                    serialize_to_json(&res)
                }
            }
        }
        HostFunction::WinMouse => {
            let hwnd_opt = ext.req_nullable_hwnd("hwnd")?;
            let x_f = ext.req_f64("x")?;
            let y_f = ext.req_f64("y")?;
            let action = ext.default_str("action")?;
            let button = ext.default_str("button")?;
            let mode = ext.default_str("mode")?;
            let view = ext.opt_view_id("view")?;
            let modifiers = ext.opt_str_or_str_list("modifiers")?;
            let expected_title = ext.opt_str("expected_title")?;
            let wait_ms = ext.default_u64("wait_ms")?;
            let scope_raw = ext.default_str("scope")?;
            ext.finish()?;

            let scope = ActionScope::parse(&scope_raw)?;
            let parsed_mode = input::parse_input_mode(&mode)?;
            let has_modifiers = match modifiers.as_deref() {
                Some(m) => !input::parse_modifier_keys(m)?.is_empty(),
                None => false,
            };
            if no_foreground
                && (scope == ActionScope::Screen
                    || parsed_mode == InputMode::Foreground
                    || (parsed_mode == InputMode::Auto && has_modifiers))
            {
                return Err(AppError::guardrail(
                    "foreground_disabled",
                    "Foreground takeover mode is disabled because --no-foreground is active",
                ));
            }
            let (effective_mode, effective_mode_str, adaptive_fg) = if let Some(h) =
                hwnd_opt.filter(|_| scope == ActionScope::Window)
            {
                resolve_effective_input_mode(parsed_mode, h, no_foreground, input_prefs, turn_lease)
            } else {
                (InputMode::Foreground, "foreground", false)
            };
            let resolved = resolve_input_point_with_scope(
                views,
                view.as_deref(),
                hwnd_opt,
                x_f,
                y_f,
                effective_mode,
                scope,
                "win_mouse",
            )?;
            match resolved {
                ResolvedInputPoint::WindowLocal { hwnd, x: px, y: py } => {
                    esc_guard.check_not_aborted()?;
                    mark_effects_possible(exec_state);
                    let mut res = clear_sticky_if_foreground_lost(
                        input::win_mouse_with_context(
                            hwnd,
                            px,
                            py,
                            &action,
                            &button,
                            effective_mode_str,
                            modifiers.as_deref(),
                            expected_title.as_deref(),
                            Some(deadline),
                            Some(cancel),
                            turn_lease,
                            &mut exec_state.cleanup_errors,
                        ),
                        hwnd,
                        input_prefs,
                    )?;
                    tag_adaptive_fg(&mut res, adaptive_fg);
                    record_action_telemetry(telemetry, exec_state, &res);
                    wait_post_action(
                        wait_ms,
                        deadline,
                        timeout_ms,
                        cancel,
                        esc_guard.esc_seq_at_start,
                    )?;
                    serialize_to_json(&res)
                }
                ResolvedInputPoint::Screen {
                    x: sx,
                    y: sy,
                    anchor_hwnd,
                    inside_anchor,
                } => {
                    if no_foreground {
                        return Err(AppError::guardrail(
                            "foreground_disabled",
                            "Foreground takeover mode is disabled because --no-foreground is active",
                        ));
                    }
                    let is_down = matches!(
                        action.trim().to_ascii_lowercase().as_str(),
                        "down" | "press"
                    );
                    esc_guard.check_not_aborted()?;
                    mark_effects_possible(exec_state);
                    let res = if is_down
                        && inside_anchor
                        && !turn_lease.has_held_mouse()
                        && let Some(hwnd) = anchor_hwnd
                    {
                        input_prefs.record_explicit_foreground(hwnd);
                        turn_lease.set_keep_focus(input_prefs.should_keep_focus(hwnd));
                        let live = query_live_window_geometry(hwnd);
                        let px = sx.saturating_sub(live.rect.x);
                        let py = sy.saturating_sub(live.rect.y);
                        clear_sticky_if_foreground_lost(
                            input::win_mouse_with_context(
                                hwnd,
                                px,
                                py,
                                &action,
                                &button,
                                "foreground",
                                modifiers.as_deref(),
                                expected_title.as_deref(),
                                Some(deadline),
                                Some(cancel),
                                turn_lease,
                                &mut exec_state.cleanup_errors,
                            ),
                            hwnd,
                            input_prefs,
                        )?
                    } else {
                        input::screen_mouse_with_context(
                            sx,
                            sy,
                            &action,
                            &button,
                            modifiers.as_deref(),
                            Some(deadline),
                            Some(cancel),
                            turn_lease,
                            &mut exec_state.cleanup_errors,
                        )?
                    };
                    record_action_telemetry(telemetry, exec_state, &res);
                    wait_post_action(
                        wait_ms,
                        deadline,
                        timeout_ms,
                        cancel,
                        esc_guard.esc_seq_at_start,
                    )?;
                    serialize_to_json(&res)
                }
            }
        }
        HostFunction::WinDrag => {
            let hwnd_opt = ext.req_nullable_hwnd("hwnd")?;
            let x1_f = ext.req_f64("x1")?;
            let y1_f = ext.req_f64("y1")?;
            let x2_f = ext.req_f64("x2")?;
            let y2_f = ext.req_f64("y2")?;
            let button = ext.default_str("button")?;
            let steps = ext.default_u32("steps")?;
            let step_delay_ms = ext.default_u64("step_delay_ms")?;
            let mode = ext.default_str("mode")?;
            let view = ext.opt_view_id("view")?;
            let expected_title = ext.opt_str("expected_title")?;
            let verify_region = ext.opt_rect("verify_region")?;
            let wait_ms = ext.default_u64("wait_ms")?;
            let modifiers = ext.opt_str_or_str_list("modifiers")?;
            let scope_raw = ext.default_str("scope")?;
            ext.finish()?;

            let scope = ActionScope::parse(&scope_raw)?;
            let parsed_mode = input::parse_input_mode(&mode)?;
            let has_modifiers = match modifiers.as_deref() {
                Some(m) => !input::parse_modifier_keys(m)?.is_empty(),
                None => false,
            };
            if no_foreground
                && (scope == ActionScope::Screen
                    || parsed_mode == InputMode::Foreground
                    || (parsed_mode == InputMode::Auto && has_modifiers))
            {
                return Err(AppError::guardrail(
                    "foreground_disabled",
                    "Foreground takeover mode is disabled because --no-foreground is active",
                ));
            }
            let (effective_mode, effective_mode_str, adaptive_fg) = if let Some(h) =
                hwnd_opt.filter(|_| scope == ActionScope::Window)
            {
                resolve_effective_input_mode(parsed_mode, h, no_foreground, input_prefs, turn_lease)
            } else {
                (InputMode::Foreground, "foreground", false)
            };
            let start = resolve_input_point_with_scope(
                views,
                view.as_deref(),
                hwnd_opt,
                x1_f,
                y1_f,
                effective_mode,
                scope,
                "win_drag",
            )?;
            let end = resolve_input_point_with_scope(
                views,
                view.as_deref(),
                hwnd_opt,
                x2_f,
                y2_f,
                effective_mode,
                scope,
                "win_drag",
            )?;
            match (start, end) {
                (
                    ResolvedInputPoint::WindowLocal {
                        hwnd,
                        x: px1,
                        y: py1,
                    },
                    ResolvedInputPoint::WindowLocal { x: px2, y: py2, .. },
                ) => {
                    let phys_verify = resolve_verify_region_with_view(
                        views,
                        view.as_deref(),
                        hwnd,
                        verify_region,
                    )?;
                    let baseline = capture_verify_baseline(
                        hwnd,
                        phys_verify,
                        allow_screen_fallback,
                        deadline,
                        cancel,
                    )?;
                    esc_guard.check_not_aborted()?;
                    mark_effects_possible(exec_state);
                    let mut res = clear_sticky_if_foreground_lost(
                        input::win_drag_with_context(
                            hwnd,
                            px1,
                            py1,
                            px2,
                            py2,
                            &button,
                            steps,
                            step_delay_ms,
                            effective_mode_str,
                            modifiers.as_deref(),
                            expected_title.as_deref(),
                            Some(deadline),
                            Some(cancel),
                            Some(turn_lease),
                            &mut exec_state.cleanup_errors,
                        ),
                        hwnd,
                        input_prefs,
                    )?;
                    tag_adaptive_fg(&mut res, adaptive_fg);
                    record_action_telemetry(telemetry, exec_state, &res);

                    if let Some(ref base) = baseline {
                        let (mut verified, mut changed_px) = poll_verify_change(
                            hwnd,
                            base,
                            allow_screen_fallback,
                            deadline,
                            timeout_ms,
                            cancel,
                            esc_guard.esc_seq_at_start,
                        )?;
                        if !verified
                            && parsed_mode == InputMode::Auto
                            && res.tier == 2
                            && !no_foreground
                        {
                            esc_guard.check_not_aborted()?;
                            res = clear_sticky_if_foreground_lost(
                                input::win_drag_with_context(
                                    hwnd,
                                    px1,
                                    py1,
                                    px2,
                                    py2,
                                    &button,
                                    steps,
                                    step_delay_ms,
                                    "foreground",
                                    modifiers.as_deref(),
                                    expected_title.as_deref(),
                                    Some(deadline),
                                    Some(cancel),
                                    Some(turn_lease),
                                    &mut exec_state.cleanup_errors,
                                ),
                                hwnd,
                                input_prefs,
                            )?;
                            record_action_telemetry(telemetry, exec_state, &res);
                            let (fg_verified, fg_changed) = poll_verify_change(
                                hwnd,
                                base,
                                allow_screen_fallback,
                                deadline,
                                timeout_ms,
                                cancel,
                                esc_guard.esc_seq_at_start,
                            )?;
                            verified = fg_verified;
                            changed_px = fg_changed;
                            if fg_verified {
                                input_prefs.record_foreground_fallback(hwnd);
                                turn_lease.set_keep_focus(true);
                            }
                        }
                        res.verified = Some(verified);
                        res.changed_pixels = Some(changed_px);
                    }
                    wait_post_action(
                        wait_ms,
                        deadline,
                        timeout_ms,
                        cancel,
                        esc_guard.esc_seq_at_start,
                    )?;
                    serialize_to_json(&res)
                }
                (
                    ResolvedInputPoint::Screen {
                        x: sx1,
                        y: sy1,
                        anchor_hwnd,
                        inside_anchor,
                    },
                    ResolvedInputPoint::Screen { x: sx2, y: sy2, .. },
                ) => {
                    if no_foreground {
                        return Err(AppError::guardrail(
                            "foreground_disabled",
                            "Foreground takeover mode is disabled because --no-foreground is active",
                        ));
                    }
                    if let (Some(hwnd), true) = (anchor_hwnd, inside_anchor) {
                        input_prefs.record_explicit_foreground(hwnd);
                        turn_lease.set_keep_focus(input_prefs.should_keep_focus(hwnd));
                        let live = query_live_window_geometry(hwnd);
                        let px1 = sx1.saturating_sub(live.rect.x);
                        let py1 = sy1.saturating_sub(live.rect.y);
                        let px2 = sx2.saturating_sub(live.rect.x);
                        let py2 = sy2.saturating_sub(live.rect.y);
                        let phys_verify = resolve_verify_region_with_view(
                            views,
                            view.as_deref(),
                            hwnd,
                            verify_region,
                        )?;
                        let baseline = capture_verify_baseline(
                            hwnd,
                            phys_verify,
                            allow_screen_fallback,
                            deadline,
                            cancel,
                        )?;
                        esc_guard.check_not_aborted()?;
                        mark_effects_possible(exec_state);
                        let mut res = clear_sticky_if_foreground_lost(
                            input::win_drag_with_context(
                                hwnd,
                                px1,
                                py1,
                                px2,
                                py2,
                                &button,
                                steps,
                                step_delay_ms,
                                "foreground",
                                modifiers.as_deref(),
                                expected_title.as_deref(),
                                Some(deadline),
                                Some(cancel),
                                Some(turn_lease),
                                &mut exec_state.cleanup_errors,
                            ),
                            hwnd,
                            input_prefs,
                        )?;
                        record_action_telemetry(telemetry, exec_state, &res);
                        if let Some(ref base) = baseline {
                            let (verified, changed_px) = poll_verify_change(
                                hwnd,
                                base,
                                allow_screen_fallback,
                                deadline,
                                timeout_ms,
                                cancel,
                                esc_guard.esc_seq_at_start,
                            )?;
                            res.verified = Some(verified);
                            res.changed_pixels = Some(changed_px);
                        }
                        wait_post_action(
                            wait_ms,
                            deadline,
                            timeout_ms,
                            cancel,
                            esc_guard.esc_seq_at_start,
                        )?;
                        return serialize_to_json(&res);
                    }
                    if verify_region.is_some() {
                        return Err(AppError::invalid_arg(
                            "win_drag(verify_region=...) requires a target window inside bounds",
                        ));
                    }
                    esc_guard.check_not_aborted()?;
                    mark_effects_possible(exec_state);
                    let res = input::screen_drag_with_context(
                        sx1,
                        sy1,
                        sx2,
                        sy2,
                        &button,
                        steps,
                        step_delay_ms,
                        modifiers.as_deref(),
                        Some(deadline),
                        Some(cancel),
                        Some(turn_lease),
                        &mut exec_state.cleanup_errors,
                    )?;
                    record_action_telemetry(telemetry, exec_state, &res);
                    wait_post_action(
                        wait_ms,
                        deadline,
                        timeout_ms,
                        cancel,
                        esc_guard.esc_seq_at_start,
                    )?;
                    serialize_to_json(&res)
                }
                _ => unreachable!("start and end resolve under the same scope"),
            }
        }
        HostFunction::WinScroll => {
            let hwnd_opt = ext.req_nullable_hwnd("hwnd")?;
            let x_f = ext.req_f64("x")?;
            let y_f = ext.req_f64("y")?;
            let delta_y = ext.default_i32("delta_y")?;
            let delta_x = ext.default_i32("delta_x")?;
            let mode = ext.default_str("mode")?;
            let view = ext.opt_view_id("view")?;
            let expected_title = ext.opt_str("expected_title")?;
            let wait_ms = ext.default_u64("wait_ms")?;
            let scope_raw = ext.default_str("scope")?;
            ext.finish()?;

            let scope = ActionScope::parse(&scope_raw)?;
            let parsed_mode = input::parse_input_mode(&mode)?;
            if no_foreground
                && (scope == ActionScope::Screen || parsed_mode == InputMode::Foreground)
            {
                return Err(AppError::guardrail(
                    "foreground_disabled",
                    "Foreground takeover mode is disabled because --no-foreground is active",
                ));
            }
            let (effective_mode, effective_mode_str, adaptive_fg) = if let Some(h) =
                hwnd_opt.filter(|_| scope == ActionScope::Window)
            {
                resolve_effective_input_mode(parsed_mode, h, no_foreground, input_prefs, turn_lease)
            } else {
                (InputMode::Foreground, "foreground", false)
            };
            let resolved = resolve_input_point_with_scope(
                views,
                view.as_deref(),
                hwnd_opt,
                x_f,
                y_f,
                effective_mode,
                scope,
                "win_scroll",
            )?;
            match resolved {
                ResolvedInputPoint::WindowLocal { hwnd, x: px, y: py } => {
                    esc_guard.check_not_aborted()?;
                    mark_effects_possible(exec_state);
                    let mut res = clear_sticky_if_foreground_lost(
                        input::win_scroll_with_context(
                            hwnd,
                            px,
                            py,
                            delta_y,
                            delta_x,
                            effective_mode_str,
                            expected_title.as_deref(),
                            Some(deadline),
                            Some(cancel),
                            Some(turn_lease),
                            &mut exec_state.cleanup_errors,
                        ),
                        hwnd,
                        input_prefs,
                    )?;
                    tag_adaptive_fg(&mut res, adaptive_fg);
                    record_action_telemetry(telemetry, exec_state, &res);
                    wait_post_action(
                        wait_ms,
                        deadline,
                        timeout_ms,
                        cancel,
                        esc_guard.esc_seq_at_start,
                    )?;
                    serialize_to_json(&res)
                }
                ResolvedInputPoint::Screen { x: sx, y: sy, .. } => {
                    if no_foreground {
                        return Err(AppError::guardrail(
                            "foreground_disabled",
                            "Foreground takeover mode is disabled because --no-foreground is active",
                        ));
                    }
                    esc_guard.check_not_aborted()?;
                    mark_effects_possible(exec_state);
                    let res = input::screen_scroll_with_context(
                        sx,
                        sy,
                        delta_y,
                        delta_x,
                        Some(deadline),
                        Some(cancel),
                        Some(turn_lease),
                        &mut exec_state.cleanup_errors,
                    )?;
                    record_action_telemetry(telemetry, exec_state, &res);
                    wait_post_action(
                        wait_ms,
                        deadline,
                        timeout_ms,
                        cancel,
                        esc_guard.esc_seq_at_start,
                    )?;
                    serialize_to_json(&res)
                }
            }
        }
        HostFunction::WinPress => {
            let hwnd = ext.req_hwnd("hwnd")?;
            let keys = ext.req_str("keys")?;
            let mode = ext.default_str("mode")?;
            let force_ime_off = ext.default_bool("force_ime_off")?;
            let expected_title = ext.opt_str("expected_title")?;
            let verify_region = ext.opt_rect("verify_region")?;
            let wait_ms = ext.default_u64("wait_ms")?;
            ext.finish()?;
            let parsed_mode = input::parse_input_mode(&mode)?;
            if no_foreground {
                let chord = input::parse_key_chord(&keys)?;
                if parsed_mode == InputMode::Foreground
                    || (parsed_mode == InputMode::Auto && chord.has_modifiers())
                {
                    return Err(AppError::guardrail(
                        "foreground_disabled",
                        "win_press foreground takeover is disabled because --no-foreground is active",
                    ));
                }
            }
            let (_, effective_mode_str, adaptive_fg) = resolve_effective_input_mode(
                parsed_mode,
                hwnd,
                no_foreground,
                input_prefs,
                turn_lease,
            );
            let baseline = capture_verify_baseline(
                hwnd,
                verify_region,
                allow_screen_fallback,
                deadline,
                cancel,
            )?;
            let before_popups = list_popups_for_window(hwnd);
            esc_guard.check_not_aborted()?;
            mark_effects_possible(exec_state);
            let mut res = clear_sticky_if_foreground_lost(
                input::win_press_with_context(
                    hwnd,
                    &keys,
                    effective_mode_str,
                    force_ime_off,
                    expected_title.as_deref(),
                    Some(deadline),
                    Some(cancel),
                    Some(turn_lease),
                    &mut exec_state.cleanup_errors,
                ),
                hwnd,
                input_prefs,
            )?;
            tag_adaptive_fg(&mut res, adaptive_fg);
            record_action_telemetry(telemetry, exec_state, &res);

            if let Some(ref base) = baseline {
                let (mut verified, mut changed_px) = poll_verify_change(
                    hwnd,
                    base,
                    allow_screen_fallback,
                    deadline,
                    timeout_ms,
                    cancel,
                    esc_guard.esc_seq_at_start,
                )?;
                if !verified && parsed_mode == InputMode::Auto && res.tier == 2 && !no_foreground {
                    esc_guard.check_not_aborted()?;
                    res = clear_sticky_if_foreground_lost(
                        input::win_press_with_context(
                            hwnd,
                            &keys,
                            "foreground",
                            force_ime_off,
                            expected_title.as_deref(),
                            Some(deadline),
                            Some(cancel),
                            Some(turn_lease),
                            &mut exec_state.cleanup_errors,
                        ),
                        hwnd,
                        input_prefs,
                    )?;
                    record_action_telemetry(telemetry, exec_state, &res);
                    let (fg_verified, fg_changed) = poll_verify_change(
                        hwnd,
                        base,
                        allow_screen_fallback,
                        deadline,
                        timeout_ms,
                        cancel,
                        esc_guard.esc_seq_at_start,
                    )?;
                    verified = fg_verified;
                    changed_px = fg_changed;
                    if fg_verified {
                        input_prefs.record_foreground_fallback(hwnd);
                        turn_lease.set_keep_focus(true);
                    }
                }
                res.verified = Some(verified);
                res.changed_pixels = Some(changed_px);
            }
            wait_post_action(
                wait_ms,
                deadline,
                timeout_ms,
                cancel,
                esc_guard.esc_seq_at_start,
            )?;
            res.popups = diff_new_popups(&before_popups, &list_popups_for_window(hwnd));
            serialize_to_json(&res)
        }
        HostFunction::WinType => {
            let hwnd = ext.req_hwnd("hwnd")?;
            let text = ext.req_str("text")?;
            let mode = ext.default_str("mode")?;
            let force_ime_off = ext.default_bool("force_ime_off")?;
            let expected_title = ext.opt_str("expected_title")?;
            let wait_ms = ext.default_u64("wait_ms")?;
            let paste = ext.default_bool("paste")?;
            ext.finish()?;
            let parsed_mode = input::parse_input_mode(&mode)?;
            if no_foreground
                && (parsed_mode == InputMode::Foreground
                    || (paste && parsed_mode == InputMode::Auto))
            {
                return Err(AppError::guardrail(
                    "foreground_disabled",
                    "win_type foreground takeover is disabled because --no-foreground is active",
                ));
            }
            let (_, effective_mode_str, adaptive_fg) = resolve_effective_input_mode(
                parsed_mode,
                hwnd,
                no_foreground,
                input_prefs,
                turn_lease,
            );
            esc_guard.check_not_aborted()?;
            mark_effects_possible(exec_state);
            let mut res = clear_sticky_if_foreground_lost(
                input::win_type_with_context(
                    hwnd,
                    &text,
                    effective_mode_str,
                    force_ime_off,
                    paste,
                    expected_title.as_deref(),
                    Some(deadline),
                    Some(cancel),
                    Some(turn_lease),
                    &mut exec_state.cleanup_errors,
                ),
                hwnd,
                input_prefs,
            )?;
            tag_adaptive_fg(&mut res, adaptive_fg);
            telemetry.actions_count += 1;
            if res.takeover_used {
                telemetry.takeover_used = true;
                telemetry.takeover_ms = telemetry.takeover_ms.saturating_add(res.takeover_ms);
            }
            record_completed_action(exec_state, &res);
            wait_post_action(
                wait_ms,
                deadline,
                timeout_ms,
                cancel,
                esc_guard.esc_seq_at_start,
            )?;
            serialize_to_json(&res)
        }
        _ => unreachable!("non-input/uia function routed to input_uia::dispatch"),
    }
}
