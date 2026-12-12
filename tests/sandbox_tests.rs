use serde_json::json;
use win_computer_use::image_store::NewImageParams;
use win_computer_use::mcp::{LiveMcpBackend, McpBackend};
use win_computer_use::sandbox::SandboxSession;
use win_computer_use::types::{CapabilitiesArgs, ExecArgs, ExecOutput};

fn exec_ok(session: &mut SandboxSession, code: &str) -> ExecOutput {
    let out = session
        .exec(ExecArgs {
            code: code.to_string(),
            timeout_ms: 5_000,
            return_image: false,
            reset_session: false,
        })
        .expect("SandboxSession::exec should not fail at transport level");
    assert!(
        out.ok,
        "Expected Python execution to succeed, got error: {:?}",
        out.error
    );
    out
}

fn exec_raw(session: &mut SandboxSession, code: &str, timeout_ms: u64, reset: bool) -> ExecOutput {
    session
        .exec(ExecArgs {
            code: code.to_string(),
            timeout_ms,
            return_image: false,
            reset_session: reset,
        })
        .expect("SandboxSession::exec should not fail at transport level")
}

#[test]
fn multi_call_python_state_and_functions_persist() {
    let mut session = SandboxSession::new().unwrap();

    let out1 = exec_ok(
        &mut session,
        r#"
acc = 10
items = ["alpha", "beta"]
def accumulate(delta, label):
    global acc
    acc = acc + delta
    items.append(label)
    print(f"added {label} -> {acc}")
    return {"acc": acc, "items": items}
"#,
    );
    assert_eq!(out1.stdout, "");
    assert_eq!(session.exec_count(), 1);

    let out2 = exec_ok(&mut session, r#"accumulate(5, "gamma")"#);
    assert_eq!(out2.stdout.trim(), "added gamma -> 15");
    assert_eq!(
        out2.result,
        Some(json!({
            "acc": 15,
            "items": ["alpha", "beta", "gamma"]
        }))
    );
    assert_eq!(session.exec_count(), 2);

    let out3 = exec_ok(&mut session, r#"accumulate(25, "delta")"#);
    assert_eq!(out3.stdout.trim(), "added delta -> 40");
    assert_eq!(
        out3.result,
        Some(json!({
            "acc": 40,
            "items": ["alpha", "beta", "gamma", "delta"]
        }))
    );
    assert_eq!(session.exec_count(), 3);
}

#[test]
fn try_except_and_repl_start_error_preserve_prior_variables() {
    let mut session = SandboxSession::new().unwrap();

    exec_ok(
        &mut session,
        r#"
preserved_num = 777
preserved_dict = {"status": "alive"}
def preserved_fn(x):
    return x * 2
"#,
    );

    // 1. Python try/except catches recoverable host validation/guardrail errors cleanly.
    let out_caught = exec_ok(
        &mut session,
        r#"
caught_msg = None
try:
    img_pixel("nonexistent_img_999", 0, 0)
except Exception as e:
    caught_msg = str(e)
caught_msg
"#,
    );
    let caught_str = out_caught.result.unwrap();
    assert!(
        caught_str.as_str().unwrap().contains("not_found"),
        "expected not_found error text, got {caught_str}"
    );

    // 2. Unhandled runtime error (ZeroDivisionError) via ReplStartError / runtime error.
    let out_runtime_err = exec_raw(&mut session, "broken_val = 10 / 0", 5_000, false);
    assert!(!out_runtime_err.ok);
    assert_eq!(
        out_runtime_err.error.as_ref().unwrap().kind,
        "ZeroDivisionError"
    );

    // 3. Syntax error via ReplStartError.
    let out_syntax_err = exec_raw(&mut session, "if True print('bad')", 5_000, false);
    assert!(!out_syntax_err.ok);
    assert_eq!(out_syntax_err.error.as_ref().unwrap().kind, "SyntaxError");

    // 4. Unhandled NameError.
    let out_name_err = exec_raw(&mut session, "does_not_exist + 1", 5_000, false);
    assert!(!out_name_err.ok);
    assert_eq!(out_name_err.error.as_ref().unwrap().kind, "NameError");

    // Verify all previously defined variables and functions survived intact.
    let out_after = exec_ok(
        &mut session,
        r#"[preserved_num, preserved_dict["status"], preserved_fn(21)]"#,
    );
    assert_eq!(out_after.result, Some(json!([777, "alive", 42])));
}

#[test]
fn timeout_ms_enforced_on_infinite_loops_and_excessive_sleeps() {
    let mut session = SandboxSession::new().unwrap();
    exec_ok(&mut session, "sentinel = 'still_here'");

    // Infinite loop must abort at ~timeout_ms
    let started_loop = std::time::Instant::now();
    let out_loop = exec_raw(&mut session, "while True:\n    pass", 150, false);
    let loop_elapsed = started_loop.elapsed();
    assert!(!out_loop.ok);
    assert_eq!(out_loop.error.as_ref().unwrap().kind, "timeout");
    assert!(
        loop_elapsed.as_millis() < 2_500,
        "Infinite loop timeout took too long: {loop_elapsed:?}"
    );

    // Excessive Python time.sleep must abort at ~timeout_ms
    let started_py_sleep = std::time::Instant::now();
    let out_py_sleep = exec_raw(&mut session, "import time\ntime.sleep(10.0)", 150, false);
    let py_sleep_elapsed = started_py_sleep.elapsed();
    assert!(!out_py_sleep.ok);
    assert_eq!(out_py_sleep.error.as_ref().unwrap().kind, "timeout");
    assert!(
        py_sleep_elapsed.as_millis() < 2_500,
        "time.sleep timeout took too long: {py_sleep_elapsed:?}"
    );

    // Session remains usable and prior state persists after timeouts
    let out_check = exec_ok(&mut session, "sentinel");
    assert_eq!(out_check.result, Some(json!("still_here")));
}

#[test]
fn reset_session_clears_python_state_and_image_view_registries() {
    let mut backend = LiveMcpBackend::new().unwrap();

    // Insert an image into the host registry and register a preview view via Python.
    let summary = backend
        .session_mut()
        .images_mut()
        .insert(NewImageParams {
            width: 8,
            height: 8,
            rgba: vec![200u8; 8 * 8 * 4],
            hwnd: 0x1234,
            origin_screen_x: 0,
            origin_screen_y: 0,
            window_offset_x: 0,
            window_offset_y: 0,
            dpi: 96,
            client_only: false,
            ..Default::default()
        })
        .unwrap();

    let setup_code = format!(
        r#"
user_var = 12345
preview = img_for_ai("{}", max_dim=8, summary="reset_test")
preview["view_id"]
"#,
        summary.img_id
    );
    let out1 = backend
        .exec(ExecArgs {
            code: setup_code,
            timeout_ms: 5_000,
            return_image: false,
            reset_session: false,
        })
        .unwrap();
    assert!(out1.ok, "err: {:?}", out1.error);
    let view_id = out1.result.unwrap().as_str().unwrap().to_string();
    for img in &out1.images {
        let _ = std::fs::remove_file(&img.path);
    }

    let cap_before = backend.capabilities(CapabilitiesArgs::default()).unwrap();
    assert_eq!(cap_before.session.exec_count, 1);
    assert_eq!(cap_before.session.image_handles, 1);
    assert_eq!(cap_before.session.preview_views, 1);

    // Now run with reset_session=true and verify old variable, img_id, and view_id are gone.
    let reset_code = format!(
        r#"
var_missing = False
try:
    _ = user_var
except NameError:
    var_missing = True

img_missing = False
try:
    img_pixel("{}", 0, 0)
except Exception:
    img_missing = True

view_missing = False
try:
    win_click(0x1234, 1, 1, view="{}")
except Exception:
    view_missing = True

fresh_var = "clean"
[var_missing, img_missing, view_missing, fresh_var]
"#,
        summary.img_id, view_id
    );

    let out2 = backend
        .exec(ExecArgs {
            code: reset_code,
            timeout_ms: 5_000,
            return_image: false,
            reset_session: true,
        })
        .unwrap();
    assert!(out2.ok, "err: {:?}", out2.error);
    assert_eq!(out2.result, Some(json!([true, true, true, "clean"])));

    let cap_after = backend.capabilities(CapabilitiesArgs::default()).unwrap();
    assert_eq!(cap_after.session.exec_count, 1);
    assert_eq!(cap_after.session.image_handles, 0);
    assert_eq!(cap_after.session.preview_views, 0);
}

#[test]
fn ambient_fs_env_and_network_isolation_enforced() {
    let mut session = SandboxSession::new().unwrap();

    // open(...) must be blocked
    let out_open = exec_raw(
        &mut session,
        r#"open("C:\\Windows\\win.ini", "r").read()"#,
        5_000,
        false,
    );
    assert!(!out_open.ok, "open() must not succeed in sandbox");

    // os.environ must be blocked / unavailable
    let out_environ = exec_raw(&mut session, "import os\nos.environ", 5_000, false);
    assert!(!out_environ.ok, "os.environ must not succeed in sandbox");

    // os.getenv must be blocked
    let out_getenv = exec_raw(
        &mut session,
        "import os\nos.getenv('SYSTEMROOT')",
        5_000,
        false,
    );
    assert!(!out_getenv.ok, "os.getenv must not succeed in sandbox");

    // socket / urllib / subprocess must not be available
    let out_net = exec_raw(&mut session, "import socket\nsocket.socket()", 5_000, false);
    assert!(!out_net.ok, "socket must not succeed in sandbox");

    let out_sub = exec_raw(&mut session, "import subprocess", 5_000, false);
    assert!(!out_sub.ok, "subprocess must not succeed in sandbox");
}
