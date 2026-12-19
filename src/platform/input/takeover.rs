use crate::config::{MAX_FOCUS_LEASE_IDLE_MS, MAX_MOUSE_HOLD_MS, TIER3_MUTEX_NAME};
use crate::error::{AppError, AppResult};
use crate::platform::input::keys::{InputMode, make_key_input};
use crate::platform::input::release_guard::{HeldInputEntry, InputReleaseGuard};
use crate::platform::window::{
    get_class_name_string, get_ime_open, hwnd_from_isize, set_ime_open, win_list_filtered,
    window_pid,
};
use crate::types::{CancelToken, format_hwnd};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HWND, LPARAM, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, CreateMutexW, GetCurrentThreadId, ReleaseMutex, WaitForSingleObject,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, MAPVK_VK_TO_VSC, MapVirtualKeyW, SendInput, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, BringWindowToTop, CS_DROPSHADOW, GCL_STYLE, GW_OWNER,
    GWL_EXSTYLE, GWL_STYLE, GetClassLongW, GetForegroundWindow, GetWindow, GetWindowLongW,
    GetWindowThreadProcessId, IsWindow, IsWindowVisible, PostMessageW, SetForegroundWindow,
    SwitchToThisWindow, WM_KEYDOWN, WM_KEYUP, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP,
};
use windows::core::HSTRING;

static EMERGENCY_STOP: AtomicBool = AtomicBool::new(false);
static SUPPRESS_ESC_DEPTH: AtomicUsize = AtomicUsize::new(0);
static SUPPRESS_ESC_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
static SUPPRESS_ESC_OVERRIDE: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone)]
pub struct SendInputFailure {
    pub sent: usize,
    pub expected: usize,
    pub error: String,
}

impl SendInputFailure {
    pub fn into_app_error(self, cleanup_errors: &[String]) -> AppError {
        if cleanup_errors.is_empty() {
            AppError::win32(format!(
                "SendInput sent {} of {} events ({})",
                self.sent, self.expected, self.error
            ))
        } else {
            AppError::win32(format!(
                "SendInput sent {} of {} events ({}); cleanup_errors: [{}]",
                self.sent,
                self.expected,
                self.error,
                cleanup_errors.join("; ")
            ))
        }
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn is_emergency_stopped() -> bool {
    EMERGENCY_STOP.load(Ordering::Acquire)
}

/// Clears the global Esc emergency stop flag and returns the previous state.
pub fn reset_emergency_stop() -> bool {
    EMERGENCY_STOP.swap(false, Ordering::AcqRel)
}

#[cfg(test)]
pub(crate) fn set_emergency_stop_flag(val: bool) {
    EMERGENCY_STOP.store(val, Ordering::Release);
}

pub(crate) fn set_esc_suppressed_override(val: bool) {
    SUPPRESS_ESC_OVERRIDE.store(val, Ordering::Release);
    if !val {
        SUPPRESS_ESC_DEPTH.store(0, Ordering::Release);
        SUPPRESS_ESC_UNTIL_MS.store(0, Ordering::Release);
    }
}

pub fn is_esc_suppressed() -> bool {
    if SUPPRESS_ESC_OVERRIDE.load(Ordering::Acquire)
        || SUPPRESS_ESC_DEPTH.load(Ordering::Acquire) > 0
    {
        return true;
    }
    let until = SUPPRESS_ESC_UNTIL_MS.load(Ordering::Acquire);
    until != 0 && now_epoch_ms() < until
}

/// RAII guard suppressing Esc self-triggering while synthesizing `Escape` via `SendInput`.
pub(crate) struct EscSuppressionGuard;

impl EscSuppressionGuard {
    pub(crate) fn enter() -> Self {
        SUPPRESS_ESC_DEPTH.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for EscSuppressionGuard {
    fn drop(&mut self) {
        SUPPRESS_ESC_UNTIL_MS.store(now_epoch_ms().saturating_add(80), Ordering::Release);
        let prev = SUPPRESS_ESC_DEPTH.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prev > 0, "EscSuppressionGuard depth underflow");
    }
}

/// Polls `GetAsyncKeyState(VK_ESCAPE)` when an active task is running without `WH_KEYBOARD_LL`
/// (unless suppressed by synthetic Escape injection). Returns `true` if emergency stop is active.
pub fn check_esc_key() -> bool {
    if EMERGENCY_STOP.load(Ordering::Acquire) {
        return true;
    }
    if !crate::platform::overlay::is_active_task()
        || crate::platform::overlay::current_esc_monitor_mode() == "wh_keyboard_ll"
        || is_esc_suppressed()
    {
        return false;
    }
    let state = unsafe { GetAsyncKeyState(VK_ESCAPE.0 as i32) as u16 };
    if (state & 0x8000) != 0 {
        crate::platform::overlay::trigger_emergency_stop_from_polling();
        return true;
    }
    false
}

pub(crate) fn ensure_not_stopped_with_cancel(
    deadline: Option<Instant>,
    cancel: Option<&CancelToken>,
) -> AppResult<()> {
    if cancel.is_some_and(CancelToken::is_esc_cancelled) || check_esc_key() {
        return Err(AppError::emergency_stop());
    }
    if cancel.is_some_and(CancelToken::is_client_cancelled) {
        return Err(AppError::new("cancelled", "Execution cancelled by client"));
    }
    if deadline.is_some_and(|d| Instant::now() >= d) {
        return Err(AppError::timeout("Execution deadline exceeded"));
    }
    Ok(())
}

pub(crate) fn sleep_checking_esc_and_cancel(
    total_ms: u64,
    deadline: Option<Instant>,
    cancel: Option<&CancelToken>,
) -> AppResult<()> {
    if total_ms == 0 {
        return ensure_not_stopped_with_cancel(deadline, cancel);
    }
    let target = Instant::now() + Duration::from_millis(total_ms);
    loop {
        ensure_not_stopped_with_cancel(deadline, cancel)?;
        let now = Instant::now();
        if now >= target {
            return Ok(());
        }
        let step_end = match deadline {
            Some(d) => target.min(d),
            None => target,
        };
        let rem = step_end.saturating_duration_since(now);
        std::thread::sleep(rem.min(Duration::from_millis(10)));
    }
}

pub fn dispatch_send_input(inputs: &[INPUT]) -> Result<usize, SendInputFailure> {
    if inputs.is_empty() {
        return Ok(0);
    }
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) } as usize;
    if sent < inputs.len() {
        let os_err = std::io::Error::last_os_error();
        return Err(SendInputFailure {
            sent,
            expected: inputs.len(),
            error: os_err.to_string(),
        });
    }
    Ok(sent)
}

/// Detects transient popup menus (`QMenu` / `#32768` / `ComboLBox` / `CS_DROPSHADOW` popups /
/// `WS_EX_NOACTIVATE`) that must NOT be directly force-activated or shown cross-process.
/// Calling `SetWindowPos(..., SWP_SHOWWINDOW)` or `SwitchToThisWindow` cross-process on a
/// `CS_DROPSHADOW` popup resurrects closed menus as transparent ghosts and causes Windows
/// `win32kfull!xxxAddShadow` to leak an orphaned `SysShadow` HWND onto our worker thread.
pub(crate) fn is_non_activating_popup_window(hwnd: HWND) -> bool {
    if hwnd.is_invalid() {
        return false;
    }
    unsafe {
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex & WS_EX_NOACTIVATE.0) != 0 {
            return true;
        }
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let is_popup = (style & WS_POPUP.0) != 0;
        let is_tool_or_topmost = (ex & (WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0)) != 0;
        if is_popup && is_tool_or_topmost {
            let lower = get_class_name_string(hwnd).to_ascii_lowercase();
            if lower == "#32768"
                || lower == "combolbox"
                || lower.contains("popup")
                || lower.contains("dropdown")
                || lower.contains("menu")
            {
                return true;
            }
            let class_style = GetClassLongW(hwnd, GCL_STYLE);
            if (class_style & CS_DROPSHADOW.0) != 0 {
                return true;
            }
        }
        false
    }
}

