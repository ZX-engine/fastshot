//! Bottom-right thumbnail notification (240px wide, #202024, 6s paused on hover).
//! Screenshot actions: Edit, Save, Close. Recording actions: Play, Show folder, Close.
use crate::d2d::{color_hex, create_d2d_factory, create_dwrite_factory, create_hwnd_rt, create_text_format, dpi_scale_at, to_wide_no_nul};
use anyhow::{Context, Result};
use fastshot_capture_core::Rect;
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_IGNORE, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap, ID2D1Factory, ID2D1HwndRenderTarget, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
    D2D1_BITMAP_PROPERTIES, D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteTextFormat, DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_CENTER,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{CreateRoundRectRgn, InvalidateRect, SetWindowRgn};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::WindowsAndMessaging::*;

pub const WM_APP_TOAST_ACTION: u32 = WM_APP + 103;
const TIMER_AUTO_CLOSE: usize = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastAction {
    Save = 2,
    Edit = 3,
    Close = 4,
    Play = 5,
    ShowFolder = 6,
}

struct ToastBtn {
    action: ToastAction,
    label: &'static str,
    rect: D2D_RECT_F,
    accent: bool,
}

struct ToastState {
    hwnd: HWND,
    notify_hwnd: HWND,
    scale: f32,
    img_w: u32,
    img_h: u32,
    bgra: Vec<u8>,
    buttons: Vec<ToastBtn>,
    thumb_rect: D2D_RECT_F,
    hover_btn: Option<usize>,
    tracking: bool,
    d2d: ID2D1Factory,
    font: IDWriteTextFormat,
    rt: Option<ID2D1HwndRenderTarget>,
    bmp: Option<ID2D1Bitmap>,
}

impl ToastState {
    fn redraw(&self) {
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    fn hit_btn(&self, x: f32, y: f32) -> Option<usize> {
        self.buttons.iter().position(|b| {
            x >= b.rect.left && x <= b.rect.right && y >= b.rect.top && y <= b.rect.bottom
        })
    }

    fn hit_thumb(&self, x: f32, y: f32) -> bool {
        let r = self.thumb_rect;
        x >= r.left && x <= r.right && y >= r.top && y <= r.bottom
    }

    fn paint(&mut self) {
        let mut wr = windows::Win32::Foundation::RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut wr);
        }
        let cw = (wr.right - wr.left).max(1) as u32;
        let ch = (wr.bottom - wr.top).max(1) as u32;
        if self.rt.is_none() {
            self.rt = create_hwnd_rt(&self.d2d, self.hwnd, cw, ch).ok();
        }
        let Some(rt) = self.rt.clone() else {
            return;
        };
        if self.bmp.is_none() && self.img_w > 0 && self.img_h > 0 && !self.bgra.is_empty() {
            let props = D2D1_BITMAP_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: 96.0,
                dpiY: 96.0,
            };
            self.bmp = unsafe {
                rt.CreateBitmap(
                    D2D_SIZE_U { width: self.img_w, height: self.img_h },
                    Some(self.bgra.as_ptr().cast()),
                    self.img_w * 4,
                    &props,
                )
                .ok()
            };
        }
        let s = self.scale;
        unsafe {
            rt.BeginDraw();
            rt.Clear(Some(&color_hex(0x202024, 1.0)));

            let Ok(border_b) = rt.CreateSolidColorBrush(&color_hex(0xFFFFFF, 0.08), None) else { let _ = rt.EndDraw(None, None); return; };
            let Ok(btn_bg) = rt.CreateSolidColorBrush(&color_hex(0x2A2A2F, 1.0), None) else { let _ = rt.EndDraw(None, None); return; };
            let Ok(hover_b) = rt.CreateSolidColorBrush(&color_hex(0xFFFFFF, 0.12), None) else { let _ = rt.EndDraw(None, None); return; };
            let Ok(accent_b) = rt.CreateSolidColorBrush(&color_hex(0x4CC2FF, 1.0), None) else { let _ = rt.EndDraw(None, None); return; };
            let Ok(on_acc) = rt.CreateSolidColorBrush(&color_hex(0x001A2B, 1.0), None) else { let _ = rt.EndDraw(None, None); return; };
            let Ok(text_b) = rt.CreateSolidColorBrush(&color_hex(0xF5F5F7, 1.0), None) else { let _ = rt.EndDraw(None, None); return; };

            let outer = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F { left: 0.5, top: 0.5, right: cw as f32 - 0.5, bottom: ch as f32 - 0.5 },
                radiusX: 12.0 * s,
                radiusY: 12.0 * s,
            };
            rt.DrawRoundedRectangle(&outer, &border_b, 1.0, None);

            if let Some(bmp) = &self.bmp {
                let tr = self.thumb_rect;
                let rw = tr.right - tr.left;
                let rh = tr.bottom - tr.top;
                let aspect = self.img_w as f32 / self.img_h.max(1) as f32;
                let (dw, dh) = if rw / rh > aspect { (rh * aspect, rh) } else { (rw, rw / aspect.max(0.01)) };
                let dst = D2D_RECT_F {
                    left: tr.left + (rw - dw) * 0.5,
                    top: tr.top + (rh - dh) * 0.5,
                    right: tr.left + (rw + dw) * 0.5,
                    bottom: tr.top + (rh + dh) * 0.5,
                };
                rt.DrawBitmap(bmp, Some(&dst), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
                rt.DrawRectangle(&dst, &border_b, 1.0, None);
            }

            for (idx, b) in self.buttons.iter().enumerate() {
                let rr = D2D1_ROUNDED_RECT { rect: b.rect, radiusX: 8.0 * s, radiusY: 8.0 * s };
                let hovered = self.hover_btn == Some(idx);
                if b.accent {
                    rt.FillRoundedRectangle(&rr, &accent_b);
                    if hovered { rt.FillRoundedRectangle(&rr, &hover_b); }
                    let txt = to_wide_no_nul(b.label);
                    rt.DrawText(&txt, &self.font, &b.rect, &on_acc, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
                } else {
                    rt.FillRoundedRectangle(&rr, if hovered { &hover_b } else { &btn_bg });
                    rt.DrawRoundedRectangle(&rr, &border_b, 1.0, None);
                    let txt = to_wide_no_nul(b.label);
                    rt.DrawText(&txt, &self.font, &b.rect, &text_b, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
                }
            }

            if rt.EndDraw(None, None).is_err() {
                self.rt = None;
                self.bmp = None;
            }
        }
    }
}

