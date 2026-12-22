//! A small window that counts down before windows are moved, and can be cancelled. It exists only
//! while it counts.

use crate::i18n::tr;
use crate::monitors;
use crate::switcher::{create_font, scale};
use crate::theme::{self, Theme};
use std::cell::RefCell;
use std::sync::Once;
use windows::core::{w, BOOL, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, TrackMouseEvent, UnregisterHotKey, MOD_NOREPEAT, TME_LEAVE, TRACKMOUSEEVENT,
    VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::*;

const CLASS: PCWSTR = w!("AltTabHere.Countdown");
const TIMER_SECOND: usize = 1;
const HOTKEY_ESC: i32 = 1;

struct View {
    window: HWND,
    left: u32,
    heading: Vec<u16>,
    apps: Vec<u16>,
    theme: Theme,
    /// The monitor's DPI, enlarged by the "Text size" setting.
    dpi: i32,
    font: HFONT,
    number_font: HFONT,
    hovered: bool,
    done: fn(bool),
}

impl View {
    fn px(&self, value: i32) -> i32 {
        scale(value, self.dpi)
    }

    fn cancel_button(&self, client: RECT) -> RECT {
        let margin = self.px(16);
        let (right, bottom) = (client.right - margin, client.bottom - margin);
        RECT { left: right - self.px(112), top: bottom - self.px(32), right, bottom }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.font.into());
            let _ = DeleteObject(self.number_font.into());
        }
    }
}

thread_local! {
    // Never borrowed across a Win32 call that can send messages back to our window.
    static VIEW: RefCell<Option<View>> = const { RefCell::new(None) };
}

fn heading(template: &str, count: usize) -> String {
    template.replace("{n}", &count.to_string())
}

fn app_list(apps: &[String]) -> String {
    let mut names: Vec<&str> = apps.iter().map(|a| a.strip_suffix(".exe").unwrap_or(a)).collect();
    names.sort();
    names.dedup();
    names.join(", ")
}

fn register_class() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: GetModuleHandleW(None).unwrap_or_default().into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassW(&class);
    });
}

/// Where the window goes on the main monitor, and the scale to draw it with.
fn placement() -> Option<(RECT, i32)> {
    let main = monitors::connected().into_iter().find(|m| m.primary)?;
    let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
    unsafe {
        let _ = GetDpiForMonitor(main.handle, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
    }
    let dpi = dpi_x as i32 * theme::text_scale() / 100;
    let work = main.work;
    let (work_w, work_h) = (work.right - work.left, work.bottom - work.top);
    let (width, height) = (scale(360, dpi).min(work_w), scale(168, dpi).min(work_h));
    let (left, top) = (work.left + (work_w - width) / 2, work.top + (work_h - height) / 2);
    Some((RECT { left, top, right: left + width, bottom: top + height }, dpi))
}

/// Shows the countdown for `apps`. `done` gets true when the time is up and false on Cancel or
/// Esc, after the window is gone. False when the window could not be shown.
pub fn show(seconds: u32, apps: &[String], done: fn(bool)) -> bool {
    dismiss();
    register_class();
    let Some((rect, dpi)) = placement() else { return false };
    let mut names = apps.to_vec();
    names.sort();
    names.dedup();
    let title = heading(tr("countdown_title"), names.len());
    unsafe {
        let window = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            CLASS,
            &HSTRING::from(&title),
            WS_POPUP,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            None,
            None,
            GetModuleHandleW(None).ok().map(Into::into),
            None,
        );
        let Ok(window) = window else { return false };
        let theme = theme::load();
        VIEW.set(Some(View {
            window,
            left: seconds,
            heading: title.encode_utf16().collect(),
            apps: app_list(&names).encode_utf16().collect(),
            theme,
            dpi,
            font: create_font(scale(13, dpi)),
            number_font: create_font(scale(40, dpi)),
            hovered: false,
            done,
        }));
        let round = DWMWCP_ROUND;
        let dark = BOOL::from(theme.dark);
        let (corner, mode) = (DWMWA_WINDOW_CORNER_PREFERENCE, DWMWA_USE_IMMERSIVE_DARK_MODE);
        let _ = DwmSetWindowAttribute(window, corner, &round as *const _ as *const _, 4);
        let _ = DwmSetWindowAttribute(window, mode, &dark as *const _ as *const _, 4);
        if SetTimer(Some(window), TIMER_SECOND, 1000, None) == 0 {
            dismiss();
            return false;
        }
        // Another program may already have Esc; the button still works then.
        let _ = RegisterHotKey(Some(window), HOTKEY_ESC, MOD_NOREPEAT, VK_ESCAPE.0 as u32);
        let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
    }
    true
}

/// Closes the window and hands back what to call, so that it is called once.
fn close() -> Option<fn(bool)> {
    let view = VIEW.take()?;
    unsafe {
        let _ = DestroyWindow(view.window);
    }
    Some(view.done)
}

/// Closes the countdown without an answer.
pub fn dismiss() {
    close();
}

fn answer(finished: bool) {
    if let Some(done) = close() {
        done(finished);
    }
}

/// Centres the window again after the monitors changed.
pub fn recenter() {
    let Some(window) = VIEW.with_borrow(|v| v.as_ref().map(|v| v.window)) else { return };
    let Some((rect, dpi)) = placement() else { return };
    VIEW.with_borrow_mut(|v| {
        let Some(v) = v.as_mut().filter(|v| v.dpi != dpi) else { return };
        unsafe {
            let _ = DeleteObject(v.font.into());
            let _ = DeleteObject(v.number_font.into());
        }
        v.dpi = dpi;
        v.font = create_font(scale(13, dpi));
        v.number_font = create_font(scale(40, dpi));
    });
    unsafe {
        let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
        let flags = SWP_NOZORDER | SWP_NOACTIVATE;
        let _ = SetWindowPos(window, None, rect.left, rect.top, width, height, flags);
        let _ = InvalidateRect(Some(window), None, false);
    }
}

