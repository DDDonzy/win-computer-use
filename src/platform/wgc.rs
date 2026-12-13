use crate::error::{AppError, AppResult};
use crate::platform::window::{get_extended_frame_bounds, rect_from_win32};
use crate::types::Rect;
use std::sync::mpsc;
use std::time::Duration;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
use windows::core::Interface;

const WGC_FRAME_TIMEOUT: Duration = Duration::from_millis(1500);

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
    let offset_x = ext_rect.x - win_rect.x;
    let offset_y = ext_rect.y - win_rect.y;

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
pub fn capture_wgc_window(hwnd: HWND, win_w: i32, win_h: i32) -> AppResult<Vec<u8>> {
    if win_w <= 0 || win_h <= 0 {
        return Err(AppError::invalid_arg(
            "WGC capture requires positive window dimensions",
        ));
    }

    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }

    let supported = GraphicsCaptureSession::IsSupported().unwrap_or(false);
    if !supported {
        return Err(AppError::win32(
            "Windows.Graphics.Capture is not supported on this system",
        ));
    }

    let interop: IGraphicsCaptureItemInterop =
        windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| AppError::win32(format!("WGC interop factory failed: {e}")))?;
    let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd) }
        .map_err(|e| AppError::win32(format!("WGC CreateForWindow failed: {e}")))?;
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

    let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &winrt_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        1,
        item_size,
    )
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

    let row_bytes = (tex_w as usize) * 4;
    let pitch = mapped.RowPitch as usize;
    let mut bgra = vec![0u8; row_bytes * (tex_h as usize)];
    unsafe {
        let src_base = mapped.pData as *const u8;
        for row in 0..(tex_h as usize) {
            let src_ptr = src_base.add(row * pitch);
            let dst_slice = &mut bgra[row * row_bytes..(row + 1) * row_bytes];
            std::ptr::copy_nonoverlapping(src_ptr, dst_slice.as_mut_ptr(), row_bytes);
        }
        d3d_context.Unmap(&staging, 0);
    }

    let _ = frame.Close();
    drop(cleanup);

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
}
