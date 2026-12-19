use crate::config::{MAX_ORPHANED_WORKERS_PER_KIND, WORKER_OP_TIMEOUT_MS};
use crate::error::{AppError, AppResult};
use crate::platform::overlay::poll_esc_if_active;
use crate::platform::wgc;
use crate::platform::window::{OcclusionState, check_visual_occlusion, rect_from_win32};
use crate::types::{ActionScope, CancelToken, CaptureInfo, CaptureSource, Rect, format_hwnd};
use crate::vision::image::NewImageParams;
use crate::vision::ops::crop_rgba_slice;
use crate::vision::store::ImageRegistry;
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, ClientToScreen, CreateCompatibleDC,
    CreateDIBSection, DCX_CACHE, DCX_WINDOW, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC,
    GetDCEx, GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITOR_DEFAULTTONEAREST,
    MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MONITORINFOEXW, MonitorFromPoint, MonitorFromWindow,
    ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow,
};

const PW_RENDERFULLCONTENT: u32 = 2;
const WAIT_SLICE: Duration = Duration::from_millis(25);

#[link(name = "user32")]
unsafe extern "system" {
    fn PrintWindow(hwnd: *mut c_void, hdc_blt: *mut c_void, n_flags: u32) -> i32;
}

struct CaptureOrphanGuard {
    active_orphaned: Arc<AtomicUsize>,
    orphaned: Arc<AtomicBool>,
}

impl Drop for CaptureOrphanGuard {
    fn drop(&mut self) {
        if self.orphaned.load(Ordering::Acquire) {
            self.active_orphaned.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

struct CapturePool {
    active_orphaned: Arc<AtomicUsize>,
    next_gen: AtomicU64,
    latest_gen: AtomicU64,
}

impl CapturePool {
    fn new() -> Self {
        Self {
            active_orphaned: Arc::new(AtomicUsize::new(0)),
            next_gen: AtomicU64::new(1),
            latest_gen: AtomicU64::new(0),
        }
    }

    #[cfg(test)]
    fn active_orphaned_count(&self) -> usize {
        self.active_orphaned.load(Ordering::Acquire)
    }
}

static CAPTURE_POOL: OnceLock<CapturePool> = OnceLock::new();

fn capture_pool() -> &'static CapturePool {
    CAPTURE_POOL.get_or_init(CapturePool::new)
}

/// Converts a top-down 32-bit Windows `BI_RGB` DIB buffer (`[B, G, R, A]`) into RGBA8 (`[R, G, B, 255]`).
pub fn bgra_dib_to_rgba(bgra: &[u8]) -> Vec<u8> {
    let (chunks, _) = bgra.as_chunks::<4>();
    let mut rgba = Vec::with_capacity(chunks.len() * 4);
    for px in chunks {
        rgba.push(px[2]); // R
        rgba.push(px[1]); // G
        rgba.push(px[0]); // B
        rgba.push(255); // opaque A
    }
    rgba
}

/// Returns `true` if a raw BGRA DIB buffer is empty or has zero RGB content across all pixels.
pub fn is_bgra_blank(bgra: &[u8]) -> bool {
    let (chunks, _) = bgra.as_chunks::<4>();
    if chunks.is_empty() {
        return true;
    }
    chunks
        .iter()
        .all(|px| px[0] == 0 && px[1] == 0 && px[2] == 0)
}

struct DibSurface {
    mem_dc: HDC,
    hbmp: HBITMAP,
    old_obj: HGDIOBJ,
    bits: *mut c_void,
    byte_len: usize,
}

impl DibSurface {
    fn new(width: i32, height: i32) -> AppResult<Self> {
        if width <= 0 || height <= 0 {
            return Err(AppError::invalid_arg(
                "Capture surface must have positive dimensions",
            ));
        }
        let byte_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|p| p.checked_mul(4))
            .ok_or_else(|| AppError::invalid_arg("Capture buffer dimensions overflow"))?;

        unsafe {
            let mem_dc = CreateCompatibleDC(None);
            if mem_dc.is_invalid() {
                return Err(AppError::win32("CreateCompatibleDC failed"));
            }

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height, // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [Default::default()],
            };

            let mut bits: *mut c_void = std::ptr::null_mut();
            let hbmp =
                match CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                    Ok(h) if !h.is_invalid() && !bits.is_null() => h,
                    Ok(_) => {
                        let _ = DeleteDC(mem_dc);
                        return Err(AppError::win32("CreateDIBSection returned null buffer"));
                    }
                    Err(e) => {
                        let _ = DeleteDC(mem_dc);
                        return Err(e.into());
                    }
                };

            let old_obj = SelectObject(mem_dc, HGDIOBJ(hbmp.0));
            if old_obj.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(hbmp.0));
                let _ = DeleteDC(mem_dc);
                return Err(AppError::win32("SelectObject failed for DIB section"));
            }

            Ok(Self {
                mem_dc,
                hbmp,
                old_obj,
                bits,
                byte_len,
            })
        }
    }

    fn copy_bgra(&self) -> Vec<u8> {
        let mut buf = vec![0u8; self.byte_len];
        unsafe {
            std::ptr::copy_nonoverlapping(self.bits as *const u8, buf.as_mut_ptr(), self.byte_len);
        }
        buf
    }
}

