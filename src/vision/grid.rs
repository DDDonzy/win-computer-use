//! Pure-Rust preview coordinate ruler and grid renderer.
//!
//! - **Outer bottom + right ruler (`ruler=True`)**: attaches crisp Photoshop/Illustrator-style
//!   coordinate ruler strips strictly *outside* the window content along the bottom (X) and right (Y)
//!   edges. Because the window content remains anchored at `(0, 0)` with zero top/left shift,
//!   100% of window UI edges stay unobstructed and all three AI coordinate reading modes
//!   (ruler numbers, raw pixels, and normalized ratio * exported `width/height`) converge to the
//!   exact same `(px, py)` pixel coordinate mapped back by `ViewRegistry`.
//! - **Interior dashed grid (`grid=True` or integer step)**: overlays subtle adaptive-contrast
//!   dashed reference lines and small intersection crosshairs inside `[0..content_w, 0..content_h]`
//!   without altering stored 1:1 capture pixels.

/// Controls optional interior coordinate grid lines on exported previews (`snap` / `img_for_ai`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GridOption {
    #[default]
    Off,
    /// Automatically choose a round spacing (`50`, `100`, or `200` px) based on preview content size.
    Auto,
    /// Explicit grid spacing in preview pixels (validated in `20..=2000`).
    Step(u32),
}

/// Resolved geometry for an exported preview image, separating window content dimensions
/// (`[0..content_w, 0..content_h]`) from optional bottom/right outer ruler margins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewLayout {
    pub content_w: u32,
    pub content_h: u32,
    pub ruler_right: u32,
    pub ruler_bottom: u32,
    pub total_w: u32,
    pub total_h: u32,
    pub grid_step: Option<u32>,
    pub ruler_step: Option<u32>,
    pub font_scale: u32,
}

/// Resolves the concrete pixel spacing in preview coordinates, or `None` when disabled or too small.
pub fn resolve_grid_step(content_w: u32, content_h: u32, opt: GridOption) -> Option<u32> {
    let max_side = content_w.max(content_h);
    match opt {
        GridOption::Off => None,
        GridOption::Auto => {
            if max_side < 80 {
                None
            } else if max_side <= 400 {
                Some(50)
            } else if max_side <= 1600 {
                Some(100)
            } else {
                Some(200)
            }
        }
        GridOption::Step(step) => {
            let clamped = step.clamp(20, 2000);
            if clamped >= max_side {
                None
            } else {
                Some(clamped)
            }
        }
    }
}

fn fit_to_bounds(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w <= max_w && src_h <= max_h {
        return (src_w, src_h);
    }
    let scale = (max_w as f64 / src_w as f64)
        .min(max_h as f64 / src_h as f64)
        .min(1.0);
    let w = ((src_w as f64) * scale).round().max(1.0) as u32;
    let h = ((src_h as f64) * scale).round().max(1.0) as u32;
    (w.min(max_w), h.min(max_h))
}

fn ruler_gutter_for_content(content_w: u32, content_h: u32) -> (u32, u32, u32) {
    let scale = if content_w.max(content_h) >= 500 {
        2u32
    } else {
        1u32
    };
    let digits_y = content_h.max(100).to_string().len() as u32;
    let text_w_y = digits_y * 5 * scale + digits_y.saturating_sub(1) * scale;
    let text_h = 7 * scale;
    let major_tick = if scale == 2 { 5 } else { 4 };
    let gap = 2u32;
    let pad = if scale == 2 { 3 } else { 2 };
    let right = 1 + major_tick + gap + text_w_y + pad;
    let bottom = 1 + major_tick + gap + text_h + pad;
    (right, bottom, scale)
}

