use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};
use win_computer_use::config::RuntimeConfig;
use win_computer_use::error::{AppError, AppResult};
use win_computer_use::input::{InputReleaseGuard, MouseButton};
use win_computer_use::mcp::{
    CancelToken, CapabilitiesReader, ExecContext, LiveMcpBackend, McpBackend, McpServer,
    WorkerEvent, WorkerEventSink,
};
use win_computer_use::ocr;
use win_computer_use::sandbox::SandboxSession;
use win_computer_use::types::{
    CapabilitiesArgs, CapabilitiesReport, DesktopInfo, DpiInfo, ExecArgs, ExecOutput, ImeInfo,
    OcrInfo, ServerInfo, SessionInfo, Telemetry, TiersInfo,
};
use win_computer_use::uia::UiaClient;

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

struct RecordingObserver {
    events: Mutex<Vec<(Instant, WorkerEvent)>>,
    cv: Condvar,
    tx: mpsc::Sender<WorkerEvent>,
}

impl RecordingObserver {
    fn new() -> (Arc<Self>, mpsc::Receiver<WorkerEvent>) {
        let (tx, rx) = mpsc::channel();
        (
            Arc::new(Self {
                events: Mutex::new(Vec::new()),
                cv: Condvar::new(),
                tx,
            }),
            rx,
        )
    }

    fn snapshot(&self) -> Vec<WorkerEvent> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|(_, ev)| ev.clone())
            .collect()
    }

    fn wait_until<F>(&self, timeout: Duration, mut pred: F)
    where
        F: FnMut(&[WorkerEvent]) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut guard = self.events.lock().unwrap();
        loop {
            let snap: Vec<WorkerEvent> = guard.iter().map(|(_, ev)| ev.clone()).collect();
            if pred(&snap) {
                return;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(
                !rem.is_zero(),
                "Timed out waiting for recorded WorkerEvents; recorded={snap:?}"
            );
            let (next_guard, res) = self.cv.wait_timeout(guard, rem).unwrap();
            guard = next_guard;
            if res.timed_out() {
                let snap: Vec<WorkerEvent> = guard.iter().map(|(_, ev)| ev.clone()).collect();
                assert!(
                    pred(&snap),
                    "Timed out waiting for recorded WorkerEvents; recorded={snap:?}"
                );
                return;
            }
        }
    }
}

impl WorkerEventSink for RecordingObserver {
    fn on_event(&self, event: WorkerEvent) {
        {
            let mut guard = self.events.lock().unwrap();
            guard.push((Instant::now(), event.clone()));
            self.cv.notify_all();
        }
        let _ = self.tx.send(event);
    }
}

fn wait_for_event<F>(
    rx: &mpsc::Receiver<WorkerEvent>,
    timeout: Duration,
    mut pred: F,
) -> WorkerEvent
where
    F: FnMut(&WorkerEvent) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(!rem.is_zero(), "Timed out waiting for expected WorkerEvent");
        match rx.recv_timeout(rem) {
            Ok(ev) if pred(&ev) => return ev,
            Ok(_) => continue,
            Err(err) => panic!("Timed out waiting for WorkerEvent: {err}"),
        }
    }
}

struct PipeMcpClient {
    writer: std::io::PipeWriter,
    resp_rx: mpsc::Receiver<Value>,
    reader_handle: Option<std::thread::JoinHandle<()>>,
    server_handle: Option<std::thread::JoinHandle<std::io::Result<()>>>,
}