pub struct Toast {
    pub hwnd: HWND,
    state: *mut ToastState,
}

impl Toast {
    pub fn show(notify_hwnd: HWND, monitor_rect: Rect, bgra: Vec<u8>, img_w: u32, img_h: u32) -> Result<Self> {
        Self::show_inner(
            notify_hwnd,
            monitor_rect,
            bgra,
            img_w,
            img_h,
            &[
                (ToastAction::Edit, "Edit", true),
                (ToastAction::Save, "Save", false),
                (ToastAction::Close, "Close", false),
            ],
        )
    }

    #[allow(dead_code)]
    pub fn show_recording(notify_hwnd: HWND, monitor_rect: Rect, bgra: Vec<u8>, img_w: u32, img_h: u32) -> Result<Self> {
        Self::show_inner(
            notify_hwnd,
            monitor_rect,
            bgra,
            img_w,
            img_h,
            &[
                (ToastAction::Play, "Play", true),
                (ToastAction::ShowFolder, "Show folder", false),
                (ToastAction::Close, "Close", false),
            ],
        )
    }

    fn show_inner(
        notify_hwnd: HWND,
        monitor_rect: Rect,
        bgra: Vec<u8>,
        img_w: u32,
        img_h: u32,
        specs: &[(ToastAction, &'static str, bool)],
    ) -> Result<Self> {
        let d2d = create_d2d_factory()?;
        let dwrite = create_dwrite_factory()?;
        let scale = dpi_scale_at(
            monitor_rect.x + monitor_rect.width as i32 - 16,
            monitor_rect.y + monitor_rect.height as i32 - 16,
        );
        let font = create_text_format(&dwrite, 12.0 * scale, true)?;
        unsafe {
            let _ = font.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            let _ = font.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        }

        let w = (240.0 * scale).round() as i32;
        let h = (182.0 * scale).round() as i32;
        let pad = 8.0 * scale;
        let btn_h = 30.0 * scale;
        let thumb_rect = D2D_RECT_F {
            left: pad,
            top: pad,
            right: w as f32 - pad,
            bottom: h as f32 - pad * 2.0 - btn_h,
        };
        let by = h as f32 - pad - btn_h;
        let gap = 4.0 * scale;
        let bw = (w as f32 - pad * 2.0 - gap * (specs.len() - 1) as f32) / specs.len() as f32;
        let buttons = specs
            .iter()
            .enumerate()
            .map(|(i, (action, label, accent))| ToastBtn {
                action: *action,
                label,
                accent: *accent,
                rect: D2D_RECT_F {
                    left: pad + i as f32 * (bw + gap),
                    top: by,
                    right: pad + i as f32 * (bw + gap) + bw,
                    bottom: by + btn_h,
                },
            })
            .collect();

        let hinst = unsafe { GetModuleHandleW(None)? };
        let class = w!("FastShotToastClass");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW | CS_DROPSHADOW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            hCursor: unsafe { LoadCursorW(None, IDC_HAND).unwrap_or_default() },
            lpszClassName: class,
            ..Default::default()
        };
        unsafe { let _ = RegisterClassExW(&wc); }

        let x = monitor_rect.x + monitor_rect.width as i32 - w - (16.0 * scale) as i32;
        let y = monitor_rect.y + monitor_rect.height as i32 - h - (56.0 * scale) as i32;

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class,
                w!("FastShot Preview"),
                WS_POPUP,
                x, y, w, h,
                None, None, Some(hinst.into()), None,
            )
            .context("CreateWindowExW toast failed")?
        };

