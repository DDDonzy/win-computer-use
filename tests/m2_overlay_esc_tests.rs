use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use win_computer_use::image_store::NewImageParams;
use win_computer_use::input::is_emergency_stopped;
use win_computer_use::mcp::{LiveMcpBackend, McpServer};
use win_computer_use::platform::overlay::{
    OverlayVisualState, OverlayWindowSnapshot, acquire_global_state_test_lock,
    current_esc_monitor_mode, current_overlay_state, ensure_overlay_initialized, esc_trigger_seq,
    handle_ll_esc_key_event, is_active_task, is_overlay_hwnd, overlay_hwnds, overlay_snapshot,
    process_esc_event, set_active_task_for_test, set_esc_suppressed_for_test, set_overlay_state,
};
use win_computer_use::sandbox::SandboxSession;
use win_computer_use::types::{CancelToken, ExecArgs, ExecOutput};

const WS_EX_TOPMOST_FLAG: u32 = 0x0000_0008;
const WS_EX_TRANSPARENT_FLAG: u32 = 0x0000_0020;
const WS_EX_TOOLWINDOW_FLAG: u32 = 0x0000_0080;
const WS_EX_LAYERED_FLAG: u32 = 0x0008_0000;
const WS_EX_NOACTIVATE_FLAG: u32 = 0x0800_0000;
const WDA_EXCLUDEFROMCAPTURE_FLAG: u32 = 0x0000_0011;

struct GlobalOverlayTestGuard;

impl Drop for GlobalOverlayTestGuard {
    fn drop(&mut self) {
        let _ = handle_ll_esc_key_event(false);
        set_esc_suppressed_for_test(false);
        set_active_task_for_test(false, None);
        set_overlay_state(OverlayVisualState::Idle);
    }
}

fn exec_raw(session: &mut SandboxSession, code: &str, timeout_ms: u64) -> ExecOutput {
    session
        .exec(ExecArgs {
            code: code.to_string(),
            timeout_ms,
            return_image: false,
            reset_session: false,
        })
        .expect("SandboxSession::exec should not fail at transport level")
}

fn exec_ok(session: &mut SandboxSession, code: &str) -> ExecOutput {
    let out = exec_raw(session, code, 5_000);
    assert!(
        out.ok,
        "Expected Python execution to succeed, got error: {:?}",
        out.error
    );
    out
}

fn insert_test_image(session: &mut SandboxSession) -> String {
    session
        .images_mut()
        .insert(NewImageParams {
            width: 8,
            height: 8,
            rgba: vec![120u8; 8 * 8 * 4],
            hwnd: 0x1234,
            origin_screen_x: 0,
            origin_screen_y: 0,
            window_offset_x: 0,
            window_offset_y: 0,
            dpi: 96,
            client_only: false,
            ..Default::default()
        })
        .unwrap()
        .img_id
}

// ============================================================================
// R6: Stateless One-Shot Esc Abort & Event-Driven Edge Semantics
// ============================================================================

#[test]
fn r6_process_esc_event_edge_idle_and_suppression_semantics() {
    let _lock = acquire_global_state_test_lock();

    // Idle (active_task = false): Esc press never triggers
    assert!(!process_esc_event(false, false, true, false));
    assert!(!process_esc_event(false, false, true, true));
    assert!(!process_esc_event(false, false, false, false));

    // Active task, unsuppressed, rising key-down edge: triggers immediately
    assert!(process_esc_event(true, false, true, false));

    // Auto-repeat while held (was_down = true) and key-up (is_key_down = false): ignored
    assert!(!process_esc_event(true, false, true, true));
    assert!(!process_esc_event(true, false, false, true));
    assert!(!process_esc_event(true, false, false, false));

    // Inside EscSuppressionGuard window (suppressed = true): ignored
    assert!(!process_esc_event(true, true, true, false));
    assert!(!process_esc_event(true, true, true, true));
}

#[test]
fn r6_idle_esc_does_not_trigger_or_affect_new_tasks() {
    let _lock = acquire_global_state_test_lock();
    let _guard = GlobalOverlayTestGuard;

    let seq_before = esc_trigger_seq();
    assert!(!process_esc_event(false, false, true, false));
    assert!(!handle_ll_esc_key_event(true));
    assert!(!handle_ll_esc_key_event(false));
    assert_eq!(esc_trigger_seq(), seq_before);
    assert!(!is_emergency_stopped());

    let mut session = SandboxSession::new().unwrap();
    let out = exec_ok(&mut session, "1 + 2");
    assert_eq!(out.result, Some(json!(3)));
}

