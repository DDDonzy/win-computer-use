pub mod args;
pub mod bindings;
pub mod bridge;
pub mod registry;

use crate::config::{MAX_INLINE_IMAGES, MAX_TIMEOUT_MS, MIN_TIMEOUT_MS, RuntimeConfig};
use crate::error::{AppError, AppResult};
use crate::platform::{
    input::{SessionInputPrefs, TurnInputLease},
    overlay::{self, ActiveTaskGuard},
    uia::UiaClient,
};
use crate::types::{
    CancelToken, ExecArgs, ExecError, ExecOutput, ExecutionState, SessionInfo, Telemetry,
    format_hwnd,
};
use crate::vision::store::{self as image_store, ImageRegistry, SessionTempDir, ViewRegistry};
use bindings::{
    EscGuard, StorageHostContext, dispatch_host_call, system::sleep_bounded_checking_esc,
};
use bridge::{
    MAX_STDOUT_BYTES, SandboxCallArgs, SharedStdoutBuffer, exec_error_from_py, json_to_py,
    panic_payload_message, py_to_json, py_to_sandbox_value,
};
use registry::{HOST_FUNCTIONS, HostFunction};
use rustpython_vm::builtins::PyStrRef;
use rustpython_vm::compiler::{Mode, ast, parser};
use rustpython_vm::function::FuncArgs;
use rustpython_vm::scope::Scope;
use rustpython_vm::signal::{self, UserSignalSender};
use rustpython_vm::{Interpreter, PyResult, Settings, VirtualMachine};
use serde_json::Value;
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

const MAX_RECURSION_DEPTH: u32 = 500;
const MAX_SUSPENSIONS: usize = 20_000;
const VM_THREAD_STACK_BYTES: usize = 16 * 1024 * 1024;
const WATCHDOG_POLL_INTERVAL: Duration = Duration::from_millis(15);

/// Top-level frozen stdlib packages/modules excluded from the sandbox for defense-in-depth.
/// Native `host_env` modules (`nt`, `posix`, `socket`, `_ctypes`, `winreg`, etc.) are already
/// omitted at compile time via `default-features = false`.
const BLOCKED_FROZEN_TOP_LEVEL: &[&str] = &[
    "asyncio",
    "bdb",
    "bz2",
    "code",
    "codeop",
    "compileall",
    "ctypes",
    "curses",
    "dbm",
    "doctest",
    "ensurepip",
    "faulthandler",
    "fcntl",
    "filecmp",
    "fileinput",
    "ftplib",
    "genericpath",
    "getpass",
    "glob",
    "gzip",
    "http",
    "idlelib",
    "imaplib",
    "logging",
    "lzma",
    "mmap",
    "msvcrt",
    "multiprocessing",
    "nt",
    "ntpath",
    "os",
    "pathlib",
    "pdb",
    "platform",
    "poplib",
    "posix",
    "posixpath",
    "pty",
    "py_compile",
    "pydoc",
    "runpy",
    "select",
    "selectors",
    "shelve",
    "shutil",
    "signal",
    "site",
    "smtplib",
    "socket",
    "socketserver",
    "sqlite3",
    "ssl",
    "subprocess",
    "sysconfig",
    "tarfile",
    "tempfile",
    "termios",
    "test",
    "tkinter",
    "tty",
    "turtle",
    "turtledemo",
    "unittest",
    "urllib",
    "venv",
    "webbrowser",
    "winreg",
    "winsound",
    "xmlrpc",
    "zipfile",
];

fn is_blocked_frozen_module(name: &str) -> bool {
    let top = name.split('.').next().unwrap_or(name);
    BLOCKED_FROZEN_TOP_LEVEL.contains(&top)
}

pub use bridge::{SandboxCallArgs as HostCallArgs, SandboxValue as HostArgValue};
pub use registry::HostFunction as SandboxHostFunction;

#[derive(Debug, Clone, Default)]
pub struct SessionSnapshot {
    pub exec_count: u64,
    pub image_handles: usize,
    pub preview_views: usize,
    pub last_execution: Option<ExecutionState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AbortKind {
    None,
    Timeout,
    Cancelled,
    EmergencyStop,
}

enum HostReply {
    Return(Value),
    RecoverableError(String),
    FatalAbort(String),
}

enum ActorEvent {
    HostCall {
        func: HostFunction,
        args: SandboxCallArgs,
        reply_tx: mpsc::Sender<HostReply>,
    },
    Sleep {
        dur_ms: f64,
        reply_tx: mpsc::Sender<HostReply>,
    },
    Done(Result<Value, ExecError>),
}

enum VmCommand {
    Run {
        code: String,
        event_tx: mpsc::Sender<ActorEvent>,
    },
    Reset {
        ack_tx: mpsc::Sender<()>,
    },
    Shutdown,
}

struct PyVmActor {
    cmd_tx: mpsc::Sender<VmCommand>,
    signal_tx: UserSignalSender,
    exec_gen: Arc<AtomicU64>,
    stdout_buf: SharedStdoutBuffer,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl PyVmActor {
    fn spawn() -> AppResult<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<VmCommand>();
        let (signal_tx, signal_rx) = signal::user_signal_channel();
        let exec_gen = Arc::new(AtomicU64::new(1));
        let stdout_buf = SharedStdoutBuffer::new(MAX_STDOUT_BYTES);
        let stdout_clone = stdout_buf.clone();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

        let thread = std::thread::Builder::new()
            .name("wcu-py-vm".to_string())
            .stack_size(VM_THREAD_STACK_BYTES)
            .spawn(move || {
                vm_actor_main(cmd_rx, signal_rx, stdout_clone, ready_tx);
            })
            .map_err(|e| AppError::internal(format!("Failed to spawn Python VM thread: {e}")))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                cmd_tx,
                signal_tx,
                exec_gen,
                stdout_buf,
                thread: Some(thread),
            }),
            Ok(Err(msg)) => {
                let _ = thread.join();
                Err(AppError::internal(format!(
                    "Failed to initialize RustPython sandbox: {msg}"
                )))
            }
            Err(_) => {
                let _ = thread.join();
                Err(AppError::internal(
                    "Python VM thread exited during initialization",
                ))
            }
        }
    }

    fn next_exec_gen(&self) -> u64 {
        self.exec_gen.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn bump_exec_gen(&self) {
        self.exec_gen.fetch_add(1, Ordering::AcqRel);
    }

    fn send_interrupt(&self, expected_gen: u64, msg: String) {
        let gen_ref = Arc::clone(&self.exec_gen);
        let _ = self.signal_tx.send(Box::new(move |vm| {
            if gen_ref.load(Ordering::Acquire) == expected_gen {
                Err(vm
                    .new_exception_msg(vm.ctx.exceptions.keyboard_interrupt.to_owned(), msg.into()))
            } else {
                Ok(())
            }
        }));
    }

    fn reset(&self) -> bool {
        let (ack_tx, ack_rx) = mpsc::channel();
        if self.cmd_tx.send(VmCommand::Reset { ack_tx }).is_err() {
            return false;
        }
        ack_rx.recv_timeout(Duration::from_secs(5)).is_ok()
    }
}

