use crate::config::{
    MAX_ORPHANED_UIA_READ_WORKERS, MAX_ORPHANED_WORKERS_PER_KIND, UIA_DEFAULT_SOFT_TIMEOUT_MS,
    UIA_TRANSACTION_TIMEOUT_MS, WORKER_OP_TIMEOUT_MS,
};
use crate::error::{AppError, AppResult};
use crate::platform::desktop::try_switch_thread_desktop_to_default;
use crate::platform::input::is_emergency_stopped;
use crate::platform::window::{
    hwnd_from_isize, isize_from_hwnd, matches_ci_substring, win_guard, win_info,
};
use crate::types::{ActionResult, CancelToken, Rect, UiaElement, format_hwnd};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::RECT;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize, SAFEARRAY,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, ExpandCollapseState, ExpandCollapseState_Collapsed,
    ExpandCollapseState_Expanded, ExpandCollapseState_LeafNode,
    ExpandCollapseState_PartiallyExpanded, IUIAutomation, IUIAutomation2,
    IUIAutomationCacheRequest, IUIAutomationElement, IUIAutomationExpandCollapsePattern,
    IUIAutomationInvokePattern, IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern,
    IUIAutomationTreeWalker, IUIAutomationValuePattern, ToggleState, ToggleState_Indeterminate,
    ToggleState_Off, ToggleState_On, UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId,
    UIA_ButtonControlTypeId, UIA_CONTROLTYPE_ID, UIA_CheckBoxControlTypeId,
    UIA_ClassNamePropertyId, UIA_ComboBoxControlTypeId, UIA_ControlTypePropertyId,
    UIA_CustomControlTypeId, UIA_DataGridControlTypeId, UIA_DataItemControlTypeId,
    UIA_DocumentControlTypeId, UIA_EditControlTypeId,
    UIA_ExpandCollapseExpandCollapseStatePropertyId, UIA_ExpandCollapsePatternId,
    UIA_GroupControlTypeId, UIA_HeaderControlTypeId, UIA_HeaderItemControlTypeId,
    UIA_HyperlinkControlTypeId, UIA_ImageControlTypeId, UIA_InvokePatternId,
    UIA_IsEnabledPropertyId, UIA_ListControlTypeId, UIA_ListItemControlTypeId,
    UIA_MenuBarControlTypeId, UIA_MenuControlTypeId, UIA_MenuItemControlTypeId, UIA_NamePropertyId,
    UIA_NativeWindowHandlePropertyId, UIA_PaneControlTypeId, UIA_RadioButtonControlTypeId,
    UIA_RuntimeIdPropertyId, UIA_ScrollBarControlTypeId, UIA_ScrollPatternId,
    UIA_SelectionItemIsSelectedPropertyId, UIA_SelectionItemPatternId, UIA_SliderControlTypeId,
    UIA_SpinnerControlTypeId, UIA_SplitButtonControlTypeId, UIA_StatusBarControlTypeId,
    UIA_TabControlTypeId, UIA_TabItemControlTypeId, UIA_TableControlTypeId, UIA_TextControlTypeId,
    UIA_TitleBarControlTypeId, UIA_TogglePatternId, UIA_ToggleToggleStatePropertyId,
    UIA_ToolBarControlTypeId, UIA_TreeControlTypeId, UIA_TreeItemControlTypeId, UIA_ValuePatternId,
    UIA_ValueValuePropertyId, UIA_WindowControlTypeId,
};
use windows::core::{BSTR, HRESULT, Interface};

const WAIT_SLICE: Duration = Duration::from_millis(25);
const UIA_STREAM_BATCH_SIZE: usize = 16;
const MAX_REPEATED_LIST_ITEMS_PER_PARENT: usize = 20;
const MAX_REPEATED_LIST_ITEMS_INTERACTIVE: usize = 8;

#[derive(Debug, Clone)]
pub struct UiaTreeOutcome {
    pub elements: Vec<UiaElement>,
    pub truncated: bool,
    pub timed_out: bool,
}

enum UiaTreeStreamMsg {
    Batch(Vec<UiaElement>),
    Done { truncated: bool, timed_out: bool },
    Err(AppError),
}

#[link(name = "oleaut32")]
unsafe extern "system" {
    fn SafeArrayDestroy(psa: *mut SAFEARRAY) -> HRESULT;
}

struct WriteInFlightGuard(Arc<AtomicBool>);

impl Drop for WriteInFlightGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct OrphanSlotGuard {
    active_orphaned: Arc<AtomicUsize>,
    orphaned: Arc<AtomicBool>,
}

impl Drop for OrphanSlotGuard {
    fn drop(&mut self) {
        if self.orphaned.load(Ordering::Acquire) {
            self.active_orphaned.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

enum UiaCommand {
    Tree {
        gen_id: u64,
        hwnd: isize,
        max_depth: u32,
        max_nodes: usize,
        filter: Option<String>,
        interactive_only: bool,
        control_types: Option<Vec<String>>,
        soft_budget: Duration,
        stream_tx: mpsc::Sender<(u64, UiaTreeStreamMsg)>,
    },
    Invoke {
        gen_id: u64,
        hwnd: isize,
        ref_id: Option<String>,
        name: Option<String>,
        automation_id: Option<String>,
        control_type: Option<String>,
        expected_title: Option<String>,
        write_guard: WriteInFlightGuard,
        reply: mpsc::Sender<(u64, AppResult<ActionResult>)>,
    },
    SetValue {
        gen_id: u64,
        hwnd: isize,
        text: String,
        ref_id: Option<String>,
        name: Option<String>,
        automation_id: Option<String>,
        control_type: Option<String>,
        expected_title: Option<String>,
        write_guard: WriteInFlightGuard,
        reply: mpsc::Sender<(u64, AppResult<ActionResult>)>,
    },
    #[cfg(test)]
    TestDelay {
        gen_id: u64,
        sleep_dur: Duration,
        write_guard: Option<WriteInFlightGuard>,
        reply: mpsc::Sender<(u64, AppResult<()>)>,
    },
}

struct WorkerHandle {
    tx: mpsc::Sender<UiaCommand>,
    orphaned: Arc<AtomicBool>,
}

struct UiaWorkerInner {
    worker: Mutex<Option<WorkerHandle>>,
    active_orphaned: Arc<AtomicUsize>,
    write_in_flight: Arc<AtomicBool>,
    next_gen: AtomicU64,
    op_timeout: Duration,
}

impl Drop for UiaWorkerInner {
    fn drop(&mut self) {
        // Detach without calling `handle.join()` so dropping a client with a hung COM STA
        // thread never deadlocks the caller. Closing `tx` lets healthy workers exit cleanly.
        if let Ok(mut guard) = self.worker.lock() {
            let _ = guard.take();
        }
    }
}

fn spawn_uia_sta_worker(active_orphaned: Arc<AtomicUsize>) -> AppResult<WorkerHandle> {
    let (tx, rx) = mpsc::channel::<UiaCommand>();
    let (init_tx, init_rx) = mpsc::channel::<AppResult<()>>();
    let orphaned = Arc::new(AtomicBool::new(false));
    let orphaned_for_thread = Arc::clone(&orphaned);
    let active_for_thread = Arc::clone(&active_orphaned);

    std::thread::Builder::new()
        .name("wcu-uia-sta".to_string())
        .spawn(move || {
            let _orphan_guard = OrphanSlotGuard {
                active_orphaned: active_for_thread,
                orphaned: orphaned_for_thread,
            };
            // Switch to WinSta0\Default before COM STA initialization so the thread owns no
            // windows/hooks beforehand and UIA elements on Default desktop resolve cleanly.
            let _ = try_switch_thread_desktop_to_default();
            unsafe {
                let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                if hr.is_err() {
                    let _ = init_tx.send(Err(AppError::win32(format!(
                        "CoInitializeEx(STA) failed: 0x{:08x}",
                        hr.0 as u32
                    ))));
                    return;
                }
            }

            // Scope `IUIAutomation` strictly inside this block so every COM interface
            // pointer is released BEFORE `CoUninitialize()` runs.
            {
                let uia_res: Result<IUIAutomation, windows::core::Error> =
                    unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) };
                let uia = match uia_res {
                    Ok(u) => {
                        // Disable UIA AutoSetFocus so pattern queries/actions do not steal
                        // foreground focus, and cap individual COM provider transaction stalls.
                        if let Ok(uia2) = u.cast::<IUIAutomation2>() {
                            let _ = unsafe { uia2.SetAutoSetFocus(false) };
                            let _ =
                                unsafe { uia2.SetTransactionTimeout(UIA_TRANSACTION_TIMEOUT_MS) };
                        }
                        let _ = init_tx.send(Ok(()));
                        u
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(AppError::win32(format!(
                            "CoCreateInstance(CUIAutomation) failed: {e}"
                        ))));
                        unsafe { CoUninitialize() };
                        return;
                    }
                };

                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        UiaCommand::Tree {
                            gen_id,
                            hwnd,
                            max_depth,
                            max_nodes,
                            filter,
                            interactive_only,
                            control_types,
                            soft_budget,
                            stream_tx,
                        } => {
                            handle_ui_tree_streaming(
                                &uia,
                                gen_id,
                                hwnd,
                                max_depth,
                                max_nodes,
                                filter.as_deref(),
                                interactive_only,
                                control_types.as_deref(),
                                soft_budget,
                                &stream_tx,
                            );
                        }
                        UiaCommand::Invoke {
                            gen_id,
                            hwnd,
                            ref_id,
                            name,
                            automation_id,
                            control_type,
                            expected_title,
                            write_guard,
                            reply,
                        } => {
                            let res = handle_ui_invoke(
                                &uia,
                                hwnd,
                                ref_id.as_deref(),
                                name.as_deref(),
                                automation_id.as_deref(),
                                control_type.as_deref(),
                                expected_title.as_deref(),
                            );
                            drop(write_guard);
                            let _ = reply.send((gen_id, res));
                        }
                        UiaCommand::SetValue {
                            gen_id,
                            hwnd,
                            text,
                            ref_id,
                            name,
                            automation_id,
                            control_type,
                            expected_title,
                            write_guard,
                            reply,
                        } => {
                            let res = handle_ui_set_value(
                                &uia,
                                hwnd,
                                &text,
                                ref_id.as_deref(),
                                name.as_deref(),
                                automation_id.as_deref(),
                                control_type.as_deref(),
                                expected_title.as_deref(),
                            );
                            drop(write_guard);
                            let _ = reply.send((gen_id, res));
                        }
                        #[cfg(test)]
                        UiaCommand::TestDelay {
                            gen_id,
                            sleep_dur,
                            write_guard,
                            reply,
                        } => {
                            std::thread::sleep(sleep_dur);
                            drop(write_guard);
                            let _ = reply.send((gen_id, Ok(())));
                        }
                    }
                }
            }

