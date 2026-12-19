use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::PathBuf;
use win_computer_use::config::{DEFAULT_MAX_TURN_MS, MAX_INLINE_IMAGES};
use win_computer_use::sandbox::SandboxSession;
use win_computer_use::sandbox::args::ArgExtractor;
use win_computer_use::sandbox::registry::{
    DefaultValue, HOST_FUNCTIONS, HostFnSpec, HostFunction, ParamSpec, ParamType, find_spec,
    find_spec_by_name,
};
use win_computer_use::types::{ExecArgs, ExecOutput};
use win_computer_use::vision::image::{CaptureSource, NewImageParams};

fn exec_raw(session: &mut SandboxSession, code: &str) -> ExecOutput {
    session
        .exec(ExecArgs {
            code: code.to_string(),
            timeout_ms: 5_000,
            return_image: false,
            reset_session: false,
        })
        .expect("SandboxSession::exec should not fail at transport level")
}

fn exec_ok(session: &mut SandboxSession, code: &str) -> ExecOutput {
    let out = exec_raw(session, code);
    assert!(
        out.ok,
        "Expected Python execution to succeed, got error: {:?}",
        out.error
    );
    out
}

fn make_solid(w: u32, h: u32, rgba_px: [u8; 4]) -> NewImageParams {
    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for _ in 0..(w * h) {
        rgba.extend_from_slice(&rgba_px);
    }
    NewImageParams {
        width: w,
        height: h,
        rgba,
        hwnd: 0x1234,
        origin_screen_x: 0,
        origin_screen_y: 0,
        window_offset_x: 0,
        window_offset_y: 0,
        dpi: 96,
        client_only: false,
        source: CaptureSource::default(),
        pid: 1,
        win_w: w,
        win_h: h,
        client_offset: [0, 0],
        ..Default::default()
    }
}

// ============================================================================
// R4: Null Keys Compatibility
// ============================================================================

#[test]
fn r4_img_diff_and_img_find_color_preserve_none_keys_in_python_and_json() {
    let mut session = SandboxSession::new().unwrap();
    let a = session
        .images_mut()
        .insert(make_solid(4, 4, [10, 20, 30, 255]))
        .unwrap();
    let b = session
        .images_mut()
        .insert(make_solid(4, 4, [10, 20, 30, 255]))
        .unwrap();

    let out = exec_ok(
        &mut session,
        &format!(
            r#"
d = img_diff("{a_id}", "{b_id}")
assert "bbox" in d and d["bbox"] is None
assert d["changed_pixels"] == 0
assert d["changed_ratio"] == 0.0

res = img_find_color("{a_id}", [123, 45, 67])
assert "centroid" in res and res["centroid"] is None
assert "bbox" in res and res["bbox"] is None
assert res["count"] == 0
assert res["clusters"] == []

{{"diff": d, "color": res}}
"#,
            a_id = a.img_id,
            b_id = b.img_id
        ),
    );

    let val = out.result.unwrap();
    assert_eq!(val["diff"].get("bbox"), Some(&Value::Null));
    assert_eq!(val["color"].get("centroid"), Some(&Value::Null));
    assert_eq!(val["color"].get("bbox"), Some(&Value::Null));
}

// ============================================================================
// R8: HOST_FUNCTIONS Single Source of Truth, ArgExtractor, & help()
// ============================================================================