impl Drop for DibSurface {
    fn drop(&mut self) {
        unsafe {
            if !self.mem_dc.is_invalid() {
                if !self.old_obj.is_invalid() {
                    let _ = SelectObject(self.mem_dc, self.old_obj);
                }
                if !self.hbmp.is_invalid() {
                    let _ = DeleteObject(HGDIOBJ(self.hbmp.0));
                }
                let _ = DeleteDC(self.mem_dc);
            }
        }
    }
}

fn capture_print_window(hwnd: HWND, width: i32, height: i32) -> AppResult<(Vec<u8>, bool)> {
    let surface = DibSurface::new(width, height)?;
    let ok = unsafe { PrintWindow(hwnd.0, surface.mem_dc.0, PW_RENDERFULLCONTENT) } != 0;
    Ok((surface.copy_bgra(), ok))
}

fn capture_window_bitblt(hwnd: HWND, width: i32, height: i32) -> AppResult<Vec<u8>> {
    let surface = DibSurface::new(width, height)?;
    unsafe {
        let win_dc = GetDCEx(Some(hwnd), None, DCX_WINDOW | DCX_CACHE);
        if win_dc.is_invalid() {
            return Err(AppError::win32(
                "GetDCEx(DCX_WINDOW | DCX_CACHE) returned invalid DC",
            ));
        }
        // Strictly omit CAPTUREBLT so external WS_EX_LAYERED overlays are never composited.
        let res = BitBlt(
            surface.mem_dc,
            0,
            0,
            width,
            height,
            Some(win_dc),
            0,
            0,
            SRCCOPY,
        );
        let _ = ReleaseDC(Some(hwnd), win_dc);
        res?;
        let buf = surface.copy_bgra();
        if is_bgra_blank(&buf) {
            return Err(AppError::win32("Window BitBlt produced a blank buffer"));
        }
        Ok(buf)
    }
}

fn capture_screen_bitblt(hwnd: HWND, allow_screen_fallback: bool) -> AppResult<Vec<u8>> {
    if !allow_screen_fallback {
        return Err(AppError::guardrail(
            "capture_unavailable",
            "screen_bitblt fallback disabled by RuntimeConfig.allow_screen_fallback",
        ));
    }
    let hwnd_val = hwnd.0 as isize;
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || IsIconic(hwnd).as_bool() {
            return Err(AppError::guardrail(
                "capture_unavailable",
                format!(
                    "Window {} is closed or minimized before screen capture",
                    format_hwnd(hwnd_val)
                ),
            ));
        }
    }
    let mut pid_before: u32 = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid_before)) };
    let mut wr_before = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut wr_before)? };
    let rect_before = rect_from_win32(wr_before);
    if rect_before.is_empty() {
        return Err(AppError::guardrail(
            "capture_unavailable",
            format!(
                "Window {} has empty rect before screen capture",
                format_hwnd(hwnd_val)
            ),
        ));
    }

    match check_visual_occlusion(hwnd, rect_before) {
        OcclusionState::Clear => {}
        OcclusionState::Occluded {
            hwnd: occ_hwnd,
            title,
        } => {
            return Err(AppError::guardrail(
                "capture_occluded",
                format!(
                    "Window {} is visually occluded by {} ('{}') before screen capture",
                    format_hwnd(hwnd_val),
                    format_hwnd(occ_hwnd),
                    title
                ),
            ));
        }
        OcclusionState::Unknown { reason } => {
            return Err(AppError::guardrail(
                "capture_occluded",
                format!(
                    "Window {} visual occlusion unknown before screen capture ({reason})",
                    format_hwnd(hwnd_val)
                ),
            ));
        }
    }

    let width = rect_before.w as i32;
    let height = rect_before.h as i32;
    let surface = DibSurface::new(width, height)?;
    let buf = unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return Err(AppError::win32("GetDC(None) failed during screen_bitblt"));
        }
        let res = BitBlt(
            surface.mem_dc,
            0,
            0,
            width,
            height,
            Some(screen_dc),
            rect_before.x,
            rect_before.y,
            SRCCOPY | CAPTUREBLT,
        );
        let _ = ReleaseDC(None, screen_dc);
        res?;
        surface.copy_bgra()
    };

    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || IsIconic(hwnd).as_bool() {
            return Err(AppError::guardrail(
                "capture_unavailable",
                format!(
                    "Window {} closed or minimized during screen capture",
                    format_hwnd(hwnd_val)
                ),
            ));
        }
        let mut pid_after: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid_after));
        if pid_after != pid_before {
            return Err(AppError::guardrail(
                "capture_unavailable",
                format!(
                    "Window {} PID changed during screen capture",
                    format_hwnd(hwnd_val)
                ),
            ));
        }
        let mut wr_after = RECT::default();
        GetWindowRect(hwnd, &mut wr_after)?;
        let rect_after = rect_from_win32(wr_after);
        if rect_after != rect_before {
            return Err(AppError::guardrail(
                "capture_occluded",
                format!(
                    "Window {} geometry changed during screen capture",
                    format_hwnd(hwnd_val)
                ),
            ));
        }
    }

    match check_visual_occlusion(hwnd, rect_before) {
        OcclusionState::Clear => Ok(buf),
        OcclusionState::Occluded {
            hwnd: occ_hwnd,
            title,
        } => Err(AppError::guardrail(
            "capture_occluded",
            format!(
                "Window {} became visually occluded by {} ('{}') during screen capture",
                format_hwnd(hwnd_val),
                format_hwnd(occ_hwnd),
                title
            ),
        )),
        OcclusionState::Unknown { reason } => Err(AppError::guardrail(
            "capture_occluded",
            format!(
                "Window {} visual occlusion became unknown during screen capture ({reason})",
                format_hwnd(hwnd_val)
            ),
        )),
    }
}