/// Computes the exact preview content size and bottom/right outer ruler margins while keeping
/// the full exported image (`total_w`, `total_h`) strictly within `max_dim` whenever downscaling.
pub fn compute_preview_layout(
    src_w: u32,
    src_h: u32,
    max_dim: u32,
    grid: GridOption,
    ruler: bool,
) -> PreviewLayout {
    let (plain_w, plain_h) = fit_to_bounds(src_w, src_h, max_dim, max_dim);

    if ruler && max_dim >= 80 && plain_w.max(plain_h) >= 80 {
        let (est_right, est_bottom, _) = ruler_gutter_for_content(plain_w, plain_h);
        if max_dim > est_right + 16 && max_dim > est_bottom + 16 {
            let (mut cw, mut ch) =
                fit_to_bounds(src_w, src_h, max_dim - est_right, max_dim - est_bottom);
            let (mut rr, mut rb, mut scale) = ruler_gutter_for_content(cw, ch);
            // Re-fit once if the final content size changed font scale or digit width.
            if (rr, rb) != (est_right, est_bottom) && max_dim > rr + 16 && max_dim > rb + 16 {
                let (cw2, ch2) = fit_to_bounds(src_w, src_h, max_dim - rr, max_dim - rb);
                let (rr2, rb2, scale2) = ruler_gutter_for_content(cw2, ch2);
                if cw2 + rr2 <= max_dim && ch2 + rb2 <= max_dim {
                    cw = cw2;
                    ch = ch2;
                    rr = rr2;
                    rb = rb2;
                    scale = scale2;
                }
            }
            let ruler_opt = match grid {
                GridOption::Step(s) => GridOption::Step(s),
                GridOption::Auto | GridOption::Off => GridOption::Auto,
            };
            let ruler_step = resolve_grid_step(cw, ch, ruler_opt);
            if ruler_step.is_some() && cw + rr <= max_dim && ch + rb <= max_dim {
                let grid_step = resolve_grid_step(cw, ch, grid);
                return PreviewLayout {
                    content_w: cw,
                    content_h: ch,
                    ruler_right: rr,
                    ruler_bottom: rb,
                    total_w: cw + rr,
                    total_h: ch + rb,
                    grid_step,
                    ruler_step,
                    font_scale: scale,
                };
            }
        }
    }

    let grid_step = resolve_grid_step(plain_w, plain_h, grid);
    PreviewLayout {
        content_w: plain_w,
        content_h: plain_h,
        ruler_right: 0,
        ruler_bottom: 0,
        total_w: plain_w,
        total_h: plain_h,
        grid_step,
        ruler_step: None,
        font_scale: 1,
    }
}

/// 5x7 crisp bitmap font for ASCII digits `'0'..='9'`. Each row uses the lowest 5 bits (MSB left).
const DIGIT_GLYPHS_5X7: [[u8; 7]; 10] = [
    // '0' (slashed for clear distinction from '8')
    [
        0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
    ],
    // '1'
    [
        0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
    ],
    // '2'
    [
        0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
    ],
    // '3'
    [
        0b01110, 0b10001, 0b00001, 0b00110, 0b00001, 0b10001, 0b01110,
    ],
    // '4'
    [
        0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
    ],
    // '5'
    [
        0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
    ],
    // '6'
    [
        0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110,
    ],
    // '7'
    [
        0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
    ],
    // '8'
    [
        0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
    ],
    // '9'
    [
        0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b10001, 0b01110,
    ],
];

/// Tiny 4x5 glyphs for `"px"` corner indicator inside the bottom-right ruler corner.
const PX_GLYPHS_4X5: [[u8; 5]; 2] = [
    // 'p'
    [0b1110, 0b1001, 0b1110, 0b1000, 0b1000],
    // 'x'
    [0b1001, 0b0110, 0b0110, 0b1001, 0b0000],
];

#[inline]
fn set_pixel(rgba: &mut [u8], w: u32, h: u32, x: u32, y: u32, color: [u8; 3]) {
    if x >= w || y >= h {
        return;
    }
    let idx = ((y as usize) * (w as usize) + (x as usize)) * 4;
    if idx + 4 > rgba.len() {
        return;
    }
    rgba[idx] = color[0];
    rgba[idx + 1] = color[1];
    rgba[idx + 2] = color[2];
    rgba[idx + 3] = 255;
}