fn resolve_focus_host_for_popup(popup: HWND, target_pid: u32) -> Option<HWND> {
    unsafe {
        if let Ok(owner) = GetWindow(popup, GW_OWNER)
            && !owner.is_invalid()
            && IsWindow(Some(owner)).as_bool()
            && IsWindowVisible(owner).as_bool()
            && !is_non_activating_popup_window(owner)
        {
            return Some(owner);
        }
    }
    if target_pid == 0 {
        return None;
    }
    let wins = win_list_filtered(None, None, None, true, Some(target_pid)).unwrap_or_default();
    wins.into_iter()
        .filter(|w| w.hwnd != popup.0 as isize && w.rect.w > 0 && w.rect.h > 0)
        .filter_map(|w| {
            let h = hwnd_from_isize(w.hwnd);
            if unsafe { IsWindowVisible(h).as_bool() } && !is_non_activating_popup_window(h) {
                let area = u64::from(w.rect.w) * u64::from(w.rect.h);
                Some((area, h))
            } else {
                None
            }
        })
        .max_by_key(|(area, _)| *area)
        .map(|(_, h)| h)
}

/// Best-effort Win32 foreground focus acquisition hardened against `ForegroundLockTimeout`
/// and transient focus transitions without synthesizing real keyboard keys (e.g. `VK_MENU`).
///
/// Never calls `SetWindowPos(..., SWP_SHOWWINDOW)` on foreign windows (which resurrects hidden
/// popups and leaks cross-process `SysShadow` HWNDs onto our message-loop-less worker thread).
pub(crate) fn try_focus_window_hardened(target: HWND) -> bool {
    unsafe {
        if target.is_invalid()
            || !IsWindow(Some(target)).as_bool()
            || !IsWindowVisible(target).as_bool()
        {
            return false;
        }
        if GetForegroundWindow() == target {
            return true;
        }
        if is_non_activating_popup_window(target) {
            let pid = window_pid(target.0 as isize);
            if foreground_still_belongs_to(target, pid) {
                return true;
            }
            if let Some(host) = resolve_focus_host_for_popup(target, pid) {
                return try_focus_window_hardened(host);
            }
            return false;
        }

        let _ = SetForegroundWindow(target);
        if GetForegroundWindow() == target {
            return true;
        }

        let curr_tid = GetCurrentThreadId();
        let mut target_pid: u32 = 0;
        let target_tid = GetWindowThreadProcessId(target, Some(&mut target_pid));

        let wait_budgets_ms = [15u64, 25u64, 35u64];
        for (attempt, &budget_ms) in wait_budgets_ms.iter().enumerate() {
            if !IsWindow(Some(target)).as_bool() || !IsWindowVisible(target).as_bool() {
                return false;
            }
            let fg = GetForegroundWindow();
            if fg == target {
                return true;
            }
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            if target_pid != 0 {
                let _ = AllowSetForegroundWindow(target_pid);
            }

            let fg_tid = if !fg.is_invalid() {
                GetWindowThreadProcessId(fg, None)
            } else {
                0
            };

            let attached_fg = if fg_tid != 0 && fg_tid != curr_tid {
                AttachThreadInput(curr_tid, fg_tid, true).as_bool()
            } else {
                false
            };
            let attached_target =
                if target_tid != 0 && target_tid != curr_tid && target_tid != fg_tid {
                    AttachThreadInput(curr_tid, target_tid, true).as_bool()
                } else {
                    false
                };

            let _ = BringWindowToTop(target);
            let _ = SetForegroundWindow(target);

            if attached_target {
                let _ = AttachThreadInput(curr_tid, target_tid, false);
            }
            if attached_fg {
                let _ = AttachThreadInput(curr_tid, fg_tid, false);
            }

            if GetForegroundWindow() == target {
                return true;
            }

            if attempt >= 1 && IsWindowVisible(target).as_bool() {
                SwitchToThisWindow(target, true);
                let _ = SetForegroundWindow(target);
            }

            let deadline = Instant::now() + Duration::from_millis(budget_ms);
            while Instant::now() < deadline {
                if GetForegroundWindow() == target {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            if GetForegroundWindow() == target {
                return true;
            }
        }
    }
    false
}

pub(crate) fn attach_and_focus_window(target: HWND) -> AppResult<()> {
    if try_focus_window_hardened(target) {
        return Ok(());
    }
    Err(AppError::guardrail(
        "foreground_lock_failed",
        format!(
            "Failed to acquire foreground focus for window {}",
            format_hwnd(target.0 as isize)
        ),
    ))
}

/// Cross-process Windows named mutex guard serializing Tier 3 foreground input across
/// concurrent `win-computer-use` instances. Recovering from `WAIT_ABANDONED` ensures a crashed
/// sibling process never deadlocks foreground input.
#[derive(Debug)]
pub struct Tier3ProcessMutex {
    handle: HANDLE,
    recovered_abandoned: bool,
}

unsafe impl Send for Tier3ProcessMutex {}

impl Tier3ProcessMutex {
    pub fn acquire(deadline: Option<Instant>, cancel: Option<&CancelToken>) -> AppResult<Self> {
        Self::acquire_named(TIER3_MUTEX_NAME, 3_000, deadline, cancel)
    }

    pub fn acquire_named(
        name: &str,
        default_wait_ms: u64,
        deadline: Option<Instant>,
        cancel: Option<&CancelToken>,
    ) -> AppResult<Self> {
        let wide_name = HSTRING::from(name);
        let handle = unsafe { CreateMutexW(None, false, &wide_name) }
            .map_err(|e| AppError::win32(format!("CreateMutexW('{name}') failed: {e}")))?;
        let wait_until = match deadline {
            Some(d) => d.min(Instant::now() + Duration::from_millis(default_wait_ms)),
            None => Instant::now() + Duration::from_millis(default_wait_ms),
        };
        loop {
            if let Err(err) = ensure_not_stopped_with_cancel(deadline, cancel) {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return Err(err);
            }
            let now = Instant::now();
            let rem_ms = wait_until
                .saturating_duration_since(now)
                .as_millis()
                .min(25) as u32;
            let wait_res = unsafe { WaitForSingleObject(handle, rem_ms) };
            if wait_res == WAIT_OBJECT_0 || wait_res == WAIT_ABANDONED {
                return Ok(Self {
                    handle,
                    recovered_abandoned: wait_res == WAIT_ABANDONED,
                });
            }
            if wait_res != WAIT_TIMEOUT {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return Err(AppError::win32(format!(
                    "WaitForSingleObject('{name}') failed with code 0x{:08x}",
                    wait_res.0
                )));
            }
            if Instant::now() >= wait_until {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return Err(AppError::guardrail(
                    "desktop_input_busy",
                    "Another win-computer-use instance currently holds foreground desktop input",
                ));
            }
        }
    }

    pub fn recovered_abandoned(&self) -> bool {
        self.recovered_abandoned
    }
}

impl Drop for Tier3ProcessMutex {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            unsafe {
                let _ = ReleaseMutex(self.handle);
                let _ = CloseHandle(self.handle);
            }
            self.handle = HANDLE::default();
        }
    }
}

