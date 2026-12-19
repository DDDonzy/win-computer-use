use crate::error::{AppError, AppResult};
use crate::platform::window::{get_extended_frame_bounds, rect_from_win32};
use crate::types::Rect;
use std::mem::size_of;
use std::sync::mpsc;
use std::time::Duration;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_DEVICE_INFO_TYPE,
    DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{ERROR_SUCCESS, HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    DISPLAYCONFIG_COLOR_ENCODING, GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MONITORINFOEXW, MonitorFromWindow,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
use windows::core::Interface;

const WGC_FRAME_TIMEOUT: Duration = Duration::from_millis(1500);
const DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO_2: DISPLAYCONFIG_DEVICE_INFO_TYPE =
    DISPLAYCONFIG_DEVICE_INFO_TYPE(15);
const DISPLAYCONFIG_ADVANCED_COLOR_MODE_WCG: i32 = 1;
const DISPLAYCONFIG_ADVANCED_COLOR_MODE_HDR: i32 = 2;

#[repr(C)]
#[derive(Clone, Copy)]
struct DisplayConfigGetAdvancedColorInfo2 {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    value: u32,
    color_encoding: DISPLAYCONFIG_COLOR_ENCODING,
    bits_per_color_channel: u32,
    active_color_mode: i32,
}

impl Default for DisplayConfigGetAdvancedColorInfo2 {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

/// Active Windows Advanced Color / HDR state for the monitor hosting a window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonitorColorInfo {
    /// True when Windows HDR (`DISPLAYCONFIG_ADVANCED_COLOR_MODE_HDR`) is actively driving the monitor.
    pub hdr_enabled: bool,
    /// True when Windows WCG / ACM (`DISPLAYCONFIG_ADVANCED_COLOR_MODE_WCG`) is active without HDR.
    pub wcg_enabled: bool,
    /// Raw Windows `DISPLAYCONFIG_SDR_WHITE_LEVEL` (in thousandths of 80 nits; 1000 = 80 nits, 6000 = 480 nits).
    pub sdr_white_level: u32,
    /// Linear luminance multiplier applied by DWM to SDR content (`sdr_white_level / 1000.0`).
    pub sdr_scale: f32,
}

impl Default for MonitorColorInfo {
    fn default() -> Self {
        Self {
            hdr_enabled: false,
            wcg_enabled: false,
            sdr_white_level: 1000,
            sdr_scale: 1.0,
        }
    }
}

/// Merges multiple CCD paths sharing the same GDI source name (e.g., Windows Clone/Duplicate mode
/// where an HDR monitor and an SDR monitor mirror the same `\\.\DISPLAYx`). Prefers HDR if any
/// cloned target is HDR-active, then WCG, so a cloned SDR monitor never masks HDR restoration.
pub(crate) fn merge_clone_color_info(
    current: Option<MonitorColorInfo>,
    candidate: MonitorColorInfo,
) -> MonitorColorInfo {
    match current {
        None => candidate,
        Some(prev) => {
            if candidate.hdr_enabled && !prev.hdr_enabled {
                candidate
            } else if candidate.hdr_enabled && prev.hdr_enabled {
                if candidate.sdr_white_level > prev.sdr_white_level {
                    candidate
                } else {
                    prev
                }
            } else if !prev.hdr_enabled && candidate.wcg_enabled && !prev.wcg_enabled {
                candidate
            } else {
                prev
            }
        }
    }
}

/// Queries active HDR/WCG state and SDR white level for the monitor containing `hwnd`.
/// Falls back cleanly to standard SDR (`sdr_scale = 1.0`) if CCD APIs are unavailable.
pub fn query_window_color_info(hwnd: HWND) -> MonitorColorInfo {
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    query_monitor_color_info(hmon)
}

/// Queries active HDR/WCG state and SDR white level for a specific `HMONITOR`.
/// Falls back cleanly to standard SDR (`sdr_scale = 1.0`) if CCD APIs are unavailable.
pub fn query_monitor_color_info(hmon: HMONITOR) -> MonitorColorInfo {
    if hmon.is_invalid() {
        return MonitorColorInfo::default();
    }
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let got_mi = unsafe { GetMonitorInfoW(hmon, &mut mi.monitorInfo as *mut MONITORINFO) };
    if !got_mi.as_bool() {
        return MonitorColorInfo::default();
    }
    let mon_name_len = mi
        .szDevice
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(mi.szDevice.len());
    let mon_name = &mi.szDevice[..mon_name_len];
    if mon_name.is_empty() {
        return MonitorColorInfo::default();
    }

    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    let err = unsafe {
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
    };
    if err != ERROR_SUCCESS || path_count == 0 {
        return MonitorColorInfo::default();
    }

    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    let err = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
    };
    if err != ERROR_SUCCESS {
        return MonitorColorInfo::default();
    }
    paths.truncate(path_count as usize);

    let mut matched_color: Option<MonitorColorInfo> = None;

    for path in &paths {
        let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        src_name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        src_name.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
        src_name.header.adapterId = path.sourceInfo.adapterId;
        src_name.header.id = path.sourceInfo.id;
        if unsafe { DisplayConfigGetDeviceInfo(&mut src_name.header) } != 0 {
            continue;
        }
        let src_len = src_name
            .viewGdiDeviceName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(src_name.viewGdiDeviceName.len());
        if &src_name.viewGdiDeviceName[..src_len] != mon_name {
            continue;
        }

        let mut hdr_enabled = false;
        let mut wcg_enabled = false;

        // Prefer Windows 11 24H2+ GET_ADVANCED_COLOR_INFO_2 (type 15) to distinguish HDR vs WCG/ACM.
        let mut color2 = DisplayConfigGetAdvancedColorInfo2::default();
        color2.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO_2;
        color2.header.size = size_of::<DisplayConfigGetAdvancedColorInfo2>() as u32;
        color2.header.adapterId = path.targetInfo.adapterId;
        color2.header.id = path.targetInfo.id;
        if unsafe { DisplayConfigGetDeviceInfo(&mut color2.header) } == 0 {
            hdr_enabled = color2.active_color_mode == DISPLAYCONFIG_ADVANCED_COLOR_MODE_HDR;
            wcg_enabled = color2.active_color_mode == DISPLAYCONFIG_ADVANCED_COLOR_MODE_WCG;
        } else {
            // Fallback for Windows 10 / Windows 11 < 24H2.
            let mut color1 = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO::default();
            color1.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO;
            color1.header.size = size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32;
            color1.header.adapterId = path.targetInfo.adapterId;
            color1.header.id = path.targetInfo.id;
            if unsafe { DisplayConfigGetDeviceInfo(&mut color1.header) } == 0 {
                let flags = unsafe { color1.Anonymous.value };
                hdr_enabled = (flags & 0x2) != 0;
            }
        }

        let mut sdr_white_level = 1000u32;
        if hdr_enabled {
            let mut sdr_info = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
            sdr_info.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL;
            sdr_info.header.size = size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32;
            sdr_info.header.adapterId = path.targetInfo.adapterId;
            sdr_info.header.id = path.targetInfo.id;
            if unsafe { DisplayConfigGetDeviceInfo(&mut sdr_info.header) } == 0
                && sdr_info.SDRWhiteLevel >= 1000
            {
                sdr_white_level = sdr_info.SDRWhiteLevel;
            }
        }

        let sdr_scale = if hdr_enabled {
            (sdr_white_level as f32 / 1000.0).max(1.0)
        } else {
            1.0
        };
        let candidate = MonitorColorInfo {
            hdr_enabled,
            wcg_enabled,
            sdr_white_level,
            sdr_scale,
        };
        matched_color = Some(merge_clone_color_info(matched_color, candidate));
    }

    matched_color.unwrap_or_default()
}

