pub mod framing;
pub mod schema;
pub mod worker;

use crate::config::{
    DEFAULT_MAX_TURN_MS, MAX_INLINE_IMAGES, MAX_TIMEOUT_MS, MIN_TIMEOUT_MS, TARGET_DESKTOP_NAME,
};
use crate::error::{AppError, AppResult};
use crate::types::{
    CapabilitiesArgs, CapabilitiesReport, DesktopInfo, DpiInfo, ExecArgs, ExecOutput, ImeInfo,
    OcrInfo, ServerInfo, SessionInfo, TiersInfo,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, Write};
use std::sync::Arc;

pub use crate::types::CancelToken;
pub use schema::tools_list_payload;
pub use worker::{ExecContext, WorkerEvent, WorkerEventSink};

pub trait CapabilitiesReader: Send + Sync {
    fn capabilities(&self, args: CapabilitiesArgs) -> AppResult<CapabilitiesReport>;
}

pub trait McpBackend: Send {
    fn capabilities(&mut self, args: CapabilitiesArgs) -> AppResult<CapabilitiesReport>;
    fn exec(&mut self, args: ExecArgs) -> AppResult<ExecOutput>;

    fn clone_capabilities_reader(&self) -> Option<Box<dyn CapabilitiesReader>> {
        None
    }

    fn exec_with_context(&mut self, args: ExecArgs, _ctx: ExecContext) -> AppResult<ExecOutput> {
        self.exec(args)
    }

    #[doc(hidden)]
    fn on_queued_cancelled(&mut self, _request_id: &Value) {}

    #[doc(hidden)]
    fn on_queued_timeout(&mut self, _request_id: &Value) {}
}

#[derive(Debug, Default)]
pub struct DefaultMcpBackend;

fn default_capabilities_report() -> CapabilitiesReport {
    CapabilitiesReport {
        server: ServerInfo {
            name: env!("CARGO_PKG_NAME").to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            sandbox: concat!("rustpython-", env!("RUSTPYTHON_VERSION")).to_string(),
            max_turn_ms: DEFAULT_MAX_TURN_MS,
            esc_monitor: "disabled".to_string(),
        },
        dpi: DpiInfo {
            awareness: "PerMonitorV2".to_string(),
            system_dpi: 96,
            monitors: Vec::new(),
        },
        desktop: DesktopInfo {
            thread_desktop: "Default".to_string(),
            launch_target_desktop: TARGET_DESKTOP_NAME.to_string(),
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
        session: SessionInfo::default(),
    }
}

struct DefaultCapabilitiesReader;

impl CapabilitiesReader for DefaultCapabilitiesReader {
    fn capabilities(&self, _args: CapabilitiesArgs) -> AppResult<CapabilitiesReport> {
        Ok(default_capabilities_report())
    }
}

impl McpBackend for DefaultMcpBackend {
    fn capabilities(&mut self, _args: CapabilitiesArgs) -> AppResult<CapabilitiesReport> {
        Ok(default_capabilities_report())
    }

    fn exec(&mut self, _args: ExecArgs) -> AppResult<ExecOutput> {
        Err(AppError::new(
            "not_implemented",
            "computer_exec sandbox is not wired yet (Milestone 4)",
        ))
    }

    fn clone_capabilities_reader(&self) -> Option<Box<dyn CapabilitiesReader>> {
        Some(Box::new(DefaultCapabilitiesReader))
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct JsonRpcRequest {
    pub(crate) jsonrpc: Option<String>,
    #[serde(default)]
    pub(crate) id: Option<Value>,
    pub(crate) method: Option<String>,
    #[serde(default)]
    pub(crate) params: Option<Value>,
}

#[derive(Debug, Serialize)]
pub(crate) struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
pub(crate) struct JsonRpcError {
    code: i32,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
}

impl JsonRpcResponse {
    pub(crate) fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    pub(crate) fn err(
        id: Value,
        code: i32,
        message: impl Into<String>,
        data: Option<Value>,
    ) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data,
            }),
        }
    }
}

pub(crate) fn negotiate_protocol(params: Option<&Value>) -> &'static str {
    let client_proto = params
        .and_then(|p| p.get("protocolVersion"))
        .and_then(|v| v.as_str())
        .unwrap_or("2024-11-05");

    match client_proto {
        "2025-11-25" => "2025-11-25",
        "2025-06-18" => "2025-06-18",
        "2025-03-26" => "2025-03-26",
        "2024-11-05" => "2024-11-05",
        _ => "2025-03-26",
    }
}

