use crate::error::{AppError, AppResult};
use crate::platform::window::{get_ime_open, set_ime_open};
use crate::types::{CancelToken, format_hwnd};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, INPUT, SendInput, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, BringWindowToTop, GetForegroundWindow,
    GetWindowThreadProcessId, HWND_TOP, IsWindow, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
    SetForegroundWindow, SetWindowPos, SwitchToThisWindow,
};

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

/// Best-effort Win32 foreground focus acquisition hardened against `ForegroundLockTimeout`
/// and transient focus transitions without synthesizing real keyboard keys (e.g. `VK_MENU`).
pub(crate) fn try_focus_window_hardened(target: HWND) -> bool {
    unsafe {
        if GetForegroundWindow() == target {
            return true;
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
            let _ = SetWindowPos(
                target,
                Some(HWND_TOP),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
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

            if attempt >= 1 {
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

/// RAII guard for Tier 3 Fast Foreground Takeover: brings `target` to foreground,
/// optionally disables IME, and restores prior foreground window & IME state via `finish()`
/// (with `Drop` as a panic/early-return safety net).
pub(crate) struct TakeoverGuard {
    target: HWND,
    prev_fg: HWND,
    prev_ime: Option<bool>,
    ime_modified: bool,
    switched_to_takeover: bool,
    started: Instant,
    finished: bool,
}

impl TakeoverGuard {
    pub(crate) fn enter(target: HWND, force_ime_off: bool) -> AppResult<Self> {
        let started = Instant::now();
        let prev_fg = unsafe { GetForegroundWindow() };
        let prev_ime = get_ime_open(target);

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
            prev_fg,
            prev_ime,
            ime_modified,
            switched_to_takeover,
            started,
            finished: false,
        })
    }

    pub(crate) fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    pub(crate) fn switched_foreground(&self) -> bool {
        self.prev_fg != self.target
    }

    pub(crate) fn finish(mut self) -> Vec<String> {
        self.finished = true;
        self.restore_with(
            set_ime_open,
            |hwnd| unsafe { !hwnd.is_invalid() && IsWindow(Some(hwnd)).as_bool() },
            attach_and_focus_window,
        )
    }

    fn restore_with<FIme, FValid, FFocus>(
        &self,
        set_ime: FIme,
        is_valid_win: FValid,
        focus_win: FFocus,
    ) -> Vec<String>
    where
        FIme: FnOnce(HWND, bool) -> bool,
        FValid: FnOnce(HWND) -> bool,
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
        if !self.prev_fg.is_invalid()
            && self.prev_fg != self.target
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
                attach_and_focus_window,
            );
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
            prev_fg,
            prev_ime: Some(false),
            ime_modified: false,
            switched_to_takeover: false,
            started: Instant::now(),
            finished: true, // prevent Drop from running Win32 restore on dummy HWNDs
        };
        let mut ime_called = false;
        let errs1 = guard1.restore_with(
            |_, _| {
                ime_called = true;
                false
            },
            |_| true,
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
            |_| Err(AppError::guardrail("foreground_lock_failed", "locked")),
        );
        assert!(ime_called);
        assert_eq!(errs2.len(), 2);
        assert!(errs2[0].contains("Failed to restore IME state"));
        assert!(errs2[1].contains("Failed to restore prior foreground window"));
    }
}