#[test]
fn r6_ll_esc_edge_triggers_cancel_token_without_sticky_lock_and_respects_suppression() {
    let _lock = acquire_global_state_test_lock();
    let _guard = GlobalOverlayTestGuard;

    let token = CancelToken::new();
    set_active_task_for_test(true, Some(token.clone()));
    let seq_before = esc_trigger_seq();

    // Suppressed Esc (e.g. EscSuppressionGuard active) does not trigger stop or cancel token
    set_esc_suppressed_for_test(true);
    assert!(!handle_ll_esc_key_event(true));
    assert!(!handle_ll_esc_key_event(false));
    assert_eq!(esc_trigger_seq(), seq_before);
    assert!(!token.is_cancelled());

    // Unsuppressed rising Esc edge during active task cancels token + increments seq without sticky lock
    set_esc_suppressed_for_test(false);
    assert!(handle_ll_esc_key_event(true));
    assert_eq!(esc_trigger_seq(), seq_before + 1);
    assert!(token.is_cancelled());
    assert!(token.is_esc_cancelled());
    assert!(
        !is_emergency_stopped(),
        "Stateless Esc abort must NOT persist a global sticky lock"
    );
    // Auto-repeat while held does not re-trigger
    assert!(!handle_ll_esc_key_event(true));
    assert!(!handle_ll_esc_key_event(false));
}