#[derive(Debug)]
struct RawCaptureOutput {
    used_method: String,
    trusted_for_background: bool,
    bgra: Vec<u8>,
}

fn run_bounded_capture<F>(
    pool: &CapturePool,
    deadline: Instant,
    cancel: &CancelToken,
    capture_fn: F,
) -> AppResult<RawCaptureOutput>
where
    F: FnOnce() -> AppResult<RawCaptureOutput> + Send + 'static,
{
    if pool.active_orphaned.load(Ordering::Acquire) >= MAX_ORPHANED_WORKERS_PER_KIND {
        return Err(AppError::guardrail(
            "worker_busy",
            "Capture worker is currently busy with an orphaned timed-out operation",
        ));
    }

    let gen_id = pool.next_gen.fetch_add(1, Ordering::Relaxed);
    pool.latest_gen.store(gen_id, Ordering::Release);

    let (tx, rx) = mpsc::sync_channel::<(u64, AppResult<RawCaptureOutput>)>(1);
    let orphaned = Arc::new(AtomicBool::new(false));
    let orphaned_for_thread = Arc::clone(&orphaned);
    let active_for_thread = Arc::clone(&pool.active_orphaned);

    std::thread::Builder::new()
        .name("wcu-capture-worker".to_string())
        .spawn(move || {
            let _guard = CaptureOrphanGuard {
                active_orphaned: active_for_thread,
                orphaned: orphaned_for_thread,
            };
            let res = capture_fn();
            let _ = tx.send((gen_id, res));
        })
        .map_err(|e| AppError::internal(format!("Failed to spawn capture worker: {e}")))?;

    let effective_deadline =
        deadline.min(Instant::now() + Duration::from_millis(WORKER_OP_TIMEOUT_MS));

    loop {
        poll_esc_if_active();
        if cancel.is_esc_cancelled() {
            if !orphaned.swap(true, Ordering::AcqRel) {
                pool.active_orphaned.fetch_add(1, Ordering::AcqRel);
            }
            return Err(AppError::emergency_stop());
        }
        if cancel.is_client_cancelled() {
            if !orphaned.swap(true, Ordering::AcqRel) {
                pool.active_orphaned.fetch_add(1, Ordering::AcqRel);
            }
            return Err(AppError::new("cancelled", "Capture cancelled by client"));
        }
        let now = Instant::now();
        if now >= effective_deadline {
            if !orphaned.swap(true, Ordering::AcqRel) {
                pool.active_orphaned.fetch_add(1, Ordering::AcqRel);
            }
            return Err(AppError::timeout("Window capture timed out"));
        }
        let slice = effective_deadline
            .saturating_duration_since(now)
            .min(WAIT_SLICE);
        match rx.recv_timeout(slice) {
            Ok((rx_gen, res)) => {
                if rx_gen == gen_id && pool.latest_gen.load(Ordering::Acquire) == gen_id {
                    return res;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(AppError::internal("Capture worker thread dropped reply"));
            }
        }
    }
}

/// Captures a single window at 1:1 physical pixels (PerMonitorV2) into `ImageRegistry`.
/// `method`: `"auto"` | `"print_window"` | `"bitblt"`.
pub fn win_capture(
    store: &mut ImageRegistry,
    hwnd: isize,
    region: Option<Rect>,
    client_only: bool,
    method: &str,
) -> AppResult<CaptureInfo> {
    win_capture_with_cancel(
        store,
        hwnd,
        region,
        client_only,
        method,
        Instant::now() + Duration::from_millis(WORKER_OP_TIMEOUT_MS),
        &CancelToken::new(),
    )
}

pub fn win_capture_with_cancel(
    store: &mut ImageRegistry,
    hwnd: isize,
    region: Option<Rect>,
    client_only: bool,
    method: &str,
    deadline: Instant,
    cancel: &CancelToken,
) -> AppResult<CaptureInfo> {
    win_capture_with_options(
        store,
        hwnd,
        region,
        client_only,
        method,
        true,
        deadline,
        cancel,
    )
}

/// Captures a single window at 1:1 physical pixels without inserting into `ImageRegistry`.
/// Used by `win_capture_with_options`, `wait_for_change`, and `verify_region` action verification.
#[allow(clippy::too_many_arguments)]
pub fn capture_window_params(
    hwnd: isize,
    region: Option<Rect>,
    client_only: bool,
    method: &str,
    allow_screen_fallback: bool,
    deadline: Instant,
    cancel: &CancelToken,
) -> AppResult<NewImageParams> {
    poll_esc_if_active();
    if cancel.is_esc_cancelled() {
        return Err(AppError::emergency_stop());
    }
    if cancel.is_client_cancelled() {
        return Err(AppError::new("cancelled", "Capture cancelled by client"));
    }
    if Instant::now() >= deadline {
        return Err(AppError::timeout("Window capture timed out"));
    }
    if hwnd == 0 {
        return Err(AppError::invalid_arg("HWND cannot be 0"));
    }
    let win_hwnd = HWND(hwnd as *mut c_void);

    unsafe {
        if !IsWindow(Some(win_hwnd)).as_bool() {
            return Err(AppError::guardrail(
                "window_closed",
                format!("Window {} is closed or invalid", format_hwnd(hwnd)),
            ));
        }
        if IsIconic(win_hwnd).as_bool() {
            return Err(AppError::guardrail(
                "window_minimized",
                format!(
                    "Window {} is minimized and cannot be captured",
                    format_hwnd(hwnd)
                ),
            ));
        }
    }

    let mut win_rect = RECT::default();
    unsafe { GetWindowRect(win_hwnd, &mut win_rect)? };
    let win_w = win_rect.right - win_rect.left;
    let win_h = win_rect.bottom - win_rect.top;
    if win_w <= 0 || win_h <= 0 {
        return Err(AppError::win32(format!(
            "Window {} has empty rect {}x{}",
            format_hwnd(hwnd),
            win_w,
            win_h
        )));
    }

    if !matches!(
        method,
        "auto" | "print_window" | "wgc" | "window_bitblt" | "bitblt" | "screen_bitblt"
    ) {
        return Err(AppError::invalid_arg(format!(
            "Unsupported capture method '{method}' (expected 'auto', 'print_window', 'wgc', 'window_bitblt', 'bitblt', or 'screen_bitblt')"
        )));
    }

    let mut pid: u32 = 0;
    unsafe { GetWindowThreadProcessId(win_hwnd, Some(&mut pid)) };

    let mut client_rect = RECT::default();
    let mut client_pt = POINT { x: 0, y: 0 };
    let (client_offset, client_w, client_h) = unsafe {
        if GetClientRect(win_hwnd, &mut client_rect).is_ok()
            && ClientToScreen(win_hwnd, &mut client_pt).as_bool()
        {
            (
                [client_pt.x - win_rect.left, client_pt.y - win_rect.top],
                (client_rect.right - client_rect.left).max(0) as u32,
                (client_rect.bottom - client_rect.top).max(0) as u32,
            )
        } else {
            ([0, 0], win_w as u32, win_h as u32)
        }
    };

    let dpi = unsafe {
        let d = GetDpiForWindow(win_hwnd);
        if d == 0 { 96 } else { d }
    };

    let method_owned = method.to_string();
    let RawCaptureOutput {
        used_method,
        trusted_for_background,
        bgra,
    } = run_bounded_capture(capture_pool(), deadline, cancel, move || {
        let win_hwnd = HWND(hwnd as *mut c_void);
        match method_owned.as_str() {
            "auto" => {
                let color_info = wgc::query_window_color_info(win_hwnd);
                if color_info.hdr_enabled
                    && let Ok(wgc_buf) =
                        wgc::capture_wgc_window_with_color(win_hwnd, win_w, win_h, color_info)
                    && !is_bgra_blank(&wgc_buf)
                {
                    Ok(RawCaptureOutput {
                        used_method: "wgc".to_string(),
                        trusted_for_background: true,
                        bgra: wgc_buf,
                    })
                } else {
                    let pw = capture_print_window(win_hwnd, win_w, win_h);
                    match pw {
                        Ok((pw_buf, true)) if !is_bgra_blank(&pw_buf) => Ok(RawCaptureOutput {
                            used_method: "print_window".to_string(),
                            trusted_for_background: true,
                            bgra: pw_buf,
                        }),
                        _ => {
                            if !color_info.hdr_enabled
                                && let Ok(wgc_buf) = wgc::capture_wgc_window_with_color(
                                    win_hwnd, win_w, win_h, color_info,
                                )
                                && !is_bgra_blank(&wgc_buf)
                            {
                                Ok(RawCaptureOutput {
                                    used_method: "wgc".to_string(),
                                    trusted_for_background: true,
                                    bgra: wgc_buf,
                                })
                            } else if let Ok(win_blt) =
                                capture_window_bitblt(win_hwnd, win_w, win_h)
                            {
                                Ok(RawCaptureOutput {
                                    used_method: "window_bitblt".to_string(),
                                    trusted_for_background: true,
                                    bgra: win_blt,
                                })
                            } else {
                                let scr_blt =
                                    capture_screen_bitblt(win_hwnd, allow_screen_fallback)?;
                                Ok(RawCaptureOutput {
                                    used_method: "screen_bitblt".to_string(),
                                    trusted_for_background: false,
                                    bgra: scr_blt,
                                })
                            }
                        }
                    }
                }
            }
            "wgc" => {
                let wgc_buf = wgc::capture_wgc_window(win_hwnd, win_w, win_h)?;
                Ok(RawCaptureOutput {
                    used_method: "wgc".to_string(),
                    trusted_for_background: true,
                    bgra: wgc_buf,
                })
            }
            "print_window" => {
                let (pw_buf, ok) = capture_print_window(win_hwnd, win_w, win_h)?;
                if !ok {
                    return Err(AppError::win32(format!(
                        "PrintWindow failed for hwnd {}",
                        format_hwnd(hwnd)
                    )));
                }
                Ok(RawCaptureOutput {
                    used_method: "print_window".to_string(),
                    trusted_for_background: true,
                    bgra: pw_buf,
                })
            }
            "window_bitblt" | "bitblt" => {
                let blt_buf = capture_window_bitblt(win_hwnd, win_w, win_h)?;
                Ok(RawCaptureOutput {
                    used_method: "window_bitblt".to_string(),
                    trusted_for_background: true,
                    bgra: blt_buf,
                })
            }
            "screen_bitblt" => {
                let scr_buf = capture_screen_bitblt(win_hwnd, allow_screen_fallback)?;
                Ok(RawCaptureOutput {
                    used_method: "screen_bitblt".to_string(),
                    trusted_for_background: false,
                    bgra: scr_buf,
                })
            }
            _ => unreachable!(),
        }
    })?;

    let mut rgba = bgra_dib_to_rgba(&bgra);
    let mut img_w = win_w as u32;
    let mut img_h = win_h as u32;
    let mut origin_screen_x = win_rect.left;
    let mut origin_screen_y = win_rect.top;
    let mut window_offset_x = 0i32;
    let mut window_offset_y = 0i32;

    if client_only {
        let x0 = client_offset[0].clamp(0, img_w as i32) as u32;
        let y0 = client_offset[1].clamp(0, img_h as i32) as u32;
        let x1 = (client_offset[0].saturating_add(client_w as i32)).clamp(0, img_w as i32) as u32;
        let y1 = (client_offset[1].saturating_add(client_h as i32)).clamp(0, img_h as i32) as u32;
        let cw = x1.saturating_sub(x0);
        let ch = y1.saturating_sub(y0);
        if cw == 0 || ch == 0 {
            return Err(AppError::win32("Window client area is empty"));
        }
        rgba = crop_rgba_slice(&rgba, img_w, img_h, x0, y0, cw, ch)?;
        origin_screen_x = origin_screen_x.saturating_add(x0 as i32);
        origin_screen_y = origin_screen_y.saturating_add(y0 as i32);
        window_offset_x = window_offset_x.saturating_add(x0 as i32);
        window_offset_y = window_offset_y.saturating_add(y0 as i32);
        img_w = cw;
        img_h = ch;
    }

    if let Some(r) = region {
        if r.x < 0 || r.y < 0 || r.w == 0 || r.h == 0 {
            return Err(AppError::invalid_arg(format!(
                "Invalid capture region [{}, {}, {}, {}]",
                r.x, r.y, r.w, r.h
            )));
        }
        rgba = crop_rgba_slice(&rgba, img_w, img_h, r.x as u32, r.y as u32, r.w, r.h)?;
        origin_screen_x = origin_screen_x.saturating_add(r.x);
        origin_screen_y = origin_screen_y.saturating_add(r.y);
        window_offset_x = window_offset_x.saturating_add(r.x);
        window_offset_y = window_offset_y.saturating_add(r.y);
        img_w = r.w;
        img_h = r.h;
    }

    let source = CaptureSource::new(used_method, trusted_for_background);
    Ok(NewImageParams {
        width: img_w,
        height: img_h,
        rgba,
        hwnd,
        origin_screen_x,
        origin_screen_y,
        window_offset_x,
        window_offset_y,
        dpi,
        client_only,
        source,
        pid,
        win_w: win_w as u32,
        win_h: win_h as u32,
        client_offset,
        scope: ActionScope::Window,
    })
}

fn capture_monitor_bitblt(mon_x: i32, mon_y: i32, mon_w: i32, mon_h: i32) -> AppResult<Vec<u8>> {
    let surface = DibSurface::new(mon_w, mon_h)?;
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return Err(AppError::win32(
                "GetDC(None) failed during monitor screen_bitblt",
            ));
        }
        let res = BitBlt(
            surface.mem_dc,
            0,
            0,
            mon_w,
            mon_h,
            Some(screen_dc),
            mon_x,
            mon_y,
            SRCCOPY | CAPTUREBLT,
        );
        let _ = ReleaseDC(None, screen_dc);
        res?;
        Ok(surface.copy_bgra())
    }
}

