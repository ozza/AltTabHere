//! Settings stored in the registry for the current user.

use windows::core::{w, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::ERROR_MORE_DATA;
use windows::Win32::System::Registry::*;

const APP_KEY: PCWSTR = w!(r"Software\AltTabHere");
const LANGUAGE: PCWSTR = w!("Language");
const ENABLED: PCWSTR = w!("Enabled");
const SHOW_DESKTOP: PCWSTR = w!("ShowDesktop");
const PLACE_ON_OPEN: PCWSTR = w!("PlaceOnOpen");
const LOG: PCWSTR = w!("Log");
const PLACE_ON_DISPLAY_CHANGE: PCWSTR = w!("PlaceOnDisplayChange");
const PLACE_ON_WAKE: PCWSTR = w!("PlaceOnWake");
const WAKE_COUNTDOWN: PCWSTR = w!("WakeCountdown");
const COUNTDOWN_SECONDS: PCWSTR = w!("CountdownSeconds");
/// The first one is the default.
pub const COUNTDOWN_CHOICES: [u32; 3] = [3, 5, 10];
/// One value per app: the exe name, and the monitor path and label it is kept on.
const RULES_KEY: PCWSTR = w!(r"Software\AltTabHere\Monitors");

/// Reads a number from the current user's registry.
pub fn read_number(key: PCWSTR, name: PCWSTR, default: u32) -> u32 {
    let mut value = 0u32;
    let mut size = 4u32;
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key,
            name,
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut _ as *mut _),
            Some(&mut size),
        )
    };
    if result.is_ok() { value } else { default }
}

fn write_number(name: PCWSTR, value: u32) {
    unsafe {
        let _ = RegSetKeyValueW(
            HKEY_CURRENT_USER,
            APP_KEY,
            name,
            REG_DWORD.0,
            Some(&value as *const _ as *const _),
            4,
        );
    }
}

pub fn language() -> u32 {
    read_number(APP_KEY, LANGUAGE, 0)
}

pub fn set_language(index: u32) {
    write_number(LANGUAGE, index);
}

pub fn enabled() -> bool {
    read_number(APP_KEY, ENABLED, 1) != 0
}

pub fn set_enabled(enabled: bool) {
    write_number(ENABLED, enabled as u32);
}

pub fn show_desktop() -> bool {
    read_number(APP_KEY, SHOW_DESKTOP, 0) != 0
}

pub fn set_show_desktop(on: bool) {
    write_number(SHOW_DESKTOP, on as u32);
}

pub fn place_on_open() -> bool {
    read_number(APP_KEY, PLACE_ON_OPEN, 1) != 0
}

pub fn set_place_on_open(on: bool) {
    write_number(PLACE_ON_OPEN, on as u32);
}

pub fn place_on_display_change() -> bool {
    read_number(APP_KEY, PLACE_ON_DISPLAY_CHANGE, 1) != 0
}

pub fn set_place_on_display_change(on: bool) {
    write_number(PLACE_ON_DISPLAY_CHANGE, on as u32);
}

pub fn place_on_wake() -> bool {
    read_number(APP_KEY, PLACE_ON_WAKE, 1) != 0
}

pub fn set_place_on_wake(on: bool) {
    write_number(PLACE_ON_WAKE, on as u32);
}

/// After a wake, count down and move apps to their rules' monitors instead of putting windows
/// back silently.
pub fn wake_countdown() -> bool {
    read_number(APP_KEY, WAKE_COUNTDOWN, 0) != 0
}

pub fn set_wake_countdown(on: bool) {
    write_number(WAKE_COUNTDOWN, on as u32);
}

fn valid_seconds(value: u32) -> u32 {
    if COUNTDOWN_CHOICES.contains(&value) { value } else { COUNTDOWN_CHOICES[0] }
}

pub fn countdown_seconds() -> u32 {
    valid_seconds(read_number(APP_KEY, COUNTDOWN_SECONDS, COUNTDOWN_CHOICES[0]))
}

