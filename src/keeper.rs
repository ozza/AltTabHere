//! Puts the windows of apps with a monitor rule back on their monitor: when a window first opens,
//! when a monitor is connected or removed, and after sleep or screen standby.

use crate::monitors::{self, Monitor};
use crate::placement::{covers, moved_rect};
use crate::settings::{self, Rule};
use crate::window_list;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use windows::core::{BOOL, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::*;

/// Shares the switcher's window; the switcher treats ids it does not know as its own.
pub const TIMER_SETTLE: usize = 10;
/// Monitors come and go several times while waking up; act once they have been quiet this long.
const SETTLE_MS: u32 = 2000;

fn target<'a>(exe: &str, rules: &[Rule], monitors: &'a [Monitor]) -> Option<&'a Monitor> {
    let rule = rules.iter().find(|r| r.exe == exe)?;
    monitors.iter().find(|m| m.path == rule.monitor)
}

/// Decides when the monitors have changed enough to put windows back.
struct Settle {
    /// Paths of the connected monitors, sorted.
    last_set: Vec<String>,
    /// Last console display state: 0 off, 1 on, 2 dimmed. None until Windows first reports it.
    display: Option<u32>,
}

impl Settle {
    fn new(mut set: Vec<String>) -> Self {
        set.sort();
        Settle { last_set: set, display: None }
    }

    /// True when a monitor was connected or removed. Resolution or scale changes do not count.
    fn display_changed(&mut self, mut now: Vec<String>, enabled: bool) -> bool {
        now.sort();
        let changed = now != self.last_set;
        self.last_set = now;
        changed && enabled
    }

    /// True when the screens turn back on after being off.
    fn display_state(&mut self, state: u32, enabled: bool) -> bool {
        let woke = self.display == Some(0) && state == 1;
        self.display = Some(state);
        woke && enabled
    }
}

/// Windows already placed once, so coming back from the tray does not count as opening.
#[derive(Default)]
struct Handled(HashSet<isize>);

impl Handled {
    fn first_show(&mut self, hwnd: isize) -> bool {
        self.0.insert(hwnd)
    }

    fn destroyed(&mut self, hwnd: isize) {
        self.0.remove(&hwnd);
    }
}

struct State {
    window: HWND,
    hook: Option<HWINEVENTHOOK>,
    handled: Handled,
    settle: Settle,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn monitor_set(monitors: &[Monitor]) -> Vec<String> {
    monitors.iter().map(|m| m.path.clone()).collect()
}

/// Lowercase exe file name of the app that owns `hwnd`. None for Store apps, which all share
/// one host exe and so cannot be told apart.
pub fn exe_name(hwnd: HWND) -> Option<String> {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buffer = [0u16; 1024];
        let mut len = buffer.len() as u32;
        let result = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(process);
        result.ok()?;
        let path = String::from_utf16_lossy(&buffer[..len as usize]);
        let name = path.rsplit('\\').next()?.to_lowercase();
        (name != "applicationframehost.exe").then_some(name)
    }
}

/// A main window of an app, the kind that rules apply to. Dialogs follow their owner.
pub fn is_app_window(hwnd: HWND) -> bool {
    unsafe {
        GetWindow(hwnd, GW_OWNER).unwrap_or_default().is_invalid()
            && window_list::is_listable(hwnd)
            && !window_list::is_cloaked(hwnd)
    }
}

unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
    (*(lparam.0 as *mut Vec<HWND>)).push(hwnd);
    true.into()
}

/// All top-level windows, visible or not.
fn top_level_windows() -> Vec<HWND> {
    let mut found = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(&mut found as *mut _ as isize));
    }
    found
}

/// App windows that are open now, with their exe names.
pub fn app_windows() -> Vec<(HWND, String)> {
    top_level_windows()
        .into_iter()
        .filter(|&h| is_app_window(h))
        .filter_map(|h| Some((h, exe_name(h)?)))
        .collect()
}