pub(crate) fn handle_resources_read_request(id: Value, params: Option<Value>) -> JsonRpcResponse {
    let Some(uri) = params
        .as_ref()
        .and_then(|p| p.get("uri"))
        .and_then(|v| v.as_str())
    else {
        return JsonRpcResponse::err(id, -32602, "Invalid params: missing resource uri", None);
    };
    match schema::resources_read_payload(uri) {
        Some(payload) => JsonRpcResponse::ok(id, payload),
        None => JsonRpcResponse::err(id, -32002, format!("Resource not found: {uri}"), None),
    }
}

pub(crate) fn format_capabilities_tool_response(
    id: Value,
    report: &CapabilitiesReport,
) -> JsonRpcResponse {
    let text = serde_json::to_string(report).unwrap_or_else(|_| "{}".into());
    JsonRpcResponse::ok(
        id,
        json!({
            "content": [
                { "type": "text", "text": text }
            ],
            "isError": false
        }),
    )
}

pub(crate) fn format_exec_tool_response(
    id: Value,
    attach_images: bool,
    mut output: ExecOutput,
) -> JsonRpcResponse {
    let mut image_blocks: Vec<Value> = Vec::new();
    if attach_images {
        for img in output.images.iter_mut().take(MAX_INLINE_IMAGES) {
            if let Some(b64) = img.base64_png.take() {
                let mime = img.mime_type.take().unwrap_or_else(|| "image/png".into());
                image_blocks.push(json!({
                    "type": "image",
                    "mimeType": mime,
                    "data": b64
                }));
            } else {
                img.mime_type = None;
            }
        }
        for img in output.images.iter_mut().skip(MAX_INLINE_IMAGES) {
            img.base64_png = None;
            img.mime_type = None;
        }
    } else {
        for img in &mut output.images {
            img.base64_png = None;
            img.mime_type = None;
        }
    }

    if output.ok
        && output.execution.as_ref().is_some_and(|e| {
            e.cleanup_errors.is_empty() && e.auto_released.is_empty() && !e.cancel_unclean
        })
    {
        output.execution = None;
    }

    let text = match serde_json::to_value(&output) {
        Ok(mut val) => {
            if let Some(images) = val.get_mut("images").and_then(Value::as_array_mut) {
                for item in images {
                    if let Some(obj) = item.as_object_mut() {
                        if obj.get("inlined") == Some(&Value::Bool(true)) {
                            obj.remove("inlined");
                        }
                        if obj.get("trusted_for_background") == Some(&Value::Bool(true)) {
                            obj.remove("trusted_for_background");
                        }
                        if obj.get("method").and_then(Value::as_str) == Some("print_window") {
                            obj.remove("method");
                        }
                    }
                }
            }
            serde_json::to_string(&val).unwrap_or_else(|_| "{}".into())
        }
        Err(_) => "{}".into(),
    };
    let mut content = vec![json!({ "type": "text", "text": text })];
    content.extend(image_blocks);

    JsonRpcResponse::ok(
        id,
        json!({
            "content": content,
            "isError": !output.ok
        }),
    )
}

pub(crate) fn tool_error_response(id: Value, err: &AppError) -> JsonRpcResponse {
    let payload = json!({
        "ok": false,
        "error": {
            "code": err.code,
            "message": err.message,
        }
    });
    JsonRpcResponse::ok(
        id,
        json!({
            "content": [
                { "type": "text", "text": payload.to_string() }
            ],
            "isError": true
        }),
    )
}

pub struct McpServer<B: McpBackend> {
    backend: B,
}

