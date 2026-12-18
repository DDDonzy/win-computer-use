use crate::config::MAX_POPUPS_REPORTED;
use crate::error::{AppError, AppResult};
pub use crate::platform::desktop::{
    enum_default_desktop_hwnds, query_thread_desktop, try_switch_thread_desktop_to_default,
};
use crate::types::{GuardStatus, ImeInfo, PopupInfo, Rect, WindowInfo, format_hwnd};
use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::OnceLock;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::Ime::ImmGetDefaultIMEWnd;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardLayout, IsWindowEnabled};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Profile, KF_FLAG_DEFAULT,
    SHGetKnownFolderPath,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GW_CHILD, GW_HWNDNEXT, GW_OWNER, GWL_EXSTYLE, GetClassNameW, GetClientRect,
    GetForegroundWindow, GetLastActivePopup, GetWindow, GetWindowLongW, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, IsZoomed, SMTO_ABORTIFHUNG, SW_RESTORE, SendMessageTimeoutW, ShowWindow,
    WS_EX_LAYERED, WS_EX_TRANSPARENT,
};
use windows::core::PWSTR;

const WM_IME_CONTROL: u32 = 0x0283;
const IMC_GETOPENSTATUS: usize = 0x0005;
const IMC_SETOPENSTATUS: usize = 0x0006;

#[inline]
pub fn hwnd_from_isize(hwnd: isize) -> HWND {
    HWND(hwnd as *mut c_void)
}

#[inline]
pub fn isize_from_hwnd(hwnd: HWND) -> isize {
    hwnd.0 as isize
}

#[inline]
pub fn rect_from_win32(r: RECT) -> Rect {
    Rect {
        x: r.left,
        y: r.top,
        w: (r.right - r.left).max(0) as u32,
        h: (r.bottom - r.top).max(0) as u32,
    }
}

pub fn get_window_text_string(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len as usize) + 2];
        let copied = GetWindowTextW(hwnd, &mut buf);
        if copied <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..copied as usize])
    }
}

pub fn get_class_name_string(hwnd: HWND) -> String {
    unsafe {
        let mut buf = [0u16; 256];
        let copied = GetClassNameW(hwnd, &mut buf);
        if copied <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..copied as usize])
    }
}

pub fn get_process_image_name(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 512];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        );
        let _ = CloseHandle(handle);
        if ok.is_err() || size == 0 {
            return String::new();
        }
        let full = String::from_utf16_lossy(&buf[..size as usize]);
        full.rsplit(['\\', '/']).next().unwrap_or(&full).to_string()
    }
}

fn query_token_elevated(process_handle: HANDLE) -> Option<bool> {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(process_handle, TOKEN_QUERY, &mut token).is_err() {
            return None;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len: u32 = 0;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut TOKEN_ELEVATION as *mut c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok.then_some(elevation.TokenIsElevated != 0)
    }
}

pub fn is_current_process_elevated() -> bool {
    static SELF_ELEVATED: OnceLock<bool> = OnceLock::new();
    *SELF_ELEVATED
        .get_or_init(|| unsafe { query_token_elevated(GetCurrentProcess()).unwrap_or(false) })
}

pub fn is_process_elevated(pid: u32) -> Option<bool> {
    if pid == 0 {
        return None;
    }
    if pid == std::process::id() {
        return Some(is_current_process_elevated());
    }
    unsafe {
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(handle) => {
                let elevated = query_token_elevated(handle);
                let _ = CloseHandle(handle);
                elevated
            }
            Err(err) => {
                // ERROR_ACCESS_DENIED (5) while our process is non-elevated indicates a
                // higher-privilege/PPL target subject to UIPI input blocking.
                if err.code().0 as u32 == 0x8007_0005 && !is_current_process_elevated() {
                    Some(true)
                } else {
                    None
                }
            }
        }
    }
}

pub fn is_window_cloaked(hwnd: HWND) -> bool {
    unsafe {
        let mut cloaked: u32 = 0;
        let res = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            std::mem::size_of::<u32>() as u32,
        );
        res.is_ok() && cloaked != 0
    }
}

pub fn get_extended_frame_bounds(hwnd: HWND, fallback: Rect) -> Rect {
    unsafe {
        let mut rect = RECT::default();
        let res = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut c_void,
            std::mem::size_of::<RECT>() as u32,
        );
        if res.is_ok() {
            rect_from_win32(rect)
        } else {
            fallback
        }
    }
}

pub fn get_window_client_rect_screen(hwnd: HWND) -> Rect {
    unsafe {
        let mut cr = RECT::default();
        if GetClientRect(hwnd, &mut cr).is_err() {
            return Rect::default();
        }
        let mut pt = POINT { x: 0, y: 0 };
        if !ClientToScreen(hwnd, &mut pt).as_bool() {
            return Rect::default();
        }
        Rect {
            x: pt.x,
            y: pt.y,
            w: (cr.right - cr.left).max(0) as u32,
            h: (cr.bottom - cr.top).max(0) as u32,
        }
    }
}