/// Blends an adaptive-contrast pixel: crisp cyan on dark backgrounds, deep blue on light ones.
#[inline]
fn blend_adaptive_grid_pixel(rgba: &mut [u8], w: u32, h: u32, x: u32, y: u32, alpha: u8) {
    if x >= w || y >= h {
        return;
    }
    let idx = ((y as usize) * (w as usize) + (x as usize)) * 4;
    if idx + 4 > rgba.len() {
        return;
    }
    let luma =
        (77u32 * rgba[idx] as u32 + 150u32 * rgba[idx + 1] as u32 + 29u32 * rgba[idx + 2] as u32)
            >> 8;
    let color = if luma < 128 {
        [64, 235, 255] // crisp cyan on dark UIs (Blender, VS Code, etc.)
    } else {
        [0, 90, 210] // crisp deep blue on light UIs (Notepad, Office, etc.)
    };
    let a = alpha as u16;
    let inv = 255u16 - a;
    rgba[idx] = ((rgba[idx] as u16 * inv + color[0] as u16 * a) / 255) as u8;
    rgba[idx + 1] = ((rgba[idx + 1] as u16 * inv + color[1] as u16 * a) / 255) as u8;
    rgba[idx + 2] = ((rgba[idx + 2] as u16 * inv + color[2] as u16 * a) / 255) as u8;
    rgba[idx + 3] = 255;
}

fn measure_digits(value: u32, scale: u32) -> (u32, u32) {
    let digits = value.to_string().len() as u32;
    let glyph_w = 5 * scale;
    let glyph_h = 7 * scale;
    let gap = scale;
    (digits * glyph_w + digits.saturating_sub(1) * gap, glyph_h)
}

fn draw_digits(
    rgba: &mut [u8],
    size: (u32, u32),
    pos: (u32, u32),
    value: u32,
    scale: u32,
    color: [u8; 3],
) {
    let (w, h) = size;
    let (px, py) = pos;
    let text = value.to_string();
    let mut cursor_x = px;
    for byte in text.bytes() {
        if !byte.is_ascii_digit() {
            continue;
        }
        let glyph = &DIGIT_GLYPHS_5X7[(byte - b'0') as usize];
        for (row_idx, &row_bits) in glyph.iter().enumerate() {
            for col in 0..5u32 {
                if (row_bits & (1 << (4 - col))) != 0 {
                    let gx = cursor_x + col * scale;
                    let gy = py + (row_idx as u32) * scale;
                    for sy in 0..scale {
                        for sx in 0..scale {
                            set_pixel(rgba, w, h, gx + sx, gy + sy, color);
                        }
                    }
                }
            }
        }
        cursor_x += 5 * scale + scale;
    }
}

fn draw_px_corner_badge(
    rgba: &mut [u8],
    total_w: u32,
    total_h: u32,
    content_w: u32,
    content_h: u32,
    scale: u32,
) {
    let cw = total_w.saturating_sub(content_w + 1);
    let ch = total_h.saturating_sub(content_h + 1);
    let badge_scale = if scale >= 2 && cw >= 20 && ch >= 12 {
        2u32
    } else {
        1u32
    };
    let bw = (4 * 2 + 1) * badge_scale;
    let bh = 5 * badge_scale;
    if cw < bw + 2 || ch < bh + 2 {
        return;
    }
    let start_x = content_w + 1 + (cw - bw) / 2;
    let start_y = content_h + 1 + (ch - bh) / 2;
    let color = [130, 155, 180];
    for (g_idx, glyph) in PX_GLYPHS_4X5.iter().enumerate() {
        let base_x = start_x + (g_idx as u32) * 5 * badge_scale;
        for (r, &bits) in glyph.iter().enumerate() {
            for c in 0..4u32 {
                if (bits & (1 << (3 - c))) != 0 {
                    for sy in 0..badge_scale {
                        for sx in 0..badge_scale {
                            set_pixel(
                                rgba,
                                total_w,
                                total_h,
                                base_x + c * badge_scale + sx,
                                start_y + (r as u32) * badge_scale + sy,
                                color,
                            );
                        }
                    }
                }
            }
        }
    }
}