fn move_to(hwnd: HWND, from: &Monitor, to: &Monitor) {
    unsafe {
        let mut placement =
            WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        if GetWindowPlacement(hwnd, &mut placement).is_err() {
            return;
        }
        if IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() {
            // The normal position is in workspace coordinates, which are offset from the screen
            // by the primary monitor's taskbar when it sits at the top or left.
            let offset = primary_work_offset();
            let mut normal = placement.rcNormalPosition;
            shift(&mut normal, offset.0, offset.1);
            let mut moved = moved_rect(normal, from.work, to.work);
            shift(&mut moved, -offset.0, -offset.1);
            placement.rcNormalPosition = moved;
            placement.flags |= WPF_ASYNCWINDOWPLACEMENT;
            if IsIconic(hwnd).as_bool() {
                placement.showCmd = SW_SHOWMINNOACTIVE.0 as u32;
                let _ = SetWindowPlacement(hwnd, &placement);
                return;
            }
            // A maximized window keeps its place when only its restore position changes, so it
            // is also moved over the target work area, with the same frame overhang as now.
            let _ = SetWindowPlacement(hwnd, &placement);
            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_ok() {
                let (w, f) = (to.work, from.work);
                let moved = RECT {
                    left: w.left + rect.left - f.left,
                    top: w.top + rect.top - f.top,
                    right: w.right + rect.right - f.right,
                    bottom: w.bottom + rect.bottom - f.bottom,
                };
                set_rect(hwnd, moved);
            }
            return;
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return;
        }
        let moved = if covers(rect, from.area) { to.area } else { moved_rect(rect, from.work, to.work) };
        set_rect(hwnd, moved);
    }
}

fn set_rect(hwnd: HWND, rect: RECT) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        );
    }
}

fn shift(rect: &mut RECT, dx: i32, dy: i32) {
    rect.left += dx;
    rect.right += dx;
    rect.top += dy;
    rect.bottom += dy;
}

fn primary_work_offset() -> (i32, i32) {
    monitors::connected()
        .iter()
        .find(|m| m.primary)
        .map_or((0, 0), |m| (m.work.left - m.area.left, m.work.top - m.area.top))
}

/// Moves `hwnd` to its rule's monitor if it is somewhere else and that monitor is connected.
fn place(hwnd: HWND, exe: &str, rules: &[Rule], monitors: &[Monitor]) {
    let Some(to) = target(exe, rules, monitors) else { return };
    let current = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if current == to.handle {
        return;
    }
    if let Some(from) = monitors.iter().find(|m| m.handle == current) {
        move_to(hwnd, from, to);
    }
}

/// Puts every window of the apps with a rule on its monitor; only `exe`'s windows if given.
pub fn apply_all(exe: Option<&str>) {
    let rules = settings::rules();
    if rules.is_empty() {
        return;
    }
    let monitors = monitors::connected();
    for (hwnd, name) in app_windows() {
        if exe.is_none_or(|e| e == name) {
            place(hwnd, &name, &rules, &monitors);
        }
    }
}

unsafe extern "system" fn on_event(
    _: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    if object != OBJID_WINDOW.0 || child != CHILDID_SELF as i32 || hwnd.is_invalid() {
        return;
    }
    if event == EVENT_OBJECT_DESTROY {
        STATE.with_borrow_mut(|s| {
            if let Some(s) = s {
                s.handled.destroyed(hwnd.0 as isize);
            }
        });
        return;
    }
    if GetAncestor(hwnd, GA_ROOT) != hwnd || !is_app_window(hwnd) {
        return;
    }
    let known = STATE.with_borrow(|s| s.as_ref().is_some_and(|s| s.handled.0.contains(&(hwnd.0 as isize))));
    if known {
        return;
    }
    let Some(exe) = exe_name(hwnd) else { return };
    let rules = settings::rules();
    if !rules.iter().any(|r| r.exe == exe) {
        return;
    }
    STATE.with_borrow_mut(|s| {
        if let Some(s) = s {
            s.handled.first_show(hwnd.0 as isize);
        }
    });
    place(hwnd, &exe, &rules, &monitors::connected());
}

/// Every window of an app with a rule, visible or hidden in the tray, counts as already open.
fn seed(handled: &mut Handled) {
    handled.0.clear();
    let rules = settings::rules();
    let mut exes: HashMap<u32, Option<String>> = HashMap::new();
    for hwnd in top_level_windows() {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        let exe = exes.entry(pid).or_insert_with(|| exe_name(hwnd));
        if exe.as_ref().is_some_and(|e| rules.iter().any(|r| &r.exe == e)) {
            handled.first_show(hwnd.0 as isize);
        }
    }
}

pub fn start(window: HWND) {
    let settle = Settle::new(monitor_set(&monitors::connected()));
    STATE.set(Some(State { window, hook: None, handled: Handled::default(), settle }));
    refresh();
}

