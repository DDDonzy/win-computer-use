use serde_json::json;
use std::path::Path;
use win_computer_use::sandbox::SandboxSession;
use win_computer_use::types::{ExecArgs, ExecOutput};
use win_computer_use::vision::image::{CaptureSource, NewImageParams};

fn exec_raw(session: &mut SandboxSession, code: &str, return_image: bool) -> ExecOutput {
    session
        .exec(ExecArgs {
            code: code.to_string(),
            timeout_ms: 8_000,
            return_image,
            reset_session: false,
        })
        .expect("SandboxSession::exec should not fail at transport level")
}

fn exec_ok(session: &mut SandboxSession, code: &str, return_image: bool) -> ExecOutput {
    let out = exec_raw(session, code, return_image);
    assert!(
        out.ok,
        "Expected Python execution to succeed, got error: {:?}",
        out.error
    );
    out
}

fn make_solid_image(w: u32, h: u32, rgba_px: [u8; 4]) -> NewImageParams {
    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for _ in 0..(w * h) {
        rgba.extend_from_slice(&rgba_px);
    }
    NewImageParams {
        width: w,
        height: h,
        rgba,
        hwnd: 0x7777,
        origin_screen_x: 0,
        origin_screen_y: 0,
        window_offset_x: 0,
        window_offset_y: 0,
        dpi: 144,
        client_only: false,
        source: CaptureSource::default(),
        pid: 42,
        win_w: w,
        win_h: h,
        client_offset: [0, 0],
    }
}

#[test]
fn v092_img_for_ai_grid_and_outer_ruler_defaults_and_coord_mapping() {
    let mut session = SandboxSession::new().unwrap();
    let img = session
        .images_mut()
        .insert(make_solid_image(1200, 900, [42, 45, 50, 255]))
        .unwrap();

    // 1. Default enables BOTH grid=True and ruler=True; test all 4 combinations + custom step.
    let out = exec_ok(
        &mut session,
        &format!(
            r#"
p_default    = img_for_ai("{id}", max_dim=960)
p_ruler_only = img_for_ai("{id}", max_dim=960, grid=False)
p_grid_only  = img_for_ai("{id}", max_dim=960, ruler=False)
p_plain      = img_for_ai("{id}", max_dim=960, grid=False, ruler=False)
px_after     = img_pixel("{id}", 100, 100)
{{"default": p_default, "ruler_only": p_ruler_only, "grid_only": p_grid_only, "plain": p_plain, "px": px_after}}
"#,
            id = img.img_id
        ),
        true,
    );

    let val = out.result.unwrap();

    // Default: both grid and bottom+right outer ruler ON, total dims <= max_dim=960.
    assert_eq!(val["default"]["grid_step"], json!(100));
    assert_eq!(val["default"]["ruler_step"], json!(100));
    let margin = val["default"]["ruler_margin"].as_array().unwrap();
    let r_right = margin[0].as_u64().unwrap();
    let r_bottom = margin[1].as_u64().unwrap();
    assert!(r_right > 0 && r_bottom > 0);
    let total_w = val["default"]["width"].as_u64().unwrap();
    let total_h = val["default"]["height"].as_u64().unwrap();
    assert!(total_w <= 960 && total_h <= 960);
    let content_w = total_w - r_right;
    let content_h = total_h - r_bottom;
    assert!(content_w > 800 && content_h > 600);

    // Ruler-only: interior grid disabled, outer ruler still active.
    assert!(val["ruler_only"].get("grid_step").is_none());
    assert_eq!(val["ruler_only"]["ruler_step"], json!(100));
    assert_eq!(
        val["ruler_only"]["ruler_margin"],
        json!([r_right, r_bottom])
    );
    assert_eq!(val["ruler_only"]["width"], json!(total_w));
    assert_eq!(val["ruler_only"]["height"], json!(total_h));

    // Grid-only: interior grid active, no outer ruler margin added.
    assert_eq!(val["grid_only"]["grid_step"], json!(100));
    assert!(val["grid_only"].get("ruler_step").is_none());
    assert!(val["grid_only"].get("ruler_margin").is_none());
    assert_eq!(val["grid_only"]["width"], json!(960));
    assert_eq!(val["grid_only"]["height"], json!(720));

    // Plain: both disabled.
    assert!(val["plain"].get("grid_step").is_none());
    assert!(val["plain"].get("ruler_step").is_none());
    assert!(val["plain"].get("ruler_margin").is_none());
    assert_eq!(val["plain"]["width"], json!(960));
    assert_eq!(val["plain"]["height"], json!(720));

    // Stored 1:1 image pixels MUST remain untouched by preview grid/ruler rendering.
    assert_eq!(val["px"], json!([42, 45, 50, 255]));

    // All 4 previews produce distinct encoded bytes (not falsely deduplicated).
    assert_eq!(out.images.len(), 4);
    for preview in &out.images {
        assert!(preview.inlined);
        assert!(Path::new(&preview.path).is_file());
    }
    assert_ne!(out.images[0].base64_png, out.images[1].base64_png);
    assert_ne!(out.images[0].base64_png, out.images[2].base64_png);
    assert_ne!(out.images[0].base64_png, out.images[3].base64_png);

    // Exact view=p inverse mapping on default outer-ruler preview:
    // Center of content region maps back to exact center (600, 450) of 1200x900 window,
    // AND normalized-ratio * exported width/height yields the exact same coordinate!
    let view_id = val["default"]["view_id"].as_str().unwrap();
    let cx = (content_w as f64) / 2.0;
    let cy = (content_h as f64) / 2.0;
    let norm_x_times_total = (cx / (total_w as f64)) * (total_w as f64);
    let norm_y_times_total = (cy / (total_h as f64)) * (total_h as f64);
    let [phys_x, phys_y] = session
        .views()
        .view_to_physical(view_id, norm_x_times_total, norm_y_times_total)
        .unwrap();
    assert!((phys_x - 600).abs() <= 1, "Expected ~600, got {phys_x}");
    assert!((phys_y - 450).abs() <= 1, "Expected ~450, got {phys_y}");

    // Passing full exported image bounds [0, 0, total_w, total_h] clamps cleanly to full window.
    let full_rect = session
        .views()
        .view_rect_to_physical(
            view_id,
            Some(0x7777),
            Some(win_computer_use::types::Rect::new(
                0,
                0,
                total_w as u32,
                total_h as u32,
            )),
        )
        .unwrap();
    assert_eq!(full_rect.x, 0);
    assert_eq!(full_rect.y, 0);
    assert_eq!(full_rect.w, 1200);
    assert_eq!(full_rect.h, 900);

    // Custom grid step also drives ruler step when ruler=True.
    let out_step = exec_ok(
        &mut session,
        &format!(
            r#"img_for_ai("{id}", max_dim=400, grid=50)"#,
            id = img.img_id
        ),
        false,
    );
    let step_val = out_step.result.unwrap();
    assert_eq!(step_val["grid_step"], json!(50));
    assert_eq!(step_val["ruler_step"], json!(50));
    assert!(step_val["ruler_margin"].is_array());
}

