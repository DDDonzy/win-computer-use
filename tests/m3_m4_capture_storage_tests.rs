use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use win_computer_use::config::RuntimeConfig;
use win_computer_use::error::AppError;
use win_computer_use::input::InputMode;
use win_computer_use::platform::overlay::overlay_hwnds;
use win_computer_use::platform::window::{OcclusionState, WindowZEntry, evaluate_occlusion};
use win_computer_use::sandbox::SandboxSession;
use win_computer_use::sandbox::bindings::{
    LiveWindowGeometry, check_view_freshness, resolve_view_action_point,
};
use win_computer_use::types::{ExecArgs, ExecOutput, Rect};
use win_computer_use::vision::image::{CaptureSource, NewImageParams};
use win_computer_use::vision::store::{
    ImageRegistry, ViewRegistry, base64_png_from_bytes, img_crop, img_for_ai, sessions_base_dir,
    sweep_stale_session_dirs, validate_png_export_path,
};

const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const JPEG_MAGIC: &[u8; 3] = &[0xFF, 0xD8, 0xFF];

fn is_valid_preview_image(bytes: &[u8]) -> bool {
    bytes.starts_with(JPEG_MAGIC) || bytes.starts_with(PNG_MAGIC)
}

fn unique_test_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("wcu-m3m4-{tag}-{}-{nanos}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn make_patterned_rgba(w: u32, h: u32, seed: u8) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for y in 0..h {
        for x in 0..w {
            rgba.push(((x as u8).wrapping_add(seed)).wrapping_mul(3));
            rgba.push(((y as u8).wrapping_add(seed)).wrapping_mul(5));
            rgba.push(((x ^ y) as u8).wrapping_add(seed));
            rgba.push(255);
        }
    }
    rgba
}

#[allow(clippy::too_many_arguments)]
fn make_params_with_source(
    w: u32,
    h: u32,
    hwnd: isize,
    source: CaptureSource,
    pid: u32,
    win_w: u32,
    win_h: u32,
    client_offset: [i32; 2],
) -> NewImageParams {
    NewImageParams {
        width: w,
        height: h,
        rgba: make_patterned_rgba(w, h, 17),
        hwnd,
        origin_screen_x: 100 + client_offset[0],
        origin_screen_y: 200 + client_offset[1],
        window_offset_x: client_offset[0],
        window_offset_y: client_offset[1],
        dpi: 96,
        client_only: false,
        source,
        pid,
        win_w,
        win_h,
        client_offset,
        ..Default::default()
    }
}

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

// ============================================================================
// R4: 5-Preview Single-Encode & Deterministic Omission
// ============================================================================

#[test]
fn r4_five_previews_in_one_exec_inline_first_four_and_omit_fifth_with_valid_disk_png() {
    let mut session = SandboxSession::new().unwrap();
    let img = session
        .images_mut()
        .insert(make_params_with_source(
            64,
            64,
            0x1234,
            CaptureSource {
                method: "print_window".to_string(),
                trusted_for_background: true,
            },
            999,
            64,
            64,
            [0, 0],
        ))
        .unwrap();

    let out = exec_ok(
        &mut session,
        &format!(
            r#"
previews = []
for i in range(5):
    p = img_for_ai("{img_id}", region=[i, i, 32, 32], max_dim=32, summary=f"preview_{{i}}")
    previews.append(p)
len(previews)
"#,
            img_id = img.img_id
        ),
        true,
    );
    assert_eq!(out.result, Some(json!(5)));
    assert_eq!(out.images.len(), 5);

    let mut seen_paths = std::collections::HashSet::new();
    for (idx, preview) in out.images.iter().enumerate() {
        let p = Path::new(&preview.path);
        assert!(p.is_file(), "Preview {idx} disk path must exist: {p:?}");
        assert!(
            seen_paths.insert(preview.path.clone()),
            "Preview {idx} path collided with an earlier preview: {}",
            preview.path
        );
        let disk_bytes = std::fs::read(p).unwrap();
        assert!(
            is_valid_preview_image(&disk_bytes),
            "Preview {idx} disk file is not a valid JPEG/PNG"
        );
        assert_eq!(preview.mime_type.as_deref(), Some("image/jpeg"));
        assert_eq!(preview.method, "print_window");
        assert!(preview.trusted_for_background);

        if idx < 4 {
            assert!(preview.inlined, "Preview {idx} must be inlined");
            assert_eq!(preview.inline_omitted_reason, None);
            let b64 = preview
                .base64_png
                .as_ref()
                .expect("First 4 previews must carry base64_png");
            assert_eq!(
                b64,
                &base64_png_from_bytes(&disk_bytes),
                "Preview {idx} in-memory base64 must match exact encoded PNG bytes on disk"
            );
        } else {
            assert!(!preview.inlined, "5th preview must not be inlined");
            assert_eq!(
                preview.inline_omitted_reason.as_deref(),
                Some("max_inline_images_exceeded")
            );
            assert_eq!(preview.base64_png, None);
        }
    }
}

