use serde_json::{Value, json};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

struct McpChild {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    rx: Receiver<Result<String, String>>,
    stderr_rx: Receiver<String>,
}

impl McpChild {
    fn spawn_clean() -> Self {
        let exe = env!("CARGO_BIN_EXE_win-computer-use");
        let system_root = std::env::var("SYSTEMROOT").unwrap_or_else(|_| "C:\\Windows".to_string());
        let temp_dir = std::env::temp_dir();

        let mut cmd = Command::new(exe);
        cmd.env_clear()
            .env("PATH", format!("{system_root}\\System32"))
            .env("SYSTEMROOT", &system_root)
            .env("TEMP", &temp_dir)
            .env("TMP", &temp_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().expect("Failed to spawn win-computer-use.exe");
        let stdin = BufWriter::new(child.stdin.take().unwrap());
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
                        if !trimmed.is_empty() && tx.send(Ok(trimmed)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e.to_string()));
                        break;
                    }
                }
            }
        });

        let (err_tx, stderr_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let _ = err_tx.send(line);
                    }
                }
            }
        });

        Self {
            child,
            stdin,
            rx,
            stderr_rx,
        }
    }

    fn send_line(&mut self, msg: &Value) {
        let s = serde_json::to_string(msg).unwrap();
        self.stdin.write_all(s.as_bytes()).unwrap();
        self.stdin.write_all(b"\n").unwrap();
        self.stdin.flush().unwrap();
    }

    fn send_content_length(&mut self, msg: &Value) {
        let s = serde_json::to_string(msg).unwrap();
        let header = format!("Content-Length: {}\r\n\r\n", s.len());
        self.stdin.write_all(header.as_bytes()).unwrap();
        self.stdin.write_all(s.as_bytes()).unwrap();
        self.stdin.flush().unwrap();
    }

    fn recv_json(&self, timeout: Duration) -> Value {
        let line = self
            .rx
            .recv_timeout(timeout)
            .expect("Timed out waiting for JSON-RPC line on stdout")
            .expect("Stdout read error");
        serde_json::from_str(&line).unwrap_or_else(|e| {
            panic!("Non-JSON stdout pollution detected! err={e}, raw_line={line:?}")
        })
    }

    fn assert_no_output(&self, wait: Duration) {
        if let Ok(extra) = self.rx.recv_timeout(wait) {
            panic!("Expected no stdout response (e.g. for notification), got: {extra:?}");
        }
    }
}

impl Drop for McpChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn clean_env_stdio_handshake_tools_list_capabilities_and_exec() {
    let mut proc = McpChild::spawn_clean();
    let timeout = Duration::from_secs(10);