#[test]
fn r8_host_functions_registry_integrity_and_roundtrip() {
    assert_eq!(
        HOST_FUNCTIONS.len(),
        28,
        "Expected 28 host functions in v0.9.0"
    );

    let mut seen_names = HashSet::new();
    let mut seen_funcs = HashSet::new();
    for spec in HOST_FUNCTIONS {
        assert!(
            seen_names.insert(spec.name),
            "Duplicate function name in HOST_FUNCTIONS: {}",
            spec.name
        );
        assert!(
            seen_funcs.insert(spec.func),
            "Duplicate HostFunction variant in HOST_FUNCTIONS: {:?}",
            spec.func
        );
        assert_eq!(spec.func.as_str(), spec.name);
        assert_eq!(HostFunction::from_name(spec.name), Some(spec.func));
        assert_eq!(find_spec(spec.func).name, spec.name);
        assert_eq!(find_spec_by_name(spec.name).unwrap().func, spec.func);

        let sig = spec.render_signature();
        assert!(
            sig.starts_with(&format!("{}(", spec.name)),
            "Unexpected signature format for {}: {sig}",
            spec.name
        );

        let mut seen_params = HashSet::new();
        let mut saw_optional = false;
        for p in spec.params {
            assert!(
                seen_params.insert(p.name),
                "Duplicate param '{}' in {}",
                p.name,
                spec.name
            );
            if p.required {
                assert!(
                    !saw_optional,
                    "Required param '{}' follows optional param in {}",
                    p.name, spec.name
                );
            } else {
                saw_optional = true;
            }
        }
    }

    // Verify key parameters are registered in single source of truth
    for name in ["snap", "img_save", "img_for_ai"] {
        let spec = find_spec_by_name(name).unwrap();
        assert!(
            spec.params.iter().any(|p| p.name == "overwrite"),
            "{name} must declare 'overwrite' param in HOST_FUNCTIONS"
        );
    }
    for name in [
        "ui_invoke",
        "ui_set_value",
        "win_click",
        "win_drag",
        "win_scroll",
        "win_press",
        "win_type",
    ] {
        let spec = find_spec_by_name(name).unwrap();
        assert!(
            spec.params.iter().any(|p| p.name == "wait_ms"),
            "{name} must declare 'wait_ms' param in HOST_FUNCTIONS"
        );
    }
    assert!(
        find_spec_by_name("img_find_color")
            .unwrap()
            .params
            .iter()
            .any(|p| p.name == "merge_distance")
    );
    assert!(
        find_spec_by_name("ui_tree")
            .unwrap()
            .params
            .iter()
            .any(|p| p.name == "interactive_only")
    );
    for name in ["win_click", "win_drag", "win_press"] {
        assert!(
            find_spec_by_name(name)
                .unwrap()
                .params
                .iter()
                .any(|p| p.name == "verify_region")
        );
    }
    for name in ["wait_for_window", "wait_for_change", "sys_paths"] {
        assert!(
            find_spec_by_name(name).is_some(),
            "{name} must be registered in HOST_FUNCTIONS"
        );
    }
    assert!(
        find_spec_by_name("img_save")
            .unwrap()
            .params
            .iter()
            .any(|p| p.name == "region"),
        "img_save must declare 'region' param in HOST_FUNCTIONS"
    );
    for p_name in ["visible_only", "min_size"] {
        assert!(
            find_spec_by_name("win_children")
                .unwrap()
                .params
                .iter()
                .any(|p| p.name == p_name),
            "win_children must declare '{p_name}' param in HOST_FUNCTIONS"
        );
    }
    for removed in [
        "win_find",
        "win_guard",
        "win_state",
        "img_crop",
        "view_to_physical",
        "img_size",
        "img_scan_bounds",
        "emergency_stop",
        "sleep",
    ] {
        assert!(
            find_spec_by_name(removed).is_none(),
            "Removed function '{removed}' must not remain in HOST_FUNCTIONS"
        );
    }
}

