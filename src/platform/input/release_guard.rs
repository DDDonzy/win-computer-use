use crate::platform::input::keys::{
    MouseButton, button_msgs, is_alt_vk, make_key_input, make_mouse_input, make_unicode_input,
    sendinput_mouse_flags,
};
use crate::platform::input::takeover::{EscSuppressionGuard, dispatch_send_input};
use crate::platform::window::hwnd_from_isize;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MAPVK_VK_TO_VSC, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_VIRTUALDESK, MapVirtualKeyW, VIRTUAL_KEY,
    VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_KEYUP, WM_SYSKEYUP};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldInputEntry {
    Tier2Mouse {
        hwnd: isize,
        button: MouseButton,
        cx: i32,
        cy: i32,
    },
    Tier3Mouse {
        button: MouseButton,
        nx: i32,
        ny: i32,
    },
    Tier2Key {
        hwnd: isize,
        vk: u16,
    },
    Tier3Key {
        vk: u16,
    },
    Tier3Unicode {
        code_unit: u16,
    },
}

type ReleaseHandler = fn(&HeldInputEntry) -> Result<(), String>;

fn default_release_entry(entry: &HeldInputEntry) -> Result<(), String> {
    match *entry {
        HeldInputEntry::Tier2Mouse {
            hwnd,
            button,
            cx,
            cy,
        } => {
            let (_, up_msg, _) = button_msgs(button);
            let lo = (cx as i16 as u16) as usize;
            let hi = (cy as i16 as u16) as usize;
            let lp = LPARAM((lo | (hi << 16)) as isize);
            unsafe {
                PostMessageW(Some(hwnd_from_isize(hwnd)), up_msg, WPARAM(0), lp)
                    .map_err(|e| format!("Tier 2 mouse release failed: {e}"))
            }
        }
        HeldInputEntry::Tier3Mouse { button, nx, ny } => {
            let (_, up_flag) = sendinput_mouse_flags(button);
            let ev = make_mouse_input(
                nx,
                ny,
                0,
                up_flag | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            );
            dispatch_send_input(&[ev]).map(|_| ()).map_err(|f| {
                format!(
                    "Tier 3 mouse release failed (sent {}/{}): {}",
                    f.sent, f.expected, f.error
                )
            })
        }
        HeldInputEntry::Tier2Key { hwnd, vk } => {
            let vk_typed = VIRTUAL_KEY(vk);
            let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) & 0xFF };
            let mut lparam_bits: u32 = 1 | (scan << 16) | (1 << 30) | (1 << 31);
            if crate::platform::input::keys::is_extended_vk(vk_typed) {
                lparam_bits |= 1 << 24;
            }
            let up_msg = if is_alt_vk(vk_typed) {
                WM_SYSKEYUP
            } else {
                WM_KEYUP
            };
            unsafe {
                PostMessageW(
                    Some(hwnd_from_isize(hwnd)),
                    up_msg,
                    WPARAM(vk as usize),
                    LPARAM(lparam_bits as i32 as isize),
                )
                .map_err(|e| format!("Tier 2 key release (vk={vk}) failed: {e}"))
            }
        }
        HeldInputEntry::Tier3Key { vk } => {
            let _esc_guard = if vk == VK_ESCAPE.0 {
                Some(EscSuppressionGuard::enter())
            } else {
                None
            };
            let ev = make_key_input(VIRTUAL_KEY(vk), true);
            dispatch_send_input(&[ev]).map(|_| ()).map_err(|f| {
                format!(
                    "Tier 3 key release (vk={vk}) failed (sent {}/{}): {}",
                    f.sent, f.expected, f.error
                )
            })
        }
        HeldInputEntry::Tier3Unicode { code_unit } => {
            let ev = make_unicode_input(code_unit, true);
            dispatch_send_input(&[ev]).map(|_| ()).map_err(|f| {
                format!(
                    "Tier 3 unicode release (u+0x{code_unit:04x}) failed (sent {}/{}): {}",
                    f.sent, f.expected, f.error
                )
            })
        }
    }
}

/// RAII LIFO guard that tracks only inputs actually pressed during an action and releases
/// any remaining held inputs in reverse order along their original tier/path, ignoring
/// `emergency_stop` and `CancelToken`.
pub struct InputReleaseGuard {
    held: Vec<HeldInputEntry>,
    dispatcher: ReleaseHandler,
    switched_to_takeover: bool,
}

