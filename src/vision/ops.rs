use crate::error::{AppError, AppResult};
use crate::types::{BoundsResult, ColorCluster, ColorSearchResult, DiffResult, Rect};
use crate::vision::image::StoredImage;
use std::collections::VecDeque;

/// Validates and resolves an optional `Rect` against image dimensions `(img_w, img_h)`.
pub(crate) fn resolve_region(
    img_w: u32,
    img_h: u32,
    region: Option<Rect>,
) -> AppResult<(u32, u32, u32, u32)> {
    if img_w == 0 || img_h == 0 {
        return Err(AppError::invalid_arg("Image has zero width or height"));
    }
    match region {
        None => Ok((0, 0, img_w, img_h)),
        Some(r) => {
            if r.x < 0 || r.y < 0 {
                return Err(AppError::invalid_arg(format!(
                    "Region origin ({}, {}) must be non-negative",
                    r.x, r.y
                )));
            }
            if r.w == 0 || r.h == 0 {
                return Err(AppError::invalid_arg(format!(
                    "Region size ({}x{}) must be positive",
                    r.w, r.h
                )));
            }
            let x = r.x as u32;
            let y = r.y as u32;
            if (x as u64) + (r.w as u64) > img_w as u64 || (y as u64) + (r.h as u64) > img_h as u64
            {
                return Err(AppError::invalid_arg(format!(
                    "Region [{}, {}, {}, {}] exceeds image bounds {}x{} (region uses [x, y, w, h], not [x1, y1, x2, y2])",
                    r.x, r.y, r.w, r.h, img_w, img_h
                )));
            }
            Ok((x, y, r.w, r.h))
        }
    }
}

/// Crops a top-down RGBA8 buffer to `[x, y, w, h]`.
pub(crate) fn crop_rgba_slice(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
) -> AppResult<Vec<u8>> {
    let expected = (src_w as usize)
        .checked_mul(src_h as usize)
        .and_then(|p| p.checked_mul(4))
        .ok_or_else(|| AppError::invalid_arg("Image dimensions overflow"))?;
    if src.len() < expected {
        return Err(AppError::internal(format!(
            "RGBA buffer truncated: expected {expected} bytes, got {}",
            src.len()
        )));
    }
    if w == 0 || h == 0 {
        return Err(AppError::invalid_arg(
            "Crop width and height must be positive",
        ));
    }
    if (x as u64) + (w as u64) > src_w as u64 || (y as u64) + (h as u64) > src_h as u64 {
        return Err(AppError::invalid_arg(format!(
            "Crop [{x}, {y}, {w}, {h}] exceeds image bounds {src_w}x{src_h} (region uses [x, y, w, h], not [x1, y1, x2, y2])"
        )));
    }

    let mut out = Vec::with_capacity((w as usize) * (h as usize) * 4);
    let src_stride = (src_w as usize) * 4;
    let row_bytes = (w as usize) * 4;
    let x_byte = (x as usize) * 4;
    for row in y..(y + h) {
        let start = (row as usize) * src_stride + x_byte;
        out.extend_from_slice(&src[start..start + row_bytes]);
    }
    Ok(out)
}

/// Returns `[width, height]` of a stored image.
pub fn img_size(img: &StoredImage) -> [u32; 2] {
    [img.width, img.height]
}

/// Bounds-checked O(1) pixel lookup returning `[r, g, b, a]`.
pub fn img_pixel(img: &StoredImage, x: u32, y: u32) -> AppResult<[u8; 4]> {
    if x >= img.width || y >= img.height {
        return Err(AppError::invalid_arg(format!(
            "Pixel ({x}, {y}) out of bounds for {}x{} image '{}'",
            img.width, img.height, img.id
        )));
    }
    let idx = ((y as usize) * (img.width as usize) + (x as usize)) * 4;
    if idx + 4 > img.rgba.len() {
        return Err(AppError::internal(
            "Image RGBA buffer is smaller than dimensions",
        ));
    }
    Ok([
        img.rgba[idx],
        img.rgba[idx + 1],
        img.rgba[idx + 2],
        img.rgba[idx + 3],
    ])
}