#[test]
fn r4_return_image_false_marks_return_image_false_reason_with_valid_disk_png() {
    let mut session = SandboxSession::new().unwrap();
    let img = session
        .images_mut()
        .insert(make_params_with_source(
            32,
            32,
            0x2345,
            CaptureSource::default(),
            100,
            32,
            32,
            [0, 0],
        ))
        .unwrap();

    let out = exec_ok(
        &mut session,
        &format!(
            r#"img_for_ai("{}", max_dim=32, summary="no_inline")"#,
            img.img_id
        ),
        false,
    );
    assert_eq!(out.images.len(), 1);
    let preview = &out.images[0];
    assert!(!preview.inlined);
    assert_eq!(
        preview.inline_omitted_reason.as_deref(),
        Some("return_image_false")
    );
    assert_eq!(preview.base64_png, None);
    let disk_bytes = std::fs::read(&preview.path).unwrap();
    assert!(is_valid_preview_image(&disk_bytes));
    assert_eq!(preview.mime_type.as_deref(), Some("image/jpeg"));
}

// ============================================================================
// R5: Visual Occlusion Split, Source Propagation, view_stale, Symmetric Bounds
// ============================================================================

const WS_EX_TRANSPARENT_FLAG: u32 = 0x0000_0020;
const WS_EX_LAYERED_FLAG: u32 = 0x0008_0000;

#[test]
fn r5_evaluate_occlusion_splits_input_vs_visual_and_handles_missing_or_enum_error() {
    let target_hwnd: isize = 0x1000;
    let target_rect = Rect::new(100, 100, 400, 300);

    let overlay_entries: Vec<WindowZEntry> = overlay_hwnds()
        .into_iter()
        .map(|hwnd| WindowZEntry {
            hwnd,
            rect: Rect::new(0, 0, 1920, 1080),
            visible: true,
            cloaked: false,
            ex_style: WS_EX_TRANSPARENT_FLAG | WS_EX_LAYERED_FLAG,
            title: "AGY Overlay".to_string(),
        })
        .collect();

    let ext_overlay = WindowZEntry {
        hwnd: 0x2000,
        rect: Rect::new(150, 150, 200, 100),
        visible: true,
        cloaked: false,
        ex_style: WS_EX_TRANSPARENT_FLAG | WS_EX_LAYERED_FLAG,
        title: "External Clickthrough Overlay".to_string(),
    };
    let target_entry = WindowZEntry {
        hwnd: target_hwnd,
        rect: target_rect,
        visible: true,
        cloaked: false,
        ex_style: 0,
        title: "Target App".to_string(),
    };

    let mut entries = overlay_entries;
    entries.push(ext_overlay);
    entries.push(target_entry);

    // Input occlusion skips external WS_EX_TRANSPARENT | WS_EX_LAYERED + own overlay
    assert_eq!(
        evaluate_occlusion(Ok(&entries), target_hwnd, target_rect, true),
        OcclusionState::Clear
    );

    // Visual occlusion skips ONLY own overlay, NEVER skips external click-through overlay
    assert_eq!(
        evaluate_occlusion(Ok(&entries), target_hwnd, target_rect, false),
        OcclusionState::Occluded {
            hwnd: 0x2000,
            title: "External Clickthrough Overlay".to_string(),
        }
    );

    // Target HWND missing from Z-order list -> Unknown
    let missing = vec![WindowZEntry {
        hwnd: 0x3000,
        rect: Rect::new(0, 0, 50, 50),
        visible: true,
        cloaked: false,
        ex_style: 0,
        title: "Other".to_string(),
    }];
    assert!(matches!(
        evaluate_occlusion(Ok(&missing), target_hwnd, target_rect, false),
        OcclusionState::Unknown { .. }
    ));

    // Enumeration error -> Unknown
    let enum_err = AppError::win32("EnumDesktopWindows failed");
    assert!(matches!(
        evaluate_occlusion(Err(enum_err), target_hwnd, target_rect, false),
        OcclusionState::Unknown { .. }
    ));
}