impl<B: McpBackend> McpServer<B> {
    pub fn new(backend: B) -> Self {
        Self { backend }
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    /// Runs the JSON-RPC 2.0 loop over stdin/stdout.
    pub fn run_stdio(&mut self) -> io::Result<()> {
        let reader = BufReader::new(io::stdin());
        let writer = io::stdout();
        self.run_stdio_io(reader, writer)
    }

    /// Runs the JSON-RPC 2.0 loop over arbitrary buffered reader/writer.
    /// Supports both newline-delimited JSON and `Content-Length` framed JSON-RPC 2.0.
    pub fn run_stdio_io<R: BufRead + Send, W: Write + Send>(
        &mut self,
        reader: R,
        writer: W,
    ) -> io::Result<()> {
        self.run_stdio_io_with_observer(reader, writer, None)
    }

    pub fn run_stdio_io_with_observer<R: BufRead + Send, W: Write + Send>(
        &mut self,
        reader: R,
        writer: W,
        observer: Option<Arc<dyn WorkerEventSink>>,
    ) -> io::Result<()> {
        worker::run_stdio_loop_with_observer(&mut self.backend, reader, writer, observer)
    }

    /// Processes one raw JSON-RPC message string and returns an optional compact JSON response.
    /// Notifications return `None`.
    pub fn handle_raw_message(&mut self, raw: &str) -> Option<String> {
        let req: JsonRpcRequest = match serde_json::from_str(raw) {
            Ok(r) => r,
            Err(err) => {
                let resp =
                    JsonRpcResponse::err(Value::Null, -32700, format!("Parse error: {err}"), None);
                return serde_json::to_string(&resp).ok();
            }
        };

        let id = req.id.clone();
        let is_notification = id.is_none();

        if req.jsonrpc.as_deref() != Some("2.0") {
            if is_notification {
                return None;
            }
            let resp = JsonRpcResponse::err(
                id.unwrap_or(Value::Null),
                -32600,
                "Invalid Request: jsonrpc must be \"2.0\"",
                None,
            );
            return serde_json::to_string(&resp).ok();
        }

        let Some(method) = req.method.as_deref() else {
            if is_notification {
                return None;
            }
            let resp = JsonRpcResponse::err(
                id.unwrap_or(Value::Null),
                -32600,
                "Invalid Request: missing method",
                None,
            );
            return serde_json::to_string(&resp).ok();
        };

        // Notifications must not produce a JSON-RPC response.
        if is_notification || method.starts_with("notifications/") {
            match method {
                "notifications/initialized"
                | "notifications/cancelled"
                | "notifications/roots/list_changed" => {}
                other => {
                    eprintln!("[win-computer-use] received notification: {other}");
                }
            }
            return None;
        }

        let req_id = id.unwrap_or(Value::Null);
        let resp = match method {
            "initialize" => self.handle_initialize(req_id, req.params),
            "ping" => JsonRpcResponse::ok(req_id, json!({})),
            "tools/list" => JsonRpcResponse::ok(req_id, tools_list_payload()),
            "tools/call" => self.handle_tools_call(req_id, req.params),
            "resources/list" => JsonRpcResponse::ok(req_id, schema::resources_list_payload()),
            "resources/templates/list" => {
                JsonRpcResponse::ok(req_id, schema::resource_templates_list_payload())
            }
            "resources/read" => handle_resources_read_request(req_id, req.params),
            "prompts/list" => JsonRpcResponse::ok(req_id, schema::prompts_list_payload()),
            other => {
                JsonRpcResponse::err(req_id, -32601, format!("Method not found: {other}"), None)
            }
        };

        serde_json::to_string(&resp).ok()
    }

    fn handle_initialize(&self, id: Value, params: Option<Value>) -> JsonRpcResponse {
        let negotiated_proto = negotiate_protocol(params.as_ref());
        JsonRpcResponse::ok(id, schema::initialize_payload(negotiated_proto))
    }

    fn handle_tools_call(&mut self, id: Value, params: Option<Value>) -> JsonRpcResponse {
        let Some(params_obj) = params.and_then(|v| v.as_object().cloned()) else {
            return JsonRpcResponse::err(id, -32602, "Invalid params: expected object", None);
        };

        let Some(name) = params_obj.get("name").and_then(|v| v.as_str()) else {
            return JsonRpcResponse::err(id, -32602, "Invalid params: missing tool name", None);
        };

        let arguments = params_obj
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));