fn foreground_still_belongs_to(target: HWND, target_pid: u32) -> bool {
    let curr = unsafe { GetForegroundWindow() };
    if curr.is_invalid() {
        return false;
    }
    if curr == target {
        return true;
    }
    target_pid != 0 && window_pid(curr.0 as isize) == target_pid
}

/// Session-scoped per-HWND input routing and sticky foreground memory.
///
/// Tracks:
/// - `foreground_hwnds`: windows learned dynamically during the session as needing Tier 3
///   foreground input when `mode="auto"` (after a `verify_region` Tier 2 -> Tier 3 auto-fallback
///   succeeded). No hardcoded application or window-class allowlists/blocklists are used.
/// - `sticky_focus_hwnds`: windows that should keep foreground focus across consecutive
///   `computer_exec` turns instead of restoring `prev_fg` on normal turn exit (preventing
///   dropdown menus, active text boxes, and modal viewport tools from being closed between turns).
///
/// All entries store the window's PID alongside its HWND to guard against OS HWND reuse,
/// and entries are cleared on `SandboxSession::reset()` or when `foreground_lost` fires.
#[derive(Debug, Default, Clone)]
pub struct SessionInputPrefs {
    foreground_hwnds: HashMap<isize, u32>,
    sticky_focus_hwnds: HashMap<isize, u32>,
}

impl SessionInputPrefs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.foreground_hwnds.clear();
        self.sticky_focus_hwnds.clear();
    }

    /// Evicts any cached foreground/sticky records whose HWND is no longer valid or was recycled
    /// by a different process.
    pub fn prune_closed_windows(&mut self) {
        if self.foreground_hwnds.is_empty() && self.sticky_focus_hwnds.is_empty() {
            return;
        }
        self.prune_closed_windows_with(window_pid);
    }

    pub fn prune_closed_windows_with<F>(&mut self, pid_of: F)
    where
        F: Fn(isize) -> u32,
    {
        self.foreground_hwnds.retain(|&h, &mut cached_pid| {
            let live = pid_of(h);
            live != 0 && live == cached_pid
        });
        self.sticky_focus_hwnds.retain(|&h, &mut cached_pid| {
            let live = pid_of(h);
            live != 0 && live == cached_pid
        });
    }

    /// Resolves `mode="auto"` for `hwnd` using dynamically learned session memory.
    /// Returns `(effective_mode, adaptive_escalated)`.
    /// Never escalates when `no_foreground` is active.
    pub fn resolve_auto_mode(&mut self, hwnd: isize, no_foreground: bool) -> (InputMode, bool) {
        if no_foreground || hwnd == 0 {
            return (InputMode::Auto, false);
        }
        let pid = window_pid(hwnd);
        if pid == 0 {
            self.foreground_hwnds.remove(&hwnd);
            self.sticky_focus_hwnds.remove(&hwnd);
            return (InputMode::Auto, false);
        }
        self.resolve_auto_mode_with_pid(hwnd, pid, no_foreground)
    }

    /// Pure/testable core of `resolve_auto_mode` taking explicit `pid`.
    pub fn resolve_auto_mode_with_pid(
        &mut self,
        hwnd: isize,
        pid: u32,
        no_foreground: bool,
    ) -> (InputMode, bool) {
        if no_foreground || hwnd == 0 || pid == 0 {
            return (InputMode::Auto, false);
        }
        if let Some(&cached_pid) = self.foreground_hwnds.get(&hwnd) {
            if cached_pid == pid {
                self.sticky_focus_hwnds.insert(hwnd, pid);
                return (InputMode::Foreground, true);
            }
            // HWND was recycled by a different process; drop stale entry.
            self.foreground_hwnds.remove(&hwnd);
            self.sticky_focus_hwnds.remove(&hwnd);
        }
        (InputMode::Auto, false)
    }

    /// Records that Tier 2 background input failed `verify_region` and Tier 3 foreground succeeded
    /// on `hwnd`, promoting it to adaptive foreground + sticky focus for subsequent turns.
    pub fn record_foreground_fallback(&mut self, hwnd: isize) {
        let pid = window_pid(hwnd);
        if hwnd != 0 && pid != 0 {
            self.record_foreground_fallback_with_pid(hwnd, pid);
        }
    }

    pub fn record_foreground_fallback_with_pid(&mut self, hwnd: isize, pid: u32) {
        if hwnd != 0 && pid != 0 {
            self.foreground_hwnds.insert(hwnd, pid);
            self.sticky_focus_hwnds.insert(hwnd, pid);
        }
    }

    /// Records that the caller explicitly used `mode="foreground"` on `hwnd`, enabling sticky focus
    /// so focus is not yanked back to the IDE/terminal between consecutive foreground turns.
    pub fn record_explicit_foreground(&mut self, hwnd: isize) {
        let pid = window_pid(hwnd);
        if hwnd != 0 && pid != 0 {
            self.sticky_focus_hwnds.insert(hwnd, pid);
        }
    }

    /// Explicitly sets or clears sticky foreground focus for `hwnd`.
    /// When `sticky == false` and `hwnd` is already closed, silently cleans up stale entries
    /// (including sibling sticky entries of the previously recorded PID) and prunes dead windows.
    pub fn set_sticky_focus(&mut self, hwnd: isize, sticky: bool) {
        let pid = window_pid(hwnd);
        self.set_sticky_focus_with_pid(hwnd, pid, sticky);
        if !sticky && pid == 0 {
            self.foreground_hwnds.remove(&hwnd);
            self.prune_closed_windows();
        }
    }

    pub fn set_sticky_focus_with_pid(&mut self, hwnd: isize, pid: u32, sticky: bool) {
        if hwnd == 0 {
            return;
        }
        if sticky {
            if pid != 0 {
                self.sticky_focus_hwnds.insert(hwnd, pid);
            }
        } else {
            let prev_pid = self.sticky_focus_hwnds.remove(&hwnd);
            let target_pid = if pid != 0 { pid } else { prev_pid.unwrap_or(0) };
            if target_pid != 0 {
                self.sticky_focus_hwnds.retain(|_, &mut p| p != target_pid);
            }
        }
    }

    /// Returns `true` if `hwnd` (or a sibling window of the same PID) currently has sticky focus.
    /// Automatically prunes closed sticky targets before checking.
    pub fn should_keep_focus(&mut self, hwnd: isize) -> bool {
        if hwnd == 0 || self.sticky_focus_hwnds.is_empty() {
            return false;
        }
        self.prune_closed_windows();
        let pid = window_pid(hwnd);
        self.should_keep_focus_with_pid(hwnd, pid)
    }

    pub fn should_keep_focus_with_pid(&self, hwnd: isize, pid: u32) -> bool {
        if hwnd == 0 || pid == 0 {
            return false;
        }
        if self.sticky_focus_hwnds.get(&hwnd) == Some(&pid) {
            return true;
        }
        self.sticky_focus_hwnds.values().any(|&p| p == pid)
    }

    /// Clears sticky focus when the user manually switches foreground away from the target app
    /// or when the target window closes, so subsequent turns never fight the user for focus.
    pub fn on_foreground_lost(&mut self, hwnd: isize) {
        let pid = window_pid(hwnd);
        let prev_pid = self.sticky_focus_hwnds.remove(&hwnd);
        let target_pid = if pid != 0 { pid } else { prev_pid.unwrap_or(0) };
        if target_pid != 0 {
            self.sticky_focus_hwnds.retain(|_, &mut p| p != target_pid);
        }
        if pid == 0 {
            self.foreground_hwnds.remove(&hwnd);
            self.prune_closed_windows();
        }
    }
}