#[test]
fn r5_capture_source_propagates_across_crop_summary_view_and_preview() {
    let dir = TempDirGuard(unique_test_dir("source-prop"));
    let mut reg = ImageRegistry::new();
    let mut views = ViewRegistry::new();

    let source = CaptureSource {
        method: "screen_bitblt".to_string(),
        trusted_for_background: false,
    };
    let summary = reg
        .insert(make_params_with_source(
            120,
            80,
            0x4444,
            source.clone(),
            5555,
            800,
            600,
            [8, 30],
        ))
        .unwrap();
    assert_eq!(summary.source, source);
    let summary_json = serde_json::to_value(&summary).unwrap();
    assert_eq!(summary_json["method"], json!("screen_bitblt"));
    assert_eq!(summary_json["trusted_for_background"], json!(false));

    let cropped = img_crop(&mut reg, &summary.img_id, 10, 20, 60, 40).unwrap();
    assert_eq!(cropped.source, source);
    let cropped_stored = reg.get(&cropped.img_id).unwrap();
    assert_eq!(cropped_stored.source, source);
    assert_eq!(cropped_stored.pid, 5555);
    assert_eq!(cropped_stored.win_w, 800);
    assert_eq!(cropped_stored.win_h, 600);
    assert_eq!(cropped_stored.client_offset, [8, 30]);

    let preview_path = dir.0.join("prop.png");
    let preview = img_for_ai(
        &reg,
        &mut views,
        &cropped.img_id,
        None,
        30,
        Some(preview_path.to_str().unwrap()),
        Some("prop"),
    )
    .unwrap();
    assert_eq!(preview.method, "screen_bitblt");
    assert!(!preview.trusted_for_background);

    let pv = views.get(&preview.view_id).unwrap();
    assert_eq!(pv.source, source);
    assert_eq!(pv.pid, 5555);
    assert_eq!(pv.win_w, 800);
    assert_eq!(pv.win_h, 600);
    assert_eq!(pv.client_offset, [8, 30]);
}