/// Converts an IEEE 754 binary16 (half-precision float) bit pattern to `f32`.
#[inline]
pub(crate) fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits & 0x8000) as u32) << 16;
    let exp = ((bits >> 10) & 0x1F) as u32;
    let frac = (bits & 0x03FF) as u32;

    if exp == 0 {
        if frac == 0 {
            return f32::from_bits(sign);
        }
        // Subnormal binary16: (-1)^sign * 2^-14 * (frac / 2^10) = frac * 2^-24
        let val = (frac as f32) * (1.0 / 16_777_216.0);
        return if sign != 0 { -val } else { val };
    }
    if exp == 31 {
        // Inf or NaN
        return f32::from_bits(sign | 0x7F80_0000 | (frac << 13));
    }
    let f32_exp = (exp + (127 - 15)) << 23;
    let f32_frac = frac << 13;
    f32::from_bits(sign | f32_exp | f32_frac)
}

/// Standard sRGB OETF (linear `[0.0, 1.0]` -> 8-bit sRGB `[0, 255]`), accelerated via a
/// 4096-entry lookup table for fast FP16 frame conversion.
#[inline]
pub(crate) fn linear_to_srgb_u8(linear: f32) -> u8 {
    static SRGB_LUT: std::sync::OnceLock<[u8; 4096]> = std::sync::OnceLock::new();
    if !linear.is_finite() || linear <= 0.0 {
        return 0;
    }
    if linear >= 1.0 {
        return 255;
    }
    if linear <= 0.003_130_8 {
        return (linear * 12.92 * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
    }
    let lut = SRGB_LUT.get_or_init(|| {
        let mut table = [0u8; 4096];
        for (i, slot) in table.iter_mut().enumerate() {
            let x = (i as f32) / 4095.0;
            let srgb = if x <= 0.003_130_8 {
                x * 12.92
            } else {
                1.055 * x.powf(1.0 / 2.4) - 0.055
            };
            *slot = (srgb * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        }
        table
    });
    let idx = (linear * 4095.0 + 0.5) as usize;
    lut[idx.min(4095)]
}

/// Converts a single scRGB linear pixel `(r, g, b)` (where SDR paper white is `sdr_scale`)
/// into SDR sRGB `[B, G, R, 255]`.
///
/// - Pixels within SDR `[0.0, 1.0]` after dividing by `sdr_scale` map with 1:1 exact sRGB accuracy.
/// - True HDR highlights above `1.0` preserve hue via max-channel ratio normalization instead of
///   per-channel hard clipping (which shifts orange/red toward yellow/white).
#[inline]
pub(crate) fn scrgb_pixel_to_bgra8(r: f32, g: f32, b: f32, sdr_scale: f32) -> [u8; 4] {
    let inv = 1.0 / sdr_scale.max(1.0);
    let mut lr = if r.is_finite() {
        (r * inv).max(0.0)
    } else {
        0.0
    };
    let mut lg = if g.is_finite() {
        (g * inv).max(0.0)
    } else {
        0.0
    };
    let mut lb = if b.is_finite() {
        (b * inv).max(0.0)
    } else {
        0.0
    };

    let max_c = lr.max(lg).max(lb);
    if max_c > 1.0 {
        // Hue-preserving highlight compression above SDR paper white (1.0):
        // smoothly maps highlights without distorting SDR [0..1] white/colors.
        let scale = 1.0 / max_c;
        lr *= scale;
        lg *= scale;
        lb *= scale;
    }

    [
        linear_to_srgb_u8(lb),
        linear_to_srgb_u8(lg),
        linear_to_srgb_u8(lr),
        255,
    ]
}

/// Converts a D3D11 `DXGI_FORMAT_R16G16B16A16_FLOAT` staging map into tightly packed BGRA8.
pub(crate) fn convert_fp16_rows_to_bgra8(
    src_base: *const u8,
    tex_w: usize,
    tex_h: usize,
    row_pitch: usize,
    sdr_scale: f32,
) -> Vec<u8> {
    let mut bgra = vec![0u8; tex_w * tex_h * 4];
    for row in 0..tex_h {
        let src_row =
            unsafe { std::slice::from_raw_parts(src_base.add(row * row_pitch), tex_w * 8) };
        let dst_row = &mut bgra[row * tex_w * 4..(row + 1) * tex_w * 4];
        for col in 0..tex_w {
            let off = col * 8;
            let r = f16_to_f32(u16::from_le_bytes([src_row[off], src_row[off + 1]]));
            let g = f16_to_f32(u16::from_le_bytes([src_row[off + 2], src_row[off + 3]]));
            let b = f16_to_f32(u16::from_le_bytes([src_row[off + 4], src_row[off + 5]]));
            let px = scrgb_pixel_to_bgra8(r, g, b, sdr_scale);
            let doff = col * 4;
            dst_row[doff..doff + 4].copy_from_slice(&px);
        }
    }
    bgra
}

fn create_d3d11_device() -> AppResult<(ID3D11Device, ID3D11DeviceContext)> {
    let try_driver =
        |driver: D3D_DRIVER_TYPE| -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            unsafe {
                D3D11CreateDevice(
                    None,
                    driver,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )?;
            }
            Ok((device.unwrap(), context.unwrap()))
        };

    try_driver(D3D_DRIVER_TYPE_HARDWARE)
        .or_else(|_| try_driver(D3D_DRIVER_TYPE_WARP))
        .map_err(|e| AppError::win32(format!("D3D11CreateDevice failed for WGC: {e}")))
}

/// Fits a WGC frame `(src_w, src_h)` into the exact `GetWindowRect` canvas `(target_w, target_h)`.
/// On Windows 10/11, WGC captures DWM extended frame bounds (without the ~7px invisible resize
/// shadow), so we offset using `DWMWA_EXTENDED_FRAME_BOUNDS` to keep `win_click` coordinates 1:1.
pub(crate) fn align_wgc_bgra_to_window_rect(
    src_bgra: Vec<u8>,
    src_w: u32,
    src_h: u32,
    win_rect: Rect,
    ext_rect: Rect,
) -> Vec<u8> {
    let target_w = win_rect.w;
    let target_h = win_rect.h;
    if src_w == target_w && src_h == target_h {
        return src_bgra;
    }
    let dst_w = target_w as usize;
    let dst_h = target_h as usize;
    let mut dst = vec![0u8; dst_w * dst_h * 4];
    let ext_matches_src = ext_rect.w.abs_diff(src_w) <= 32 && ext_rect.h.abs_diff(src_h) <= 32;
    let raw_off_x = ext_rect.x - win_rect.x;
    let raw_off_y = ext_rect.y - win_rect.y;
    let (offset_x, offset_y) = if ext_matches_src && raw_off_x.abs() <= 64 && raw_off_y.abs() <= 64
    {
        (raw_off_x, raw_off_y)
    } else {
        (0, 0)
    };

    for sy in 0..(src_h as i32) {
        let dy = sy + offset_y;
        if dy < 0 || dy >= target_h as i32 {
            continue;
        }
        let copy_x0 = (-offset_x).max(0);
        let copy_x1 = (src_w as i32).min(target_w as i32 - offset_x);
        if copy_x1 <= copy_x0 {
            continue;
        }
        let dx0 = (copy_x0 + offset_x) as usize;
        let sx0 = copy_x0 as usize;
        let len_bytes = ((copy_x1 - copy_x0) as usize) * 4;
        let src_start = (sy as usize) * (src_w as usize) * 4 + sx0 * 4;
        let dst_start = (dy as usize) * dst_w * 4 + dx0 * 4;
        dst[dst_start..dst_start + len_bytes]
            .copy_from_slice(&src_bgra[src_start..src_start + len_bytes]);
    }
    dst
}

struct WgcCleanupGuard {
    session: Option<GraphicsCaptureSession>,
    frame_pool: Option<Direct3D11CaptureFramePool>,
}

impl Drop for WgcCleanupGuard {
    fn drop(&mut self) {
        if let Some(s) = self.session.take() {
            let _ = s.Close();
        }
        if let Some(p) = self.frame_pool.take() {
            let _ = p.Close();
        }
    }
}

/// Captures a single background-safe frame of `hwnd` using `Windows.Graphics.Capture` (WGC),
/// aligned to `GetWindowRect` dimensions `(win_w, win_h)` as tightly packed BGRA8 bytes.
///
/// Automatically detects HDR displays and captures in `R16G16B16A16Float` scRGB with
/// `SDRWhiteLevel` normalization + sRGB OETF to prevent HDR white clipping and color distortion.
pub fn capture_wgc_window(hwnd: HWND, win_w: i32, win_h: i32) -> AppResult<Vec<u8>> {
    let color_info = query_window_color_info(hwnd);
    capture_wgc_window_with_color(hwnd, win_w, win_h, color_info)
}

fn capture_wgc_item_bgra(
    item: GraphicsCaptureItem,
    color_info: MonitorColorInfo,
) -> AppResult<(Vec<u8>, u32, u32)> {
    let item_size = item
        .Size()
        .map_err(|e| AppError::win32(format!("WGC item.Size() failed: {e}")))?;
    if item_size.Width <= 0 || item_size.Height <= 0 {
        return Err(AppError::win32("WGC item has empty size"));
    }

    let (d3d_device, d3d_context) = create_d3d11_device()?;
    let dxgi_device: IDXGIDevice = d3d_device
        .cast()
        .map_err(|e| AppError::win32(format!("WGC cast IDXGIDevice failed: {e}")))?;
    let inspectable =
        unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }.map_err(|e| {
            AppError::win32(format!("CreateDirect3D11DeviceFromDXGIDevice failed: {e}"))
        })?;
    let winrt_device: IDirect3DDevice = inspectable
        .cast()
        .map_err(|e| AppError::win32(format!("WGC cast IDirect3DDevice failed: {e}")))?;

    let use_fp16 = color_info.hdr_enabled;
    let pixel_format = if use_fp16 {
        DirectXPixelFormat::R16G16B16A16Float
    } else {
        DirectXPixelFormat::B8G8R8A8UIntNormalized
    };

    let frame_pool =
        Direct3D11CaptureFramePool::CreateFreeThreaded(&winrt_device, pixel_format, 1, item_size)
            .map_err(|e| AppError::win32(format!("WGC CreateFreeThreaded failed: {e}")))?;

    let (tx, rx) = mpsc::sync_channel::<()>(1);
    let handler = TypedEventHandler::<Direct3D11CaptureFramePool, windows::core::IInspectable>::new(
        move |_sender, _args| {
            let _ = tx.try_send(());
            Ok(())
        },
    );
    frame_pool
        .FrameArrived(&handler)
        .map_err(|e| AppError::win32(format!("WGC FrameArrived registration failed: {e}")))?;

    let session = frame_pool
        .CreateCaptureSession(&item)
        .map_err(|e| AppError::win32(format!("WGC CreateCaptureSession failed: {e}")))?;
    let _ = session.SetIsCursorCaptureEnabled(false);
    let _ = session.SetIsBorderRequired(false);

    let cleanup = WgcCleanupGuard {
        session: Some(session),
        frame_pool: Some(frame_pool),
    };

    cleanup
        .session
        .as_ref()
        .unwrap()
        .StartCapture()
        .map_err(|e| AppError::win32(format!("WGC StartCapture failed: {e}")))?;

    rx.recv_timeout(WGC_FRAME_TIMEOUT)
        .map_err(|_| AppError::timeout("WGC frame capture timed out"))?;

    let frame = cleanup
        .frame_pool
        .as_ref()
        .unwrap()
        .TryGetNextFrame()
        .map_err(|e| AppError::win32(format!("WGC TryGetNextFrame failed: {e}")))?;

    let surface = frame
        .Surface()
        .map_err(|e| AppError::win32(format!("WGC frame.Surface() failed: {e}")))?;
    let access: IDirect3DDxgiInterfaceAccess = surface.cast().map_err(|e| {
        AppError::win32(format!("WGC cast IDirect3DDxgiInterfaceAccess failed: {e}"))
    })?;
    let src_tex: ID3D11Texture2D = unsafe { access.GetInterface() }
        .map_err(|e| AppError::win32(format!("WGC GetInterface<ID3D11Texture2D> failed: {e}")))?;

    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { src_tex.GetDesc(&mut desc) };
    let tex_w = desc.Width;
    let tex_h = desc.Height;
    if tex_w == 0 || tex_h == 0 {
        let _ = frame.Close();
        return Err(AppError::win32("WGC texture has zero dimensions"));
    }

    let mut staging_desc = desc;
    staging_desc.Usage = D3D11_USAGE_STAGING;
    staging_desc.BindFlags = 0;
    staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    staging_desc.MiscFlags = 0;

    let mut staging_opt: Option<ID3D11Texture2D> = None;
    unsafe {
        d3d_device
            .CreateTexture2D(&staging_desc, None, Some(&mut staging_opt))
            .map_err(|e| AppError::win32(format!("WGC CreateTexture2D staging failed: {e}")))?;
    }
    let staging = staging_opt.unwrap();

    unsafe {
        d3d_context.CopyResource(&staging, &src_tex);
    }

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        d3d_context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| AppError::win32(format!("WGC staging Map failed: {e}")))?;
    }

    let pitch = mapped.RowPitch as usize;
    let bgra = unsafe {
        let src_base = mapped.pData as *const u8;
        let out = if use_fp16 {
            convert_fp16_rows_to_bgra8(
                src_base,
                tex_w as usize,
                tex_h as usize,
                pitch,
                color_info.sdr_scale,
            )
        } else {
            let row_bytes = (tex_w as usize) * 4;
            let mut buf = vec![0u8; row_bytes * (tex_h as usize)];
            for row in 0..(tex_h as usize) {
                let src_ptr = src_base.add(row * pitch);
                let dst_slice = &mut buf[row * row_bytes..(row + 1) * row_bytes];
                std::ptr::copy_nonoverlapping(src_ptr, dst_slice.as_mut_ptr(), row_bytes);
            }
            buf
        };
        d3d_context.Unmap(&staging, 0);
        out
    };

    let _ = frame.Close();
    drop(cleanup);
    Ok((bgra, tex_w, tex_h))
}

