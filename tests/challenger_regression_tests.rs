use serde_json::{Value, json};
use std::io::Cursor;
use win_computer_use::image_store::{
    ImageRegistry, MAX_IMAGE_HANDLES, MAX_PREVIEW_VIEWS, NewImageParams, ViewRegistry, img_crop,
    img_for_ai,
};
use win_computer_use::input::parse_key_chord;
use win_computer_use::mcp::{DefaultMcpBackend, McpServer};
use win_computer_use::sandbox::SandboxSession;
use win_computer_use::types::{ExecArgs, Rect};
use win_computer_use::vision::{img_diff, img_find_color, img_pixel, img_scan_bounds, img_size};

fn make_solid(w: u32, h: u32, rgba_px: [u8; 4], win_off_x: i32, win_off_y: i32) -> NewImageParams {
    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for _ in 0..(w * h) {
        rgba.extend_from_slice(&rgba_px);
    }
    NewImageParams {
        width: w,
        height: h,
        rgba,
        hwnd: 0x1234,
        origin_screen_x: 100 + win_off_x,
        origin_screen_y: 200 + win_off_y,
        window_offset_x: win_off_x,
        window_offset_y: win_off_y,
        dpi: 144,
        client_only: false,
        ..Default::default()
    }
}

fn paint_rect(rgba: &mut [u8], img_w: u32, x0: u32, y0: u32, rw: u32, rh: u32, color: [u8; 4]) {
    for y in y0..(y0 + rh) {
        for x in x0..(x0 + rw) {
            let idx = ((y * img_w + x) * 4) as usize;
            rgba[idx..idx + 4].copy_from_slice(&color);
        }
    }
}

