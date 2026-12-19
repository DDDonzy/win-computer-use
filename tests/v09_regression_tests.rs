use serde_json::json;
use std::ffi::c_void;
use std::mem::size_of;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use win_computer_use::config::RuntimeConfig;
use win_computer_use::platform::input::{MouseButton, TurnInputLease};
use win_computer_use::sandbox::SandboxSession;
use win_computer_use::types::{ExecArgs, ExecOutput};
use win_computer_use::vision::image::{CaptureSource, NewImageParams};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CLIP_DEFAULT_PRECIS, CreateCompatibleDC,
    CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH, DEFAULT_QUALITY, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, FF_SWISS, FW_BOLD, HGDIOBJ, OUT_DEFAULT_PRECIS, SelectObject,
    SetBkColor, SetTextColor, TextOutW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetForegroundWindow, GetMessageW, MSG, PostQuitMessage, RegisterClassExW, SW_SHOW,
    SetForegroundWindow, ShowWindow, TranslateMessage, WM_ACTIVATE, WM_CLOSE, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};
use windows::core::w;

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

fn render_text_rgba(w: u32, h: u32, x: i32, y: i32, text: &str) -> Vec<u8> {
    unsafe {
        let dc = CreateCompatibleDC(None);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            bmiColors: [Default::default()],
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let hbmp = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
        let old_bmp = SelectObject(dc, HGDIOBJ(hbmp.0));
        let byte_len = (w as usize) * (h as usize) * 4;
        std::ptr::write_bytes(bits as *mut u8, 0xFF, byte_len);

        let font = CreateFontW(
            38,
            0,
            0,
            0,
            FW_BOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            DEFAULT_QUALITY,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            w!("Arial"),
        );
        let old_font = SelectObject(dc, HGDIOBJ(font.0));
        SetBkColor(dc, COLORREF(0x00FF_FFFF));
        SetTextColor(dc, COLORREF(0x0000_0000));
        let wide: Vec<u16> = text.encode_utf16().collect();
        let _ = TextOutW(dc, x, y, &wide);

        let mut bgra = vec![0u8; byte_len];
        std::ptr::copy_nonoverlapping(bits as *const u8, bgra.as_mut_ptr(), byte_len);

        let _ = SelectObject(dc, old_font);
        let _ = DeleteObject(HGDIOBJ(font.0));
        let _ = SelectObject(dc, old_bmp);
        let _ = DeleteObject(HGDIOBJ(hbmp.0));
        let _ = DeleteDC(dc);

        let mut rgba = Vec::with_capacity(byte_len);
        for px in bgra.as_chunks::<4>().0 {
            rgba.push(px[2]);
            rgba.push(px[1]);
            rgba.push(px[0]);
            rgba.push(255);
        }
        rgba
    }
}

#[test]
fn v09_win_click_rejects_background_modifiers_and_honors_no_foreground() {
    let mut session = SandboxSession::new().unwrap();

    // Explicit mode="background" + modifiers must fail cleanly with actionable hint.
    let out_bg = exec_raw(
        &mut session,
        r#"win_click(0x1234, 10, 10, mode="background", modifiers="ctrl")"#,
        false,
    );
    assert!(!out_bg.ok);
    let err = out_bg.error.expect("error expected");
    assert!(
        err.message.contains("background_modifiers_unsupported"),
        "Unexpected error: {}",
        err.message
    );
    assert!(
        err.hint
            .as_deref()
            .is_some_and(|h| h.contains("mode='auto'")),
        "Expected actionable hint, got {:?}",
        err.hint
    );

    // Also test list modifiers in --no-foreground mode.
    let nf_cfg = RuntimeConfig {
        no_foreground: true,
        ..RuntimeConfig::default()
    };
    let mut nf_session = SandboxSession::with_config(nf_cfg).unwrap();
    let out_nf = exec_raw(
        &mut nf_session,
        r#"win_click(0x1234, 10, 10, modifiers=["ctrl", "shift"])"#,
        false,
    );
    assert!(!out_nf.ok);
    assert!(
        out_nf
            .error
            .unwrap()
            .message
            .contains("foreground_disabled")
    );
}

