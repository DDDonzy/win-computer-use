use crate::error::{AppError, AppResult};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEINPUT, MapVirtualKeyW, VIRTUAL_KEY, VK_ADD,
    VK_BACK, VK_CAPITAL, VK_CONTROL, VK_DECIMAL, VK_DELETE, VK_DIVIDE, VK_DOWN, VK_END, VK_ESCAPE,
    VK_F1, VK_F2, VK_F3, VK_F4, VK_F5, VK_F6, VK_F7, VK_F8, VK_F9, VK_F10, VK_F11, VK_F12, VK_F13,
    VK_F14, VK_F15, VK_F16, VK_F17, VK_F18, VK_F19, VK_F20, VK_F21, VK_F22, VK_F23, VK_F24,
    VK_HOME, VK_INSERT, VK_LCONTROL, VK_LEFT, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_MULTIPLY,
    VK_NEXT, VK_NUMLOCK, VK_OEM_1, VK_OEM_2, VK_OEM_3, VK_OEM_4, VK_OEM_5, VK_OEM_6, VK_OEM_7,
    VK_OEM_COMMA, VK_OEM_MINUS, VK_OEM_PERIOD, VK_OEM_PLUS, VK_PAUSE, VK_PRIOR, VK_RCONTROL,
    VK_RETURN, VK_RIGHT, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SCROLL, VK_SHIFT, VK_SNAPSHOT, VK_SPACE,
    VK_SUBTRACT, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDBLCLK, WM_MBUTTONDOWN, WM_MBUTTONUP,
    WM_RBUTTONDBLCLK, WM_RBUTTONDOWN, WM_RBUTTONUP,
};

const MK_LBUTTON_FLAG: usize = 0x0001;
const MK_RBUTTON_FLAG: usize = 0x0002;
const MK_SHIFT_FLAG: usize = 0x0004;
const MK_CONTROL_FLAG: usize = 0x0008;
const MK_MBUTTON_FLAG: usize = 0x0010;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

pub fn parse_mouse_button(raw: &str) -> AppResult<MouseButton> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "left" | "l" => Ok(MouseButton::Left),
        "right" | "r" => Ok(MouseButton::Right),
        "middle" | "m" => Ok(MouseButton::Middle),
        other => Err(AppError::invalid_arg(format!(
            "Invalid mouse button '{other}'; expected 'left', 'right', or 'middle'"
        ))),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    Auto,
    Background,
    Foreground,
}

pub fn parse_input_mode(raw: &str) -> AppResult<InputMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => Ok(InputMode::Auto),
        "background" | "bg" => Ok(InputMode::Background),
        "foreground" | "fg" | "takeover" => Ok(InputMode::Foreground),
        other => Err(AppError::invalid_arg(format!(
            "Invalid input mode '{other}'; expected 'auto', 'background', or 'foreground'"
        ))),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedKeyChord {
    pub modifiers: Vec<VIRTUAL_KEY>,
    pub key: VIRTUAL_KEY,
}

impl ParsedKeyChord {
    pub fn has_modifiers(&self) -> bool {
        !self.modifiers.is_empty()
    }

    pub fn includes_escape(&self) -> bool {
        self.key == VK_ESCAPE || self.modifiers.contains(&VK_ESCAPE)
    }
}

pub fn is_extended_vk(vk: VIRTUAL_KEY) -> bool {
    matches!(
        vk,
        VK_INSERT
            | VK_DELETE
            | VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
            | VK_LEFT
            | VK_RIGHT
            | VK_UP
            | VK_DOWN
            | VK_RCONTROL
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
            | VK_DIVIDE
            | VK_NUMLOCK
            | VK_SNAPSHOT
    )
}