#[test]
fn r6_active_esc_aborts_current_exec_statelessly_and_next_exec_runs_directly() {
    let _lock = acquire_global_state_test_lock();
    let _guard = GlobalOverlayTestGuard;

    let mut session = SandboxSession::new().unwrap();
    let img_id = insert_test_image(&mut session);
    exec_ok(&mut session, "x = 123");

    // Wait until exec enters active-task state, then trigger Esc from a background thread
    let trigger_handle = std::thread::spawn(|| {
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while !is_active_task() && Instant::now() < wait_deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(is_active_task(), "exec never entered active-task state");
        std::thread::sleep(Duration::from_millis(20));
        assert!(handle_ll_esc_key_event(true));
        let _ = handle_ll_esc_key_event(false);
    });

    let started = Instant::now();
    let out = exec_raw(
        &mut session,
        r#"
import time
time.sleep(3.0)
x = 999
"#,
        5_000,
    );
    let elapsed = started.elapsed();
    trigger_handle.join().unwrap();

    assert!(!out.ok, "Active Esc abort must fail the running exec");
    assert_eq!(out.error.as_ref().unwrap().kind, "user_aborted");
    assert_eq!(
        out.execution.as_ref().and_then(|e| e.status.as_deref()),
        Some("user_aborted")
    );
    assert!(out.telemetry.aborted_by_user);
    assert!(!is_emergency_stopped());
    assert!(
        elapsed < Duration::from_millis(1_000),
        "Active Esc abort took too long: {elapsed:?}"
    );

    // Subsequent fresh exec runs immediately with zero lock, zero popup, preserving REPL + handles
    let next = exec_ok(
        &mut session,
        &format!(r#"{{"x": x, "px": img_pixel("{img_id}", 0, 0)}}"#),
    );
    assert_eq!(
        next.result,
        Some(json!({
            "x": 123,
            "px": [120, 120, 120, 120]
        }))
    );
    assert!(!next.telemetry.aborted_by_user);
}

// ============================================================================
// R9: Overlay Attributes & Self-Exclusion
// ============================================================================

#[test]
fn r9_overlay_snapshot_styles_affinity_and_self_exclusion() {
    let _lock = acquire_global_state_test_lock();
    let _guard = GlobalOverlayTestGuard;

    ensure_overlay_initialized();

    let mode = current_esc_monitor_mode();
    assert!(
        matches!(mode, "wh_keyboard_ll" | "polling_fallback" | "disabled"),
        "Unexpected esc_monitor mode: {mode}"
    );

    let hwnds = overlay_hwnds();
    let snapshots: Vec<OverlayWindowSnapshot> = overlay_snapshot();

    if hwnds.is_empty() {
        // Restricted/headless desktop fallback: degraded silently without panic
        assert!(snapshots.is_empty());
        assert!(matches!(mode, "polling_fallback" | "disabled"));
    } else {
        assert_eq!(snapshots.len(), hwnds.len());
        for snap in &snapshots {
            assert!(is_overlay_hwnd(snap.hwnd));
            assert_eq!(snap.state, OverlayVisualState::Idle);
            assert_ne!(snap.ex_style & WS_EX_TRANSPARENT_FLAG, 0);
            assert_ne!(snap.ex_style & WS_EX_LAYERED_FLAG, 0);
            assert_ne!(snap.ex_style & WS_EX_TOPMOST_FLAG, 0);
            assert_ne!(snap.ex_style & WS_EX_NOACTIVATE_FLAG, 0);
            assert_ne!(snap.ex_style & WS_EX_TOOLWINDOW_FLAG, 0);
            assert_eq!(snap.display_affinity, WDA_EXCLUDEFROMCAPTURE_FLAG);
            assert!(snap.self_excluded);
        }

        set_overlay_state(OverlayVisualState::BackgroundActive);
        assert_eq!(
            current_overlay_state(),
            OverlayVisualState::BackgroundActive
        );
        set_overlay_state(OverlayVisualState::ForegroundTakeover);
        assert_eq!(
            current_overlay_state(),
            OverlayVisualState::ForegroundTakeover
        );
        set_overlay_state(OverlayVisualState::Idle);
        assert_eq!(current_overlay_state(), OverlayVisualState::Idle);
    }
}

#[test]
fn r6_active_esc_over_mcp_stdio_aborts_running_and_queued_then_allows_fresh_request() {
    let _lock = acquire_global_state_test_lock();
    let _guard = GlobalOverlayTestGuard;

    let (req_rx, mut req_tx) = std::io::pipe().unwrap();
    let (resp_rx_pipe, resp_tx_pipe) = std::io::pipe().unwrap();

    let backend = LiveMcpBackend::new().unwrap();
    let mut server = McpServer::new(backend);
    let server_handle =
        std::thread::spawn(move || server.run_stdio_io(BufReader::new(req_rx), resp_tx_pipe));

    let (tx, resp_rx) = mpsc::channel::<Value>();
    let reader_handle = std::thread::spawn(move || {
        let mut reader = BufReader::new(resp_rx_pipe);
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        let val: Value = serde_json::from_str(trimmed).unwrap();
                        if tx.send(val).is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });

    // Send id=1 (active) + id=2 (queued before Esc)
    let send_req = |tx_pipe: &mut std::io::PipeWriter, val: Value| {
        let s = serde_json::to_string(&val).unwrap();
        tx_pipe.write_all(s.as_bytes()).unwrap();
        tx_pipe.write_all(b"\n").unwrap();
        tx_pipe.flush().unwrap();
    };

    send_req(
        &mut req_tx,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "computer_exec",
                "arguments": {
                    "code": "import time\ntime.sleep(3.0)",
                    "timeout_ms": 5000
                }
            }
        }),
    );

    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while !is_active_task() && Instant::now() < wait_deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(is_active_task(), "MCP exec never entered active-task state");

    // Queue id=2 while id=1 is running
    send_req(
        &mut req_tx,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "computer_exec",
                "arguments": {
                    "code": "queued_ran = True",
                    "timeout_ms": 5000
                }
            }
        }),
    );
    std::thread::sleep(Duration::from_millis(30));

    // User presses Esc -> aborts running id=1 AND already-queued id=2
    assert!(handle_ll_esc_key_event(true));
    let _ = handle_ll_esc_key_event(false);

    let resp1 = resp_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("Esc-aborted MCP request id=1 MUST emit a JSON-RPC response");
    assert_eq!(resp1["id"], 1);
    assert_eq!(resp1["result"]["isError"], true);
    let body1: Value =
        serde_json::from_str(resp1["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body1["ok"], false);
    assert_eq!(body1["error"]["kind"], "user_aborted");
    assert_eq!(body1["execution"]["status"], "user_aborted");
    assert_eq!(body1["telemetry"]["aborted_by_user"], true);

    let resp2 = resp_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("Already-queued MCP request id=2 MUST emit user_aborted response");
    assert_eq!(resp2["id"], 2);
    assert_eq!(resp2["result"]["isError"], true);
    let body2: Value =
        serde_json::from_str(resp2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body2["ok"], false);
    assert_eq!(body2["error"]["kind"], "user_aborted");
    assert_eq!(body2["execution"]["status"], "user_aborted");
    assert_eq!(body2["telemetry"]["aborted_by_user"], true);

    // Fresh request id=3 sent AFTER Esc runs directly with zero lock and verifies id=2 never ran
    send_req(
        &mut req_tx,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "computer_exec",
                "arguments": {
                    "code": "try:\n    _ = queued_ran\n    ran = True\nexcept NameError:\n    ran = False\nran",
                    "timeout_ms": 5000
                }
            }
        }),
    );
    let resp3 = resp_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("Fresh MCP request id=3 after Esc MUST execute immediately");
    assert_eq!(resp3["id"], 3);
    assert_eq!(resp3["result"]["isError"], false);
    let body3: Value =
        serde_json::from_str(resp3["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body3["ok"], true);
    assert_eq!(body3["result"], json!(false));

    drop(req_tx);
    server_handle.join().unwrap().unwrap();
    let _ = reader_handle.join();
    assert!(resp_rx.try_recv().is_err());
}