/// RAII guard for Tier 3 Fast Foreground Takeover: serializes via cross-process named mutex,
/// brings `target` to foreground, optionally disables IME, and restores prior foreground window
/// (unless `keep_focus_on_finish` is set for sticky foreground sessions or the user switched away)
/// & IME state via `finish()`.
pub(crate) struct TakeoverGuard {
    target: HWND,
    target_pid: u32,
    prev_fg: HWND,
    prev_ime: Option<bool>,
    ime_modified: bool,
    switched_to_takeover: bool,
    keep_focus_on_finish: bool,
    started: Instant,
    finished: bool,
    _mutex: Option<Tier3ProcessMutex>,
}

impl TakeoverGuard {
    #[allow(dead_code)]
    pub(crate) fn enter(target: HWND, force_ime_off: bool) -> AppResult<Self> {
        Self::enter_with_context(target, force_ime_off, None, None)
    }

    pub(crate) fn enter_with_context(
        target: HWND,
        force_ime_off: bool,
        deadline: Option<Instant>,
        cancel: Option<&CancelToken>,
    ) -> AppResult<Self> {
        let started = Instant::now();
        if target.is_invalid()
            || !unsafe { IsWindow(Some(target)).as_bool() }
            || !unsafe { IsWindowVisible(target).as_bool() }
        {
            return Err(AppError::new(
                "window_closed",
                format!(
                    "Target window {} is hidden or closed",
                    format_hwnd(target.0 as isize)
                ),
            ));
        }
        let mutex = Tier3ProcessMutex::acquire(deadline, cancel)?;
        let prev_fg = unsafe { GetForegroundWindow() };
        let prev_ime = get_ime_open(target);
        let target_pid = window_pid(target.0 as isize);

        attach_and_focus_window(target)?;

        let mut ime_modified = false;
        if force_ime_off && prev_ime != Some(false) {
            ime_modified = set_ime_open(target, false);
        }

        let switched_to_takeover = if crate::platform::overlay::is_active_task() {
            crate::platform::overlay::set_overlay_state(
                crate::platform::overlay::OverlayVisualState::ForegroundTakeover,
            );
            true
        } else {
            false
        };

        Ok(Self {
            target,
            target_pid,
            prev_fg,
            prev_ime,
            ime_modified,
            switched_to_takeover,
            keep_focus_on_finish: false,
            started,
            finished: false,
            _mutex: Some(mutex),
        })
    }

    /// Enters a screen-scoped Tier 3 guard that serializes via `Tier3ProcessMutex` and updates
    /// the visual overlay without forcing foreground focus onto any specific HWND.
    pub(crate) fn enter_screen_with_context(
        deadline: Option<Instant>,
        cancel: Option<&CancelToken>,
    ) -> AppResult<Self> {
        ensure_not_stopped_with_cancel(deadline, cancel)?;
        let started = Instant::now();
        let mutex = Tier3ProcessMutex::acquire(deadline, cancel)?;
        let switched_to_takeover = if crate::platform::overlay::is_active_task() {
            crate::platform::overlay::set_overlay_state(
                crate::platform::overlay::OverlayVisualState::ForegroundTakeover,
            );
            true
        } else {
            false
        };
        Ok(Self {
            target: HWND::default(),
            target_pid: 0,
            prev_fg: HWND::default(),
            prev_ime: None,
            ime_modified: false,
            switched_to_takeover,
            keep_focus_on_finish: true,
            started,
            finished: false,
            _mutex: Some(mutex),
        })
    }

    pub(crate) fn set_keep_focus(&mut self, keep: bool) {
        self.keep_focus_on_finish = keep;
    }

    pub(crate) fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    pub(crate) fn switched_foreground(&self) -> bool {
        self.prev_fg != self.target
    }

    pub(crate) fn finish(mut self) -> Vec<String> {
        self.finished = true;
        let errs = self.restore_with(
            set_ime_open,
            |hwnd| unsafe { !hwnd.is_invalid() && IsWindow(Some(hwnd)).as_bool() },
            foreground_still_belongs_to,
            attach_and_focus_window,
        );
        self._mutex = None;
        errs
    }

    fn restore_with<FIme, FValid, FStillOurs, FFocus>(
        &self,
        set_ime: FIme,
        is_valid_win: FValid,
        still_ours: FStillOurs,
        focus_win: FFocus,
    ) -> Vec<String>
    where
        FIme: FnOnce(HWND, bool) -> bool,
        FValid: FnOnce(HWND) -> bool,
        FStillOurs: FnOnce(HWND, u32) -> bool,
        FFocus: FnOnce(HWND) -> AppResult<()>,
    {
        let mut errors = Vec::new();
        if self.ime_modified
            && let Some(was_open) = self.prev_ime
            && !set_ime(self.target, was_open)
        {
            errors.push(format!(
                "Failed to restore IME state (open={was_open}) on {}",
                format_hwnd(self.target.0 as isize)
            ));
        }
        // Only restore prior foreground if sticky focus is NOT active and the user has NOT
        // manually switched away to another app.
        if !self.keep_focus_on_finish
            && !self.prev_fg.is_invalid()
            && self.prev_fg != self.target
            && still_ours(self.target, self.target_pid)
            && is_valid_win(self.prev_fg)
            && let Err(err) = focus_win(self.prev_fg)
        {
            errors.push(format!(
                "Failed to restore prior foreground window {}: {}",
                format_hwnd(self.prev_fg.0 as isize),
                err
            ));
        }
        if self.switched_to_takeover
            && !is_emergency_stopped()
            && crate::platform::overlay::current_overlay_state()
                == crate::platform::overlay::OverlayVisualState::ForegroundTakeover
        {
            let next = if crate::platform::overlay::is_active_task() {
                crate::platform::overlay::OverlayVisualState::BackgroundActive
            } else {
                crate::platform::overlay::OverlayVisualState::Idle
            };
            crate::platform::overlay::set_overlay_state(next);
        }
        errors
    }
}