/// Computes per-pixel max RGB channel difference between two raw equal-sized RGBA8 buffers.
pub fn diff_rgba_buffers(
    rgba_a: &[u8],
    rgba_b: &[u8],
    width: u32,
    height: u32,
    region: Option<Rect>,
    threshold: u8,
) -> AppResult<DiffResult> {
    let expected_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|p| p.checked_mul(4))
        .ok_or_else(|| AppError::invalid_arg("Image dimensions overflow"))?;
    if rgba_a.len() < expected_len || rgba_b.len() < expected_len {
        return Err(AppError::internal("Image RGBA buffer truncated"));
    }

    let (rx, ry, rw, rh) = resolve_region(width, height, region)?;
    let w = width as usize;

    let mut changed_pixels: u64 = 0;
    let mut sum_delta: u64 = 0;
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;

    for y in ry..(ry + rh) {
        let row_base = (y as usize) * w;
        for x in rx..(rx + rw) {
            let idx = (row_base + (x as usize)) * 4;
            let dr = rgba_a[idx].abs_diff(rgba_b[idx]);
            let dg = rgba_a[idx + 1].abs_diff(rgba_b[idx + 1]);
            let db = rgba_a[idx + 2].abs_diff(rgba_b[idx + 2]);
            let delta = dr.max(dg).max(db);
            sum_delta += delta as u64;
            if delta > threshold {
                changed_pixels += 1;
                if x < min_x {
                    min_x = x;
                }
                if x > max_x {
                    max_x = x;
                }
                if y < min_y {
                    min_y = y;
                }
                if y > max_y {
                    max_y = y;
                }
            }
        }
    }

    let total_pixels = (rw as u64) * (rh as u64);
    let changed_ratio = if total_pixels > 0 {
        changed_pixels as f64 / total_pixels as f64
    } else {
        0.0
    };
    let mean_delta = if total_pixels > 0 {
        sum_delta as f64 / total_pixels as f64
    } else {
        0.0
    };
    let bbox = if changed_pixels > 0 {
        Some([min_x, min_y, max_x - min_x + 1, max_y - min_y + 1])
    } else {
        None
    };

    Ok(DiffResult {
        changed_ratio,
        changed_pixels,
        total_pixels,
        mean_delta,
        bbox,
    })
}

/// Computes per-pixel max RGB channel difference between two identically sized images.
pub fn img_diff(
    img_a: &StoredImage,
    img_b: &StoredImage,
    region: Option<Rect>,
    threshold: u8,
) -> AppResult<DiffResult> {
    if img_a.width != img_b.width || img_a.height != img_b.height {
        return Err(AppError::invalid_arg(format!(
            "Image dimension mismatch: {}x{} vs {}x{}",
            img_a.width, img_a.height, img_b.width, img_b.height
        )));
    }
    diff_rgba_buffers(
        &img_a.rgba,
        &img_b.rgba,
        img_a.width,
        img_a.height,
        region,
        threshold,
    )
}

#[inline]
fn rgb_matches(pixel: &[u8], target: [u8; 3], tolerance: u8) -> bool {
    pixel[0].abs_diff(target[0]) <= tolerance
        && pixel[1].abs_diff(target[1]) <= tolerance
        && pixel[2].abs_diff(target[2]) <= tolerance
}

struct RawCluster {
    count: u64,
    sum_x: u64,
    sum_y: u64,
    min_x: u32,
    min_y: u32,
    max_x: u32,
    max_y: u32,
}

impl RawCluster {
    #[inline]
    fn bbox_gap_within(&self, other: &Self, max_gap: u32) -> bool {
        let dx = if self.max_x < other.min_x {
            other.min_x - self.max_x - 1
        } else if other.max_x < self.min_x {
            self.min_x - other.max_x - 1
        } else {
            0
        };
        if dx > max_gap {
            return false;
        }
        let dy = if self.max_y < other.min_y {
            other.min_y - self.max_y - 1
        } else if other.max_y < self.min_y {
            self.min_y - other.max_y - 1
        } else {
            0
        };
        dy <= max_gap
    }

    fn merge_from(&mut self, other: &Self) {
        self.count += other.count;
        self.sum_x += other.sum_x;
        self.sum_y += other.sum_y;
        self.min_x = self.min_x.min(other.min_x);
        self.min_y = self.min_y.min(other.min_y);
        self.max_x = self.max_x.max(other.max_x);
        self.max_y = self.max_y.max(other.max_y);
    }