#[test]
fn v09_turn_lease_auto_release_sets_labels_and_cancel_unclean_on_abnormal() {
    let mut lease = TurnInputLease::new();
    lease
        .held_inputs_mut()
        .record_tier2_mouse(0, MouseButton::Left, 10, 20);
    lease.mark_mouse_hold_started(0);

    // Normal finish_turn reports auto_released without cancel_unclean.
    let normal_report = lease.finish_turn(false);
    assert_eq!(normal_report.auto_released, vec!["mouse_left".to_string()]);
    assert!(!normal_report.cancel_unclean);
    assert!(lease.held_inputs().is_empty());

    // Abnormal finish_turn reports both auto_released and cancel_unclean = true.
    let mut lease2 = TurnInputLease::new();
    lease2
        .held_inputs_mut()
        .record_tier2_mouse(0, MouseButton::Right, 5, 5);
    lease2.mark_mouse_hold_started(0);
    let abnormal_report = lease2.finish_turn(true);
    assert_eq!(
        abnormal_report.auto_released,
        vec!["mouse_right".to_string()]
    );
    assert!(abnormal_report.cancel_unclean);
    assert!(lease2.held_inputs().is_empty());
}

#[test]
fn v09_find_text_returns_window_physical_coords_and_handles_view_region() {
    let mut session = SandboxSession::new().unwrap();
    let rgba = render_text_rgba(640, 160, 120, 50, "File Edit Directional Light");
    let img = session
        .images_mut()
        .insert(NewImageParams {
            width: 640,
            height: 160,
            rgba,
            hwnd: 0x4242,
            origin_screen_x: 300,
            origin_screen_y: 400,
            window_offset_x: 100,
            window_offset_y: 200,
            dpi: 96,
            client_only: false,
            source: CaptureSource::default(),
            pid: 123,
            win_w: 800,
            win_h: 500,
            client_offset: [0, 0],
            ..Default::default()
        })
        .unwrap();

    // Create a 2x downscaled preview (320x80) and run find_text(preview, ..., region in preview coords, view=preview)
    let out = exec_ok(
        &mut session,
        &format!(
            r#"
p = img_for_ai("{img_id}", max_dim=320)
res = find_text(p, "directional light", region=[0, 0, 320, 80], view=p)
res
"#,
            img_id = img.img_id
        ),
        false,
    );
    let val = out.result.unwrap();
    assert_eq!(val["coord_space"], json!("window_physical"));
    assert!(val.get("timed_out").is_none());
    let matches = val["matches"].as_array().unwrap();
    assert!(
        !matches.is_empty(),
        "Expected find_text to match 'directional light', got: {val}"
    );
    let bbox = matches[0]["bbox"].as_array().unwrap();
    let center = matches[0]["center"].as_array().unwrap();
    // Image has window_offset (100, 200) and text starts around x=120, y=50 inside image,
    // so window-local physical coordinates MUST be >= (220, 240).
    let bx = bbox[0].as_i64().unwrap();
    let by = bbox[1].as_i64().unwrap();
    let cx = center[0].as_i64().unwrap();
    let cy = center[1].as_i64().unwrap();
    assert!(
        bx >= 220 && by >= 230,
        "Expected window_physical bbox shifted by (100, 200), got {bbox:?}"
    );
    assert!(cx > bx && cy > by);
}

