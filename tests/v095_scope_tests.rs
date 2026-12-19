use serde_json::json;
use win_computer_use::config::RuntimeConfig;
use win_computer_use::sandbox::SandboxSession;
use win_computer_use::sandbox::bindings::map_preview_point_unclamped;
use win_computer_use::types::{ActionScope, CaptureSource, ExecArgs, ExecOutput};
use win_computer_use::vision::image::NewImageParams;

fn exec_raw(session: &mut SandboxSession, code: &str, return_image: bool) -> ExecOutput {
    session
        .exec(ExecArgs {
            code: code.to_string(),
            timeout_ms: 10_000,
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

#[test]
fn v095_action_scope_parsing_and_help_signatures() {
    assert_eq!(ActionScope::parse("").unwrap(), ActionScope::Window);
    assert_eq!(ActionScope::parse("window").unwrap(), ActionScope::Window);
    assert_eq!(ActionScope::parse("SCREEN").unwrap(), ActionScope::Screen);
    assert_eq!(
        ActionScope::parse("monitor").unwrap_err().code,
        "invalid_argument"
    );

    let mut session = SandboxSession::new().unwrap();
    for fn_name in [
        "snap",
        "win_capture",
        "win_click",
        "click_text",
        "win_mouse",
        "win_drag",
        "win_scroll",
    ] {
        let out = exec_ok(&mut session, &format!(r#"help("{fn_name}")"#), false);
        let val = out.result.unwrap();
        let params = val["params"].as_array().unwrap();
        let scope_param = params
            .iter()
            .find(|p| p["name"] == "scope")
            .unwrap_or_else(|| panic!("Expected 'scope' param in help('{fn_name}')"));
        assert_eq!(scope_param["default"], json!("window"));
        assert_eq!(scope_param["required"], json!(false));
    }
}

#[test]
fn v095_window_scope_guardrails_and_screen_scope_hint() {
    let mut session = SandboxSession::new().unwrap();

    // Missing hwnd under default scope='window' returns clear invalid_arg mentioning scope='screen'.
    for code in [
        "snap()",
        "win_capture()",
        "win_click(None, 10, 10)",
        "win_mouse(None, 10, 10)",
        "win_drag(None, 1, 2, 3, 4)",
        "win_scroll(None, 10, 10)",
        r#"click_text(None, "OK")"#,
    ] {
        let out = exec_raw(&mut session, code, false);
        assert!(
            !out.ok,
            "Expected {code} to fail without hwnd in window scope"
        );
        let err = out.error.as_ref().unwrap();
        assert!(
            err.message.contains("scope='screen'"),
            "Expected scope='screen' guidance for {code}, got: {}",
            err.message
        );
    }

    // client_only=True is rejected for scope='screen'.
    let out = exec_raw(
        &mut session,
        r#"win_capture(scope="screen", client_only=True)"#,
        false,
    );
    assert!(!out.ok);
    assert!(out.error.unwrap().message.contains("client_only"));

    // Invalid scope string is rejected.
    let out = exec_raw(&mut session, r#"snap(scope="invalid")"#, false);
    assert!(!out.ok);
    assert!(out.error.unwrap().message.contains("Invalid scope"));
}

#[test]
fn v095_no_foreground_and_read_only_guard_screen_scope_actions() {
    let mut no_fg = SandboxSession::with_config(RuntimeConfig {
        no_foreground: true,
        ..Default::default()
    })
    .unwrap();
    for code in [
        r#"win_click(None, 10, 10, scope="screen")"#,
        r#"win_mouse(None, 10, 10, action="move", scope="screen")"#,
        r#"win_drag(None, 10, 10, 20, 20, scope="screen")"#,
        r#"win_scroll(None, 10, 10, scope="screen")"#,
        r#"click_text(None, "OK", scope="screen")"#,
    ] {
        let out = exec_raw(&mut no_fg, code, false);
        assert!(!out.ok, "Expected {code} to fail under --no-foreground");
        assert!(
            out.error
                .as_ref()
                .unwrap()
                .message
                .contains("foreground_disabled"),
            "Expected foreground_disabled for {code}, got: {:?}",
            out.error
        );
    }

    let mut ro = SandboxSession::with_config(RuntimeConfig {
        read_only: true,
        ..Default::default()
    })
    .unwrap();
    for code in [
        r#"win_click(None, 10, 10, scope="screen")"#,
        r#"win_mouse(None, 10, 10, scope="screen")"#,
        r#"win_drag(None, 10, 10, 20, 20, scope="screen")"#,
    ] {
        let out = exec_raw(&mut ro, code, false);
        assert!(!out.ok, "Expected {code} to fail under --read-only");
        assert!(
            out.error
                .as_ref()
                .unwrap()
                .message
                .contains("read_only_mode"),
            "Expected read_only_mode for {code}, got: {:?}",
            out.error
        );
    }
}

#[test]
fn v095_unclamped_preview_extrapolation_and_secondary_monitor_screen_view() {
    let mut session = SandboxSession::new().unwrap();

    // 1. Window preview: 1882x1181 downscaled to 915x574 (matches the GPUI tear-off scenario).
    let win_img = session
        .images_mut()
        .insert(NewImageParams {
            width: 1882,
            height: 1181,
            rgba: vec![40; 1882 * 1181 * 4],
            hwnd: 0x1d08ec,
            origin_screen_x: 979,
            origin_screen_y: 454,
            window_offset_x: 0,
            window_offset_y: 0,
            dpi: 144,
            client_only: false,
            source: CaptureSource::new("wgc", true),
            pid: 555,
            win_w: 1882,
            win_h: 1181,
            client_offset: [0, 0],
            scope: ActionScope::Window,
        })
        .unwrap();

    let out = exec_ok(
        &mut session,
        &format!(r#"img_for_ai("{}", max_dim=960)"#, win_img.img_id),
        false,
    );
    let p_win = out.result.unwrap();
    assert_eq!(p_win["scope"], json!("window"));
    assert!(p_win.get("screen_origin").is_none());
    let win_vid = p_win["view_id"].as_str().unwrap().to_string();

    // Negative preview X (-120, 140) extrapolates cleanly to negative window-local physical X
    // without clamping to 0 or raising out_of_bounds.
    let pv_win = session.views().get(&win_vid).unwrap();
    let (phys_x, phys_y) = map_preview_point_unclamped(pv_win, -120.0, 140.0).unwrap();
    assert!(
        phys_x < -200 && phys_x > -280,
        "Expected extrapolated phys_x around -246, got {phys_x}"
    );
    assert!(
        phys_y > 260 && phys_y < 320,
        "Expected phys_y around 288, got {phys_y}"
    );

    // Beyond-right preview X extrapolates cleanly past win_w.
    let (right_x, _) =
        map_preview_point_unclamped(pv_win, (pv_win.out_w as f64) + 100.0, 50.0).unwrap();
    assert!(
        right_x > 2050,
        "Expected extrapolated right_x past 1882, got {right_x}"
    );

    // 2. Screen preview on a secondary monitor at negative virtual-desktop X (-1920, 0).
    let scr_img = session
        .images_mut()
        .insert(NewImageParams {
            width: 1920,
            height: 1080,
            rgba: vec![60; 1920 * 1080 * 4],
            hwnd: 0,
            origin_screen_x: -1920,
            origin_screen_y: 0,
            window_offset_x: 0,
            window_offset_y: 0,
            dpi: 96,
            client_only: false,
            source: CaptureSource::new("wgc", false),
            pid: 0,
            win_w: 1920,
            win_h: 1080,
            client_offset: [0, 0],
            scope: ActionScope::Screen,
        })
        .unwrap();

    // Full monitor preview (ruler=False, grid=False for exact 960x540 -> 2x scale check).
    let out_scr = exec_ok(
        &mut session,
        &format!(
            r#"img_for_ai("{}", max_dim=960, grid=False, ruler=False)"#,
            scr_img.img_id
        ),
        false,
    );
    let p_scr = out_scr.result.unwrap();
    assert_eq!(p_scr["scope"], json!("screen"));
    assert_eq!(p_scr["screen_origin"], json!([-1920, 0]));
    let scr_vid = p_scr["view_id"].as_str().unwrap().to_string();
    let pv_scr = session.views().get(&scr_vid).unwrap();
    assert_eq!(pv_scr.base_screen_x, -1920);
    assert_eq!(pv_scr.base_screen_y, 0);
    let (rel_x, rel_y) = map_preview_point_unclamped(pv_scr, 480.0, 270.0).unwrap();
    // Pixel-center mapping: ((480 + 0.5) * 2.0 - 0.5).round() = 961, ((270 + 0.5) * 2.0 - 0.5).round() = 541.
    assert_eq!(pv_scr.base_screen_x + rel_x, -1920 + 961);
    assert_eq!(pv_scr.base_screen_y + rel_y, 541);

    // Cropped region inside the secondary monitor preserves screen_origin accurately.
    let out_crop = exec_ok(
        &mut session,
        &format!(
            r#"img_for_ai("{}", region=[100, 50, 400, 300], max_dim=400, grid=False, ruler=False)"#,
            scr_img.img_id
        ),
        false,
    );
    let p_crop = out_crop.result.unwrap();
    assert_eq!(p_crop["scope"], json!("screen"));
    assert_eq!(p_crop["screen_origin"], json!([-1820, 50]));
    let crop_vid = p_crop["view_id"].as_str().unwrap().to_string();
    let pv_crop = session.views().get(&crop_vid).unwrap();
    let (crop_rel_x, crop_rel_y) = map_preview_point_unclamped(pv_crop, 0.0, 0.0).unwrap();
    assert_eq!(pv_crop.base_screen_x + crop_rel_x, -1820);
    assert_eq!(pv_crop.base_screen_y + crop_rel_y, 50);
}

#[test]
fn v095_live_full_screen_snap_and_zoom() {
    let mut session = SandboxSession::new().unwrap();
    let out = exec_ok(
        &mut session,
        r#"
s = snap(scope="screen", max_dim=640)
z = snap(region=[0, 0, 200, 150], view=s, max_dim=400, scope="screen")
{"full": s, "zoom": z}
"#,
        true,
    );
    let val = out.result.unwrap();
    let full = &val["full"];
    let zoom = &val["zoom"];

    assert_eq!(full["scope"], json!("screen"));
    assert_eq!(full["hwnd"], json!("0x0"));
    assert!(full["screen_origin"].is_array());
    assert!(full["width"].as_u64().unwrap() > 0);
    assert!(full["height"].as_u64().unwrap() > 0);
    assert_eq!(full["ruler_margin"], json!([45, 25]));
    assert!(std::path::Path::new(full["path"].as_str().unwrap()).exists());

    assert_eq!(zoom["scope"], json!("screen"));
    assert!(zoom["width"].as_u64().unwrap() > 0);
    assert!(zoom["height"].as_u64().unwrap() > 0);
    assert!(std::path::Path::new(zoom["path"].as_str().unwrap()).exists());
}
