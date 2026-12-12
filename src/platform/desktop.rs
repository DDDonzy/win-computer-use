use crate::error::{AppError, AppResult};
use std::ffi::c_void;
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_CONTROL_FLAGS, EnumDesktopWindows, GetThreadDesktop,
    GetUserObjectInformationW, OpenDesktopW, SetThreadDesktop, UOI_NAME,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::core::{BOOL, w};

const DESKTOP_READOBJECTS_FLAG: u32 = 0x0001;
const DESKTOP_CREATEWINDOW_FLAG: u32 = 0x0002;
const DESKTOP_CREATEMENU_FLAG: u32 = 0x0004;
const DESKTOP_HOOKCONTROL_FLAG: u32 = 0x0008;
const DESKTOP_ENUMERATE_FLAG: u32 = 0x0040;
const DESKTOP_WRITEOBJECTS_FLAG: u32 = 0x0080;
const DESKTOP_SWITCHDESKTOP_FLAG: u32 = 0x0100;

/// Returns the desktop name assigned to the calling thread (e.g. `"Default"`).
pub fn query_thread_desktop() -> String {
    unsafe {
        let Ok(hdesk) = GetThreadDesktop(GetCurrentThreadId()) else {
            return "unknown".to_string();
        };
        if hdesk.is_invalid() {
            return "unknown".to_string();
        }
        let mut buf = [0u16; 256];
        let mut needed: u32 = 0;
        let ok = GetUserObjectInformationW(
            windows::Win32::Foundation::HANDLE(hdesk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr() as *mut c_void),
            (buf.len() * std::mem::size_of::<u16>()) as u32,
            Some(&mut needed),
        );
        if ok.is_ok() {
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            String::from_utf16_lossy(&buf[..len])
        } else {
            "unknown".to_string()
        }
    }
}

/// Best-effort switch of the current thread's desktop to `"Default"` when invoked
/// from an isolated desktop such as `WinSta0\exebox-*`.
pub fn try_switch_thread_desktop_to_default() -> bool {
    if query_thread_desktop().eq_ignore_ascii_case("Default") {
        return true;
    }
    unsafe {
        let full_flags = DESKTOP_READOBJECTS_FLAG
            | DESKTOP_CREATEWINDOW_FLAG
            | DESKTOP_CREATEMENU_FLAG
            | DESKTOP_HOOKCONTROL_FLAG
            | DESKTOP_WRITEOBJECTS_FLAG
            | DESKTOP_ENUMERATE_FLAG
            | DESKTOP_SWITCHDESKTOP_FLAG;
        let basic_flags = DESKTOP_READOBJECTS_FLAG
            | DESKTOP_CREATEWINDOW_FLAG
            | DESKTOP_WRITEOBJECTS_FLAG
            | DESKTOP_ENUMERATE_FLAG;
        let hdesk = OpenDesktopW(w!("Default"), DESKTOP_CONTROL_FLAGS(0), false, full_flags)
            .or_else(|_| OpenDesktopW(w!("Default"), DESKTOP_CONTROL_FLAGS(0), false, basic_flags));
        if let Ok(hdesk) = hdesk {
            let switched = SetThreadDesktop(hdesk).is_ok();
            let _ = CloseDesktop(hdesk);
            return switched;
        }
    }
    false
}

unsafe extern "system" fn collect_hwnd_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        let list = &mut *(lparam.0 as *mut Vec<HWND>);
        list.push(hwnd);
        BOOL(1)
    }
}

/// Enumerates top-level windows in Z-order (top to bottom) on `WinSta0\Default`,
/// opening `"Default"` explicitly so callers on isolated desktops (e.g. `exebox-*`)
/// still enumerate the interactive desktop cleanly. Returns an error rather than
/// silently returning empty when `OpenDesktopW` or `EnumDesktopWindows` fails.
pub fn enum_default_desktop_hwnds() -> AppResult<Vec<HWND>> {
    let mut hwnds = Vec::new();
    let lparam = LPARAM(&mut hwnds as *mut Vec<HWND> as isize);

    unsafe {
        let flags = DESKTOP_READOBJECTS_FLAG | DESKTOP_ENUMERATE_FLAG;
        let hdesk = OpenDesktopW(w!("Default"), DESKTOP_CONTROL_FLAGS(0), false, flags)
            .map_err(|e| AppError::win32(format!("OpenDesktopW('Default') failed: {e}")))?;
        let res = EnumDesktopWindows(Some(hdesk), Some(collect_hwnd_proc), lparam);
        let _ = CloseDesktop(hdesk);
        res.map_err(|e| AppError::win32(format!("EnumDesktopWindows('Default') failed: {e}")))?;
    }

    Ok(hwnds)
}
