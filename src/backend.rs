use crate::config::RuntimeConfig;
use crate::error::{AppError, AppResult};
use crate::mcp_impl::{CapabilitiesReader, ExecContext, McpBackend};
use crate::platform::capabilities::collect_capabilities_with_config;
use crate::platform::overlay::{current_esc_monitor_mode, ensure_overlay_initialized};
use crate::platform::window::foreground_ime_info;
use crate::sandbox::{SandboxSession, SessionSnapshot};
use crate::types::{CapabilitiesArgs, CapabilitiesReport, ExecArgs, ExecOutput, SessionInfo};
use crate::vision::ocr;
use serde_json::Value;
use std::sync::{Arc, Mutex};

struct LiveCapabilitiesReader {
    snapshot: Arc<Mutex<SessionSnapshot>>,
    max_turn_ms: u64,
}

impl CapabilitiesReader for LiveCapabilitiesReader {
    fn capabilities(&self, args: CapabilitiesArgs) -> AppResult<CapabilitiesReport> {
        ensure_overlay_initialized();
        let snap = self
            .snapshot
            .lock()
            .map_err(|_| AppError::internal("Session snapshot mutex poisoned"))?
            .clone();
        let session_info = SessionInfo {
            exec_count: snap.exec_count,
            image_handles: snap.image_handles,
            preview_views: snap.preview_views,
            last_execution: snap.last_execution,
        };
        let ime = Some(foreground_ime_info());
        let ocr = Some(ocr::ocr_info());
        Ok(collect_capabilities_with_config(
            &args,
            session_info,
            ime,
            ocr,
            self.max_turn_ms,
            current_esc_monitor_mode(),
        ))
    }
}

/// Live production MCP backend wired to `SandboxSession` and live Win32/OCR/IME probes.
pub struct LiveMcpBackend {
    session: SandboxSession,
}

impl LiveMcpBackend {
    pub fn new() -> AppResult<Self> {
        Self::with_config(RuntimeConfig::default())
    }

    pub fn with_config(config: RuntimeConfig) -> AppResult<Self> {
        Ok(Self {
            session: SandboxSession::with_config(config)?,
        })
    }

    pub fn session(&self) -> &SandboxSession {
        &self.session
    }

    pub fn session_mut(&mut self) -> &mut SandboxSession {
        &mut self.session
    }
}

impl McpBackend for LiveMcpBackend {
    fn capabilities(&mut self, args: CapabilitiesArgs) -> AppResult<CapabilitiesReport> {
        let ime = Some(foreground_ime_info());
        let ocr = Some(ocr::ocr_info());
        let session_info = self.session.session_info();
        Ok(collect_capabilities_with_config(
            &args,
            session_info,
            ime,
            ocr,
            self.session.config().max_turn_ms,
            current_esc_monitor_mode(),
        ))
    }

    fn exec(&mut self, args: ExecArgs) -> AppResult<ExecOutput> {
        self.session.exec(args)
    }

    fn clone_capabilities_reader(&self) -> Option<Box<dyn CapabilitiesReader>> {
        Some(Box::new(LiveCapabilitiesReader {
            snapshot: self.session.snapshot_arc(),
            max_turn_ms: self.session.config().max_turn_ms,
        }))
    }

    fn exec_with_context(&mut self, args: ExecArgs, ctx: ExecContext) -> AppResult<ExecOutput> {
        self.session
            .exec_with_budget(args, ctx.request_id, ctx.deadline, &ctx.cancel_token)
    }

    fn on_queued_cancelled(&mut self, request_id: &Value) {
        self.session.record_queued_cancelled(request_id);
    }

    fn on_queued_timeout(&mut self, request_id: &Value) {
        self.session.record_queued_timeout(request_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_impl::McpServer;
    use serde_json::{Value, json};

    #[test]
    fn live_mcp_backend_handles_capabilities_and_exec_via_json_rpc() {
        let _lock = crate::platform::overlay::acquire_global_state_test_lock();
        let backend = LiveMcpBackend::new().unwrap();
        let mut server = McpServer::new(backend);

        let cap_req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"computer_capabilities","arguments":{"include_monitors":true,"include_ocr_languages":true}}}"#;
        let cap_resp: Value =
            serde_json::from_str(&server.handle_raw_message(cap_req).unwrap()).unwrap();
        assert_eq!(cap_resp["result"]["isError"], false);
        let cap_text = cap_resp["result"]["content"][0]["text"].as_str().unwrap();
        let cap_json: Value = serde_json::from_str(cap_text).unwrap();
        assert_eq!(
            cap_json["server"]["sandbox"],
            concat!("rustpython-", env!("RUSTPYTHON_VERSION"))
        );
        assert!(
            cap_json["ime"]["foreground_hwnd"]
                .as_str()
                .unwrap()
                .starts_with("0x")
        );

        let exec_req = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"computer_exec","arguments":{"code":"a = 6 * 7\nprint('hi')\na"}}}"#;
        let exec_resp: Value =
            serde_json::from_str(&server.handle_raw_message(exec_req).unwrap()).unwrap();
        assert_eq!(exec_resp["result"]["isError"], false);
        let exec_text = exec_resp["result"]["content"][0]["text"].as_str().unwrap();
        let exec_json: Value = serde_json::from_str(exec_text).unwrap();
        assert_eq!(exec_json["ok"], true);
        assert_eq!(exec_json["result"], json!(42));
        assert_eq!(exec_json["stdout"], "hi\n");
    }

    #[test]
    fn live_capabilities_respects_include_ocr_languages_flag_and_session_counts() {
        let _lock = crate::platform::overlay::acquire_global_state_test_lock();
        let mut backend = LiveMcpBackend::new().unwrap();
        let cap_no_ocr = backend
            .capabilities(CapabilitiesArgs {
                include_monitors: false,
                include_ocr_languages: false,
            })
            .unwrap();
        assert!(cap_no_ocr.dpi.monitors.is_empty());
        assert!(cap_no_ocr.ocr.languages.is_empty());
        assert_eq!(cap_no_ocr.session.exec_count, 0);

        let _ = backend
            .exec(ExecArgs {
                code: "val = 7".to_string(),
                timeout_ms: 5_000,
                return_image: false,
                reset_session: false,
            })
            .unwrap();
        let cap_after = backend.capabilities(CapabilitiesArgs::default()).unwrap();
        assert_eq!(cap_after.session.exec_count, 1);
        assert!(cap_after.ocr.available);
        assert!(!cap_after.ocr.languages.is_empty());
    }
}