        let state = Box::into_raw(Box::new(ToastState {
            hwnd, notify_hwnd, scale, img_w, img_h, bgra, buttons, thumb_rect,
            hover_btn: None, tracking: false, d2d, font, rt: None, bmp: None,
        }));

        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
            let r = (12.0 * scale).round() as i32 * 2;
            let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, r, r);
            if !rgn.is_invalid() {
                let _ = SetWindowRgn(hwnd, Some(rgn), true);
            }
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = SetTimer(Some(hwnd), TIMER_AUTO_CLOSE, 6000, None);
        }
        Ok(Self { hwnd, state })
    }
}

impl Drop for Toast {
    fn drop(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_AUTO_CLOSE);
            let _ = DestroyWindow(self.hwnd);
            if !self.state.is_null() {
                drop(Box::from_raw(self.state));
                self.state = std::ptr::null_mut();
            }
        }
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ToastState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let st = &mut *ptr;
    match msg {
        WM_PAINT => {
            let mut ps = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
            let _ = windows::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut ps);
            st.paint();
            let _ = windows::Win32::Graphics::Gdi::EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_TIMER if wparam.0 == TIMER_AUTO_CLOSE => {
            let _ = KillTimer(Some(hwnd), TIMER_AUTO_CLOSE);
            let _ = PostMessageW(Some(st.notify_hwnd), WM_APP_TOAST_ACTION, WPARAM(ToastAction::Close as usize), LPARAM(0));
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if !st.tracking {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);
                st.tracking = true;
                let _ = KillTimer(Some(hwnd), TIMER_AUTO_CLOSE);
            }
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let hit = st.hit_btn(x, y);
            if hit != st.hover_btn {
                st.hover_btn = hit;
                st.redraw();
            }
            LRESULT(0)
        }
        0x02A3 /* WM_MOUSELEAVE */ => {
            st.tracking = false;
            st.hover_btn = None;
            st.redraw();
            let _ = SetTimer(Some(hwnd), TIMER_AUTO_CLOSE, 3500, None);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            if let Some(idx) = st.hit_btn(x, y) {
                let a = st.buttons[idx].action;
                let _ = PostMessageW(Some(st.notify_hwnd), WM_APP_TOAST_ACTION, WPARAM(a as usize), LPARAM(0));
            } else if st.hit_thumb(x, y) {
                let _ = PostMessageW(Some(st.notify_hwnd), WM_APP_TOAST_ACTION, WPARAM(ToastAction::Edit as usize), LPARAM(0));
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