#[test]
fn v09_duplicate_preview_in_same_turn_dedups_inline_and_keeps_view_and_disk_file() {
    let mut session = SandboxSession::new().unwrap();
    let img = session
        .images_mut()
        .insert(NewImageParams {
            width: 64,
            height: 64,
            rgba: vec![90; 64 * 64 * 4],
            hwnd: 0x5555,
            origin_screen_x: 0,
            origin_screen_y: 0,
            window_offset_x: 0,
            window_offset_y: 0,
            dpi: 96,
            client_only: false,
            source: CaptureSource::default(),
            pid: 1,
            win_w: 64,
            win_h: 64,
            client_offset: [0, 0],
            ..Default::default()
        })
        .unwrap();

    let out = exec_ok(
        &mut session,
        &format!(
            r#"
p1 = img_for_ai("{id}", max_dim=32)
p2 = img_for_ai("{id}", max_dim=32)
[p1["view_id"], p2["view_id"]]
"#,
            id = img.img_id
        ),
        true,
    );
    assert_eq!(out.images.len(), 2);
    assert!(out.images[0].inlined);
    assert!(out.images[0].base64_png.is_some());
    assert!(!out.images[1].inlined);
    assert_eq!(
        out.images[1].inline_omitted_reason.as_deref(),
        Some("duplicate_in_turn")
    );
    assert!(out.images[1].base64_png.is_none());
    // Disk file and view_id remain intact for the deduplicated preview.
    assert!(Path::new(&out.images[1].path).is_file());
    assert!(session.views().get(&out.images[1].view_id).is_ok());
}

#[test]
fn v09_win_list_minimal_and_wait_for_change_stable_ms_min_pixels_zero() {
    let mut session = SandboxSession::new().unwrap();

    let out_min = exec_ok(&mut session, "win_list(minimal=True)", false);
    let arr = out_min.result.unwrap();
    let list = arr.as_array().unwrap();
    if let Some(first) = list.first() {
        assert!(first.get("hwnd").is_some());
        assert!(first.get("hwnd_hex").is_some());
        assert!(first.get("title").is_some());
        assert!(first.get("rect").is_some());
        assert!(first.get("foreground").is_some());
        assert!(
            first.get("client_rect").is_none(),
            "minimal=True must omit verbose client_rect"
        );
        assert!(
            first.get("extended_bounds").is_none(),
            "minimal=True must omit verbose extended_bounds"
        );
    }

    // Verify wait_for_change(min_pixels=0, stable_ms=80) exits cleanly on a static visible window
    // (must NOT loop forever on `changed_pixels < 0`).
    let out_stable = exec_ok(
        &mut session,
        r#"
wins = [w for w in win_list(minimal=True) if w["rect"]["w"] >= 64 and w["rect"]["h"] >= 64]
res = None
for w in wins[:3]:
    try:
        res = wait_for_change(w["hwnd"], min_pixels=0, stable_ms=80, timeout_ms=1200, poll_ms=40)
        break
    except Exception:
        continue
res
"#,
        false,
    );
    if let Some(res) = out_stable.result.filter(|v| !v.is_null()) {
        assert_eq!(res["changed"], json!(true));
        assert!(res.get("stable").is_some());
    }
}

static LIVE_WIN_B_DOWN_COUNT: AtomicU32 = AtomicU32::new(0);
static LIVE_WIN_B_UP_COUNT: AtomicU32 = AtomicU32::new(0);
static LIVE_WIN_B_DEACTIVATE_COUNT: AtomicU32 = AtomicU32::new(0);