            unsafe {
                CoUninitialize();
            }
        })
        .map_err(|e| AppError::internal(format!("Failed to spawn UIA STA thread: {e}")))?;

    init_rx
        .recv()
        .map_err(|e| AppError::internal(format!("UIA STA thread exited during init: {e}")))??;

    Ok(WorkerHandle { tx, orphaned })
}

/// Thread-safe handle to the bounded STA COM UIA worker thread.
#[derive(Clone)]
pub struct UiaClient {
    inner: Arc<UiaWorkerInner>,
}

impl UiaClient {
    pub fn new() -> AppResult<Self> {
        Self::with_op_timeout(Duration::from_millis(WORKER_OP_TIMEOUT_MS))
    }

    pub fn with_op_timeout(op_timeout: Duration) -> AppResult<Self> {
        let active_orphaned = Arc::new(AtomicUsize::new(0));
        let worker = spawn_uia_sta_worker(Arc::clone(&active_orphaned))?;
        Ok(Self {
            inner: Arc::new(UiaWorkerInner {
                worker: Mutex::new(Some(worker)),
                active_orphaned,
                write_in_flight: Arc::new(AtomicBool::new(false)),
                next_gen: AtomicU64::new(1),
                op_timeout,
            }),
        })
    }

    pub fn active_orphaned_count(&self) -> usize {
        self.inner.active_orphaned.load(Ordering::Acquire)
    }

    pub fn is_write_in_flight(&self) -> bool {
        self.inner.write_in_flight.load(Ordering::Acquire)
    }

    fn ensure_worker_and_send<F>(&self, is_write: bool, build_cmd: F) -> AppResult<u64>
    where
        F: FnOnce(u64, Option<WriteInFlightGuard>) -> UiaCommand,
    {
        if is_write && self.inner.write_in_flight.load(Ordering::Acquire) {
            return Err(AppError::guardrail(
                "uia_write_unknown",
                "Previous UIA write (ui_invoke/ui_set_value) timed out or was cancelled while in flight; state is unknown until it finishes",
            ));
        }

        let orphan_limit = if is_write {
            MAX_ORPHANED_WORKERS_PER_KIND
        } else {
            MAX_ORPHANED_UIA_READ_WORKERS
        };

        if self.inner.active_orphaned.load(Ordering::Acquire) >= orphan_limit {
            return Err(AppError::guardrail(
                "worker_busy",
                "UIA STA worker is currently busy with an orphaned timed-out operation",
            ));
        }

        let mut guard = self
            .inner
            .worker
            .lock()
            .map_err(|_| AppError::internal("UIA client mutex poisoned"))?;

        if guard.is_none() {
            if self.inner.active_orphaned.load(Ordering::Acquire) >= orphan_limit {
                return Err(AppError::guardrail(
                    "worker_busy",
                    "UIA STA worker is currently busy with an orphaned timed-out operation",
                ));
            }
            *guard = Some(spawn_uia_sta_worker(Arc::clone(
                &self.inner.active_orphaned,
            ))?);
        }

        let gen_id = self.inner.next_gen.fetch_add(1, Ordering::Relaxed);
        let write_guard = if is_write {
            self.inner.write_in_flight.store(true, Ordering::Release);
            Some(WriteInFlightGuard(Arc::clone(&self.inner.write_in_flight)))
        } else {
            None
        };

        let cmd = build_cmd(gen_id, write_guard);
        let send_res = guard.as_ref().unwrap().tx.send(cmd);
        if send_res.is_err() {
            // Worker thread died unexpectedly; respawn once and retry send.
            *guard = Some(spawn_uia_sta_worker(Arc::clone(
                &self.inner.active_orphaned,
            ))?);
            return Err(AppError::internal("UIA worker thread disconnected"));
        }

        Ok(gen_id)
    }

    fn detach_active_worker(&self) {
        if let Ok(mut guard) = self.inner.worker.lock()
            && let Some(handle) = guard.take()
        {
            if !handle.orphaned.swap(true, Ordering::AcqRel) {
                self.inner.active_orphaned.fetch_add(1, Ordering::AcqRel);
            }
            drop(handle);
        }
    }

    fn check_pre_dispatch(
        deadline: Instant,
        cancel: &CancelToken,
        check_emergency_stop: bool,
    ) -> AppResult<()> {
        crate::platform::overlay::poll_esc_if_active();
        if cancel.is_esc_cancelled() || (check_emergency_stop && is_emergency_stopped()) {
            return Err(AppError::emergency_stop());
        }
        if cancel.is_client_cancelled() {
            return Err(AppError::new(
                "cancelled",
                "UIA operation cancelled by client",
            ));
        }
        if Instant::now() >= deadline {
            return Err(AppError::timeout("UIA operation timed out"));
        }
        Ok(())
    }