pub fn inspect_window_with_fg(hwnd: HWND, fg_hwnd: HWND) -> Option<WindowInfo> {
    if hwnd.is_invalid() {
        return None;
    }
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return None;
        }
        let mut pid: u32 = 0;
        let tid = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let mut wr = RECT::default();
        let _ = GetWindowRect(hwnd, &mut wr);
        let rect = rect_from_win32(wr);
        let client_rect = get_window_client_rect_screen(hwnd);
        let extended_bounds = get_extended_frame_bounds(hwnd, rect);
        let dpi_raw = GetDpiForWindow(hwnd);
        let dpi = if dpi_raw == 0 { 96 } else { dpi_raw };
        let visible = IsWindowVisible(hwnd).as_bool();
        let minimized = IsIconic(hwnd).as_bool();
        let maximized = IsZoomed(hwnd).as_bool();
        let cloaked = is_window_cloaked(hwnd);
        let title = get_window_text_string(hwnd);
        let class_name = get_class_name_string(hwnd);
        let process_name = get_process_image_name(pid);
        let elevated = is_process_elevated(pid).filter(|&e| e);
        let owner_hwnd = GetWindow(hwnd, GW_OWNER)
            .ok()
            .filter(|o| !o.is_invalid() && o.0 as isize != 0)
            .map(isize_from_hwnd);
        let hwnd_val = isize_from_hwnd(hwnd);

        Some(WindowInfo {
            hwnd: hwnd_val,
            hwnd_hex: format_hwnd(hwnd_val),
            pid,
            tid,
            title,
            class_name,
            process_name,
            rect,
            client_rect,
            extended_bounds,
            dpi,
            visible,
            minimized,
            maximized,
            cloaked,
            foreground: hwnd == fg_hwnd,
            occluded: None,
            blocker_hwnd: None,
            blocker_title: None,
            elevated,
            owner_hwnd,
        })
    }
}

#[inline]
pub fn matches_ci_substring(haystack: &str, needle: Option<&str>) -> bool {
    let Some(n) = needle else {
        return true;
    };
    let trimmed = n.trim();
    if trimmed.is_empty() {
        return true;
    }
    haystack
        .to_ascii_lowercase()
        .contains(&trimmed.to_ascii_lowercase())
        || haystack.to_lowercase().contains(&trimmed.to_lowercase())
}

pub fn matches_window_filter(
    info: &WindowInfo,
    title: Option<&str>,
    class_name: Option<&str>,
    process: Option<&str>,
    visible_only: bool,
) -> bool {
    if visible_only && (!info.visible || info.cloaked || (info.rect.is_empty() && !info.minimized))
    {
        return false;
    }
    if !matches_ci_substring(&info.title, title) {
        return false;
    }
    if !matches_ci_substring(&info.class_name, class_name) {
        return false;
    }
    if !matches_ci_substring(&info.process_name, process) {
        return false;
    }
    true
}

pub fn win_list(
    title: Option<&str>,
    class_name: Option<&str>,
    process: Option<&str>,
    visible_only: bool,
) -> AppResult<Vec<WindowInfo>> {
    win_list_filtered(title, class_name, process, visible_only, None)
}

pub fn win_list_filtered(
    title: Option<&str>,
    class_name: Option<&str>,
    process: Option<&str>,
    visible_only: bool,
    pid: Option<u32>,
) -> AppResult<Vec<WindowInfo>> {
    let fg = unsafe { GetForegroundWindow() };
    let hwnds = enum_default_desktop_hwnds()?;
    let mut results = Vec::new();
    for hwnd in hwnds {
        if crate::platform::overlay::is_overlay_hwnd(isize_from_hwnd(hwnd)) {
            continue;
        }
        if let Some(info) = inspect_window_with_fg(hwnd, fg)
            && pid.is_none_or(|p| info.pid == p)
            && matches_window_filter(&info, title, class_name, process, visible_only)
        {
            results.push(info);
        }
    }
    Ok(results)
}

pub fn window_pid(hwnd: isize) -> u32 {
    if hwnd == 0 {
        return 0;
    }
    let mut pid: u32 = 0;
    unsafe {
        let _ = GetWindowThreadProcessId(hwnd_from_isize(hwnd), Some(&mut pid));
    }
    pid
}

pub fn is_noise_popup_class(class_name: &str) -> bool {
    let c = class_name.trim().to_ascii_lowercase();
    matches!(
        c.as_str(),
        "sysshadow" | "tooltips_class32" | "ime" | "msctfime ui" | "default ime"
    ) || c.contains("tooltip")
}

pub fn classify_popup_kind(
    class_name: &str,
    title: &str,
    owner_hwnd: Option<isize>,
) -> &'static str {
    let c = class_name.trim().to_ascii_lowercase();
    if c == "#32768"
        || c == "combolbox"
        || c.contains("popup")
        || c.contains("menu")
        || c.contains("dropdown")
    {
        "menu"
    } else if c == "#32770"
        || c.contains("dialog")
        || (!title.trim().is_empty() && owner_hwnd.is_some())
    {
        "dialog"
    } else {
        "popup"
    }
}

