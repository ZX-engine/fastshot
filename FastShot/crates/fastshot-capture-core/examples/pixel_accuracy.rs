//! Interactive pixel check. Displays a small test window briefly on the selected display.
use anyhow::{ensure, Result};
use fastshot_capture_core::{enable_dpi_awareness, list_displays, Capture};
use std::time::Duration;
use windows::{
    core::w,
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::*,
    },
};

const COLORS: [u32; 3] = [0x0000_00ff, 0x0000_ff00, 0x00ff_0000];

unsafe extern "system" fn pattern_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_PAINT {
        let mut ps = PAINTSTRUCT::default();
        let dc = unsafe { BeginPaint(hwnd, &mut ps) };
        for (i, color) in COLORS.iter().enumerate() {
            let r = RECT {
                left: i as i32 * 64,
                top: 0,
                right: (i as i32 + 1) * 64,
                bottom: 64,
            };
            let brush = unsafe { CreateSolidBrush(COLORREF(*color)) };
            unsafe {
                FillRect(dc, &r, brush);
                let _ = DeleteObject(HGDIOBJ(brush.0));
            }
        }
        unsafe {
            let _ = EndPaint(hwnd, &ps);
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

fn main() -> Result<()> {
    enable_dpi_awareness();
    let display = list_displays()?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("No display"))?;
    let x = display.rect.x + 40;
    let y = display.rect.y + 80;
    unsafe {
        let module = GetModuleHandleW(None)?;
        let instance = HINSTANCE(module.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(pattern_proc),
            hInstance: instance,
            lpszClassName: w!("FastShotPixelTest"),
            ..Default::default()
        };
        ensure!(
            RegisterClassW(&class) != 0,
            "Register pattern window failed"
        );
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("FastShotPixelTest"),
            w!("Pixel test"),
            WS_POPUP | WS_VISIBLE,
            x,
            y,
            192,
            64,
            None,
            None,
            Some(instance),
            None,
        )?;
        let _ = UpdateWindow(hwnd);
        std::thread::sleep(Duration::from_millis(300));
        let result = (|| -> Result<()> {
            let mut capture = Capture::open(display.id)?;
            let frame = capture.fresh()?;
            for (i, expected) in [[255u8, 0, 0], [0, 255, 0], [0, 0, 255]].iter().enumerate() {
                let px = (x + i as i32 * 64 + 32 - frame.rect.x) as usize;
                let py = (y + 32 - frame.rect.y) as usize;
                let offset = (py * frame.rect.width as usize + px) * 4;
                ensure!(
                    frame.rgba.get(offset..offset + 3) == Some(expected.as_slice()),
                    "Pixel {i} differs from expected RGB"
                );
            }
            Ok(())
        })();
        let _ = DestroyWindow(hwnd);
        result?;
    }
    println!("Pattern pixels matched on display {}", display.id);
    Ok(())
}