fn on_second(window: HWND) {
    let left = VIEW.with_borrow_mut(|v| {
        v.as_mut().map(|v| {
            v.left = v.left.saturating_sub(1);
            v.left
        })
    });
    if left == Some(0) {
        answer(true);
    } else {
        unsafe {
            let _ = InvalidateRect(Some(window), None, false);
        }
    }
}

fn over_cancel(window: HWND, lparam: LPARAM) -> bool {
    let (x, y) = (lparam.0 as i16 as i32, (lparam.0 >> 16) as i16 as i32);
    let mut client = RECT::default();
    unsafe {
        let _ = GetClientRect(window, &mut client);
    }
    VIEW.with_borrow(|v| {
        v.as_ref().is_some_and(|v| {
            let b = v.cancel_button(client);
            x >= b.left && x < b.right && y >= b.top && y < b.bottom
        })
    })
}

fn set_hovered(window: HWND, hovered: bool) {
    let changed = VIEW.with_borrow_mut(|v| {
        v.as_mut().is_some_and(|v| std::mem::replace(&mut v.hovered, hovered) != hovered)
    });
    if changed {
        unsafe {
            let _ = InvalidateRect(Some(window), None, false);
        }
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TIMER => on_second(window),
        WM_HOTKEY => answer(false),
        WM_LBUTTONUP if over_cancel(window, lparam) => answer(false),
        WM_MOUSEMOVE => {
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: window,
                dwHoverTime: 0,
            };
            let _ = TrackMouseEvent(&mut track);
            set_hovered(window, over_cancel(window, lparam));
        }
        WM_MOUSELEAVE => set_hovered(window, false),
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_PAINT => paint(window),
        WM_ERASEBKGND => return LRESULT(1),
        WM_CLOSE => answer(false),
        WM_DESTROY => {
            let _ = UnregisterHotKey(Some(window), HOTKEY_ESC);
        }
        _ => return DefWindowProcW(window, msg, wparam, lparam),
    }
    LRESULT(0)
}

unsafe fn paint(window: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let dc = BeginPaint(window, &mut ps);
    let mut client = RECT::default();
    let _ = GetClientRect(window, &mut client);
    // Draw off screen first so nothing flickers.
    let memory = CreateCompatibleDC(Some(dc));
    let bitmap = CreateCompatibleBitmap(dc, client.right, client.bottom);
    let old = SelectObject(memory, bitmap.into());
    VIEW.with_borrow(|v| {
        if let Some(view) = v {
            draw(memory, client, view);
        }
    });
    let _ = BitBlt(dc, 0, 0, client.right, client.bottom, Some(memory), 0, 0, SRCCOPY);
    SelectObject(memory, old);
    let _ = DeleteObject(bitmap.into());
    let _ = DeleteDC(memory);
    let _ = EndPaint(window, &ps);
}

unsafe fn draw(dc: HDC, client: RECT, view: &View) {
    let px = |v| view.px(v);
    let theme = &view.theme;
    let background = CreateSolidBrush(theme.background);
    FillRect(dc, &client, background);
    let _ = DeleteObject(background.into());
    SetBkMode(dc, TRANSPARENT);
    SetTextColor(dc, theme.text);
    let old_font = SelectObject(dc, view.font.into());

    let line = DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX;
    let (left, right) = (px(16), client.right - px(16));
    let mut row = RECT { left, top: px(16), right, bottom: px(36) };
    DrawTextW(dc, &mut view.heading.clone(), &mut row, line);
    let mut row = RECT { left, top: px(40), right, bottom: px(60) };
    DrawTextW(dc, &mut view.apps.clone(), &mut row, line);

    let button = view.cancel_button(client);
    let brush = CreateSolidBrush(theme.tile);
    let edge = if view.hovered { theme.selection } else { theme.border };
    let pen = CreatePen(PS_SOLID, px(1).max(1), edge);
    let (old_brush, old_pen) = (SelectObject(dc, brush.into()), SelectObject(dc, pen.into()));
    let _ = RoundRect(dc, button.left, button.top, button.right, button.bottom, px(8), px(8));
    SelectObject(dc, old_brush);
    SelectObject(dc, old_pen);
    let _ = DeleteObject(brush.into());
    let _ = DeleteObject(pen.into());
    let centered = DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX;
    let mut label: Vec<u16> = tr("cancel").encode_utf16().collect();
    DrawTextW(dc, &mut label, &mut button.clone(), centered);

    SelectObject(dc, view.number_font.into());
    SetTextColor(dc, theme.selection);
    let mut number: Vec<u16> = view.left.to_string().encode_utf16().collect();
    let mut area = RECT { left, top: px(72), right, bottom: client.bottom - px(40) };
    DrawTextW(dc, &mut number, &mut area, centered);
    SelectObject(dc, old_font);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heading_has_the_count() {
        assert_eq!(heading("Apps: {n}", 3), "Apps: 3");
    }

    #[test]
    fn app_list_has_each_app_once_without_exe() {
        let apps = ["warp.exe", "chrome.exe", "warp.exe"].map(String::from);
        assert_eq!(app_list(&apps), "chrome, warp");
    }
}