#[test]
fn r5_resolve_view_action_point_enforces_source_trust_view_stale_and_symmetric_bounds() {
    let dir = TempDirGuard(unique_test_dir("action-bounds"));
    let mut reg = ImageRegistry::new();
    let mut views = ViewRegistry::new();

    // 1. Untrusted screen_bitblt source rejected for Background & Auto, allowed for Foreground
    let untrusted = reg
        .insert(make_params_with_source(
            100,
            80,
            0x5555,
            CaptureSource {
                method: "screen_bitblt".to_string(),
                trusted_for_background: false,
            },
            700,
            100,
            80,
            [0, 0],
        ))
        .unwrap();
    let p_untrusted = img_for_ai(
        &reg,
        &mut views,
        &untrusted.img_id,
        None,
        100,
        Some(dir.0.join("untrusted.png").to_str().unwrap()),
        Some("untrusted"),
    )
    .unwrap();

    let pv_untrusted = views.get(&p_untrusted.view_id).unwrap();
    let live_untrusted = LiveWindowGeometry {
        exists: true,
        pid: 700,
        rect: Rect::new(50, 60, 100, 80),
        dpi: 96,
        client_offset: [0, 0],
    };
    assert_eq!(
        resolve_view_action_point(
            pv_untrusted,
            10.0,
            10.0,
            InputMode::Background,
            &live_untrusted,
        )
        .unwrap_err()
        .code,
        "untrusted_background_source"
    );
    assert_eq!(
        resolve_view_action_point(pv_untrusted, 10.0, 10.0, InputMode::Auto, &live_untrusted,)
            .unwrap_err()
            .code,
        "untrusted_background_source"
    );
    assert_eq!(
        resolve_view_action_point(
            pv_untrusted,
            10.0,
            10.0,
            InputMode::Foreground,
            &live_untrusted,
        )
        .unwrap(),
        (10, 10)
    );

    // 2. Trusted print_window source + view_stale checks
    let trusted = reg
        .insert(make_params_with_source(
            100,
            80,
            0x6666,
            CaptureSource {
                method: "print_window".to_string(),
                trusted_for_background: true,
            },
            800,
            100,
            80,
            [4, 24],
        ))
        .unwrap();
    let p_trusted = img_for_ai(
        &reg,
        &mut views,
        &trusted.img_id,
        None,
        100,
        Some(dir.0.join("trusted.png").to_str().unwrap()),
        Some("trusted"),
    )
    .unwrap();
    let pv_trusted = views.get(&p_trusted.view_id).unwrap();

    let matching_live = LiveWindowGeometry {
        exists: true,
        pid: 800,
        rect: Rect::new(200, 300, 100, 80),
        dpi: 96,
        client_offset: [4, 24],
    };
    assert!(check_view_freshness(pv_trusted, &matching_live).is_ok());

    // Pure translation (rect.x, rect.y changed) is NOT stale
    let translated_live = LiveWindowGeometry {
        rect: Rect::new(600, 500, 100, 80),
        ..matching_live
    };
    assert!(check_view_freshness(pv_trusted, &translated_live).is_ok());

    let stale_cases = [
        LiveWindowGeometry {
            exists: false,
            ..matching_live
        },
        LiveWindowGeometry {
            pid: 801,
            ..matching_live
        },
        LiveWindowGeometry {
            rect: Rect::new(200, 300, 101, 80),
            ..matching_live
        },
        LiveWindowGeometry {
            rect: Rect::new(200, 300, 100, 81),
            ..matching_live
        },
        LiveWindowGeometry {
            dpi: 144,
            ..matching_live
        },
        LiveWindowGeometry {
            client_offset: [8, 30],
            ..matching_live
        },
    ];
    for stale in &stale_cases {
        assert_eq!(
            check_view_freshness(pv_trusted, stale).unwrap_err().code,
            "view_stale"
        );
        assert_eq!(
            resolve_view_action_point(pv_trusted, 10.0, 10.0, InputMode::Background, stale,)
                .unwrap_err()
                .code,
            "view_stale"
        );
    }

    // 3. Symmetric bounds [-1.0, out_w] x [-1.0, out_h] on 1x1 preview (w=1, h=1)
    let thin = reg
        .insert(make_params_with_source(
            1,
            1,
            0x7777,
            CaptureSource {
                method: "print_window".to_string(),
                trusted_for_background: true,
            },
            900,
            1,
            1,
            [0, 0],
        ))
        .unwrap();
    let p_1x1 = img_for_ai(
        &reg,
        &mut views,
        &thin.img_id,
        None,
        1280,
        Some(dir.0.join("thin.png").to_str().unwrap()),
        Some("thin"),
    )
    .unwrap();
    assert_eq!(p_1x1.width, 1);
    assert_eq!(p_1x1.height, 1);
    let pv_1x1 = views.get(&p_1x1.view_id).unwrap();

    let live_1x1 = LiveWindowGeometry {
        exists: true,
        pid: 900,
        rect: Rect::new(0, 0, 1, 1),
        dpi: 96,
        client_offset: [0, 0],
    };

    for (px, py) in [(-1.0, 0.0), (-0.3, 0.0), (0.0, 0.0), (1.0, 1.0)] {
        assert_eq!(
            resolve_view_action_point(pv_1x1, px, py, InputMode::Background, &live_1x1).unwrap(),
            (0, 0),
            "Expected ({px}, {py}) within [-1.0, 1.0] to be accepted"
        );
    }

    for (px, py) in [
        (-1.01, 0.0),
        (0.0, -1.01),
        (1.01, 0.0),
        (0.0, 1.01),
        (2.0, 0.0),
        (2000.0, 0.0),
        (f64::NAN, 0.0),
        (0.0, f64::INFINITY),
    ] {
        assert_eq!(
            resolve_view_action_point(pv_1x1, px, py, InputMode::Background, &live_1x1)
                .unwrap_err()
                .code,
            "out_of_bounds",
            "Expected ({px}, {py}) to fail with out_of_bounds"
        );
    }

    // ViewRegistry::view_to_physical preserves 0.1.0 clamping contract
    assert_eq!(
        views
            .view_to_physical(&p_1x1.view_id, -100.0, 2000.0)
            .unwrap(),
        [0, 0]
    );
}