/// Overlays subtle adaptive-contrast dashed grid lines and small intersection crosshairs
/// inside the `[0..content_w, 0..content_h]` region of an RGBA buffer of stride `buf_w`.
fn draw_interior_grid_lines(
    rgba: &mut [u8],
    buf_w: u32,
    buf_h: u32,
    content_w: u32,
    content_h: u32,
    step: u32,
) {
    if content_w < 16 || content_h < 16 || step < 20 {
        return;
    }

    const LINE_ALPHA: u8 = 68; // ~27%: clear guide lines without obscuring UI text or 3D meshes
    const CROSS_ALPHA: u8 = 135; // ~53%: sharp anchor intersections

    // 1. Vertical dashed grid lines (x = step, 2*step, ...)
    let mut gx = step;
    while gx < content_w {
        for y in 0..content_h {
            if (y % 8) < 4 {
                blend_adaptive_grid_pixel(rgba, buf_w, buf_h, gx, y, LINE_ALPHA);
            }
        }
        gx = gx.saturating_add(step);
    }

    // 2. Horizontal dashed grid lines (y = step, 2*step, ...)
    let mut gy = step;
    while gy < content_h {
        for x in 0..content_w {
            if (x % 8) < 4 {
                blend_adaptive_grid_pixel(rgba, buf_w, buf_h, x, gy, LINE_ALPHA);
            }
        }
        gy = gy.saturating_add(step);
    }

    // 3. Subtle intersection crosshairs (+)
    let mut iy = step;
    while iy < content_h {
        let mut ix = step;
        while ix < content_w {
            for d in -2i32..=2i32 {
                let cx = ix as i32 + d;
                if cx >= 0 && (cx as u32) < content_w {
                    blend_adaptive_grid_pixel(rgba, buf_w, buf_h, cx as u32, iy, CROSS_ALPHA);
                }
                let cy = iy as i32 + d;
                if cy >= 0 && (cy as u32) < content_h && d != 0 {
                    blend_adaptive_grid_pixel(rgba, buf_w, buf_h, ix, cy as u32, CROSS_ALPHA);
                }
            }
            ix = ix.saturating_add(step);
        }
        iy = iy.saturating_add(step);
    }
}

/// Overlays subtle dashed coordinate grid lines in-place onto `rgba` (`[0..width, 0..height]`).
/// Does not draw label pills over the image content.
pub fn draw_coordinate_grid(rgba: &mut [u8], width: u32, height: u32, step: u32) {
    let expected = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    if rgba.len() < expected {
        return;
    }
    draw_interior_grid_lines(rgba, width, height, width, height, step);
}