    fn wait_reply<T>(
        &self,
        expected_gen: u64,
        rx: &mpsc::Receiver<(u64, AppResult<T>)>,
        deadline: Instant,
        cancel: &CancelToken,
        check_emergency_stop: bool,
    ) -> AppResult<T> {
        let effective_deadline = deadline.min(Instant::now() + self.inner.op_timeout);
        loop {
            crate::platform::overlay::poll_esc_if_active();
            if cancel.is_esc_cancelled() || (check_emergency_stop && is_emergency_stopped()) {
                self.detach_active_worker();
                return Err(AppError::emergency_stop());
            }
            if cancel.is_client_cancelled() {
                self.detach_active_worker();
                return Err(AppError::new(
                    "cancelled",
                    "UIA operation cancelled by client",
                ));
            }
            let now = Instant::now();
            if now >= effective_deadline {
                self.detach_active_worker();
                return Err(AppError::timeout("UIA operation timed out"));
            }
            let slice = effective_deadline
                .saturating_duration_since(now)
                .min(WAIT_SLICE);
            match rx.recv_timeout(slice) {
                Ok((gen_id, res)) => {
                    if gen_id == expected_gen {
                        return res;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(AppError::internal("UIA worker thread dropped reply"));
                }
            }
        }
    }

    pub fn ui_tree(
        &self,
        hwnd: isize,
        max_depth: u32,
        max_nodes: usize,
        filter: Option<&str>,
    ) -> AppResult<Vec<UiaElement>> {
        self.ui_tree_with_cancel(
            hwnd,
            max_depth,
            max_nodes,
            filter,
            Instant::now() + self.inner.op_timeout,
            &CancelToken::new(),
        )
    }

    pub fn ui_tree_with_cancel(
        &self,
        hwnd: isize,
        max_depth: u32,
        max_nodes: usize,
        filter: Option<&str>,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> AppResult<Vec<UiaElement>> {
        self.ui_tree_filtered_with_cancel(
            hwnd, max_depth, max_nodes, filter, false, None, deadline, cancel,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn ui_tree_filtered_with_cancel(
        &self,
        hwnd: isize,
        max_depth: u32,
        max_nodes: usize,
        filter: Option<&str>,
        interactive_only: bool,
        control_types: Option<&[String]>,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> AppResult<Vec<UiaElement>> {
        self.ui_tree_streaming_with_timeout(
            hwnd,
            max_depth,
            max_nodes,
            filter,
            interactive_only,
            control_types,
            Some(UIA_DEFAULT_SOFT_TIMEOUT_MS),
            deadline,
            cancel,
        )
        .map(|o| o.elements)
    }

    /// Streams BFS UIA nodes back from the STA worker so even if a single COM provider call stalls,
    /// all already-collected batches are returned cleanly with `truncated=true, timed_out=true`.
    #[allow(clippy::too_many_arguments)]
    pub fn ui_tree_streaming_with_timeout(
        &self,
        hwnd: isize,
        max_depth: u32,
        max_nodes: usize,
        filter: Option<&str>,
        interactive_only: bool,
        control_types: Option<&[String]>,
        timeout_ms: Option<u64>,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> AppResult<UiaTreeOutcome> {
        Self::check_pre_dispatch(deadline, cancel, false)?;
        let requested_ms = timeout_ms
            .unwrap_or(UIA_DEFAULT_SOFT_TIMEOUT_MS)
            .clamp(200, 30_000);
        let inner_soft_ms = requested_ms.saturating_sub(150).max(120);
        let (stream_tx, stream_rx) = mpsc::channel();
        let gen_id = self.ensure_worker_and_send(false, |gen_id, _| UiaCommand::Tree {
            gen_id,
            hwnd,
            max_depth,
            max_nodes,
            filter: filter.map(str::to_string),
            interactive_only,
            control_types: control_types.map(|s| s.to_vec()),
            soft_budget: Duration::from_millis(inner_soft_ms),
            stream_tx,
        })?;
        self.wait_tree_stream(
            gen_id,
            &stream_rx,
            deadline.min(Instant::now() + Duration::from_millis(requested_ms)),
            cancel,
        )
    }

    fn wait_tree_stream(
        &self,
        expected_gen: u64,
        rx: &mpsc::Receiver<(u64, UiaTreeStreamMsg)>,
        effective_deadline: Instant,
        cancel: &CancelToken,
    ) -> AppResult<UiaTreeOutcome> {
        let mut collected = Vec::new();
        loop {
            crate::platform::overlay::poll_esc_if_active();
            if cancel.is_esc_cancelled() {
                self.detach_active_worker();
                return Err(AppError::emergency_stop());
            }
            if cancel.is_client_cancelled() {
                self.detach_active_worker();
                return Err(AppError::new(
                    "cancelled",
                    "UIA operation cancelled by client",
                ));
            }
            let now = Instant::now();
            if now >= effective_deadline {
                self.detach_active_worker();
                while let Ok((g, msg)) = rx.try_recv() {
                    if g == expected_gen
                        && let UiaTreeStreamMsg::Batch(mut batch) = msg
                    {
                        collected.append(&mut batch);
                    }
                }
                if !collected.is_empty() {
                    return Ok(UiaTreeOutcome {
                        elements: collected,
                        truncated: true,
                        timed_out: true,
                    });
                }
                return Err(AppError::timeout("UIA tree traversal timed out"));
            }
            let slice = effective_deadline
                .saturating_duration_since(now)
                .min(WAIT_SLICE);
            match rx.recv_timeout(slice) {
                Ok((gen_id, msg)) => {
                    if gen_id != expected_gen {
                        continue;
                    }
                    match msg {
                        UiaTreeStreamMsg::Batch(mut batch) => collected.append(&mut batch),
                        UiaTreeStreamMsg::Done {
                            truncated,
                            timed_out,
                        } => {
                            return Ok(UiaTreeOutcome {
                                elements: collected,
                                truncated,
                                timed_out,
                            });
                        }
                        UiaTreeStreamMsg::Err(err) => {
                            if !collected.is_empty() {
                                return Ok(UiaTreeOutcome {
                                    elements: collected,
                                    truncated: true,
                                    timed_out: false,
                                });
                            }
                            return Err(err);
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if !collected.is_empty() {
                        return Ok(UiaTreeOutcome {
                            elements: collected,
                            truncated: true,
                            timed_out: false,
                        });
                    }
                    return Err(AppError::internal("UIA worker thread dropped stream"));
                }
            }
        }
    }

    pub fn ui_invoke(
        &self,
        hwnd: isize,
        ref_id: Option<&str>,
        name: Option<&str>,
        automation_id: Option<&str>,
        control_type: Option<&str>,
        expected_title: Option<&str>,
    ) -> AppResult<ActionResult> {
        self.ui_invoke_with_cancel(
            hwnd,
            ref_id,
            name,
            automation_id,
            control_type,
            expected_title,
            Instant::now() + self.inner.op_timeout,
            &CancelToken::new(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn ui_invoke_with_cancel(
        &self,
        hwnd: isize,
        ref_id: Option<&str>,
        name: Option<&str>,
        automation_id: Option<&str>,
        control_type: Option<&str>,
        expected_title: Option<&str>,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> AppResult<ActionResult> {
        Self::check_pre_dispatch(deadline, cancel, true)?;
        let (reply_tx, reply_rx) = mpsc::channel();
        let gen_id = self.ensure_worker_and_send(true, |gen_id, wg| UiaCommand::Invoke {
            gen_id,
            hwnd,
            ref_id: ref_id.map(str::to_string),
            name: name.map(str::to_string),
            automation_id: automation_id.map(str::to_string),
            control_type: control_type.map(str::to_string),
            expected_title: expected_title.map(str::to_string),
            write_guard: wg.expect("write guard required"),
            reply: reply_tx,
        })?;
        self.wait_reply(gen_id, &reply_rx, deadline, cancel, true)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn ui_set_value(
        &self,
        hwnd: isize,
        text: &str,
        ref_id: Option<&str>,
        name: Option<&str>,
        automation_id: Option<&str>,
        control_type: Option<&str>,
        expected_title: Option<&str>,
    ) -> AppResult<ActionResult> {
        self.ui_set_value_with_cancel(
            hwnd,
            text,
            ref_id,
            name,
            automation_id,
            control_type,
            expected_title,
            Instant::now() + self.inner.op_timeout,
            &CancelToken::new(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn ui_set_value_with_cancel(
        &self,
        hwnd: isize,
        text: &str,
        ref_id: Option<&str>,
        name: Option<&str>,
        automation_id: Option<&str>,
        control_type: Option<&str>,
        expected_title: Option<&str>,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> AppResult<ActionResult> {
        Self::check_pre_dispatch(deadline, cancel, true)?;
        let (reply_tx, reply_rx) = mpsc::channel();
        let gen_id = self.ensure_worker_and_send(true, |gen_id, wg| UiaCommand::SetValue {
            gen_id,
            hwnd,
            text: text.to_string(),
            ref_id: ref_id.map(str::to_string),
            name: name.map(str::to_string),
            automation_id: automation_id.map(str::to_string),
            control_type: control_type.map(str::to_string),
            expected_title: expected_title.map(str::to_string),
            write_guard: wg.expect("write guard required"),
            reply: reply_tx,
        })?;
        self.wait_reply(gen_id, &reply_rx, deadline, cancel, true)
    }
}

static DEFAULT_UIA_CLIENT: OnceLock<UiaClient> = OnceLock::new();

pub fn default_uia_client() -> AppResult<&'static UiaClient> {
    if let Some(c) = DEFAULT_UIA_CLIENT.get() {
        return Ok(c);
    }
    let client = UiaClient::new()?;
    let _ = DEFAULT_UIA_CLIENT.set(client);
    Ok(DEFAULT_UIA_CLIENT
        .get()
        .expect("OnceLock initialized immediately before get"))
}

pub fn ui_tree(
    hwnd: isize,
    max_depth: u32,
    max_nodes: usize,
    filter: Option<&str>,
) -> AppResult<Vec<UiaElement>> {
    default_uia_client()?.ui_tree(hwnd, max_depth, max_nodes, filter)
}

pub fn ui_invoke(
    hwnd: isize,
    ref_id: Option<&str>,
    name: Option<&str>,
    automation_id: Option<&str>,
    control_type: Option<&str>,
    expected_title: Option<&str>,
) -> AppResult<ActionResult> {
    default_uia_client()?.ui_invoke(
        hwnd,
        ref_id,
        name,
        automation_id,
        control_type,
        expected_title,
    )
}

pub fn ui_set_value(
    hwnd: isize,
    text: &str,
    ref_id: Option<&str>,
    name: Option<&str>,
    automation_id: Option<&str>,
    control_type: Option<&str>,
    expected_title: Option<&str>,
) -> AppResult<ActionResult> {
    default_uia_client()?.ui_set_value(
        hwnd,
        text,
        ref_id,
        name,
        automation_id,
        control_type,
        expected_title,
    )
}

pub fn control_type_name(id: UIA_CONTROLTYPE_ID) -> &'static str {
    if id == UIA_ButtonControlTypeId {
        "Button"
    } else if id == UIA_EditControlTypeId {
        "Edit"
    } else if id == UIA_TextControlTypeId {
        "Text"
    } else if id == UIA_MenuItemControlTypeId {
        "MenuItem"
    } else if id == UIA_TreeItemControlTypeId {
        "TreeItem"
    } else if id == UIA_ListItemControlTypeId {
        "ListItem"
    } else if id == UIA_CheckBoxControlTypeId {
        "CheckBox"
    } else if id == UIA_RadioButtonControlTypeId {
        "RadioButton"
    } else if id == UIA_ComboBoxControlTypeId {
        "ComboBox"
    } else if id == UIA_TabItemControlTypeId {
        "TabItem"
    } else if id == UIA_WindowControlTypeId {
        "Window"
    } else if id == UIA_PaneControlTypeId {
        "Pane"
    } else if id == UIA_DocumentControlTypeId {
        "Document"
    } else if id == UIA_SliderControlTypeId {
        "Slider"
    } else if id == UIA_SpinnerControlTypeId {
        "Spinner"
    } else if id == UIA_ToolBarControlTypeId {
        "ToolBar"
    } else if id == UIA_MenuControlTypeId {
        "Menu"
    } else if id == UIA_MenuBarControlTypeId {
        "MenuBar"
    } else if id == UIA_TabControlTypeId {
        "Tab"
    } else if id == UIA_TreeControlTypeId {
        "Tree"
    } else if id == UIA_ListControlTypeId {
        "List"
    } else if id == UIA_GroupControlTypeId {
        "Group"
    } else if id == UIA_CustomControlTypeId {
        "Custom"
    } else if id == UIA_SplitButtonControlTypeId {
        "SplitButton"
    } else if id == UIA_HyperlinkControlTypeId {
        "Hyperlink"
    } else if id == UIA_ImageControlTypeId {
        "Image"
    } else if id == UIA_ScrollBarControlTypeId {
        "ScrollBar"
    } else if id == UIA_StatusBarControlTypeId {
        "StatusBar"
    } else if id == UIA_TitleBarControlTypeId {
        "TitleBar"
    } else if id == UIA_HeaderControlTypeId {
        "Header"
    } else if id == UIA_HeaderItemControlTypeId {
        "HeaderItem"
    } else if id == UIA_DataGridControlTypeId {
        "DataGrid"
    } else if id == UIA_DataItemControlTypeId {
        "DataItem"
    } else if id == UIA_TableControlTypeId {
        "Table"
    } else {
        "Unknown"
    }
}

fn format_runtime_id_safearray(psa: *mut SAFEARRAY) -> Option<String> {
    if psa.is_null() {
        return None;
    }
    unsafe {
        let sa = &*psa;
        let mut formatted = None;
        if sa.cDims == 1
            && sa.cbElements == std::mem::size_of::<i32>() as u32
            && !sa.pvData.is_null()
        {
            let count = sa.rgsabound[0].cElements as usize;
            if count > 0 {
                let slice = std::slice::from_raw_parts(sa.pvData as *const i32, count);
                let joined = slice
                    .iter()
                    .map(|n| n.to_string())
                    .collect::<Vec<_>>()
                    .join(".");
                formatted = Some(joined);
            }
        }
        formatted
    }
}

fn read_runtime_id(el: &IUIAutomationElement) -> Option<String> {
    unsafe {
        // Try cached RuntimeId first when provider supports caching UIA_RuntimeIdPropertyId;
        // gracefully fall back to uncached GetRuntimeId() on any unsupported provider.
        if let Ok(var) = el.GetCachedPropertyValue(UIA_RuntimeIdPropertyId) {
            let inner = &var.Anonymous.Anonymous;
            // VT_ARRAY (0x2000) | VT_I4 (3) == 0x2003
            if inner.vt.0 == 0x2003 {
                let psa = inner.Anonymous.parray;
                if let Some(id) = format_runtime_id_safearray(psa) {
                    return Some(id);
                }
            }
        }
        let psa = el.GetRuntimeId().ok()?;
        let formatted = format_runtime_id_safearray(psa);
        if !psa.is_null() {
            let _ = SafeArrayDestroy(psa);
        }
        formatted
    }
}

struct ElementMeta {
    runtime_id: Option<String>,
    tree_path: String,
    ref_id: String,
    name: String,
    control_type: String,
    automation_id: String,
    class_name: String,
    rect: Rect,
    enabled: bool,
    native_hwnd: isize,
}

fn build_cache_request(
    uia: &IUIAutomation,
    include_patterns: bool,
) -> AppResult<IUIAutomationCacheRequest> {
    unsafe {
        let req = uia
            .CreateCacheRequest()
            .map_err(|e| AppError::win32(format!("UIA CreateCacheRequest failed: {e}")))?;
        for prop in [
            UIA_NamePropertyId,
            UIA_ControlTypePropertyId,
            UIA_AutomationIdPropertyId,
            UIA_ClassNamePropertyId,
            UIA_BoundingRectanglePropertyId,
            UIA_IsEnabledPropertyId,
            UIA_NativeWindowHandlePropertyId,
            UIA_RuntimeIdPropertyId,
        ] {
            let _ = req.AddProperty(prop);
        }
        if include_patterns {
            for prop in [
                UIA_ValueValuePropertyId,
                UIA_ToggleToggleStatePropertyId,
                UIA_SelectionItemIsSelectedPropertyId,
                UIA_ExpandCollapseExpandCollapseStatePropertyId,
            ] {
                let _ = req.AddProperty(prop);
            }
            for pat in [
                UIA_InvokePatternId,
                UIA_ValuePatternId,
                UIA_SelectionItemPatternId,
                UIA_TogglePatternId,
                UIA_ExpandCollapsePatternId,
                UIA_ScrollPatternId,
            ] {
                let _ = req.AddPattern(pat);
            }
        }
        Ok(req)
    }
}

fn read_element_meta_cached(
    el: &IUIAutomationElement,
    tree_path: String,
    load_runtime_id: bool,
) -> ElementMeta {
    unsafe {
        let name = el
            .CachedName()
            .or_else(|_| el.CurrentName())
            .map(|b| String::from_utf16_lossy(&b))
            .unwrap_or_default();
        let ct_id = el
            .CachedControlType()
            .or_else(|_| el.CurrentControlType())
            .unwrap_or(UIA_CustomControlTypeId);
        let control_type = control_type_name(ct_id).to_string();
        let automation_id = el
            .CachedAutomationId()
            .or_else(|_| el.CurrentAutomationId())
            .map(|b| String::from_utf16_lossy(&b))
            .unwrap_or_default();
        let class_name = el
            .CachedClassName()
            .or_else(|_| el.CurrentClassName())
            .map(|b| String::from_utf16_lossy(&b))
            .unwrap_or_default();
        let rect = el
            .CachedBoundingRectangle()
            .or_else(|_| el.CurrentBoundingRectangle())
            .map(|r: RECT| Rect {
                x: r.left,
                y: r.top,
                w: (r.right - r.left).max(0) as u32,
                h: (r.bottom - r.top).max(0) as u32,
            })
            .unwrap_or_default();
        let enabled = el
            .CachedIsEnabled()
            .or_else(|_| el.CurrentIsEnabled())
            .map(|b| b.as_bool())
            .unwrap_or(true);
        let native_hwnd = el
            .CachedNativeWindowHandle()
            .or_else(|_| el.CurrentNativeWindowHandle())
            .map(isize_from_hwnd)
            .unwrap_or(0);
        let runtime_id = if load_runtime_id {
            read_runtime_id(el)
        } else {
            None
        };
        let ref_id = runtime_id.clone().unwrap_or_else(|| tree_path.clone());

        ElementMeta {
            runtime_id,
            tree_path,
            ref_id,
            name,
            control_type,
            automation_id,
            class_name,
            rect,
            enabled,
            native_hwnd,
        }
    }
}

struct CachedElementState {
    patterns: Vec<String>,
    value: Option<String>,
    toggle_state: Option<String>,
    selected: Option<bool>,
    expanded: Option<bool>,
}

fn map_toggle_state(state: ToggleState) -> Option<&'static str> {
    if state == ToggleState_On {
        Some("on")
    } else if state == ToggleState_Off {
        Some("off")
    } else if state == ToggleState_Indeterminate {
        Some("indeterminate")
    } else {
        None
    }
}

fn map_expand_collapse_state(state: ExpandCollapseState) -> Option<bool> {
    if state == ExpandCollapseState_Expanded || state == ExpandCollapseState_PartiallyExpanded {
        Some(true)
    } else if state == ExpandCollapseState_Collapsed {
        Some(false)
    } else {
        // LeafNode or unknown states are omitted.
        let _ = ExpandCollapseState_LeafNode;
        None
    }
}

fn probe_cached_patterns_and_state(
    el: &IUIAutomationElement,
    control_type: &str,
) -> CachedElementState {
    let mut patterns = Vec::new();
    let mut value = None;
    let mut toggle_state = None;
    let mut selected = None;
    let mut expanded = None;
    unsafe {
        if el.GetCachedPattern(UIA_InvokePatternId).is_ok() {
            patterns.push("Invoke".to_string());
        }
        if let Ok(unk) = el.GetCachedPattern(UIA_ValuePatternId) {
            patterns.push("Value".to_string());
            if let Ok(vp) = unk.cast::<IUIAutomationValuePattern>()
                && let Ok(v) = vp.CachedValue().or_else(|_| vp.CurrentValue())
            {
                let text = String::from_utf16_lossy(&v);
                let keep_empty = matches!(
                    control_type,
                    "Edit" | "ComboBox" | "Document" | "Spinner" | "Slider"
                );
                if !text.is_empty() || keep_empty {
                    value = Some(text);
                }
            }
        }
        if let Ok(unk) = el.GetCachedPattern(UIA_SelectionItemPatternId) {
            patterns.push("SelectionItem".to_string());
            if let Ok(sp) = unk.cast::<IUIAutomationSelectionItemPattern>()
                && let Ok(is_sel) = sp.CachedIsSelected().or_else(|_| sp.CurrentIsSelected())
            {
                selected = Some(is_sel.as_bool());
            }
        }
        if let Ok(unk) = el.GetCachedPattern(UIA_TogglePatternId) {
            patterns.push("Toggle".to_string());
            if let Ok(tp) = unk.cast::<IUIAutomationTogglePattern>()
                && let Ok(st) = tp.CachedToggleState().or_else(|_| tp.CurrentToggleState())
            {
                toggle_state = map_toggle_state(st).map(str::to_owned);
            }
        }
        if let Ok(unk) = el.GetCachedPattern(UIA_ExpandCollapsePatternId) {
            patterns.push("ExpandCollapse".to_string());
            if let Ok(ep) = unk.cast::<IUIAutomationExpandCollapsePattern>()
                && let Ok(st) = ep
                    .CachedExpandCollapseState()
                    .or_else(|_| ep.CurrentExpandCollapseState())
            {
                expanded = map_expand_collapse_state(st);
            }
        }
        if el.GetCachedPattern(UIA_ScrollPatternId).is_ok() {
            patterns.push("Scroll".to_string());
        }
    }
    CachedElementState {
        patterns,
        value,
        toggle_state,
        selected,
        expanded,
    }
}

fn element_matches_filter(meta: &ElementMeta, filter: Option<&str>) -> bool {
    let Some(f) = filter.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    matches_ci_substring(&meta.name, Some(f))
        || matches_ci_substring(&meta.automation_id, Some(f))
        || matches_ci_substring(&meta.control_type, Some(f))
        || matches_ci_substring(&meta.class_name, Some(f))
}

fn matches_control_types(control_type: &str, control_types: Option<&[String]>) -> bool {
    let Some(types) = control_types.filter(|t| !t.is_empty()) else {
        return true;
    };
    types
        .iter()
        .any(|t| t.trim().eq_ignore_ascii_case(control_type))
}

fn is_list_item_type(ct: &str) -> bool {
    matches!(ct, "ListItem" | "DataItem" | "TreeItem")
}

fn is_interactive_control_type(ct: &str) -> bool {
    matches!(
        ct,
        "Button"
            | "CheckBox"
            | "ComboBox"
            | "Edit"
            | "Hyperlink"
            | "MenuItem"
            | "RadioButton"
            | "Slider"
            | "Spinner"
            | "SplitButton"
            | "TabItem"
            | "ListItem"
            | "TreeItem"
            | "DataItem"
            | "Document"
    )
}

fn is_non_interactive_control_type(ct: &str) -> bool {
    matches!(
        ct,
        "Text"
            | "Image"
            | "ScrollBar"
            | "TitleBar"
            | "StatusBar"
            | "Header"
            | "HeaderItem"
            | "Window"
            | "Group"
            | "Pane"
            | "List"
            | "Tree"
            | "Table"
            | "DataGrid"
            | "Tab"
            | "ToolBar"
            | "MenuBar"
            | "Menu"
            | "Separator"
            | "Thumb"
            | "ToolTip"
            | "ProgressBar"
    )
}

fn should_keep_interactive_node(ct: &str, patterns: &[String], name: &str) -> bool {
    if is_interactive_control_type(ct) {
        return true;
    }
    if is_non_interactive_control_type(ct) {
        return false;
    }
    has_actionable_pattern(patterns) && !name.trim().is_empty()
}

fn has_actionable_pattern(patterns: &[String]) -> bool {
    patterns.iter().any(|p| {
        matches!(
            p.as_str(),
            "Invoke" | "Value" | "Toggle" | "SelectionItem" | "ExpandCollapse"
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn handle_ui_tree_streaming(
    uia: &IUIAutomation,
    gen_id: u64,
    hwnd: isize,
    max_depth: u32,
    max_nodes: usize,
    filter: Option<&str>,
    interactive_only: bool,
    control_types: Option<&[String]>,
    soft_budget: Duration,
    stream_tx: &mpsc::Sender<(u64, UiaTreeStreamMsg)>,
) {
    if let Err(err) = win_info(hwnd) {
        let _ = stream_tx.send((gen_id, UiaTreeStreamMsg::Err(err)));
        return;
    }
    let cache_req = match build_cache_request(uia, true) {
        Ok(r) => r,
        Err(err) => {
            let _ = stream_tx.send((gen_id, UiaTreeStreamMsg::Err(err)));
            return;
        }
    };
    let root = match unsafe { uia.ElementFromHandleBuildCache(hwnd_from_isize(hwnd), &cache_req) } {
        Ok(r) => r,
        Err(e) => {
            let _ = stream_tx.send((
                gen_id,
                UiaTreeStreamMsg::Err(AppError::win32(format!(
                    "UIA ElementFromHandleBuildCache failed: {e}"
                ))),
            ));
            return;
        }
    };
    let walker = match unsafe { uia.ControlViewWalker() } {
        Ok(w) => w,
        Err(e) => {
            let _ = stream_tx.send((
                gen_id,
                UiaTreeStreamMsg::Err(AppError::win32(format!(
                    "UIA ControlViewWalker failed: {e}"
                ))),
            ));
            return;
        }
    };

    let cap = max_nodes.clamp(1, 5000);
    let explicitly_wants_list_items = filter.map(str::trim).is_some_and(|s| !s.is_empty())
        || control_types.is_some_and(|ts| ts.iter().any(|t| is_list_item_type(t.trim())));
    let list_cap = if interactive_only {
        MAX_REPEATED_LIST_ITEMS_INTERACTIVE
    } else {
        MAX_REPEATED_LIST_ITEMS_PER_PARENT
    };

    let deadline = Instant::now() + soft_budget;
    let mut queue: VecDeque<(IUIAutomationElement, u32, String)> = VecDeque::new();
    queue.push_back((root, 0, "/Window[0]".to_string()));

    let mut visited = 0usize;
    let mut emitted = 0usize;
    let mut batch: Vec<UiaElement> = Vec::with_capacity(UIA_STREAM_BATCH_SIZE);
    let mut truncated = false;
    let mut timed_out = false;
    let mut last_depth = 0u32;

    while let Some((el, depth, tree_path)) = queue.pop_front() {
        if depth != last_depth && !batch.is_empty() {
            if stream_tx
                .send((gen_id, UiaTreeStreamMsg::Batch(std::mem::take(&mut batch))))
                .is_err()
            {
                return;
            }
            last_depth = depth;
        }
        if emitted >= cap || visited >= 10_000 {
            truncated = true;
            break;
        }
        if Instant::now() >= deadline {
            truncated = true;
            timed_out = true;
            break;
        }
        visited += 1;

        let meta = read_element_meta_cached(&el, tree_path.clone(), false);
        let passes_basic = element_matches_filter(&meta, filter)
            && matches_control_types(&meta.control_type, control_types);
        if passes_basic {
            let should_probe = !interactive_only
                || is_interactive_control_type(&meta.control_type)
                || !is_non_interactive_control_type(&meta.control_type);
            if should_probe {
                let state = probe_cached_patterns_and_state(&el, &meta.control_type);
                let keep = !interactive_only
                    || should_keep_interactive_node(
                        &meta.control_type,
                        &state.patterns,
                        &meta.name,
                    );
                if keep {
                    let ref_id = read_runtime_id(&el).unwrap_or(meta.ref_id);
                    batch.push(UiaElement {
                        ref_id,
                        name: meta.name,
                        control_type: meta.control_type,
                        automation_id: meta.automation_id,
                        class_name: meta.class_name,
                        rect: meta.rect,
                        enabled: meta.enabled,
                        native_hwnd: meta.native_hwnd,
                        native_hwnd_hex: format_hwnd(meta.native_hwnd),
                        patterns: state.patterns,
                        value: state.value,
                        toggle_state: state.toggle_state,
                        selected: state.selected,
                        expanded: state.expanded,
                        depth,
                    });
                    emitted += 1;
                    if batch.len() >= UIA_STREAM_BATCH_SIZE
                        && stream_tx
                            .send((gen_id, UiaTreeStreamMsg::Batch(std::mem::take(&mut batch))))
                            .is_err()
                    {
                        return;
                    }
                }
            }
        }

        if emitted >= cap {
            truncated = !queue.is_empty();
            break;
        }
        if depth >= max_depth {
            continue;
        }

        let mut child_opt = unsafe { walker.GetFirstChildElementBuildCache(&el, &cache_req).ok() };
        let mut type_counts: HashMap<String, usize> = HashMap::new();
        while let Some(child) = child_opt {
            if emitted >= cap || visited >= 10_000 {
                truncated = true;
                break;
            }
            if Instant::now() >= deadline {
                truncated = true;
                timed_out = true;
                break;
            }
            let ct = unsafe {
                child
                    .CachedControlType()
                    .or_else(|_| child.CurrentControlType())
                    .unwrap_or(UIA_CustomControlTypeId)
            };
            let ct_str = control_type_name(ct);
            let idx = *type_counts.get(ct_str).unwrap_or(&0);
            type_counts.insert(ct_str.to_string(), idx + 1);

            if !explicitly_wants_list_items && is_list_item_type(ct_str) && idx >= list_cap {
                child_opt = unsafe {
                    walker
                        .GetNextSiblingElementBuildCache(&child, &cache_req)
                        .ok()
                };
                continue;
            }

            let child_path = format!("{tree_path}/{ct_str}[{idx}]");
            queue.push_back((child.clone(), depth + 1, child_path));
            child_opt = unsafe {
                walker
                    .GetNextSiblingElementBuildCache(&child, &cache_req)
                    .ok()
            };
        }
        if timed_out {
            break;
        }
    }

    if !batch.is_empty() {
        let _ = stream_tx.send((gen_id, UiaTreeStreamMsg::Batch(batch)));
    }
    let _ = stream_tx.send((
        gen_id,
        UiaTreeStreamMsg::Done {
            truncated,
            timed_out,
        },
    ));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MatchQuality {
    Exact,
    Substring,
}

fn evaluate_selector(
    meta: &ElementMeta,
    ref_id: Option<&str>,
    name: Option<&str>,
    automation_id: Option<&str>,
    control_type: Option<&str>,
) -> Option<MatchQuality> {
    if let Some(rid) = ref_id.map(str::trim).filter(|s| !s.is_empty()) {
        let rt_match = meta.runtime_id.as_deref() == Some(rid);
        let path_match = meta.tree_path == rid;
        if rt_match || path_match {
            return Some(MatchQuality::Exact);
        }
        return None;
    }

    if let Some(ct) = control_type.map(str::trim).filter(|s| !s.is_empty())
        && !meta.control_type.eq_ignore_ascii_case(ct)
    {
        return None;
    }

    if let Some(aid) = automation_id.map(str::trim).filter(|s| !s.is_empty())
        && !meta.automation_id.eq_ignore_ascii_case(aid)
    {
        return None;
    }

    if let Some(n) = name.map(str::trim).filter(|s| !s.is_empty()) {
        if meta.name.eq_ignore_ascii_case(n) {
            return Some(MatchQuality::Exact);
        }
        if matches_ci_substring(&meta.name, Some(n)) {
            return Some(MatchQuality::Substring);
        }
        return None;
    }

    Some(MatchQuality::Exact)
}

fn resolve_target_element(
    uia: &IUIAutomation,
    hwnd: isize,
    ref_id: Option<&str>,
    name: Option<&str>,
    automation_id: Option<&str>,
    control_type: Option<&str>,
) -> AppResult<(IUIAutomationElement, ElementMeta)> {
    let has_selector = [ref_id, name, automation_id, control_type]
        .iter()
        .any(|o| o.map(str::trim).is_some_and(|s| !s.is_empty()));
    if !has_selector {
        return Err(AppError::invalid_arg(
            "At least one selector (ref_id, name, automation_id, or control_type) is required",
        ));
    }

    let cache_req = build_cache_request(uia, false)?;
    let root = unsafe { uia.ElementFromHandleBuildCache(hwnd_from_isize(hwnd), &cache_req) }
        .map_err(|e| AppError::win32(format!("UIA ElementFromHandleBuildCache failed: {e}")))?;
    let walker = unsafe { uia.ControlViewWalker() }
        .map_err(|e| AppError::win32(format!("UIA ControlViewWalker failed: {e}")))?;

    let wants_runtime_id = ref_id
        .map(str::trim)
        .is_some_and(|s| !s.is_empty() && !s.starts_with('/'));

    let mut exact_match: Option<(IUIAutomationElement, ElementMeta)> = None;
    let mut substr_match: Option<(IUIAutomationElement, ElementMeta)> = None;
    let mut visited = 0usize;
    let deadline = Instant::now() + Duration::from_secs(5);

    #[allow(clippy::too_many_arguments)]
    fn search_walk(
        walker: &IUIAutomationTreeWalker,
        cache_req: &IUIAutomationCacheRequest,
        el: &IUIAutomationElement,
        depth: u32,
        tree_path: String,
        wants_runtime_id: bool,
        ref_id: Option<&str>,
        name: Option<&str>,
        automation_id: Option<&str>,
        control_type: Option<&str>,
        visited: &mut usize,
        deadline: Instant,
        exact_match: &mut Option<(IUIAutomationElement, ElementMeta)>,
        substr_match: &mut Option<(IUIAutomationElement, ElementMeta)>,
    ) {
        if exact_match.is_some() || *visited >= 15_000 || Instant::now() >= deadline {
            return;
        }
        *visited += 1;

        let meta = read_element_meta_cached(el, tree_path.clone(), wants_runtime_id);
        match evaluate_selector(&meta, ref_id, name, automation_id, control_type) {
            Some(MatchQuality::Exact) => {
                *exact_match = Some((el.clone(), meta));
                return;
            }
            Some(MatchQuality::Substring) if substr_match.is_none() => {
                *substr_match = Some((el.clone(), meta));
            }
            Some(MatchQuality::Substring) | None => {}
        }

        if depth >= 32 {
            return;
        }

        let mut child_opt = unsafe { walker.GetFirstChildElementBuildCache(el, cache_req).ok() };
        let mut type_counts: HashMap<String, usize> = HashMap::new();
        while let Some(child) = child_opt {
            if exact_match.is_some() || *visited >= 15_000 || Instant::now() >= deadline {
                break;
            }
            let ct = unsafe {
                child
                    .CachedControlType()
                    .or_else(|_| child.CurrentControlType())
                    .unwrap_or(UIA_CustomControlTypeId)
            };
            let ct_str = control_type_name(ct);
            let idx = *type_counts.get(ct_str).unwrap_or(&0);
            type_counts.insert(ct_str.to_string(), idx + 1);
            let child_path = format!("{tree_path}/{ct_str}[{idx}]");

            search_walk(
                walker,
                cache_req,
                &child,
                depth + 1,
                child_path,
                wants_runtime_id,
                ref_id,
                name,
                automation_id,
                control_type,
                visited,
                deadline,
                exact_match,
                substr_match,
            );
            child_opt = unsafe {
                walker
                    .GetNextSiblingElementBuildCache(&child, cache_req)
                    .ok()
            };
        }
    }

    search_walk(
        &walker,
        &cache_req,
        &root,
        0,
        "/Window[0]".to_string(),
        wants_runtime_id,
        ref_id,
        name,
        automation_id,
        control_type,
        &mut visited,
        deadline,
        &mut exact_match,
        &mut substr_match,
    );

    if let Some((el, mut meta)) = exact_match.or(substr_match) {
        if meta.runtime_id.is_none()
            && let Some(rid) = read_runtime_id(&el)
        {
            meta.ref_id = rid.clone();
            meta.runtime_id = Some(rid);
        }
        Ok((el, meta))
    } else {
        Err(AppError::not_found(format!(
            "No matching UIA element inside window {}",
            format_hwnd(hwnd)
        )))
    }
}

fn guard_for_uia(hwnd: isize, expected_title: Option<&str>) -> AppResult<()> {
    let status = win_guard(hwnd, expected_title, true)?;
    if !status.ok {
        let msg = match status.reason.as_deref() {
            Some("modal_blocking") => format!(
                "Window {} is blocked by modal {} ('{}')",
                format_hwnd(hwnd),
                status.blocker_hwnd.map(format_hwnd).unwrap_or_default(),
                status.blocker_title.unwrap_or_default()
            ),
            Some(r) => format!(
                "Guardrail '{r}' refused UIA action on {}",
                format_hwnd(hwnd)
            ),
            None => format!("Guardrail refused UIA action on {}", format_hwnd(hwnd)),
        };
        let code = match status.reason.as_deref() {
            Some("window_closed") => "window_closed",
            Some("window_cloaked_or_other_desktop") => "window_cloaked_or_other_desktop",
            Some("window_minimized") => "window_minimized",
            Some("modal_blocking") => "modal_blocking",
            Some("title_mismatch") => "title_mismatch",
            _ => "guardrail_refused",
        };
        return Err(AppError::guardrail(code, msg));
    }
    Ok(())
}

fn rect_center(r: Rect) -> (Option<i32>, Option<i32>) {
    if r.is_empty() {
        (None, None)
    } else {
        (Some(r.x + (r.w as i32) / 2), Some(r.y + (r.h as i32) / 2))
    }
}

fn handle_ui_invoke(
    uia: &IUIAutomation,
    hwnd: isize,
    ref_id: Option<&str>,
    name: Option<&str>,
    automation_id: Option<&str>,
    control_type: Option<&str>,
    expected_title: Option<&str>,
) -> AppResult<ActionResult> {
    guard_for_uia(hwnd, expected_title)?;
    let (el, meta) = resolve_target_element(uia, hwnd, ref_id, name, automation_id, control_type)?;
    if !meta.enabled {
        return Err(AppError::guardrail(
            "element_disabled",
            format!("UIA element '{}' ({}) is disabled", meta.name, meta.ref_id),
        ));
    }

    let (cx, cy) = rect_center(meta.rect);
    let method = unsafe {
        if let Ok(unk) = el.GetCurrentPattern(UIA_InvokePatternId) {
            let p = unk
                .cast::<IUIAutomationInvokePattern>()
                .map_err(|e| AppError::win32(format!("Cast InvokePattern failed: {e}")))?;
            p.Invoke()
                .map_err(|e| AppError::win32(format!("UIA Invoke() failed: {e}")))?;
            "uia_invoke"
        } else if let Ok(unk) = el.GetCurrentPattern(UIA_SelectionItemPatternId) {
            let p = unk
                .cast::<IUIAutomationSelectionItemPattern>()
                .map_err(|e| AppError::win32(format!("Cast SelectionItemPattern failed: {e}")))?;
            p.Select()
                .map_err(|e| AppError::win32(format!("UIA Select() failed: {e}")))?;
            "uia_select"
        } else if let Ok(unk) = el.GetCurrentPattern(UIA_TogglePatternId) {
            let p = unk
                .cast::<IUIAutomationTogglePattern>()
                .map_err(|e| AppError::win32(format!("Cast TogglePattern failed: {e}")))?;
            p.Toggle()
                .map_err(|e| AppError::win32(format!("UIA Toggle() failed: {e}")))?;
            "uia_toggle"
        } else if let Ok(unk) = el.GetCurrentPattern(UIA_ExpandCollapsePatternId) {
            let p = unk
                .cast::<IUIAutomationExpandCollapsePattern>()
                .map_err(|e| AppError::win32(format!("Cast ExpandCollapsePattern failed: {e}")))?;
            if p.CurrentExpandCollapseState().ok() == Some(ExpandCollapseState_Expanded) {
                p.Collapse()
                    .map_err(|e| AppError::win32(format!("UIA Collapse() failed: {e}")))?;
                "uia_collapse"
            } else {
                p.Expand()
                    .map_err(|e| AppError::win32(format!("UIA Expand() failed: {e}")))?;
                "uia_expand"
            }
        } else {
            return Err(AppError::new(
                "unsupported_pattern",
                format!(
                    "Element '{}' ({}) exposes no Invoke, SelectionItem, Toggle, or ExpandCollapse pattern",
                    meta.name, meta.control_type
                ),
            ));
        }
    };

    Ok(ActionResult {
        ok: true,
        tier: 1,
        method: method.to_string(),
        hwnd,
        hwnd_hex: format_hwnd(hwnd),
        takeover_used: false,
        takeover_ms: 0,
        x: cx,
        y: cy,
        detail: Some(meta.ref_id),
        verified: None,
        changed_pixels: None,
        popups: Vec::new(),
        matched_text: None,
        matched_bbox: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn handle_ui_set_value(
    uia: &IUIAutomation,
    hwnd: isize,
    text: &str,
    ref_id: Option<&str>,
    name: Option<&str>,
    automation_id: Option<&str>,
    control_type: Option<&str>,
    expected_title: Option<&str>,
) -> AppResult<ActionResult> {
    guard_for_uia(hwnd, expected_title)?;
    let (el, meta) = resolve_target_element(uia, hwnd, ref_id, name, automation_id, control_type)?;
    if !meta.enabled {
        return Err(AppError::guardrail(
            "element_disabled",
            format!("UIA element '{}' ({}) is disabled", meta.name, meta.ref_id),
        ));
    }

    unsafe {
        let unk = el.GetCurrentPattern(UIA_ValuePatternId).map_err(|_| {
            AppError::new(
                "unsupported_pattern",
                format!(
                    "Element '{}' ({}) does not support UIA ValuePattern",
                    meta.name, meta.control_type
                ),
            )
        })?;
        let vp = unk
            .cast::<IUIAutomationValuePattern>()
            .map_err(|e| AppError::win32(format!("Cast ValuePattern failed: {e}")))?;
        if vp.CurrentIsReadOnly().map(|b| b.as_bool()).unwrap_or(false) {
            return Err(AppError::guardrail(
                "element_read_only",
                format!("UIA ValuePattern on '{}' is read-only", meta.name),
            ));
        }
        vp.SetValue(&BSTR::from(text))
            .map_err(|e| AppError::win32(format!("UIA ValuePattern::SetValue failed: {e}")))?;
    }

    let (cx, cy) = rect_center(meta.rect);
    Ok(ActionResult {
        ok: true,
        tier: 1,
        method: "uia_set_value".to_string(),
        hwnd,
        hwnd_hex: format_hwnd(hwnd),
        takeover_used: false,
        takeover_ms: 0,
        x: cx,
        y: cy,
        detail: Some(meta.ref_id),
        verified: None,
        changed_pixels: None,
        popups: Vec::new(),
        matched_text: None,
        matched_bbox: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_type_mapping_covers_common_controls() {
        assert_eq!(control_type_name(UIA_ButtonControlTypeId), "Button");
        assert_eq!(control_type_name(UIA_EditControlTypeId), "Edit");
        assert_eq!(control_type_name(UIA_MenuItemControlTypeId), "MenuItem");
        assert_eq!(control_type_name(UIA_WindowControlTypeId), "Window");
    }

    #[test]
    fn interactive_only_excludes_layout_containers_even_with_bogus_patterns() {
        let bogus_patterns = vec!["Invoke".to_string(), "Value".to_string()];

        // Pure layout containers & chrome must be excluded even when frameworks (e.g. Qt/WPF)
        // advertise Invoke/Value patterns and long names/automation IDs on them.
        for container in [
            "Group",
            "Pane",
            "Window",
            "List",
            "Tree",
            "Table",
            "DataGrid",
            "Tab",
            "ToolBar",
            "MenuBar",
            "Menu",
            "Header",
            "HeaderItem",
            "ScrollBar",
            "Separator",
            "Thumb",
            "Text",
            "Image",
            "TitleBar",
            "StatusBar",
            "ToolTip",
            "ProgressBar",
        ] {
            assert!(
                !should_keep_interactive_node(container, &bogus_patterns, "OptionsGroup"),
                "Container type '{container}' must be excluded in interactive_only mode"
            );
        }

        // Genuine interactive controls are always kept.
        for ctrl in [
            "Button",
            "Edit",
            "ComboBox",
            "CheckBox",
            "RadioButton",
            "TabItem",
            "MenuItem",
            "ListItem",
            "TreeItem",
            "DataItem",
            "Slider",
            "Spinner",
            "SplitButton",
            "Hyperlink",
            "Document",
        ] {
            assert!(
                should_keep_interactive_node(ctrl, &[], ""),
                "Interactive control '{ctrl}' must be kept"
            );
        }

        // Custom controls require both an actionable pattern and a non-empty accessible name.
        assert!(should_keep_interactive_node(
            "Custom",
            &bogus_patterns,
            "Color Swatch"
        ));
        assert!(!should_keep_interactive_node("Custom", &bogus_patterns, ""));
        assert!(!should_keep_interactive_node(
            "Custom",
            &bogus_patterns,
            "   "
        ));
        assert!(!should_keep_interactive_node("Custom", &[], "Color Swatch"));
    }

    #[test]
    fn selector_evaluation_matches_ref_id_and_attributes() {
        let meta = ElementMeta {
            runtime_id: Some("42.100.7".to_string()),
            tree_path: "/Window[0]/Pane[1]/Button[2]".to_string(),
            ref_id: "42.100.7".to_string(),
            name: "Save Scene As".to_string(),
            control_type: "Button".to_string(),
            automation_id: "btnSaveAs".to_string(),
            class_name: "QPushButton".to_string(),
            rect: Rect::new(10, 20, 80, 24),
            enabled: true,
            native_hwnd: 0,
        };

        assert!(
            evaluate_selector(&meta, Some("42.100.7"), None, None, None)
                == Some(MatchQuality::Exact)
        );
        assert!(
            evaluate_selector(
                &meta,
                Some("/Window[0]/Pane[1]/Button[2]"),
                None,
                None,
                None
            ) == Some(MatchQuality::Exact)
        );
        assert!(evaluate_selector(&meta, Some("99.99"), None, None, None).is_none());

        assert!(
            evaluate_selector(&meta, None, Some("Save Scene As"), None, Some("Button"))
                == Some(MatchQuality::Exact)
        );
        assert!(
            evaluate_selector(&meta, None, Some("Save Scene"), None, Some("Button"))
                == Some(MatchQuality::Substring)
        );
        assert!(
            evaluate_selector(&meta, None, None, Some("btnSaveAs"), None)
                == Some(MatchQuality::Exact)
        );
        assert!(evaluate_selector(&meta, None, Some("Save"), None, Some("Edit")).is_none());
    }

    #[test]
    fn uia_client_initializes_and_rejects_null_hwnd() {
        let client = UiaClient::new().expect("STA UIA client should initialize");
        let err = client.ui_tree(0, 4, 50, None).unwrap_err();
        assert_eq!(err.code, "window_closed");
    }

    #[test]
    fn uia_client_sequential_create_and_drop_tears_down_cleanly() {
        for _ in 0..3 {
            let client = UiaClient::new().expect("STA UIA client should initialize");
            let cloned = client.clone();
            let err = cloned.ui_tree(0, 2, 10, None).unwrap_err();
            assert_eq!(err.code, "window_closed");
            drop(cloned);
            drop(client);
        }
    }

    #[test]
    fn uia_bounded_worker_detaches_without_join_caps_orphans_and_guards_unknown_write() {
        let _lock = crate::platform::overlay::acquire_global_state_test_lock();
        let _ = crate::platform::input::reset_emergency_stop();
        let client = UiaClient::with_op_timeout(Duration::from_millis(60)).unwrap();

        // Simulate a hung UIA write inside the STA worker.
        let (tx, rx) = mpsc::channel();
        let gen_id = client
            .ensure_worker_and_send(true, |gen_id, wg| UiaCommand::TestDelay {
                gen_id,
                sleep_dur: Duration::from_millis(250),
                write_guard: wg,
                reply: tx,
            })
            .unwrap();
        let err = client
            .wait_reply(
                gen_id,
                &rx,
                Instant::now() + Duration::from_millis(60),
                &CancelToken::new(),
                true,
            )
            .unwrap_err();
        assert_eq!(err.code, "timeout");
        assert_eq!(client.active_orphaned_count(), 1);
        assert!(client.is_write_in_flight());

        // Subsequent UIA write fails fast with uia_write_unknown.
        let write_err = client
            .ui_invoke(0, None, Some("OK"), None, None, None)
            .unwrap_err();
        assert_eq!(write_err.code, "uia_write_unknown");

        // Read-only UIA query recovers via a fresh worker while below MAX_ORPHANED_UIA_READ_WORKERS.
        let read_err = client.ui_tree(0, 2, 10, None).unwrap_err();
        assert_eq!(read_err.code, "window_closed");

        // Saturating all MAX_ORPHANED_UIA_READ_WORKERS enforces worker_busy on subsequent reads.
        while client.active_orphaned_count() < MAX_ORPHANED_UIA_READ_WORKERS {
            let (tx_r, rx_r) = mpsc::channel();
            let gen_r = client
                .ensure_worker_and_send(false, |gen_id, _| UiaCommand::TestDelay {
                    gen_id,
                    sleep_dur: Duration::from_millis(350),
                    write_guard: None,
                    reply: tx_r,
                })
                .unwrap();
            let r_err = client
                .wait_reply(
                    gen_r,
                    &rx_r,
                    Instant::now() + Duration::from_millis(40),
                    &CancelToken::new(),
                    false,
                )
                .unwrap_err();
            assert_eq!(r_err.code, "timeout");
        }
        assert_eq!(
            client.active_orphaned_count(),
            MAX_ORPHANED_UIA_READ_WORKERS
        );
        let busy_err = client.ui_tree(0, 2, 10, None).unwrap_err();
        assert_eq!(busy_err.code, "worker_busy");

        // Wait for the hung worker to finish and verify RAII decrement + write_in_flight clear.
        let start = Instant::now();
        while client.active_orphaned_count() > 0 || client.is_write_in_flight() {
            assert!(start.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(15));
        }

        // Fresh operation succeeds after orphan exits.
        let post_err = client.ui_tree(0, 2, 10, None).unwrap_err();
        assert_eq!(post_err.code, "window_closed");

        // Dropping client while a worker is hung returns immediately without Drop::join deadlock.
        let (tx2, rx2) = mpsc::channel();
        let gen2 = client
            .ensure_worker_and_send(false, |gen_id, _| UiaCommand::TestDelay {
                gen_id,
                sleep_dur: Duration::from_millis(300),
                write_guard: None,
                reply: tx2,
            })
            .unwrap();
        let _ = client.wait_reply(
            gen2,
            &rx2,
            Instant::now() + Duration::from_millis(40),
            &CancelToken::new(),
            false,
        );
        let drop_start = Instant::now();
        drop(client);
        assert!(drop_start.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn ui_tree_stream_timeout_returns_partial_batches_with_flags() {
        let client = UiaClient::new().unwrap();
        let (tx, rx) = mpsc::channel();
        let sample = UiaElement {
            ref_id: "42.1".into(),
            name: "Create".into(),
            control_type: "MenuItem".into(),
            automation_id: String::new(),
            class_name: String::new(),
            rect: Rect::new(10, 10, 50, 20),
            enabled: true,
            native_hwnd: 0,
            native_hwnd_hex: "0x0".into(),
            patterns: vec!["Invoke".into()],
            value: None,
            toggle_state: None,
            selected: None,
            expanded: None,
            depth: 1,
        };
        // Worker sends 1 batch then hangs (never sends Done).
        tx.send((7, UiaTreeStreamMsg::Batch(vec![sample.clone()])))
            .unwrap();
        let outcome = client
            .wait_tree_stream(
                7,
                &rx,
                Instant::now() + Duration::from_millis(60),
                &CancelToken::new(),
            )
            .unwrap();
        assert_eq!(outcome.elements.len(), 1);
        assert_eq!(outcome.elements[0].name, "Create");
        assert!(outcome.truncated);
        assert!(outcome.timed_out);
    }

    #[test]
    fn uia_pattern_state_mappers_cover_toggle_and_expand_collapse_variants() {
        assert_eq!(map_toggle_state(ToggleState_On), Some("on"));
        assert_eq!(map_toggle_state(ToggleState_Off), Some("off"));
        assert_eq!(
            map_toggle_state(ToggleState_Indeterminate),
            Some("indeterminate")
        );
        assert_eq!(map_toggle_state(ToggleState(99)), None);

        assert_eq!(
            map_expand_collapse_state(ExpandCollapseState_Expanded),
            Some(true)
        );
        assert_eq!(
            map_expand_collapse_state(ExpandCollapseState_PartiallyExpanded),
            Some(true)
        );
        assert_eq!(
            map_expand_collapse_state(ExpandCollapseState_Collapsed),
            Some(false)
        );
        assert_eq!(
            map_expand_collapse_state(ExpandCollapseState_LeafNode),
            None
        );
        assert_eq!(map_expand_collapse_state(ExpandCollapseState(99)), None);
    }
}