fn create_wgc_interop() -> AppResult<IGraphicsCaptureItemInterop> {
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
    let supported = GraphicsCaptureSession::IsSupported().unwrap_or(false);
    if !supported {
        return Err(AppError::win32(
            "Windows.Graphics.Capture is not supported on this system",
        ));
    }
    windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .map_err(|e| AppError::win32(format!("WGC interop factory failed: {e}")))
}

pub(crate) fn capture_wgc_window_with_color(
    hwnd: HWND,
    win_w: i32,
    win_h: i32,
    color_info: MonitorColorInfo,
) -> AppResult<Vec<u8>> {
    if win_w <= 0 || win_h <= 0 {
        return Err(AppError::invalid_arg(
            "WGC capture requires positive window dimensions",
        ));
    }
    let interop = create_wgc_interop()?;
    let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd) }
        .map_err(|e| AppError::win32(format!("WGC CreateForWindow failed: {e}")))?;
    let (bgra, tex_w, tex_h) = capture_wgc_item_bgra(item, color_info)?;

    let mut wr = RECT::default();
    let _ = unsafe { GetWindowRect(hwnd, &mut wr) };
    let mut win_rect = rect_from_win32(wr);
    win_rect.w = win_w as u32;
    win_rect.h = win_h as u32;
    let ext_rect = get_extended_frame_bounds(hwnd, win_rect);

    Ok(align_wgc_bgra_to_window_rect(
        bgra, tex_w, tex_h, win_rect, ext_rect,
    ))
}