impl PipeMcpClient {
    fn spawn<B: McpBackend + Send + 'static>(
        mut server: McpServer<B>,
        observer: Option<Arc<dyn WorkerEventSink>>,
    ) -> Self {
        let (req_rx, req_tx) = std::io::pipe().expect("Failed to create request pipe");
        let (resp_rx_pipe, resp_tx_pipe) = std::io::pipe().expect("Failed to create response pipe");

        let server_handle = std::thread::spawn(move || {
            server.run_stdio_io_with_observer(BufReader::new(req_rx), resp_tx_pipe, observer)
        });

        let (tx, resp_rx) = mpsc::channel();
        let reader_handle = std::thread::spawn(move || {
            let mut reader = BufReader::new(resp_rx_pipe);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let val: Value = serde_json::from_str(trimmed).unwrap_or_else(|e| {
                            panic!("Invalid JSON-RPC output line: {e}, raw={trimmed:?}")
                        });
                        if tx.send(val).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        Self {
            writer: req_tx,
            resp_rx,
            reader_handle: Some(reader_handle),
            server_handle: Some(server_handle),
        }
    }

    fn send(&mut self, msg: &Value) {
        let line = serde_json::to_string(msg).unwrap();
        self.writer.write_all(line.as_bytes()).unwrap();
        self.writer.write_all(b"\n").unwrap();
        self.writer.flush().unwrap();
    }

    fn recv(&self, timeout: Duration) -> Value {
        self.resp_rx
            .recv_timeout(timeout)
            .expect("Timed out waiting for JSON-RPC response")
    }

    fn shutdown(mut self) -> Vec<Value> {
        drop(self.writer);
        if let Some(h) = self.server_handle.take() {
            let res = h.join().expect("MCP server thread panicked");
            res.expect("MCP server returned IO error");
        }
        if let Some(h) = self.reader_handle.take() {
            let _ = h.join();
        }
        let mut remaining = Vec::new();
        while let Ok(v) = self.resp_rx.try_recv() {
            remaining.push(v);
        }
        remaining
    }
}

fn parse_tool_json(resp: &Value) -> Value {
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("Expected TextContent payload");
    serde_json::from_str(text).expect("Expected JSON inside TextContent")
}

// ============================================================================
// R1: Three-Clock Mixed Wait & Expired Queued Request
// ============================================================================

#[test]
fn r1_mixed_host_sleep_and_overbudget_compute_respects_250ms_timeout_and_preserves_globals() {
    let mut session = SandboxSession::new().unwrap();
    exec_ok(
        &mut session,
        r#"
preserved_val = "r1_alive"
def preserved_fn(n):
    return n + 10
"#,
    );

    let started = Instant::now();
    let out = exec_raw(
        &mut session,
        r#"
wait_for_window(title="__agy_never_matching_window_r1__", timeout_ms=180)
total = 0
for i in range(5_000_000):
    total += i
total
"#,
        250,
        false,
    );
    let elapsed = started.elapsed();

    assert!(
        !out.ok,
        "Mixed host wait_for_window(180ms) + over-budget compute under 250ms MUST NOT return ok: true (elapsed={elapsed:?}, out={out:?})"
    );
    assert_eq!(out.error.as_ref().unwrap().kind, "timeout");
    assert!(
        elapsed < Duration::from_millis(1_500),
        "250ms mixed wait timeout took too long: {elapsed:?}"
    );

    let after = exec_ok(&mut session, "[preserved_val, preserved_fn(32)]");
    assert_eq!(after.result, Some(json!(["r1_alive", 42])));
}

#[test]
fn r1_mixed_python_time_sleep_and_overbudget_compute_respects_250ms_timeout() {
    let mut session = SandboxSession::new().unwrap();
    exec_ok(&mut session, "keep_after_py_sleep = 777");

    let started = Instant::now();
    let out = exec_raw(
        &mut session,
        r#"
import time
time.sleep(0.18)
total = 0
for i in range(5_000_000):
    total += i
total
"#,
        250,
        false,
    );
    let elapsed = started.elapsed();

    assert!(
        !out.ok,
        "Mixed time.sleep(0.18) + over-budget compute under 250ms MUST NOT return ok: true (elapsed={elapsed:?}, out={out:?})"
    );
    assert_eq!(out.error.as_ref().unwrap().kind, "timeout");
    assert!(
        elapsed < Duration::from_millis(1_500),
        "250ms Python time.sleep mixed wait took too long: {elapsed:?}"
    );

    let after = exec_ok(&mut session, "keep_after_py_sleep");
    assert_eq!(after.result, Some(json!(777)));
}

#[test]
fn r1_expired_queued_request_returns_timeout_without_running_reset_session() {
    let backend = LiveMcpBackend::new().unwrap();
    let client = PipeMcpClient::spawn(McpServer::new(backend), None);
    let mut client = client;

    // 1. Seed session state
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "computer_exec",
            "arguments": { "code": "keep_me = 'intact'", "timeout_ms": 5000 }
        }
    }));
    let r1 = client.recv(Duration::from_secs(5));
    assert_eq!(r1["id"], 1);
    assert_eq!(r1["result"]["isError"], false);

    // 2. Send a 350ms sleep (id=2), then immediately queue a 100ms-timeout request with reset_session=True (id=3)
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "computer_exec",
            "arguments": { "code": "import time\ntime.sleep(0.35)\n'slow_ok'", "timeout_ms": 5000 }
        }
    }));
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "computer_exec",
            "arguments": {
                "code": "keep_me = 'wiped'",
                "timeout_ms": 100,
                "reset_session": true
            }
        }
    }));

    let r2 = client.recv(Duration::from_secs(5));
    assert_eq!(r2["id"], 2);
    assert_eq!(r2["result"]["isError"], false);
    assert_eq!(parse_tool_json(&r2)["result"], json!("slow_ok"));

    let r3 = client.recv(Duration::from_secs(5));
    assert_eq!(r3["id"], 3);
    assert_eq!(r3["result"]["isError"], true);
    let r3_body = parse_tool_json(&r3);
    assert_eq!(r3_body["ok"], false);
    assert_eq!(r3_body["error"]["kind"], "timeout");

    // 3. Verify prior session variable survived (reset_session was NOT executed for expired request)
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "computer_exec",
            "arguments": { "code": "keep_me", "timeout_ms": 5000 }
        }
    }));
    let r4 = client.recv(Duration::from_secs(5));
    assert_eq!(r4["id"], 4);
    assert_eq!(r4["result"]["isError"], false);
    assert_eq!(parse_tool_json(&r4)["result"], json!("intact"));

    let leftover = client.shutdown();
    assert!(
        leftover.is_empty(),
        "Unexpected extra responses: {leftover:?}"
    );
}