fn resolve_target_monitor(
    anchor_hwnd: Option<isize>,
    anchor_point: Option<[i32; 2]>,
) -> AppResult<(HMONITOR, Rect, u32)> {
    let hmon = unsafe {
        if let Some(h) = anchor_hwnd.filter(|&v| v != 0) {
            let win_hwnd = HWND(h as *mut c_void);
            if !IsWindow(Some(win_hwnd)).as_bool() {
                return Err(AppError::guardrail(
                    "window_closed",
                    format!("Window {} is closed or invalid", format_hwnd(h)),
                ));
            }
            MonitorFromWindow(win_hwnd, MONITOR_DEFAULTTONEAREST)
        } else if let Some([px, py]) = anchor_point {
            MonitorFromPoint(POINT { x: px, y: py }, MONITOR_DEFAULTTONEAREST)
        } else {
            MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
        }
    };
    if hmon.is_invalid() {
        return Err(AppError::win32("Failed to resolve target display monitor"));
    }
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    if !unsafe { GetMonitorInfoW(hmon, &mut mi.monitorInfo as *mut MONITORINFO) }.as_bool() {
        return Err(AppError::win32("GetMonitorInfoW failed for target monitor"));
    }
    let bounds = rect_from_win32(mi.monitorInfo.rcMonitor);
    if bounds.is_empty() {
        return Err(AppError::win32("Target monitor has empty bounds"));
    }
    let mut dpi_x: u32 = 96;
    let mut dpi_y: u32 = 96;
    let dpi = unsafe {
        if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok() && dpi_x > 0 {
            dpi_x
        } else {
            96
        }
    };
    Ok((hmon, bounds, dpi))
}

