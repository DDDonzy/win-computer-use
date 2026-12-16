//! Pure-Rust preview coordinate ruler and grid overlay.
//!
//! Renders subtle adaptive-contrast grid lines, intersection crosshairs, half-step edge ticks,
//! and high-contrast numeric coordinate badges directly onto an exported preview RGBA buffer
//! (`[0..width, 0..height]`) without altering image dimensions or stored 1:1 capture pixels.
//! Every label and grid line corresponds 1:1 to `view=p` preview coordinates.

/// Controls optional coordinate grid overlay on exported previews (`snap` / `img_for_ai`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GridOption {
    #[default]
    Off,
    /// Automatically choose a round spacing (`50`, `100`, or `200` px) based on preview size.
    Auto,
    /// Explicit grid spacing in preview pixels (validated in `20..=2000`).
    Step(u32),
}

/// Resolves the concrete pixel spacing in preview coordinates, or `None` when disabled or too small.
pub fn resolve_grid_step(out_w: u32, out_h: u32, opt: GridOption) -> Option<u32> {
    let max_side = out_w.max(out_h);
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

#[inline]
fn blend_pixel(rgba: &mut [u8], w: u32, h: u32, x: u32, y: u32, color: [u8; 3], alpha: u8) {
    if x >= w || y >= h {
        return;
    }
    let idx = ((y as usize) * (w as usize) + (x as usize)) * 4;
    if idx + 4 > rgba.len() {
        return;
    }
    let a = alpha as u16;
    let inv = 255u16 - a;
    rgba[idx] = ((rgba[idx] as u16 * inv + color[0] as u16 * a) / 255) as u8;
    rgba[idx + 1] = ((rgba[idx + 1] as u16 * inv + color[1] as u16 * a) / 255) as u8;
    rgba[idx + 2] = ((rgba[idx + 2] as u16 * inv + color[2] as u16 * a) / 255) as u8;
    rgba[idx + 3] = 255;
}

/// Blends an adaptive-contrast pixel: bright cyan on dark backgrounds, deep blue on light ones.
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

fn measure_number_pill(value: u32, scale: u32) -> (u32, u32) {
    let digits = value.to_string().len() as u32;
    let glyph_w = 5 * scale;
    let glyph_h = 7 * scale;
    let gap = scale;
    let text_w = digits * glyph_w + digits.saturating_sub(1) * gap;
    let pad_x = 3 * scale.min(2);
    let pad_y = 2 * scale.min(2);
    (text_w + pad_x * 2, glyph_h + pad_y * 2)
}

fn draw_number_pill(rgba: &mut [u8], w: u32, h: u32, px: u32, py: u32, value: u32, scale: u32) {
    let text = value.to_string();
    let (pill_w, pill_h) = measure_number_pill(value, scale);
    if pill_w == 0 || pill_h == 0 || px >= w || py >= h {
        return;
    }
    let pad_x = 3 * scale.min(2);
    let pad_y = 2 * scale.min(2);
    let x_end = (px + pill_w).min(w);
    let y_end = (py + pill_h).min(h);

    // Semi-opaque dark slate badge with subtle cyan rim for high legibility on both dark and light UIs.
    for y in py..y_end {
        for x in px..x_end {
            let is_border = x == px || y == py || x + 1 == x_end || y + 1 == y_end;
            if is_border {
                blend_pixel(rgba, w, h, x, y, [80, 210, 245], 120);
            } else {
                blend_pixel(rgba, w, h, x, y, [12, 16, 24], 212);
            }
        }
    }

    // Crisp bright yellow-white digits.
    let digit_color = [255, 240, 96];
    let mut cursor_x = px + pad_x;
    for byte in text.bytes() {
        if !byte.is_ascii_digit() {
            continue;
        }
        let glyph = &DIGIT_GLYPHS_5X7[(byte - b'0') as usize];
        for (row_idx, &row_bits) in glyph.iter().enumerate() {
            for col in 0..5u32 {
                if (row_bits & (1 << (4 - col))) != 0 {
                    let gx = cursor_x + col * scale;
                    let gy = py + pad_y + (row_idx as u32) * scale;
                    for sy in 0..scale {
                        for sx in 0..scale {
                            blend_pixel(rgba, w, h, gx + sx, gy + sy, digit_color, 255);
                        }
                    }
                }
            }
        }
        cursor_x += 5 * scale + scale;
    }
}

/// Overlays a subtle coordinate grid and crisp border coordinate ruler labels in-place onto `rgba`.
pub fn draw_coordinate_grid(rgba: &mut [u8], width: u32, height: u32, step: u32) {
    if width < 16 || height < 16 || step < 20 {
        return;
    }
    let expected = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    if rgba.len() < expected {
        return;
    }

    const LINE_ALPHA: u8 = 82; // ~32%: clearly visible without obscuring fine UI text
    const CROSS_ALPHA: u8 = 165; // ~65%: sharp anchor points at grid intersections
    const TICK_ALPHA: u8 = 140; // ~55%: midpoint edge ticks

    // 1. Vertical dashed grid lines (x = step, 2*step, ...)
    let mut gx = step;
    while gx < width {
        for y in 0..height {
            if (y % 10) < 6 {
                blend_adaptive_grid_pixel(rgba, width, height, gx, y, LINE_ALPHA);
            }
        }
        gx = gx.saturating_add(step);
    }

    // 2. Horizontal dashed grid lines (y = step, 2*step, ...)
    let mut gy = step;
    while gy < height {
        for x in 0..width {
            if (x % 10) < 6 {
                blend_adaptive_grid_pixel(rgba, width, height, x, gy, LINE_ALPHA);
            }
        }
        gy = gy.saturating_add(step);
    }

    // 3. Intersection crosshairs (+)
    let mut iy = step;
    while iy < height {
        let mut ix = step;
        while ix < width {
            for d in -3i32..=3i32 {
                let cx = ix as i32 + d;
                if cx >= 0 && (cx as u32) < width {
                    blend_adaptive_grid_pixel(rgba, width, height, cx as u32, iy, CROSS_ALPHA);
                }
                let cy = iy as i32 + d;
                if cy >= 0 && (cy as u32) < height && d != 0 {
                    blend_adaptive_grid_pixel(rgba, width, height, ix, cy as u32, CROSS_ALPHA);
                }
            }
            ix = ix.saturating_add(step);
        }
        iy = iy.saturating_add(step);
    }

    // 4. Half-step edge ticks along all 4 borders
    let half = step / 2;
    let tick_len = 6u32.min(width / 4).min(height / 4);
    if half >= 10 && tick_len >= 2 {
        let mut tx = half;
        while tx < width {
            if !tx.is_multiple_of(step) {
                for dy in 0..tick_len {
                    blend_adaptive_grid_pixel(rgba, width, height, tx, dy, TICK_ALPHA);
                    blend_adaptive_grid_pixel(rgba, width, height, tx, height - 1 - dy, TICK_ALPHA);
                }
            }
            tx = tx.saturating_add(step);
        }
        let mut ty = half;
        while ty < height {
            if !ty.is_multiple_of(step) {
                for dx in 0..tick_len {
                    blend_adaptive_grid_pixel(rgba, width, height, dx, ty, TICK_ALPHA);
                    blend_adaptive_grid_pixel(rgba, width, height, width - 1 - dx, ty, TICK_ALPHA);
                }
            }
            ty = ty.saturating_add(step);
        }
    }

    // 5. High-contrast coordinate badges along edges
    let scale = if width.max(height) >= 750 && step >= 80 {
        2
    } else {
        1
    };
    let (_, sample_pill_h) = measure_number_pill(1000, scale);
    let (sample_pill_w, _) = measure_number_pill(height, scale);
    let margin = 2u32;
    let mirror_right = width >= 500;
    let mirror_bottom = height >= 500;

    // Top (and optional bottom) X labels
    let min_x_label_start = sample_pill_w + margin + 4;
    let max_x_label_end = if mirror_right {
        width.saturating_sub(sample_pill_w + margin + 4)
    } else {
        width.saturating_sub(margin)
    };
    let mut last_x_end = 0u32;
    let mut lx = step;
    while lx < width {
        let (pw, ph) = measure_number_pill(lx, scale);
        let px = lx.saturating_sub(pw / 2);
        if px >= min_x_label_start
            && px + pw <= max_x_label_end
            && px >= last_x_end.saturating_add(4)
        {
            draw_number_pill(rgba, width, height, px, margin, lx, scale);
            if mirror_bottom && height > ph + margin * 2 + sample_pill_h {
                let by = height.saturating_sub(ph + margin);
                draw_number_pill(rgba, width, height, px, by, lx, scale);
            }
            last_x_end = px + pw;
        }
        lx = lx.saturating_add(step);
    }

    // Left (and optional right) Y labels
    let min_y_label_start = sample_pill_h + margin + 4;
    let max_y_label_end = if mirror_bottom {
        height.saturating_sub(sample_pill_h + margin + 4)
    } else {
        height.saturating_sub(margin)
    };
    let mut last_y_end = 0u32;
    let mut ly = step;
    while ly < height {
        let (pw, ph) = measure_number_pill(ly, scale);
        let py = ly.saturating_sub(ph / 2);
        if py >= min_y_label_start
            && py + ph <= max_y_label_end
            && py >= last_y_end.saturating_add(4)
        {
            draw_number_pill(rgba, width, height, margin, py, ly, scale);
            if mirror_right && width > pw + margin * 2 + sample_pill_w {
                let rx = width.saturating_sub(pw + margin);
                draw_number_pill(rgba, width, height, rx, py, ly, scale);
            }
            last_y_end = py + ph;
        }
        ly = ly.saturating_add(step);
    }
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
        // Intersection at (100, 100) must be darkened toward deep blue (R < 150, B > R)
        assert!(
            light[idx] < 150,
            "Expected dark blue on light bg, got {:?}",
            &light[idx..idx + 4]
        );
        assert!(light[idx + 2] > light[idx]);

        // Unmarked interior pixel (53, 53) must stay untouched
        let untouched = (53 * 300 + 53) * 4;
        assert_eq!(&dark[untouched..untouched + 4], &[30, 30, 30, 255]);
        assert_eq!(&light[untouched..untouched + 4], &[245, 245, 245, 255]);
    }
}