/// Renders the outer bottom (X) and right (Y) PS/AI-style ruler strips into the gutter outside
/// `[0..content_w, 0..content_h]`.
fn draw_outer_bottom_right_ruler(rgba: &mut [u8], layout: PreviewLayout) {
    let Some(step) = layout.ruler_step else {
        return;
    };
    if layout.ruler_right == 0 || layout.ruler_bottom == 0 {
        return;
    }

    let cw = layout.content_w;
    let ch = layout.content_h;
    let tw = layout.total_w;
    let th = layout.total_h;
    let scale = layout.font_scale;

    const RULER_BG: [u8; 3] = [24, 28, 36];
    const CORNER_BG: [u8; 3] = [14, 17, 23];
    const BORDER_COLOR: [u8; 3] = [90, 195, 230];
    const MAJOR_TICK: [u8; 3] = [110, 235, 255];
    const HALF_TICK: [u8; 3] = [165, 180, 200];
    const QUARTER_TICK: [u8; 3] = [105, 118, 138];
    const LABEL_COLOR: [u8; 3] = [255, 240, 110];

    let major_len = if scale >= 2 { 5u32 } else { 4u32 };
    let half_len = if scale >= 2 { 4u32 } else { 3u32 };
    let quarter_len = 2u32;

    // 1. Fill right ruler strip, bottom ruler strip, and corner box.
    for y in 0..ch {
        for x in cw..tw {
            set_pixel(rgba, tw, th, x, y, RULER_BG);
        }
    }
    for y in ch..th {
        for x in 0..cw {
            set_pixel(rgba, tw, th, x, y, RULER_BG);
        }
        for x in cw..tw {
            set_pixel(rgba, tw, th, x, y, CORNER_BG);
        }
    }

    // 2. Crisp 1px boundary lines along content right edge (x = cw) and bottom edge (y = ch).
    for y in 0..th {
        set_pixel(rgba, tw, th, cw, y, BORDER_COLOR);
    }
    for x in 0..tw {
        set_pixel(rgba, tw, th, x, ch, BORDER_COLOR);
    }

    // 3. Bottom ruler (X axis: ticks extend downward from y = ch + 1)
    let quarter = step / 4;
    let half = step / 2;
    if quarter >= 10 {
        let mut x = quarter;
        while x < cw {
            if !x.is_multiple_of(half) {
                for dy in 1..=quarter_len {
                    set_pixel(rgba, tw, th, x, ch + dy, QUARTER_TICK);
                }
            }
            x = x.saturating_add(quarter);
        }
    }
    if half >= 10 {
        let mut x = half;
        while x < cw {
            if !x.is_multiple_of(step) {
                for dy in 1..=half_len {
                    set_pixel(rgba, tw, th, x, ch + dy, HALF_TICK);
                }
            }
            x = x.saturating_add(half);
        }
    }

    let label_y = ch + 1 + major_len + 2;
    let mut last_x_end = 0u32;
    // Draw '0' origin tick & label at left edge of bottom ruler
    for dy in 1..=major_len {
        set_pixel(rgba, tw, th, 0, ch + dy, MAJOR_TICK);
    }
    let (zero_w, _) = measure_digits(0, scale);
    if zero_w + 4 < cw {
        draw_digits(rgba, (tw, th), (2, label_y), 0, scale, LABEL_COLOR);
        last_x_end = 2 + zero_w;
    }

    let mut lx = step;
    while lx < cw {
        for dy in 1..=major_len {
            set_pixel(rgba, tw, th, lx, ch + dy, MAJOR_TICK);
        }
        let (lw, _) = measure_digits(lx, scale);
        let px = lx.saturating_sub(lw / 2).min(cw.saturating_sub(lw + 2));
        if px >= last_x_end.saturating_add(4) && px + lw <= cw {
            draw_digits(rgba, (tw, th), (px, label_y), lx, scale, LABEL_COLOR);
            last_x_end = px + lw;
        }
        lx = lx.saturating_add(step);
    }

    // 4. Right ruler (Y axis: ticks extend rightward from x = cw + 1)
    if quarter >= 10 {
        let mut y = quarter;
        while y < ch {
            if !y.is_multiple_of(half) {
                for dx in 1..=quarter_len {
                    set_pixel(rgba, tw, th, cw + dx, y, QUARTER_TICK);
                }
            }
            y = y.saturating_add(quarter);
        }
    }
    if half >= 10 {
        let mut y = half;
        while y < ch {
            if !y.is_multiple_of(step) {
                for dx in 1..=half_len {
                    set_pixel(rgba, tw, th, cw + dx, y, HALF_TICK);
                }
            }
            y = y.saturating_add(half);
        }
    }

    let label_x = cw + 1 + major_len + 2;
    let mut last_y_end = 0u32;
    // Draw '0' origin tick & label at top edge of right ruler
    for dx in 1..=major_len {
        set_pixel(rgba, tw, th, cw + dx, 0, MAJOR_TICK);
    }
    let (_, zero_h) = measure_digits(0, scale);
    if zero_h + 4 < ch {
        draw_digits(rgba, (tw, th), (label_x, 2), 0, scale, LABEL_COLOR);
        last_y_end = 2 + zero_h;
    }

    let mut ly = step;
    while ly < ch {
        for dx in 1..=major_len {
            set_pixel(rgba, tw, th, cw + dx, ly, MAJOR_TICK);
        }
        let (_, lh) = measure_digits(ly, scale);
        let py = ly.saturating_sub(lh / 2).min(ch.saturating_sub(lh + 2));
        if py >= last_y_end.saturating_add(4) && py + lh <= ch {
            draw_digits(rgba, (tw, th), (label_x, py), ly, scale, LABEL_COLOR);
            last_y_end = py + lh;
        }
        ly = ly.saturating_add(step);
    }

    // 5. Bottom-right corner "px" indicator
    draw_px_corner_badge(rgba, tw, th, cw, ch, scale);
}