    fn into_color_cluster(self) -> ColorCluster {
        ColorCluster {
            count: self.count,
            centroid: [
                self.sum_x as f64 / self.count as f64,
                self.sum_y as f64 / self.count as f64,
            ],
            bbox: [
                self.min_x,
                self.min_y,
                self.max_x - self.min_x + 1,
                self.max_y - self.min_y + 1,
            ],
        }
    }
}

fn merge_nearby_clusters(mut raw: Vec<RawCluster>, merge_distance: u32) -> Vec<RawCluster> {
    if merge_distance == 0 || raw.len() <= 1 {
        return raw;
    }
    loop {
        let n = raw.len();
        let mut parent: Vec<usize> = (0..n).collect();
        fn find(parent: &mut [usize], mut i: usize) -> usize {
            while parent[i] != i {
                parent[i] = parent[parent[i]];
                i = parent[i];
            }
            i
        }
        let mut merged_any = false;
        for i in 0..n {
            for j in (i + 1)..n {
                if raw[i].bbox_gap_within(&raw[j], merge_distance) {
                    let ri = find(&mut parent, i);
                    let rj = find(&mut parent, j);
                    if ri != rj {
                        parent[rj] = ri;
                        merged_any = true;
                    }
                }
            }
        }
        if !merged_any {
            return raw;
        }
        let mut groups: std::collections::HashMap<usize, RawCluster> =
            std::collections::HashMap::new();
        for (idx, c) in raw.into_iter().enumerate() {
            let root = find(&mut parent, idx);
            groups
                .entry(root)
                .and_modify(|acc| acc.merge_from(&c))
                .or_insert(c);
        }
        raw = groups.into_values().collect();
    }
}

/// Finds pixels matching `rgb` within `tolerance` and groups them into 4-connected clusters
/// sorted descending by pixel count.
pub fn img_find_color(
    img: &StoredImage,
    rgb: [u8; 3],
    tolerance: u8,
    region: Option<Rect>,
    min_pixels: usize,
    max_clusters: usize,
) -> AppResult<ColorSearchResult> {
    img_find_color_merged(img, rgb, tolerance, region, min_pixels, max_clusters, 0)
}