#[test]
fn r8_arg_extractor_follows_reordered_spec_and_defaults_and_renders_signature_on_error() {
    use win_computer_use::sandbox::bridge::{SandboxCallArgs, SandboxValue};

    static REORDERED_SPEC: HostFnSpec = HostFnSpec {
        func: HostFunction::ImgForAi,
        name: "pilot_reordered",
        group: "test",
        summary: "Synthetic reordered spec",
        params: &[
            ParamSpec {
                name: "max_dim",
                ty: ParamType::U32,
                required: false,
                default: DefaultValue::U32(640),
                description: "Reordered optional first",
            },
            ParamSpec {
                name: "label",
                ty: ParamType::Str,
                required: false,
                default: DefaultValue::Str("fallback_label"),
                description: "Reordered string default",
            },
            ParamSpec {
                name: "overwrite",
                ty: ParamType::Bool,
                required: false,
                default: DefaultValue::Bool(true),
                description: "Reordered bool default",
            },
        ],
        returns: "dict",
    };

    // 1. Positional binding follows REORDERED_SPEC.params order (arg 0 -> max_dim) & defaults from ParamSpec
    let pos_only = SandboxCallArgs::from_pos(vec![SandboxValue::int(320)]);
    let mut ext = ArgExtractor::new(&REORDERED_SPEC, &pos_only).unwrap();
    assert_eq!(ext.default_u32("max_dim").unwrap(), 320);
    assert_eq!(ext.default_str("label").unwrap(), "fallback_label");
    assert!(ext.default_bool("overwrite").unwrap());
    ext.finish().unwrap();

    // 2. Empty args pull all defaults directly from REORDERED_SPEC.params
    let empty_args = SandboxCallArgs::new();
    let mut ext_def = ArgExtractor::new(&REORDERED_SPEC, &empty_args).unwrap();
    assert_eq!(ext_def.default_u32("max_dim").unwrap(), 640);
    assert_eq!(ext_def.default_str("label").unwrap(), "fallback_label");
    assert!(ext_def.default_bool("overwrite").unwrap());
    ext_def.finish().unwrap();

    // 3. Unknown keyword argument error includes rendered signature
    let bad_kw = SandboxCallArgs::from_pos_kw(
        Vec::new(),
        vec![("bogus_kw".to_string(), SandboxValue::int(1))],
    );
    let ext_bad = ArgExtractor::new(&REORDERED_SPEC, &bad_kw).unwrap();
    let err = ext_bad.finish().unwrap_err();
    assert!(
        err.message.contains(&REORDERED_SPEC.render_signature()),
        "Expected signature '{}' in error message: {}",
        REORDERED_SPEC.render_signature(),
        err.message
    );

    // 4. Conflicting positional + keyword argument fails with rendered signature
    let conflict = SandboxCallArgs::from_pos_kw(
        vec![SandboxValue::int(100)],
        vec![("max_dim".to_string(), SandboxValue::int(200))],
    );
    let mut ext_conflict = ArgExtractor::new(&REORDERED_SPEC, &conflict).unwrap();
    let err_conflict = ext_conflict.default_u32("max_dim").unwrap_err();
    assert!(
        err_conflict
            .message
            .contains(&REORDERED_SPEC.render_signature()),
        "Expected signature '{}' in conflict error: {}",
        REORDERED_SPEC.render_signature(),
        err_conflict.message
    );

    // 5. Duplicate keyword argument fails with rendered signature
    let dup_kw = SandboxCallArgs::from_pos_kw(
        Vec::new(),
        vec![
            ("label".to_string(), SandboxValue::string("a")),
            ("label".to_string(), SandboxValue::string("b")),
        ],
    );
    let mut ext_dup = ArgExtractor::new(&REORDERED_SPEC, &dup_kw).unwrap();
    let err_dup = ext_dup.default_str("label").unwrap_err();
    assert!(
        err_dup.message.contains(&REORDERED_SPEC.render_signature()),
        "Expected signature '{}' in duplicate-kwarg error: {}",
        REORDERED_SPEC.render_signature(),
        err_dup.message
    );

    // 6. Excess positional args error includes rendered signature
    let too_many = SandboxCallArgs::from_pos(vec![
        SandboxValue::int(1),
        SandboxValue::string("a"),
        SandboxValue::bool(false),
        SandboxValue::int(999),
    ]);
    let mut ext_excess = ArgExtractor::new(&REORDERED_SPEC, &too_many).unwrap();
    let _ = ext_excess.default_u32("max_dim").unwrap();
    let _ = ext_excess.default_str("label").unwrap();
    let _ = ext_excess.default_bool("overwrite").unwrap();
    let err_excess = ext_excess.finish().unwrap_err();
    assert!(
        err_excess
            .message
            .contains(&REORDERED_SPEC.render_signature()),
        "Expected signature '{}' in excess-arg error: {}",
        REORDERED_SPEC.render_signature(),
        err_excess.message
    );
}

