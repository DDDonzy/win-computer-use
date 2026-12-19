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
        ..Default::default()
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
    // Python preview dict omits turn-end MCP attachment fields (`inlined`, `inline_omitted_reason`).
    assert!(
        val["default"].get("inlined").is_none(),
        "snap/img_for_ai Python dict must omit misleading 'inlined' field, got: {}",
        val["default"]
    );
    assert!(val["default"].get("inline_omitted_reason").is_none());
    assert!(val["plain"].get("inlined").is_none());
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

    // help() exposes grid=True, ruler=True on snap/img_for_ai, sticky=True + idempotent note on win_focus,
    // and cached UIA state fields (toggle_state, selected, expanded) on ui_tree.
    let h = exec_ok(
        &mut session,
        r#"[help("snap"), help("img_for_ai"), help("win_focus"), help("ui_tree")]"#,
        false,
    );
    let specs = h.result.unwrap();
    assert!(
        specs[0]["signature"]
            .as_str()
            .unwrap()
            .contains("grid=True, ruler=True")
    );
    assert!(
        !specs[0]["returns"].as_str().unwrap().contains("inlined"),
        "snap returns doc must not advertise misleading inlined field"
    );
    assert!(
        specs[1]["signature"]
            .as_str()
            .unwrap()
            .contains("grid=True, ruler=True")
    );
    assert!(
        !specs[1]["returns"].as_str().unwrap().contains("inlined"),
        "img_for_ai returns doc must not advertise misleading inlined field"
    );
    assert!(
        specs[2]["signature"]
            .as_str()
            .unwrap()
            .contains("sticky=True")
    );
    assert!(
        specs[2]["summary"]
            .as_str()
            .unwrap()
            .contains("already closed")
    );
    let ui_tree_ret = specs[3]["returns"].as_str().unwrap();
    assert!(ui_tree_ret.contains("toggle_state"));
    assert!(ui_tree_ret.contains("selected"));
    assert!(ui_tree_ret.contains("expanded"));
}

#[test]
fn v093_win_focus_sticky_false_is_idempotent_on_closed_windows_while_sticky_true_errors() {
    let mut session = SandboxSession::new().unwrap();

    // Closed/invalid HWND with sticky=False must NOT raise [window_closed]; returns False cleanly.
    let out_closed = exec_ok(
        &mut session,
        r#"[win_focus(0x12345678, sticky=False), win_focus(0, sticky=False)]"#,
        false,
    );
    assert_eq!(out_closed.result.unwrap(), json!([false, false]));

    // Explicit sticky=True (or omitted default) on closed HWND still raises [window_closed].
    let err_default = exec_raw(&mut session, "win_focus(0x12345678)", false);
    assert!(!err_default.ok);
    assert!(err_default.error.unwrap().message.contains("window_closed"));

    let err_sticky_true = exec_raw(&mut session, "win_focus(0x12345678, sticky=True)", false);
    assert!(!err_sticky_true.ok);
    assert!(
        err_sticky_true
            .error
            .unwrap()
            .message
            .contains("window_closed")
    );
}

#[test]
fn v093_ui_tree_reads_real_win32_checkbox_and_radio_states_via_cache() {
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::sync::mpsc;
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, MSG,
        PostMessageW, PostQuitMessage, RegisterClassExW, SendMessageW, TranslateMessage, WM_CLOSE,
        WNDCLASSEXW, WS_CHILD, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };
    use windows::core::w;

    const BS_AUTOCHECKBOX: u32 = 0x0003;
    const BS_AUTORADIOBUTTON: u32 = 0x0009;
    const BM_SETCHECK: u32 = 0x00F1;
    const BST_CHECKED: usize = 1;

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe {
            if msg == WM_CLOSE {
                let _ = DestroyWindow(hwnd);
                PostQuitMessage(0);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }

    let (tx, rx) = mpsc::channel::<isize>();
    let ui_thread = std::thread::spawn(move || unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        let class_name = w!("WcuUiaStateTestWindow");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst,
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class_name,
            w!("UIA State Probe"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            -3000,
            -3000,
            320,
            220,
            None,
            None,
            Some(hinst),
            None,
        )
        .unwrap();

        let cb_on = CreateWindowExW(
            Default::default(),
            w!("BUTTON"),
            w!("Enable Auto Save"),
            WS_CHILD
                | WS_VISIBLE
                | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_AUTOCHECKBOX),
            10,
            10,
            180,
            24,
            Some(hwnd),
            None,
            Some(hinst),
            None,
        )
        .unwrap();
        let _ = SendMessageW(
            cb_on,
            BM_SETCHECK,
            Some(WPARAM(BST_CHECKED)),
            Some(LPARAM(0)),
        );

        let _cb_off = CreateWindowExW(
            Default::default(),
            w!("BUTTON"),
            w!("Enable Telemetry"),
            WS_CHILD
                | WS_VISIBLE
                | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_AUTOCHECKBOX),
            10,
            40,
            180,
            24,
            Some(hwnd),
            None,
            Some(hinst),
            None,
        )
        .unwrap();

        let rb_sel = CreateWindowExW(
            Default::default(),
            w!("BUTTON"),
            w!("Dark Theme"),
            WS_CHILD
                | WS_VISIBLE
                | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_AUTORADIOBUTTON),
            10,
            80,
            180,
            24,
            Some(hwnd),
            None,
            Some(hinst),
            None,
        )
        .unwrap();
        let _ = SendMessageW(
            rb_sel,
            BM_SETCHECK,
            Some(WPARAM(BST_CHECKED)),
            Some(LPARAM(0)),
        );

        let _rb_unsel = CreateWindowExW(
            Default::default(),
            w!("BUTTON"),
            w!("Light Theme"),
            WS_CHILD
                | WS_VISIBLE
                | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_AUTORADIOBUTTON),
            10,
            110,
            180,
            24,
            Some(hwnd),
            None,
            Some(hinst),
            None,
        )
        .unwrap();

        tx.send(hwnd.0 as isize).unwrap();

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });

    let hwnd_val = rx.recv().unwrap();
    let mut session = SandboxSession::new().unwrap();
    let out = exec_ok(
        &mut session,
        &format!("ui_tree({hwnd_val}, interactive_only=True)"),
        false,
    );
    unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd_val as *mut c_void)),
            WM_CLOSE,
            WPARAM(0),
            LPARAM(0),
        );
    }
    ui_thread.join().unwrap();

    let nodes = out.result.unwrap();
    let arr = nodes.as_array().expect("ui_tree must return list");
    let find = |name: &str| {
        arr.iter()
            .find(|n| n.get("name").and_then(|v| v.as_str()) == Some(name))
            .unwrap_or_else(|| panic!("Missing UIA control '{name}' in {arr:?}"))
    };

    assert_eq!(find("Enable Auto Save")["toggle_state"], json!("on"));
    assert_eq!(find("Enable Telemetry")["toggle_state"], json!("off"));
    assert_eq!(find("Dark Theme")["selected"], json!(true));
    assert_eq!(find("Light Theme")["selected"], json!(false));
    assert!(find("Enable Auto Save").get("selected").is_none());
    assert!(find("Dark Theme").get("toggle_state").is_none());
}