/// Finds pixels matching `rgb` within `tolerance`, optionally merging nearby clusters whose
/// bounding boxes are within `merge_distance` pixels before applying `min_pixels`.
pub fn img_find_color_merged(
    img: &StoredImage,
    rgb: [u8; 3],
    tolerance: u8,
    region: Option<Rect>,
    min_pixels: usize,
    max_clusters: usize,
    merge_distance: u32,
) -> AppResult<ColorSearchResult> {
    let expected_len = (img.width as usize)
        .checked_mul(img.height as usize)
        .and_then(|p| p.checked_mul(4))
        .ok_or_else(|| AppError::invalid_arg("Image dimensions overflow"))?;
    if img.rgba.len() < expected_len {
        return Err(AppError::internal("Image RGBA buffer truncated"));
    }

    let (rx, ry, rw, rh) = resolve_region(img.width, img.height, region)?;
    let w = img.width as usize;
    let rw_us = rw as usize;
    let rh_us = rh as usize;

    let mut mask = vec![0u8; rw_us * rh_us];
    let mut count: u64 = 0;
    let mut sum_x: u64 = 0;
    let mut sum_y: u64 = 0;
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;

    for ly in 0..rh_us {
        let y = ry + (ly as u32);
        let row_base = (y as usize) * w;
        let mask_row = ly * rw_us;
        for lx in 0..rw_us {
            let x = rx + (lx as u32);
            let idx = (row_base + (x as usize)) * 4;
            if rgb_matches(&img.rgba[idx..idx + 3], rgb, tolerance) {
                mask[mask_row + lx] = 1;
                count += 1;
                sum_x += x as u64;
                sum_y += y as u64;
                if x < min_x {
                    min_x = x;
                }
                if x > max_x {
                    max_x = x;
                }
                if y < min_y {
                    min_y = y;
                }
                if y > max_y {
                    max_y = y;
                }
            }
        }
    }

    if count == 0 {
        return Ok(ColorSearchResult {
            count: 0,
            centroid: None,
            bbox: None,
            clusters: Vec::new(),
        });
    }

    let centroid = Some([sum_x as f64 / count as f64, sum_y as f64 / count as f64]);
    let bbox = Some([min_x, min_y, max_x - min_x + 1, max_y - min_y + 1]);

    let min_px = min_pixels.max(1) as u64;
    let mut raw_clusters = Vec::new();
    let mut queue: VecDeque<(usize, usize)> = VecDeque::new();

    for sy in 0..rh_us {
        for sx in 0..rw_us {
            let start_idx = sy * rw_us + sx;
            if mask[start_idx] != 1 {
                continue;
            }
            mask[start_idx] = 2;
            queue.push_back((sx, sy));

            let mut c_count: usize = 0;
            let mut c_sum_x: u64 = 0;
            let mut c_sum_y: u64 = 0;
            let mut c_min_x = u32::MAX;
            let mut c_min_y = u32::MAX;
            let mut c_max_x = 0u32;
            let mut c_max_y = 0u32;

            while let Some((lx, ly)) = queue.pop_front() {
                let gx = rx + (lx as u32);
                let gy = ry + (ly as u32);
                c_count += 1;
                c_sum_x += gx as u64;
                c_sum_y += gy as u64;
                if gx < c_min_x {
                    c_min_x = gx;
                }
                if gx > c_max_x {
                    c_max_x = gx;
                }
                if gy < c_min_y {
                    c_min_y = gy;
                }
                if gy > c_max_y {
                    c_max_y = gy;
                }

                if lx > 0 {
                    let ni = ly * rw_us + (lx - 1);
                    if mask[ni] == 1 {
                        mask[ni] = 2;
                        queue.push_back((lx - 1, ly));
                    }
                }
                if lx + 1 < rw_us {
                    let ni = ly * rw_us + (lx + 1);
                    if mask[ni] == 1 {
                        mask[ni] = 2;
                        queue.push_back((lx + 1, ly));
                    }
                }
                if ly > 0 {
                    let ni = (ly - 1) * rw_us + lx;
                    if mask[ni] == 1 {
                        mask[ni] = 2;
                        queue.push_back((lx, ly - 1));
                    }
                }
                if ly + 1 < rh_us {
                    let ni = (ly + 1) * rw_us + lx;
                    if mask[ni] == 1 {
                        mask[ni] = 2;
                        queue.push_back((lx, ly + 1));
                    }
                }
            }

            if merge_distance > 0 || (c_count as u64) >= min_px {
                raw_clusters.push(RawCluster {
                    count: c_count as u64,
                    sum_x: c_sum_x,
                    sum_y: c_sum_y,
                    min_x: c_min_x,
                    min_y: c_min_y,
                    max_x: c_max_x,
                    max_y: c_max_y,
                });
            }
        }
    }

    let merged = merge_nearby_clusters(raw_clusters, merge_distance);
    let mut clusters: Vec<ColorCluster> = merged
        .into_iter()
        .filter(|c| c.count >= min_px)
        .map(RawCluster::into_color_cluster)
        .collect();

    clusters.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.bbox[1].cmp(&b.bbox[1]))
            .then_with(|| a.bbox[0].cmp(&b.bbox[0]))
    });
    if max_clusters < clusters.len() {
        clusters.truncate(max_clusters);
    }

    Ok(ColorSearchResult {
        count,
        centroid,
        bbox,
        clusters,
    })
}

#[derive(Clone, Copy)]
enum BoundsMode {
    Uniform,
    BorderColor,
}

#[inline]
fn is_stop_pixel(
    img: &StoredImage,
    x: u32,
    y: u32,
    mode: BoundsMode,
    target: [u8; 3],
    tolerance: u8,
) -> bool {
    let idx = ((y as usize) * (img.width as usize) + (x as usize)) * 4;
    let matches = rgb_matches(&img.rgba[idx..idx + 3], target, tolerance);
    match mode {
        BoundsMode::Uniform => !matches,
        BoundsMode::BorderColor => matches,
    }
}

fn scan_1d_until_persistent_border(
    start: u32,
    limit: u32,
    step: i32,
    mut is_stop: impl FnMut(u32) -> bool,
) -> u32 {
    const PERSISTENT_RUN: u32 = 3;
    let mut cur = start as i32;
    let mut run = 0u32;
    let mut last_inside = start;

    loop {
        if is_stop(cur as u32) {
            run += 1;
            if run >= PERSISTENT_RUN {
                break;
            }
        } else {
            run = 0;
            last_inside = cur as u32;
        }
        let next = cur + step;
        if next < 0 || next >= limit as i32 {
            break;
        }
        cur = next;
    }

    last_inside
}