// ============================================================================
// R2: Async Cancellation, Non-Blocking Ping/Capabilities, Compute Turn Cap
// ============================================================================

#[test]
fn r2_queued_cancellation_skips_reset_and_emits_no_response() {
    let backend = LiveMcpBackend::new().unwrap();
    let (observer, ev_rx) = RecordingObserver::new();
    let mut client = PipeMcpClient::spawn(McpServer::new(backend), Some(observer.clone()));

    // 1. Seed session variable
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "computer_exec",
            "arguments": { "code": "persist_var = 'still_alive'", "timeout_ms": 5000 }
        }
    }));
    let r1 = client.recv(Duration::from_secs(5));
    assert_eq!(r1["id"], 1);
    assert_eq!(r1["result"]["isError"], false);

    // 2. Start an active sleep(350) (id=2) and wait until worker starts it
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "computer_exec",
            "arguments": { "code": "import time\ntime.sleep(0.35)\n'active_done'", "timeout_ms": 5000 }
        }
    }));
    wait_for_event(
        &ev_rx,
        Duration::from_secs(3),
        |ev| matches!(ev, WorkerEvent::Started { request_id } if *request_id == json!(2)),
    );

    // 3. Queue id=3 with reset_session=True, wait for Queued event, then cancel id=3
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "computer_exec",
            "arguments": {
                "code": "persist_var = 'reset_happened'",
                "timeout_ms": 5000,
                "reset_session": true
            }
        }
    }));
    wait_for_event(
        &ev_rx,
        Duration::from_secs(3),
        |ev| matches!(ev, WorkerEvent::Queued { request_id } if *request_id == json!(3)),
    );

    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": 3, "reason": "user_cancelled_queued" }
    }));

    observer.wait_until(Duration::from_secs(3), |events| {
        let has_cancelled_3 = events
            .iter()
            .any(|ev| matches!(ev, WorkerEvent::Cancelled { request_id, .. } if *request_id == json!(3)));
        let has_completed_2 = events
            .iter()
            .any(|ev| matches!(ev, WorkerEvent::Completed { request_id, ok: true } if *request_id == json!(2)));
        has_cancelled_3 && has_completed_2
    });

    let r2 = client.recv(Duration::from_secs(5));
    assert_eq!(r2["id"], 2);
    assert_eq!(parse_tool_json(&r2)["result"], json!("active_done"));

    // 4. Verify session variable survived (reset_session was skipped) and id=3 emitted no response
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "computer_exec",
            "arguments": { "code": "persist_var", "timeout_ms": 5000 }
        }
    }));
    let r4 = client.recv(Duration::from_secs(5));
    assert_eq!(
        r4["id"], 4,
        "Cancelled queued id=3 must NOT emit a response; got {r4:?}"
    );
    assert_eq!(parse_tool_json(&r4)["result"], json!("still_alive"));

    let leftover = client.shutdown();
    assert!(
        leftover.is_empty(),
        "Unexpected extra responses: {leftover:?}"
    );

    let events = observer.snapshot();
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, WorkerEvent::Started { request_id } if *request_id == json!(3))),
        "Cancelled queued request id=3 must never enter Started: {events:?}"
    );
}