/// Hooks window events only while there is a rule to apply when a window opens.
pub fn refresh() {
    let wanted = settings::place_on_open() && !settings::rules().is_empty();
    STATE.with_borrow_mut(|s| {
        let Some(s) = s else { return };
        if let Some(hook) = s.hook.take() {
            unsafe {
                let _ = UnhookWinEvent(hook);
            }
        }
        s.handled.0.clear();
        if wanted {
            seed(&mut s.handled);
            let hook = unsafe {
                SetWinEventHook(
                    EVENT_OBJECT_DESTROY,
                    EVENT_OBJECT_SHOW,
                    None,
                    Some(on_event),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                )
            };
            s.hook = (!hook.is_invalid()).then_some(hook);
        }
    });
}

fn start_settle_timer(s: &State) {
    unsafe {
        SetTimer(Some(s.window), TIMER_SETTLE, SETTLE_MS, None);
    }
}

pub fn on_display_change() {
    let now = monitor_set(&monitors::connected());
    let enabled = settings::place_on_display_change();
    STATE.with_borrow_mut(|s| {
        if let Some(s) = s {
            if s.settle.display_changed(now, enabled) {
                start_settle_timer(s);
            }
        }
    });
}

/// After the PC resumes from sleep.
pub fn on_resume() {
    if !settings::place_on_wake() {
        return;
    }
    STATE.with_borrow(|s| {
        if let Some(s) = s {
            start_settle_timer(s);
        }
    });
}

/// The console display turned off (0), on (1) or dimmed (2).
pub fn on_display_state(state: u32) {
    let enabled = settings::place_on_wake();
    STATE.with_borrow_mut(|s| {
        if let Some(s) = s {
            if s.settle.display_state(state, enabled) {
                start_settle_timer(s);
            }
        }
    });
}

pub fn on_timer() {
    STATE.with_borrow(|s| {
        if let Some(s) = s {
            unsafe {
                let _ = KillTimer(Some(s.window), TIMER_SETTLE);
            }
        }
    });
    apply_all(None);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitors::Monitor;
    use crate::settings::Rule;

    fn monitor(path: &str, primary: bool) -> Monitor {
        Monitor {
            path: path.into(),
            label: path.into(),
            handle: Default::default(),
            area: Default::default(),
            work: Default::default(),
            primary,
        }
    }

    fn rule(exe: &str, monitor: &str) -> Rule {
        Rule { exe: exe.into(), monitor: monitor.into(), label: String::new() }
    }

    #[test]
    fn no_target_when_monitor_missing() {
        let monitors = [monitor("a", true)];
        assert!(target("code.exe", &[rule("code.exe", "b")], &monitors).is_none());
    }

    #[test]
    fn target_found_by_path() {
        let monitors = [monitor("a", true), monitor("b", false)];
        let rules = [rule("code.exe", "b")];
        assert_eq!(target("code.exe", &rules, &monitors).unwrap().path, "b");
        assert!(target("other.exe", &rules, &monitors).is_none());
    }

    fn set(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn display_change_without_set_change_is_ignored() {
        let mut settle = Settle::new(set(&["a", "b"]));
        assert!(!settle.display_changed(set(&["b", "a"]), true));
        assert!(settle.display_changed(set(&["a"]), true));
        assert!(!settle.display_changed(set(&["a"]), true));
    }

    #[test]
    fn settle_restarts_on_each_event() {
        let mut settle = Settle::new(set(&["a", "b"]));
        assert!(settle.display_changed(set(&["b"]), true));
        assert!(settle.display_changed(set(&["a", "b"]), true));
        assert!(settle.display_changed(set(&["b"]), true));
    }

    #[test]
    fn display_change_disabled_option() {
        let mut settle = Settle::new(set(&["a", "b"]));
        assert!(!settle.display_changed(set(&["a"]), false));
        // The set is still remembered, so turning the option on later compares with today.
        assert!(!settle.display_changed(set(&["a"]), true));
    }

    #[test]
    fn display_on_counts_only_after_off() {
        let mut settle = Settle::new(set(&[]));
        // Windows reports the current state right after registering.
        assert!(!settle.display_state(1, true));
        // Dimmed and back is not a wake.
        assert!(!settle.display_state(2, true));
        assert!(!settle.display_state(1, true));
        assert!(!settle.display_state(0, true));
        assert!(settle.display_state(1, true));
        assert!(!settle.display_state(0, false));
        assert!(!settle.display_state(1, false));
    }

    #[test]
    fn reshown_window_is_not_new() {
        let mut handled = Handled::default();
        assert!(handled.first_show(5));
        assert!(!handled.first_show(5));
        handled.destroyed(5);
        assert!(handled.first_show(5));
    }
}