#[allow(clippy::too_many_arguments)]
fn find_interior_x_near(
    img: &StoredImage,
    y: u32,
    left: u32,
    right: u32,
    preferred_x: u32,
    mode: BoundsMode,
    target: [u8; 3],
    tolerance: u8,
) -> Option<u32> {
    if !is_stop_pixel(img, preferred_x, y, mode, target, tolerance) {
        return Some(preferred_x);
    }
    let span = right.saturating_sub(left);
    let candidates = [
        left + span / 4,
        left + span / 2,
        left + (span * 3) / 4,
        left,
        right,
    ];
    candidates
        .into_iter()
        .find(|&cx| !is_stop_pixel(img, cx, y, mode, target, tolerance))
}

#[allow(clippy::too_many_arguments)]
fn find_interior_y_near(
    img: &StoredImage,
    x: u32,
    top: u32,
    bottom: u32,
    preferred_y: u32,
    mode: BoundsMode,
    target: [u8; 3],
    tolerance: u8,
) -> Option<u32> {
    if !is_stop_pixel(img, x, preferred_y, mode, target, tolerance) {
        return Some(preferred_y);
    }
    let span = bottom.saturating_sub(top);
    let candidates = [
        top + span / 4,
        top + span / 2,
        top + (span * 3) / 4,
        top,
        bottom,
    ];
    candidates
        .into_iter()
        .find(|&cy| !is_stop_pixel(img, x, cy, mode, target, tolerance))
}

/// Scans outward from `(start_x, start_y)` to locate rectangular bounds (e.g. a 3D viewport)
/// using a persistent border run (>= 3 pixels) and 25%/50%/75% perpendicular span refinement.
pub fn img_scan_bounds(
    img: &StoredImage,
    start_x: u32,
    start_y: u32,
    mode: &str,
    tolerance: u8,
    ref_rgb: Option<[u8; 3]>,
) -> AppResult<BoundsResult> {
    if img.width == 0 || img.height == 0 {
        return Err(AppError::invalid_arg("Image has zero width or height"));
    }
    if start_x >= img.width || start_y >= img.height {
        return Err(AppError::invalid_arg(format!(
            "Start point ({start_x}, {start_y}) out of bounds for {}x{} image",
            img.width, img.height
        )));
    }
    let expected_len = (img.width as usize) * (img.height as usize) * 4;
    if img.rgba.len() < expected_len {
        return Err(AppError::internal("Image RGBA buffer truncated"));
    }

    let (parsed_mode, target_rgb) = match mode {
        "uniform" => {
            let start_px = img_pixel(img, start_x, start_y)?;
            let target = ref_rgb.unwrap_or([start_px[0], start_px[1], start_px[2]]);
            (BoundsMode::Uniform, target)
        }
        "border_color" => {
            let target = ref_rgb.ok_or_else(|| {
                AppError::invalid_arg("ref_rgb is required when mode='border_color'")
            })?;
            (BoundsMode::BorderColor, target)
        }
        other => {
            return Err(AppError::invalid_arg(format!(
                "Unsupported img_scan_bounds mode '{other}' (expected 'uniform' or 'border_color')"
            )));
        }
    };

    if is_stop_pixel(img, start_x, start_y, parsed_mode, target_rgb, tolerance) {
        return Err(AppError::invalid_arg(format!(
            "Start pixel ({start_x}, {start_y}) already matches border/stop condition"
        )));
    }

    // Initial cross scan from (start_x, start_y).
    let mut left = scan_1d_until_persistent_border(start_x, img.width, -1, |x| {
        is_stop_pixel(img, x, start_y, parsed_mode, target_rgb, tolerance)
    });
    let mut right = scan_1d_until_persistent_border(start_x, img.width, 1, |x| {
        is_stop_pixel(img, x, start_y, parsed_mode, target_rgb, tolerance)
    });
    let mut top = scan_1d_until_persistent_border(start_y, img.height, -1, |y| {
        is_stop_pixel(img, start_x, y, parsed_mode, target_rgb, tolerance)
    });
    let mut bottom = scan_1d_until_persistent_border(start_y, img.height, 1, |y| {
        is_stop_pixel(img, start_x, y, parsed_mode, target_rgb, tolerance)
    });

    // Refinement passes across 25%/50%/75% perpendicular spans so interior 3D geometry
    // along the initial axis doesn't prematurely stop border detection.
    for _pass in 0..2 {
        let v_span = bottom.saturating_sub(top);
        let sample_ys = [
            top + v_span / 4,
            top + v_span / 2,
            top + (v_span * 3) / 4,
            start_y,
        ];
        for sy in sample_ys {
            if let Some(ax) = find_interior_x_near(
                img,
                sy,
                left,
                right,
                start_x,
                parsed_mode,
                target_rgb,
                tolerance,
            ) {
                let l = scan_1d_until_persistent_border(ax, img.width, -1, |x| {
                    is_stop_pixel(img, x, sy, parsed_mode, target_rgb, tolerance)
                });
                let r = scan_1d_until_persistent_border(ax, img.width, 1, |x| {
                    is_stop_pixel(img, x, sy, parsed_mode, target_rgb, tolerance)
                });
                left = left.min(l);
                right = right.max(r);
            }
        }

        let h_span = right.saturating_sub(left);
        let sample_xs = [
            left + h_span / 4,
            left + h_span / 2,
            left + (h_span * 3) / 4,
            start_x,
        ];
        for sx in sample_xs {
            if let Some(ay) = find_interior_y_near(
                img,
                sx,
                top,
                bottom,
                start_y,
                parsed_mode,
                target_rgb,
                tolerance,
            ) {
                let t = scan_1d_until_persistent_border(ay, img.height, -1, |y| {
                    is_stop_pixel(img, sx, y, parsed_mode, target_rgb, tolerance)
                });
                let b = scan_1d_until_persistent_border(ay, img.height, 1, |y| {
                    is_stop_pixel(img, sx, y, parsed_mode, target_rgb, tolerance)
                });
                top = top.min(t);
                bottom = bottom.max(b);
            }
        }
    }

    let width = right - left + 1;
    let height = bottom - top + 1;
    Ok(BoundsResult {
        left,
        top,
        right,
        bottom,
        width,
        height,
        bbox: [left, top, width, height],
    })
}