// ============================================================================
// R8: Concurrent Session Temp Isolation & Path Safety Guardrails
// ============================================================================

#[test]
fn r8_concurrent_sessions_isolate_temp_dirs_and_cleanup_on_reset_drop() {
    let sentinel_dir = TempDirGuard(unique_test_dir("sentinel"));
    let sentinel_file = sentinel_dir.0.join("keep_me.png");
    std::fs::write(&sentinel_file, PNG_MAGIC).unwrap();

    let mut session_a = SandboxSession::new().unwrap();
    let mut session_b = SandboxSession::new().unwrap();

    let img_a = session_a
        .images_mut()
        .insert(make_params_with_source(
            16,
            16,
            0x1111,
            CaptureSource::default(),
            1,
            16,
            16,
            [0, 0],
        ))
        .unwrap();
    let img_b = session_b
        .images_mut()
        .insert(make_params_with_source(
            16,
            16,
            0x2222,
            CaptureSource::default(),
            2,
            16,
            16,
            [0, 0],
        ))
        .unwrap();

    let out_a = exec_ok(
        &mut session_a,
        &format!(r#"img_for_ai("{}", max_dim=16, summary="a")"#, img_a.img_id),
        false,
    );
    let out_b = exec_ok(
        &mut session_b,
        &format!(r#"img_for_ai("{}", max_dim=16, summary="b")"#, img_b.img_id),
        false,
    );

    let path_a = PathBuf::from(&out_a.images[0].path);
    let path_b = PathBuf::from(&out_b.images[0].path);
    assert!(path_a.is_file());
    assert!(path_b.is_file());
    assert!(path_a.starts_with(session_a.session_dir()));
    assert!(path_b.starts_with(session_b.session_dir()));
    assert_ne!(session_a.session_dir(), session_b.session_dir());
    assert_ne!(path_a.parent(), path_b.parent());

    // Dropping session_a removes its session files without touching session_b or external files
    drop(session_a);
    assert!(
        !path_a.exists(),
        "Session A preview must be cleaned up on drop"
    );
    assert!(path_b.is_file(), "Session B preview must remain untouched");
    assert!(
        sentinel_file.is_file(),
        "External file must remain untouched"
    );

    // Resetting session_b cleans session_b's preview while keeping external file intact
    session_b.reset();
    assert!(
        !path_b.exists(),
        "Session B preview must be cleaned up on reset"
    );
    assert!(
        sentinel_file.is_file(),
        "External file must remain untouched"
    );
}

#[test]
fn r8_validate_png_export_path_and_overwrite_guardrails() {
    let allowed_root = TempDirGuard(unique_test_dir("allowed-export"));
    let outside_root = TempDirGuard(unique_test_dir("outside-export"));
    let session_root = TempDirGuard(unique_test_dir("session-root"));
    let roots = vec![session_root.0.clone(), allowed_root.0.clone()];

    // Empty path -> invalid_path
    assert_eq!(
        validate_png_export_path(Path::new(""), &roots, false)
            .unwrap_err()
            .code,
        "invalid_path"
    );

    // Non-.png extensions are accepted in v0.3.0 (still validated for traversal/roots/overwrite)
    for ext_name in ["out.jpg", "out.txt", "no_extension"] {
        let p = allowed_root.0.join(ext_name);
        assert!(
            validate_png_export_path(&p, &roots, false).is_ok(),
            "Arbitrary filename '{ext_name}' inside allowed roots should be permitted"
        );
    }

    // Empty allowed_roots (default trusted local mode) permits writing anywhere valid
    let trusted_any = outside_root.0.join("trusted_desktop_shot.png");
    assert!(
        validate_png_export_path(&trusted_any, &[], false).is_ok(),
        "Default trusted mode (empty allowed_roots) must allow arbitrary valid paths"
    );

    // Traversal `..` -> path_traversal
    let traversal = PathBuf::from(format!("{}\\..\\evil.png", allowed_root.0.display()));
    assert_eq!(
        validate_png_export_path(&traversal, &roots, false)
            .unwrap_err()
            .code,
        "path_traversal"
    );

    // Outside allowed roots -> path_outside_allowed_roots
    let outside_png = outside_root.0.join("outside.png");
    assert_eq!(
        validate_png_export_path(&outside_png, &roots, false)
            .unwrap_err()
            .code,
        "path_outside_allowed_roots"
    );

    // Existing file rejected when overwrite=false, allowed when overwrite=true
    let existing_png = allowed_root.0.join("existing.png");
    std::fs::write(&existing_png, PNG_MAGIC).unwrap();
    assert_eq!(
        validate_png_export_path(&existing_png, &roots, false)
            .unwrap_err()
            .code,
        "file_exists"
    );
    assert!(validate_png_export_path(&existing_png, &roots, true).is_ok());

    // End-to-end SandboxSession with RuntimeConfig.export_dirs
    let cfg = RuntimeConfig {
        export_dirs: vec![allowed_root.0.clone()],
        ..Default::default()
    };
    let mut session = SandboxSession::with_config(cfg).unwrap();
    let img = session
        .images_mut()
        .insert(make_params_with_source(
            16,
            16,
            0x8888,
            CaptureSource::default(),
            3,
            16,
            16,
            [0, 0],
        ))
        .unwrap();

    let target_str = existing_png.to_string_lossy().replace('\\', "\\\\");
    let out_trav = exec_raw(
        &mut session,
        &format!(r#"img_save("{}", path="..\\evil.png")"#, img.img_id),
        false,
    );
    assert!(!out_trav.ok, "img_save must reject .. path traversal");

    let out_no_ow = exec_raw(
        &mut session,
        &format!(r#"img_save("{}", path="{}")"#, img.img_id, target_str),
        false,
    );
    assert!(
        !out_no_ow.ok,
        "img_save must refuse overwrite=False by default"
    );

    let out_ow = exec_ok(
        &mut session,
        &format!(
            r#"img_save("{}", path="{}", overwrite=True)"#,
            img.img_id, target_str
        ),
        false,
    );
    assert_eq!(
        out_ow.result.as_ref().unwrap()["path"],
        json!(existing_png.to_string_lossy())
    );

    let out_for_ai_ow = exec_ok(
        &mut session,
        &format!(
            r#"img_for_ai("{}", max_dim=16, path="{}", overwrite=True)"#,
            img.img_id, target_str
        ),
        false,
    );
    assert_eq!(
        out_for_ai_ow.result.as_ref().unwrap()["path"],
        json!(existing_png.to_string_lossy())
    );
}

#[test]
fn r8_export_dir_allows_case_insensitive_nonexistent_subpath() {
    let root = TempDirGuard(unique_test_dir("case-export"));
    let configured_sub = root.0.join("Exports_CaseDir").join("SubDir");
    let lowercase_target = root
        .0
        .join("exports_casedir")
        .join("subdir")
        .join("shot.png");

    // Non-existent mixed-case export_dir vs lowercase target path must succeed in validate_png_export_path
    let validated = validate_png_export_path(
        &lowercase_target,
        std::slice::from_ref(&configured_sub),
        false,
    )
    .expect("Case-insensitive non-existent subpath must be allowed");
    assert!(
        validated
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with("shot.png")
    );

    // End-to-end SandboxSession::with_config with non-existent mixed-case export_dir
    let cfg = RuntimeConfig {
        export_dirs: vec![configured_sub],
        ..Default::default()
    };
    let mut session = SandboxSession::with_config(cfg).unwrap();
    let img = session
        .images_mut()
        .insert(make_params_with_source(
            16,
            16,
            0x9999,
            CaptureSource::default(),
            4,
            16,
            16,
            [0, 0],
        ))
        .unwrap();
    let target_str = lowercase_target.to_string_lossy().replace('\\', "\\\\");
    let out = exec_ok(
        &mut session,
        &format!(r#"img_save("{}", path="{}")"#, img.img_id, target_str),
        false,
    );
    assert!(lowercase_target.is_file());
    assert!(
        out.result.as_ref().unwrap()["path"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .ends_with("shot.png")
    );
}

#[test]
fn r8_validate_png_export_path_blocks_ntfs_junction_reparse_point() {
    struct JunctionGuard(PathBuf);
    impl Drop for JunctionGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir(&self.0);
        }
    }

    let parent = TempDirGuard(unique_test_dir("junction-parent"));
    let target = TempDirGuard(unique_test_dir("junction-target"));
    let junction_path = parent.0.join("link_dir");

    let status = std::process::Command::new("cmd")
        .args([
            "/c",
            "mklink",
            "/J",
            junction_path.to_str().unwrap(),
            target.0.to_str().unwrap(),
        ])
        .output()
        .expect("Failed to invoke cmd mklink /J");
    assert!(
        status.status.success(),
        "mklink /J failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&status.stdout),
        String::from_utf8_lossy(&status.stderr)
    );
    let _jguard = JunctionGuard(junction_path.clone());

    let err = validate_png_export_path(
        &junction_path.join("leak.png"),
        std::slice::from_ref(&parent.0),
        false,
    )
    .unwrap_err();
    assert_eq!(err.code, "reparse_point_blocked");
}

#[test]
fn r8_sweep_stale_session_dirs_removes_dead_pid_and_keeps_live_pid() {
    let mut child = std::process::Command::new("cmd")
        .args(["/c", "exit", "0"])
        .spawn()
        .expect("Failed to spawn short-lived child");
    let dead_pid = child.id();
    let _ = child.wait();

    let base = sessions_base_dir();
    std::fs::create_dir_all(&base).unwrap();

    let dead_dir = base.join(format!("{dead_pid}-stale-test"));
    let live_dir = base.join(format!("{}-live-test", std::process::id()));
    let _dead_guard = TempDirGuard(dead_dir.clone());
    let _live_guard = TempDirGuard(live_dir.clone());

    std::fs::create_dir_all(&dead_dir).unwrap();
    std::fs::write(dead_dir.join("stale.png"), PNG_MAGIC).unwrap();
    std::fs::create_dir_all(&live_dir).unwrap();
    std::fs::write(live_dir.join("live.png"), PNG_MAGIC).unwrap();

    sweep_stale_session_dirs();

    assert!(
        !dead_dir.exists(),
        "Dead-PID stale session directory must be swept: {dead_dir:?}"
    );
    assert!(
        live_dir.is_dir(),
        "Live-PID session directory must be preserved: {live_dir:?}"
    );
}