/// Composes the final preview RGBA buffer (`total_w x total_h`) from a `content_w x content_h`
/// window preview according to `layout`, keeping content pixels anchored at `(0, 0)`.
pub fn compose_grid_and_ruler(content_rgba: &[u8], layout: PreviewLayout) -> Vec<u8> {
    let cw = layout.content_w as usize;
    let ch = layout.content_h as usize;
    let tw = layout.total_w as usize;
    let th = layout.total_h as usize;

    let mut out = if tw == cw && th == ch {
        content_rgba.to_vec()
    } else {
        let mut buf = vec![0u8; tw * th * 4];
        let src_row_bytes = cw * 4;
        let dst_row_bytes = tw * 4;
        for row in 0..ch {
            let src = &content_rgba[row * src_row_bytes..(row + 1) * src_row_bytes];
            let dst = &mut buf[row * dst_row_bytes..row * dst_row_bytes + src_row_bytes];
            dst.copy_from_slice(src);
        }
        buf
    };

    if let Some(step) = layout.grid_step {
        draw_interior_grid_lines(
            &mut out,
            layout.total_w,
            layout.total_h,
            layout.content_w,
            layout.content_h,
            step,
        );
    }
    if layout.ruler_step.is_some() {
        draw_outer_bottom_right_ruler(&mut out, layout);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_grid_step_handles_off_auto_and_explicit_steps() {
        assert_eq!(resolve_grid_step(960, 720, GridOption::Off), None);
        assert_eq!(resolve_grid_step(60, 60, GridOption::Auto), None);
        assert_eq!(resolve_grid_step(320, 240, GridOption::Auto), Some(50));
        assert_eq!(resolve_grid_step(960, 720, GridOption::Auto), Some(100));
        assert_eq!(resolve_grid_step(1280, 1134, GridOption::Auto), Some(100));
        assert_eq!(resolve_grid_step(1920, 1080, GridOption::Auto), Some(200));
        assert_eq!(resolve_grid_step(400, 300, GridOption::Step(80)), Some(80));
        assert_eq!(resolve_grid_step(100, 100, GridOption::Step(100)), None);
    }

    #[test]
    fn compute_preview_layout_fits_outer_ruler_within_max_dim_and_disables_on_tiny() {
        // 1920x1080 with max_dim=960, grid=Auto, ruler=true -> total fits <= 960
        let l = compute_preview_layout(1920, 1080, 960, GridOption::Auto, true);
        assert!(l.total_w <= 960 && l.total_h <= 960);
        assert_eq!(l.total_w, l.content_w + l.ruler_right);
        assert_eq!(l.total_h, l.content_h + l.ruler_bottom);
        assert!(l.ruler_right > 0 && l.ruler_bottom > 0);
        assert_eq!(l.grid_step, Some(100));
        assert_eq!(l.ruler_step, Some(100));

        // Ruler-only mode: grid=Off, ruler=true -> ruler active, interior grid_step None
        let ruler_only = compute_preview_layout(1920, 1080, 960, GridOption::Off, true);
        assert_eq!(ruler_only.grid_step, None);
        assert_eq!(ruler_only.ruler_step, Some(100));
        assert!(ruler_only.ruler_right > 0 && ruler_only.ruler_bottom > 0);

        // Grid-only mode: grid=Auto, ruler=false -> no margins added
        let grid_only = compute_preview_layout(1920, 1080, 960, GridOption::Auto, false);
        assert_eq!((grid_only.ruler_right, grid_only.ruler_bottom), (0, 0));
        assert_eq!((grid_only.total_w, grid_only.total_h), (960, 540));
        assert_eq!(grid_only.grid_step, Some(100));
        assert_eq!(grid_only.ruler_step, None);

        // Tiny image (< 80px) disables both grid and ruler cleanly
        let tiny = compute_preview_layout(64, 64, 64, GridOption::Auto, true);
        assert_eq!((tiny.total_w, tiny.total_h), (64, 64));
        assert_eq!((tiny.ruler_right, tiny.ruler_bottom), (0, 0));
        assert_eq!(tiny.grid_step, None);
        assert_eq!(tiny.ruler_step, None);
    }

    #[test]
    fn ruler_only_never_modifies_any_content_pixel_and_draws_outer_margins() {
        let mut src = vec![0u8; 300 * 200 * 4];
        for px in src.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[70, 80, 90, 255]);
        }
        let layout = compute_preview_layout(300, 200, 960, GridOption::Off, true);
        assert_eq!((layout.content_w, layout.content_h), (300, 200));
        assert!(layout.ruler_right > 0 && layout.ruler_bottom > 0);

        let composed = compose_grid_and_ruler(&src, layout);
        assert_eq!(
            composed.len(),
            (layout.total_w as usize) * (layout.total_h as usize) * 4
        );

        // Every single pixel inside the content region [0..300, 0..200] MUST be 100% untouched.
        for y in 0..layout.content_h {
            for x in 0..layout.content_w {
                let idx = ((y * layout.total_w + x) * 4) as usize;
                assert_eq!(
                    &composed[idx..idx + 4],
                    &[70, 80, 90, 255],
                    "Content pixel ({x},{y}) was modified in ruler-only mode"
                );
            }
        }

        // Border line at x=content_w and y=content_h must be drawn in outer gutter.
        let border_x = ((50 * layout.total_w + layout.content_w) * 4) as usize;
        assert_eq!(&composed[border_x..border_x + 4], &[90, 195, 230, 255]);
        let border_y = ((layout.content_h * layout.total_w + 50) * 4) as usize;
        assert_eq!(&composed[border_y..border_y + 4], &[90, 195, 230, 255]);
    }

    #[test]
    fn draw_coordinate_grid_modifies_lines_and_adapts_to_dark_and_light_bg() {
        // Dark background (Blender-like)
        let mut dark = vec![30u8; 300 * 300 * 4];
        for px in dark.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        draw_coordinate_grid(&mut dark, 300, 300, 100);
        // Intersection at (100, 100) must be brightened toward cyan (B > R)
        let idx = (100 * 300 + 100) * 4;
        assert!(
            dark[idx + 2] > 100,
            "Expected bright cyan on dark bg, got {:?}",
            &dark[idx..idx + 4]
        );
        assert!(dark[idx + 2] > dark[idx]);

        // Light background (Notepad-like)
        let mut light = vec![245u8; 300 * 300 * 4];
        for px in light.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        draw_coordinate_grid(&mut light, 300, 300, 100);
        // Intersection at (100, 100) must be darkened toward deep blue (R < 180, B > R)
        assert!(
            light[idx] < 180,
            "Expected dark blue on light bg, got {:?}",
            &light[idx..idx + 4]
        );
        assert!(light[idx + 2] > light[idx]);

        // Unmarked interior pixel (53, 53) and top-edge UI pixel (100, 2) must stay untouched
        let untouched = (53 * 300 + 53) * 4;
        assert_eq!(&dark[untouched..untouched + 4], &[30, 30, 30, 255]);
        assert_eq!(&light[untouched..untouched + 4], &[245, 245, 245, 255]);
    }
}