impl Drop for PyVmActor {
    fn drop(&mut self) {
        self.bump_exec_gen();
        let _ = self.cmd_tx.send(VmCommand::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn build_sandbox_interpreter(signal_rx: signal::UserSignalReceiver) -> Interpreter {
    let mut settings = Settings::default();
    settings.isolated = true;
    settings.install_signal_handlers = false;
    settings.import_site = false;
    settings.allow_external_library = false;

    let mut builder = Interpreter::builder(settings);
    let stdlib_defs = rustpython_stdlib::stdlib_module_defs(&builder.ctx);
    let frozen_iter = rustpython_pylib::FROZEN_STDLIB
        .decode()
        .filter(|(name, _)| !is_blocked_frozen_module(name));

    builder = builder
        .add_native_modules(&stdlib_defs)
        .add_frozen_modules(frozen_iter)
        .init_hook(move |vm| {
            vm.set_user_signal_channel(signal_rx);
        });
    builder.build()
}

fn invoke_sleep_bridge(
    vm: &VirtualMachine,
    active_tx: &Arc<Mutex<Option<mpsc::Sender<ActorEvent>>>>,
    dur_ms: f64,
) -> PyResult {
    let tx = active_tx
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .ok_or_else(|| {
            vm.new_runtime_error("time.sleep invoked outside active computer_exec call")
        })?;
    let (reply_tx, reply_rx) = mpsc::channel();
    if tx.send(ActorEvent::Sleep { dur_ms, reply_tx }).is_err() {
        return Err(vm.new_exception_msg(
            vm.ctx.exceptions.keyboard_interrupt.to_owned(),
            "Execution aborted".into(),
        ));
    }
    let reply = vm.allow_threads(|| reply_rx.recv());
    match reply {
        Ok(HostReply::Return(val)) => {
            json_to_py(vm, &val).map_err(|e| vm.new_runtime_error(e.to_string()))
        }
        Ok(HostReply::RecoverableError(msg)) => Err(vm.new_runtime_error(msg)),
        Ok(HostReply::FatalAbort(msg)) => {
            Err(vm.new_exception_msg(vm.ctx.exceptions.keyboard_interrupt.to_owned(), msg.into()))
        }
        Err(_) => Err(vm.new_exception_msg(
            vm.ctx.exceptions.keyboard_interrupt.to_owned(),
            "Execution aborted".into(),
        )),
    }
}

fn invoke_host_bridge(
    vm: &VirtualMachine,
    active_tx: &Arc<Mutex<Option<mpsc::Sender<ActorEvent>>>>,
    func: HostFunction,
    call_args: SandboxCallArgs,
) -> PyResult {
    let tx = active_tx
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .ok_or_else(|| {
            vm.new_runtime_error("Host function invoked outside active computer_exec call")
        })?;
    let (reply_tx, reply_rx) = mpsc::channel();
    if tx
        .send(ActorEvent::HostCall {
            func,
            args: call_args,
            reply_tx,
        })
        .is_err()
    {
        return Err(vm.new_exception_msg(
            vm.ctx.exceptions.keyboard_interrupt.to_owned(),
            "Execution aborted".into(),
        ));
    }
    let reply = vm.allow_threads(|| reply_rx.recv());
    match reply {
        Ok(HostReply::Return(val)) => {
            json_to_py(vm, &val).map_err(|e| vm.new_runtime_error(e.to_string()))
        }
        Ok(HostReply::RecoverableError(msg)) => Err(vm.new_runtime_error(msg)),
        Ok(HostReply::FatalAbort(msg)) => {
            Err(vm.new_exception_msg(vm.ctx.exceptions.keyboard_interrupt.to_owned(), msg.into()))
        }
        Err(_) => Err(vm.new_exception_msg(
            vm.ctx.exceptions.keyboard_interrupt.to_owned(),
            "Execution aborted".into(),
        )),
    }
}

fn configure_sandbox_vm(
    vm: &VirtualMachine,
    active_tx: &Arc<Mutex<Option<mpsc::Sender<ActorEvent>>>>,
    stdout_buf: &SharedStdoutBuffer,
) -> Result<(), String> {
    let fmt_exc = |exc: rustpython_vm::builtins::PyBaseExceptionRef| -> String {
        let mut s = String::new();
        let _ = vm.write_exception(&mut s, &exc);
        s
    };

    // 1. Install captured sys.stdout / sys.stderr and non-blocking sys.stdin, and cap recursion.
    let writer_buf = stdout_buf.clone();
    let write_fn = vm.new_function("_sandbox_write", move |text: PyStrRef| -> usize {
        let s = text.as_wtf8().to_string_lossy();
        let len = s.chars().count();
        writer_buf.append_str(&s);
        len
    });

    let bootstrap_code = format!(
        r#"
import sys
class _SandboxOut:
    encoding = "utf-8"
    errors = "replace"
    closed = False
    def __init__(self, fn):
        self._fn = fn
    def write(self, s):
        if not isinstance(s, str):
            raise TypeError("write() argument must be str")
        return self._fn(s)
    def writelines(self, lines):
        for line in lines:
            self.write(line)
    def flush(self):
        return None
    def isatty(self):
        return False
    def writable(self):
        return True
    def readable(self):
        return False

class _SandboxIn:
    encoding = "utf-8"
    errors = "replace"
    closed = False
    def read(self, size=-1):
        return ""
    def readline(self, size=-1):
        return ""
    def isatty(self):
        return False
    def writable(self):
        return False
    def readable(self):
        return True

class _BlockedFileIO:
    def __init__(self, *args, **kwargs):
        raise PermissionError("File I/O via FileIO is disabled in computer_exec sandbox")

_out = _SandboxOut(_sandbox_write)
_in = _SandboxIn()
sys.stdout = _out
sys.__stdout__ = _out
sys.stderr = _out
sys.__stderr__ = _out
sys.stdin = _in
sys.__stdin__ = _in
sys.setrecursionlimit({MAX_RECURSION_DEPTH})
"#
    );
    let bootstrap_scope = vm.new_scope_with_builtins();
    bootstrap_scope
        .globals
        .set_item("_sandbox_write", write_fn.into(), vm)
        .map_err(&fmt_exc)?;
    let compiled = vm
        .compile(&bootstrap_code, Mode::Exec, "<sandbox_bootstrap>")
        .map_err(|e| format!("bootstrap compile failed: {e}"))?;
    let blocked_fileio_cls = {
        vm.run_code_obj(compiled, bootstrap_scope.clone())
            .map_err(&fmt_exc)?;
        bootstrap_scope
            .globals
            .get_item("_BlockedFileIO", vm)
            .map_err(&fmt_exc)?
    };

    // 2. Block ambient file I/O (builtins.open, _io.open, _io.open_code, _io.FileIO) and input().
    let blocked_open =
        vm.new_function("open", |_args: FuncArgs, vm: &VirtualMachine| -> PyResult {
            Err(vm.new_exception_msg(
                vm.ctx.exceptions.permission_error.to_owned(),
                "File I/O via open() is disabled in computer_exec sandbox".into(),
            ))
        });
    vm.builtins
        .set_attr("open", blocked_open.clone(), vm)
        .map_err(&fmt_exc)?;

    if let Ok(io_mod) = vm.import("_io", 0) {
        let _ = io_mod.set_attr("open", blocked_open.clone(), vm);
        let _ = io_mod.set_attr("open_code", blocked_open, vm);
        let _ = io_mod.set_attr("FileIO", blocked_fileio_cls, vm);
    }

    let blocked_input = vm.new_function(
        "input",
        |_args: FuncArgs, vm: &VirtualMachine| -> PyResult {
            Err(vm.new_runtime_error("Interactive input() is disabled in computer_exec sandbox"))
        },
    );
    vm.builtins
        .set_attr("input", blocked_input, vm)
        .map_err(&fmt_exc)?;

    // 3. Override time.sleep(seconds) to route through cancellable Esc/deadline-aware host sleep.
    if let Ok(time_mod) = vm.import("time", 0) {
        let sleep_tx = Arc::clone(active_tx);
        let cancellable_time_sleep = vm.new_function(
            "sleep",
            move |args: FuncArgs, vm: &VirtualMachine| -> PyResult {
                if !args.kwargs.is_empty() || args.args.len() != 1 {
                    return Err(vm.new_type_error("time.sleep() takes exactly one argument"));
                }
                let raw = py_to_sandbox_value(vm, &args.args[0]);
                let Some(secs) = raw.as_float() else {
                    return Err(vm.new_type_error(format!(
                        "time.sleep() argument must be a real number, not {}",
                        raw.type_name()
                    )));
                };
                if !secs.is_finite() || secs < 0.0 {
                    return Err(vm.new_value_error("sleep length must be non-negative and finite"));
                }
                invoke_sleep_bridge(vm, &sleep_tx, secs * 1000.0)
            },
        );
        time_mod
            .set_attr("sleep", cancellable_time_sleep, vm)
            .map_err(&fmt_exc)?;
    }

    // 4. Register all 24 host functions on builtins so they are always visible across scopes/resets.
    for spec in HOST_FUNCTIONS {
        let func = spec.func;
        let tx_ref = Arc::clone(active_tx);
        let py_fn = vm.new_function(
            spec.name,
            move |args: FuncArgs, vm: &VirtualMachine| -> PyResult {
                let pos = args
                    .args
                    .iter()
                    .map(|obj| py_to_sandbox_value(vm, obj))
                    .collect();
                let kw = args
                    .kwargs
                    .iter()
                    .map(|(k, v)| (k.to_string_lossy().into_owned(), py_to_sandbox_value(vm, v)))
                    .collect();
                let call_args = SandboxCallArgs::from_pos_kw(pos, kw);
                invoke_host_bridge(vm, &tx_ref, func, call_args)
            },
        );
        vm.builtins
            .set_attr(spec.name, py_fn, vm)
            .map_err(&fmt_exc)?;
    }

    Ok(())
}

fn eval_snippet(vm: &VirtualMachine, scope: &Scope, code: &str) -> Result<Value, ExecError> {
    let run_full_exec = |src: &str| -> Result<Value, ExecError> {
        let code_obj = vm
            .compile(src, Mode::Exec, "<computer_exec>")
            .map_err(|err| {
                let py_exc = err.into_pyexception(vm, Some(src));
                exec_error_from_py(vm, &py_exc)
            })?;
        vm.run_code_obj(code_obj, scope.clone())
            .map(|_| Value::Null)
            .map_err(|exc| exec_error_from_py(vm, &exc))
    };

    let Ok(parsed) = parser::parse_module(code) else {
        return run_full_exec(code);
    };
    let body = &parsed.syntax().body;
    if body.is_empty() {
        return Ok(Value::Null);
    }

    if let Some(ast::Stmt::Expr(expr_stmt)) = body.last() {
        let stmt_start = expr_stmt.range.start().to_usize();
        let stmt_end = expr_stmt.range.end().to_usize();
        if stmt_start <= stmt_end && stmt_end <= code.len() {
            let prefix = &code[..stmt_start];
            let expr_slice = &code[stmt_start..stmt_end];

            if !prefix.trim().is_empty() {
                let prefix_code =
                    vm.compile(prefix, Mode::Exec, "<computer_exec>")
                        .map_err(|err| {
                            let py_exc = err.into_pyexception(vm, Some(prefix));
                            exec_error_from_py(vm, &py_exc)
                        })?;
                vm.run_code_obj(prefix_code, scope.clone())
                    .map_err(|exc| exec_error_from_py(vm, &exc))?;
            }

            let leading_newlines = prefix.bytes().filter(|&b| b == b'\n').count();
            let mut padded_expr = String::with_capacity(leading_newlines + expr_slice.len());
            for _ in 0..leading_newlines {
                padded_expr.push('\n');
            }
            padded_expr.push_str(expr_slice);

            if let Ok(eval_code) = vm.compile(&padded_expr, Mode::Eval, "<computer_exec>") {
                let py_val = vm
                    .run_code_obj(eval_code, scope.clone())
                    .map_err(|exc| exec_error_from_py(vm, &exc))?;
                return Ok(py_to_json(vm, &py_val));
            }
            return run_full_exec(&padded_expr);
        }
    }

    run_full_exec(code)
}

fn vm_actor_main(
    cmd_rx: mpsc::Receiver<VmCommand>,
    signal_rx: signal::UserSignalReceiver,
    stdout_buf: SharedStdoutBuffer,
    ready_tx: mpsc::Sender<Result<(), String>>,
) {
    let active_tx: Arc<Mutex<Option<mpsc::Sender<ActorEvent>>>> = Arc::new(Mutex::new(None));
    let interp = build_sandbox_interpreter(signal_rx);

    let init_res = interp.enter(|vm| {
        configure_sandbox_vm(vm, &active_tx, &stdout_buf)?;
        Ok::<Scope, String>(vm.new_scope_with_builtins())
    });

    let mut scope = match init_res {
        Ok(s) => {
            let _ = ready_tx.send(Ok(()));
            s
        }
        Err(err_msg) => {
            let _ = ready_tx.send(Err(err_msg));
            return;
        }
    };

    // Wait on cmd_rx OUTSIDE interp.enter(...) so the actor thread stays detached while idle
    // and never blocks stop-the-world GC or finalization in other interpreters.
    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            VmCommand::Run { code, event_tx } => {
                let res = interp.enter(|vm| {
                    if let Ok(mut guard) = active_tx.lock() {
                        *guard = Some(event_tx.clone());
                    }
                    let out = eval_snippet(vm, &scope, &code);
                    if let Ok(mut guard) = active_tx.lock() {
                        *guard = None;
                    }
                    out
                });
                let _ = event_tx.send(ActorEvent::Done(res));
            }
            VmCommand::Reset { ack_tx } => {
                scope = interp.enter(|vm| vm.new_scope_with_builtins());
                let _ = ack_tx.send(());
            }
            VmCommand::Shutdown => break,
        }
    }
}

pub struct SandboxSession {
    config: RuntimeConfig,
    vm: Option<PyVmActor>,
    images: ImageRegistry,
    views: ViewRegistry,
    input_prefs: SessionInputPrefs,
    session_dir: SessionTempDir,
    uia: UiaClient,
    exec_count: u64,
    last_execution: Option<ExecutionState>,
    snapshot: Arc<Mutex<SessionSnapshot>>,
}

impl SandboxSession {
    pub fn new() -> AppResult<Self> {
        Self::with_config(RuntimeConfig::default())
    }