pub fn parse_single_vk(token: &str) -> AppResult<VIRTUAL_KEY> {
    let t = token.trim();
    if t.is_empty() {
        return Err(AppError::invalid_arg("Empty key token"));
    }
    let lower = t.to_ascii_lowercase();
    let vk = match lower.as_str() {
        "ctrl" | "control" => VK_CONTROL,
        "lctrl" | "lcontrol" => VK_LCONTROL,
        "rctrl" | "rcontrol" => VK_RCONTROL,
        "shift" => VK_SHIFT,
        "lshift" => VK_LSHIFT,
        "rshift" => VK_RSHIFT,
        "alt" | "menu" => VK_MENU,
        "lalt" | "lmenu" => VK_LMENU,
        "ralt" | "rmenu" => VK_RMENU,
        "win" | "lwin" | "super" | "meta" => VK_LWIN,
        "rwin" => VK_RWIN,
        "enter" | "return" => VK_RETURN,
        "tab" => VK_TAB,
        "esc" | "escape" => VK_ESCAPE,
        "space" | " " => VK_SPACE,
        "backspace" | "back" | "bs" => VK_BACK,
        "del" | "delete" => VK_DELETE,
        "ins" | "insert" => VK_INSERT,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" | "pgup" | "prior" => VK_PRIOR,
        "pagedown" | "pgdn" | "next" => VK_NEXT,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "capslock" | "caps" => VK_CAPITAL,
        "numlock" => VK_NUMLOCK,
        "scrolllock" => VK_SCROLL,
        "printscreen" | "prtsc" | "snapshot" => VK_SNAPSHOT,
        "pause" => VK_PAUSE,
        "f1" => VK_F1,
        "f2" => VK_F2,
        "f3" => VK_F3,
        "f4" => VK_F4,
        "f5" => VK_F5,
        "f6" => VK_F6,
        "f7" => VK_F7,
        "f8" => VK_F8,
        "f9" => VK_F9,
        "f10" => VK_F10,
        "f11" => VK_F11,
        "f12" => VK_F12,
        "f13" => VK_F13,
        "f14" => VK_F14,
        "f15" => VK_F15,
        "f16" => VK_F16,
        "f17" => VK_F17,
        "f18" => VK_F18,
        "f19" => VK_F19,
        "f20" => VK_F20,
        "f21" => VK_F21,
        "f22" => VK_F22,
        "f23" => VK_F23,
        "f24" => VK_F24,
        "-" | "minus" => VK_OEM_MINUS,
        "=" | "equal" | "equals" | "plus" => VK_OEM_PLUS,
        "," | "comma" => VK_OEM_COMMA,
        "." | "period" => VK_OEM_PERIOD,
        ";" | "semicolon" => VK_OEM_1,
        "/" | "slash" => VK_OEM_2,
        "`" | "grave" | "backtick" => VK_OEM_3,
        "[" | "lbracket" => VK_OEM_4,
        "\\" | "backslash" => VK_OEM_5,
        "]" | "rbracket" => VK_OEM_6,
        "'" | "quote" => VK_OEM_7,
        "numadd" => VK_ADD,
        "numsub" | "numsubtract" => VK_SUBTRACT,
        "nummul" | "nummultiply" => VK_MULTIPLY,
        "numdiv" | "numdivide" => VK_DIVIDE,
        "numdec" | "numdecimal" => VK_DECIMAL,
        _ => {
            if t.len() == 1 {
                let ch = t.chars().next().unwrap();
                if ch.is_ascii_alphabetic() {
                    VIRTUAL_KEY(ch.to_ascii_uppercase() as u16)
                } else if ch.is_ascii_digit() {
                    VIRTUAL_KEY(ch as u16)
                } else {
                    return Err(AppError::invalid_arg(format!("Unsupported key '{t}'")));
                }
            } else {
                return Err(AppError::invalid_arg(format!("Unsupported key '{t}'")));
            }
        }
    };
    Ok(vk)
}

fn is_modifier_vk(vk: VIRTUAL_KEY) -> bool {
    matches!(
        vk,
        VK_CONTROL
            | VK_LCONTROL
            | VK_RCONTROL
            | VK_SHIFT
            | VK_LSHIFT
            | VK_RSHIFT
            | VK_MENU
            | VK_LMENU
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
    )
}

pub fn parse_key_chord(keys: &str) -> AppResult<ParsedKeyChord> {
    let trimmed = keys.trim();
    if trimmed.is_empty() {
        return Err(AppError::invalid_arg("Key sequence cannot be empty"));
    }

    // Special-case literal "+" if passed by itself.
    if trimmed == "+" {
        return Ok(ParsedKeyChord {
            modifiers: Vec::new(),
            key: VK_OEM_PLUS,
        });
    }

    let parts: Vec<&str> = trimmed.split('+').map(str::trim).collect();
    if parts.iter().any(|p| p.is_empty()) {
        return Err(AppError::invalid_arg(format!(
            "Malformed key chord '{keys}'"
        )));
    }

    let mut vks = Vec::with_capacity(parts.len());
    for part in parts {
        vks.push(parse_single_vk(part)?);
    }

    let key = *vks.last().unwrap();
    let modifiers = vks[..vks.len() - 1].to_vec();
    for &m in &modifiers {
        if !is_modifier_vk(m) {
            return Err(AppError::invalid_arg(format!(
                "Non-modifier key in modifier position of chord '{keys}'"
            )));
        }
    }

    Ok(ParsedKeyChord { modifiers, key })
}

