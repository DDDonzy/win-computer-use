use crate::error::{AppError, AppResult};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows::core::w;

const CF_TEXT: u32 = 1;
const CF_OEMTEXT: u32 = 7;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const CF_LOCALE: u32 = 16;

const MAX_SNAPSHOT_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const OPEN_RETRY_COUNT: usize = 6;
const OPEN_RETRY_DELAY_MS: u64 = 15;

static CLIPBOARD_MUTEX: OnceLock<Mutex<()>> = OnceLock::new();

fn clipboard_lock() -> MutexGuard<'static, ()> {
    CLIPBOARD_MUTEX
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

struct MessageOnlyOwner {
    hwnd: HWND,
}

impl MessageOnlyOwner {
    fn create() -> AppResult<Self> {
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                None,
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .map_err(|e| AppError::win32(format!("Failed to create clipboard owner window: {e}")))?;
        Ok(Self { hwnd })
    }
}

impl Drop for MessageOnlyOwner {
    fn drop(&mut self) {
        if !self.hwnd.is_invalid() {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

struct OpenClipboardGuard;

impl OpenClipboardGuard {
    fn open(owner: HWND) -> AppResult<Self> {
        let mut last_err = None;
        for attempt in 0..OPEN_RETRY_COUNT {
            match unsafe { OpenClipboard(Some(owner)) } {
                Ok(()) => return Ok(Self),
                Err(e) => {
                    last_err = Some(e);
                    if attempt + 1 < OPEN_RETRY_COUNT {
                        std::thread::sleep(Duration::from_millis(OPEN_RETRY_DELAY_MS));
                    }
                }
            }
        }
        Err(AppError::win32(format!(
            "OpenClipboard failed after {} attempts: {}",
            OPEN_RETRY_COUNT,
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unknown error".into())
        )))
    }
}

impl Drop for OpenClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

struct PrivateMarkerFormats {
    exclude_monitor: u32,
    can_history: u32,
    can_cloud: u32,
}

fn private_marker_formats() -> &'static PrivateMarkerFormats {
    static FORMATS: OnceLock<PrivateMarkerFormats> = OnceLock::new();
    FORMATS.get_or_init(|| unsafe {
        PrivateMarkerFormats {
            exclude_monitor: RegisterClipboardFormatW(w!(
                "ExcludeClipboardContentFromMonitorProcessing"
            )),
            can_history: RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory")),
            can_cloud: RegisterClipboardFormatW(w!("CanUploadToCloudClipboard")),
        }
    })
}

fn is_safe_global_memory_format(fmt: u32) -> bool {
    // Only snapshot formats guaranteed to be backed by HGLOBAL memory (never GDI handles
    // like CF_BITMAP / CF_ENHMETAFILE / CF_PALETTE, on which GlobalLock is invalid).
    matches!(
        fmt,
        CF_TEXT | CF_OEMTEXT | CF_UNICODETEXT | CF_HDROP | CF_LOCALE
    ) || fmt >= 0xC000
}

#[derive(Debug, Clone)]
struct ClipboardEntry {
    format: u32,
    bytes: Vec<u8>,
}

fn snapshot_current_clipboard() -> Vec<ClipboardEntry> {
    let markers = private_marker_formats();
    let mut entries = Vec::new();
    let mut total_bytes = 0usize;

    unsafe {
        let mut fmt = EnumClipboardFormats(0);
        while fmt != 0 {
            let is_private_marker = (markers.exclude_monitor != 0
                && fmt == markers.exclude_monitor)
                || (markers.can_history != 0 && fmt == markers.can_history)
                || (markers.can_cloud != 0 && fmt == markers.can_cloud);

            if !is_private_marker
                && is_safe_global_memory_format(fmt)
                && let Ok(handle) = GetClipboardData(fmt)
                && !handle.is_invalid()
            {
                let hmem = HGLOBAL(handle.0);
                let size = GlobalSize(hmem);
                if size > 0 && total_bytes.saturating_add(size) <= MAX_SNAPSHOT_TOTAL_BYTES {
                    let ptr = GlobalLock(hmem);
                    if !ptr.is_null() {
                        let slice = std::slice::from_raw_parts(ptr as *const u8, size);
                        entries.push(ClipboardEntry {
                            format: fmt,
                            bytes: slice.to_vec(),
                        });
                        total_bytes += size;
                        let _ = GlobalUnlock(hmem);
                    }
                }
            }
            fmt = EnumClipboardFormats(fmt);
        }
    }

    entries
}

fn write_hglobal_format(format: u32, bytes: &[u8]) -> AppResult<()> {
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes.len())
            .map_err(|e| AppError::win32(format!("GlobalAlloc failed for clipboard: {e}")))?;
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            let _ = GlobalFree(Some(hmem));
            return Err(AppError::win32("GlobalLock returned null for clipboard"));
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
        let _ = GlobalUnlock(hmem);

        if let Err(e) = SetClipboardData(format, Some(HANDLE(hmem.0))) {
            let _ = GlobalFree(Some(hmem));
            return Err(AppError::win32(format!(
                "SetClipboardData(0x{format:x}) failed: {e}"
            )));
        }
    }
    Ok(())
}

