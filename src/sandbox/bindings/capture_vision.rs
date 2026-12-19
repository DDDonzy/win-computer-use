use crate::error::{AppError, AppResult};
use crate::platform::{capture, input::TurnInputLease, window as win32_window};
use crate::sandbox::args::{ArgExtractor, TargetHandle};
use crate::sandbox::bindings::{EscGuard, StorageHostContext, system::sleep_bounded_checking_esc};
use crate::sandbox::bridge::serialize_to_json;
use crate::sandbox::registry::HostFunction;
use crate::types::{
    ActionScope, CancelToken, DiffResult, ExecutionState, FindTextResult, PreviewInfo, Rect,
};
use crate::vision::{
    self, ocr,
    ops::resolve_region,
    store::{self as image_store, ImageRegistry, ViewRegistry},
};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// Serializes a `PreviewInfo` for the Python return value of `snap()` / `img_for_ai()`.
///
/// Turn-end MCP attachment fields (`inlined`, `inline_omitted_reason`, `base64_png`) are only
/// decided after the script completes (based on `return_image`, `MAX_INLINE_IMAGES`, and
/// same-turn deduplication) and are reported on `ExecOutput.images` instead of mid-script dicts.
fn serialize_preview_for_python(preview: &PreviewInfo) -> AppResult<Value> {
    let mut val = serialize_to_json(preview)?;
    if let Some(obj) = val.as_object_mut() {
        obj.remove("inlined");
        obj.remove("inline_omitted_reason");
        obj.remove("base64_png");
    }
    Ok(val)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn find_text_on_target(
    target: TargetHandle,
    query: &str,
    region: Option<Rect>,
    lang: Option<&str>,
    exact: bool,
    wait_timeout_ms: u64,
    poll_ms: u64,
    view: Option<&str>,
    allow_screen_fallback: bool,
    deadline: Instant,
    timeout_ms: u64,
    cancel: &CancelToken,
    esc_guard: &EscGuard,
    images: &mut ImageRegistry,
    views: &ViewRegistry,
) -> AppResult<FindTextResult> {
    if query.trim().is_empty() {
        return Err(AppError::invalid_arg("find_text query cannot be empty"));
    }
    let stop_check = || esc_guard.esc_fired_this_exec();

    match target {
        TargetHandle::ImgId(img_id) => {
            let img = images.get(&img_id)?;
            let effective_region = if let Some(vid) = view {
                let phys = views.view_rect_to_physical(vid, Some(img.hwnd), region)?;
                let rel_x = phys.x.saturating_sub(img.window_offset_x);
                let rel_y = phys.y.saturating_sub(img.window_offset_y);
                if rel_x < 0 || rel_y < 0 {
                    return Err(AppError::invalid_arg(format!(
                        "Mapped preview region [{}, {}, {}, {}] lies outside captured image '{img_id}' offset ({}, {})",
                        phys.x, phys.y, phys.w, phys.h, img.window_offset_x, img.window_offset_y
                    )));
                }
                Some(clamp_rect_to_bounds(
                    Rect::new(rel_x, rel_y, phys.w, phys.h),
                    img.width,
                    img.height,
                ))
            } else {
                region
            };
            let ocr_res = ocr::img_ocr_with_cancel(
                img,
                effective_region,
                lang,
                deadline,
                cancel,
                Some(&stop_check),
            )?;
            let (off_x, off_y, coord_space) = if img.scope == ActionScope::Screen {
                (img.origin_screen_x, img.origin_screen_y, "screen_physical")
            } else {
                (img.window_offset_x, img.window_offset_y, "window_physical")
            };
            let matches = ocr::match_ocr_phrases(&ocr_res, query, exact, off_x, off_y)?;
            Ok(FindTextResult {
                matches,
                coord_space: coord_space.to_string(),
                timed_out: false,
            })
        }
        TargetHandle::Hwnd(hwnd) => {
            let mapped_region = if let Some(vid) = view {
                Some(views.view_rect_to_physical(vid, Some(hwnd), region)?)
            } else {
                region
            };
            let wait_end = if wait_timeout_ms > 0 {
                (Instant::now() + Duration::from_millis(wait_timeout_ms)).min(deadline)
            } else {
                Instant::now()
            };
            let poll_interval = poll_ms.clamp(40, 500);

            loop {
                sleep_bounded_checking_esc(
                    Duration::ZERO,
                    deadline,
                    timeout_ms,
                    cancel,
                    esc_guard.esc_seq_at_start,
                )?;
                let cap = capture::win_capture_with_options(
                    images,
                    hwnd,
                    None,
                    false,
                    "auto",
                    allow_screen_fallback,
                    deadline,
                    cancel,
                )?;
                let img = images.get(&cap.img_id)?;
                let eff_region = if view.is_some() {
                    mapped_region.map(|r| clamp_rect_to_bounds(r, img.width, img.height))
                } else {
                    mapped_region
                };
                let ocr_res = ocr::img_ocr_with_cancel(
                    img,
                    eff_region,
                    lang,
                    deadline,
                    cancel,
                    Some(&stop_check),
                )?;
                let matches = ocr::match_ocr_phrases(
                    &ocr_res,
                    query,
                    exact,
                    img.window_offset_x,
                    img.window_offset_y,
                )?;
                if !matches.is_empty() {
                    return Ok(FindTextResult {
                        matches,
                        coord_space: "window_physical".to_string(),
                        timed_out: false,
                    });
                }
                if wait_timeout_ms == 0 {
                    return Ok(FindTextResult {
                        matches: Vec::new(),
                        coord_space: "window_physical".to_string(),
                        timed_out: false,
                    });
                }
                let now = Instant::now();
                if now >= wait_end {
                    return Ok(FindTextResult {
                        matches: Vec::new(),
                        coord_space: "window_physical".to_string(),
                        timed_out: true,
                    });
                }
                let slice = Duration::from_millis(poll_interval)
                    .min(wait_end.saturating_duration_since(now));
                sleep_bounded_checking_esc(
                    slice,
                    deadline,
                    timeout_ms,
                    cancel,
                    esc_guard.esc_seq_at_start,
                )?;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn find_text_on_screen(
    anchor_hwnd: Option<isize>,
    query: &str,
    region: Option<Rect>,
    lang: Option<&str>,
    exact: bool,
    wait_timeout_ms: u64,
    poll_ms: u64,
    view: Option<&str>,
    allow_screen_fallback: bool,
    deadline: Instant,
    timeout_ms: u64,
    cancel: &CancelToken,
    esc_guard: &EscGuard,
    images: &mut ImageRegistry,
    views: &ViewRegistry,
) -> AppResult<FindTextResult> {
    if query.trim().is_empty() {
        return Err(AppError::invalid_arg("find_text query cannot be empty"));
    }
    let stop_check = || esc_guard.esc_fired_this_exec();
    let (mapped_region, anchor_point) = if let Some(vid) = view {
        let pv = views.get(vid)?;
        if pv.scope != ActionScope::Screen {
            return Err(AppError::guardrail(
                "view_hwnd_mismatch",
                format!(
                    "Preview view '{vid}' has scope='window' and cannot be used with click_text(scope='screen')"
                ),
            ));
        }
        let pt = [
            pv.base_screen_x.saturating_add(1),
            pv.base_screen_y.saturating_add(1),
        ];
        (
            Some(views.view_rect_to_physical(vid, Some(0), region)?),
            Some(pt),
        )
    } else {
        (region, None)
    };
    let wait_end = if wait_timeout_ms > 0 {
        (Instant::now() + Duration::from_millis(wait_timeout_ms)).min(deadline)
    } else {
        Instant::now()
    };
    let poll_interval = poll_ms.clamp(40, 500);

    loop {
        sleep_bounded_checking_esc(
            Duration::ZERO,
            deadline,
            timeout_ms,
            cancel,
            esc_guard.esc_seq_at_start,
        )?;
        let cap = capture::screen_capture_with_options(
            images,
            anchor_hwnd,
            anchor_point,
            None,
            "auto",
            allow_screen_fallback,
            deadline,
            cancel,
        )?;
        let img = images.get(&cap.img_id)?;
        let eff_region = if view.is_some() {
            mapped_region.map(|r| clamp_rect_to_bounds(r, img.width, img.height))
        } else {
            mapped_region
        };
        let ocr_res =
            ocr::img_ocr_with_cancel(img, eff_region, lang, deadline, cancel, Some(&stop_check))?;
        let matches = ocr::match_ocr_phrases(
            &ocr_res,
            query,
            exact,
            img.origin_screen_x,
            img.origin_screen_y,
        )?;
        if !matches.is_empty() {
            return Ok(FindTextResult {
                matches,
                coord_space: "screen_physical".to_string(),
                timed_out: false,
            });
        }
        if wait_timeout_ms == 0 {
            return Ok(FindTextResult {
                matches: Vec::new(),
                coord_space: "screen_physical".to_string(),
                timed_out: false,
            });
        }
        let now = Instant::now();
        if now >= wait_end {
            return Ok(FindTextResult {
                matches: Vec::new(),
                coord_space: "screen_physical".to_string(),
                timed_out: true,
            });
        }
        let slice =
            Duration::from_millis(poll_interval).min(wait_end.saturating_duration_since(now));
        sleep_bounded_checking_esc(
            slice,
            deadline,
            timeout_ms,
            cancel,
            esc_guard.esc_seq_at_start,
        )?;
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch(
    func: HostFunction,
    mut ext: ArgExtractor<'_>,
    deadline: Instant,
    timeout_ms: u64,
    cancel: &CancelToken,
    esc_guard: &EscGuard,
    storage_ctx: &StorageHostContext<'_>,
    exec_state: &mut ExecutionState,
    turn_lease: &mut TurnInputLease,
    images: &mut ImageRegistry,
    views: &mut ViewRegistry,
) -> AppResult<Value> {
    match func {
        HostFunction::Snap => {
            let hwnd_opt = ext.opt_hwnd("hwnd")?.filter(|&h| h != 0);
            let region = ext.opt_rect("region")?;
            let max_dim = ext.default_u32("max_dim")?;
            let path = ext.opt_str("path")?;
            let overwrite = ext.default_bool("overwrite")?;
            let view = ext.opt_view_id("view")?;
            let grid = ext.default_grid("grid")?;
            let ruler = ext.default_bool("ruler")?;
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

            match effective_scope {
                ActionScope::Window => {
                    let Some(hwnd) = hwnd_opt else {
                        return Err(AppError::invalid_arg(
                            "snap() with scope='window' requires 'hwnd' (pass scope='screen' to capture the full screen)",
                        ));
                    };
                    let mapped_region = if let Some(ref vid) = view {
                        Some(views.view_rect_to_physical(vid, Some(hwnd), region)?)
                    } else {
                        region
                    };
                    let cap = capture::win_capture_with_options(
                        images,
                        hwnd,
                        None,
                        false,
                        "auto",
                        storage_ctx.allow_screen_fallback,
                        deadline,
                        cancel,
                    )?;
                    let effective_region = if view.is_some() {
                        mapped_region.map(|r| clamp_rect_to_bounds(r, cap.width, cap.height))
                    } else {
                        mapped_region
                    };
                    let mut preview = image_store::img_for_ai_with_overlay(
                        images,
                        views,
                        &cap.img_id,
                        effective_region,
                        max_dim,
                        path.as_deref(),
                        None,
                        overwrite,
                        Some(storage_ctx.previews_dir),
                        Some(storage_ctx.allowed_roots),
                        grid,
                        ruler,
                    )?;
                    let popups = win32_window::list_popups_for_window(hwnd);
                    if !popups.is_empty() {
                        preview.popups = popups.clone();
                        views.attach_last_pending_popups(popups);
                    }
                    serialize_preview_for_python(&preview)
                }
                ActionScope::Screen => {
                    let (mapped_region, anchor_point) = if let Some(ref vid) = view {
                        let pv = views.get(vid)?;
                        if pv.scope != ActionScope::Screen {
                            return Err(AppError::guardrail(
                                "view_hwnd_mismatch",
                                format!(
                                    "Preview view '{vid}' has scope='window' and cannot be used with snap(scope='screen')"
                                ),
                            ));
                        }
                        let pt = [
                            pv.base_screen_x.saturating_add(1),
                            pv.base_screen_y.saturating_add(1),
                        ];
                        (
                            Some(views.view_rect_to_physical(vid, Some(0), region)?),
                            Some(pt),
                        )
                    } else {
                        (region, None)
                    };
                    let cap = capture::screen_capture_with_options(
                        images,
                        hwnd_opt,
                        anchor_point,
                        None,
                        "auto",
                        storage_ctx.allow_screen_fallback,
                        deadline,
                        cancel,
                    )?;
                    let effective_region = if view.is_some() {
                        mapped_region.map(|r| clamp_rect_to_bounds(r, cap.width, cap.height))
                    } else {
                        mapped_region
                    };
                    let preview = image_store::img_for_ai_with_overlay(
                        images,
                        views,
                        &cap.img_id,
                        effective_region,
                        max_dim,
                        path.as_deref(),
                        None,
                        overwrite,
                        Some(storage_ctx.previews_dir),
                        Some(storage_ctx.allowed_roots),
                        grid,
                        ruler,
                    )?;
                    serialize_preview_for_python(&preview)
                }
            }
        }
        HostFunction::WinCapture => {
            let hwnd_opt = ext.opt_hwnd("hwnd")?.filter(|&h| h != 0);
            let region = ext.opt_rect("region")?;
            let client_only = ext.default_bool("client_only")?;
            let method = ext.default_str("method")?;
            let scope_raw = ext.default_str("scope")?;
            ext.finish()?;
            let scope = ActionScope::parse(&scope_raw)?;
            let cap = match scope {
                ActionScope::Window => {
                    let Some(hwnd) = hwnd_opt else {
                        return Err(AppError::invalid_arg(
                            "win_capture() with scope='window' requires 'hwnd' (pass scope='screen' to capture the full screen)",
                        ));
                    };
                    capture::win_capture_with_options(
                        images,
                        hwnd,
                        region,
                        client_only,
                        &method,
                        storage_ctx.allow_screen_fallback,
                        deadline,
                        cancel,
                    )?
                }
                ActionScope::Screen => {
                    if client_only {
                        return Err(AppError::invalid_arg(
                            "win_capture(client_only=True) is only supported with scope='window'",
                        ));
                    }
                    capture::screen_capture_with_options(
                        images,
                        hwnd_opt,
                        None,
                        region,
                        &method,
                        storage_ctx.allow_screen_fallback,
                        deadline,
                        cancel,
                    )?
                }
            };
            serialize_to_json(&cap)
        }
        HostFunction::ImgSave => {
            let img_id = ext.req_img_id("img_id")?;
            let path = ext.opt_str("path")?;
            let region = ext.opt_rect("region")?;
            let overwrite = ext.default_bool("overwrite")?;
            ext.finish()?;
            let (out_path, width, height, bytes) = image_store::img_save_region_with_options(
                images,
                &img_id,
                path.as_deref(),
                region,
                overwrite,
                Some(storage_ctx.saved_dir),
                Some(storage_ctx.allowed_roots),
            )?;
            Ok(json!({
                "path": out_path,
                "width": width,
                "height": height,
                "bytes": bytes,
            }))
        }
        HostFunction::ImgForAi => {
            let img_id = ext.req_img_id("img_id")?;
            let region = ext.opt_rect("region")?;
            let max_dim = ext.default_u32("max_dim")?;
            let path = ext.opt_str("path")?;
            let summary = ext.opt_str("summary")?;
            let overwrite = ext.default_bool("overwrite")?;
            let view = ext.opt_view_id("view")?;
            let grid = ext.default_grid("grid")?;
            let ruler = ext.default_bool("ruler")?;
            ext.finish()?;
            let effective_region = if let Some(ref vid) = view {
                let img = images.get(&img_id)?;
                let phys = views.view_rect_to_physical(vid, Some(img.hwnd), region)?;
                let rel_x = phys.x.saturating_sub(img.window_offset_x);
                let rel_y = phys.y.saturating_sub(img.window_offset_y);
                if rel_x < 0 || rel_y < 0 {
                    return Err(AppError::invalid_arg(format!(
                        "Mapped preview region [{}, {}, {}, {}] lies outside captured image '{img_id}' offset ({}, {})",
                        phys.x, phys.y, phys.w, phys.h, img.window_offset_x, img.window_offset_y
                    )));
                }
                Some(clamp_rect_to_bounds(
                    Rect::new(rel_x, rel_y, phys.w, phys.h),
                    img.width,
                    img.height,
                ))
            } else {
                region
            };
            let preview = image_store::img_for_ai_with_overlay(
                images,
                views,
                &img_id,
                effective_region,
                max_dim,
                path.as_deref(),
                summary.as_deref(),
                overwrite,
                Some(storage_ctx.previews_dir),
                Some(storage_ctx.allowed_roots),
                grid,
                ruler,
            )?;
            serialize_preview_for_python(&preview)
        }
        HostFunction::ImgPixel => {
            let img_id = ext.req_img_id("img_id")?;
            let x = ext.req_u32_rounded("x")?;
            let y = ext.req_u32_rounded("y")?;
            ext.finish()?;
            let img = images.get(&img_id)?;
            let [r, g, b, a] = vision::img_pixel(img, x, y)?;
            Ok(json!([r, g, b, a]))
        }
        HostFunction::ImgDiff => {
            let img_a_id = ext.req_img_id("img_a")?;
            let img_b_id = ext.req_img_id("img_b")?;
            let region = ext.opt_rect("region")?;
            let threshold = ext.default_u8("threshold")?;
            ext.finish()?;
            let img_a = images.get(&img_a_id)?;
            let img_b = images.get(&img_b_id)?;
            let diff: DiffResult = vision::img_diff(img_a, img_b, region, threshold)?;
            serialize_to_json(&diff)
        }
        HostFunction::ImgFindColor => {
            let img_id = ext.req_img_id("img_id")?;
            let rgb = ext.req_rgb("rgb")?;
            let tolerance = ext.default_u8("tolerance")?;
            let region = ext.opt_rect("region")?;
            let min_pixels = ext.default_usize("min_pixels")?;
            let max_clusters = ext.default_usize("max_clusters")?;
            let merge_distance = ext.default_u32("merge_distance")?;
            ext.finish()?;
            let img = images.get(&img_id)?;
            let res = vision::img_find_color_merged(
                img,
                rgb,
                tolerance,
                region,
                min_pixels,
                max_clusters,
                merge_distance,
            )?;
            serialize_to_json(&res)
        }
        HostFunction::ImgOcr => {
            let img_id = ext.req_img_id("img_id")?;
            let region = ext.opt_rect("region")?;
            let lang = ext.opt_str("lang")?;
            ext.finish()?;
            let img = images.get(&img_id)?;
            let stop_check = || esc_guard.esc_fired_this_exec();
            let res = ocr::img_ocr_with_cancel(
                img,
                region,
                lang.as_deref(),
                deadline,
                cancel,
                Some(&stop_check),
            )?;
            serialize_to_json(&res)
        }
        HostFunction::FindText => {
            let target = ext.req_target("target")?;
            let text = ext.req_str("text")?;
            let region = ext.opt_rect("region")?;
            let lang = ext.opt_str("lang")?;
            let exact = ext.default_bool("exact")?;
            let wait_timeout_ms = ext.default_u64("timeout_ms")?;
            let poll_ms = ext.default_u64("poll_ms")?;
            let view = ext.opt_view_id("view")?;
            ext.finish()?;
            if wait_timeout_ms > 500 {
                turn_lease.release_focus_before_long_wait(&mut exec_state.cleanup_errors);
            }
            let res = find_text_on_target(
                target,
                &text,
                region,
                lang.as_deref(),
                exact,
                wait_timeout_ms,
                poll_ms,
                view.as_deref(),
                storage_ctx.allow_screen_fallback,
                deadline,
                timeout_ms,
                cancel,
                esc_guard,
                images,
                views,
            )?;
            serialize_to_json(&res)
        }
        HostFunction::WaitForChange => {
            let hwnd = ext.req_hwnd("hwnd")?;
            let base_img_id = ext.opt_img_id("base_img_id")?;
            let region = ext.opt_rect("region")?;
            let threshold = ext.default_u8("threshold")?;
            let min_pixels = ext.default_u64("min_pixels")?;
            let wait_timeout_ms = ext.default_u64("timeout_ms")?;
            let poll_ms = ext.default_u64("poll_ms")?.clamp(25, 500);
            let stable_ms = ext.default_u64("stable_ms")?;
            ext.finish()?;

            if wait_timeout_ms > 500 {
                turn_lease.release_focus_before_long_wait(&mut exec_state.cleanup_errors);
            }

            let captured_initial = base_img_id.is_none();
            let (base_rgba, base_w, base_h) = if let Some(ref bid) = base_img_id {
                let base = images.get(bid)?;
                (base.rgba.clone(), base.width, base.height)
            } else {
                let params = capture::capture_window_params(
                    hwnd,
                    None,
                    false,
                    "auto",
                    storage_ctx.allow_screen_fallback,
                    deadline,
                    cancel,
                )?;
                (params.rgba, params.width, params.height)
            };

            let _ = resolve_region(base_w, base_h, region)?;
            let start = Instant::now();
            let wait_end = (start + Duration::from_millis(wait_timeout_ms)).min(deadline);

            if captured_initial {
                let first_slice = Duration::from_millis(poll_ms)
                    .min(wait_end.saturating_duration_since(Instant::now()));
                if !first_slice.is_zero() {
                    sleep_bounded_checking_esc(
                        first_slice,
                        deadline,
                        timeout_ms,
                        cancel,
                        esc_guard.esc_seq_at_start,
                    )?;
                }
            }

            let mut change_detected = min_pixels == 0;
            let mut stable_since: Option<Instant> = None;
            let mut prev_rgba = base_rgba.clone();
            let mut prev_w = base_w;
            let mut prev_h = base_h;

            loop {
                sleep_bounded_checking_esc(
                    Duration::ZERO,
                    deadline,
                    timeout_ms,
                    cancel,
                    esc_guard.esc_seq_at_start,
                )?;
                let curr = capture::capture_window_params(
                    hwnd,
                    None,
                    false,
                    "auto",
                    storage_ctx.allow_screen_fallback,
                    deadline,
                    cancel,
                )?;
                let diff = if curr.width == base_w && curr.height == base_h {
                    vision::diff_rgba_buffers(
                        &base_rgba, &curr.rgba, base_w, base_h, region, threshold,
                    )?
                } else {
                    let total = (curr.width as u64) * (curr.height as u64);
                    DiffResult {
                        changed_ratio: 1.0,
                        changed_pixels: total,
                        total_pixels: total,
                        mean_delta: 255.0,
                        bbox: Some([0, 0, curr.width, curr.height]),
                    }
                };
                if min_pixels > 0 && diff.changed_pixels >= min_pixels {
                    change_detected = true;
                }

                let now = Instant::now();
                let mut stable_reached = stable_ms == 0;
                if change_detected && stable_ms > 0 {
                    let step_changed = if curr.width == prev_w && curr.height == prev_h {
                        vision::diff_rgba_buffers(
                            &prev_rgba, &curr.rgba, prev_w, prev_h, region, threshold,
                        )?
                        .changed_pixels
                    } else {
                        (curr.width as u64) * (curr.height as u64)
                    };
                    let step_is_stable = if min_pixels == 0 {
                        step_changed == 0
                    } else {
                        step_changed < min_pixels
                    };
                    if step_is_stable {
                        let since = *stable_since.get_or_insert(now);
                        if now.duration_since(since) >= Duration::from_millis(stable_ms) {
                            stable_reached = true;
                        }
                    } else {
                        stable_since = None;
                    }
                }

                let done = (change_detected && stable_reached) || now >= wait_end;
                if done {
                    let summary = images.insert(curr)?;
                    let mut out = json!({
                        "changed": change_detected,
                        "img_id": summary.img_id,
                        "elapsed_ms": start.elapsed().as_millis() as u64,
                        "diff": diff,
                    });
                    if stable_ms > 0 {
                        out["stable"] = json!(stable_reached);
                    }
                    return Ok(out);
                }

                prev_rgba = curr.rgba;
                prev_w = curr.width;
                prev_h = curr.height;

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
        _ => unreachable!("non-capture/vision function routed to capture_vision::dispatch"),
    }
}

fn clamp_rect_to_bounds(r: Rect, max_w: u32, max_h: u32) -> Rect {
    let mw = max_w.max(1) as i32;
    let mh = max_h.max(1) as i32;
    let x1 = r.x.clamp(0, mw - 1);
    let y1 = r.y.clamp(0, mh - 1);
    let x2 = r.right().clamp(x1 + 1, mw);
    let y2 = r.bottom().clamp(y1 + 1, mh);
    Rect::new(x1, y1, (x2 - x1) as u32, (y2 - y1) as u32)
}
