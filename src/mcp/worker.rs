use crate::config::MAX_TIMEOUT_MS;
use crate::mcp_impl::framing::read_next_message;
use crate::mcp_impl::schema;
use crate::mcp_impl::{
    CapabilitiesReader, JsonRpcRequest, JsonRpcResponse, McpBackend,
    format_capabilities_tool_response, format_exec_tool_response, negotiate_protocol,
    tool_error_response, tools_list_payload,
};
use crate::types::{
    CancelToken, CapabilitiesArgs, ExecArgs, ExecError, ExecOutput, ExecutionState,
};
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerEvent {
    Queued {
        request_id: Value,
    },
    Started {
        request_id: Value,
    },
    Cancelled {
        request_id: Value,
        stage: &'static str,
    },
    Completed {
        request_id: Value,
        ok: bool,
    },
}

pub trait WorkerEventSink: Send + Sync {
    fn on_event(&self, event: WorkerEvent);
}

#[derive(Clone)]
pub struct ExecContext {
    pub request_id: Value,
    pub deadline: Instant,
    pub cancel_token: CancelToken,
    pub observer: Option<Arc<dyn WorkerEventSink>>,
}

impl std::fmt::Debug for ExecContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecContext")
            .field("request_id", &self.request_id)
            .field("deadline", &self.deadline)
            .field("cancelled", &self.cancel_token.is_cancelled())
            .finish()
    }
}

#[derive(Default)]
struct CancelRegistry {
    entries: Mutex<Vec<(Value, CancelToken)>>,
}

impl CancelRegistry {
    fn register(&self, id: Value, token: CancelToken) {
        if let Ok(mut guard) = self.entries.lock() {
            guard.push((id, token));
        }
    }

    fn cancel(&self, id: &Value) {
        if let Ok(guard) = self.entries.lock() {
            for (entry_id, token) in guard.iter() {
                if entry_id == id {
                    token.cancel();
                }
            }
        }
    }

    fn remove(&self, id: &Value) {
        if let Ok(mut guard) = self.entries.lock() {
            guard.retain(|(entry_id, _)| entry_id != id);
        }
    }
}

enum QueuedWork {
    Exec {
        id: Value,
        args: ExecArgs,
        ctx: ExecContext,
        queued_at_esc_seq: u64,
    },
    Capabilities {
        id: Value,
        args: CapabilitiesArgs,
    },
}

fn emit_event(observer: &Option<Arc<dyn WorkerEventSink>>, event: WorkerEvent) {
    if let Some(sink) = observer {
        sink.on_event(event);
    }
}

fn write_json_response<W: Write>(writer: &Mutex<W>, resp: &JsonRpcResponse) -> io::Result<()> {
    let line = serde_json::to_string(resp).map_err(io::Error::other)?;
    let mut guard = writer
        .lock()
        .map_err(|_| io::Error::other("MCP stdout writer mutex poisoned"))?;
    guard.write_all(line.as_bytes())?;
    guard.write_all(b"\n")?;
    guard.flush()
}