pub fn parse_modifier_keys(raw: &str) -> AppResult<Vec<VIRTUAL_KEY>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut mods = Vec::new();
    for part in trimmed.split(['+', ',']) {
        let token = part.trim();
        if token.is_empty() {
            return Err(AppError::invalid_arg(format!(
                "Malformed modifier list '{raw}'"
            )));
        }
        let vk = parse_single_vk(token)?;
        if !is_modifier_vk(vk) {
            return Err(AppError::invalid_arg(format!(
                "Invalid modifier key '{token}'; expected ctrl, shift, alt, or win"
            )));
        }
        if !mods.contains(&vk) {
            mods.push(vk);
        }
    }
    Ok(mods)
}

pub(crate) fn mk_modifier_flags(mods: &[VIRTUAL_KEY]) -> usize {
    let mut flags = 0usize;
    for &vk in mods {
        if matches!(vk, VK_CONTROL | VK_LCONTROL | VK_RCONTROL) {
            flags |= MK_CONTROL_FLAG;
        } else if matches!(vk, VK_SHIFT | VK_LSHIFT | VK_RSHIFT) {
            flags |= MK_SHIFT_FLAG;
        }
    }
    flags
}

pub(crate) fn is_alt_vk(vk: VIRTUAL_KEY) -> bool {
    matches!(vk, VK_MENU | VK_LMENU | VK_RMENU)
}

pub(crate) fn button_msgs(btn: MouseButton) -> (u32, u32, usize) {
    match btn {
        MouseButton::Left => (WM_LBUTTONDOWN, WM_LBUTTONUP, MK_LBUTTON_FLAG),
        MouseButton::Right => (WM_RBUTTONDOWN, WM_RBUTTONUP, MK_RBUTTON_FLAG),
        MouseButton::Middle => (WM_MBUTTONDOWN, WM_MBUTTONUP, MK_MBUTTON_FLAG),
    }
}

pub(crate) fn button_dblclk_msg(btn: MouseButton) -> u32 {
    match btn {
        MouseButton::Left => WM_LBUTTONDBLCLK,
        MouseButton::Right => WM_RBUTTONDBLCLK,
        MouseButton::Middle => WM_MBUTTONDBLCLK,
    }
}

pub(crate) fn sendinput_mouse_flags(btn: MouseButton) -> (MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS) {
    match btn {
        MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
    }
}

pub(crate) fn make_mouse_input(
    dx: i32,
    dy: i32,
    mouse_data: u32,
    flags: MOUSE_EVENT_FLAGS,
) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

pub(crate) fn make_key_input(vk: VIRTUAL_KEY, up: bool) -> INPUT {
    let scan = unsafe { MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC) as u16 };
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if is_extended_vk(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

pub(crate) fn make_unicode_input(code_unit: u16, up: bool) -> INPUT {
    let mut flags = KEYEVENTF_UNICODE;
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: code_unit,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_chord_parsing_handles_single_keys_and_modifiers() {
        let single = parse_key_chord("Enter").unwrap();
        assert!(!single.has_modifiers());
        assert_eq!(single.key, VK_RETURN);

        let chord = parse_key_chord("Ctrl+Shift+S").unwrap();
        assert!(chord.has_modifiers());
        assert_eq!(chord.modifiers, vec![VK_CONTROL, VK_SHIFT]);
        assert_eq!(chord.key, VIRTUAL_KEY(b'S' as u16));

        let esc = parse_key_chord("Escape").unwrap();
        assert!(esc.includes_escape());
        assert!(!esc.has_modifiers());

        let f5 = parse_key_chord("Alt+F4").unwrap();
        assert_eq!(f5.modifiers, vec![VK_MENU]);
        assert_eq!(f5.key, VK_F4);

        assert!(parse_key_chord("").is_err());
        assert!(parse_key_chord("Ctrl+").is_err());
        assert!(parse_key_chord("A+B").is_err());
    }

    #[test]
    fn modifier_key_list_parsing_deduplicates_and_rejects_non_modifiers() {
        assert!(parse_modifier_keys("").unwrap().is_empty());
        assert_eq!(parse_modifier_keys("alt").unwrap(), vec![VK_MENU]);
        assert_eq!(
            parse_modifier_keys("Ctrl+Shift+ctrl").unwrap(),
            vec![VK_CONTROL, VK_SHIFT]
        );
        assert_eq!(
            mk_modifier_flags(&[VK_CONTROL, VK_SHIFT, VK_MENU]),
            MK_CONTROL_FLAG | MK_SHIFT_FLAG
        );
        assert!(parse_modifier_keys("alt+x").is_err());
        assert!(parse_modifier_keys("ctrl+").is_err());
    }
}