pub fn filter_popups_for_window(
    target_hwnd: isize,
    target_pid: u32,
    candidates: &[WindowInfo],
) -> Vec<PopupInfo> {
    let mut scored: Vec<(u8, PopupInfo)> = Vec::new();
    for w in candidates {
        if w.hwnd == target_hwnd || crate::platform::overlay::is_overlay_hwnd(w.hwnd) {
            continue;
        }
        if !w.visible || w.cloaked || w.minimized || w.rect.w < 16 || w.rect.h < 16 {
            continue;
        }
        let owned_by_target = w.owner_hwnd == Some(target_hwnd);
        let same_pid = target_pid != 0 && w.pid == target_pid;
        if !owned_by_target && !same_pid {
            continue;
        }
        if is_noise_popup_class(&w.class_name) {
            continue;
        }
        let kind = classify_popup_kind(&w.class_name, &w.title, w.owner_hwnd);
        // Skip empty-title generic helper windows unless they are menus or directly owned.
        if w.title.trim().is_empty() && kind != "menu" && !owned_by_target {
            continue;
        }
        let rank = match (kind == "menu", owned_by_target, !w.title.trim().is_empty()) {
            (true, _, _) => 0,
            (false, true, true) => 1,
            (false, true, false) => 2,
            (false, false, true) => 3,
            (false, false, false) => 4,
        };
        scored.push((
            rank,
            PopupInfo {
                hwnd: w.hwnd,
                hwnd_hex: w.hwnd_hex.clone(),
                title: w.title.clone(),
                class_name: w.class_name.clone(),
                rect: w.rect,
                kind: kind.to_string(),
                owner_hwnd: w.owner_hwnd,
            },
        ));
    }
    scored.sort_by_key(|(rank, _)| *rank);
    scored
        .into_iter()
        .take(MAX_POPUPS_REPORTED)
        .map(|(_, p)| p)
        .collect()
}

/// Fast-path enumeration of active visible non-noise popups/menus/owned dialogs for `target_hwnd`.
pub fn list_popups_for_window(target_hwnd: isize) -> Vec<PopupInfo> {
    if target_hwnd == 0 {
        return Vec::new();
    }
    let target_h = hwnd_from_isize(target_hwnd);
    let target_pid = window_pid(target_hwnd);
    let Ok(hwnds) = enum_default_desktop_hwnds() else {
        return Vec::new();
    };
    let fg = unsafe { GetForegroundWindow() };
    let mut candidates = Vec::new();
    for h in hwnds {
        let hv = isize_from_hwnd(h);
        if hv == target_hwnd || crate::platform::overlay::is_overlay_hwnd(hv) {
            continue;
        }
        unsafe {
            if !IsWindowVisible(h).as_bool() {
                continue;
            }
            let mut pid: u32 = 0;
            let _ = GetWindowThreadProcessId(h, Some(&mut pid));
            let owned = GetWindow(h, GW_OWNER).ok() == Some(target_h);
            if !owned && (target_pid == 0 || pid != target_pid) {
                continue;
            }
        }
        if let Some(info) = inspect_window_with_fg(h, fg) {
            candidates.push(info);
        }
    }
    filter_popups_for_window(target_hwnd, target_pid, &candidates)
}

pub fn diff_new_popups(before: &[PopupInfo], after: &[PopupInfo]) -> Vec<PopupInfo> {
    let seen: HashSet<isize> = before.iter().map(|p| p.hwnd).collect();
    after
        .iter()
        .filter(|p| !seen.contains(&p.hwnd))
        .cloned()
        .collect()
}

pub fn select_window_by_side(
    mut candidates: Vec<WindowInfo>,
    side: Option<&str>,
    index: usize,
) -> AppResult<Option<WindowInfo>> {
    if candidates.is_empty() {
        return Ok(None);
    }
    let Some(side_str) = side.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(candidates.get(index).cloned());
    };

    candidates.sort_by(|a, b| {
        a.rect
            .x
            .cmp(&b.rect.x)
            .then_with(|| a.rect.y.cmp(&b.rect.y))
            .then_with(|| a.hwnd.cmp(&b.hwnd))
    });

    if side_str.eq_ignore_ascii_case("left") {
        Ok(candidates.get(index).cloned())
    } else if side_str.eq_ignore_ascii_case("right") {
        if index >= candidates.len() {
            Ok(None)
        } else {
            Ok(candidates.get(candidates.len() - 1 - index).cloned())
        }
    } else {
        Err(AppError::invalid_arg(format!(
            "Invalid side '{side_str}'; expected 'left' or 'right'"
        )))
    }
}

pub fn win_find(
    title: Option<&str>,
    class_name: Option<&str>,
    process: Option<&str>,
    side: Option<&str>,
    index: usize,
) -> AppResult<Option<WindowInfo>> {
    win_find_filtered(title, class_name, process, side, index, None)
}

pub fn win_find_filtered(
    title: Option<&str>,
    class_name: Option<&str>,
    process: Option<&str>,
    side: Option<&str>,
    index: usize,
    pid: Option<u32>,
) -> AppResult<Option<WindowInfo>> {
    let candidates = win_list_filtered(title, class_name, process, true, pid)?;
    select_window_by_side(candidates, side, index)
}