#[test]
fn r2_active_sleep_cancelled_promptly_while_ping_and_capabilities_stay_nonblocking() {
    let backend = LiveMcpBackend::new().unwrap();
    let (observer, ev_rx) = RecordingObserver::new();
    let mut client = PipeMcpClient::spawn(McpServer::new(backend), Some(observer));

    // 1. Start sleep(5000) followed by trailing sentinel assignment (id=1)
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "computer_exec",
            "arguments": {
                "code": "import time\ntime.sleep(5.0)\ntrail_sentinel = 'executed'",
                "timeout_ms": 10000
            }
        }
    }));
    wait_for_event(
        &ev_rx,
        Duration::from_secs(3),
        |ev| matches!(ev, WorkerEvent::Started { request_id } if *request_id == json!(1)),
    );

    std::thread::sleep(Duration::from_millis(50));

    // 2. Send ping while sleep(5000) is active -> must respond in < 50ms
    let ping_t0 = Instant::now();
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "ping"
    }));
    let ping_resp = client.recv(Duration::from_secs(2));
    let ping_elapsed = ping_t0.elapsed();
    assert_eq!(ping_resp["id"], 2);
    assert_eq!(ping_resp["result"], json!({}));
    assert!(
        ping_elapsed < Duration::from_millis(50),
        "ping took too long while worker was busy: {ping_elapsed:?}"
    );

    // 3. Send computer_capabilities while sleep(5000) is active -> non-blocking
    let cap_t0 = Instant::now();
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "computer_capabilities",
            "arguments": { "include_monitors": false, "include_ocr_languages": true }
        }
    }));
    let cap_resp = client.recv(Duration::from_secs(2));
    let cap_elapsed = cap_t0.elapsed();
    assert_eq!(cap_resp["id"], 3);
    assert_eq!(cap_resp["result"]["isError"], false);
    assert!(
        cap_elapsed < Duration::from_millis(1_000),
        "computer_capabilities blocked on active sleep: {cap_elapsed:?}"
    );

    // 4. Cancel active sleep(5000) (id=1) -> cancels cleanly in < 150ms (well under 500ms)
    let cancel_t0 = Instant::now();
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": 1 }
    }));
    wait_for_event(
        &ev_rx,
        Duration::from_secs(2),
        |ev| matches!(ev, WorkerEvent::Cancelled { request_id, .. } if *request_id == json!(1)),
    );
    let cancel_elapsed = cancel_t0.elapsed();
    assert!(
        cancel_elapsed < Duration::from_millis(200),
        "Active sleep cancellation took too long: {cancel_elapsed:?}"
    );

    // 5. Verify capabilities.session.last_execution matches request_id=1 and status == "cancelled"
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "computer_capabilities",
            "arguments": { "include_monitors": false, "include_ocr_languages": false }
        }
    }));
    let cap_after_resp = client.recv(Duration::from_secs(2));
    assert_eq!(
        cap_after_resp["id"], 4,
        "Cancelled id=1 must NOT emit a response; got {cap_after_resp:?}"
    );
    let cap_after = parse_tool_json(&cap_after_resp);
    let last_exec = &cap_after["session"]["last_execution"];
    assert_eq!(last_exec["request_id"], json!(1));
    assert_eq!(last_exec["status"], json!("cancelled"));

    // 6. Verify trailing sentinel assignment never executed
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "tools/call",
        "params": {
            "name": "computer_exec",
            "arguments": { "code": "trail_sentinel", "timeout_ms": 5000 }
        }
    }));
    let sentinel_resp = client.recv(Duration::from_secs(5));
    assert_eq!(sentinel_resp["id"], 5);
    assert_eq!(sentinel_resp["result"]["isError"], true);
    let sentinel_body = parse_tool_json(&sentinel_resp);
    assert_eq!(sentinel_body["ok"], false);
    assert_eq!(sentinel_body["error"]["kind"], "NameError");

    let leftover = client.shutdown();
    assert!(
        leftover.is_empty(),
        "Unexpected extra responses: {leftover:?}"
    );
}

