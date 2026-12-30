//! Keeps the windows of apps with a monitor rule where they belong. A window opens on its rule's
//! monitor. After sleep, screen standby or a monitor change it goes back to the monitor it was on
//! before, so a window the user moved by hand stays where they put it.

use crate::countdown;
use crate::diag;
use crate::hook;
use crate::monitors::{self, Monitor};
use crate::placement::{covers, moved_rect};
use crate::settings::{self, Rule};
use crate::wake::{Action, Wake};
use crate::window_list;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use windows::core::{BOOL, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{MonitorFromRect, MonitorFromWindow, HMONITOR, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
use windows::Win32::UI::WindowsAndMessaging::*;

/// Shares the switcher's window; the switcher treats ids it does not know as its own.
pub const TIMER_SETTLE: usize = 10;
pub const TIMER_RECHECK: usize = 11;
/// Monitors come and go several times while waking up; act once they have been quiet this long.
const SETTLE_MS: u32 = 2000;
/// Some apps put themselves back where they were a moment after they appear.
const RECHECK_MS: u32 = 1000;
/// How many times the settle timer reads the monitors again while one of them is only half
/// back. A DisplayPort monitor waking from deep sleep can be listed without its device path.
const SETTLE_RETRIES: u32 = 10;
/// Ends the watch that follows putting windows back.
pub const TIMER_WATCH: usize = 12;
/// How long windows are watched after being put back. Windows can move a maximized window again
/// a few seconds after a monitor comes back, following the monitor it was maximized on meanwhile.
const WATCH_MS: u32 = 20000;
/// From the end of the countdown to the move.
const MOVE_MS: u32 = 50;

fn target<'a>(exe: &str, rules: &[Rule], monitors: &'a [Monitor]) -> Option<&'a Monitor> {
    let rule = rules.iter().find(|r| r.exe == exe)?;
    monitors.iter().find(|m| m.path == rule.monitor)
}

/// Where a window goes back to: the monitor it was on before, or its rule's monitor when that
/// one was never noted or is not connected.
fn desired<'a>(seen: Option<&str>, rule: &str, monitors: &'a [Monitor]) -> Option<&'a Monitor> {
    let find = |path: &str| monitors.iter().find(|m| m.path == path);
    seen.and_then(find).or_else(|| find(rule))
}

/// Decides when the monitors have changed enough to put windows back.
struct Settle {
    /// Paths of the connected monitors, sorted.
    last_set: Vec<String>,
    /// Last console display state: 0 off, 1 on, 2 dimmed. None until Windows first reports it.
    display: Option<u32>,
    /// The screen turning on at the lock screen is not a wake: Win+L must not move windows.
    locked: bool,
    /// Reads in a row that came back with a monitor missing its path.
    retries: u32,
}

impl Settle {
    fn new(mut set: Vec<String>) -> Self {
        set.sort();
        Settle { last_set: set, display: None, locked: false, retries: 0 }
    }

    /// True when a monitor was connected or removed. Resolution or scale changes do not count,
    /// and neither does a read that failed while the display setup was changing.
    fn display_changed(&mut self, now: Option<Vec<String>>, enabled: bool) -> bool {
        let read = now.filter(|n| !n.is_empty() && n.iter().all(|path| !path.is_empty()));
        let Some(mut now) = read else { return false };
        now.sort();
        let changed = now != self.last_set;
        self.last_set = now;
        changed && enabled
    }

    /// True when the monitors can be trusted and windows can be put back; false when the read
    /// failed and the timer should wait for another one.
    fn settled(&mut self, now: Option<Vec<String>>) -> bool {
        let failed = now.as_ref().is_none_or(|n| n.is_empty() || n.iter().any(|p| p.is_empty()));
        if failed && self.retries < SETTLE_RETRIES {
            self.retries += 1;
            return false;
        }
        self.retries = 0;
        self.display_changed(now, false);
        true
    }

    /// True when the screens turn back on after being off, outside the lock screen.
    fn display_state(&mut self, state: u32, enabled: bool) -> bool {
        let woke = self.display == Some(0) && state == 1 && !self.locked;
        self.display = Some(state);
        woke && enabled
    }
}

/// Windows already seen once, so coming back from the tray does not count as opening.
#[derive(Default)]
struct Handled(HashSet<isize>);