pub fn set_countdown_seconds(seconds: u32) {
    write_number(COUNTDOWN_SECONDS, seconds);
}

/// The diagnostic log; set by hand in the registry, read once at start.
pub fn log_enabled() -> bool {
    read_number(APP_KEY, LOG, 0) != 0
}

#[derive(Clone)]
pub struct Rule {
    /// Lowercase exe file name, such as `code.exe`.
    pub exe: String,
    /// Device interface path of the monitor, see `monitors`.
    pub monitor: String,
    /// The monitor's name when the rule was made, shown while it is not connected.
    pub label: String,
}

fn parse_rule(exe: &str, value: &str) -> Option<Rule> {
    // Device paths never contain '|', but a monitor's name might.
    let (monitor, label) = value.split_once('|')?;
    Some(Rule { exe: exe.to_lowercase(), monitor: monitor.to_string(), label: label.to_string() })
}

pub fn rules() -> Vec<Rule> {
    let mut found = Vec::new();
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RULES_KEY, None, KEY_READ, &mut key).is_err() {
            return found;
        }
        for index in 0.. {
            let (mut name, mut data) = ([0u16; 260], [0u16; 1024]);
            let mut name_len = name.len() as u32;
            let mut data_size = (data.len() * 2) as u32;
            let mut kind = 0u32;
            let result = RegEnumValueW(
                key,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &mut name_len,
                None,
                Some(&mut kind),
                Some(data.as_mut_ptr() as *mut u8),
                Some(&mut data_size),
            );
            // One value too long for the buffer must not hide the rules after it.
            if result == ERROR_MORE_DATA {
                continue;
            }
            if result.is_err() {
                break;
            }
            if kind != REG_SZ.0 {
                continue;
            }
            let exe = String::from_utf16_lossy(&name[..name_len as usize]);
            let value = String::from_utf16_lossy(&data[..data_size as usize / 2]);
            if let Some(rule) = parse_rule(&exe, value.trim_end_matches('\0')) {
                found.push(rule);
            }
        }
        let _ = RegCloseKey(key);
    }
    found
}

/// Keeps `exe` on the monitor `target` (path, label), or removes its rule.
pub fn set_rule(exe: &str, target: Option<(&str, &str)>) {
    let name = HSTRING::from(exe);
    unsafe {
        match target {
            Some((path, label)) => {
                let data: Vec<u16> = format!("{path}|{label}").encode_utf16().chain([0]).collect();
                let _ = RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    RULES_KEY,
                    &name,
                    REG_SZ.0,
                    Some(data.as_ptr() as *const _),
                    (data.len() * 2) as u32,
                );
            }
            None => {
                let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RULES_KEY, &name);
            }
        }
    }
}

pub fn delete_all() {
    unsafe {
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, APP_KEY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn countdown_length_is_one_of_the_choices() {
        for seconds in COUNTDOWN_CHOICES {
            assert_eq!(valid_seconds(seconds), seconds);
        }
        for other in [0, 4, 4_000_000_000] {
            assert_eq!(valid_seconds(other), 3);
        }
    }

    #[test]
    fn parses_rule_value() {
        let rule = parse_rule("code.exe", r"\\?\display#del40f7#1|DELL U2720Q").unwrap();
        assert_eq!(rule.exe, "code.exe");
        assert_eq!(rule.monitor, r"\\?\display#del40f7#1");
        assert_eq!(rule.label, "DELL U2720Q");
        assert!(parse_rule("code.exe", "no separator").is_none());
    }

    #[test]
    fn rule_label_may_contain_separator() {
        let rule = parse_rule("Code.EXE", r"\\?\display#x#1|Dell | Left").unwrap();
        assert_eq!(rule.exe, "code.exe");
        assert_eq!(rule.monitor, r"\\?\display#x#1");
        assert_eq!(rule.label, "Dell | Left");
    }
}
