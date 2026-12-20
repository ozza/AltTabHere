//! Optional diagnostic log of what the keeper sees and does, for bug reports. Off unless the
//! `Log` registry value is 1. Lines are written only when a screen, monitor or window event
//! happens, to %LOCALAPPDATA%\AltTabHere\keeper.log, which is kept under about 1 MB.

use crate::settings;
use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, GetWindowTextLengthW, IsIconic, IsWindowVisible, IsZoomed,
};

const MAX_BYTES: u64 = 1024 * 1024;

fn path() -> Option<&'static PathBuf> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| {
        if !settings::log_enabled() {
            return None;
        }
        let dir = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("AltTabHere");
        std::fs::create_dir_all(&dir).ok()?;
        Some(dir.join("keeper.log"))
    })
    .as_ref()
}

pub fn on() -> bool {
    path().is_some()
}

/// Writes one line; `line` is only built when the log is on.
pub fn log(line: impl FnOnce() -> String) {
    let Some(path) = path() else { return };
    if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_BYTES) {
        let _ = std::fs::rename(path, path.with_extension("old.log"));
    }
    let t = unsafe { GetLocalTime() };
    let stamp = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    );
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{stamp} {}", line());
    }
}

/// The short monitor id inside a device path, such as "sam7237".
pub fn monitor(path: &str) -> &str {
    path.split('#').nth(1).unwrap_or(path)
}

pub fn monitors(paths: &[String]) -> String {
    let ids: Vec<&str> = paths.iter().map(|p| if p.is_empty() { "?" } else { monitor(p) }).collect();
    ids.join(",")
}

/// A window as "hwnd rect state".
pub fn window(hwnd: HWND) -> String {
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut r);
    }
    let state = unsafe {
        if IsIconic(hwnd).as_bool() {
            " min"
        } else if IsZoomed(hwnd).as_bool() {
            " max"
        } else {
            ""
        }
    };
    format!("{:x} {},{},{},{}{state}", hwnd.0 as isize, r.left, r.top, r.right, r.bottom)
}

/// Why a window may not count as an app window yet: "visible titled cloaked" flags.
pub fn looks(hwnd: HWND) -> String {
    let visible = unsafe { IsWindowVisible(hwnd).as_bool() };
    let titled = unsafe { GetWindowTextLengthW(hwnd) } > 0;
    let cloaked = crate::window_list::is_cloaked(hwnd);
    format!("visible={visible} titled={titled} cloaked={cloaked}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_monitor_ids() {
        let a = r"\\?\display#sam7237#5&34f1932f&0&uid4357#{e6f07b5f}".to_string();
        assert_eq!(monitor(&a), "sam7237");
        assert_eq!(monitors(&[a, String::new()]), "sam7237,?");
    }
}