    pub fn with_config(config: RuntimeConfig) -> AppResult<Self> {
        overlay::ensure_overlay_initialized();
        let uia = UiaClient::new()?;
        let session_dir = SessionTempDir::new()?;
        let turn_ms = config.max_turn_ms.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
        let mut cfg = config;
        cfg.max_turn_ms = turn_ms;
        let vm = PyVmActor::spawn()?;
        Ok(Self {
            vm: Some(vm),
            config: cfg,
            images: ImageRegistry::new(),
            views: ViewRegistry::new(),
            input_prefs: SessionInputPrefs::new(),
            session_dir,
            uia,
            exec_count: 0,
            last_execution: None,
            snapshot: Arc::new(Mutex::new(SessionSnapshot::default())),
        })
    }

    pub fn session_dir(&self) -> &Path {
        self.session_dir.root()
    }

    fn allowed_export_roots(&self) -> Vec<PathBuf> {
        if self.config.export_dirs.is_empty() {
            // Default trusted local mode: no directory whitelist restriction.
            Vec::new()
        } else {
            let mut roots = vec![self.session_dir.root().to_path_buf()];
            roots.extend(self.config.export_dirs.iter().cloned());
            roots
        }
    }

    pub fn config(&self) -> &RuntimeConfig {
        &self.config
    }

    pub fn snapshot_arc(&self) -> Arc<Mutex<SessionSnapshot>> {
        Arc::clone(&self.snapshot)
    }

    fn sync_snapshot(&self) {
        if let Ok(mut guard) = self.snapshot.lock() {
            guard.exec_count = self.exec_count;
            guard.image_handles = self.images.len();
            guard.preview_views = self.views.len();
            guard.last_execution = self.last_execution.clone();
        }
    }

    pub fn reset(&mut self) {
        let reset_ok = self.vm.as_ref().is_some_and(PyVmActor::reset);
        if !reset_ok {
            self.vm = PyVmActor::spawn().ok();
        }
        self.images.clear();
        self.views.clear();
        self.input_prefs.clear();
        if let Ok(fresh_dir) = SessionTempDir::new() {
            let old_dir = std::mem::replace(&mut self.session_dir, fresh_dir);
            drop(old_dir);
        }
        self.exec_count = 0;
        self.last_execution = None;
        self.sync_snapshot();
    }

    pub fn record_queued_cancelled(&mut self, request_id: &Value) {
        self.last_execution = Some(ExecutionState {
            request_id: Some(request_id.clone()),
            status: Some("cancelled".to_string()),
            last_completed_action: None,
            effects: "none".to_string(),
            retry: "safe".to_string(),
            cleanup_errors: Vec::new(),
            auto_released: Vec::new(),
            cancel_unclean: false,
        });
        self.sync_snapshot();
    }

