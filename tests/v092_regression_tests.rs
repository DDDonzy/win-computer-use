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
fn v092_img_for_ai_grid_overlay_preserves_stored_pixels_and_maps_coords() {
    let mut session = SandboxSession::new().unwrap();
    let img = session
        .images_mut()
        .insert(make_solid_image(1200, 900, [42, 45, 50, 255]))
        .unwrap();

    // 1. Default grid=False omits grid_step; grid=True auto-selects 100px for 960x720; grid=50 sets 50px.
    let out = exec_ok(
        &mut session,
        &format!(
            r#"
p_plain = img_for_ai("{id}", max_dim=960)
p_auto  = img_for_ai("{id}", max_dim=960, grid=True)
p_50    = img_for_ai("{id}", max_dim=400, grid=50)
px_after = img_pixel("{id}", 100, 100)
{{"plain": p_plain, "auto": p_auto, "step50": p_50, "px": px_after}}
"#,
            id = img.img_id
        ),
        true,
    );

    let val = out.result.unwrap();
    assert!(
        val["plain"].get("grid_step").is_none(),
        "grid=False must omit grid_step"
    );
    assert_eq!(val["auto"]["grid_step"], json!(100));
    assert_eq!(val["step50"]["grid_step"], json!(50));

    // Stored 1:1 image pixels MUST remain untouched by preview grid rendering.
    assert_eq!(val["px"], json!([42, 45, 50, 255]));

    // Dimensions are NEVER padded/expanded by grid overlay so view=p mapping stays 1:1.
    assert_eq!(val["plain"]["width"], val["auto"]["width"]);
    assert_eq!(val["plain"]["height"], val["auto"]["height"]);
    assert_eq!(val["auto"]["width"], json!(960));
    assert_eq!(val["auto"]["height"], json!(720));

    // Plain vs gridded previews produce distinct encoded bytes (not falsely deduplicated).
    assert_eq!(out.images.len(), 3);
    assert!(out.images[0].inlined);
    assert!(out.images[1].inlined);
    assert!(out.images[2].inlined);
    assert_ne!(out.images[0].base64_png, out.images[1].base64_png);
    assert_eq!(out.images[0].grid_step, None);
    assert_eq!(out.images[1].grid_step, Some(100));
    assert_eq!(out.images[2].grid_step, Some(50));
    assert!(Path::new(&out.images[1].path).is_file());

    // Exact view=p coordinate inverse mapping on gridded preview (960x720 -> 1200x900).
    let view_id = val["auto"]["view_id"].as_str().unwrap();
    let [phys_x, phys_y] = session
        .views()
        .view_to_physical(view_id, 480.0, 360.0)
        .unwrap();
    assert!((phys_x - 600).abs() <= 1, "Expected ~600, got {phys_x}");
    assert!((phys_y - 450).abs() <= 1, "Expected ~450, got {phys_y}");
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

    // help() exposes grid on snap/img_for_ai and sticky on win_focus.
    let h = exec_ok(
        &mut session,
        r#"[help("snap")["signature"], help("img_for_ai")["signature"], help("win_focus")["signature"]]"#,
        false,
    );
    let sigs = h.result.unwrap();
    assert!(sigs[0].as_str().unwrap().contains("grid=False"));
    assert!(sigs[1].as_str().unwrap().contains("grid=False"));
    assert!(sigs[2].as_str().unwrap().contains("sticky=True"));
}