impl Drop for TakeoverGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.finished = true;
            let _ = self.restore_with(
                set_ime_open,
                |hwnd| unsafe { !hwnd.is_invalid() && IsWindow(Some(hwnd)).as_bool() },
                foreground_still_belongs_to,
                attach_and_focus_window,
            );
            self._mutex = None;
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct TurnCleanupReport {
    pub cleanup_errors: Vec<String>,
    pub auto_released: Vec<String>,
    pub cancel_unclean: bool,
}

struct ActiveFocusLease {
    guard: TakeoverGuard,
    last_used: Instant,
}

/// Turn-scoped input & foreground lease bound to a single `computer_exec` call.
///
/// Guarantees:
/// - Cross-process `Tier3ProcessMutex` stays locked for the exact lifetime of the foreground lease.
/// - Consecutive Tier 3 actions on the same app/popup keep focus without closing open popup menus.
/// - External user focus switch ends the lease cleanly with `foreground_lost` (never fights user).
/// - Idle lease expires after `MAX_FOCUS_LEASE_IDLE_MS` (5s) and before long non-input waits.
/// - Any `win_mouse(down)` button/modifier hold is capped at `MAX_MOUSE_HOLD_MS` (10s) and
///   100% auto-released at turn exit (sending suppressed `Esc` first on abnormal abort).
pub struct TurnInputLease {
    held_inputs: InputReleaseGuard,
    mouse_hold_started: Option<Instant>,
    mouse_hold_target_hwnd: Option<isize>,
    active_focus: Option<ActiveFocusLease>,
    keep_focus_on_normal_exit: bool,
}

impl Default for TurnInputLease {
    fn default() -> Self {
        Self::new()
    }
}

impl TurnInputLease {
    pub fn new() -> Self {
        Self {
            held_inputs: InputReleaseGuard::new(),
            mouse_hold_started: None,
            mouse_hold_target_hwnd: None,
            active_focus: None,
            keep_focus_on_normal_exit: false,
        }
    }

    /// Configures whether the turn's active foreground lease should keep focus on the target
    /// window upon normal turn completion (instead of restoring `prev_fg`). Abnormal exits
    /// (Esc emergency stop, timeout, cancellation) always release cleanly without sticky hold.
    pub fn set_keep_focus(&mut self, keep: bool) {
        self.keep_focus_on_normal_exit = keep;
        if let Some(ref mut lease) = self.active_focus {
            lease.guard.set_keep_focus(keep);
        }
    }

    pub fn keep_focus(&self) -> bool {
        self.keep_focus_on_normal_exit
    }

    pub fn held_inputs_mut(&mut self) -> &mut InputReleaseGuard {
        &mut self.held_inputs
    }

    pub fn held_inputs(&self) -> &InputReleaseGuard {
        &self.held_inputs
    }

    pub fn has_held_mouse(&self) -> bool {
        self.held_inputs.has_held_mouse()
    }

    pub fn mark_mouse_hold_started(&mut self, hwnd: isize) {
        if self.mouse_hold_started.is_none() {
            self.mouse_hold_started = Some(Instant::now());
        }
        self.mouse_hold_target_hwnd = Some(hwnd);
    }

    pub fn clear_mouse_hold_if_none(&mut self) {
        if !self.held_inputs.has_held_mouse() {
            self.mouse_hold_started = None;
            self.mouse_hold_target_hwnd = None;
        }
    }

    pub fn check_mouse_hold_timeout(&mut self, cleanup_sink: &mut Vec<String>) -> AppResult<()> {
        if let Some(started) = self.mouse_hold_started
            && self.held_inputs.has_held_mouse()
            && started.elapsed() >= Duration::from_millis(MAX_MOUSE_HOLD_MS)
        {
            let report = self.release_held_inputs_with_cancel(true);
            cleanup_sink.extend(report.cleanup_errors);
            return Err(AppError::timeout(format!(
                "win_mouse held input exceeded {}ms safety limit and was auto-released",
                MAX_MOUSE_HOLD_MS
            )));
        }
        Ok(())
    }

    pub fn release_focus_if_idle(&mut self, cleanup_sink: &mut Vec<String>) {
        if self.has_held_mouse() {
            return;
        }
        let expired = self.active_focus.as_ref().is_some_and(|l| {
            l.last_used.elapsed() >= Duration::from_millis(MAX_FOCUS_LEASE_IDLE_MS)
        });
        if expired {
            self.release_focus_lease(cleanup_sink);
        }
    }

    pub fn release_focus_before_long_wait(&mut self, cleanup_sink: &mut Vec<String>) {
        if !self.has_held_mouse() {
            self.release_focus_lease(cleanup_sink);
        }
    }

    pub fn release_focus_lease(&mut self, cleanup_sink: &mut Vec<String>) {
        if let Some(lease) = self.active_focus.take() {
            cleanup_sink.extend(lease.guard.finish());
        }
    }

    /// Acquires or extends the turn-scoped foreground lease + cross-process mutex for `target`.
    /// Returns `(switched_foreground, lease_elapsed_ms)` on success.
    pub(crate) fn acquire_or_extend_foreground(
        &mut self,
        target: HWND,
        force_ime_off: bool,
        deadline: Option<Instant>,
        cancel: Option<&CancelToken>,
        cleanup_sink: &mut Vec<String>,
    ) -> AppResult<bool> {
        self.release_focus_if_idle(cleanup_sink);
        let new_pid = window_pid(target.0 as isize);

        if let Some(ref mut lease) = self.active_focus {
            // While a Tier 3 mouse button is held down (e.g., cross-window drag from floating
            // window A onto main window B), NEVER switch foreground focus or drop the lease —
            // doing so sends WM_ACTIVATE/WM_CAPTURECHANGED and breaks active OS drags.
            if self.held_inputs.has_held_mouse() {
                lease.last_used = Instant::now();
                return Ok(false);
            }

            // Screen-only leases are not bound to a specific window; cleanly replace when a
            // subsequent action targets a specific window.
            if lease.guard.target.is_invalid() {
                let ended = self.active_focus.take().unwrap();
                cleanup_sink.extend(ended.guard.finish());
            } else {
                // Detect whether the user manually switched foreground away from our leased app.
                if !foreground_still_belongs_to(lease.guard.target, lease.guard.target_pid) {
                    let ended = self.active_focus.take().unwrap();
                    cleanup_sink.extend(ended.guard.finish());
                    return Err(AppError::guardrail(
                        "foreground_lost",
                        format!(
                            "Foreground focus was switched away from leased window {}; lease ended so user focus is not stolen",
                            format_hwnd(target.0 as isize)
                        ),
                    ));
                }

                let same_app = lease.guard.target == target
                    || (lease.guard.target_pid != 0 && lease.guard.target_pid == new_pid);
                if same_app {
                    if lease.guard.target != target && !is_non_activating_popup_window(target) {
                        // Switching to a sibling dialog of the same app while keeping prev_fg & mutex.
                        // Never force-activate transient popup menus (would collapse menus or leak SysShadow).
                        let _ = attach_and_focus_window(target);
                    }
                    if force_ime_off
                        && !lease.guard.ime_modified
                        && get_ime_open(target) != Some(false)
                    {
                        let _ = set_ime_open(target, false);
                    }
                    if self.keep_focus_on_normal_exit {
                        lease.guard.set_keep_focus(true);
                    }
                    lease.last_used = Instant::now();
                    return Ok(false);
                }

                // Switching to a different application: cleanly release old lease first.
                let ended = self.active_focus.take().unwrap();
                cleanup_sink.extend(ended.guard.finish());
            }
        }

        let mut guard = TakeoverGuard::enter_with_context(target, force_ime_off, deadline, cancel)?;
        guard.set_keep_focus(self.keep_focus_on_normal_exit);
        let switched = guard.switched_foreground();
        self.active_focus = Some(ActiveFocusLease {
            guard,
            last_used: Instant::now(),
        });
        Ok(switched)
    }