struct BlockingMockBackend {
    exec_started: Arc<AtomicBool>,
    cap_calls: Arc<AtomicUsize>,
    last_execution: Arc<Mutex<Option<win_computer_use::types::ExecutionState>>>,
}

struct MockCapReader {
    cap_calls: Arc<AtomicUsize>,
    last_execution: Arc<Mutex<Option<win_computer_use::types::ExecutionState>>>,
}

impl CapabilitiesReader for MockCapReader {
    fn capabilities(&self, _args: CapabilitiesArgs) -> AppResult<CapabilitiesReport> {
        self.cap_calls.fetch_add(1, Ordering::SeqCst);
        Ok(CapabilitiesReport {
            server: ServerInfo {
                name: "win-computer-use".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                sandbox: "rustpython-0.6.0".to_string(),
                max_turn_ms: 2_000,
                esc_monitor: "disabled".to_string(),
            },
            dpi: DpiInfo {
                awareness: "PerMonitorV2".to_string(),
                system_dpi: 96,
                monitors: Vec::new(),
            },
            desktop: DesktopInfo {
                thread_desktop: "Default".to_string(),
                launch_target_desktop: "WinSta0\\Default".to_string(),
            },
            ime: ImeInfo {
                foreground_hwnd: "0x0".to_string(),
                ime_open: false,
                layout_klid: "unknown".to_string(),
            },
            ocr: OcrInfo {
                available: false,
                languages: Vec::new(),
            },
            tiers: TiersInfo {
                tier1_uia: true,
                tier2_win32_bg: true,
                tier3_takeover: true,
                app_launch: true,
            },
            session: SessionInfo {
                exec_count: 1,
                image_handles: 0,
                preview_views: 0,
                last_execution: self.last_execution.lock().unwrap().clone(),
            },
        })
    }
}

impl McpBackend for BlockingMockBackend {
    fn capabilities(&mut self, args: CapabilitiesArgs) -> AppResult<CapabilitiesReport> {
        self.clone_capabilities_reader().unwrap().capabilities(args)
    }