/// Captures a single full-monitor frame of `hmon` using `Windows.Graphics.Capture` (WGC),
/// with automatic HDR FP16 scRGB -> sRGB restoration.
pub fn capture_wgc_monitor(hmon: HMONITOR, mon_w: i32, mon_h: i32) -> AppResult<Vec<u8>> {
    let color_info = query_monitor_color_info(hmon);
    capture_wgc_monitor_with_color(hmon, mon_w, mon_h, color_info)
}

pub(crate) fn capture_wgc_monitor_with_color(
    hmon: HMONITOR,
    mon_w: i32,
    mon_h: i32,
    color_info: MonitorColorInfo,
) -> AppResult<Vec<u8>> {
    if hmon.is_invalid() {
        return Err(AppError::invalid_arg("WGC monitor handle is invalid"));
    }
    if mon_w <= 0 || mon_h <= 0 {
        return Err(AppError::invalid_arg(
            "WGC capture requires positive monitor dimensions",
        ));
    }
    let interop = create_wgc_interop()?;
    let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(hmon) }
        .map_err(|e| AppError::win32(format!("WGC CreateForMonitor failed: {e}")))?;
    let (bgra, tex_w, tex_h) = capture_wgc_item_bgra(item, color_info)?;
    let target = Rect::new(0, 0, mon_w as u32, mon_h as u32);
    Ok(align_wgc_bgra_to_window_rect(
        bgra,
        tex_w,
        tex_h,
        target,
        Rect::new(0, 0, tex_w, tex_h),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn align_wgc_bgra_preserves_exact_size_and_offsets_extended_bounds() {
        // Exact match returns unchanged.
        let exact = vec![10, 20, 30, 255, 40, 50, 60, 255];
        let r_exact = Rect::new(100, 200, 2, 1);
        assert_eq!(
            align_wgc_bgra_to_window_rect(exact.clone(), 2, 1, r_exact, r_exact),
            exact
        );

        // 2x2 WGC extended-frame texture placed inside 4x4 window rect with (+1, +1) shadow offset.
        let mut src = Vec::new();
        for i in 1u8..=4 {
            src.extend_from_slice(&[i, i * 10, i * 20, 255]);
        }
        let aligned = align_wgc_bgra_to_window_rect(
            src,
            2,
            2,
            Rect::new(100, 200, 4, 4),
            Rect::new(101, 201, 2, 2),
        );
        assert_eq!(aligned.len(), 4 * 4 * 4);
        // Pixel (0, 0) in window rect is padding (0,0,0,0).
        assert_eq!(&aligned[0..4], &[0, 0, 0, 0]);
        // Pixel (1, 1) in window rect maps to WGC pixel (0, 0) = [1, 10, 20, 255].
        let idx_1_1 = (4 + 1) * 4;
        assert_eq!(&aligned[idx_1_1..idx_1_1 + 4], &[1, 10, 20, 255]);
        // Pixel (2, 2) in window rect maps to WGC pixel (1, 1) = [4, 40, 80, 255].
        let idx_2_2 = (2 * 4 + 2) * 4;
        assert_eq!(&aligned[idx_2_2..idx_2_2 + 4], &[4, 40, 80, 255]);
    }

    #[test]
    fn f16_to_f32_decodes_normals_subnormals_zero_and_specials() {
        assert_eq!(f16_to_f32(0x0000), 0.0);
        assert_eq!(f16_to_f32(0x3C00), 1.0);
        assert_eq!(f16_to_f32(0xBC00), -1.0);
        assert_eq!(f16_to_f32(0x3800), 0.5);
        assert_eq!(f16_to_f32(0x4600), 6.0);
        assert!((f16_to_f32(0x0001) - (1.0 / 16_777_216.0)).abs() < 1e-10);
        assert!(f16_to_f32(0x7C00).is_infinite());
        assert!(f16_to_f32(0x7E00).is_nan());
    }

    #[test]
    fn scrgb_to_bgra8_restores_sdr_under_hdr_white_level_and_preserves_highlight_hue() {
        // Pure black stays black, SDR white (6.0 at 480 nits) maps exactly to 255.
        assert_eq!(scrgb_pixel_to_bgra8(0.0, 0.0, 0.0, 6.0), [0, 0, 0, 255]);
        assert_eq!(
            scrgb_pixel_to_bgra8(6.0, 6.0, 6.0, 6.0),
            [255, 255, 255, 255]
        );

        // Blender dark viewport #3F3F3F (63/255 ≈ 0.247 -> linear ≈ 0.0497; * 6.0 ≈ 0.2983).
        let dark = scrgb_pixel_to_bgra8(0.2983, 0.2983, 0.2983, 6.0);
        assert!((dark[0] as i32 - 63).abs() <= 1, "got {dark:?}");
        assert_eq!(dark[0], dark[1]);
        assert_eq!(dark[1], dark[2]);

        // True HDR highlight above SDR white (orange R=12.0, G=3.84, B=0.0 at 6.0 scale -> 2.0, 0.64, 0.0)
        // preserves orange hue (R=255, G < 200, B=0) instead of hard-clipping toward yellow.
        let orange = scrgb_pixel_to_bgra8(12.0, 3.84, 0.0, 6.0);
        assert_eq!(orange[2], 255); // R
        assert!(orange[1] > 120 && orange[1] < 180, "G={}", orange[1]);
        assert_eq!(orange[0], 0); // B
    }

    #[test]
    fn convert_fp16_rows_handles_stride_padding() {
        // 2x1 FP16 image with row pitch 24 bytes (16 bytes pixels + 8 bytes padding):
        // pixel 0 = (6.0, 0.0, 0.0, 1.0) -> red at sdr_scale=6.0 -> BGRA [0, 0, 255, 255]
        // pixel 1 = (0.0, 6.0, 0.0, 1.0) -> green at sdr_scale=6.0 -> BGRA [0, 255, 0, 255]
        let mut raw = [0u8; 24];
        let six = 0x4600u16.to_le_bytes();
        let one = 0x3C00u16.to_le_bytes();
        raw[0..2].copy_from_slice(&six);
        raw[6..8].copy_from_slice(&one);
        raw[10..12].copy_from_slice(&six);
        raw[14..16].copy_from_slice(&one);

        let bgra = convert_fp16_rows_to_bgra8(raw.as_ptr(), 2, 1, 24, 6.0);
        assert_eq!(bgra, vec![0, 0, 255, 255, 0, 255, 0, 255]);
    }

    #[test]
    fn merge_clone_color_info_prefers_hdr_over_sdr_and_wcg() {
        let sdr = MonitorColorInfo::default();
        let wcg = MonitorColorInfo {
            hdr_enabled: false,
            wcg_enabled: true,
            sdr_white_level: 1000,
            sdr_scale: 1.0,
        };
        let hdr_low = MonitorColorInfo {
            hdr_enabled: true,
            wcg_enabled: false,
            sdr_white_level: 3000,
            sdr_scale: 3.0,
        };
        let hdr_high = MonitorColorInfo {
            hdr_enabled: true,
            wcg_enabled: false,
            sdr_white_level: 6000,
            sdr_scale: 6.0,
        };

        assert_eq!(merge_clone_color_info(Some(sdr), wcg), wcg);
        assert_eq!(merge_clone_color_info(Some(sdr), hdr_high), hdr_high);
        assert_eq!(merge_clone_color_info(Some(hdr_high), sdr), hdr_high);
        assert_eq!(merge_clone_color_info(Some(hdr_low), hdr_high), hdr_high);
        assert_eq!(merge_clone_color_info(Some(hdr_high), hdr_low), hdr_high);
    }
}