    /// Acquires or extends a screen-scoped Tier 3 mutex + overlay lease without stealing focus
    /// or interrupting an active drag.
    pub(crate) fn acquire_or_extend_screen(
        &mut self,
        deadline: Option<Instant>,
        cancel: Option<&CancelToken>,
        cleanup_sink: &mut Vec<String>,
    ) -> AppResult<()> {
        ensure_not_stopped_with_cancel(deadline, cancel)?;
        self.release_focus_if_idle(cleanup_sink);
        if let Some(ref mut lease) = self.active_focus {
            // Keep focus as-is after global screen clicks/drags instead of yanking back to prev_fg.
            lease.guard.set_keep_focus(true);
            lease.last_used = Instant::now();
            return Ok(());
        }
        let guard = TakeoverGuard::enter_screen_with_context(deadline, cancel)?;
        self.active_focus = Some(ActiveFocusLease {
            guard,
            last_used: Instant::now(),
        });
        Ok(())
    }

    fn send_cancel_escape_before_release(&self) {
        let Some(entry) = self.held_inputs.last_held_mouse() else {
            return;
        };
        let _esc_guard = EscSuppressionGuard::enter();
        match entry {
            HeldInputEntry::Tier3Mouse { .. } => {
                let _ = dispatch_send_input(&[
                    make_key_input(VK_ESCAPE, false),
                    make_key_input(VK_ESCAPE, true),
                ]);
                std::thread::sleep(Duration::from_millis(12));
            }
            HeldInputEntry::Tier2Mouse { hwnd, .. } => {
                let target_h = hwnd_from_isize(self.mouse_hold_target_hwnd.unwrap_or(hwnd));
                let scan = unsafe { MapVirtualKeyW(VK_ESCAPE.0 as u32, MAPVK_VK_TO_VSC) & 0xFF };
                let down_lp = LPARAM((1u32 | (scan << 16)) as i32 as isize);
                let up_lp = LPARAM((1u32 | (scan << 16) | (1 << 30) | (1 << 31)) as i32 as isize);
                unsafe {
                    let _ = PostMessageW(
                        Some(target_h),
                        WM_KEYDOWN,
                        WPARAM(VK_ESCAPE.0 as usize),
                        down_lp,
                    );
                    let _ = PostMessageW(
                        Some(target_h),
                        WM_KEYUP,
                        WPARAM(VK_ESCAPE.0 as usize),
                        up_lp,
                    );
                }
            }
            _ => {}
        }
    }

    fn release_held_inputs_with_cancel(&mut self, abnormal: bool) -> TurnCleanupReport {
        let mut report = TurnCleanupReport::default();
        if !self.held_inputs.is_empty() {
            report.auto_released = self.held_inputs.held_labels();
            if abnormal && self.held_inputs.has_held_mouse() {
                report.cancel_unclean = true;
                self.send_cancel_escape_before_release();
            }
            report.cleanup_errors.extend(self.held_inputs.release_all());
        }
        self.mouse_hold_started = None;
        self.mouse_hold_target_hwnd = None;
        report
    }

    /// Finalizes the turn: auto-releases any held mouse/modifier inputs (sending suppressed `Esc`
    /// first on abnormal abort) and releases any active foreground lease + cross-process mutex.
    /// On abnormal exit, sticky focus is cleared so prior foreground is restored cleanly.
    pub fn finish_turn(&mut self, abnormal: bool) -> TurnCleanupReport {
        let mut report = self.release_held_inputs_with_cancel(abnormal);
        if abnormal && let Some(ref mut lease) = self.active_focus {
            lease.guard.set_keep_focus(false);
        }
        self.release_focus_lease(&mut report.cleanup_errors);
        report
    }
}

impl Drop for TurnInputLease {
    fn drop(&mut self) {
        let _ = self.finish_turn(true);
    }
}

pub(crate) enum ForegroundSession {
    Standalone(TakeoverGuard),
    Leased {
        started: Instant,
        switched_foreground: bool,
    },
}

impl ForegroundSession {
    pub(crate) fn enter(
        target: HWND,
        force_ime_off: bool,
        deadline: Option<Instant>,
        cancel: Option<&CancelToken>,
        lease: Option<&mut TurnInputLease>,
        cleanup_sink: &mut Vec<String>,
    ) -> AppResult<Self> {
        if let Some(turn_lease) = lease {
            let started = Instant::now();
            let switched = turn_lease.acquire_or_extend_foreground(
                target,
                force_ime_off,
                deadline,
                cancel,
                cleanup_sink,
            )?;
            Ok(Self::Leased {
                started,
                switched_foreground: switched,
            })
        } else {
            let guard = TakeoverGuard::enter_with_context(target, force_ime_off, deadline, cancel)?;
            Ok(Self::Standalone(guard))
        }
    }

    pub(crate) fn enter_screen(
        deadline: Option<Instant>,
        cancel: Option<&CancelToken>,
        lease: Option<&mut TurnInputLease>,
        cleanup_sink: &mut Vec<String>,
    ) -> AppResult<Self> {
        if let Some(turn_lease) = lease {
            let started = Instant::now();
            turn_lease.acquire_or_extend_screen(deadline, cancel, cleanup_sink)?;
            Ok(Self::Leased {
                started,
                switched_foreground: false,
            })
        } else {
            let guard = TakeoverGuard::enter_screen_with_context(deadline, cancel)?;
            Ok(Self::Standalone(guard))
        }
    }

    pub(crate) fn switched_foreground(&self) -> bool {
        match self {
            Self::Standalone(g) => g.switched_foreground(),
            Self::Leased {
                switched_foreground,
                ..
            } => *switched_foreground,
        }
    }

    pub(crate) fn elapsed_ms(&self) -> u64 {
        match self {
            Self::Standalone(g) => g.elapsed_ms(),
            Self::Leased { started, .. } => started.elapsed().as_millis() as u64,
        }
    }