#[test]
fn r8_help_builtin_overview_single_fn_and_error_signatures() {
    let mut session = SandboxSession::new().unwrap();

    // 1. help() overview lists all 28 functions, max_turn_ms, and max_inline_images,
    //    and stays compact (< 7.5 KB) so MCP clients never truncate it mid-output.
    let out_all = exec_ok(&mut session, "help()");
    let help_val = out_all.result.unwrap();
    let help_serialized_len = serde_json::to_string(&help_val).unwrap().len();
    assert!(
        help_serialized_len < 7_500,
        "help() overview JSON must stay compact (< 7500 bytes) to avoid client truncation, got {help_serialized_len} bytes"
    );
    assert_eq!(help_val["count"], json!(28));
    assert_eq!(help_val["max_turn_ms"], json!(DEFAULT_MAX_TURN_MS));
    assert_eq!(help_val["max_inline_images"], json!(MAX_INLINE_IMAGES));
    for spec in HOST_FUNCTIONS {
        assert_eq!(
            help_val["functions"][spec.name]["signature"],
            json!(spec.render_signature()),
            "help() output signature mismatch for '{}'",
            spec.name
        );
    }

    // 2. help("win_drag") returns full signature and parameter details matching HOST_FUNCTIONS
    let win_drag_spec = find_spec_by_name("win_drag").unwrap();
    let out_drag = exec_ok(&mut session, r#"help("win_drag")"#);
    let drag_val = out_drag.result.unwrap();
    let drag_text = serde_json::to_string(&drag_val).unwrap();
    assert_eq!(drag_val["name"], json!("win_drag"));
    assert_eq!(
        drag_val["signature"],
        json!(win_drag_spec.render_signature())
    );
    for p in win_drag_spec.params {
        assert!(
            drag_text.contains(p.name),
            "help('win_drag') missing param '{}'",
            p.name
        );
    }

    // 3. help("nonexistent_fn") fails cleanly
    let out_missing = exec_raw(&mut session, r#"help("nonexistent_fn")"#);
    assert!(!out_missing.ok);

    // 4. Calling win_drag() with missing args includes rendered signature in error message
    let out_bad_call = exec_raw(&mut session, "win_drag()");
    assert!(!out_bad_call.ok);
    let msg = &out_bad_call.error.as_ref().unwrap().message;
    assert!(
        msg.contains(&win_drag_spec.render_signature()),
        "Expected rendered signature '{}' in error: {msg}",
        win_drag_spec.render_signature()
    );

    // 5. Passing a preview dict directly to view= extracts view_id seamlessly
    let img = session
        .images_mut()
        .insert(make_solid(16, 16, [10, 20, 30, 255]))
        .unwrap();
    let out_dict_view = exec_raw(
        &mut session,
        &format!(
            r#"
prev = img_for_ai("{id}", max_dim=16)
win_click(0x9999, 1, 1, view=prev)
"#,
            id = img.img_id
        ),
    );
    assert!(!out_dict_view.ok);
    let dict_err = &out_dict_view.error.as_ref().unwrap().message;
    assert!(
        dict_err.contains("view_hwnd_mismatch"),
        "Expected view=preview dict to resolve view_id and reach hwnd check, got: {dict_err}"
    );
    for p in &out_dict_view.images {
        let _ = std::fs::remove_file(&p.path);
    }

    // 6. Passing capture/preview dicts directly to img_* functions extracts img_id seamlessly
    let out_dict_img = exec_ok(
        &mut session,
        &format!(
            r#"
cap = {{"img_id": "{id}"}}
prev_from_dict = img_for_ai(cap, max_dim=16)
px = img_pixel(cap, 0, 0)
diff = img_diff(cap, prev_from_dict)
col = img_find_color(cap, [10, 20, 30], tolerance=0)
{{"px": px, "changed": diff["changed_pixels"], "count": col["count"]}}
"#,
            id = img.img_id
        ),
    );
    let dict_img_val = out_dict_img.result.unwrap();
    assert_eq!(dict_img_val["px"], json!([10, 20, 30, 255]));
    assert_eq!(dict_img_val["changed"], json!(0));
    assert_eq!(dict_img_val["count"], json!(256));
    for p in &out_dict_img.images {
        let _ = std::fs::remove_file(&p.path);
    }

    // 7. Passing a window dict directly to hwnd extracts hwnd (reaches window lookup, not type error)
    let out_dict_hwnd = exec_raw(&mut session, r#"win_info({"hwnd": 0x9999})"#);
    assert!(!out_dict_hwnd.ok);
    let hwnd_err = &out_dict_hwnd.error.as_ref().unwrap().message;
    assert!(
        !hwnd_err.contains("must be an int"),
        "Expected window dict to extract hwnd cleanly, got: {hwnd_err}"
    );

    // 8. Out-of-bounds region reminds caller that region uses [x, y, w, h]
    let out_bad_region = exec_raw(
        &mut session,
        &format!(
            r#"img_for_ai("{id}", region=[10, 10, 15, 15])"#,
            id = img.img_id
        ),
    );
    assert!(!out_bad_region.ok);
    let region_err = &out_bad_region.error.as_ref().unwrap().message;
    assert!(
        region_err.contains("region uses [x, y, w, h]"),
        "Expected [x, y, w, h] hint in region error, got: {region_err}"
    );

    // 9. Blocked import os stays ModuleNotFoundError and includes a plain-string path hint
    let out_os = exec_raw(&mut session, "import os");
    assert!(!out_os.ok);
    let os_err = out_os.error.as_ref().unwrap();
    assert_eq!(os_err.kind, "ModuleNotFoundError");
    assert!(
        os_err
            .hint
            .as_deref()
            .is_some_and(|h| h.contains("sys_paths()")),
        "Expected sys_paths() hint on blocked import os, got: {os_err:?}"
    );

    // 10. snap() accepts window dict / hwnd and reaches window validation cleanly
    let out_snap = exec_raw(&mut session, r#"snap({"hwnd": 0x9999}, max_dim=640)"#);
    assert!(!out_snap.ok);
    let snap_err = &out_snap.error.as_ref().unwrap().message;
    assert!(
        !snap_err.contains("unexpected keyword") && !snap_err.contains("must be an int"),
        "Expected snap() to parse args and reach window capture validation, got: {snap_err}"
    );

    // 11. img_find_color accepts '#RRGGBB' and '#RGB' hex strings as rgb
    let out_hex = exec_ok(
        &mut session,
        &format!(
            r##"
c6 = img_find_color("{id}", "#0A141E", tolerance=0)
c3 = img_find_color("{id}", "#000", tolerance=35)
{{"c6": c6["count"], "c3": c3["count"]}}
"##,
            id = img.img_id
        ),
    );
    let hex_val = out_hex.result.unwrap();
    assert_eq!(hex_val["c6"], json!(256));
    assert_eq!(hex_val["c3"], json!(256));
}

// ============================================================================
// R8: SKILL.md, AGENTS.md, & instructions.md Lockstep Validation
// ============================================================================

#[test]
fn skill_md_matches_host_functions_registry() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let skill_path = manifest_dir.join("plugin/skills/computer-use/SKILL.md");
    let agents_path = manifest_dir.join("plugin/rules/AGENTS.md");
    let instructions_path = manifest_dir.join("src/mcp/assets/instructions.md");

    let skill_md = std::fs::read_to_string(&skill_path)
        .unwrap_or_else(|e| panic!("Failed to read {}: {e}", skill_path.display()));
    let agents_md = std::fs::read_to_string(&agents_path)
        .unwrap_or_else(|e| panic!("Failed to read {}: {e}", agents_path.display()));
    let instructions_md = std::fs::read_to_string(&instructions_path)
        .unwrap_or_else(|e| panic!("Failed to read {}: {e}", instructions_path.display()));

    // 1. Zero Maya-specific hardcoding across SKILL.md, AGENTS.md, and MCP instructions
    for (label, content) in [
        ("SKILL.md", &skill_md),
        ("AGENTS.md", &agents_md),
        ("instructions.md", &instructions_md),
    ] {
        assert!(
            !content.to_ascii_lowercase().contains("maya"),
            "{label} must not contain Maya-specific hardcoding"
        );
    }

    // 2. AGENTS.md & instructions.md mention help() entry point
    assert!(
        agents_md.contains("help("),
        "AGENTS.md must reference help()"
    );
    assert!(
        instructions_md.contains("help("),
        "MCP instructions.md must reference help()"
    );

    // 3. Every HOST_FUNCTIONS entry's exact render_signature() appears inside backticks in SKILL.md
    let expected_sigs: HashSet<String> = HOST_FUNCTIONS
        .iter()
        .map(|spec| spec.render_signature())
        .collect();

    for spec in HOST_FUNCTIONS {
        let sig = spec.render_signature();
        let backticked = format!("`{sig}`");
        assert!(
            skill_md.contains(&backticked),
            "SKILL.md is missing exact backticked signature {backticked}"
        );
    }

    // 4. Verify the SKILL.md function reference table contains no unknown/stale signatures
    let mut table_sigs = Vec::new();
    for line in skill_md.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('|') {
            continue;
        }
        // Extract backticked `name(...)` tokens from markdown table rows
        let mut rest = trimmed;
        while let Some(start) = rest.find('`') {
            let after_start = &rest[start + 1..];
            let Some(end) = after_start.find('`') else {
                break;
            };
            let token = &after_start[..end];
            if let Some(paren) = token.find('(')
                && token.ends_with(')')
            {
                let fn_name = &token[..paren];
                if find_spec_by_name(fn_name).is_some()
                    || fn_name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    table_sigs.push((fn_name.to_string(), token.to_string()));
                }
            }
            rest = &after_start[end + 1..];
        }
    }

    for (fn_name, token) in &table_sigs {
        let spec = find_spec_by_name(fn_name).unwrap_or_else(|| {
            panic!("SKILL.md table references unknown function signature: `{token}`")
        });
        assert_eq!(
            token,
            &spec.render_signature(),
            "SKILL.md signature drift for '{fn_name}': found `{token}`, expected `{}`",
            spec.render_signature()
        );
    }

    let found_set: HashSet<String> = table_sigs.into_iter().map(|(_, s)| s).collect();
    assert_eq!(
        found_set, expected_sigs,
        "SKILL.md reference table signatures must match HOST_FUNCTIONS 1:1"
    );
}