        match name {
            "computer_capabilities" => {
                let args: CapabilitiesArgs = match serde_json::from_value(arguments) {
                    Ok(a) => a,
                    Err(err) => {
                        return JsonRpcResponse::err(
                            id,
                            -32602,
                            format!("Invalid computer_capabilities arguments: {err}"),
                            None,
                        );
                    }
                };

                match self.backend.capabilities(args) {
                    Ok(report) => format_capabilities_tool_response(id, &report),
                    Err(err) => tool_error_response(id, &err),
                }
            }
            "computer_exec" => {
                let args: ExecArgs = match serde_json::from_value(arguments) {
                    Ok(a) => a,
                    Err(err) => {
                        return JsonRpcResponse::err(
                            id,
                            -32602,
                            format!("Invalid computer_exec arguments: {err}"),
                            None,
                        );
                    }
                };

                if args.timeout_ms < MIN_TIMEOUT_MS || args.timeout_ms > MAX_TIMEOUT_MS {
                    return JsonRpcResponse::err(
                        id,
                        -32602,
                        "Invalid computer_exec arguments: timeout_ms must be between 100 and 300000",
                        None,
                    );
                }

                let attach_images = args.return_image;
                match self.backend.exec(args) {
                    Ok(output) => format_exec_tool_response(id, attach_images, output),
                    Err(err) => tool_error_response(id, &err),
                }
            }
            unknown => JsonRpcResponse::err(id, -32602, format!("Unknown tool: {unknown}"), None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MAX_MCP_MESSAGE_BYTES;
    use framing::read_next_message;
    use std::io::Cursor;

    #[test]
    fn tools_list_contains_strictly_two_tools() {
        let mut server = McpServer::new(DefaultMcpBackend);
        let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
        let resp_raw = server.handle_raw_message(req).expect("response expected");
        let resp: Value = serde_json::from_str(&resp_raw).unwrap();
        let tools = resp["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "computer_capabilities");
        assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
        assert_eq!(tools[1]["name"], "computer_exec");
        assert_eq!(tools[1]["annotations"]["destructiveHint"], true);
    }

    #[test]
    fn initialize_and_ping_and_notifications() {
        let mut server = McpServer::new(DefaultMcpBackend);

        for ver in ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"] {
            let init_req = format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"{ver}"}}}}"#
            );
            let init_resp: Value =
                serde_json::from_str(&server.handle_raw_message(&init_req).unwrap()).unwrap();
            assert_eq!(init_resp["result"]["protocolVersion"], ver);
            assert_eq!(
                init_resp["result"]["serverInfo"]["name"],
                "win-computer-use"
            );
            assert!(
                init_resp["result"]["instructions"]
                    .as_str()
                    .unwrap()
                    .contains("computer-use://guide")
            );
        }

        let notif = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        assert!(server.handle_raw_message(notif).is_none());

        let ping = r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#;
        let ping_resp: Value =
            serde_json::from_str(&server.handle_raw_message(ping).unwrap()).unwrap();
        assert_eq!(ping_resp["result"], json!({}));

        // Universal MCP resources & prompts endpoints
        let res_list: Value = serde_json::from_str(
            &server
                .handle_raw_message(r#"{"jsonrpc":"2.0","id":3,"method":"resources/list"}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            res_list["result"]["resources"][0]["uri"],
            schema::GUIDE_RESOURCE_URI
        );

        let res_read: Value = serde_json::from_str(
            &server
                .handle_raw_message(
                    r#"{"jsonrpc":"2.0","id":4,"method":"resources/read","params":{"uri":"computer-use://guide"}}"#,
                )
                .unwrap(),
        )
        .unwrap();
        assert!(
            res_read["result"]["contents"][0]["text"]
                .as_str()
                .unwrap()
                .contains("win_capture")
        );

        let prompts_list: Value = serde_json::from_str(
            &server
                .handle_raw_message(r#"{"jsonrpc":"2.0","id":5,"method":"prompts/list"}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(prompts_list["result"]["prompts"], json!([]));
    }

    #[test]
    fn stdio_supports_newline_and_content_length_framing() {
        let msg1 = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let msg2 = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
        let framed = format!("{msg1}\nContent-Length: {}\r\n\r\n{msg2}", msg2.len());
        let mut server = McpServer::new(DefaultMcpBackend);
        let mut out = Vec::new();
        server
            .run_stdio_io(Cursor::new(framed.into_bytes()), &mut out)
            .unwrap();
        let out_str = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = out_str.lines().collect();
        assert_eq!(lines.len(), 2);
        let r1: Value = serde_json::from_str(lines[0]).unwrap();
        let r2: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(r1["id"], 1);
        assert_eq!(r2["id"], 2);
        assert_eq!(r2["result"]["tools"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn capabilities_tool_call_works() {
        let mut server = McpServer::new(DefaultMcpBackend);
        let req = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"computer_capabilities","arguments":{}}}"#;
        let resp: Value = serde_json::from_str(&server.handle_raw_message(req).unwrap()).unwrap();
        assert_eq!(resp["result"]["isError"], false);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        let report: CapabilitiesReport = serde_json::from_str(text).unwrap();
        assert_eq!(report.server.name, "win-computer-use");
    }

    #[test]
    fn framing_handles_content_type_before_content_length_and_bom_and_size_cap() {
        let msg1 = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let msg2 = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;

        // Content-Type before Content-Length + UTF-8 BOM on both line and header-framed body
        let framed = format!(
            "\u{FEFF}{msg1}\n\u{FEFF}Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length: {}\r\n\r\n{msg2}",
            msg2.len()
        );
        let mut server = McpServer::new(DefaultMcpBackend);
        let mut out = Vec::new();
        server
            .run_stdio_io(Cursor::new(framed.into_bytes()), &mut out)
            .unwrap();
        let out_str = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = out_str.lines().collect();
        assert_eq!(lines.len(), 2);
        let r1: Value = serde_json::from_str(lines[0]).unwrap();
        let r2: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(r1["id"], 1);
        assert!(r1.get("error").is_none());
        assert_eq!(r2["id"], 2);
        assert_eq!(r2["result"]["tools"].as_array().unwrap().len(), 2);

        // Oversized Content-Length must fail cleanly before allocating
        let huge = format!("Content-Length: {}\r\n\r\n{{}}", MAX_MCP_MESSAGE_BYTES + 1);
        let mut cursor = Cursor::new(huge.into_bytes());
        let err = read_next_message(&mut cursor).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("exceeds maximum"));

        // Missing Content-Length inside header block must fail cleanly
        let missing_len = "Content-Type: application/json\r\n\r\n{}";
        let mut cursor2 = Cursor::new(missing_len.as_bytes());
        let err2 = read_next_message(&mut cursor2).unwrap_err();
        assert_eq!(err2.kind(), io::ErrorKind::InvalidData);
        assert!(err2.to_string().contains("Missing Content-Length"));
    }

    #[test]
    fn format_exec_tool_response_slims_clean_success_and_preserves_anomalies() {
        use crate::types::{ExecutionState, PreviewInfo, Telemetry};

        let clean_out = ExecOutput {
            ok: true,
            result: Some(json!(42)),
            stdout: String::new(),
            images: vec![
                PreviewInfo {
                    view_id: "view_1".into(),
                    img_id: "img_1".into(),
                    path: "C:\\temp\\preview_1.jpg".into(),
                    width: 960,
                    height: 540,
                    hwnd: "0x10".into(),
                    src_rect: [0, 0, 1920, 1080],
                    scale_x: 0.5,
                    scale_y: 0.5,
                    summary: String::new(),
                    base64_png: Some("AAAA".into()),
                    mime_type: Some("image/jpeg".into()),
                    inlined: true,
                    inline_omitted_reason: None,
                    method: "print_window".into(),
                    trusted_for_background: true,
                    popups: Vec::new(),
                    grid_step: None,
                    ruler_step: None,
                    ruler_margin: None,
                    scope: crate::types::ActionScope::Window,
                    screen_origin: None,
                },
                PreviewInfo {
                    view_id: "view_2".into(),
                    img_id: "img_2".into(),
                    path: "C:\\temp\\preview_2.jpg".into(),
                    width: 400,
                    height: 300,
                    hwnd: "0x10".into(),
                    src_rect: [0, 0, 400, 300],
                    scale_x: 1.0,
                    scale_y: 1.0,
                    summary: "fallback".into(),
                    base64_png: None,
                    mime_type: Some("image/jpeg".into()),
                    inlined: false,
                    inline_omitted_reason: Some("inline_limit_exceeded".into()),
                    method: "screen_bitblt".into(),
                    trusted_for_background: false,
                    popups: Vec::new(),
                    grid_step: None,
                    ruler_step: None,
                    ruler_margin: None,
                    scope: crate::types::ActionScope::Window,
                    screen_origin: None,
                },
            ],
            telemetry: Telemetry {
                elapsed_ms: 12,
                ..Default::default()
            },
            error: None,
            execution: Some(ExecutionState::clean(Some(json!(1)))),
        };

        let resp = format_exec_tool_response(json!(1), true, clean_out);
        let result = resp.result.unwrap();
        let content = result["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[1]["mimeType"], "image/jpeg");

        let body: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
        assert!(body.get("execution").is_none());
        let img0 = &body["images"][0];
        assert!(img0.get("summary").is_none());
        assert!(img0.get("mime_type").is_none());
        assert!(img0.get("inlined").is_none());
        assert!(img0.get("trusted_for_background").is_none());
        assert!(img0.get("method").is_none());

        let img1 = &body["images"][1];
        assert_eq!(img1["summary"], "fallback");
        assert!(img1.get("mime_type").is_none());
        assert_eq!(img1["inlined"], false);
        assert_eq!(img1["trusted_for_background"], false);
        assert_eq!(img1["method"], "screen_bitblt");

        // Error output keeps execution state intact.
        let mut err_exec = ExecutionState::clean(Some(json!(2)));
        err_exec.status = Some("user_aborted".into());
        let err_out = ExecOutput {
            ok: false,
            result: None,
            stdout: String::new(),
            images: Vec::new(),
            telemetry: Telemetry::default(),
            error: None,
            execution: Some(err_exec),
        };
        let err_resp = format_exec_tool_response(json!(2), false, err_out);
        let err_body: Value = serde_json::from_str(
            err_resp.result.unwrap()["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(err_body["execution"]["status"], "user_aborted");
    }
}