/// Pure-Rust center-preserving bilinear RGBA8 image resizer.
pub fn bilinear_resize_rgba(src: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return Vec::new();
    }
    let expected = (src_w as usize) * (src_h as usize) * 4;
    if src.len() < expected {
        return Vec::new();
    }
    if dst_w == src_w && dst_h == src_h {
        return src[..expected].to_vec();
    }

    let mut out = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
    let sw_f = src_w as f64;
    let sh_f = src_h as f64;
    let dw_f = dst_w as f64;
    let dh_f = dst_h as f64;
    let max_sx = (src_w - 1) as f64;
    let max_sy = (src_h - 1) as f64;

    for dy in 0..dst_h {
        let sy = (((dy as f64 + 0.5) * sh_f / dh_f) - 0.5).clamp(0.0, max_sy);
        let y0 = sy.floor() as u32;
        let y1 = (y0 + 1).min(src_h - 1);
        let wy = sy - (y0 as f64);
        let wy0 = 1.0 - wy;

        let row0 = (y0 as usize) * (src_w as usize) * 4;
        let row1 = (y1 as usize) * (src_w as usize) * 4;
        let dst_row = (dy as usize) * (dst_w as usize) * 4;

        for dx in 0..dst_w {
            let sx = (((dx as f64 + 0.5) * sw_f / dw_f) - 0.5).clamp(0.0, max_sx);
            let x0 = sx.floor() as u32;
            let x1 = (x0 + 1).min(src_w - 1);
            let wx = sx - (x0 as f64);
            let wx0 = 1.0 - wx;

            let i00 = row0 + (x0 as usize) * 4;
            let i10 = row0 + (x1 as usize) * 4;
            let i01 = row1 + (x0 as usize) * 4;
            let i11 = row1 + (x1 as usize) * 4;

            let w00 = wx0 * wy0;
            let w10 = wx * wy0;
            let w01 = wx0 * wy;
            let w11 = wx * wy;

            let di = dst_row + (dx as usize) * 4;
            for c in 0..4 {
                let val = (src[i00 + c] as f64) * w00
                    + (src[i10 + c] as f64) * w10
                    + (src[i01 + c] as f64) * w01
                    + (src[i11 + c] as f64) * w11;
                out[di + c] = val.round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_solid_image(id: &str, w: u32, h: u32, rgba_px: [u8; 4]) -> StoredImage {
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            rgba.extend_from_slice(&rgba_px);
        }
        StoredImage {
            id: id.to_string(),
            width: w,
            height: h,
            rgba,
            hwnd: 0,
            origin_screen_x: 0,
            origin_screen_y: 0,
            window_offset_x: 0,
            window_offset_y: 0,
            dpi: 96,
            client_only: false,
            source: Default::default(),
            pid: 0,
            win_w: w,
            win_h: h,
            client_offset: [0, 0],
            scope: Default::default(),
        }
    }

    fn set_px(img: &mut StoredImage, x: u32, y: u32, rgba_px: [u8; 4]) {
        let idx = ((y * img.width + x) * 4) as usize;
        img.rgba[idx..idx + 4].copy_from_slice(&rgba_px);
    }

    #[test]
    fn size_and_pixel_lookup() {
        let mut img = make_solid_image("img_1", 10, 8, [10, 20, 30, 255]);
        set_px(&mut img, 4, 5, [111, 222, 33, 255]);
        assert_eq!(img_size(&img), [10, 8]);
        assert_eq!(img_pixel(&img, 4, 5).unwrap(), [111, 222, 33, 255]);
        assert_eq!(img_pixel(&img, 0, 0).unwrap(), [10, 20, 30, 255]);
        assert!(img_pixel(&img, 10, 0).is_err());
        assert!(img_pixel(&img, 0, 8).is_err());
    }

    #[test]
    fn img_diff_zero_and_partial_region_and_bbox() {
        let a = make_solid_image("img_a", 20, 15, [50, 50, 50, 255]);
        let mut b = make_solid_image("img_b", 20, 15, [50, 50, 50, 255]);

        let zero = img_diff(&a, &b, None, 12).unwrap();
        assert_eq!(zero.changed_pixels, 0);
        assert_eq!(zero.changed_ratio, 0.0);
        assert_eq!(zero.mean_delta, 0.0);
        assert_eq!(zero.bbox, None);

        // Paint a 3x2 changed patch at (6, 4)..(8, 5)
        for y in 4..6 {
            for x in 6..9 {
                set_px(&mut b, x, y, [50, 100, 50, 255]);
            }
        }
        // Small noise <= threshold (10 <= 12) at (1, 1) should be ignored
        set_px(&mut b, 1, 1, [60, 50, 50, 255]);

        let diff = img_diff(&a, &b, None, 12).unwrap();
        assert_eq!(diff.changed_pixels, 6);
        assert_eq!(diff.total_pixels, 300);
        assert_eq!(diff.bbox, Some([6, 4, 3, 2]));
        assert!((diff.changed_ratio - 0.02).abs() < 1e-9);

        // Region diff covering only part of patch
        let rdiff = img_diff(&a, &b, Some(Rect::new(7, 4, 4, 4)), 12).unwrap();
        assert_eq!(rdiff.changed_pixels, 4);
        assert_eq!(rdiff.total_pixels, 16);
        assert_eq!(rdiff.bbox, Some([7, 4, 2, 2]));
    }

    #[test]
    fn img_find_color_clusters_sorted_descending() {
        let mut img = make_solid_image("img_c", 30, 30, [20, 20, 20, 255]);
        // Small red cluster: 2x2 = 4 pixels at (2, 2)
        for y in 2..4 {
            for x in 2..4 {
                set_px(&mut img, x, y, [250, 10, 10, 255]);
            }
        }
        // Larger red cluster: 4x3 = 12 pixels at (15, 10)
        for y in 10..13 {
            for x in 15..19 {
                set_px(&mut img, x, y, [245, 15, 15, 255]);
            }
        }
        // 1-pixel noise at (28, 28)
        set_px(&mut img, 28, 28, [255, 0, 0, 255]);

        let res = img_find_color(&img, [250, 10, 10], 15, None, 2, 5).unwrap();
        assert_eq!(res.count, 17);
        assert_eq!(res.clusters.len(), 2);
        assert_eq!(res.clusters[0].count, 12);
        assert_eq!(res.clusters[0].bbox, [15, 10, 4, 3]);
        assert_eq!(res.clusters[1].count, 4);
        assert_eq!(res.clusters[1].bbox, [2, 2, 2, 2]);
        assert!((res.clusters[0].centroid[0] - 16.5).abs() < 1e-6);
        assert!((res.clusters[0].centroid[1] - 11.0).abs() < 1e-6);
    }

    #[test]
    fn img_find_color_merged_combines_nearby_fragments_without_merging_distant_icons() {
        let mut img = make_solid_image("img_merge", 60, 20, [0, 0, 0, 255]);
        // Icon 1 split into two fragments separated by 3px horizontal gap: x=[4..7] and x=[10..13]
        for y in 4..8 {
            for x in 4..7 {
                set_px(&mut img, x, y, [240, 140, 50, 255]);
            }
            for x in 10..13 {
                set_px(&mut img, x, y, [240, 140, 50, 255]);
            }
        }
        // Icon 2 far away at x=[40..46]
        for y in 4..8 {
            for x in 40..46 {
                set_px(&mut img, x, y, [240, 140, 50, 255]);
            }
        }

        // Without merging: 3 clusters (Icon 1 splits into 2)
        let unmerged = img_find_color_merged(&img, [240, 140, 50], 10, None, 5, 10, 0).unwrap();
        assert_eq!(unmerged.clusters.len(), 3);

        // With merge_distance=5: Icon 1 merges cleanly into 1 cluster (24 px), Icon 2 stays distinct (24 px)
        let merged = img_find_color_merged(&img, [240, 140, 50], 10, None, 20, 10, 5).unwrap();
        assert_eq!(merged.clusters.len(), 2);
        assert_eq!(merged.clusters[0].count, 24);
        assert_eq!(merged.clusters[1].count, 24);
        assert_eq!(merged.clusters[0].bbox, [4, 4, 9, 4]);
        assert_eq!(merged.clusters[1].bbox, [40, 4, 6, 4]);
    }

    #[test]
    fn img_scan_bounds_extracts_viewport_with_center_geometry_and_thin_lines() {
        // 100x80 dark chrome [30, 30, 30]
        let mut img = make_solid_image("img_vp", 100, 80, [30, 30, 30, 255]);
        // Neutral gray viewport [120, 120, 120] at [15..85, 10..70] -> left=15, top=10, right=84, bottom=69
        for y in 10..70 {
            for x in 15..85 {
                set_px(&mut img, x, y, [120, 120, 120, 255]);
            }
        }
        // 1px dark grid line at x=40 and y=40 (should not stop persistent >=3px border detector)
        for y in 10..70 {
            set_px(&mut img, 40, y, [80, 80, 80, 255]);
        }
        // Solid 3D object near center [45..56, 35..46]
        for y in 35..46 {
            for x in 45..56 {
                set_px(&mut img, x, y, [210, 60, 40, 255]);
            }
        }

        // Start to the left of the 3D object along its center row (30, 40)
        let bounds = img_scan_bounds(&img, 30, 40, "uniform", 12, None).unwrap();
        assert_eq!(bounds.left, 15);
        assert_eq!(bounds.top, 10);
        assert_eq!(bounds.right, 84);
        assert_eq!(bounds.bottom, 69);
        assert_eq!(bounds.width, 70);
        assert_eq!(bounds.height, 60);
        assert_eq!(bounds.bbox, [15, 10, 70, 60]);

        // Test border_color mode stopping on [30, 30, 30]
        let border_bounds =
            img_scan_bounds(&img, 30, 20, "border_color", 10, Some([30, 30, 30])).unwrap();
        assert_eq!(border_bounds.bbox, [15, 10, 70, 60]);
    }

    #[test]
    fn bilinear_resize_preserves_solid_and_identity() {
        let img = make_solid_image("img_r", 8, 6, [100, 150, 200, 255]);
        let same = bilinear_resize_rgba(&img.rgba, 8, 6, 8, 6);
        assert_eq!(same, img.rgba);

        let down = bilinear_resize_rgba(&img.rgba, 8, 6, 4, 3);
        assert_eq!(down.len(), 4 * 3 * 4);
        for &px in down.as_chunks::<4>().0 {
            assert_eq!(px, [100, 150, 200, 255]);
        }
    }
}