fn read_unicode_text_open() -> Option<String> {
    unsafe {
        let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
        if handle.is_invalid() {
            return None;
        }
        let hmem = HGLOBAL(handle.0);
        let byte_len = GlobalSize(hmem);
        if byte_len < 2 {
            return Some(String::new());
        }
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            return None;
        }
        let u16_len = byte_len / 2;
        let wide = std::slice::from_raw_parts(ptr as *const u16, u16_len);
        let nul_pos = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
        let text = String::from_utf16_lossy(&wide[..nul_pos]);
        let _ = GlobalUnlock(hmem);
        Some(text)
    }
}

fn restore_entries(owner: HWND, saved: &[ClipboardEntry]) -> Vec<String> {
    let mut errors = Vec::new();
    let _open = match OpenClipboardGuard::open(owner) {
        Ok(g) => g,
        Err(e) => {
            errors.push(format!("Failed to reopen clipboard for restore: {e}"));
            return errors;
        }
    };
    if let Err(e) = unsafe { EmptyClipboard() } {
        errors.push(format!("EmptyClipboard failed during restore: {e}"));
        return errors;
    }
    for entry in saved {
        if let Err(e) = write_hglobal_format(entry.format, &entry.bytes) {
            errors.push(format!(
                "Failed to restore clipboard format 0x{:x}: {e}",
                entry.format
            ));
        }
    }
    errors
}

/// RAII guard that stages UTF-16 text into the Windows clipboard with private history/monitor
/// exclusion flags, verifies readback integrity, and unconditionally restores the user's prior
/// clipboard contents when `restore()` or `Drop` runs.
pub(crate) struct PrivateClipboardGuard {
    _lock: MutexGuard<'static, ()>,
    owner: MessageOnlyOwner,
    saved: Vec<ClipboardEntry>,
    restored: bool,
}

impl PrivateClipboardGuard {
    pub(crate) fn stage_text(text: &str) -> AppResult<Self> {
        let lock = clipboard_lock();
        let owner = MessageOnlyOwner::create()?;

        let saved = {
            let _open = OpenClipboardGuard::open(owner.hwnd)?;
            let snapshot = snapshot_current_clipboard();

            unsafe { EmptyClipboard() }
                .map_err(|e| AppError::win32(format!("EmptyClipboard failed: {e}")))?;

            let mut wide: Vec<u16> = text.encode_utf16().collect();
            wide.push(0);
            let bytes =
                unsafe { std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2) };
            if let Err(e) = write_hglobal_format(CF_UNICODETEXT, bytes) {
                drop(_open);
                let _ = restore_entries(owner.hwnd, &snapshot);
                return Err(e);
            }

            // Mark clipboard content private so Win+V history, Cloud Clipboard, and monitors ignore it.
            let markers = private_marker_formats();
            let dword_one = 1u32.to_le_bytes();
            let dword_zero = 0u32.to_le_bytes();
            if markers.exclude_monitor != 0 {
                let _ = write_hglobal_format(markers.exclude_monitor, &dword_one);
            }
            if markers.can_history != 0 {
                let _ = write_hglobal_format(markers.can_history, &dword_zero);
            }
            if markers.can_cloud != 0 {
                let _ = write_hglobal_format(markers.can_cloud, &dword_zero);
            }

            snapshot
        };

        // Readback integrity verification after closing so another process cannot silently drop it.
        let verified = {
            let _open = OpenClipboardGuard::open(owner.hwnd)?;
            read_unicode_text_open()
        };
        if verified.as_deref() != Some(text) {
            let _ = restore_entries(owner.hwnd, &saved);
            return Err(AppError::win32(
                "Clipboard readback verification failed after staging private paste text",
            ));
        }

        Ok(Self {
            _lock: lock,
            owner,
            saved,
            restored: false,
        })
    }

    pub(crate) fn restore(mut self) -> Vec<String> {
        self.restored = true;
        restore_entries(self.owner.hwnd, &self.saved)
    }
}

impl Drop for PrivateClipboardGuard {
    fn drop(&mut self) {
        if !self.restored {
            self.restored = true;
            let _ = restore_entries(self.owner.hwnd, &self.saved);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_clipboard_stage_verifies_unicode_and_restores_prior_contents() {
        // Capture current user clipboard unicode text (if any) without altering it permanently.
        let before_text = {
            let _lock = clipboard_lock();
            let owner = MessageOnlyOwner::create().unwrap();
            let _open = OpenClipboardGuard::open(owner.hwnd).unwrap();
            read_unicode_text_open()
        };

        let payload = "win-computer-use 测试\r\nC:\\Users\\Test\\scene_01.ma";
        let guard = PrivateClipboardGuard::stage_text(payload).unwrap();

        // While staged, clipboard contains exact UTF-16 payload.
        {
            let _open = OpenClipboardGuard::open(guard.owner.hwnd).unwrap();
            assert_eq!(read_unicode_text_open().as_deref(), Some(payload));
        }

        let errs = guard.restore();
        assert!(
            errs.is_empty(),
            "Unexpected clipboard restore errors: {errs:?}"
        );

        // Prior clipboard text must be restored intact.
        let after_text = {
            let _lock = clipboard_lock();
            let owner = MessageOnlyOwner::create().unwrap();
            let _open = OpenClipboardGuard::open(owner.hwnd).unwrap();
            read_unicode_text_open()
        };
        assert_eq!(after_text, before_text);
    }
}