/// Captures an entire monitor at 1:1 physical pixels (`scope="screen"`), using WGC monitor capture
/// (with automatic HDR restoration) and optional GDI `screen_bitblt` fallback.
#[allow(clippy::too_many_arguments)]
pub fn capture_screen_params(
    anchor_hwnd: Option<isize>,
    anchor_point: Option<[i32; 2]>,
    region: Option<Rect>,
    method: &str,
    allow_screen_fallback: bool,
    deadline: Instant,
    cancel: &CancelToken,
) -> AppResult<NewImageParams> {
    poll_esc_if_active();
    if cancel.is_esc_cancelled() {
        return Err(AppError::emergency_stop());
    }
    if cancel.is_client_cancelled() {
        return Err(AppError::new("cancelled", "Capture cancelled by client"));
    }
    if Instant::now() >= deadline {
        return Err(AppError::timeout("Screen capture timed out"));
    }
    if !matches!(method, "auto" | "wgc" | "screen_bitblt" | "bitblt") {
        return Err(AppError::invalid_arg(format!(
            "Unsupported capture method '{method}' for scope='screen' (expected 'auto', 'wgc', or 'screen_bitblt')"
        )));
    }

    let (hmon, mon_rect, dpi) = resolve_target_monitor(anchor_hwnd, anchor_point)?;
    let mon_x = mon_rect.x;
    let mon_y = mon_rect.y;
    let mon_w = mon_rect.w as i32;
    let mon_h = mon_rect.h as i32;
    let hmon_raw = hmon.0 as isize;
    let method_owned = method.to_string();

    let RawCaptureOutput {
        used_method,
        trusted_for_background,
        bgra,
    } = run_bounded_capture(capture_pool(), deadline, cancel, move || {
        let hmon = HMONITOR(hmon_raw as *mut c_void);
        match method_owned.as_str() {
            "auto" => {
                let color_info = wgc::query_monitor_color_info(hmon);
                if let Ok(wgc_buf) =
                    wgc::capture_wgc_monitor_with_color(hmon, mon_w, mon_h, color_info)
                    && !is_bgra_blank(&wgc_buf)
                {
                    Ok(RawCaptureOutput {
                        used_method: "wgc".to_string(),
                        trusted_for_background: false,
                        bgra: wgc_buf,
                    })
                } else if allow_screen_fallback {
                    let blt_buf = capture_monitor_bitblt(mon_x, mon_y, mon_w, mon_h)?;
                    Ok(RawCaptureOutput {
                        used_method: "screen_bitblt".to_string(),
                        trusted_for_background: false,
                        bgra: blt_buf,
                    })
                } else {
                    Err(AppError::guardrail(
                        "capture_unavailable",
                        "WGC monitor capture failed and screen_bitblt fallback is disabled",
                    ))
                }
            }
            "wgc" => {
                let wgc_buf = wgc::capture_wgc_monitor(hmon, mon_w, mon_h)?;
                Ok(RawCaptureOutput {
                    used_method: "wgc".to_string(),
                    trusted_for_background: false,
                    bgra: wgc_buf,
                })
            }
            "screen_bitblt" | "bitblt" => {
                if !allow_screen_fallback {
                    return Err(AppError::guardrail(
                        "capture_unavailable",
                        "screen_bitblt capture is disabled by --no-screen-fallback",
                    ));
                }
                let blt_buf = capture_monitor_bitblt(mon_x, mon_y, mon_w, mon_h)?;
                Ok(RawCaptureOutput {
                    used_method: "screen_bitblt".to_string(),
                    trusted_for_background: false,
                    bgra: blt_buf,
                })
            }
            _ => unreachable!(),
        }
    })?;

    let mut rgba = bgra_dib_to_rgba(&bgra);
    let mut img_w = mon_rect.w;
    let mut img_h = mon_rect.h;
    let mut origin_screen_x = mon_rect.x;
    let mut origin_screen_y = mon_rect.y;
    let mut window_offset_x = 0i32;
    let mut window_offset_y = 0i32;

    if let Some(r) = region {
        if r.x < 0 || r.y < 0 || r.w == 0 || r.h == 0 {
            return Err(AppError::invalid_arg(format!(
                "Invalid capture region [{}, {}, {}, {}]",
                r.x, r.y, r.w, r.h
            )));
        }
        rgba = crop_rgba_slice(&rgba, img_w, img_h, r.x as u32, r.y as u32, r.w, r.h)?;
        origin_screen_x = origin_screen_x.saturating_add(r.x);
        origin_screen_y = origin_screen_y.saturating_add(r.y);
        window_offset_x = window_offset_x.saturating_add(r.x);
        window_offset_y = window_offset_y.saturating_add(r.y);
        img_w = r.w;
        img_h = r.h;
    }

    let source = CaptureSource::new(used_method, trusted_for_background);
    Ok(NewImageParams {
        width: img_w,
        height: img_h,
        rgba,
        hwnd: 0,
        origin_screen_x,
        origin_screen_y,
        window_offset_x,
        window_offset_y,
        dpi,
        client_only: false,
        source,
        pid: 0,
        win_w: mon_rect.w,
        win_h: mon_rect.h,
        client_offset: [0, 0],
        scope: ActionScope::Screen,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn screen_capture_with_options(
    store: &mut ImageRegistry,
    anchor_hwnd: Option<isize>,
    anchor_point: Option<[i32; 2]>,
    region: Option<Rect>,
    method: &str,
    allow_screen_fallback: bool,
    deadline: Instant,
    cancel: &CancelToken,
) -> AppResult<CaptureInfo> {
    let params = capture_screen_params(
        anchor_hwnd,
        anchor_point,
        region,
        method,
        allow_screen_fallback,
        deadline,
        cancel,
    )?;
    let img_w = params.width;
    let img_h = params.height;
    let origin_screen_x = params.origin_screen_x;
    let origin_screen_y = params.origin_screen_y;
    let dpi = params.dpi;
    let used_method = params.source.method.clone();
    let trusted_for_background = params.source.trusted_for_background;
    let summary = store.insert(params)?;

    Ok(CaptureInfo {
        img_id: summary.img_id,
        width: img_w,
        height: img_h,
        hwnd: 0,
        hwnd_hex: format_hwnd(0),
        rect: Rect::new(origin_screen_x, origin_screen_y, img_w, img_h),
        client_offset: [0, 0],
        dpi,
        method: used_method,
        trusted_for_background,
        scope: ActionScope::Screen,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn win_capture_with_options(
    store: &mut ImageRegistry,
    hwnd: isize,
    region: Option<Rect>,
    client_only: bool,
    method: &str,
    allow_screen_fallback: bool,
    deadline: Instant,
    cancel: &CancelToken,
) -> AppResult<CaptureInfo> {
    let params = capture_window_params(
        hwnd,
        region,
        client_only,
        method,
        allow_screen_fallback,
        deadline,
        cancel,
    )?;
    let img_w = params.width;
    let img_h = params.height;
    let origin_screen_x = params.origin_screen_x;
    let origin_screen_y = params.origin_screen_y;
    let client_offset = params.client_offset;
    let dpi = params.dpi;
    let used_method = params.source.method.clone();
    let trusted_for_background = params.source.trusted_for_background;
    let summary = store.insert(params)?;

    Ok(CaptureInfo {
        img_id: summary.img_id,
        width: img_w,
        height: img_h,
        hwnd,
        hwnd_hex: format_hwnd(hwnd),
        rect: Rect::new(origin_screen_x, origin_screen_y, img_w, img_h),
        client_offset,
        dpi,
        method: used_method,
        trusted_for_background,
        scope: ActionScope::Window,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_dib_to_rgba_swaps_red_and_blue_correctly() {
        // BGRA pixels: pure blue [255, 0, 0, 0], pure green [0, 255, 0, 128], pure red [0, 0, 255, 0]
        let bgra = [
            255, 0, 0, 0, // Blue
            0, 255, 0, 128, // Green
            0, 0, 255, 0, // Red
        ];
        let rgba = bgra_dib_to_rgba(&bgra);
        assert_eq!(
            rgba,
            vec![
                0, 0, 255, 255, // RGBA Blue
                0, 255, 0, 255, // RGBA Green
                255, 0, 0, 255, // RGBA Red
            ]
        );
    }

    #[test]
    fn blank_buffer_detection() {
        assert!(is_bgra_blank(&[]));
        assert!(is_bgra_blank(&[0, 0, 0, 0, 0, 0, 0, 255]));
        assert!(!is_bgra_blank(&[0, 0, 1, 0, 0, 0, 0, 0]));
    }

    #[test]
    fn invalid_hwnd_rejected() {
        let mut store = ImageRegistry::new();
        assert!(win_capture(&mut store, 0, None, false, "auto").is_err());
        let err = win_capture(&mut store, 0x1234_5678, None, false, "auto").unwrap_err();
        assert_eq!(err.code, "window_closed");
    }

    #[test]
    fn capture_bounded_worker_times_out_caps_orphans_and_never_registers_late_image() {
        let _lock = crate::platform::overlay::acquire_global_state_test_lock();
        let _ = crate::platform::input::reset_emergency_stop();
        let pool = CapturePool::new();
        let store = ImageRegistry::new();
        let err = run_bounded_capture(
            &pool,
            Instant::now() + Duration::from_millis(40),
            &CancelToken::new(),
            || {
                std::thread::sleep(Duration::from_millis(200));
                Ok(RawCaptureOutput {
                    used_method: "print_window".into(),
                    trusted_for_background: true,
                    bgra: vec![255; 16],
                })
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "timeout");
        assert_eq!(pool.active_orphaned_count(), 1);
        assert_eq!(store.len(), 0);

        let busy_err = run_bounded_capture(
            &pool,
            Instant::now() + Duration::from_millis(100),
            &CancelToken::new(),
            || {
                Ok(RawCaptureOutput {
                    used_method: "print_window".into(),
                    trusted_for_background: true,
                    bgra: vec![255; 16],
                })
            },
        )
        .unwrap_err();
        assert_eq!(busy_err.code, "worker_busy");

        let start = Instant::now();
        while pool.active_orphaned_count() > 0 {
            assert!(start.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(store.len(), 0);
    }
}