    pub fn record_queued_timeout(&mut self, request_id: &Value) {
        self.last_execution = Some(ExecutionState {
            request_id: Some(request_id.clone()),
            status: Some("timeout".to_string()),
            last_completed_action: None,
            effects: "none".to_string(),
            retry: "safe".to_string(),
            cleanup_errors: Vec::new(),
            auto_released: Vec::new(),
            cancel_unclean: false,
        });
        self.sync_snapshot();
    }

    pub fn exec_count(&self) -> u64 {
        self.exec_count
    }

    pub fn images(&self) -> &ImageRegistry {
        &self.images
    }

    pub fn images_mut(&mut self) -> &mut ImageRegistry {
        &mut self.images
    }

    pub fn views(&self) -> &ViewRegistry {
        &self.views
    }

    pub fn session_info(&self) -> SessionInfo {
        SessionInfo {
            exec_count: self.exec_count,
            image_handles: self.images.len(),
            preview_views: self.views.len(),
            last_execution: self.last_execution.clone(),
        }
    }

    pub fn exec(&mut self, args: ExecArgs) -> AppResult<ExecOutput> {
        let timeout_ms = args.timeout_ms.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let cancel = CancelToken::new();
        self.exec_with_budget(args, Value::Null, deadline, &cancel)
    }

    pub fn exec_with_budget(
        &mut self,
        args: ExecArgs,
        request_id: Value,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> AppResult<ExecOutput> {
        if cancel.is_client_cancelled() {
            self.record_queued_cancelled(&request_id);
            let exec_state = self.last_execution.clone().unwrap();
            return Ok(ExecOutput {
                ok: false,
                result: None,
                stdout: String::new(),
                images: Vec::new(),
                telemetry: Telemetry::default(),
                error: Some(ExecError {
                    kind: "cancelled".to_string(),
                    message: "Execution cancelled by client".to_string(),
                    hint: None,
                    traceback: None,
                }),
                execution: Some(exec_state),
            });
        }

        let timeout_ms = args.timeout_ms.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS);
        let remaining_at_start = deadline.saturating_duration_since(Instant::now());
        if remaining_at_start.is_zero() {
            self.record_queued_timeout(&request_id);
            let exec_state = self.last_execution.clone().unwrap();
            return Ok(ExecOutput {
                ok: false,
                result: None,
                stdout: String::new(),
                images: Vec::new(),
                telemetry: Telemetry::default(),
                error: Some(ExecError {
                    kind: "timeout".to_string(),
                    message: format!("Execution timed out after {timeout_ms}ms"),
                    hint: None,
                    traceback: None,
                }),
                execution: Some(exec_state),
            });
        }

        if args.reset_session {
            self.reset();
        }
        if self.vm.is_none() {
            self.vm = Some(PyVmActor::spawn()?);
        }

        self.views.clear_pending_previews();
        self.exec_count += 1;

        let turn_cap = Duration::from_millis(
            self.config
                .max_turn_ms
                .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS),
        );

        let started = Instant::now();
        let mut telemetry = Telemetry::default();
        let req_id_opt = if request_id.is_null() {
            None
        } else {
            Some(request_id.clone())
        };
        let mut exec_state = ExecutionState::clean(req_id_opt);
        let mut abort_kind = AbortKind::None;
        let mut abort_msg: Option<String> = None;

        let allowed_roots = self.allowed_export_roots();
        let vm_actor = self.vm.as_ref().expect("VM actor initialized above");
        let images = &mut self.images;
        let views = &mut self.views;
        let input_prefs = &mut self.input_prefs;
        let uia = &self.uia;
        let code = &args.code;
        let _active_task_guard = ActiveTaskGuard::enter(cancel.clone());
        let esc_seq_at_start = overlay::esc_trigger_seq();
        let esc_guard = EscGuard { esc_seq_at_start };
        let storage_ctx = StorageHostContext {
            read_only: self.config.read_only,
            no_foreground: self.config.no_foreground,
            allow_screen_fallback: self.config.allow_screen_fallback,
            max_turn_ms: self.config.max_turn_ms,
            previews_dir: self.session_dir.previews_dir(),
            saved_dir: self.session_dir.saved_dir(),
            allowed_roots: &allowed_roots,
        };

        let mut turn_lease = TurnInputLease::new();
        let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
            run_vm_loop(
                vm_actor,
                code,
                timeout_ms,
                deadline,
                turn_cap,
                cancel,
                &esc_guard,
                &storage_ctx,
                &mut telemetry,
                &mut exec_state,
                &mut turn_lease,
                &mut abort_kind,
                &mut abort_msg,
                images,
                views,
                input_prefs,
                uia,
            )
        }));

        let abnormal_exit = !matches!(caught, Ok(VmLoopOutcome::Ok(_)))
            || abort_kind != AbortKind::None
            || esc_guard.esc_fired_this_exec();
        let cleanup_report = turn_lease.finish_turn(abnormal_exit);
        exec_state
            .cleanup_errors
            .extend(cleanup_report.cleanup_errors);
        exec_state.cancel_unclean = cleanup_report.cancel_unclean;
        if !cleanup_report.auto_released.is_empty() {
            if !abnormal_exit {
                vm_actor.stdout_buf.append_str(&format!(
                    "[win_mouse] auto-released at end of computer_exec: [{}] (pair down/up within the same call)\n",
                    cleanup_report.auto_released.join(", ")
                ));
            }
            exec_state.auto_released = cleanup_report.auto_released;
        }

        let print_buf = vm_actor.stdout_buf.take_string();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        telemetry.elapsed_ms = elapsed_ms;
        telemetry.aborted_by_user =
            abort_kind == AbortKind::EmergencyStop || esc_guard.esc_fired_this_exec();

        let pending = self.views.take_pending_previews_with_bytes();
        self.input_prefs.prune_closed_windows();
        let mut previews = Vec::with_capacity(pending.len());
        let mut inlined_count = 0usize;
        let mut seen_hashes: HashSet<(u64, usize)> = HashSet::new();
        for (mut info, maybe_bytes) in pending {
            if args.return_image {
                if inlined_count < MAX_INLINE_IMAGES {
                    let raw_bytes = match maybe_bytes {
                        Some(bytes) => Ok(bytes),
                        None => std::fs::read(&info.path),
                    };
                    match raw_bytes {
                        Ok(bytes) => {
                            let mut hasher = DefaultHasher::new();
                            bytes.hash(&mut hasher);
                            let sig = (hasher.finish(), bytes.len());
                            if !seen_hashes.insert(sig) {
                                info.base64_png = None;
                                info.inlined = false;
                                info.inline_omitted_reason = Some("duplicate_in_turn".to_string());
                            } else {
                                info.base64_png = Some(image_store::base64_png_from_bytes(&bytes));
                                info.inlined = true;
                                info.inline_omitted_reason = None;
                                inlined_count += 1;
                            }
                        }
                        Err(_) => {
                            info.base64_png = None;
                            info.inlined = false;
                            info.inline_omitted_reason = Some("inline_encode_failed".to_string());
                        }
                    }
                } else {
                    info.base64_png = None;
                    info.inlined = false;
                    info.inline_omitted_reason = Some("max_inline_images_exceeded".to_string());
                }
            } else {
                info.base64_png = None;
                info.inlined = false;
                info.inline_omitted_reason = Some("return_image_false".to_string());
            }
            previews.push(info);
        }

        let output = match caught {
            Ok(VmLoopOutcome::Ok(val)) => {
                exec_state.status = Some("ok".to_string());
                ExecOutput {
                    ok: true,
                    result: Some(val),
                    stdout: print_buf,
                    images: previews,
                    telemetry,
                    error: None,
                    execution: Some(exec_state.clone()),
                }
            }
            Ok(VmLoopOutcome::Err(mut err)) => {
                match abort_kind {
                    AbortKind::Cancelled => {
                        err.kind = "cancelled".to_string();
                        if let Some(m) = abort_msg.take() {
                            err.message = m;
                        }
                        exec_state.status = Some("cancelled".to_string());
                    }
                    AbortKind::EmergencyStop => {
                        err.kind = "user_aborted".to_string();
                        err.message =
                            "User pressed Esc and terminated this computer_use execution."
                                .to_string();
                        exec_state.status = Some("user_aborted".to_string());
                    }
                    AbortKind::Timeout => {
                        err.kind = "timeout".to_string();
                        if let Some(m) = abort_msg.take() {
                            err.message = m;
                        }
                        exec_state.status = Some("timeout".to_string());
                    }
                    AbortKind::None => {
                        let status = if err.kind == "timeout" {
                            "timeout"
                        } else if err.kind == "user_aborted" || err.kind == "emergency_stop" {
                            err.kind = "user_aborted".to_string();
                            "user_aborted"
                        } else {
                            "error"
                        };
                        exec_state.status = Some(status.to_string());
                    }
                }
                err.hint = contextual_error_hint(&err, &exec_state);
                ExecOutput {
                    ok: false,
                    result: None,
                    stdout: print_buf,
                    images: previews,
                    telemetry,
                    error: Some(err),
                    execution: Some(exec_state.clone()),
                }
            }
            Ok(VmLoopOutcome::VmDisconnected(msg)) => {
                self.vm = PyVmActor::spawn().ok();
                exec_state.status = Some("panic".to_string());
                ExecOutput {
                    ok: false,
                    result: None,
                    stdout: print_buf,
                    images: previews,
                    telemetry,
                    error: Some(ExecError {
                        kind: "panic".to_string(),
                        message: msg,
                        hint: None,
                        traceback: None,
                    }),
                    execution: Some(exec_state.clone()),
                }
            }
            Err(panic_payload) => {
                self.vm = PyVmActor::spawn().ok();
                let panic_msg = panic_payload_message(&*panic_payload);
                exec_state.status = Some("panic".to_string());
                ExecOutput {
                    ok: false,
                    result: None,
                    stdout: print_buf,
                    images: previews,
                    telemetry,
                    error: Some(ExecError {
                        kind: "panic".to_string(),
                        message: format!("Sandbox execution panicked: {panic_msg}"),
                        hint: None,
                        traceback: None,
                    }),
                    execution: Some(exec_state.clone()),
                }
            }
        };

        self.last_execution = Some(exec_state);
        self.sync_snapshot();
        Ok(output)
    }
}