    pub(crate) fn finish(self) -> Vec<String> {
        match self {
            Self::Standalone(g) => g.finish(),
            Self::Leased { .. } => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::c_void;

    #[test]
    fn esc_suppression_guard_prevents_self_triggering() {
        let _lock = crate::platform::overlay::acquire_global_state_test_lock();
        let _ = reset_emergency_stop();
        assert!(!is_emergency_stopped());
        assert!(!is_esc_suppressed());

        {
            let _guard = EscSuppressionGuard::enter();
            assert!(is_esc_suppressed());
            // Even while suppressed, check_esc_key must return false.
            assert!(!check_esc_key());
            assert!(!is_emergency_stopped());
        }
        // Post-drop drain window remains suppressed briefly.
        assert!(is_esc_suppressed());

        // Reset clears emergency stop flag cleanly.
        EMERGENCY_STOP.store(true, Ordering::Release);
        assert!(is_emergency_stopped());
        assert!(reset_emergency_stop());
        assert!(!is_emergency_stopped());
        set_esc_suppressed_override(false);
    }

    #[test]
    fn nested_esc_suppression_guards_preserve_depth_until_outer_drops() {
        let _lock = crate::platform::overlay::acquire_global_state_test_lock();
        set_esc_suppressed_override(false);
        assert_eq!(SUPPRESS_ESC_DEPTH.load(Ordering::Acquire), 0);
        assert!(!is_esc_suppressed());

        let outer = EscSuppressionGuard::enter();
        assert_eq!(SUPPRESS_ESC_DEPTH.load(Ordering::Acquire), 1);
        assert!(is_esc_suppressed());

        {
            let inner = EscSuppressionGuard::enter();
            assert_eq!(SUPPRESS_ESC_DEPTH.load(Ordering::Acquire), 2);
            assert!(is_esc_suppressed());
            drop(inner);
        }

        // After inner drops, depth must remain > 0 and suppression stays active.
        assert_eq!(SUPPRESS_ESC_DEPTH.load(Ordering::Acquire), 1);
        assert!(is_esc_suppressed());

        drop(outer);
        assert_eq!(SUPPRESS_ESC_DEPTH.load(Ordering::Acquire), 0);
        set_esc_suppressed_override(false);
    }

    #[test]
    fn takeover_guard_finish_only_restores_modified_ime_and_records_errors() {
        let target = HWND(0x1000 as *mut c_void);
        let prev_fg = HWND(0x2000 as *mut c_void);

        // Case 1: ime_modified == false -> set_ime MUST NOT be called; focus error is recorded.
        let mut guard1 = TakeoverGuard {
            target,
            target_pid: 42,
            prev_fg,
            prev_ime: Some(false),
            ime_modified: false,
            switched_to_takeover: false,
            keep_focus_on_finish: false,
            started: Instant::now(),
            finished: true, // prevent Drop from running Win32 restore on dummy HWNDs
            _mutex: None,
        };
        let mut ime_called = false;
        let errs1 = guard1.restore_with(
            |_, _| {
                ime_called = true;
                false
            },
            |_| true,
            |_, _| true,
            |_| Err(AppError::guardrail("foreground_lock_failed", "locked")),
        );
        assert!(
            !ime_called,
            "IME must not be restored when ime_modified == false"
        );
        assert_eq!(errs1.len(), 1);
        assert!(errs1[0].contains("foreground_lock_failed"));

        // Case 2: ime_modified == true and both IME + focus restore fail -> both errors returned.
        guard1.ime_modified = true;
        guard1.prev_ime = Some(true);
        let errs2 = guard1.restore_with(
            |_, _| {
                ime_called = true;
                false
            },
            |_| true,
            |_, _| true,
            |_| Err(AppError::guardrail("foreground_lock_failed", "locked")),
        );
        assert!(ime_called);
        assert_eq!(errs2.len(), 2);
        assert!(errs2[0].contains("Failed to restore IME state"));
        assert!(errs2[1].contains("Failed to restore prior foreground window"));

        // Case 3: User switched away to another app (still_ours == false) -> focus MUST NOT be restored.
        let mut focus_called = false;
        guard1.ime_modified = false;
        let errs3 = guard1.restore_with(
            |_, _| true,
            |_| true,
            |_, _| false,
            |_| {
                focus_called = true;
                Ok(())
            },
        );
        assert!(!focus_called, "Must not steal user's newly focused window");
        assert!(errs3.is_empty());

        // Case 4: Sticky focus active (keep_focus_on_finish == true) -> focus MUST NOT be restored
        // to prev_fg, while IME restore still runs if modified.
        let mut sticky_focus_called = false;
        let mut sticky_ime_called = false;
        guard1.keep_focus_on_finish = true;
        guard1.ime_modified = true;
        guard1.prev_ime = Some(true);
        let errs4 = guard1.restore_with(
            |_, _| {
                sticky_ime_called = true;
                true
            },
            |_| true,
            |_, _| true,
            |_| {
                sticky_focus_called = true;
                Ok(())
            },
        );
        assert!(
            !sticky_focus_called,
            "Sticky focus must keep target window focused on normal turn exit"
        );
        assert!(sticky_ime_called, "Modified IME must still be restored");
        assert!(errs4.is_empty());
    }

    #[test]
    fn adaptive_foreground_session_prefs_lifecycle_without_class_allowlist() {
        let mut prefs = SessionInputPrefs::new();
        // Every window starts in Auto (no hardcoded app/class allowlists).
        assert_eq!(
            prefs.resolve_auto_mode_with_pid(0x100, 10, false),
            (InputMode::Auto, false)
        );
        assert_eq!(
            prefs.resolve_auto_mode_with_pid(0x200, 20, false),
            (InputMode::Auto, false)
        );
        assert!(!prefs.should_keep_focus_with_pid(0x100, 10));

        // Dynamic verify_region fallback teaches any window generically and enables sticky focus.
        prefs.record_foreground_fallback_with_pid(0x200, 20);
        assert_eq!(
            prefs.resolve_auto_mode_with_pid(0x200, 20, false),
            (InputMode::Foreground, true)
        );
        assert!(prefs.should_keep_focus_with_pid(0x200, 20));
        // Sibling windows of the same PID inherit sticky focus.
        assert!(prefs.should_keep_focus_with_pid(0x201, 20));

        // --no-foreground suppresses auto-escalation completely.
        assert_eq!(
            prefs.resolve_auto_mode_with_pid(0x200, 20, true),
            (InputMode::Auto, false)
        );

        // Recycled HWND with a new PID invalidates stale cache entry.
        prefs.record_foreground_fallback_with_pid(0x300, 30);
        assert_eq!(
            prefs.resolve_auto_mode_with_pid(0x300, 30, false),
            (InputMode::Foreground, true)
        );
        assert_eq!(
            prefs.resolve_auto_mode_with_pid(0x300, 99, false),
            (InputMode::Auto, false)
        );
        assert!(!prefs.should_keep_focus_with_pid(0x300, 99));

        // Explicit release via sticky=false clears sticky focus for that PID.
        prefs.set_sticky_focus_with_pid(0x200, 20, false);
        assert!(!prefs.should_keep_focus_with_pid(0x200, 20));
        assert!(!prefs.should_keep_focus_with_pid(0x201, 20));

        // Releasing sticky focus on an already-closed window (live pid=0) still clears
        // its recorded entry AND sibling sticky entries of its previously stored PID.
        prefs.set_sticky_focus_with_pid(0x300, 30, true);
        prefs.set_sticky_focus_with_pid(0x301, 30, true);
        prefs.set_sticky_focus_with_pid(0x300, 0, false);
        assert!(!prefs.should_keep_focus_with_pid(0x300, 30));
        assert!(!prefs.should_keep_focus_with_pid(0x301, 30));

        // Automatic pruning drops closed (pid=0) and PID-recycled HWNDs while keeping live ones.
        prefs.record_foreground_fallback_with_pid(0x400, 40); // live
        prefs.record_foreground_fallback_with_pid(0x401, 41); // closed -> pid 0
        prefs.record_foreground_fallback_with_pid(0x402, 42); // recycled -> pid 99
        prefs.prune_closed_windows_with(|h| match h {
            0x400 => 40,
            0x402 => 99,
            _ => 0,
        });
        assert!(prefs.should_keep_focus_with_pid(0x400, 40));
        assert!(!prefs.should_keep_focus_with_pid(0x401, 41));
        assert!(!prefs.should_keep_focus_with_pid(0x402, 42));
        assert!(!prefs.should_keep_focus_with_pid(0x402, 99));
    }

    #[test]
    fn tier3_named_mutex_serializes_contenders_and_recovers_abandoned() {
        let name = format!(
            "Local\\wcu-test-mutex-{}-{}",
            std::process::id(),
            now_epoch_ms()
        );
        let name_c1 = name.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        // Thread 1 acquires mutex and holds it until signaled.
        let t1 = std::thread::spawn(move || {
            let _m = Tier3ProcessMutex::acquire_named(&name_c1, 500, None, None).unwrap();
            let _ = locked_tx.send(());
            let _ = release_rx.recv();
        });
        locked_rx.recv().unwrap();

        // Main thread trying with short timeout gets desktop_input_busy.
        let busy = Tier3ProcessMutex::acquire_named(&name, 80, None, None).unwrap_err();
        assert_eq!(busy.code, "desktop_input_busy");

        let _ = release_tx.send(());
        t1.join().unwrap();

        // Now mutex is free -> acquire succeeds.
        let m2 = Tier3ProcessMutex::acquire_named(&name, 500, None, None).unwrap();
        assert!(!m2.recovered_abandoned());
        drop(m2);

        // Simulate crashed/abandoned owner (acquire raw Win32 handle on worker thread and exit without ReleaseMutex).
        let name_c2 = name.clone();
        let t2 = std::thread::spawn(move || {
            let wide = HSTRING::from(name_c2.as_str());
            let h = unsafe { CreateMutexW(None, false, &wide).unwrap() };
            let r = unsafe { WaitForSingleObject(h, 500) };
            assert_eq!(r, WAIT_OBJECT_0);
            // Intentionally leak handle without ReleaseMutex so OS signals WAIT_ABANDONED when thread exits!
        });
        t2.join().unwrap();

        let recovered = Tier3ProcessMutex::acquire_named(&name, 500, None, None).unwrap();
        assert!(
            recovered.recovered_abandoned(),
            "Expected WAIT_ABANDONED recovery after owner thread died"
        );
    }

    #[test]
    fn focus_never_resurrects_hidden_popup_or_leaks_sysshadow_onto_worker_thread() {
        use std::mem::size_of;
        use std::sync::mpsc;
        use windows::Win32::Foundation::{HINSTANCE, LRESULT};
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CS_SAVEBITS, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
            EnumThreadWindows, GetMessageW, MSG, RegisterClassExW, TranslateMessage, WNDCLASSEXW,
            WS_VISIBLE,
        };
        use windows::core::{BOOL, w};

        unsafe extern "system" fn popup_proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        unsafe extern "system" fn count_sysshadow_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let count = unsafe { &mut *(lparam.0 as *mut usize) };
            if get_class_name_string(hwnd).eq_ignore_ascii_case("SysShadow") {
                *count += 1;
            }
            BOOL(1)
        }

        let (tx, rx) = mpsc::channel::<(isize, isize, u32)>();
        let ui_thread = std::thread::spawn(move || unsafe {
            let hinst = GetModuleHandleW(None)
                .map(|m| HINSTANCE(m.0))
                .unwrap_or_default();
            let cls = w!("WcuTestDropShadowPopup");
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: CS_DROPSHADOW | CS_SAVEBITS,
                lpfnWndProc: Some(popup_proc),
                hInstance: hinst,
                lpszClassName: cls,
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);

            // Hidden CS_DROPSHADOW popup (simulates a Qt QMenu that already closed).
            let hidden_popup = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                cls,
                w!("HiddenPanels"),
                WS_POPUP,
                -4000,
                -4000,
                160,
                200,
                None,
                None,
                Some(hinst),
                None,
            )
            .unwrap();
            // Visible CS_DROPSHADOW popup (off-screen so it does not disturb desktop).
            let visible_popup = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                cls,
                w!("VisiblePanels"),
                WS_POPUP | WS_VISIBLE,
                -4200,
                -4200,
                160,
                200,
                None,
                None,
                Some(hinst),
                None,
            )
            .unwrap();