impl Default for InputReleaseGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl InputReleaseGuard {
    pub fn new() -> Self {
        Self {
            held: Vec::new(),
            dispatcher: default_release_entry,
            switched_to_takeover: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_dispatcher(dispatcher: ReleaseHandler) -> Self {
        Self {
            held: Vec::new(),
            dispatcher,
            switched_to_takeover: false,
        }
    }

    fn ensure_takeover_overlay(&mut self) {
        if !self.switched_to_takeover
            && crate::platform::overlay::is_active_task()
            && crate::platform::overlay::current_overlay_state()
                == crate::platform::overlay::OverlayVisualState::BackgroundActive
        {
            crate::platform::overlay::set_overlay_state(
                crate::platform::overlay::OverlayVisualState::ForegroundTakeover,
            );
            self.switched_to_takeover = true;
        }
    }

    pub fn pending_len(&self) -> usize {
        self.held.len()
    }

    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    pub fn has_held_mouse(&self) -> bool {
        self.held.iter().any(|e| {
            matches!(
                e,
                HeldInputEntry::Tier2Mouse { .. } | HeldInputEntry::Tier3Mouse { .. }
            )
        })
    }

    pub fn held_mouse_entry(&self, button: MouseButton) -> Option<HeldInputEntry> {
        self.held
            .iter()
            .rev()
            .find(|e| {
                matches!(
                    e,
                    HeldInputEntry::Tier2Mouse { button: b, .. }
                        | HeldInputEntry::Tier3Mouse { button: b, .. }
                        if *b == button
                )
            })
            .copied()
    }

    pub fn last_held_mouse(&self) -> Option<HeldInputEntry> {
        self.held
            .iter()
            .rev()
            .find(|e| {
                matches!(
                    e,
                    HeldInputEntry::Tier2Mouse { .. } | HeldInputEntry::Tier3Mouse { .. }
                )
            })
            .copied()
    }

    pub fn held_tier2_mod_vks(&self) -> Vec<VIRTUAL_KEY> {
        self.held
            .iter()
            .filter_map(|e| match *e {
                HeldInputEntry::Tier2Key { vk, .. } => Some(VIRTUAL_KEY(vk)),
                _ => None,
            })
            .collect()
    }

    pub fn update_held_mouse_pos(&mut self, button: MouseButton, x: i32, y: i32) {
        for entry in self.held.iter_mut().rev() {
            match entry {
                HeldInputEntry::Tier2Mouse {
                    button: b, cx, cy, ..
                } if *b == button => {
                    *cx = x;
                    *cy = y;
                    break;
                }
                HeldInputEntry::Tier3Mouse {
                    button: b, nx, ny, ..
                } if *b == button => {
                    *nx = x;
                    *ny = y;
                    break;
                }
                _ => {}
            }
        }
    }

    pub fn held_labels(&self) -> Vec<String> {
        self.held
            .iter()
            .rev()
            .map(|e| match *e {
                HeldInputEntry::Tier2Mouse { button, .. }
                | HeldInputEntry::Tier3Mouse { button, .. } => match button {
                    MouseButton::Left => "mouse_left".to_string(),
                    MouseButton::Right => "mouse_right".to_string(),
                    MouseButton::Middle => "mouse_middle".to_string(),
                },
                HeldInputEntry::Tier2Key { vk, .. } | HeldInputEntry::Tier3Key { vk } => match vk {
                    0x11 | 0xA2 | 0xA3 => "key_ctrl".to_string(),
                    0x10 | 0xA0 | 0xA1 => "key_shift".to_string(),
                    0x12 | 0xA4 | 0xA5 => "key_alt".to_string(),
                    0x5B | 0x5C => "key_win".to_string(),
                    other => format!("key_0x{other:02x}"),
                },
                HeldInputEntry::Tier3Unicode { code_unit } => {
                    format!("unicode_0x{code_unit:04x}")
                }
            })
            .collect()
    }

    pub fn record_tier2_mouse(&mut self, hwnd: isize, button: MouseButton, cx: i32, cy: i32) {
        self.held.push(HeldInputEntry::Tier2Mouse {
            hwnd,
            button,
            cx,
            cy,
        });
    }

    pub fn record_tier3_mouse(&mut self, button: MouseButton, nx: i32, ny: i32) {
        self.ensure_takeover_overlay();
        self.held
            .push(HeldInputEntry::Tier3Mouse { button, nx, ny });
    }

    pub fn record_tier2_key(&mut self, hwnd: isize, vk: u16) {
        self.held.push(HeldInputEntry::Tier2Key { hwnd, vk });
    }

    pub fn record_tier3_key(&mut self, vk: u16) {
        self.ensure_takeover_overlay();
        self.held.push(HeldInputEntry::Tier3Key { vk });
    }

    pub fn record_tier3_unicode(&mut self, code_unit: u16) {
        self.ensure_takeover_overlay();
        self.held.push(HeldInputEntry::Tier3Unicode { code_unit });
    }

    pub fn mark_mouse_released(&mut self, button: MouseButton) {
        if let Some(pos) = self.held.iter().rposition(|e| {
            matches!(
                e,
                HeldInputEntry::Tier2Mouse { button: b, .. }
                    | HeldInputEntry::Tier3Mouse { button: b, .. }
                    if *b == button
            )
        }) {
            self.held.remove(pos);
        }
    }

    pub fn mark_key_released(&mut self, vk: u16) {
        if let Some(pos) = self.held.iter().rposition(|e| {
            matches!(
                e,
                HeldInputEntry::Tier2Key { vk: k, .. }
                    | HeldInputEntry::Tier3Key { vk: k }
                    if *k == vk
            )
        }) {
            self.held.remove(pos);
        }
    }

    pub fn mark_unicode_released(&mut self, code_unit: u16) {
        if let Some(pos) = self.held.iter().rposition(
            |e| matches!(e, HeldInputEntry::Tier3Unicode { code_unit: u } if *u == code_unit),
        ) {
            self.held.remove(pos);
        }
    }

    /// Releases all remaining held inputs in strict LIFO reverse order along their original
    /// tier/path, ignoring `emergency_stop` and `CancelToken`. Returns any cleanup errors.
    pub fn release_all(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        while let Some(entry) = self.held.pop() {
            if let Err(err) = (self.dispatcher)(&entry) {
                errors.push(err);
            }
        }
        if self.switched_to_takeover {
            self.switched_to_takeover = false;
            if !crate::platform::input::takeover::is_emergency_stopped()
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
        }
        errors
    }
}

impl Drop for InputReleaseGuard {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::input::takeover::{is_emergency_stopped, reset_emergency_stop};
    use std::cell::RefCell;
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_CONTROL, VK_SHIFT};

    thread_local! {
        static RECORDED_RELEASES: RefCell<Vec<HeldInputEntry>> = const { RefCell::new(Vec::new()) };
        static FAIL_ON_KEY: RefCell<Option<u16>> = const { RefCell::new(None) };
    }

    fn mock_release(entry: &HeldInputEntry) -> Result<(), String> {
        RECORDED_RELEASES.with(|cell| cell.borrow_mut().push(*entry));
        if let HeldInputEntry::Tier3Key { vk } = *entry {
            let should_fail = FAIL_ON_KEY.with(|f| *f.borrow() == Some(vk));
            if should_fail {
                return Err(format!("mock release failure for vk={vk}"));
            }
        }
        Ok(())
    }

    #[test]
    fn lifo_release_ignores_emergency_stop_and_surfaces_cleanup_errors() {
        let _lock = crate::platform::overlay::acquire_global_state_test_lock();
        RECORDED_RELEASES.with(|c| c.borrow_mut().clear());
        FAIL_ON_KEY.with(|f| *f.borrow_mut() = Some(VK_SHIFT.0));

        // Simulate active emergency stop before releasing.
        let _ = reset_emergency_stop();
        crate::platform::input::takeover::set_emergency_stop_flag(true);
        assert!(is_emergency_stopped());

        let mut guard = InputReleaseGuard::with_dispatcher(mock_release);
        guard.record_tier3_key(VK_CONTROL.0);
        guard.record_tier3_key(VK_SHIFT.0);
        guard.record_tier2_mouse(0x1234, MouseButton::Left, 10, 20);
        guard.record_tier3_unicode(0x0041);

        // Normal release of mouse removes only that entry.
        guard.mark_mouse_released(MouseButton::Left);
        assert_eq!(guard.pending_len(), 3);

        let errors = guard.release_all();
        assert_eq!(guard.pending_len(), 0);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("mock release failure"));

        // Must have released remaining entries in reverse LIFO order: Unicode('A'), Shift, Ctrl.
        let released = RECORDED_RELEASES.with(|c| c.borrow().clone());
        assert_eq!(
            released,
            vec![
                HeldInputEntry::Tier3Unicode { code_unit: 0x0041 },
                HeldInputEntry::Tier3Key { vk: VK_SHIFT.0 },
                HeldInputEntry::Tier3Key { vk: VK_CONTROL.0 },
            ]
        );

        let _ = reset_emergency_stop();
        FAIL_ON_KEY.with(|f| *f.borrow_mut() = None);
    }

    #[test]
    fn partial_unicode_odd_sent_registers_single_unpaired_unit() {
        RECORDED_RELEASES.with(|c| c.borrow_mut().clear());
        FAIL_ON_KEY.with(|f| *f.borrow_mut() = None);

        let units: Vec<u16> = "AB".encode_utf16().collect();
        // Suppose SendInput returned sent = 3 out of 4 ([A_down, A_up, B_down, B_up]).
        let sent = 3usize;
        let mut guard = InputReleaseGuard::with_dispatcher(mock_release);
        if sent % 2 == 1 {
            guard.record_tier3_unicode(units[sent / 2]);
        }
        let errors = guard.release_all();
        assert!(errors.is_empty());
        let released = RECORDED_RELEASES.with(|c| c.borrow().clone());
        assert_eq!(
            released,
            vec![HeldInputEntry::Tier3Unicode {
                code_unit: units[1]
            }]
        );
    }
}