    // 1. initialize (newline-delimited JSON)
    proc.send_line(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "mcp_stdio_test", "version": "1.0" }
        }
    }));
    let init_resp = proc.recv_json(timeout);
    assert_eq!(init_resp["id"], 1);
    assert_eq!(init_resp["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(
        init_resp["result"]["serverInfo"]["name"],
        "win-computer-use"
    );

    // 2. notifications/initialized (must emit zero stdout)
    proc.send_line(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    }));
    proc.assert_no_output(Duration::from_millis(100));

    // 3. ping via Content-Length framing
    proc.send_content_length(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "ping"
    }));
    let ping_resp = proc.recv_json(timeout);
    assert_eq!(ping_resp["id"], 2);
    assert_eq!(ping_resp["result"], json!({}));

    // 4. tools/list via Content-Length framing -> strictly 2 tools
    proc.send_content_length(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/list"
    }));
    let list_resp = proc.recv_json(timeout);
    assert_eq!(list_resp["id"], 3);
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2, "Expected strictly 2 tools, got {tools:?}");
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["computer_capabilities", "computer_exec"]);
    assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
    assert_eq!(tools[1]["annotations"]["destructiveHint"], true);

    // 4b. resources/list, resources/read, resources/templates/list, prompts/list
    proc.send_line(&json!({
        "jsonrpc": "2.0",
        "id": 31,
        "method": "resources/list"
    }));
    let res_list = proc.recv_json(timeout);
    assert_eq!(res_list["id"], 31);
    assert_eq!(
        res_list["result"]["resources"][0]["uri"],
        "computer-use://guide"
    );

    proc.send_line(&json!({
        "jsonrpc": "2.0",
        "id": 32,
        "method": "resources/read",
        "params": { "uri": "computer-use://guide" }
    }));
    let res_read = proc.recv_json(timeout);
    assert_eq!(res_read["id"], 32);
    assert!(
        res_read["result"]["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("win_capture")
    );

    proc.send_line(&json!({
        "jsonrpc": "2.0",
        "id": 33,
        "method": "prompts/list"
    }));
    let prompts_resp = proc.recv_json(timeout);
    assert_eq!(prompts_resp["id"], 33);
    assert_eq!(prompts_resp["result"]["prompts"], json!([]));

    // 5. computer_capabilities -> non-empty DPI/monitors/OCR/desktop JSON
    proc.send_line(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "computer_capabilities",
            "arguments": {
                "include_monitors": true,
                "include_ocr_languages": true
            }
        }
    }));
    let cap_resp = proc.recv_json(timeout);
    assert_eq!(cap_resp["id"], 4);
    assert_eq!(cap_resp["result"]["isError"], false);
    let cap_text = cap_resp["result"]["content"][0]["text"].as_str().unwrap();
    let cap: Value = serde_json::from_str(cap_text).unwrap();
    assert_eq!(cap["server"]["sandbox"], "rustpython-0.6.0");
    assert_eq!(cap["dpi"]["awareness"], "PerMonitorV2");
    assert!(cap["dpi"]["system_dpi"].as_u64().unwrap() >= 96);
    assert!(
        !cap["dpi"]["monitors"].as_array().unwrap().is_empty(),
        "Expected at least one monitor"
    );
    assert_eq!(cap["desktop"]["launch_target_desktop"], "WinSta0\\Default");
    assert_eq!(cap["ocr"]["available"], true);
    assert!(
        !cap["ocr"]["languages"].as_array().unwrap().is_empty(),
        "Expected non-empty OCR languages"
    );

    // 6. computer_exec with return_image=false vs return_image=true
    // Verify state persistence across calls and capture/preview inline image block when a visible window exists.
    proc.send_line(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "tools/call",
        "params": {
            "name": "computer_exec",
            "arguments": {
                "code": r#"
wins = [w for w in win_list() if not w["minimized"] and w["rect"]["w"] >= 64 and w["rect"]["h"] >= 64]
chosen = None
preview = None
for w in wins:
    try:
        cap = win_capture(w["hwnd"])
        preview = img_for_ai(cap["img_id"], max_dim=128, summary="stdio test")
        chosen = w["hwnd_hex"]
        break
    except Exception:
        continue
{"chosen": chosen, "preview": preview}
"#,
                "return_image": false
            }
        }
    }));
    let exec_no_img = proc.recv_json(timeout);
    assert_eq!(exec_no_img["id"], 5);
    assert_eq!(exec_no_img["result"]["isError"], false);
    let content_no_img = exec_no_img["result"]["content"].as_array().unwrap();
    assert_eq!(
        content_no_img.len(),
        1,
        "return_image=false must only emit TextContent"
    );
    let exec_no_img_json: Value =
        serde_json::from_str(content_no_img[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(exec_no_img_json["ok"], true);

    if let Some(preview_path) = exec_no_img_json["images"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|v| v["path"].as_str())
    {
        let _ = std::fs::remove_file(preview_path);
    }

    // Now call computer_exec with return_image=true on a captured image if a capturable window was found.
    proc.send_line(&json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "tools/call",
        "params": {
            "name": "computer_exec",
            "arguments": {
                "code": r#"
if chosen is not None:
    cap2 = win_capture(chosen)
    p2 = img_for_ai(cap2["img_id"], max_dim=128, summary="inline test")
    {"has_image": True, "view_id": p2["view_id"]}
else:
    {"has_image": False}
"#,
                "return_image": true
            }
        }
    }));
    let exec_with_img = proc.recv_json(timeout);
    assert_eq!(exec_with_img["id"], 6);
    assert_eq!(exec_with_img["result"]["isError"], false);
    let content_with_img = exec_with_img["result"]["content"].as_array().unwrap();
    let exec_with_img_json: Value =
        serde_json::from_str(content_with_img[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(exec_with_img_json["ok"], true);

    if exec_with_img_json["result"]["has_image"] == json!(true) {
        assert_eq!(
            content_with_img.len(),
            2,
            "return_image=true must attach an inline image block"
        );
        assert_eq!(content_with_img[1]["type"], "image");
        assert_eq!(content_with_img[1]["mimeType"], "image/jpeg");
        assert!(
            !content_with_img[1]["data"].as_str().unwrap().is_empty(),
            "inline preview base64 must be non-empty"
        );
        if let Some(preview_path) = exec_with_img_json["images"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|v| v["path"].as_str())
        {
            let _ = std::fs::remove_file(preview_path);
        }
    }

    // Drain any stderr lines without failing (stderr is allowed for diagnostics, stdout must stay pure JSON).
    while proc.stderr_rx.try_recv().is_ok() {}
}