#[test]
fn v092_grid_rejects_invalid_spacing_and_exposes_new_params_in_help() {
    let mut session = SandboxSession::new().unwrap();
    let img = session
        .images_mut()
        .insert(make_solid_image(300, 300, [240, 240, 240, 255]))
        .unwrap();

    // Spacing < 20 must fail cleanly with invalid_arg.
    let err_small = exec_raw(
        &mut session,
        &format!(r#"img_for_ai("{}", grid=10)"#, img.img_id),
        false,
    );
    assert!(!err_small.ok);
    assert!(
        err_small
            .error
            .unwrap()
            .message
            .contains("between 20 and 2000")
    );

    // Non-bool/non-int grid must fail cleanly.
    let err_str = exec_raw(
        &mut session,
        &format!(r#"img_for_ai("{}", grid="100")"#, img.img_id),
        false,
    );
    assert!(!err_str.ok);
    assert!(
        err_str
            .error
            .unwrap()
            .message
            .contains("bool or integer spacing")
    );

    // Non-bool ruler must fail cleanly.
    let err_ruler = exec_raw(
        &mut session,
        &format!(r#"img_for_ai("{}", ruler=100)"#, img.img_id),
        false,
    );
    assert!(!err_ruler.ok);
    assert!(err_ruler.error.unwrap().message.contains("must be a bool"));

    // help() exposes grid=True, ruler=True on snap/img_for_ai and sticky=True on win_focus.
    let h = exec_ok(
        &mut session,
        r#"[help("snap")["signature"], help("img_for_ai")["signature"], help("win_focus")["signature"]]"#,
        false,
    );
    let sigs = h.result.unwrap();
    assert!(sigs[0].as_str().unwrap().contains("grid=True, ruler=True"));
    assert!(sigs[1].as_str().unwrap().contains("grid=True, ruler=True"));
    assert!(sigs[2].as_str().unwrap().contains("sticky=True"));
}