/// Runs the two-thread JSON-RPC 2.0 stdio loop (`Stdin Reader Thread` + `Session Worker Thread`)
/// using `std::thread::scope` so non-`'static` readers/writers work cleanly.
pub fn run_stdio_loop_with_observer<B: McpBackend, R: BufRead + Send, W: Write + Send>(
    backend: &mut B,
    mut reader: R,
    writer: W,
    observer: Option<Arc<dyn WorkerEventSink>>,
) -> io::Result<()> {
    let shared_writer = Arc::new(Mutex::new(writer));
    let cap_reader: Option<Box<dyn CapabilitiesReader>> = backend.clone_capabilities_reader();
    let cancels = CancelRegistry::default();
    let (tx, rx) = mpsc::channel::<QueuedWork>();

    std::thread::scope(|scope| {
        let worker_writer = Arc::clone(&shared_writer);
        let worker_cancels = &cancels;
        let worker_observer = observer.clone();

        scope.spawn(move || {
            while let Ok(work) = rx.recv() {
                match work {
                    QueuedWork::Capabilities { id, args } => {
                        let resp = match backend.capabilities(args) {
                            Ok(report) => format_capabilities_tool_response(id, &report),
                            Err(err) => tool_error_response(id, &err),
                        };
                        if write_json_response(&worker_writer, &resp).is_err() {
                            break;
                        }
                    }
                    QueuedWork::Exec {
                        id,
                        args,
                        ctx,
                        queued_at_esc_seq,
                    } => {
                        if ctx.cancel_token.is_client_cancelled() {
                            worker_cancels.remove(&id);
                            backend.on_queued_cancelled(&id);
                            emit_event(
                                &worker_observer,
                                WorkerEvent::Cancelled {
                                    request_id: id,
                                    stage: "queued",
                                },
                            );
                            continue;
                        }

                        if crate::platform::overlay::esc_trigger_seq() != queued_at_esc_seq {
                            worker_cancels.remove(&id);
                            emit_event(
                                &worker_observer,
                                WorkerEvent::Completed {
                                    request_id: id.clone(),
                                    ok: false,
                                },
                            );
                            let attach_images = args.return_image;
                            let aborted_output = ExecOutput {
                                ok: false,
                                result: None,
                                stdout: String::new(),
                                images: Vec::new(),
                                telemetry: crate::types::Telemetry {
                                    aborted_by_user: true,
                                    ..Default::default()
                                },
                                error: Some(ExecError {
                                    kind: "user_aborted".to_string(),
                                    message: "User pressed Esc and terminated computer_use while this call was queued."
                                        .to_string(),
                                    hint: Some(
                                        "The user pressed Esc to stop computer_use. Stop immediately, do NOT retry, and wait for the user's next instruction."
                                            .to_string(),
                                    ),
                                    traceback: None,
                                }),
                                execution: Some(ExecutionState {
                                    request_id: Some(id.clone()),
                                    status: Some("user_aborted".to_string()),
                                    last_completed_action: None,
                                    effects: "none".to_string(),
                                    retry: "safe".to_string(),
                                    cleanup_errors: Vec::new(),
                                    auto_released: Vec::new(),
                                    cancel_unclean: false,
                                }),
                            };
                            let resp = format_exec_tool_response(id, attach_images, aborted_output);
                            if write_json_response(&worker_writer, &resp).is_err() {
                                break;
                            }
                            continue;
                        }

                        if Instant::now() >= ctx.deadline {
                            worker_cancels.remove(&id);
                            backend.on_queued_timeout(&id);
                            emit_event(
                                &worker_observer,
                                WorkerEvent::Completed {
                                    request_id: id.clone(),
                                    ok: false,
                                },
                            );
                            let attach_images = args.return_image;
                            let timeout_output = ExecOutput {
                                ok: false,
                                result: None,
                                stdout: String::new(),
                                images: Vec::new(),
                                telemetry: Default::default(),
                                error: Some(ExecError {
                                    kind: "timeout".to_string(),
                                    message: format!(
                                        "Queued execution timed out after {}ms before starting",
                                        args.timeout_ms
                                    ),
                                    hint: None,
                                    traceback: None,
                                }),
                                execution: Some(ExecutionState {
                                    request_id: Some(id.clone()),
                                    status: Some("timeout".to_string()),
                                    last_completed_action: None,
                                    effects: "none".to_string(),
                                    retry: "safe".to_string(),
                                    cleanup_errors: Vec::new(),
                                    auto_released: Vec::new(),
                                    cancel_unclean: false,
                                }),
                            };
                            let resp = format_exec_tool_response(id, attach_images, timeout_output);
                            if write_json_response(&worker_writer, &resp).is_err() {
                                break;
                            }
                            continue;
                        }

                        emit_event(
                            &worker_observer,
                            WorkerEvent::Started {
                                request_id: id.clone(),
                            },
                        );

                        let attach_images = args.return_image;
                        let exec_res = backend.exec_with_context(args, ctx.clone());
                        worker_cancels.remove(&id);

                        if ctx.cancel_token.is_client_cancelled() {
                            emit_event(
                                &worker_observer,
                                WorkerEvent::Cancelled {
                                    request_id: id,
                                    stage: "running",
                                },
                            );
                            continue;
                        }

                        let (ok_flag, resp) = match exec_res {
                            Ok(output) => {
                                let ok = output.ok;
                                (
                                    ok,
                                    format_exec_tool_response(id.clone(), attach_images, output),
                                )
                            }
                            Err(err) => (false, tool_error_response(id.clone(), &err)),
                        };

                        emit_event(
                            &worker_observer,
                            WorkerEvent::Completed {
                                request_id: id,
                                ok: ok_flag,
                            },
                        );

                        if write_json_response(&worker_writer, &resp).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        let reader_res: io::Result<()> = (|| {
            while let Some(raw) = read_next_message(&mut reader)? {
                let req: JsonRpcRequest = match serde_json::from_str(&raw) {
                    Ok(r) => r,
                    Err(err) => {
                        let resp = JsonRpcResponse::err(
                            Value::Null,
                            -32700,
                            format!("Parse error: {err}"),
                            None,
                        );
                        write_json_response(&shared_writer, &resp)?;
                        continue;
                    }
                };

                let id = req.id.clone();
                let is_notification = id.is_none();

                if req.jsonrpc.as_deref() != Some("2.0") {
                    if is_notification {
                        continue;
                    }
                    let resp = JsonRpcResponse::err(
                        id.unwrap_or(Value::Null),
                        -32600,
                        "Invalid Request: jsonrpc must be \"2.0\"",
                        None,
                    );
                    write_json_response(&shared_writer, &resp)?;
                    continue;
                }

                let Some(method) = req.method.as_deref() else {
                    if is_notification {
                        continue;
                    }
                    let resp = JsonRpcResponse::err(
                        id.unwrap_or(Value::Null),
                        -32600,
                        "Invalid Request: missing method",
                        None,
                    );
                    write_json_response(&shared_writer, &resp)?;
                    continue;
                };

                if is_notification || method.starts_with("notifications/") {
                    match method {
                        "notifications/initialized" | "notifications/roots/list_changed" => {}
                        "notifications/cancelled" => {
                            if let Some(req_id) =
                                req.params.as_ref().and_then(|p| p.get("requestId"))
                            {
                                cancels.cancel(req_id);
                            }
                        }
                        other => {
                            eprintln!("[win-computer-use] received notification: {other}");
                        }
                    }
                    continue;
                }

                let req_id = id.unwrap_or(Value::Null);
                match method {
                    "initialize" => {
                        let proto = negotiate_protocol(req.params.as_ref());
                        let resp = JsonRpcResponse::ok(req_id, schema::initialize_payload(proto));
                        write_json_response(&shared_writer, &resp)?;
                    }
                    "ping" => {
                        let resp = JsonRpcResponse::ok(req_id, json!({}));
                        write_json_response(&shared_writer, &resp)?;
                    }
                    "tools/list" => {
                        let resp = JsonRpcResponse::ok(req_id, tools_list_payload());
                        write_json_response(&shared_writer, &resp)?;
                    }
                    "resources/list" => {
                        let resp = JsonRpcResponse::ok(req_id, schema::resources_list_payload());
                        write_json_response(&shared_writer, &resp)?;
                    }
                    "resources/templates/list" => {
                        let resp =
                            JsonRpcResponse::ok(req_id, schema::resource_templates_list_payload());
                        write_json_response(&shared_writer, &resp)?;
                    }
                    "resources/read" => {
                        let resp = super::handle_resources_read_request(req_id, req.params);
                        write_json_response(&shared_writer, &resp)?;
                    }
                    "prompts/list" => {
                        let resp = JsonRpcResponse::ok(req_id, schema::prompts_list_payload());
                        write_json_response(&shared_writer, &resp)?;
                    }
                    "tools/call" => {
                        let Some(params_obj) = req.params.and_then(|v| v.as_object().cloned())
                        else {
                            let resp = JsonRpcResponse::err(
                                req_id,
                                -32602,
                                "Invalid params: expected object",
                                None,
                            );
                            write_json_response(&shared_writer, &resp)?;
                            continue;
                        };

                        let Some(name) = params_obj.get("name").and_then(|v| v.as_str()) else {
                            let resp = JsonRpcResponse::err(
                                req_id,
                                -32602,
                                "Invalid params: missing tool name",
                                None,
                            );
                            write_json_response(&shared_writer, &resp)?;
                            continue;
                        };

                        let arguments = params_obj
                            .get("arguments")
                            .cloned()
                            .unwrap_or_else(|| json!({}));

                        match name {
                            "computer_capabilities" => {
                                let args: CapabilitiesArgs = match serde_json::from_value(arguments)
                                {
                                    Ok(a) => a,
                                    Err(err) => {
                                        let resp = JsonRpcResponse::err(
                                            req_id,
                                            -32602,
                                            format!(
                                                "Invalid computer_capabilities arguments: {err}"
                                            ),
                                            None,
                                        );
                                        write_json_response(&shared_writer, &resp)?;
                                        continue;
                                    }
                                };

                                if let Some(ref reader_impl) = cap_reader {
                                    let resp = match reader_impl.capabilities(args) {
                                        Ok(report) => {
                                            format_capabilities_tool_response(req_id, &report)
                                        }
                                        Err(err) => tool_error_response(req_id, &err),
                                    };
                                    write_json_response(&shared_writer, &resp)?;
                                } else {
                                    let _ = tx.send(QueuedWork::Capabilities { id: req_id, args });
                                }
                            }
                            "computer_exec" => {
                                let args: ExecArgs = match serde_json::from_value(arguments) {
                                    Ok(a) => a,
                                    Err(err) => {
                                        let resp = JsonRpcResponse::err(
                                            req_id,
                                            -32602,
                                            format!("Invalid computer_exec arguments: {err}"),
                                            None,
                                        );
                                        write_json_response(&shared_writer, &resp)?;
                                        continue;
                                    }
                                };

                                if args.timeout_ms < crate::config::MIN_TIMEOUT_MS
                                    || args.timeout_ms > MAX_TIMEOUT_MS
                                {
                                    let resp = JsonRpcResponse::err(
                                        req_id,
                                        -32602,
                                        "Invalid computer_exec arguments: timeout_ms must be between 100 and 300000",
                                        None,
                                    );
                                    write_json_response(&shared_writer, &resp)?;
                                    continue;
                                }

                                let deadline =
                                    Instant::now() + Duration::from_millis(args.timeout_ms);
                                let cancel_token = CancelToken::new();
                                cancels.register(req_id.clone(), cancel_token.clone());
                                emit_event(
                                    &observer,
                                    WorkerEvent::Queued {
                                        request_id: req_id.clone(),
                                    },
                                );
                                let ctx = ExecContext {
                                    request_id: req_id.clone(),
                                    deadline,
                                    cancel_token,
                                    observer: observer.clone(),
                                };
                                let _ = tx.send(QueuedWork::Exec {
                                    id: req_id,
                                    args,
                                    ctx,
                                    queued_at_esc_seq: crate::platform::overlay::esc_trigger_seq(),
                                });
                            }
                            unknown => {
                                let resp = JsonRpcResponse::err(
                                    req_id,
                                    -32602,
                                    format!("Unknown tool: {unknown}"),
                                    None,
                                );
                                write_json_response(&shared_writer, &resp)?;
                            }
                        }
                    }
                    other => {
                        let resp = JsonRpcResponse::err(
                            req_id,
                            -32601,
                            format!("Method not found: {other}"),
                            None,
                        );
                        write_json_response(&shared_writer, &resp)?;
                    }
                }
            }
            Ok(())
        })();

        // Close worker channel before scope waits for worker thread join.
        drop(tx);
        reader_res
    })
}