            let ui_tid = GetCurrentThreadId();
            let _ = tx.send((hidden_popup.0 as isize, visible_popup.0 as isize, ui_tid));

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
            let _ = DestroyWindow(hidden_popup);
            let _ = DestroyWindow(visible_popup);
        });

        let (hidden_raw, visible_raw, ui_tid) = rx.recv().unwrap();

        // Run focus attempts from a separate message-loop-less worker thread (like MCP worker).
        let worker = std::thread::spawn(move || {
            let hidden_h = hwnd_from_isize(hidden_raw);
            let visible_h = hwnd_from_isize(visible_raw);
            assert!(is_non_activating_popup_window(hidden_h));
            assert!(is_non_activating_popup_window(visible_h));
            assert!(
                !try_focus_window_hardened(hidden_h),
                "Hidden popup must not be focused or resurrected"
            );
            let _ = try_focus_window_hardened(visible_h);

            // Hidden popup must STILL be invisible.
            assert!(
                !unsafe { IsWindowVisible(hidden_h).as_bool() },
                "Hidden CS_DROPSHADOW popup was resurrected!"
            );

            // Calling worker thread MUST own zero SysShadow windows.
            let mut shadow_count: usize = 0;
            let worker_tid = unsafe { GetCurrentThreadId() };
            let _ = unsafe {
                EnumThreadWindows(
                    worker_tid,
                    Some(count_sysshadow_cb),
                    LPARAM(&mut shadow_count as *mut usize as isize),
                )
            };
            assert_eq!(
                shadow_count, 0,
                "Worker thread leaked {shadow_count} SysShadow HWND(s)!"
            );
        });
        worker.join().unwrap();

        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                ui_tid,
                windows::Win32::UI::WindowsAndMessaging::WM_QUIT,
                WPARAM(0),
                LPARAM(0),
            );
        }
        let _ = ui_thread.join();
    }
}