enum VmLoopOutcome {
    Ok(Value),
    Err(ExecError),
    VmDisconnected(String),
}

fn check_abort_condition(
    timeout_ms: u64,
    deadline: Instant,
    turn_start: Instant,
    turn_cap: Duration,
    cancel: &CancelToken,
    esc_guard: &EscGuard,
) -> Option<(AbortKind, String)> {
    if cancel.is_esc_cancelled() || esc_guard.esc_fired_this_exec() {
        return Some((
            AbortKind::EmergencyStop,
            "User pressed Esc and terminated this computer_use execution.".to_string(),
        ));
    }
    if cancel.is_client_cancelled() {
        return Some((
            AbortKind::Cancelled,
            "Execution cancelled by client".to_string(),
        ));
    }
    let now = Instant::now();
    if now >= deadline {
        return Some((
            AbortKind::Timeout,
            format!("Execution timed out after {timeout_ms}ms"),
        ));
    }
    if now >= turn_start + turn_cap {
        return Some((
            AbortKind::Timeout,
            format!(
                "Pure Python compute turn time limit exceeded ({}ms)",
                turn_cap.as_millis()
            ),
        ));
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn run_vm_loop(
    vm_actor: &PyVmActor,
    code: &str,
    timeout_ms: u64,
    deadline: Instant,
    turn_cap: Duration,
    cancel: &CancelToken,
    esc_guard: &EscGuard,
    storage_ctx: &StorageHostContext<'_>,
    telemetry: &mut Telemetry,
    exec_state: &mut ExecutionState,
    turn_lease: &mut TurnInputLease,
    abort_kind: &mut AbortKind,
    abort_msg: &mut Option<String>,
    images: &mut ImageRegistry,
    views: &mut ViewRegistry,
    input_prefs: &mut SessionInputPrefs,
    uia: &UiaClient,
) -> VmLoopOutcome {
    vm_actor.stdout_buf.reset();
    let my_gen = vm_actor.next_exec_gen();
    let (event_tx, event_rx) = mpsc::channel();
    if vm_actor
        .cmd_tx
        .send(VmCommand::Run {
            code: code.to_string(),
            event_tx,
        })
        .is_err()
    {
        vm_actor.bump_exec_gen();
        return VmLoopOutcome::VmDisconnected(
            "Python VM actor disconnected before starting execution".to_string(),
        );
    }

    let mut turn_start = Instant::now();
    let mut suspensions: usize = 0;

    loop {
        if *abort_kind == AbortKind::None
            && let Some((kind, msg)) = check_abort_condition(
                timeout_ms, deadline, turn_start, turn_cap, cancel, esc_guard,
            )
        {
            *abort_kind = kind;
            *abort_msg = Some(msg.clone());
            vm_actor.send_interrupt(my_gen, msg);
        } else if *abort_kind != AbortKind::None {
            let msg = abort_msg
                .clone()
                .unwrap_or_else(|| "Execution aborted".to_string());
            vm_actor.send_interrupt(my_gen, msg);
        }

        let wait_slice = if *abort_kind != AbortKind::None {
            WATCHDOG_POLL_INTERVAL
        } else {
            let next_limit = deadline.min(turn_start + turn_cap);
            next_limit
                .saturating_duration_since(Instant::now())
                .min(WATCHDOG_POLL_INTERVAL)
        };

        match event_rx.recv_timeout(wait_slice) {
            Ok(ActorEvent::Sleep { dur_ms, reply_tx }) => {
                suspensions += 1;
                if suspensions > MAX_SUSPENSIONS {
                    let msg = format!("Maximum host call suspensions ({MAX_SUSPENSIONS}) exceeded");
                    let _ = reply_tx.send(HostReply::FatalAbort(msg));
                    continue;
                }
                if *abort_kind == AbortKind::None
                    && let Some((kind, msg)) = check_abort_condition(
                        timeout_ms, deadline, turn_start, turn_cap, cancel, esc_guard,
                    )
                {
                    *abort_kind = kind;
                    *abort_msg = Some(msg);
                }
                if *abort_kind != AbortKind::None {
                    let msg = abort_msg
                        .clone()
                        .unwrap_or_else(|| "Execution aborted".to_string());
                    let _ = reply_tx.send(HostReply::FatalAbort(msg));
                    continue;
                }
                if dur_ms >= 1000.0 {
                    turn_lease.release_focus_before_long_wait(&mut exec_state.cleanup_errors);
                }
                if let Err(hold_err) =
                    turn_lease.check_mouse_hold_timeout(&mut exec_state.cleanup_errors)
                {
                    *abort_kind = AbortKind::Timeout;
                    *abort_msg = Some(hold_err.message.clone());
                    let _ = reply_tx.send(HostReply::FatalAbort(hold_err.message));
                    continue;
                }
                let sleep_res = sleep_bounded_checking_esc(
                    Duration::from_secs_f64(dur_ms / 1000.0),
                    deadline,
                    timeout_ms,
                    cancel,
                    esc_guard.esc_seq_at_start,
                );
                match sleep_res {
                    Ok(()) => {
                        turn_start = Instant::now();
                        let _ = reply_tx.send(HostReply::Return(Value::Null));
                    }
                    Err(app_err) => {
                        if app_err.code == "timeout" {
                            *abort_kind = AbortKind::Timeout;
                            *abort_msg = Some(app_err.message.clone());
                            let _ = reply_tx.send(HostReply::FatalAbort(app_err.message));
                        } else if app_err.code == "cancelled" {
                            *abort_kind = AbortKind::Cancelled;
                            *abort_msg = Some(app_err.message.clone());
                            let _ = reply_tx.send(HostReply::FatalAbort(app_err.message));
                        } else if app_err.code == "emergency_stop" {
                            let msg =
                                "User pressed Esc and terminated this computer_use execution."
                                    .to_string();
                            *abort_kind = AbortKind::EmergencyStop;
                            *abort_msg = Some(msg.clone());
                            let _ = reply_tx.send(HostReply::FatalAbort(msg));
                        } else {
                            turn_start = Instant::now();
                            let _ = reply_tx.send(HostReply::RecoverableError(app_err.to_string()));
                        }
                    }
                }
            }
            Ok(ActorEvent::HostCall {
                func,
                args,
                reply_tx,
            }) => {
                suspensions += 1;
                if suspensions > MAX_SUSPENSIONS {
                    let msg = format!("Maximum host call suspensions ({MAX_SUSPENSIONS}) exceeded");
                    let _ = reply_tx.send(HostReply::FatalAbort(msg));
                    continue;
                }

                if *abort_kind == AbortKind::None
                    && let Some((kind, msg)) = check_abort_condition(
                        timeout_ms, deadline, turn_start, turn_cap, cancel, esc_guard,
                    )
                {
                    *abort_kind = kind;
                    *abort_msg = Some(msg);
                }

                if *abort_kind != AbortKind::None {
                    let msg = abort_msg
                        .clone()
                        .unwrap_or_else(|| "Execution aborted".to_string());
                    let _ = reply_tx.send(HostReply::FatalAbort(msg));
                    continue;
                }

                let call_res = dispatch_host_call(
                    func,
                    &args,
                    deadline,
                    timeout_ms,
                    cancel,
                    esc_guard,
                    storage_ctx,
                    telemetry,
                    exec_state,
                    turn_lease,
                    &vm_actor.stdout_buf,
                    images,
                    views,
                    input_prefs,
                    uia,
                );

                // Re-check Esc / cancel / deadline BEFORE returning control to Python.
                if cancel.is_esc_cancelled() || esc_guard.esc_fired_this_exec() {
                    let msg =
                        "User pressed Esc and terminated this computer_use execution.".to_string();
                    *abort_kind = AbortKind::EmergencyStop;
                    *abort_msg = Some(msg.clone());
                    let _ = reply_tx.send(HostReply::FatalAbort(msg));
                    continue;
                }
                if cancel.is_client_cancelled() {
                    let msg = "Execution cancelled by client".to_string();
                    *abort_kind = AbortKind::Cancelled;
                    *abort_msg = Some(msg.clone());
                    let _ = reply_tx.send(HostReply::FatalAbort(msg));
                    continue;
                }
                if Instant::now() >= deadline {
                    let msg = format!("Execution timed out after {timeout_ms}ms");
                    *abort_kind = AbortKind::Timeout;
                    *abort_msg = Some(msg.clone());
                    let _ = reply_tx.send(HostReply::FatalAbort(msg));
                    continue;
                }

                match call_res {
                    Ok(ret_val) => {
                        turn_start = Instant::now();
                        let _ = reply_tx.send(HostReply::Return(ret_val));
                    }
                    Err(app_err) => {
                        if app_err.code == "timeout" {
                            *abort_kind = AbortKind::Timeout;
                            *abort_msg = Some(app_err.message.clone());
                            let _ = reply_tx.send(HostReply::FatalAbort(app_err.message));
                        } else if app_err.code == "cancelled" {
                            *abort_kind = AbortKind::Cancelled;
                            *abort_msg = Some(app_err.message.clone());
                            let _ = reply_tx.send(HostReply::FatalAbort(app_err.message));
                        } else if app_err.code == "emergency_stop" {
                            let full = app_err.to_string();
                            *abort_kind = AbortKind::EmergencyStop;
                            *abort_msg = Some(full.clone());
                            let _ = reply_tx.send(HostReply::FatalAbort(full));
                        } else {
                            turn_start = Instant::now();
                            let _ = reply_tx.send(HostReply::RecoverableError(app_err.to_string()));
                        }
                    }
                }
            }
            Ok(ActorEvent::Done(done_res)) => {
                vm_actor.bump_exec_gen();
                match done_res {
                    Ok(val) => {
                        if *abort_kind != AbortKind::None {
                            let msg = abort_msg
                                .clone()
                                .unwrap_or_else(|| "Execution aborted".to_string());
                            return VmLoopOutcome::Err(ExecError {
                                kind: "RuntimeError".to_string(),
                                message: msg,
                                hint: None,
                                traceback: None,
                            });
                        }
                        if cancel.is_esc_cancelled() || esc_guard.esc_fired_this_exec() {
                            let msg =
                                "User pressed Esc and terminated this computer_use execution."
                                    .to_string();
                            *abort_kind = AbortKind::EmergencyStop;
                            *abort_msg = Some(msg.clone());
                            return VmLoopOutcome::Err(ExecError {
                                kind: "user_aborted".to_string(),
                                message: msg,
                                hint: None,
                                traceback: None,
                            });
                        }
                        if cancel.is_client_cancelled() {
                            let msg = "Execution cancelled by client".to_string();
                            *abort_kind = AbortKind::Cancelled;
                            *abort_msg = Some(msg.clone());
                            return VmLoopOutcome::Err(ExecError {
                                kind: "cancelled".to_string(),
                                message: msg,
                                hint: None,
                                traceback: None,
                            });
                        }
                        if Instant::now() >= deadline {
                            let msg = format!("Execution timed out after {timeout_ms}ms");
                            *abort_kind = AbortKind::Timeout;
                            *abort_msg = Some(msg.clone());
                            return VmLoopOutcome::Err(ExecError {
                                kind: "timeout".to_string(),
                                message: msg,
                                hint: None,
                                traceback: None,
                            });
                        }
                        return VmLoopOutcome::Ok(val);
                    }
                    Err(err) => return VmLoopOutcome::Err(err),
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                vm_actor.bump_exec_gen();
                return VmLoopOutcome::VmDisconnected(
                    "Python VM actor panicked or exited unexpectedly".to_string(),
                );
            }
        }
    }
}

fn contextual_error_hint(err: &ExecError, exec_state: &ExecutionState) -> Option<String> {
    let msg = err.message.as_str();
    let has_possible_effects = exec_state.effects == "possible";

    if err.kind == "user_aborted"
        || err.kind == "emergency_stop"
        || msg.contains("[emergency_stop]")
    {
        let text = if has_possible_effects {
            "The user pressed Esc to stop computer_use; earlier actions in this call may have already taken effect. Stop immediately, do NOT retry, report what ran, and wait for the user's next instruction."
        } else {
            "The user pressed Esc to stop computer_use before any desktop action ran. Stop immediately, do NOT retry, and wait for the user's next instruction."
        };
        return Some(text.to_string());
    }
    if msg.contains("[untrusted_background_source]") {
        return Some(
            "This preview came from screen capture (trusted_for_background=False) and cannot drive background actions. Re-capture with method='print_window' or 'window_bitblt', or explicitly pass mode='foreground'."
                .to_string(),
        );
    }
    if msg.contains("[view_stale]") {
        return Some(
            "Window identity, size, DPI, or client offset changed since capture. Run win_capture and img_for_ai again before clicking, dragging, or scrolling."
                .to_string(),
        );
    }
    if msg.contains("[out_of_bounds]") {
        return Some(
            "Coordinates fell outside the preview dimensions or live window bounds. Check preview['width']/preview['height'], re-capture if the window moved/resized, or pass scope='screen' to intentionally move/drag/click outside the window."
                .to_string(),
        );
    }
    if msg.contains("[capture_occluded]") || msg.contains("[window_occluded]") {
        return Some(
            "Another window or floating dialog covers the target point. Use mode='background' (Tier 2), interact with or close the blocker_hwnd (e.g. win_press(blocker_hwnd, 'esc')), or call win_focus on the target."
                .to_string(),
        );
    }
    if msg.contains("[modal_blocking]") {
        return Some(
            "Target window is blocked by an active modal dialog (see blocker_hwnd). Inspect and interact with the modal dialog first, or dismiss it with win_press(blocker_hwnd, 'esc')."
                .to_string(),
        );
    }
    if msg.contains("[foreground_lock_failed]") {
        return Some(
            "Windows foreground lock prevented activating the target window. Retry with mode='background' / UIA, or inspect whether an elevated window currently holds foreground."
                .to_string(),
        );
    }
    if msg.contains("[foreground_lost]") {
        return Some(
            "Foreground focus moved to another application during the turn (likely the user switched windows). Do not fight the user; pause or confirm before retrying foreground actions."
                .to_string(),
        );
    }
    if msg.contains("[desktop_input_busy]") {
        return Some(
            "Another win-computer-use instance currently holds foreground desktop input. Wait briefly and retry, or use background mode='background' / UIA on your own target window."
                .to_string(),
        );
    }
    if msg.contains("[background_modifiers_unsupported]") {
        return Some(
            "Modifier clicks/mouse actions require synchronous keyboard state in target apps. Pass mode='auto' (default) or mode='foreground' instead of mode='background'."
                .to_string(),
        );
    }
    if msg.contains("[uia_write_unknown]") {
        return Some(
            "A previous UIA write timed out and may still be finishing. Inspect current window state and wait briefly before attempting another semantic write."
                .to_string(),
        );
    }
    if msg.contains("[file_exists]") {
        return Some(
            "Target file already exists. Pass overwrite=True to replace it, or choose a new filename."
                .to_string(),
        );
    }
    if msg.contains("[path_outside_allowed_roots]") {
        return Some(
            "This server instance restricts explicit export paths via configured export_dirs. Omit path to use automatic session temp paths, or write inside an allowed export directory."
                .to_string(),
        );
    }
    if msg.contains("[path_traversal]") || msg.contains("[reparse_point_blocked]") {
        return Some(
            "Pass a direct path without '..' segments or symlinks/junctions, or omit path to use automatic session temp paths."
                .to_string(),
        );
    }
    if err.kind == "ModuleNotFoundError" && (msg.contains("'os'") || msg.contains("'pathlib'")) {
        return Some(
            "Filesystem stdlib modules are unavailable; join paths as plain strings (e.g. f\"{sys_paths()['desktop']}\\\\file.png\")."
                .to_string(),
        );
    }
    if err.kind == "timeout" && has_possible_effects {
        return Some(
            "Execution timed out after a side-effecting action may have started. Inspect current window state before retrying instead of blindly repeating the script."
                .to_string(),
        );
    }
    None
}

pub fn format_hwnd_hex(hwnd: isize) -> String {
    format_hwnd(hwnd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::bridge::STDOUT_TRUNCATED_SUFFIX;
    use crate::vision::image::NewImageParams;
    use serde_json::json;

    fn exec_code(session: &mut SandboxSession, code: &str) -> ExecOutput {
        session
            .exec(ExecArgs {
                code: code.to_string(),
                timeout_ms: 5_000,
                return_image: false,
                reset_session: false,
            })
            .unwrap()
    }

    #[test]
    fn rustpython_repl_persists_globals_and_captures_stdout() {
        let _lock = crate::platform::overlay::acquire_global_state_test_lock();
        let mut session = SandboxSession::new().unwrap();

        let out1 = exec_code(
            &mut session,
            "counter = 10\ndef add_to_counter(x):\n    return counter + x\nprint('init done')",
        );
        assert!(out1.ok, "err: {:?}", out1.error);
        assert_eq!(out1.stdout.trim(), "init done");
        assert_eq!(session.exec_count(), 1);

        let out2 = exec_code(&mut session, "counter += 5\nadd_to_counter(7)");
        assert!(out2.ok, "err: {:?}", out2.error);
        assert_eq!(out2.result, Some(json!(22)));
        assert_eq!(session.exec_count(), 2);
    }

    #[test]
    fn full_python_syntax_generators_and_pure_stdlib_work() {
        let _lock = crate::platform::overlay::acquire_global_state_test_lock();
        let mut session = SandboxSession::new().unwrap();

        let out = exec_code(
            &mut session,
            r#"
import json, re, math, collections, itertools, functools, datetime, heapq, bisect, string, textwrap, copy, base64, hashlib, csv, decimal, fractions, difflib, enum, typing, operator, struct, array, cmath

items = [{"name": "alpha", "v": 1}, {"name": "beta", "v": 2}]
found = next((x for x in items if x["name"] == "beta"), None)
parsed = json.loads(json.dumps(found))
m = re.search(r"be(\w+)", parsed["name"]).group(1)
c = collections.Counter(["a", "b", "a"])

class Box:
    def __init__(self, x):
        self.x = x
    def doubled(self):
        return self.x * 2

def classify(n):
    match n:
        case 0:
            return "zero"
        case v if v > 0:
            return f"pos:{v}"
        case _:
            return "neg"

{
    "found": parsed["v"],
    "regex": m,
    "count_a": c["a"],
    "sqrt": int(math.sqrt(81)),
    "b64": base64.b64encode(b"ok").decode("ascii"),
    "sha": hashlib.sha256(b"hi").hexdigest()[:8],
    "box": Box(21).doubled(),
    "match": classify(7),
}
"#,
        );
        assert!(out.ok, "err: {:?}", out.error);
        let res = out.result.unwrap();
        assert_eq!(res["found"], json!(2));
        assert_eq!(res["regex"], json!("ta"));
        assert_eq!(res["count_a"], json!(2));
        assert_eq!(res["sqrt"], json!(9));
        assert_eq!(res["b64"], json!("b2s="));
        assert_eq!(res["box"], json!(42));
        assert_eq!(res["match"], json!("pos:7"));
    }

    #[test]
    fn error_recovery_preserves_session_globals() {
        let _lock = crate::platform::overlay::acquire_global_state_test_lock();
        let mut session = SandboxSession::new().unwrap();

        let out1 = exec_code(&mut session, "keep_me = 'survived'");
        assert!(out1.ok);

        // Runtime error (ZeroDivisionError)
        let out_err = exec_code(&mut session, "x = 1 / 0");
        assert!(!out_err.ok);
        let err = out_err.error.unwrap();
        assert_eq!(err.kind, "ZeroDivisionError");

        // Syntax error
        let out_syn = exec_code(&mut session, "def broken(:");
        assert!(!out_syn.ok);
        assert_eq!(out_syn.error.unwrap().kind, "SyntaxError");

        // Globals survive both runtime and syntax errors
        let out_check = exec_code(&mut session, "keep_me");
        assert!(out_check.ok, "err: {:?}", out_check.error);
        assert_eq!(out_check.result, Some(json!("survived")));
    }

    #[test]
    fn reset_session_clears_python_globals_and_image_handles() {
        let _lock = crate::platform::overlay::acquire_global_state_test_lock();
        let mut session = SandboxSession::new().unwrap();
        session
            .images_mut()
            .insert(NewImageParams {
                width: 4,
                height: 4,
                rgba: vec![128; 4 * 4 * 4],
                hwnd: 0x100,
                origin_screen_x: 0,
                origin_screen_y: 0,
                window_offset_x: 0,
                window_offset_y: 0,
                dpi: 96,
                client_only: false,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(session.images().len(), 1);

        let out1 = exec_code(&mut session, "persisted_val = 99");
        assert!(out1.ok);

        let out_reset = session
            .exec(ExecArgs {
                code: "persisted_val".to_string(),
                timeout_ms: 5_000,
                return_image: false,
                reset_session: true,
            })
            .unwrap();
        assert!(!out_reset.ok);
        assert_eq!(out_reset.error.unwrap().kind, "NameError");
        assert_eq!(session.images().len(), 0);
        assert_eq!(session.exec_count(), 1);
    }

    #[test]
    fn timeout_ms_aborts_infinite_loop_and_preserves_session() {
        let _lock = crate::platform::overlay::acquire_global_state_test_lock();
        let mut session = SandboxSession::new().unwrap();
        let out1 = exec_code(&mut session, "before_timeout = 123");
        assert!(out1.ok);

        let out_to = session
            .exec(ExecArgs {
                code: "while True:\n    pass".to_string(),
                timeout_ms: 150,
                return_image: false,
                reset_session: false,
            })
            .unwrap();
        assert!(!out_to.ok);
        assert_eq!(out_to.error.as_ref().unwrap().kind, "timeout");

        let out_after = exec_code(&mut session, "before_timeout");
        assert!(out_after.ok, "err: {:?}", out_after.error);
        assert_eq!(out_after.result, Some(json!(123)));
    }

    #[test]
    fn python_calls_img_size_diff_crop_for_ai_and_view_to_physical() {
        let _lock = crate::platform::overlay::acquire_global_state_test_lock();
        let mut session = SandboxSession::new().unwrap();

        let mut rgba_a = vec![40u8; 20 * 10 * 4];
        for px in rgba_a.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        let mut rgba_b = rgba_a.clone();
        for y in 4..6 {
            for x in 10..12 {
                let idx = (y * 20 + x) * 4;
                rgba_b[idx] = 240;
            }
        }

        let s_a = session
            .images_mut()
            .insert(NewImageParams {
                width: 20,
                height: 10,
                rgba: rgba_a,
                hwnd: 0x1234,
                origin_screen_x: 100,
                origin_screen_y: 200,
                window_offset_x: 10,
                window_offset_y: 20,
                dpi: 96,
                client_only: false,
                ..Default::default()
            })
            .unwrap();
        let s_b = session
            .images_mut()
            .insert(NewImageParams {
                width: 20,
                height: 10,
                rgba: rgba_b,
                hwnd: 0x1234,
                origin_screen_x: 100,
                origin_screen_y: 200,
                window_offset_x: 10,
                window_offset_y: 20,
                dpi: 96,
                client_only: false,
                ..Default::default()
            })
            .unwrap();

        let script = format!(
            r#"
px = img_pixel("{img_b}", 10.2, 4.4)
diff = img_diff("{img_a}", "{img_b}", threshold=12)
saved = img_save("{img_b}", region=[4, 2, 12, 6])
preview = img_for_ai("{img_b}", region=[4, 2, 12, 6], max_dim=6, summary="test view")
{{
    "px": px,
    "changed_pixels": diff["changed_pixels"],
    "diff_bbox": diff["bbox"],
    "saved_w": saved["width"],
    "saved_h": saved["height"],
    "preview_w": preview["width"],
    "preview_h": preview["height"],
}}
"#,
            img_a = s_a.img_id,
            img_b = s_b.img_id
        );

        let out = session
            .exec(ExecArgs {
                code: script,
                timeout_ms: 5_000,
                return_image: true,
                reset_session: false,
            })
            .unwrap();

        assert!(out.ok, "python script failed: {:?}", out.error);
        let res = out.result.unwrap();
        assert_eq!(res["px"], json!([240, 40, 40, 255]));
        assert_eq!(res["changed_pixels"], json!(4));
        assert_eq!(res["diff_bbox"], json!([10, 4, 2, 2]));
        assert_eq!(res["saved_w"], json!(12));
        assert_eq!(res["saved_h"], json!(6));
        assert_eq!(res["preview_w"], json!(6));
        assert_eq!(res["preview_h"], json!(3));

        assert_eq!(out.images.len(), 1);
        assert!(out.images[0].base64_png.is_some());
        let _ = std::fs::remove_file(&out.images[0].path);
    }

    #[test]
    fn ambient_fs_and_env_access_remain_blocked_in_sandbox() {
        let _lock = crate::platform::overlay::acquire_global_state_test_lock();
        let mut session = SandboxSession::new().unwrap();
        for snippet in [
            "import os\nos.getenv('PATH')",
            "open('C:\\\\Windows\\\\win.ini', 'r')",
            "import _io\n_io.open('C:\\\\Windows\\\\win.ini', 'r')",
            "import socket\nsocket.socket()",
            "import subprocess",
            "import ctypes",
            "import pathlib",
        ] {
            let out = exec_code(&mut session, snippet);
            assert!(
                !out.ok,
                "Expected snippet to be blocked in sandbox: {snippet}"
            );
            let err = out.error.unwrap();
            assert!(
                matches!(
                    err.kind.as_str(),
                    "ModuleNotFoundError" | "ImportError" | "PermissionError" | "RuntimeError"
                ),
                "unexpected error for `{snippet}`: {err:?}"
            );
        }
    }

    #[test]
    fn sleep_and_time_sleep_respect_timeout_and_hwnd_parsing_and_vision() {
        let _lock = crate::platform::overlay::acquire_global_state_test_lock();
        let mut session = SandboxSession::new().unwrap();

        // Short time.sleep(0.015) succeeds cleanly
        let ok_sleep = exec_code(&mut session, "import time\ntime.sleep(0.015)\n'slept'");
        assert!(ok_sleep.ok, "err: {:?}", ok_sleep.error);
        assert_eq!(ok_sleep.result, Some(json!("slept")));

        // Long time.sleep(5) aborts cleanly at timeout_ms=150
        let timed_out = session
            .exec(ExecArgs {
                code: "import time\ntime.sleep(5.0)".to_string(),
                timeout_ms: 150,
                return_image: false,
                reset_session: false,
            })
            .unwrap();
        assert!(!timed_out.ok);
        assert_eq!(timed_out.error.unwrap().kind, "timeout");

        // Hex & decimal string hwnd parsing in win_info (for non-existent hwnd -> window_closed error)
        let info_out = exec_code(
            &mut session,
            r#"
errs = []
for h in ('0x0', '0', 0):
    try:
        win_info(h)
    except Exception as e:
        errs.append('window_closed' in str(e))
errs
"#,
        );
        assert!(info_out.ok, "err: {:?}", info_out.error);
        assert_eq!(info_out.result, Some(json!([true, true, true])));

        // img_find_color via Python + view_hwnd_mismatch check
        let mut rgba = vec![30u8; 20 * 20 * 4];
        for y in 4..16 {
            for x in 4..16 {
                let idx = (y * 20 + x) * 4;
                rgba[idx] = 120;
                rgba[idx + 1] = 120;
                rgba[idx + 2] = 120;
                rgba[idx + 3] = 255;
            }
        }
        for y in 8..11 {
            for x in 8..11 {
                let idx = (y * 20 + x) * 4;
                rgba[idx] = 245;
                rgba[idx + 1] = 20;
                rgba[idx + 2] = 20;
                rgba[idx + 3] = 255;
            }
        }
        for px in rgba.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        let s = session
            .images_mut()
            .insert(NewImageParams {
                width: 20,
                height: 20,
                rgba,
                hwnd: 0x1111,
                origin_screen_x: 0,
                origin_screen_y: 0,
                window_offset_x: 0,
                window_offset_y: 0,
                dpi: 96,
                client_only: false,
                ..Default::default()
            })
            .unwrap();

        let vis_script = format!(
            r#"
c = img_find_color("{img_id}", [245, 20, 20], tolerance=10, min_pixels=4)
p = img_for_ai("{img_id}", max_dim=20)
err_msg = None
try:
    win_click("0x2222", 5.0, 5.0, view=p["view_id"])
except Exception as e:
    err_msg = str(e)
{{"color_count": c["count"], "err": err_msg}}
"#,
            img_id = s.img_id
        );
        let vis_out = exec_code(&mut session, &vis_script);
        assert!(vis_out.ok, "err: {:?}", vis_out.error);
        let v = vis_out.result.unwrap();
        assert_eq!(v["color_count"], json!(9));
        assert!(v["err"].as_str().unwrap().contains("view_hwnd_mismatch"));
        for img in &vis_out.images {
            let _ = std::fs::remove_file(&img.path);
        }
    }

    #[test]
    fn stdout_is_capped_and_large_unsigned_64bit_hwnd_literals_accepted() {
        let _lock = crate::platform::overlay::acquire_global_state_test_lock();
        let mut session = SandboxSession::new().unwrap();

        // Runaway print loop caps cleanly at MAX_STDOUT_BYTES with suffix
        let out_print = exec_code(
            &mut session,
            "chunk = 'A' * 1024\nfor _ in range(400):\n    print(chunk)\n'done'",
        );
        assert!(out_print.ok, "err: {:?}", out_print.error);
        assert_eq!(out_print.result, Some(json!("done")));
        assert!(out_print.stdout.ends_with(STDOUT_TRUNCATED_SUFFIX));
        assert!(out_print.stdout.len() <= MAX_STDOUT_BYTES + STDOUT_TRUNCATED_SUFFIX.len());

        // Large unsigned 64-bit int literal (> i64::MAX, represented as BigInt)
        let out_hwnd = exec_code(
            &mut session,
            "matched = False\ntry:\n    win_info(0x8000000000001234)\nexcept Exception as e:\n    matched = 'window_closed' in str(e)\nmatched",
        );
        assert!(out_hwnd.ok, "err: {:?}", out_hwnd.error);
        assert_eq!(out_hwnd.result, Some(json!(true)));
    }
}
