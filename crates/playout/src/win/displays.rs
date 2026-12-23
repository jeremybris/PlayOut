//! `screen`: the displays, read from Windows on every call (it takes microseconds, and is never out of date).

use std::hash::{Hash, Hasher};
use std::sync::OnceLock;

use playout_core::host::{Bounds, Display};
use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, MonitorFromWindow, HDC, HMONITOR, MONITORINFO,
    MONITORINFOEXW, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

use crate::display_layout::{layout, to_physical, Physical};

/// `--force-device-scale-factor`: every display counts as having this scale (screenshot runs).
static FORCED_SCALE: OnceLock<f64> = OnceLock::new();

/// Take the forced scale from the web view's switches, once, before the first window.
pub fn force_scale_from(switches: &[String]) {
    let forced = switches
        .iter()
        .find_map(|s| s.strip_prefix("--force-device-scale-factor="))
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0);
    if let Some(scale) = forced {
        let _ = FORCED_SCALE.set(scale);
    }
}

pub fn forced_scale() -> Option<f64> {
    FORCED_SCALE.get().copied()
}

pub fn bounds_of(rect: &RECT) -> Bounds {
    Bounds::new(
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
    )
}

struct Monitor {
    name: String,
    primary: bool,
    bounds: Bounds,
    work: Bounds,
    scale: f64,
}

unsafe extern "system" fn collect(monitor: HMONITOR, _: HDC, _: *mut RECT, out: LPARAM) -> BOOL {
    // SAFETY: `out` is the Vec `monitors` passes, alive while EnumDisplayMonitors runs.
    let out = unsafe { &mut *(out.0 as *mut Vec<HMONITOR>) };
    out.push(monitor);
    true.into()
}

fn describe(monitor: HMONITOR) -> Option<Monitor> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: `info` is a MONITORINFOEXW and says so in cbSize.
    if !unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast::<MONITORINFO>()) }.as_bool() {
        return None;
    }
    let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
    // SAFETY: plain out parameters.
    let _ = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
    let length = info
        .szDevice
        .iter()
        .position(|c| *c == 0)
        .unwrap_or(info.szDevice.len());
    Some(Monitor {
        name: String::from_utf16_lossy(&info.szDevice[..length]),
        primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        bounds: bounds_of(&info.monitorInfo.rcMonitor),
        work: bounds_of(&info.monitorInfo.rcWork),
        scale: forced_scale().unwrap_or(f64::from(dpi_x.max(1)) / 96.0),
    })
}

/// Every display. Empty when Windows has none (a session without a screen).
pub fn displays() -> Vec<Display> {
    let mut handles: Vec<HMONITOR> = Vec::new();
    // SAFETY: the callback gets the address of `handles`, which outlives the call.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM((&raw mut handles) as isize),
        )
    };
    let monitors: Vec<Monitor> = handles.into_iter().filter_map(describe).collect();
    let physical: Vec<Physical> = monitors
        .iter()
        .map(|m| Physical {
            bounds: m.bounds,
            scale: m.scale,
        })
        .collect();
    let primary = monitors.iter().position(|m| m.primary).unwrap_or(0);
    monitors
        .into_iter()
        .zip(layout(&physical, primary))
        .map(|(m, bounds)| {
            let dip = |v: i32| (f64::from(v) / m.scale).round() as i32;
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            m.name.hash(&mut hasher);
            Display {
                // Positive and exact as a JavaScript number, as Chromium's ids are.
                id: (hasher.finish() & 0x001F_FFFF_FFFF_FFFF) as i64,
                bounds,
                work_area: Bounds::new(
                    bounds.x + dip(m.work.x - m.bounds.x),
                    bounds.y + dip(m.work.y - m.bounds.y),
                    dip(m.work.width),
                    dip(m.work.height),
                ),
                scale_factor: m.scale,
                primary: m.primary,
                physical_bounds: Some(m.bounds),
                device_name: Some(m.name),
            }
        })
        .collect()
}

/// A rectangle in device-independent pixels as physical pixels, and the scale used.
pub fn dip_to_physical(rect: Bounds) -> (Bounds, f64) {
    let displays = displays();
    match playout_core::host::match_display(&displays, rect) {
        Some(d) => (
            to_physical(rect, d.bounds, d.physical(), d.scale_factor),
            d.scale_factor,
        ),
        None => (rect, 1.0),
    }
}

/// How many physical pixels a device-independent one is in this window.
pub fn window_scale(hwnd: HWND) -> f64 {
    // SAFETY: a stale handle answers 0.
    forced_scale().unwrap_or_else(|| match unsafe { GetDpiForWindow(hwnd) } {
        0 => 1.0,
        dpi => f64::from(dpi) / 96.0,
    })
}

/// A window's rectangle on the screen in device-independent pixels.
pub fn window_dip(hwnd: HWND, rect: Bounds) -> Bounds {
    let scale = window_scale(hwnd);
    let (monitor, _) = monitor_of(hwnd);
    let displays = displays();
    let display = displays
        .iter()
        .find(|d| d.physical_bounds == Some(monitor))
        .cloned();
    let (origin, physical) = match display {
        Some(d) => (d.bounds, d.physical()),
        None => (Bounds::default(), Bounds::default()),
    };
    let dip = |v: i32| f64::from(v) / scale;
    Bounds::rounded(
        f64::from(origin.x) + dip(rect.x - physical.x),
        f64::from(origin.y) + dip(rect.y - physical.y),
        dip(rect.width),
        dip(rect.height),
    )
}

/// The bounds and the work area of the display a window is on (or nearest to), in physical pixels.
pub fn monitor_of(hwnd: HWND) -> (Bounds, Bounds) {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` says its size; MonitorFromWindow always answers one with DEFAULTTONEAREST.
    unsafe {
        let _ = GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info);
    }
    (bounds_of(&info.rcMonitor), bounds_of(&info.rcWork))
}