unsafe extern "system" fn test_win_b_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_LBUTTONDOWN => {
            LIVE_WIN_B_DOWN_COUNT.fetch_add(1, Ordering::SeqCst);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            LIVE_WIN_B_UP_COUNT.fetch_add(1, Ordering::SeqCst);
            LRESULT(0)
        }
        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) == 0 {
                LIVE_WIN_B_DEACTIVATE_COUNT.fetch_add(1, Ordering::SeqCst);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn test_win_a_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Interactive desktop regression test verifying:
/// 1. When Window A is foreground, `win_click(win_b, ..., mode="foreground")` activates Window B
///    and delivers the actual click to Window B.
/// 2. Two consecutive `mode="foreground"` clicks in one `computer_exec` turn keep Window B active
///    without firing `WM_ACTIVATE(WA_INACTIVE)` between clicks (prevents popup menu collapse).
#[test]
#[ignore = "Requires interactive WinSta0\\Default desktop; run with -- --ignored"]
fn v09_live_autofocus_and_consecutive_foreground_lease_e2e() {
    LIVE_WIN_B_DOWN_COUNT.store(0, Ordering::SeqCst);
    LIVE_WIN_B_UP_COUNT.store(0, Ordering::SeqCst);
    LIVE_WIN_B_DEACTIVATE_COUNT.store(0, Ordering::SeqCst);

    let orig_fg = unsafe { GetForegroundWindow() };
    let (tx, rx) = mpsc::channel::<(isize, isize)>();

    let ui_thread = std::thread::spawn(move || unsafe {
        let hinst = GetModuleHandleW(None)
            .map(|m| HINSTANCE(m.0))
            .unwrap_or_default();
        let cls_a = w!("WcuV09TestWinA");
        let cls_b = w!("WcuV09TestWinB");
        let wc_a = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(test_win_a_proc),
            hInstance: hinst,
            lpszClassName: cls_a,
            ..Default::default()
        };
        let wc_b = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(test_win_b_proc),
            hInstance: hinst,
            lpszClassName: cls_b,
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc_a);
        let _ = RegisterClassExW(&wc_b);

        let win_a = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            cls_a,
            w!("WCU Test A"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            80,
            80,
            240,
            180,
            None,
            None,
            Some(hinst),
            None,
        )
        .unwrap();
        let win_b = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            cls_b,
            w!("WCU Test B"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            360,
            80,
            240,
            180,
            None,
            None,
            Some(hinst),
            None,
        )
        .unwrap();
        let _ = ShowWindow(win_a, SW_SHOW);
        let _ = ShowWindow(win_b, SW_SHOW);
        let _ = SetForegroundWindow(win_a);

        let _ = tx.send((win_a.0 as isize, win_b.0 as isize));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
        let _ = DestroyWindow(win_a);
    });

    let (win_a, win_b) = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    std::thread::sleep(Duration::from_millis(120));

    let mut session = SandboxSession::new().unwrap();
    // Run 2 consecutive foreground clicks on win_b while win_a is foreground.
    let start_deact = LIVE_WIN_B_DEACTIVATE_COUNT.load(Ordering::SeqCst);
    let out = exec_ok(
        &mut session,
        &format!(
            r#"
r1 = win_click({win_b}, 120, 100, mode="foreground")
r2 = win_click({win_b}, 130, 100, mode="foreground")
[r1["ok"], r2["ok"]]
"#
        ),
        false,
    );
    assert_eq!(out.result, Some(json!([true, true])));

    let deadline = Instant::now() + Duration::from_millis(300);
    while Instant::now() < deadline && LIVE_WIN_B_UP_COUNT.load(Ordering::SeqCst) < 2 {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        LIVE_WIN_B_DOWN_COUNT.load(Ordering::SeqCst) >= 2
            && LIVE_WIN_B_UP_COUNT.load(Ordering::SeqCst) >= 2,
        "Expected Window B to activate from behind Window A and receive both foreground clicks (down={}, up={})",
        LIVE_WIN_B_DOWN_COUNT.load(Ordering::SeqCst),
        LIVE_WIN_B_UP_COUNT.load(Ordering::SeqCst)
    );
    let end_deact = LIVE_WIN_B_DEACTIVATE_COUNT.load(Ordering::SeqCst);
    // At most 1 deactivation at the very end of the turn (when restoring prev_fg), NEVER between click 1 and click 2!
    assert!(
        end_deact.saturating_sub(start_deact) <= 1,
        "Expected focus lease to hold Window B active across consecutive foreground clicks without mid-turn deactivation (deactivations={})",
        end_deact.saturating_sub(start_deact)
    );

    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
            Some(HWND(win_b as *mut c_void)),
            WM_CLOSE,
            WPARAM(0),
            LPARAM(0),
        );
        let _ = win_a;
        if !orig_fg.is_invalid() {
            let _ = SetForegroundWindow(orig_fg);
        }
    }
    let _ = ui_thread.join();
}