    fn exec(&mut self, _args: ExecArgs) -> AppResult<ExecOutput> {
        unreachable!("exec_with_context should be invoked by worker")
    }

    fn clone_capabilities_reader(&self) -> Option<Box<dyn CapabilitiesReader>> {
        Some(Box::new(MockCapReader {
            cap_calls: Arc::clone(&self.cap_calls),
            last_execution: Arc::clone(&self.last_execution),
        }))
    }

    fn exec_with_context(&mut self, _args: ExecArgs, ctx: ExecContext) -> AppResult<ExecOutput> {
        self.exec_started.store(true, Ordering::Release);
        while !ctx.cancel_token.is_cancelled() && Instant::now() < ctx.deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let status = if ctx.cancel_token.is_cancelled() {
            "cancelled"
        } else {
            "timeout"
        };
        let state = win_computer_use::types::ExecutionState {
            request_id: Some(ctx.request_id),
            status: Some(status.to_string()),
            last_completed_action: None,
            effects: "none".to_string(),
            retry: "safe".to_string(),
            cleanup_errors: Vec::new(),
            auto_released: Vec::new(),
            cancel_unclean: false,
        };
        *self.last_execution.lock().unwrap() = Some(state.clone());
        if ctx.cancel_token.is_cancelled() {
            Err(AppError::new("cancelled", "Cancelled by client"))
        } else {
            Ok(ExecOutput {
                ok: false,
                result: None,
                stdout: String::new(),
                images: Vec::new(),
                telemetry: Telemetry::default(),
                error: None,
                execution: Some(state),
            })
        }
    }
}

#[test]
fn r2_capabilities_reader_unblocked_while_worker_exec_blocks() {
    let exec_started = Arc::new(AtomicBool::new(false));
    let cap_calls = Arc::new(AtomicUsize::new(0));
    let backend = BlockingMockBackend {
        exec_started: Arc::clone(&exec_started),
        cap_calls: Arc::clone(&cap_calls),
        last_execution: Arc::new(Mutex::new(None)),
    };
    let (observer, ev_rx) = RecordingObserver::new();
    let mut client = PipeMcpClient::spawn(McpServer::new(backend), Some(observer));

    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "tools/call",
        "params": {
            "name": "computer_exec",
            "arguments": { "code": "block()", "timeout_ms": 5000 }
        }
    }));
    wait_for_event(
        &ev_rx,
        Duration::from_secs(2),
        |ev| matches!(ev, WorkerEvent::Started { request_id } if *request_id == json!(10)),
    );
    let wait_deadline = Instant::now() + Duration::from_millis(500);
    while !exec_started.load(Ordering::Acquire) && Instant::now() < wait_deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        exec_started.load(Ordering::Acquire),
        "BlockingMockBackend::exec_with_context did not enter within 500ms of Started event"
    );

    let t0 = Instant::now();
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "tools/call",
        "params": { "name": "computer_capabilities", "arguments": {} }
    }));
    let cap_resp = client.recv(Duration::from_secs(1));
    assert_eq!(cap_resp["id"], 11);
    assert!(t0.elapsed() < Duration::from_millis(100));
    assert_eq!(cap_calls.load(Ordering::SeqCst), 1);

    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": 10 }
    }));
    wait_for_event(
        &ev_rx,
        Duration::from_secs(2),
        |ev| matches!(ev, WorkerEvent::Cancelled { request_id, .. } if *request_id == json!(10)),
    );

    let leftover = client.shutdown();
    assert!(leftover.is_empty());
}