impl Handled {
    fn is_known(&self, hwnd: isize) -> bool {
        self.0.contains(&hwnd)
    }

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
    /// Tells when the user has finished dragging a window.
    drag_hook: Option<HWINEVENTHOOK>,
    /// The monitor each window of a ruled app was last noted on, while every monitor was there.
    last_seen: HashMap<isize, String>,
    rules: Vec<Rule>,
    handled: Handled,
    settle: Settle,
    /// Windows that were just shown, placed again after a second or once the mouse button is up.
    /// True for a window that goes back to where it was, false for one that goes by its rule.
    recheck: Vec<(HWND, bool)>,
    /// Windows just placed while maximized, with the monitor they belong on. Their restore
    /// position is checked with the recheck.
    maximized: Vec<(HWND, HMONITOR)>,
    /// Hidden windows a monitor change or wake could not move; moved when they are shown.
    due: HashSet<isize>,
    /// Windows just put back, with the monitor they belong on, while the watch runs.
    watched: HashMap<isize, HMONITOR>,
    watch_hook: Option<HWINEVENTHOOK>,
    /// The wake being handled while the countdown option is on.
    wake: Wake,
    /// Windows the user dragged to another monitor since the wake; they stay there.
    by_hand: HashSet<isize>,
    /// The window being dragged, and the monitor it was on when the drag began.
    drag_from: Option<(isize, HMONITOR)>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// The tray switch turns the whole program off, this included.
fn active() -> bool {
    hook::ENABLED.load(Ordering::Relaxed)
}

fn rules() -> Vec<Rule> {
    STATE.with_borrow(|s| s.as_ref().map(|s| s.rules.clone()).unwrap_or_default())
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

fn is_unowned(hwnd: HWND) -> bool {
    unsafe { GetWindow(hwnd, GW_OWNER).unwrap_or_default().is_invalid() }
}

/// A main window of an app, the kind that rules apply to. Dialogs follow their owner.
pub fn is_app_window(hwnd: HWND) -> bool {
    is_unowned(hwnd) && window_list::is_listable(hwnd) && !window_list::is_cloaked(hwnd)
}

/// The user may be dragging, for example a tab out of a browser, or only clicking somewhere.
fn mouse_down() -> bool {
    let button = if unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0 { VK_RBUTTON } else { VK_LBUTTON };
    unsafe { GetAsyncKeyState(button.0 as i32) < 0 }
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

/// Unowned top-level windows that pass `keep`, with their exe names, looked up once per process.
fn windows_with_exe(keep: impl Fn(HWND) -> bool) -> Vec<(HWND, String)> {
    let mut exes: HashMap<u32, Option<String>> = HashMap::new();
    top_level_windows()
        .into_iter()
        .filter(|&h| is_unowned(h) && keep(h))
        .filter_map(|h| {
            let mut pid = 0u32;
            unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
            let exe = exes.entry(pid).or_insert_with(|| exe_name(h)).clone()?;
            Some((h, exe))
        })
        .collect()
}

/// App windows that are open now, with their exe names.
pub fn app_windows() -> Vec<(HWND, String)> {
    windows_with_exe(is_app_window)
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
            // Keeps the maximized state without bringing the window to the front.
            placement.showCmd = SW_SHOWNA.0 as u32;
            let _ = SetWindowPlacement(hwnd, &placement);
            // A maximized window keeps its place when only its restore position changes, so it
            // is also moved over the target work area, with the same frame overhang as now.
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

/// Some apps (TradingView) keep their own restore position and write it back when a maximized
/// window is moved, so the window returns to the old monitor once it is minimized and restored.
/// They note a new position only while the window is not maximized, so it is moved that way.
/// A window that has left `on` meanwhile is not touched.
fn fix_restore_position(hwnd: HWND, on: HMONITOR, monitors: &[Monitor]) {
    unsafe {
        let mut placement =
            WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        if !IsZoomed(hwnd).as_bool()
            || monitor_of(hwnd) != on
            || GetWindowPlacement(hwnd, &mut placement).is_err()
        {
            return;
        }
        let offset = primary_work_offset();
        let mut normal = placement.rcNormalPosition;
        shift(&mut normal, offset.0, offset.1);
        let at = MonitorFromRect(&normal, MONITOR_DEFAULTTONEAREST);
        let find = |handle| monitors.iter().find(|m| m.handle == handle);
        let (Some(from), Some(to)) = (find(at), find(on)) else { return };
        if at == on {
            return;
        }
        diag::log(|| format!("restore position {} to={}", diag::window(hwnd), diag::monitor(&to.path)));
        // Three separate steps, since a window maximizes on the monitor it is on at that moment.
        let _ = ShowWindowAsync(hwnd, SW_SHOWNOACTIVATE);
        set_rect(hwnd, moved_rect(normal, from.work, to.work));
        let _ = ShowWindowAsync(hwnd, SW_SHOWMAXIMIZED);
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

/// Moves `hwnd` onto `to`; true if it was somewhere else and was moved.
fn place_at(hwnd: HWND, to: &Monitor, monitors: &[Monitor]) -> bool {
    if unsafe { IsZoomed(hwnd).as_bool() } {
        STATE.with_borrow_mut(|s| {
            if let Some(s) = s {
                s.maximized.retain(|&(window, _)| window != hwnd);
                s.maximized.push((hwnd, to.handle));
                start_recheck_timer(s);
            }
        });
    }
    let current = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if current == to.handle {
        return false;
    }
    let Some(from) = monitors.iter().find(|m| m.handle == current) else { return false };
    move_to(hwnd, from, to);
    true
}

fn remember(hwnd: HWND, path: &str) {
    STATE.with_borrow_mut(|s| {
        if let Some(s) = s {
            s.last_seen.insert(hwnd.0 as isize, path.to_string());
        }
    });
}

/// Moves `hwnd` to its rule's monitor if it is somewhere else and that monitor is connected.
fn place(hwnd: HWND, exe: &str, rules: &[Rule], monitors: &[Monitor]) {
    let Some(to) = target(exe, rules, monitors) else { return };
    let before = diag::window(hwnd);
    let moved = place_at(hwnd, to, monitors);
    diag::log(|| format!("place {exe} {before} to={} moved={moved}", diag::monitor(&to.path)));
    remember(hwnd, &to.path);
}

/// Moves `hwnd` back to the monitor it was on before the screens went off or a monitor left.
fn restore(hwnd: HWND, exe: &str, rules: &[Rule], monitors: &[Monitor]) {
    let Some(rule) = rules.iter().find(|r| r.exe == exe) else { return };
    let seen = STATE.with_borrow(|s| s.as_ref()?.last_seen.get(&(hwnd.0 as isize)).cloned());
    let to = desired(seen.as_deref(), &rule.monitor, monitors);
    let before = diag::window(hwnd);
    let moved = to.is_some_and(|to| place_at(hwnd, to, monitors));
    diag::log(|| {
        let seen = seen.as_deref().map_or("-", diag::monitor);
        let to = to.map_or("-", |m| diag::monitor(&m.path));
        format!("restore {exe} {before} seen={seen} rule={} to={to} moved={moved}", diag::monitor(&rule.monitor))
    });
    if let Some(to) = to {
        STATE.with_borrow_mut(|s| {
            if let Some(s) = s {
                s.watched.insert(hwnd.0 as isize, to.handle);
            }
        });
    }
}

fn by_hand() -> HashSet<isize> {
    STATE.with_borrow(|s| s.as_ref().map(|s| s.by_hand.clone()).unwrap_or_default())
}

fn monitor_of(hwnd: HWND) -> HMONITOR {
    unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }
}

/// The app windows a wake may move, with their exe names and their rules' monitors.
fn ruled_windows(monitors: &[Monitor]) -> Vec<(HWND, String, HMONITOR)> {
    let (rules, by_hand) = (rules(), by_hand());
    app_windows()
        .into_iter()
        .filter(|(hwnd, _)| !by_hand.contains(&(hwnd.0 as isize)))
        .filter_map(|(hwnd, exe)| {
            let to = target(&exe, &rules, monitors)?.handle;
            Some((hwnd, exe, to))
        })
        .collect()
}

/// Watches every window a wake may move for leaving its rule's monitor. The watch timer runs even
/// with nothing to watch yet, since it ends the wake: a monitor can come back later than this.
fn watch_rules(monitors: &[Monitor]) {
    let windows = ruled_windows(monitors);
    STATE.with_borrow_mut(|s| {
        if let Some(s) = s {
            s.watched = windows.into_iter().map(|(hwnd, _, to)| (hwnd.0 as isize, to)).collect();
        }
    });
    start_watch();
    STATE.with_borrow(|s| {
        if let Some(s) = s {
            start_watch_timer(s);
        }
    });
}

/// Watches the windows just put back for a while, so that a later move by Windows is undone.
fn start_watch() {
    STATE.with_borrow_mut(|s| {
        let Some(s) = s else { return };
        if s.watched.is_empty() || s.watch_hook.is_some() {
            return;
        }
        let hook = unsafe {
            SetWinEventHook(
                EVENT_OBJECT_LOCATIONCHANGE,
                EVENT_OBJECT_LOCATIONCHANGE,
                None,
                Some(on_event),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        if !hook.is_invalid() {
            diag::log(|| format!("watch start windows={}", s.watched.len()));
            s.watch_hook = Some(hook);
            start_watch_timer(s);
        }
    });
}

fn stop_watch() {
    STATE.with_borrow_mut(|s| {
        let Some(s) = s else { return };
        let mut away = false;
        for (&hwnd, &to) in &s.watched {
            let hwnd = HWND(hwnd as _);
            away |= is_app_window(hwnd) && unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) } != to;
            diag::log(|| format!("watch end {} {}", exe_name(hwnd).unwrap_or_default(), diag::window(hwnd)));
        }
        if s.wake.is_cancelled() {
            // A settle still waiting would put the windows back once the wake is over.
            stop_settle_timer(s);
        }
        if s.wake.watch_ended(away) {
            // A move was missed while watching.
            start_settle_timer(s);
        }
        drop_watch(s);
    });
}

fn start_watch_timer(s: &State) {
    unsafe {
        SetTimer(Some(s.window), TIMER_WATCH, WATCH_MS, None);
    }
}

fn drop_watch(s: &mut State) {
    s.watched.clear();
    unsafe {
        let _ = KillTimer(Some(s.window), TIMER_WATCH);
        if let Some(hook) = s.watch_hook.take() {
            let _ = UnhookWinEvent(hook);
        }
    }
}

fn stop_settle_timer(s: &State) {
    unsafe {
        let _ = KillTimer(Some(s.window), TIMER_SETTLE);
    }
}

/// Starts handling a wake with the countdown.
fn begin_wake() {
    countdown::dismiss();
    diag::log(|| "wake begin".into());
    STATE.with_borrow_mut(|s| {
        if let Some(s) = s {
            drop_watch(s);
            s.by_hand.clear();
            s.wake.begin();
            start_settle_timer(s);
        }
    });
}

/// Forgets the wake, for example because the screens went off again.
fn stop_wake() {
    countdown::dismiss();
    STATE.with_borrow_mut(|s| {
        if let Some(s) = s {
            if s.wake.active() {
                drop_watch(s);
                stop_settle_timer(s);
            }
            s.wake.stop();
            s.by_hand.clear();
        }
    });
}

/// Opens the countdown for the apps whose windows are `away`.
fn ask(away: &[String]) {
    diag::log(|| format!("countdown start apps={}", away.join(",")));
    if !countdown::show(settings::countdown_seconds(), away, on_countdown) {
        on_countdown(true);
    }
}

/// The time is up, or the user cancelled.
fn on_countdown(finished: bool) {
    diag::log(|| format!("countdown {}", if finished { "done" } else { "cancelled" }));
    STATE.with_borrow_mut(|s| {
        let Some(s) = s else { return };
        if finished {
            if s.wake.finished() {
                // The settle timer waits for the mouse button and for monitors half back.
                unsafe {
                    SetTimer(Some(s.window), TIMER_SETTLE, MOVE_MS, None);
                }
            }
        } else if s.wake.cancelled() {
            stop_settle_timer(s);
            s.due.clear();
            // Nothing is watched any more; the timer alone marks the end of the wake.
            drop_watch(s);
            start_watch_timer(s);
        }
    });
}

/// Moves every app with a rule to its monitor now, asked for from the menu.
pub fn move_now() {
    stop_wake();
    apply_all(None, false);
}

/// A watched window moved: if it left its monitor, put the windows back again shortly. A mouse
/// button being down does not mean the user is dragging it: a click can come at the same moment.
/// A real drag is noted when it ends, so the window then stays where it was dropped.
fn on_moved(hwnd: HWND) {
    let current = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    STATE.with_borrow(|s| {
        let Some(s) = s else { return };
        if s.watched.get(&(hwnd.0 as isize)).is_some_and(|&to| to != current) {
            diag::log(|| format!("drifted {} {} mouse={}", exe_name(hwnd).unwrap_or_default(), diag::window(hwnd), mouse_down()));
            start_settle_timer(s);
        }
    });
}

/// Notes the monitor of every window of a ruled app, or of `only`, while all monitors are there.
fn note_positions(only: Option<HWND>) {
    let Some(monitors) = monitors::read() else { return };
    let mut set = monitor_set(&monitors);
    set.sort();
    if !STATE.with_borrow(|s| s.as_ref().is_some_and(|s| s.settle.last_set == set)) {
        diag::log(|| format!("note skipped monitors={}", diag::monitors(&set)));
        return;
    }
    let rules = rules();
    let windows = match only {
        Some(hwnd) => exe_name(hwnd).map(|exe| vec![(hwnd, exe)]).unwrap_or_default(),
        None => windows_with_exe(|_| true),
    };
    let noted: Vec<(isize, String)> = windows
        .into_iter()
        .filter(|(_, exe)| rules.iter().any(|r| &r.exe == exe))
        .filter_map(|(hwnd, exe)| {
            let handle = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
            let monitor = monitors.iter().find(|m| m.handle == handle)?;
            if is_app_window(hwnd) {
                diag::log(|| format!("note {exe} {} on={}", diag::window(hwnd), diag::monitor(&monitor.path)));
            }
            Some((hwnd.0 as isize, monitor.path.clone()))
        })
        .collect();
    STATE.with_borrow_mut(|s| {
        if let Some(s) = s {
            if only.is_none() {
                s.last_seen.clear();
            }
            s.last_seen.extend(noted);
        }
    });
}

/// Puts the windows of the apps with a rule in place; only `exe`'s windows if given. With
/// `back`, each goes back to where it was before; otherwise to its rule's monitor.
pub fn apply_all(exe: Option<&str>, back: bool) {
    apply_except(&HashSet::new(), exe, back);
}

fn apply_except(skip: &HashSet<isize>, exe: Option<&str>, back: bool) {
    let rules = rules();
    if rules.is_empty() || !active() {
        return;
    }
    let monitors = monitors::connected();
    let mut hidden = Vec::new();
    let has_rule = |name: &String| rules.iter().any(|r| &r.exe == name);
    for (hwnd, name) in windows_with_exe(|_| true) {
        let skipped = skip.contains(&(hwnd.0 as isize));
        if skipped || !has_rule(&name) || exe.is_some_and(|e| e != name) {
            continue;
        }
        if is_app_window(hwnd) {
            if back {
                restore(hwnd, &name, &rules, &monitors);
            } else {
                place(hwnd, &name, &rules, &monitors);
            }
        } else if unsafe { !IsWindowVisible(hwnd).as_bool() } {
            hidden.push(hwnd.0 as isize);
            if let Some(to) = target(&name, &rules, &monitors).filter(|_| !back) {
                remember(hwnd, &to.path);
            }
        }
    }
    STATE.with_borrow_mut(|s| {
        if let Some(s) = s {
            s.due.extend(hidden);
        }
    });
}

fn on_show(hwnd: HWND) {
    unsafe {
        if GetAncestor(hwnd, GA_ROOT) != hwnd || !is_unowned(hwnd) {
            return;
        }
    }
    let key = hwnd.0 as isize;
    let (known, due) = STATE.with_borrow_mut(|s| match s {
        Some(s) if s.handled.is_known(key) => (true, s.due.remove(&key)),
        _ => (false, false),
    });
    if known && !due {
        // Only worked out when the log is on; most windows have no rule and log nothing.
        let exe = diag::on().then(|| exe_name(hwnd)).flatten();
        if let Some(exe) = exe.filter(|e| rules().iter().any(|r| &r.exe == e)) {
            diag::log(|| format!("show again {exe} {}", diag::window(hwnd)));
        }
        return;
    }
    let Some(exe) = exe_name(hwnd) else {
        diag::log(|| format!("show no exe {}", diag::window(hwnd)));
        return;
    };
    let rules = rules();
    if !rules.iter().any(|r| r.exe == exe) {
        return;
    }
    // Recorded before the checks below, so a window that opens untitled or cloaked does not
    // count as opening later, when it comes back from the tray.
    STATE.with_borrow_mut(|s| {
        if let Some(s) = s {
            s.handled.first_show(key);
        }
    });
    let (mouse, app) = (mouse_down(), is_app_window(hwnd));
    diag::log(|| {
        let looks = diag::looks(hwnd);
        format!("show {exe} {} known={known} mouse={mouse} app={app} {looks}", diag::window(hwnd))
    });
    // A tab being dragged out of a browser: the new window stays where the user drops it.
    if STATE.with_borrow(|s| s.as_ref().is_some_and(|s| s.drag_from.is_some_and(|(window, _)| window == key))) {
        return;
    }
    // With the button down, the recheck places the window after the release, unless it is dragged.
    if app && !mouse {
        if known {
            // Hidden while the monitors changed: back to where it was.
            restore(hwnd, &exe, &rules, &monitors::connected());
        } else {
            place(hwnd, &exe, &rules, &monitors::connected());
        }
    }
    if !known || mouse {
        STATE.with_borrow_mut(|s| {
            if let Some(s) = s {
                s.recheck.push((hwnd, known));
                start_recheck_timer(s);
            }
        });
    }
}

/// A drag ended. During a wake, a window dropped on another monitor stays there; a click on the
/// title bar also ends here, but leaves the window where it was.
fn on_dragged(hwnd: HWND) {
    let key = hwnd.0 as isize;
    STATE.with_borrow_mut(|s| {
        let Some(s) = s else { return };
        let from = s.drag_from.take().filter(|&(window, _)| window == key);
        if s.wake.active() && from.is_none_or(|(_, monitor)| monitor != monitor_of(hwnd)) {
            s.by_hand.insert(key);
            s.watched.remove(&key);
        }
    });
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
                s.due.remove(&(hwnd.0 as isize));
                s.last_seen.remove(&(hwnd.0 as isize));
            }
        });
    } else if event == EVENT_OBJECT_LOCATIONCHANGE {
        on_moved(hwnd);
    } else if event == EVENT_SYSTEM_MOVESIZEEND {
        if active() && GetAncestor(hwnd, GA_ROOT) == hwnd {
            note_positions(Some(hwnd));
            on_dragged(hwnd);
        }
    } else if event == EVENT_SYSTEM_MOVESIZESTART {
        STATE.with_borrow_mut(|s| {
            if let Some(s) = s {
                s.drag_from = Some((hwnd.0 as isize, monitor_of(hwnd)));
                s.recheck.retain(|&(window, _)| window != hwnd);
                s.maximized.retain(|&(window, _)| window != hwnd);
            }
        });
    } else if active() {
        on_show(hwnd);
    }
}

/// Every window of an app with a rule, visible or hidden in the tray, counts as already open.
fn seed(handled: &mut Handled, rules: &[Rule]) {
    for (hwnd, exe) in windows_with_exe(|_| true) {
        if rules.iter().any(|r| r.exe == exe) {
            handled.first_show(hwnd.0 as isize);
        }
    }
}

pub fn start(window: HWND) {
    let set = monitors::read().map(|m| monitor_set(&m)).unwrap_or_default();
    STATE.set(Some(State {
        window,
        hook: None,
        drag_hook: None,
        last_seen: HashMap::new(),
        rules: Vec::new(),
        handled: Handled::default(),
        settle: Settle::new(set),
        recheck: Vec::new(),
        maximized: Vec::new(),
        due: HashSet::new(),
        watched: HashMap::new(),
        watch_hook: None,
        wake: Wake::default(),
        by_hand: HashSet::new(),
        drag_from: None,
    }));
    refresh();
    // Apps that started before us at sign-in were never seen opening.
    if active() && settings::place_on_open() && !rules().is_empty() {
        unsafe {
            SetTimer(Some(window), TIMER_SETTLE, SETTLE_MS, None);
        }
    }
}

/// Reloads the rules, and hooks window events only while a rule applies when a window opens.
pub fn refresh() {
    stop_wake();
    let rules = settings::rules();
    let wanted = active() && settings::place_on_open() && !rules.is_empty();
    let watch_drags = active() && !rules.is_empty();
    STATE.with_borrow_mut(|s| {
        let Some(s) = s else { return };
        for hook in [s.hook.take(), s.drag_hook.take()].into_iter().flatten() {
            unsafe {
                let _ = UnhookWinEvent(hook);
            }
        }
        if watch_drags {
            let hook = unsafe {
                SetWinEventHook(
                    EVENT_SYSTEM_MOVESIZESTART,
                    EVENT_SYSTEM_MOVESIZEEND,
                    None,
                    Some(on_event),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                )
            };
            s.drag_hook = (!hook.is_invalid()).then_some(hook);
        }
        s.handled.0.clear();
        s.due.clear();
        s.recheck.clear();
        s.maximized.clear();
        if wanted {
            seed(&mut s.handled, &rules);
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
        s.rules = rules;
    });
}

fn start_recheck_timer(s: &State) {
    unsafe {
        SetTimer(Some(s.window), TIMER_RECHECK, RECHECK_MS, None);
    }
}

fn start_settle_timer(s: &State) {
    unsafe {
        SetTimer(Some(s.window), TIMER_SETTLE, SETTLE_MS, None);
    }
}

pub fn on_display_change() {
    let now = monitors::read().map(|m| monitor_set(&m));
    diag::log(|| format!("display_change monitors={}", now.as_deref().map_or("failed".into(), diag::monitors)));
    let enabled = active() && settings::place_on_display_change();
    STATE.with_borrow_mut(|s| {
        if let Some(s) = s {
            if s.settle.display_changed(now, enabled || s.wake.active()) {
                start_settle_timer(s);
            }
        }
    });
    countdown::recenter();
}

/// After the PC resumes from sleep.
pub fn on_resume() {
    diag::log(|| "resume".into());
    if active() && settings::wake_countdown() {
        // With the screens still off, their turning on is the wake.
        if STATE.with_borrow(|s| s.as_ref().is_some_and(|s| s.settle.display != Some(0))) {
            begin_wake();
        }
        return;
    }
    if !active() || !settings::place_on_wake() {
        return;
    }
    STATE.with_borrow(|s| {
        if let Some(s) = s {
            start_settle_timer(s);
        }
    });
}

/// The PC is going to sleep: note where the windows are.
pub fn on_suspend() {
    diag::log(|| "suspend".into());
    stop_wake();
    if active() {
        note_positions(None);
    }
}

/// The console display turned off (0), on (1) or dimmed (2).
pub fn on_display_state(state: u32) {
    diag::log(|| format!("display_state {state}"));
    // Before the screens go dark, while every monitor is still there.
    if state != 1 && active() {
        note_positions(None);
    }
    if state != 1 {
        stop_wake();
    }
    let counts_down = active() && settings::wake_countdown();
    let was_off = STATE.with_borrow(|s| s.as_ref().is_some_and(|s| s.settle.display == Some(0)));
    if counts_down && was_off && state == 1 {
        begin_wake();
    }
    let enabled = active() && settings::place_on_wake() && !counts_down;
    STATE.with_borrow_mut(|s| {
        if let Some(s) = s {
            if s.settle.display_state(state, enabled) {
                start_settle_timer(s);
            }
        }
    });
}

pub fn set_locked(locked: bool) {
    diag::log(|| format!("locked {locked}"));
    STATE.with_borrow_mut(|s| {
        if let Some(s) = s {
            s.settle.locked = locked;
            if !locked && s.wake.active() {
                start_settle_timer(s);
            }
        }
    });
}

/// The monitors have been quiet for a moment: put windows back, or go on with the wake.
fn on_settled() {
    let monitors = monitors::connected();
    let away: Vec<String> = ruled_windows(&monitors)
        .into_iter()
        .filter(|&(hwnd, _, to)| monitor_of(hwnd) != to)
        .map(|(_, exe, _)| exe)
        .collect();
    let action = STATE.with_borrow_mut(|s| {
        s.as_mut().map_or(Action::Nothing, |s| s.wake.settled(!away.is_empty(), s.settle.locked))
    });
    match action {
        Action::PutBack => {
            apply_all(None, true);
            start_watch();
        }
        Action::Ask => {
            watch_rules(&monitors);
            ask(&away);
        }
        // With every window in place, this only marks the hidden ones to be moved when shown.
        Action::Watch | Action::Move => {
            apply_except(&by_hand(), None, false);
            watch_rules(&monitors);
        }
        Action::Nothing => {}
    }
}

pub fn on_timer(id: usize) {
    if id == TIMER_WATCH {
        stop_watch();
        return;
    }
    if (id == TIMER_SETTLE || id == TIMER_RECHECK) && mouse_down() {
        // The user may be dragging a window; the timer keeps running and tries again.
        return;
    }
    let now = monitors::read().map(|m| monitor_set(&m));
    if id == TIMER_SETTLE {
        diag::log(|| format!("settle monitors={}", now.as_deref().map_or("failed".into(), diag::monitors)));
    }
    let step = STATE.with_borrow_mut(|s| {
        let s = s.as_mut()?;
        unsafe {
            let _ = KillTimer(Some(s.window), id);
        }
        if id == TIMER_RECHECK {
            return Some(Some((std::mem::take(&mut s.recheck), std::mem::take(&mut s.maximized))));
        }
        if !s.settle.settled(now) {
            // A monitor is only half back: read again shortly.
            unsafe {
                SetTimer(Some(s.window), TIMER_SETTLE, SETTLE_MS, None);
            }
            return None;
        }
        Some(None)
    });
    match step {
        Some(Some((windows, maximized))) => {
            if !active() {
                diag::log(|| format!("recheck skipped windows={}", windows.len()));
                return;
            }
            let (rules, monitors) = (rules(), monitors::connected());
            for (hwnd, on) in maximized {
                fix_restore_position(hwnd, on, &monitors);
            }
            for (hwnd, back) in windows {
                if unsafe { IsWindow(Some(hwnd)).as_bool() } && is_app_window(hwnd) {
                    if let Some(exe) = exe_name(hwnd) {
                        if back {
                            restore(hwnd, &exe, &rules, &monitors);
                        } else {
                            place(hwnd, &exe, &rules, &monitors);
                        }
                    }
                } else {
                    diag::log(|| format!("recheck not ready {} {}", diag::window(hwnd), diag::looks(hwnd)));
                }
            }
        }
        Some(None) => on_settled(),
        None => {}
    }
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
    fn restores_to_where_the_window_was() {
        let monitors = [monitor("a", true), monitor("b", false)];
        // Moved by hand to "b" before sleep, rule says "a": goes back to "b".
        assert_eq!(desired(Some("b"), "a", &monitors).unwrap().path, "b");
        // Never noted: the rule's monitor.
        assert_eq!(desired(None, "a", &monitors).unwrap().path, "a");
        // Its monitor is not back yet: the rule's monitor for now.
        assert_eq!(desired(Some("c"), "a", &monitors).unwrap().path, "a");
        assert!(desired(Some("c"), "d", &monitors).is_none());
    }

    #[test]
    fn settle_waits_for_a_full_read() {
        let mut settle = Settle::new(set(&["a", "b"]));
        settle.display_changed(Some(set(&["b"])), true);
        for _ in 0..SETTLE_RETRIES {
            assert!(!settle.settled(Some(set(&["", "b"]))));
        }
        // Gives up waiting in the end and works with what is connected.
        assert!(settle.settled(Some(set(&["", "b"]))));
        assert!(!settle.settled(None));
        assert!(settle.settled(Some(set(&["a", "b"]))));
        assert_eq!(settle.last_set, set(&["a", "b"]));
    }

    #[test]
    fn monitor_without_a_path_is_a_failed_read() {
        let mut settle = Settle::new(set(&["a", "b"]));
        assert!(!settle.display_changed(Some(set(&["", "b"])), true));
        assert_eq!(settle.last_set, set(&["a", "b"]));
    }

    #[test]
    fn failed_monitor_read_is_ignored() {
        let mut settle = Settle::new(set(&["a", "b"]));
        assert!(!settle.display_changed(None, true));
        assert!(!settle.display_changed(Some(set(&[])), true));
        // The last good set is kept, so a later resolution change is still not a monitor change.
        assert!(!settle.display_changed(Some(set(&["a", "b"])), true));
    }

    #[test]
    fn display_on_while_locked_is_ignored() {
        let mut settle = Settle::new(set(&[]));
        settle.locked = true;
        assert!(!settle.display_state(0, true));
        assert!(!settle.display_state(1, true));
        settle.locked = false;
        assert!(!settle.display_state(0, true));
        assert!(settle.display_state(1, true));
    }

    #[test]
    fn known_window_is_known_until_destroyed() {
        let mut handled = Handled::default();
        assert!(!handled.is_known(7));
        handled.first_show(7);
        assert!(handled.is_known(7));
        handled.destroyed(7);
        assert!(!handled.is_known(7));
    }

    #[test]
    fn display_change_without_set_change_is_ignored() {
        let mut settle = Settle::new(set(&["a", "b"]));
        assert!(!settle.display_changed(Some(set(&["b", "a"])), true));
        assert!(settle.display_changed(Some(set(&["a"])), true));
        assert!(!settle.display_changed(Some(set(&["a"])), true));
    }

    #[test]
    fn settle_restarts_on_each_event() {
        let mut settle = Settle::new(set(&["a", "b"]));
        assert!(settle.display_changed(Some(set(&["b"])), true));
        assert!(settle.display_changed(Some(set(&["a", "b"])), true));
        assert!(settle.display_changed(Some(set(&["b"])), true));
    }

    #[test]
    fn display_change_disabled_option() {
        let mut settle = Settle::new(set(&["a", "b"]));
        assert!(!settle.display_changed(Some(set(&["a"])), false));
        // The set is still remembered, so turning the option on later compares with today.
        assert!(!settle.display_changed(Some(set(&["a"])), true));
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
