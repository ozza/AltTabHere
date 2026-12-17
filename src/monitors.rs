//! Connected monitors, known by their hardware rather than by their order, which changes when a
//! monitor comes back late after sleep.

use windows::core::BOOL;
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

pub struct Monitor {
    /// Device interface path, lowercase. Stays the same across reconnects and reboots.
    pub path: String,
    /// Model name to show, such as "DELL U2720Q".
    pub label: String,
    pub handle: HMONITOR,
    pub area: RECT,
    pub work: RECT,
    pub primary: bool,
}

fn wide(text: &[u16]) -> String {
    let end = text.iter().position(|&c| c == 0).unwrap_or(text.len());
    String::from_utf16_lossy(&text[..end])
}

/// Active display paths. The setup can change between the two calls, so it is asked again.
fn active_paths() -> Option<Vec<DISPLAYCONFIG_PATH_INFO>> {
    let flags = QDC_ONLY_ACTIVE_PATHS;
    for _ in 0..3 {
        unsafe {
            let (mut path_count, mut mode_count) = (0u32, 0u32);
            GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count).ok().ok()?;
            let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
            let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
            let result = QueryDisplayConfig(
                flags,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            );
            if result == ERROR_INSUFFICIENT_BUFFER {
                continue;
            }
            result.ok().ok()?;
            paths.truncate(path_count as usize);
            return Some(paths);
        }
    }
    None
}

/// GDI device name (like `\\.\DISPLAY1`), mapped to the monitor's path and label.
fn names() -> Option<Vec<(String, String, String)>> {
    let mut names = Vec::new();
    let paths = active_paths()?;
    unsafe {
        for path in &paths {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            source.header.size = size_of_val(&source) as u32;
            source.header.adapterId = path.sourceInfo.adapterId;
            source.header.id = path.sourceInfo.id;
            let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
            target.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
            target.header.size = size_of_val(&target) as u32;
            target.header.adapterId = path.targetInfo.adapterId;
            target.header.id = path.targetInfo.id;
            if DisplayConfigGetDeviceInfo(&mut source.header) != 0
                || DisplayConfigGetDeviceInfo(&mut target.header) != 0
            {
                continue;
            }
            let gdi = wide(&source.viewGdiDeviceName);
            let device = wide(&target.monitorDevicePath).to_lowercase();
            let mut label = wide(&target.monitorFriendlyDeviceName);
            if label.is_empty() {
                label = gdi.trim_start_matches(r"\\.\").to_string();
            }
            names.push((gdi, device, label));
        }
    }
    Some(names)
}

unsafe extern "system" fn collect(handle: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
    let found = &mut *(data.0 as *mut Vec<(HMONITOR, MONITORINFOEXW)>);
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    if GetMonitorInfoW(handle, &mut info.monitorInfo).as_bool() {
        found.push((handle, info));
    }
    true.into()
}

/// The connected monitors, or None when they could not all be read, which happens while the
/// display setup is changing.
pub fn read() -> Option<Vec<Monitor>> {
    let mut found: Vec<(HMONITOR, MONITORINFOEXW)> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(collect), LPARAM(&mut found as *mut _ as isize));
    }
    let names = names()?;
    let monitors: Option<Vec<Monitor>> = found
        .into_iter()
        .map(|(handle, info)| {
            let gdi = wide(&info.szDevice);
            let (_, path, label) = names.iter().find(|(g, ..)| *g == gdi)?;
            Some(Monitor {
                path: path.clone(),
                label: label.clone(),
                handle,
                area: info.monitorInfo.rcMonitor,
                work: info.monitorInfo.rcWork,
                primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
            })
        })
        .collect();
    monitors.filter(|m| !m.is_empty())
}

/// The monitors that could be read; empty while the display setup is changing.
pub fn connected() -> Vec<Monitor> {
    read().unwrap_or_default()
}