#[test]
fn r2_pure_compute_infinite_loop_capped_by_max_turn_ms() {
    assert_eq!(RuntimeConfig::default().max_turn_ms, 2_000);

    let cfg = RuntimeConfig {
        max_turn_ms: 200,
        ..Default::default()
    };

    // Verify capabilities.server.max_turn_ms reflects configured value
    let mut backend = LiveMcpBackend::with_config(cfg.clone()).unwrap();
    let cap = backend
        .capabilities(CapabilitiesArgs {
            include_monitors: false,
            include_ocr_languages: false,
        })
        .unwrap();
    assert_eq!(cap.server.max_turn_ms, 200);

    // Run while True: pass with 30_000ms request timeout -> must abort at ~200ms max_turn_ms
    let mut session = SandboxSession::with_config(cfg).unwrap();
    let t0 = Instant::now();
    let out = exec_raw(&mut session, "while True:\n    pass", 30_000, false);
    let elapsed = t0.elapsed();

    assert!(!out.ok, "Infinite loop must abort via max_turn_ms");
    assert_eq!(out.error.as_ref().unwrap().kind, "timeout");
    assert!(
        elapsed < Duration::from_millis(1_500),
        "Pure compute infinite loop was not capped by max_turn_ms=200ms (elapsed={elapsed:?})"
    );
}

// ============================================================================
// R3: Partial Execution Effects & InputReleaseGuard
// ============================================================================

#[test]
fn r3_partial_execution_effects_and_retry_reflect_side_effect_boundary() {
    let mut backend = LiveMcpBackend::new().unwrap();

    // 1. Read-only / pure Python failure -> effects == "none", retry == "safe"
    let out_ro = backend
        .exec(ExecArgs {
            code: "1 / 0".to_string(),
            timeout_ms: 5_000,
            return_image: false,
            reset_session: false,
        })
        .unwrap();
    assert!(!out_ro.ok);
    let exec_ro = out_ro
        .execution
        .expect("ExecOutput.execution must be populated");
    assert_eq!(exec_ro.effects, "none");
    assert_eq!(exec_ro.retry, "safe");
    assert_eq!(exec_ro.last_completed_action, None);

    // 2. Entering a side-effecting call (win_focus(0) caught in try/except) then raising an error
    //    must mark effects == "possible" and retry == "inspect_first".
    let out_se = backend
        .exec(ExecArgs {
            code: r#"
try:
    win_focus(0)
except Exception:
    pass
win_click()
"#
            .to_string(),
            timeout_ms: 5_000,
            return_image: false,
            reset_session: false,
        })
        .unwrap();
    assert!(!out_se.ok);
    let exec_se = out_se
        .execution
        .expect("ExecOutput.execution must be populated");
    assert_eq!(exec_se.effects, "possible");
    assert_eq!(exec_se.retry, "inspect_first");

    let cap = backend
        .capabilities(CapabilitiesArgs {
            include_monitors: false,
            include_ocr_languages: false,
        })
        .unwrap();
    let last_exec = cap
        .session
        .last_execution
        .expect("SessionInfo.last_execution must be populated");
    assert_eq!(last_exec.effects, "possible");
    assert_eq!(last_exec.retry, "inspect_first");
}

#[test]
fn r3_input_release_guard_tracks_pending_releases_and_surfaces_cleanup_errors() {
    let mut guard = InputReleaseGuard::new();
    assert_eq!(guard.pending_len(), 0);

    // Use invalid non-existent HWNDs so PostMessageW fails cleanly without touching any real desktop window.
    let fake_hwnd_1: isize = 0x7FFF_0001;
    let fake_hwnd_2: isize = 0x7FFF_0002;

    guard.record_tier2_mouse(fake_hwnd_1, MouseButton::Left, 10, 20);
    guard.record_tier2_key(fake_hwnd_2, 0x41);
    guard.record_tier2_mouse(fake_hwnd_2, MouseButton::Right, 30, 40);
    assert_eq!(guard.pending_len(), 3);

    // Mark one input as already normally released
    guard.mark_mouse_released(MouseButton::Right);
    assert_eq!(guard.pending_len(), 2);

    // release_all drains remaining 2 in LIFO order and surfaces cleanup errors for invalid HWNDs
    let errs = guard.release_all();
    assert_eq!(guard.pending_len(), 0);
    assert_eq!(
        errs.len(),
        2,
        "Expected 2 cleanup errors for remaining 2 unreleased invalid-HWND entries, got: {errs:?}"
    );

    // Calling release_all again is a no-op
    let errs2 = guard.release_all();
    assert!(errs2.is_empty());
}

