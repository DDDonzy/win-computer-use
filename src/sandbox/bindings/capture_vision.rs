use crate::error::{AppError, AppResult};
use crate::platform::capture;
use crate::sandbox::args::ArgExtractor;
use crate::sandbox::bindings::{EscGuard, StorageHostContext, system::sleep_bounded_checking_esc};
use crate::sandbox::bridge::serialize_to_json;
use crate::sandbox::registry::HostFunction;
use crate::types::{CancelToken, DiffResult, Rect};
use crate::vision::{
    self, ocr,
    ops::resolve_region,
    store::{self as image_store, ImageRegistry, ViewRegistry},
};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch(
    func: HostFunction,
    mut ext: ArgExtractor<'_>,
    deadline: Instant,
    timeout_ms: u64,
    cancel: &CancelToken,
    esc_guard: &EscGuard,
    storage_ctx: &StorageHostContext<'_>,
    images: &mut ImageRegistry,
    views: &mut ViewRegistry,
) -> AppResult<Value> {
    match func {
        HostFunction::Snap => {
            let hwnd = ext.req_hwnd("hwnd")?;
            let region = ext.opt_rect("region")?;
            let max_dim = ext.default_u32("max_dim")?;
            let path = ext.opt_str("path")?;
            let overwrite = ext.default_bool("overwrite")?;
            let view = ext.opt_view_id("view")?;
            ext.finish()?;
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
            let preview = image_store::img_for_ai_with_options(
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
            )?;
            serialize_to_json(&preview)
        }
        HostFunction::WinCapture => {
            let hwnd = ext.req_hwnd("hwnd")?;
            let region = ext.opt_rect("region")?;
            let client_only = ext.default_bool("client_only")?;
            let method = ext.default_str("method")?;
            ext.finish()?;
            let cap = capture::win_capture_with_options(
                images,
                hwnd,
                region,
                client_only,
                &method,
                storage_ctx.allow_screen_fallback,
                deadline,
                cancel,
            )?;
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
            let preview = image_store::img_for_ai_with_options(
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
            )?;
            serialize_to_json(&preview)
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
        HostFunction::WaitForChange => {
            let hwnd = ext.req_hwnd("hwnd")?;
            let base_img_id = ext.opt_img_id("base_img_id")?;
            let region = ext.opt_rect("region")?;
            let threshold = ext.default_u8("threshold")?;
            let min_pixels = ext.default_u64("min_pixels")?;
            let wait_timeout_ms = ext.default_u64("timeout_ms")?;
            let poll_ms = ext.default_u64("poll_ms")?.clamp(25, 500);
            ext.finish()?;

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
                let changed = diff.changed_pixels >= min_pixels;
                let now = Instant::now();
                if changed || now >= wait_end {
                    let summary = images.insert(curr)?;
                    return Ok(json!({
                        "changed": changed,
                        "img_id": summary.img_id,
                        "elapsed_ms": start.elapsed().as_millis() as u64,
                        "diff": diff,
                    }));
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