#[test]
fn coordinate_and_vision_boundary_regressions() {
    let mut reg = ImageRegistry::new();
    let mut views = ViewRegistry::new();
    let temp_dir = std::env::temp_dir().join("wcu-challenger-reg-vision");
    let _ = std::fs::create_dir_all(&temp_dir);

    // 1x1 image
    let id_1x1 = reg
        .insert(make_solid(1, 1, [10, 20, 30, 255], 50, 60))
        .unwrap()
        .img_id;
    let p_1x1 = img_for_ai(
        &reg,
        &mut views,
        &id_1x1,
        None,
        1280,
        Some(temp_dir.join("p_1x1.png").to_str().unwrap()),
        Some("1x1"),
    )
    .unwrap();
    assert_eq!(p_1x1.width, 1);
    assert_eq!(p_1x1.height, 1);
    assert_eq!(
        views.view_to_physical(&p_1x1.view_id, 0.0, 0.0).unwrap(),
        [50, 60]
    );
    assert_eq!(
        views
            .view_to_physical(&p_1x1.view_id, -100.0, -50.0)
            .unwrap(),
        [50, 60]
    );
    assert_eq!(
        views
            .view_to_physical(&p_1x1.view_id, 999.0, 999.0)
            .unwrap(),
        [50, 60]
    );
    assert!(
        views
            .view_to_physical(&p_1x1.view_id, f64::NAN, 0.0)
            .is_err()
    );
    assert!(
        views
            .view_to_physical(&p_1x1.view_id, 0.0, f64::INFINITY)
            .is_err()
    );
    assert_eq!(
        img_scan_bounds(reg.get(&id_1x1).unwrap(), 0, 0, "uniform", 0, None)
            .unwrap()
            .bbox,
        [0, 0, 1, 1]
    );

    // Odd dimensions 1919x1079 -> max_dim=1280 => 1280x720
    let id_odd = reg
        .insert(make_solid(1919, 1079, [40, 50, 60, 255], 0, 0))
        .unwrap()
        .img_id;
    let p_odd = img_for_ai(
        &reg,
        &mut views,
        &id_odd,
        None,
        1280,
        Some(temp_dir.join("p_odd.png").to_str().unwrap()),
        Some("odd"),
    )
    .unwrap();
    assert_eq!(p_odd.width, 1280);
    assert_eq!(p_odd.height, 720);
    assert_eq!(
        views.view_to_physical(&p_odd.view_id, -5.0, -5.0).unwrap(),
        [0, 0]
    );
    assert_eq!(
        views
            .view_to_physical(&p_odd.view_id, 2000.0, 2000.0)
            .unwrap(),
        [1918, 1078]
    );
    let [mx, my] = views
        .view_to_physical(&p_odd.view_id, 639.5, 359.5)
        .unwrap();
    assert!((mx - 959).abs() <= 1 && (my - 539).abs() <= 1);

    // Chained crop-of-crop + ROI preview offset preservation
    let id_base = reg
        .insert(make_solid(800, 600, [80, 80, 80, 255], 12, 34))
        .unwrap()
        .img_id;
    let c1 = img_crop(&mut reg, &id_base, 10, 20, 500, 400).unwrap();
    let c2 = img_crop(&mut reg, &c1.img_id, 5, 8, 200, 150).unwrap();
    let p_chain = img_for_ai(
        &reg,
        &mut views,
        &c2.img_id,
        Some(Rect::new(3, 4, 100, 50)),
        50,
        Some(temp_dir.join("p_chain.png").to_str().unwrap()),
        Some("chain"),
    )
    .unwrap();
    assert_eq!(p_chain.src_rect, [30, 66, 100, 50]);
    let [cx0, cy0] = views.view_to_physical(&p_chain.view_id, 0.0, 0.0).unwrap();
    assert!((cx0 - 30).abs() <= 1 && (cy0 - 66).abs() <= 1);

    // img_diff mismatch & empty region checks
    let id_10x10 = reg
        .insert(make_solid(10, 10, [10, 10, 10, 255], 0, 0))
        .unwrap()
        .img_id;
    let id_10x11 = reg
        .insert(make_solid(10, 11, [10, 10, 10, 255], 0, 0))
        .unwrap()
        .img_id;
    assert!(
        img_diff(
            reg.get(&id_10x10).unwrap(),
            reg.get(&id_10x11).unwrap(),
            None,
            12
        )
        .is_err()
    );
    assert!(
        img_diff(
            reg.get(&id_10x10).unwrap(),
            reg.get(&id_10x10).unwrap(),
            Some(Rect::new(0, 0, 0, 5)),
            12
        )
        .is_err()
    );

    // img_scan_bounds solid, 1-pixel target, edge-touching target
    assert_eq!(
        img_scan_bounds(reg.get(&id_10x10).unwrap(), 5, 5, "uniform", 0, None)
            .unwrap()
            .bbox,
        [0, 0, 10, 10]
    );

    let mut p1 = make_solid(15, 15, [0, 0, 0, 255], 0, 0);
    paint_rect(&mut p1.rgba, 15, 5, 5, 1, 1, [255, 255, 255, 255]);
    let id_1px = reg.insert(p1).unwrap().img_id;
    assert_eq!(
        img_scan_bounds(reg.get(&id_1px).unwrap(), 5, 5, "uniform", 0, None)
            .unwrap()
            .bbox,
        [5, 5, 1, 1]
    );

    let mut p_edge = make_solid(20, 20, [0, 0, 0, 255], 0, 0);
    paint_rect(&mut p_edge.rgba, 20, 10, 0, 10, 10, [200, 200, 200, 255]);
    let id_edge = reg.insert(p_edge).unwrap().img_id;
    assert_eq!(
        img_scan_bounds(reg.get(&id_edge).unwrap(), 15, 5, "uniform", 0, None)
            .unwrap()
            .bbox,
        [10, 0, 10, 10]
    );

    // img_find_color tolerance=0 and max_clusters=0
    let mut p_col = make_solid(10, 10, [0, 0, 0, 255], 0, 0);
    paint_rect(&mut p_col.rgba, 10, 2, 2, 2, 2, [100, 150, 200, 255]);
    paint_rect(&mut p_col.rgba, 10, 6, 6, 2, 2, [101, 150, 200, 255]);
    let id_col = reg.insert(p_col).unwrap().img_id;
    let fc0 = img_find_color(reg.get(&id_col).unwrap(), [100, 150, 200], 0, None, 1, 0).unwrap();
    assert_eq!(fc0.count, 4);
    assert_eq!(fc0.bbox, Some([2, 2, 2, 2]));
    assert!(fc0.clusters.is_empty());

    assert_eq!(img_size(reg.get(&id_1x1).unwrap()), [1, 1]);
    assert_eq!(
        img_pixel(reg.get(&id_1x1).unwrap(), 0, 0).unwrap(),
        [10, 20, 30, 255]
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn sandbox_fifo_eviction_recursion_and_guard_regressions() {
    let mut session = SandboxSession::new().unwrap();
    let base_id = session
        .images_mut()
        .insert(make_solid(128, 128, [55, 66, 77, 255], 10, 20))
        .unwrap()
        .img_id;

    // >128 views FIFO eviction
    let out_v = session
        .exec(ExecArgs {
            code: format!(
                r#"
view_ids = []
for i in range(150):
    p = img_for_ai("{base_id}", region=[0, 0, 64, 64], max_dim=32, summary=f"v{{i}}")
    view_ids.append(p["view_id"])
first_err = None
try:
    win_click(0x1234, 0, 0, view=view_ids[0])
except Exception as e:
    first_err = str(e)
{{"count": len(view_ids), "first_err": first_err, "last_vid": view_ids[-1]}}
"#
            ),
            timeout_ms: 15_000,
            return_image: false,
            reset_session: false,
        })
        .unwrap();
    assert!(out_v.ok, "{:?}", out_v.error);
    assert_eq!(session.views().len(), MAX_PREVIEW_VIEWS);
    let rv = out_v.result.unwrap();
    assert_eq!(rv["count"], 150);
    assert!(rv["first_err"].as_str().unwrap().contains("not_found"));
    let last_vid = rv["last_vid"].as_str().unwrap().to_string();
    assert_eq!(
        session
            .views()
            .view_to_physical(&last_vid, 0.0, 0.0)
            .unwrap(),
        [11, 21]
    );

    // >64 images FIFO eviction across 80 sequential insertions
    let mut created_imgs = Vec::new();
    for _ in 0..80 {
        let s = session
            .images_mut()
            .insert(make_solid(64, 64, [55, 66, 77, 255], 10, 20))
            .unwrap();
        created_imgs.push(s.img_id);
    }
    assert_eq!(session.images().len(), MAX_IMAGE_HANDLES);

    // RecursionError preserves prior globals
    let rec_err = session
        .exec(ExecArgs {
            code: "def r(n):\n    return r(n + 1)\nr(0)".to_string(),
            timeout_ms: 5_000,
            return_image: false,
            reset_session: false,
        })
        .unwrap();
    assert!(!rec_err.ok);
    assert_eq!(rec_err.error.as_ref().unwrap().kind, "RecursionError");

    let first_img = &created_imgs[0];
    let last_img = created_imgs.last().unwrap();
    let verify = session
        .exec(ExecArgs {
            code: format!(
                r#"
old_err = None
try:
    img_pixel("{first_img}", 0, 0)
except Exception as e:
    old_err = str(e)
{{"old_err": old_err, "new_px": img_pixel("{last_img}", 0, 0), "views_kept": len(view_ids)}}
"#
            ),
            timeout_ms: 5_000,
            return_image: false,
            reset_session: false,
        })
        .unwrap();
    assert!(verify.ok, "{:?}", verify.error);
    let vr = verify.result.unwrap();
    assert!(vr["old_err"].as_str().unwrap().contains("not_found"));
    assert_eq!(vr["new_px"], json!([55, 66, 77, 255]));
    assert_eq!(vr["views_kept"], 150);
    assert_eq!(
        session
            .views()
            .view_to_physical(&last_vid, 10.0, 10.0)
            .unwrap(),
        [31, 41]
    );

    assert!(parse_key_chord("+").is_ok());
    assert!(parse_key_chord("ctrl++").is_err());
}

#[test]
fn mcp_rejects_oversized_content_length_without_oom_abort() {
    // Bug reproducer: Content-Length: 1099511627776 (1 TiB) must fail cleanly with InvalidData IO error
    // (exit code 1) rather than attempting a 1 TiB heap allocation and aborting (0xc0000409).
    use std::io::Write;
    use std::process::{Command, Stdio};

    let exe = env!("CARGO_BIN_EXE_win-computer-use");
    let mut child = Command::new(exe)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Failed to spawn win-computer-use.exe");

    {
        let stdin = child.stdin.as_mut().unwrap();
        stdin
            .write_all(b"Content-Length: 1099511627776\r\n\r\n{}")
            .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "Expected clean exit code 1 (InvalidData), got {:?}, stderr={stderr:?}",
        output.status.code()
    );
    assert!(
        !stderr.contains("memory allocation of"),
        "Server attempted unbounded OOM allocation: {stderr}"
    );
}

#[test]
fn mcp_accepts_content_type_header_before_content_length() {
    // Bug reproducer: Standard LSP/JSON-RPC header framing may send Content-Type before Content-Length.
    let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    let framed = format!(
        "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let mut server = McpServer::new(DefaultMcpBackend);
    let mut out = Vec::new();
    server
        .run_stdio_io(Cursor::new(framed.into_bytes()), &mut out)
        .unwrap();
    let out_str = String::from_utf8(out).unwrap();
    let lines: Vec<&str> = out_str.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "Expected exactly 1 ping response without spurious -32700 on Content-Type header, got: {lines:?}"
    );
    let resp: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(resp["id"], 1);
    assert_eq!(resp["result"], json!({}));
}