fn known_folder_path(folder_id: &windows::core::GUID) -> Option<String> {
    unsafe {
        let pwstr = SHGetKnownFolderPath(folder_id, KF_FLAG_DEFAULT, None).ok()?;
        let path_str = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.0 as *const c_void));
        path_str
    }
}

/// Returns common local user directory paths (`desktop`, `documents`, `downloads`, `home`, `temp`).
pub fn query_sys_paths() -> serde_json::Value {
    let home = known_folder_path(&FOLDERID_Profile)
        .or_else(|| std::env::var("USERPROFILE").ok())
        .unwrap_or_default();
    let desktop = known_folder_path(&FOLDERID_Desktop).unwrap_or_else(|| {
        if home.is_empty() {
            String::new()
        } else {
            format!("{home}\\Desktop")
        }
    });
    let documents = known_folder_path(&FOLDERID_Documents).unwrap_or_else(|| {
        if home.is_empty() {
            String::new()
        } else {
            format!("{home}\\Documents")
        }
    });
    let downloads = known_folder_path(&FOLDERID_Downloads).unwrap_or_else(|| {
        if home.is_empty() {
            String::new()
        } else {
            format!("{home}\\Downloads")
        }
    });
    let temp = std::env::temp_dir().to_string_lossy().into_owned();
    serde_json::json!({
        "desktop": desktop,
        "documents": documents,
        "downloads": downloads,
        "home": home,
        "temp": temp,
    })
}

pub fn win_info(hwnd: isize) -> AppResult<WindowInfo> {
    if hwnd == 0 {
        return Err(AppError::new("window_closed", "HWND is null (0x0)"));
    }
    let h = hwnd_from_isize(hwnd);
    let fg = unsafe { GetForegroundWindow() };
    let mut info = inspect_window_with_fg(h, fg).ok_or_else(|| {
        AppError::new(
            "window_closed",
            format!("Invalid or closed window {}", format_hwnd(hwnd)),
        )
    })?;

    // Merge lightweight modal-blocker and Z-order occlusion diagnostics into win_info.
    // Use DWM extended_bounds so invisible Win10/11 drop shadows do not trigger false occlusion
    // against side-by-side windows or the taskbar.
    let (occluded, occ_hwnd, occ_title) = if info.visible && !info.minimized && !info.cloaked {
        check_z_order_occlusion(h, info.extended_bounds)
    } else {
        (false, None, None)
    };
    let mut blocker_hwnd = occ_hwnd;
    let mut blocker_title = occ_title;
    unsafe {
        if !IsWindowEnabled(h).as_bool() {
            let popup = GetLastActivePopup(h);
            if !popup.is_invalid() && popup != h && IsWindowVisible(popup).as_bool() {
                blocker_hwnd = Some(isize_from_hwnd(popup));
                blocker_title = Some(get_window_text_string(popup));
            }
        }
    }
    info.occluded = Some(occluded);
    info.blocker_hwnd = blocker_hwnd;
    info.blocker_title = blocker_title;
    Ok(info)
}

pub fn win_children(hwnd: isize, max_depth: u32) -> AppResult<Vec<WindowInfo>> {
    win_children_filtered(hwnd, max_depth, false, 0)
}

pub fn win_children_filtered(
    hwnd: isize,
    max_depth: u32,
    visible_only: bool,
    min_size: u32,
) -> AppResult<Vec<WindowInfo>> {
    if hwnd == 0 || unsafe { !IsWindow(Some(hwnd_from_isize(hwnd))).as_bool() } {
        return Err(AppError::new(
            "window_closed",
            format!("Invalid or closed window {}", format_hwnd(hwnd)),
        ));
    }
    if max_depth == 0 {
        return Ok(Vec::new());
    }

    let fg = unsafe { GetForegroundWindow() };
    let mut out = Vec::new();
    let mut visited = HashSet::new();
    visited.insert(hwnd);
    collect_children_recursive(
        hwnd_from_isize(hwnd),
        fg,
        1,
        max_depth,
        &mut visited,
        &mut out,
    );
    if visible_only || min_size > 0 {
        out.retain(|c| {
            if visible_only && (!c.visible || c.cloaked) {
                return false;
            }
            if min_size > 0 && (c.rect.w < min_size || c.rect.h < min_size) {
                return false;
            }
            true
        });
    }
    Ok(out)
}

fn collect_children_recursive(
    parent: HWND,
    fg: HWND,
    depth: u32,
    max_depth: u32,
    visited: &mut HashSet<isize>,
    out: &mut Vec<WindowInfo>,
) {
    if depth > max_depth {
        return;
    }
    unsafe {
        let mut child = match GetWindow(parent, GW_CHILD) {
            Ok(h) => h,
            Err(_) => return,
        };
        while !child.is_invalid() {
            let val = isize_from_hwnd(child);
            if visited.insert(val) {
                if let Some(info) = inspect_window_with_fg(child, fg) {
                    out.push(info);
                }
                if depth < max_depth {
                    collect_children_recursive(child, fg, depth + 1, max_depth, visited, out);
                }
            }
            child = match GetWindow(child, GW_HWNDNEXT) {
                Ok(next) => next,
                Err(_) => break,
            };
        }
    }
}

