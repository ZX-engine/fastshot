//! Native Win32 window enumeration and desktop-crop capture (no WGC yellow border).
use super::{gdi_capture, now_ms, Frame, Rect, WindowInfo};
use anyhow::{bail, ensure, Context, Result};
use windows::Win32::{
    Foundation::{HWND, LPARAM, POINT, RECT},
    Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS},
    UI::WindowsAndMessaging::{
        EnumWindows, GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
        IsIconic, IsWindowVisible, GWL_EXSTYLE, WS_EX_TOOLWINDOW,
    },
};

pub fn window_bounds(hwnd: HWND) -> Option<Rect> {
    unsafe {
        let mut r = RECT::default();
        let hr = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut r as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        );
        if hr.is_err() {
            GetWindowRect(hwnd, &mut r).ok()?;
        }
        if r.right <= r.left || r.bottom <= r.top {
            return None;
        }
        Some(Rect {
            x: r.left,
            y: r.top,
            width: (r.right - r.left) as u32,
            height: (r.bottom - r.top) as u32,
        })
    }
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    unsafe {
        let hr = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        hr.is_ok() && cloaked != 0
    }
}

fn window_title(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let copied = GetWindowTextW(hwnd, &mut buf);
        if copied <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..copied as usize])
    }
}

pub fn enumerate_windows(include_empty_titles: bool) -> Vec<WindowInfo> {
    struct State {
        list: Vec<WindowInfo>,
        include_empty: bool,
    }
    unsafe extern "system" fn proc(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let state = &mut *(lparam.0 as *mut State);
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() || is_cloaked(hwnd) {
            return true.into();
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if (ex & WS_EX_TOOLWINDOW.0) != 0 {
            return true.into();
        }
        let Some(rect) = window_bounds(hwnd) else {
            return true.into();
        };
        let title = window_title(hwnd);
        if !state.include_empty && title.is_empty() {
            return true.into();
        }
        state.list.push(WindowInfo {
            id: format!("{:x}", hwnd.0 as usize),
            title,
            rect,
        });
        true.into()
    }
    let mut state = State {
        list: Vec::new(),
        include_empty: include_empty_titles,
    };
    unsafe {
        let _ = EnumWindows(Some(proc), LPARAM((&mut state as *mut State).cast::<()>() as isize));
    }
    state.list
}

/// Find the topmost visible, non-cloaked window containing screen point `(x, y)`, excluding `exclude_hwnd`.
pub fn window_at_point(x: i32, y: i32, exclude: &[isize]) -> Option<WindowInfo> {
    let pt = POINT { x, y };
    for w in enumerate_windows(false) {
        let raw = usize::from_str_radix(&w.id, 16).ok()? as isize;
        if exclude.contains(&raw) {
            continue;
        }
        let r = w.rect;
        if pt.x >= r.x
            && pt.y >= r.y
            && pt.x < r.x + r.width as i32
            && pt.y < r.y + r.height as i32
        {
            return Some(w);
        }
    }
    None
}

pub fn capture_window(id: &str) -> Result<(Frame, usize)> {
    let raw = usize::from_str_radix(id.trim_start_matches("0x"), 16)
        .context("Invalid window id hex")?;
    let hwnd = HWND(raw as *mut _);
    unsafe {
        ensure!(!IsIconic(hwnd).as_bool(), "Window is minimized");
    }
    let rect = window_bounds(hwnd).context("Window has invalid bounds or was closed")?;
    let displays = super::list_displays()?;
    let display_id = displays
        .iter()
        .find(|d| d.rect.intersection(rect).is_some())
        .map(|d| d.id)
        .unwrap_or(0);
    if rect.width == 0 || rect.height == 0 {
        bail!("Window dimensions are zero");
    }
    let rgba = gdi_capture::capture(rect)?;
    let now = now_ms();
    Ok((
        Frame {
            rect,
            rgba: rgba.into(),
            frame_id: now,
            content_changed_at: now,
            confirmed_current_at: now,
        },
        display_id,
    ))
}