// ============================================================================
// R7: Bounded Native Workers (No Drop::join deadlock & Non-blocking Probes)
// ============================================================================

#[test]
fn r7_uia_client_create_drop_and_pre_cancelled_calls_return_cleanly() {
    for _ in 0..3 {
        let client = UiaClient::new().unwrap();
        assert_eq!(client.active_orphaned_count(), 0);
        assert!(!client.is_write_in_flight());
    }

    let client = UiaClient::new().unwrap();
    let cancel = CancelToken::new();
    let res = client.ui_tree_with_cancel(
        0,
        4,
        50,
        None,
        Instant::now() + Duration::from_secs(2),
        &cancel,
    );
    assert!(res.is_err(), "Null HWND ui_tree must return error");

    let pre_cancelled = CancelToken::new();
    pre_cancelled.cancel();
    let t0 = Instant::now();
    let res_cancel = client.ui_tree_with_cancel(
        0x1234,
        4,
        50,
        None,
        Instant::now() + Duration::from_secs(5),
        &pre_cancelled,
    );
    assert!(res_cancel.is_err(), "Pre-cancelled ui_tree must fail fast");
    assert!(t0.elapsed() < Duration::from_millis(200));
    assert_eq!(client.active_orphaned_count(), 0);
}

#[test]
fn r7_ocr_info_probe_completes_promptly() {
    let t0 = Instant::now();
    let info = ocr::ocr_info();
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "ocr_info() probe took unexpectedly long: {elapsed:?}"
    );
    if info.available {
        assert!(!info.languages.is_empty());
    }
}

// ============================================================================
// Gate 2 Regressions: RuntimeConfig.read_only & RuntimeConfig.no_foreground
// ============================================================================

#[test]
fn r3_runtime_config_read_only_blocks_side_effects_and_allows_readonly() {
    let cfg = RuntimeConfig {
        read_only: true,
        ..Default::default()
    };
    let mut session = SandboxSession::with_config(cfg).unwrap();

    // Read-only calls succeed
    let out_ro = exec_ok(
        &mut session,
        r#"
wins = win_list()
h = help()
{"wins_list": isinstance(wins, list), "help_count": h["count"]}
"#,
    );
    assert_eq!(
        out_ro.result,
        Some(json!({ "wins_list": true, "help_count": 28 }))
    );

    // Side-effecting actions fail with read_only_mode
    let out_focus = exec_raw(&mut session, "win_focus(0)", 5_000, false);
    assert!(!out_focus.ok);
    assert!(
        out_focus
            .error
            .as_ref()
            .unwrap()
            .message
            .contains("read_only_mode"),
        "Expected read_only_mode for win_focus, got: {:?}",
        out_focus.error
    );

    let out_click = exec_raw(&mut session, "win_click(0, 1, 1)", 5_000, false);
    assert!(!out_click.ok);
    assert!(
        out_click
            .error
            .as_ref()
            .unwrap()
            .message
            .contains("read_only_mode"),
        "Expected read_only_mode for win_click, got: {:?}",
        out_click.error
    );
}

#[test]
fn r3_runtime_config_no_foreground_blocks_foreground_and_auto_chord_escalation() {
    let cfg = RuntimeConfig {
        no_foreground: true,
        ..Default::default()
    };
    let mut session = SandboxSession::with_config(cfg).unwrap();

    for code in [
        "win_focus(0)",
        r#"win_click(0, 1, 1, mode="foreground")"#,
        r#"win_press(0, "ctrl+s", mode="auto")"#,
    ] {
        let out = exec_raw(&mut session, code, 5_000, false);
        assert!(!out.ok, "Expected {code} to fail under no_foreground=true");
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
}
