use crate::config::{DEFAULT_MAX_TURN_MS, TARGET_DESKTOP_NAME};
pub use crate::platform::desktop::{
    query_thread_desktop, try_switch_thread_desktop_to_default as try_switch_to_default_desktop,
};
use crate::types::{
    CapabilitiesArgs, CapabilitiesReport, DesktopInfo, DpiInfo, ImeInfo, MonitorInfo, OcrInfo,
    Rect, ServerInfo, SessionInfo, TiersInfo, format_hwnd,
};
use std::sync::Once;
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
use windows::Win32::UI::HiDpi::{
    AreDpiAwarenessContextsEqual, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, DPI_AWARENESS_CONTEXT_SYSTEM_AWARE,
    DPI_AWARENESS_CONTEXT_UNAWARE, GetDpiForMonitor, GetDpiForSystem, GetThreadDpiAwarenessContext,
    MDT_EFFECTIVE_DPI, PROCESS_PER_MONITOR_DPI_AWARE, SetProcessDpiAwareness,
    SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
use windows::core::BOOL;

const MONITORINFOF_PRIMARY_FLAG: u32 = 1;

static DPI_INIT_ONCE: Once = Once::new();

/// Initializes PerMonitorV2 DPI awareness for the process (idempotent).
pub fn init_dpi_awareness() {
    DPI_INIT_ONCE.call_once(|| unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_err() {
            let _ = SetProcessDpiAwareness(PROCESS_PER_MONITOR_DPI_AWARE);
        }
    });
}

pub fn query_dpi_awareness_name() -> String {
    unsafe {
        let ctx = GetThreadDpiAwarenessContext();
        if AreDpiAwarenessContextsEqual(ctx, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).as_bool() {
            "PerMonitorV2".to_string()
        } else if AreDpiAwarenessContextsEqual(ctx, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE)
            .as_bool()
        {
            "PerMonitor".to_string()
        } else if AreDpiAwarenessContextsEqual(ctx, DPI_AWARENESS_CONTEXT_SYSTEM_AWARE).as_bool() {
            "System".to_string()
        } else if AreDpiAwarenessContextsEqual(ctx, DPI_AWARENESS_CONTEXT_UNAWARE).as_bool() {
            "Unaware".to_string()
        } else {
            "Unknown".to_string()
        }
    }
}

pub fn query_system_dpi() -> u32 {
    unsafe {
        let dpi = GetDpiForSystem();
        if dpi == 0 { 96 } else { dpi }
    }
}

struct MonitorCollectCtx {
    system_dpi: u32,
    monitors: Vec<MonitorInfo>,
}

unsafe extern "system" fn enum_monitor_cb(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _lprect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    unsafe {
        let ctx = &mut *(lparam.0 as *mut MonitorCollectCtx);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmonitor, &mut mi).as_bool() {
            let mut dpi_x: u32 = ctx.system_dpi;
            let mut dpi_y: u32 = ctx.system_dpi;
            if GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_err()
                || dpi_x == 0
            {
                dpi_x = ctx.system_dpi;
            }
            let bounds = rect_from_win32(mi.rcMonitor);
            let work_area = rect_from_win32(mi.rcWork);
            let primary = (mi.dwFlags & MONITORINFOF_PRIMARY_FLAG) != 0;
            ctx.monitors.push(MonitorInfo {
                handle: format_hwnd(hmonitor.0 as isize),
                primary,
                bounds,
                work_area,
                dpi: dpi_x,
                scale: dpi_x as f64 / 96.0,
            });
        }
        BOOL(1)
    }
}

fn rect_from_win32(r: RECT) -> Rect {
    Rect {
        x: r.left,
        y: r.top,
        w: (r.right - r.left).max(0) as u32,
        h: (r.bottom - r.top).max(0) as u32,
    }
}

pub fn enumerate_monitors(system_dpi: u32) -> Vec<MonitorInfo> {
    let mut ctx = MonitorCollectCtx {
        system_dpi,
        monitors: Vec::new(),
    };
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitor_cb),
            LPARAM(&mut ctx as *mut MonitorCollectCtx as isize),
        );
    }
    ctx.monitors
}

pub fn collect_capabilities(args: &CapabilitiesArgs, session: SessionInfo) -> CapabilitiesReport {
    collect_capabilities_with_probes(args, session, None, None)
}

pub fn collect_capabilities_with_probes(
    args: &CapabilitiesArgs,
    session: SessionInfo,
    ime_override: Option<ImeInfo>,
    ocr_override: Option<OcrInfo>,
) -> CapabilitiesReport {
    collect_capabilities_with_config(
        args,
        session,
        ime_override,
        ocr_override,
        DEFAULT_MAX_TURN_MS,
        crate::platform::overlay::current_esc_monitor_mode(),
    )
}

pub fn collect_capabilities_with_config(
    args: &CapabilitiesArgs,
    session: SessionInfo,
    ime_override: Option<ImeInfo>,
    ocr_override: Option<OcrInfo>,
    max_turn_ms: u64,
    esc_monitor: &str,
) -> CapabilitiesReport {
    init_dpi_awareness();
    let system_dpi = query_system_dpi();
    let monitors = if args.include_monitors {
        enumerate_monitors(system_dpi)
    } else {
        Vec::new()
    };

    let ime = ime_override.unwrap_or_else(|| {
        let fg = unsafe { GetForegroundWindow() };
        ImeInfo {
            foreground_hwnd: format_hwnd(fg.0 as isize),
            ime_open: false,
            layout_klid: "unknown".to_string(),
        }
    });

    let ocr = if args.include_ocr_languages {
        ocr_override.unwrap_or(OcrInfo {
            available: false,
            languages: Vec::new(),
        })
    } else {
        OcrInfo {
            available: ocr_override.map(|o| o.available).unwrap_or(false),
            languages: Vec::new(),
        }
    };

    CapabilitiesReport {
        server: ServerInfo {
            name: env!("CARGO_PKG_NAME").to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            sandbox: concat!("rustpython-", env!("RUSTPYTHON_VERSION")).to_string(),
            max_turn_ms,
            esc_monitor: esc_monitor.to_string(),
        },
        dpi: DpiInfo {
            awareness: query_dpi_awareness_name(),
            system_dpi,
            monitors,
        },
        desktop: DesktopInfo {
            thread_desktop: query_thread_desktop(),
            launch_target_desktop: TARGET_DESKTOP_NAME.to_string(),
        },
        ime,
        ocr,
        tiers: TiersInfo {
            tier1_uia: true,
            tier2_win32_bg: true,
            tier3_takeover: true,
            app_launch: true,
        },
        session,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_report_has_valid_dpi_and_desktop() {
        let report = collect_capabilities(&CapabilitiesArgs::default(), SessionInfo::default());
        assert_eq!(report.server.name, "win-computer-use");
        assert_eq!(
            report.server.sandbox,
            concat!("rustpython-", env!("RUSTPYTHON_VERSION"))
        );
        assert!(report.dpi.system_dpi >= 96);
        assert!(!report.desktop.thread_desktop.is_empty());
        assert_eq!(report.desktop.launch_target_desktop, "WinSta0\\Default");
        assert!(!report.dpi.monitors.is_empty());
    }
}