#[inline]
pub fn rects_intersect_nonempty(a: Rect, b: Rect) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let left = a.x.max(b.x);
    let top = a.y.max(b.y);
    let right = a.right().min(b.right());
    let bottom = a.bottom().min(b.bottom());
    right > left && bottom > top
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OcclusionState {
    Clear,
    Occluded { hwnd: isize, title: String },
    Unknown { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowZEntry {
    pub hwnd: isize,
    pub rect: Rect,
    pub visible: bool,
    pub cloaked: bool,
    pub ex_style: u32,
    pub title: String,
}

#[inline]
fn is_external_clickthrough_ex_style(ex_style: u32) -> bool {
    (ex_style & WS_EX_TRANSPARENT.0) != 0 && (ex_style & WS_EX_LAYERED.0) != 0
}

pub fn evaluate_occlusion(
    entries: AppResult<&[WindowZEntry]>,
    target_hwnd: isize,
    target_rect: Rect,
    skip_external_clickthrough: bool,
) -> OcclusionState {
    let list = match entries {
        Ok(list) => list,
        Err(err) => {
            return OcclusionState::Unknown {
                reason: err.to_string(),
            };
        }
    };

    for entry in list {
        if entry.hwnd == target_hwnd {
            return OcclusionState::Clear;
        }
        if !entry.visible || entry.cloaked || crate::platform::overlay::is_overlay_hwnd(entry.hwnd)
        {
            continue;
        }
        if skip_external_clickthrough && is_external_clickthrough_ex_style(entry.ex_style) {
            continue;
        }
        if !target_rect.is_empty() && rects_intersect_nonempty(target_rect, entry.rect) {
            return OcclusionState::Occluded {
                hwnd: entry.hwnd,
                title: entry.title.clone(),
            };
        }
    }

    OcclusionState::Unknown {
        reason: format!(
            "Target window {} was not found in WinSta0\\Default Z-order enumeration",
            format_hwnd(target_hwnd)
        ),
    }
}

fn collect_desktop_z_entries() -> AppResult<Vec<WindowZEntry>> {
    let hwnds = enum_default_desktop_hwnds()?;
    let mut entries = Vec::with_capacity(hwnds.len());
    for h in hwnds {
        unsafe {
            let hwnd = isize_from_hwnd(h);
            let visible = IsWindowVisible(h).as_bool();
            let cloaked = is_window_cloaked(h);
            let ex_style = GetWindowLongW(h, GWL_EXSTYLE) as u32;
            let iconic = IsIconic(h).as_bool();
            let rect = if visible && !cloaked && !iconic {
                let mut wr = RECT::default();
                if GetWindowRect(h, &mut wr).is_ok() {
                    let raw = rect_from_win32(wr);
                    get_extended_frame_bounds(h, raw)
                } else {
                    Rect::default()
                }
            } else {
                Rect::default()
            };
            let title = if visible && !cloaked && !iconic && !rect.is_empty() {
                get_window_text_string(h)
            } else {
                String::new()
            };
            entries.push(WindowZEntry {
                hwnd,
                rect,
                visible,
                cloaked,
                ex_style,
                title,
            });
        }
    }
    Ok(entries)
}

/// Checks Z-order occlusion above `target_hwnd` for Tier 3 input targeting
/// (skips our own overlay HWNDs AND external `WS_EX_TRANSPARENT | WS_EX_LAYERED` overlays).
pub fn check_input_occlusion(target_hwnd: HWND, target_rect: Rect) -> OcclusionState {
    let entries = collect_desktop_z_entries();
    evaluate_occlusion(
        entries.as_deref().map_err(|e| e.clone()),
        isize_from_hwnd(target_hwnd),
        target_rect,
        true,
    )
}

/// Checks Z-order occlusion above `target_hwnd` for screen capture trustworthiness
/// (skips ONLY our own `WDA_EXCLUDEFROMCAPTURE` overlay HWNDs; NEVER skips external
/// `WS_EX_TRANSPARENT | WS_EX_LAYERED` overlays).
pub fn check_visual_occlusion(target_hwnd: HWND, target_rect: Rect) -> OcclusionState {
    let entries = collect_desktop_z_entries();
    evaluate_occlusion(
        entries.as_deref().map_err(|e| e.clone()),
        isize_from_hwnd(target_hwnd),
        target_rect,
        false,
    )
}

/// Legacy compatibility helper returning `(occluded, optional_occluding_hwnd, optional_occluding_title)`.
pub fn check_z_order_occlusion(
    target_hwnd: HWND,
    target_rect: Rect,
) -> (bool, Option<isize>, Option<String>) {
    match check_input_occlusion(target_hwnd, target_rect) {
        OcclusionState::Clear => (false, None, None),
        OcclusionState::Occluded { hwnd, title } => (true, Some(hwnd), Some(title)),
        OcclusionState::Unknown { reason } => (true, None, Some(reason)),
    }
}

pub fn win_guard(
    hwnd: isize,
    expected_title: Option<&str>,
    allow_occluded: bool,
) -> AppResult<GuardStatus> {
    if hwnd == 0 {
        return Ok(GuardStatus {
            ok: false,
            reason: Some("window_closed".to_string()),
            hwnd,
            title: String::new(),
            blocker_hwnd: None,
            blocker_title: None,
            occluded: false,
        });
    }

    let h = hwnd_from_isize(hwnd);
    unsafe {
        if !IsWindow(Some(h)).as_bool() {
            return Ok(GuardStatus {
                ok: false,
                reason: Some("window_closed".to_string()),
                hwnd,
                title: String::new(),
                blocker_hwnd: None,
                blocker_title: None,
                occluded: false,
            });
        }

        let title = get_window_text_string(h);

        if is_window_cloaked(h) {
            return Ok(GuardStatus {
                ok: false,
                reason: Some("window_cloaked_or_other_desktop".to_string()),
                hwnd,
                title,
                blocker_hwnd: None,
                blocker_title: None,
                occluded: false,
            });
        }

        if IsIconic(h).as_bool() {
            return Ok(GuardStatus {
                ok: false,
                reason: Some("window_minimized".to_string()),
                hwnd,
                title,
                blocker_hwnd: None,
                blocker_title: None,
                occluded: false,
            });
        }

        // Check modal popup / disabled owner window.
        let popup = GetLastActivePopup(h);
        if !popup.is_invalid() && popup != h && IsWindowVisible(popup).as_bool() {
            let b_hwnd = isize_from_hwnd(popup);
            let b_title = get_window_text_string(popup);
            return Ok(GuardStatus {
                ok: false,
                reason: Some("modal_blocking".to_string()),
                hwnd,
                title,
                blocker_hwnd: Some(b_hwnd),
                blocker_title: Some(b_title),
                occluded: false,
            });
        }

        if !IsWindowEnabled(h).as_bool() {
            let mut blocker: Option<(isize, String)> = None;
            for cand in enum_default_desktop_hwnds()? {
                if cand == h || !IsWindowVisible(cand).as_bool() {
                    continue;
                }
                if let Ok(owner) = GetWindow(cand, GW_OWNER)
                    && owner == h
                {
                    blocker = Some((isize_from_hwnd(cand), get_window_text_string(cand)));
                    break;
                }
            }
            return Ok(GuardStatus {
                ok: false,
                reason: Some("modal_blocking".to_string()),
                hwnd,
                title,
                blocker_hwnd: blocker.as_ref().map(|b| b.0),
                blocker_title: blocker.map(|b| b.1),
                occluded: false,
            });
        }

        if let Some(expected) = expected_title.map(str::trim).filter(|s| !s.is_empty())
            && !matches_ci_substring(&title, Some(expected))
        {
            return Ok(GuardStatus {
                ok: false,
                reason: Some("title_mismatch".to_string()),
                hwnd,
                title,
                blocker_hwnd: None,
                blocker_title: None,
                occluded: false,
            });
        }

        let mut wr = RECT::default();
        let _ = GetWindowRect(h, &mut wr);
        let raw_rect = rect_from_win32(wr);
        let rect = get_extended_frame_bounds(h, raw_rect);
        match check_input_occlusion(h, rect) {
            OcclusionState::Clear => {}
            OcclusionState::Occluded {
                hwnd: occ_hwnd,
                title: occ_title,
            } => {
                if !allow_occluded {
                    return Ok(GuardStatus {
                        ok: false,
                        reason: Some("window_occluded".to_string()),
                        hwnd,
                        title,
                        blocker_hwnd: Some(occ_hwnd),
                        blocker_title: Some(occ_title),
                        occluded: true,
                    });
                }
            }
            OcclusionState::Unknown { reason } => {
                if !allow_occluded {
                    return Ok(GuardStatus {
                        ok: false,
                        reason: Some("window_occluded".to_string()),
                        hwnd,
                        title,
                        blocker_hwnd: None,
                        blocker_title: Some(reason),
                        occluded: true,
                    });
                }
            }
        }

        Ok(GuardStatus {
            ok: true,
            reason: None,
            hwnd,
            title,
            blocker_hwnd: None,
            blocker_title: None,
            occluded: false,
        })
    }
}

pub fn is_valid_window(hwnd: isize) -> bool {
    hwnd != 0 && unsafe { IsWindow(Some(hwnd_from_isize(hwnd))).as_bool() }
}

pub fn win_focus(hwnd: isize) -> AppResult<bool> {
    if hwnd == 0 {
        return Err(AppError::new("window_closed", "HWND is null (0x0)"));
    }
    let h = hwnd_from_isize(hwnd);
    unsafe {
        if !IsWindow(Some(h)).as_bool() {
            return Err(AppError::new(
                "window_closed",
                format!("Invalid or closed window {}", format_hwnd(hwnd)),
            ));
        }
        if IsIconic(h).as_bool() {
            let _ = ShowWindow(h, SW_RESTORE);
        }
    }
    Ok(crate::platform::input::takeover::try_focus_window_hardened(
        h,
    ))
}

pub fn get_ime_open(hwnd: HWND) -> Option<bool> {
    if hwnd.is_invalid() {
        return None;
    }
    unsafe {
        let ime_wnd = ImmGetDefaultIMEWnd(hwnd);
        if ime_wnd.is_invalid() {
            return None;
        }
        let mut status: usize = 0;
        let res = SendMessageTimeoutW(
            ime_wnd,
            WM_IME_CONTROL,
            WPARAM(IMC_GETOPENSTATUS),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            50,
            Some(&mut status),
        );
        if res.0 != 0 { Some(status != 0) } else { None }
    }
}

pub fn set_ime_open(hwnd: HWND, open: bool) -> bool {
    if hwnd.is_invalid() {
        return false;
    }
    unsafe {
        let ime_wnd = ImmGetDefaultIMEWnd(hwnd);
        if ime_wnd.is_invalid() {
            return false;
        }
        let mut out: usize = 0;
        let res = SendMessageTimeoutW(
            ime_wnd,
            WM_IME_CONTROL,
            WPARAM(IMC_SETOPENSTATUS),
            LPARAM(if open { 1 } else { 0 }),
            SMTO_ABORTIFHUNG,
            50,
            Some(&mut out),
        );
        res.0 != 0
    }
}

pub fn foreground_ime_info() -> ImeInfo {
    unsafe {
        let fg = GetForegroundWindow();
        let fg_hex = format_hwnd(isize_from_hwnd(fg));
        let ime_open = if fg.is_invalid() {
            false
        } else {
            get_ime_open(fg).unwrap_or(false)
        };
        let fg_tid = if fg.is_invalid() {
            0
        } else {
            GetWindowThreadProcessId(fg, None)
        };
        let hkl = GetKeyboardLayout(fg_tid);
        let lang_id = (hkl.0 as usize) & 0xFFFF;
        let layout_klid = if lang_id != 0 {
            format!("{:08x}", lang_id)
        } else {
            "unknown".to_string()
        };
        ImeInfo {
            foreground_hwnd: fg_hex,
            ime_open,
            layout_klid,
        }
    }
}

pub fn win_state() -> AppResult<serde_json::Value> {
    let fg = unsafe { GetForegroundWindow() };
    let foreground = inspect_window_with_fg(fg, fg);
    let ime = foreground_ime_info();
    let desktop = query_thread_desktop();
    Ok(serde_json::json!({
        "foreground": foreground,
        "ime": ime,
        "thread_desktop": desktop,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_window(hwnd: isize, x: i32, title: &str, class: &str, proc_name: &str) -> WindowInfo {
        WindowInfo {
            hwnd,
            hwnd_hex: format_hwnd(hwnd),
            pid: 1000,
            tid: 2000,
            title: title.to_string(),
            class_name: class.to_string(),
            process_name: proc_name.to_string(),
            rect: Rect::new(x, 0, 800, 600),
            client_rect: Rect::new(x, 30, 800, 570),
            extended_bounds: Rect::new(x, 0, 800, 600),
            dpi: 96,
            visible: true,
            minimized: false,
            maximized: false,
            cloaked: false,
            foreground: false,
            occluded: None,
            blocker_hwnd: None,
            blocker_title: None,
            elevated: None,
            owner_hwnd: None,
        }
    }

    #[test]
    fn guard_rejects_null_and_invalid_hwnd() {
        let g0 = win_guard(0, None, false).unwrap();
        assert!(!g0.ok);
        assert_eq!(g0.reason.as_deref(), Some("window_closed"));

        let g_bad = win_guard(0x7FFF_DEAD_BEEF_isize, None, false).unwrap();
        assert!(!g_bad.ok);
        assert_eq!(g_bad.reason.as_deref(), Some("window_closed"));
    }

    #[test]
    fn side_selection_sorts_by_x_ascending() {
        let right = dummy_window(0x20, 1920, "Editor", "QWidget", "editor.exe");
        let left = dummy_window(0x10, 0, "Editor", "QWidget", "editor.exe");
        let mid = dummy_window(0x15, 960, "Editor", "QWidget", "editor.exe");

        let found_left = select_window_by_side(
            vec![right.clone(), left.clone(), mid.clone()],
            Some("left"),
            0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(found_left.hwnd, 0x10);

        let found_right = select_window_by_side(
            vec![left.clone(), right.clone(), mid.clone()],
            Some("right"),
            0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(found_right.hwnd, 0x20);

        let found_second_right = select_window_by_side(vec![left, right, mid], Some("right"), 1)
            .unwrap()
            .unwrap();
        assert_eq!(found_second_right.hwnd, 0x15);
    }

    #[test]
    fn invalid_side_returns_error() {
        let w = dummy_window(0x10, 0, "Test", "Cls", "app.exe");
        let err = select_window_by_side(vec![w], Some("center"), 0).unwrap_err();
        assert_eq!(err.code, "invalid_argument");
    }

    #[test]
    fn filter_matches_case_insensitively() {
        let w = dummy_window(
            0x10,
            0,
            "SampleApp 2024 - untitled",
            "Qt624QWindowIcon",
            "sample_app.exe",
        );
        assert!(matches_window_filter(
            &w,
            Some("sampleapp 2024"),
            Some("qwindow"),
            Some("sample_app"),
            true
        ));
        assert!(!matches_window_filter(
            &w,
            Some("blender"),
            None,
            None,
            true
        ));

        let mut hidden = w.clone();
        hidden.visible = false;
        assert!(!matches_window_filter(&hidden, None, None, None, true));
        assert!(matches_window_filter(&hidden, None, None, None, false));
    }

    #[test]
    fn rect_intersection_checks() {
        let a = Rect::new(0, 0, 100, 100);
        let b = Rect::new(50, 50, 100, 100);
        let c = Rect::new(100, 0, 50, 50);
        assert!(rects_intersect_nonempty(a, b));
        assert!(!rects_intersect_nonempty(a, c));
        assert!(!rects_intersect_nonempty(a, Rect::new(0, 0, 0, 100)));
    }

    #[test]
    fn side_by_side_and_taskbar_adjacent_extended_bounds_are_not_occluded() {
        // Two 4K half-screen snapped windows (0..1920 and 1920..3840) sitting above a 72px taskbar
        // (y=2088..2160) share only zero-area edges once DWM extended_bounds strips drop shadows.
        let entries = vec![
            WindowZEntry {
                hwnd: 0x10182,
                rect: Rect::new(0, 2088, 3840, 72),
                visible: true,
                cloaked: false,
                ex_style: 0,
                title: String::new(),
            },
            WindowZEntry {
                hwnd: 0x1001,
                rect: Rect::new(0, 0, 1920, 2088),
                visible: true,
                cloaked: false,
                ex_style: 0,
                title: "Left App".to_string(),
            },
            WindowZEntry {
                hwnd: 0x1002,
                rect: Rect::new(1920, 0, 1920, 2088),
                visible: true,
                cloaked: false,
                ex_style: 0,
                title: "Right App".to_string(),
            },
        ];
        assert_eq!(
            evaluate_occlusion(Ok(&entries), 0x1002, Rect::new(1920, 0, 1920, 2088), true),
            OcclusionState::Clear
        );
    }

    #[test]
    fn win_list_and_state_and_ime_probe_succeed() {
        let windows = win_list(None, None, None, true).expect("win_list should succeed");
        // Even in headless or exebox sessions, Default desktop should enumerate cleanly without error.
        let _ = windows.len();
        let ime = foreground_ime_info();
        assert!(ime.foreground_hwnd.starts_with("0x"));
        assert!(!ime.layout_klid.is_empty());
        let state = win_state().expect("win_state should succeed");
        assert!(state.get("ime").is_some());
        assert!(state.get("thread_desktop").is_some());
    }

    #[test]
    fn popup_filtering_excludes_noise_and_keeps_qt_menus_and_dialogs() {
        let mut main = dummy_window(0x100, 0, "App", "Qt5QWindowIcon", "app.exe");
        main.pid = 777;

        let mut shadow = dummy_window(0x101, 10, "", "SysShadow", "app.exe");
        shadow.pid = 777;
        shadow.owner_hwnd = Some(0x100);

        let mut tooltip = dummy_window(0x102, 10, "Tip", "Qt5QWindowToolTipSaveBits", "app.exe");
        tooltip.pid = 777;

        let mut ime = dummy_window(0x103, 10, "", "MSCTFIME UI", "app.exe");
        ime.pid = 777;

        let mut tiny = dummy_window(0x104, 10, "Tiny", "#32770", "app.exe");
        tiny.pid = 777;
        tiny.rect = Rect::new(0, 0, 8, 8);

        let mut qt_menu = dummy_window(
            0x105,
            20,
            "",
            "Qt5QWindowPopupDropShadowSaveBits",
            "app.exe",
        );
        qt_menu.pid = 777;
        qt_menu.owner_hwnd = Some(0x100);

        let mut dlg = dummy_window(0x106, 30, "Assign New Material", "#32770", "app.exe");
        dlg.pid = 777;
        dlg.owner_hwnd = Some(0x100);

        let mut other_proc = dummy_window(0x200, 40, "Browser", "Chrome_WidgetWin_1", "chrome.exe");
        other_proc.pid = 999;

        let all = vec![main, shadow, tooltip, ime, tiny, qt_menu, dlg, other_proc];
        let popups = filter_popups_for_window(0x100, 777, &all);
        assert_eq!(popups.len(), 2);
        assert_eq!(popups[0].hwnd, 0x105);
        assert_eq!(popups[0].kind, "menu");
        assert_eq!(popups[1].hwnd, 0x106);
        assert_eq!(popups[1].kind, "dialog");

        let diff = diff_new_popups(&popups[1..], &popups);
        assert_eq!(diff.len(), 1);
        assert_eq!(diff[0].hwnd, 0x105);
    }
}
