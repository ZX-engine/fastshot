//! Modern native floating capture toolbar following the exact design system.
//! - Surface #202024, popup #2A2A2F, border 1px white 8%, text #F5F5F7, secondary #A1A1AA
//! - Accent #4CC2FF (text on accent #001A2B), Record #FF5A5F
//! - Radius: bar 12, button 8, popup 10; soft shadow via UpdateLayeredWindow (per-pixel alpha)
//! - Icons 16px from Segoe Fluent Icons (fallback Segoe MDL2 Assets); Region & Window drawn 1.5px outline
use crate::d2d::{color_hex, create_d2d_factory, create_dwrite_factory, create_text_format, dpi_scale_at, pt, to_wide, to_wide_no_nul};
use crate::settings::{CaptureMode, SourceType};
use anyhow::{Context, Result};
use fastshot_capture_core::Rect;
use std::ffi::c_void;
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1DCRenderTarget, ID2D1Factory, ID2D1SolidColorBrush, D2D1_DRAW_TEXT_OPTIONS_NONE,
    D2D1_ELLIPSE, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE,
    D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteFactory, IDWriteTextFormat, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SPACE,
    VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::*;

pub const WM_APP_TOOLBAR_ACTION: u32 = WM_APP + 101;
const TIMER_TOOLTIP: usize = 1;
const TIMER_ANIM: usize = 2;

const COL_SURFACE: u32 = 0x202024;
const COL_TEXT: u32 = 0xF5F5F7;
const COL_SEC: u32 = 0xA1A1AA;
const COL_ACCENT: u32 = 0x4CC2FF;
const COL_ON_ACCENT: u32 = 0x001A2B;
const COL_RECORD: u32 = 0xFF5A5F;

const SHADOW_PAD_X: f32 = 24.0;
const SHADOW_PAD_TOP: f32 = 16.0;
const SHADOW_PAD_BOT: f32 = 32.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolbarAction {
    SetMode(CaptureMode),
    SetSource(SourceType),
    ToggleSpeaker,
    ToggleMic,
    StartRecord,
    MoreMenu,
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ItemId {
    ModeSwitch,
    SrcRegion,
    SrcWindow,
    SrcFull,
    Speaker,
    Mic,
    StartRecord,
    More,
    Close,
}

struct ItemRect {
    id: ItemId,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    tooltip: &'static str,
    label: &'static str,
}

struct ToolbarState {
    hwnd: HWND,
    notify_hwnd: HWND,
    mode: CaptureMode,
    source: SourceType,
    speaker_on: bool,
    mic_on: bool,
    record_enabled: bool,
    scale: f32,
    monitor_rect: Rect,
    bar_w: f32,
    bar_h: f32,
    items: Vec<ItemRect>,
    hover_idx: Option<usize>,
    pressed_idx: Option<usize>,
    focus_idx: usize,
    tracking: bool,
    thumb_t: f32, // 0.0 = Screenshot, 1.0 = Record
    thumb_target: f32,
    fade_t: f32,
    anim_enabled: bool,
    d2d: ID2D1Factory,
    dwrite: IDWriteFactory,
    icon_font: IDWriteTextFormat,
    ui_font: IDWriteTextFormat,
    ui_bold: IDWriteTextFormat,
    dc_rt: Option<ID2D1DCRenderTarget>,
    tooltip_hwnd: Option<HWND>,
    pending_tip_idx: Option<usize>,
    tip_shown_idx: Option<usize>,
}

fn animations_enabled() -> bool {
    let mut enabled: i32 = 1;
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&mut enabled as *mut i32).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
    enabled != 0
}

fn icon_font_name(dwrite: &IDWriteFactory) -> &'static str {
    unsafe {
        let mut coll = None;
        if dwrite.GetSystemFontCollection(&mut coll, false).is_ok() {
            if let Some(c) = coll {
                let mut idx = 0u32;
                let mut exists = false.into();
                if c.FindFamilyName(w!("Segoe Fluent Icons"), &mut idx, &mut exists).is_ok()
                    && exists.as_bool()
                {
                    return "Segoe Fluent Icons";
                }
            }
        }
    }
    "Segoe MDL2 Assets"
}

fn make_icon_format(dwrite: &IDWriteFactory, size: f32) -> Result<IDWriteTextFormat> {
    let name = to_wide(icon_font_name(dwrite));
    unsafe {
        let f = dwrite
            .CreateTextFormat(
                windows::core::PCWSTR(name.as_ptr()),
                None,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!(""),
            )
            .context("CreateTextFormat icon font failed")?;
        let _ = f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
        let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        Ok(f)
    }
}

fn make_ui_format(dwrite: &IDWriteFactory, size: f32, bold: bool) -> Result<IDWriteTextFormat> {
    let f = create_text_format(dwrite, size, bold)?;
    unsafe {
        let _ = f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
        let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    }
    Ok(f)
}

impl ToolbarState {
    fn is_source_selected(&self, id: ItemId) -> bool {
        matches!(
            (id, self.source),
            (ItemId::SrcRegion, SourceType::Rectangle | SourceType::Freeform)
                | (ItemId::SrcWindow, SourceType::Window)
                | (ItemId::SrcFull, SourceType::Screen | SourceType::All)
        )
    }

    fn build_layout(&mut self) -> (i32, i32) {
        let s = self.scale;
        let bh = 48.0 * s;
        let btn = 36.0 * s;
        let gap = 4.0 * s;
        let pad = 6.0 * s;
        let div_w = 13.0 * s; // 6 gap + 1px line + 6 gap
        let by = SHADOW_PAD_TOP * s + (bh - btn) * 0.5;
        let mut x = SHADOW_PAD_X * s + pad;
        let mut items = Vec::new();

        // 1. Toggle Switch (72x32)
        let sw_w = 72.0 * s;
        let sw_h = 32.0 * s;
        items.push(ItemRect {
            id: ItemId::ModeSwitch,
            x,
            y: SHADOW_PAD_TOP * s + (bh - sw_h) * 0.5,
            w: sw_w,
            h: sw_h,
            tooltip: "Switch Screenshot / Record mode",
            label: "",
        });
        x += sw_w + div_w;

        // 2. Sources: Region, Window, Full (only selected shows icon + label)
        let sources = [
            (ItemId::SrcRegion, "Region", "Select region"),
            (ItemId::SrcWindow, "Window", "Select window"),
            (ItemId::SrcFull, "Full", "Current monitor"),
        ];
        for (id, label, tip) in sources {
            let sel = self.is_source_selected(id);
            let iw = if sel {
                (36.0 + label.len() as f32 * 7.2 + 10.0) * s
            } else {
                btn
            };
            items.push(ItemRect {
                id,
                x,
                y: by,
                w: iw,
                h: btn,
                tooltip: tip,
                label,
            });
            x += iw + gap;
        }
        x -= gap;
        x += div_w;

        // 3. Record controls: Speaker, Mic, (● Record)
        if self.mode == CaptureMode::Record {
            items.push(ItemRect {
                id: ItemId::Speaker,
                x,
                y: by,
                w: btn,
                h: btn,
                tooltip: "System audio",
                label: "",
            });
            x += btn + gap;
            items.push(ItemRect {
                id: ItemId::Mic,
                x,
                y: by,
                w: btn,
                h: btn,
                tooltip: "Microphone",
                label: "",
            });
            x += btn + gap;
            let rw = 84.0 * s;
            items.push(ItemRect {
                id: ItemId::StartRecord,
                x,
                y: by + 2.0 * s,
                w: rw,
                h: btn - 4.0 * s,
                tooltip: "Start recording (Enter)",
                label: "Record",
            });
            x += rw + div_w;
        }

        // 4. More & Close
        items.push(ItemRect {
            id: ItemId::More,
            x,
            y: by,
            w: btn,
            h: btn,
            tooltip: "More options",
            label: "",
        });
        x += btn + gap;
        items.push(ItemRect {
            id: ItemId::Close,
            x,
            y: by,
            w: btn,
            h: btn,
            tooltip: "Close (Esc)",
            label: "",
        });
        x += btn + pad;

        self.bar_w = x - SHADOW_PAD_X * s;
        self.bar_h = bh;
        self.items = items;
        if self.focus_idx >= self.items.len() {
            self.focus_idx = 0;
        }
        let win_w = (self.bar_w + SHADOW_PAD_X * 2.0 * s).ceil() as i32;
        let win_h = (self.bar_h + (SHADOW_PAD_TOP + SHADOW_PAD_BOT) * s).ceil() as i32;
        (win_w, win_h)
    }

    fn hit_test(&self, px: i32, py: i32) -> Option<usize> {
        let x = px as f32;
        let y = py as f32;
        self.items
            .iter()
            .position(|it| x >= it.x && x <= it.x + it.w && y >= it.y && y <= it.y + it.h)
    }

    fn position_and_render(&mut self) {
        let (win_w, win_h) = self.build_layout();
        self.render_layered(win_w, win_h);
    }

    fn render_layered(&mut self, win_w: i32, win_h: i32) {
        let s = self.scale;
        let alpha_mul = self.fade_t.clamp(0.0, 1.0);
        let slide_y = ((1.0 - self.fade_t) * 6.0 * s).round() as i32;

        unsafe {
            let screen = GetDC(None);
            let mem = CreateCompatibleDC(Some(screen));
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: win_w,
                    biHeight: -win_h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let Ok(hbmp) = CreateDIBSection(Some(screen), &info, DIB_RGB_COLORS, &mut bits, None, 0)
            else {
                let _ = DeleteDC(mem);
                let _ = ReleaseDC(None, screen);
                return;
            };
            let old = SelectObject(mem, HGDIOBJ(hbmp.0));
            std::ptr::write_bytes(bits, 0, (win_w * win_h * 4) as usize);

            if self.dc_rt.is_none() {
                let props = D2D1_RENDER_TARGET_PROPERTIES {
                    r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: 96.0,
                    dpiY: 96.0,
                    ..Default::default()
                };
                self.dc_rt = self.d2d.CreateDCRenderTarget(&props).ok();
            }

            if let Some(rt) = self.dc_rt.clone() {
                let rc = windows::Win32::Foundation::RECT {
                    left: 0,
                    top: 0,
                    right: win_w,
                    bottom: win_h,
                };
                if rt.BindDC(mem, &rc).is_ok() {
                    rt.BeginDraw();
                    rt.Clear(Some(&color_hex(0x000000, 0.0)));

                    let bx = SHADOW_PAD_X * s;
                    let by = SHADOW_PAD_TOP * s;
                    let bw = self.bar_w;
                    let bh = self.bar_h;
                    let bar_r = 12.0 * s;

                    // Soft layered drop shadow (y +8, blur ~24, black 35%)
                    for i in (1..=10).rev() {
                        let expand = i as f32 * 2.0 * s;
                        let a = (0.042 * (1.0 - (i as f32 - 1.0) / 10.0)).max(0.0);
                        if let Ok(sb) = rt.CreateSolidColorBrush(&color_hex(0x000000, a), None) {
                            let srr = D2D1_ROUNDED_RECT {
                                rect: D2D_RECT_F {
                                    left: bx - expand * 0.65,
                                    top: by + 8.0 * s - expand * 0.45,
                                    right: bx + bw + expand * 0.65,
                                    bottom: by + bh + 8.0 * s + expand * 0.65,
                                },
                                radiusX: bar_r + expand * 0.4,
                                radiusY: bar_r + expand * 0.4,
                            };
                            rt.FillRoundedRectangle(&srr, &sb);
                        }
                    }

                    // Surface #202024 + 1px white 8% border
                    if let (Ok(surf), Ok(border), Ok(div_b), Ok(hover_b), Ok(press_b), Ok(accent), Ok(on_acc), Ok(rec_b), Ok(text_b), Ok(sec_b)) = (
                        rt.CreateSolidColorBrush(&color_hex(COL_SURFACE, 0.98), None),
                        rt.CreateSolidColorBrush(&color_hex(0xFFFFFF, 0.08), None),
                        rt.CreateSolidColorBrush(&color_hex(0xFFFFFF, 0.10), None),
                        rt.CreateSolidColorBrush(&color_hex(0xFFFFFF, 0.08), None),
                        rt.CreateSolidColorBrush(&color_hex(0xFFFFFF, 0.12), None),
                        rt.CreateSolidColorBrush(&color_hex(COL_ACCENT, 1.0), None),
                        rt.CreateSolidColorBrush(&color_hex(COL_ON_ACCENT, 1.0), None),
                        rt.CreateSolidColorBrush(&color_hex(COL_RECORD, 1.0), None),
                        rt.CreateSolidColorBrush(&color_hex(COL_TEXT, 1.0), None),
                        rt.CreateSolidColorBrush(&color_hex(COL_SEC, 1.0), None),
                    ) {
                        let bar_rr = D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: bx,
                                top: by,
                                right: bx + bw,
                                bottom: by + bh,
                            },
                            radiusX: bar_r,
                            radiusY: bar_r,
                        };
                        rt.FillRoundedRectangle(&bar_rr, &surf);
                        rt.DrawRoundedRectangle(&bar_rr, &border, 1.0, None);

                        // Dividers (1x24 white 10%)
                        for it in &self.items {
                            if matches!(it.id, ItemId::SrcRegion | ItemId::Speaker | ItemId::More) {
                                let dx = it.x - 6.5 * s;
                                rt.DrawLine(
                                    pt(dx, by + 12.0 * s),
                                    pt(dx, by + bh - 12.0 * s),
                                    &div_b,
                                    1.0,
                                    None,
                                );
                            }
                        }

                        // Draw items
                        for (idx, it) in self.items.iter().enumerate() {
                            let hovered = self.hover_idx == Some(idx);
                            let pressed = self.pressed_idx == Some(idx);
                            let focused = self.focus_idx == idx;
                            let r = D2D_RECT_F {
                                left: it.x,
                                top: it.y,
                                right: it.x + it.w,
                                bottom: it.y + it.h,
                            };

                            if it.id == ItemId::ModeSwitch {
                                self.draw_switch(&rt, &r, s, &surf, &border, &accent, &on_acc, &rec_b, &sec_b);
                                if focused {
                                    let fr = D2D1_ROUNDED_RECT { rect: r, radiusX: 16.0 * s, radiusY: 16.0 * s };
                                    rt.DrawRoundedRectangle(&fr, &accent, 2.0, None);
                                }
                                continue;
                            }

                            let rr = D2D1_ROUNDED_RECT {
                                rect: r,
                                radiusX: 8.0 * s,
                                radiusY: 8.0 * s,
                            };

                            if it.id == ItemId::StartRecord {
                                rt.FillRoundedRectangle(&rr, &rec_b);
                                if pressed {
                                    rt.FillRoundedRectangle(&rr, &press_b);
                                } else if hovered {
                                    rt.FillRoundedRectangle(&rr, &hover_b);
                                }
                                let cy = (r.top + r.bottom) * 0.5;
                                rt.FillEllipse(
                                    &D2D1_ELLIPSE {
                                        point: pt(r.left + 14.0 * s, cy),
                                        radiusX: 4.5 * s,
                                        radiusY: 4.5 * s,
                                    },
                                    &text_b,
                                );
                                let tr = D2D_RECT_F { left: r.left + 20.0 * s, ..r };
                                let txt = to_wide_no_nul("Record");
                                rt.DrawText(&txt, &self.ui_bold, &tr, &text_b, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
                                if focused {
                                    rt.DrawRoundedRectangle(&rr, &text_b, 2.0, None);
                                }
                                continue;
                            }

                            let selected_src = self.is_source_selected(it.id);
                            let active_toggle = (it.id == ItemId::Speaker && self.speaker_on)
                                || (it.id == ItemId::Mic && self.mic_on);

                            if selected_src {
                                rt.FillRoundedRectangle(&rr, &accent);
                                if pressed {
                                    rt.FillRoundedRectangle(&rr, &press_b);
                                }
                                // Icon left + label right in #001A2B
                                let ic_r = D2D_RECT_F { left: r.left + 6.0 * s, right: r.left + 30.0 * s, ..r };
                                self.draw_item_icon(&rt, it.id, &ic_r, s, &on_acc);
                                let lb_r = D2D_RECT_F { left: r.left + 28.0 * s, right: r.right - 6.0 * s, ..r };
                                let txt = to_wide_no_nul(it.label);
                                rt.DrawText(&txt, &self.ui_bold, &lb_r, &on_acc, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
                            } else {
                                if active_toggle {
                                    if let Ok(tb) = rt.CreateSolidColorBrush(&color_hex(COL_ACCENT, 0.18), None) {
                                        rt.FillRoundedRectangle(&rr, &tb);
                                    }
                                } else if pressed {
                                    rt.FillRoundedRectangle(&rr, &press_b);
                                } else if hovered {
                                    rt.FillRoundedRectangle(&rr, &hover_b);
                                }
                                let ic_b: &ID2D1SolidColorBrush = if active_toggle {
                                    &accent
                                } else if it.id == ItemId::Close && hovered {
                                    &rec_b
                                } else if hovered {
                                    &text_b
                                } else {
                                    &sec_b
                                };
                                self.draw_item_icon(&rt, it.id, &r, s, ic_b);
                            }

                            if focused {
                                rt.DrawRoundedRectangle(&rr, &accent, 2.0, None);
                            }
                        }
                    }

                    let _ = rt.EndDraw(None, None);
                }
            }

            let m = self.monitor_rect;
            let dst_x = m.x + ((m.width as i32 - win_w) / 2);
            let dst_y = m.y + (12.0 * s).round() as i32 - (SHADOW_PAD_TOP * s).round() as i32 - slide_y;
            let dst_pt = POINT { x: dst_x, y: dst_y };
            let win_sz = SIZE { cx: win_w, cy: win_h };
            let src_pt = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: (alpha_mul * 255.0).round() as u8,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                self.hwnd,
                Some(screen),
                Some(&dst_pt),
                Some(&win_sz),
                Some(mem),
                Some(&src_pt),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );

            let _ = SelectObject(mem, old);
            let _ = DeleteObject(HGDIOBJ(hbmp.0));
            let _ = DeleteDC(mem);
            let _ = ReleaseDC(None, screen);
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_switch(
        &self,
        rt: &ID2D1DCRenderTarget,
        r: &D2D_RECT_F,
        s: f32,
        _surf: &ID2D1SolidColorBrush,
        border: &ID2D1SolidColorBrush,
        accent: &ID2D1SolidColorBrush,
        on_acc: &ID2D1SolidColorBrush,
        rec_b: &ID2D1SolidColorBrush,
        sec_b: &ID2D1SolidColorBrush,
    ) {
        if let Ok(track_bg) = rt.CreateSolidColorBrush(&color_hex(0x141417, 1.0), None) {
            let track = D2D1_ROUNDED_RECT { rect: *r, radiusX: 16.0 * s, radiusY: 16.0 * s };
            rt.FillRoundedRectangle(&track, &track_bg);
            rt.DrawRoundedRectangle(&track, border, 1.0, None);
        }
        let thumb_w = 32.0 * s;
        let thumb_h = 26.0 * s;
        let pad = 3.0 * s;
        let travel = (r.right - r.left) - thumb_w - pad * 2.0;
        let tx = r.left + pad + travel * self.thumb_t;
        let tr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: tx,
                top: r.top + pad,
                right: tx + thumb_w,
                bottom: r.top + pad + thumb_h,
            },
            radiusX: 13.0 * s,
            radiusY: 13.0 * s,
        };
        let thumb_brush = if self.mode == CaptureMode::Record { rec_b } else { accent };
        rt.FillRoundedRectangle(&tr, thumb_brush);

        let left_r = D2D_RECT_F { left: r.left + pad, right: r.left + pad + thumb_w, ..*r };
        let right_r = D2D_RECT_F { left: r.right - pad - thumb_w, right: r.right - pad, ..*r };
        let cam_b = if self.thumb_t < 0.5 { on_acc } else { sec_b };
        let vid_b = if self.thumb_t >= 0.5 { on_acc } else { sec_b };
        let cam = [0xE722u16];
        let vid = [0xE714u16];
        rt.DrawText(&cam, &self.icon_font, &left_r, cam_b, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
        rt.DrawText(&vid, &self.icon_font, &right_r, vid_b, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
    }

    unsafe fn draw_item_icon(
        &self,
        rt: &ID2D1DCRenderTarget,
        id: ItemId,
        r: &D2D_RECT_F,
        s: f32,
        b: &ID2D1SolidColorBrush,
    ) {
        let cx = (r.left + r.right) * 0.5;
        let cy = (r.top + r.bottom) * 0.5;
        match id {
            ItemId::SrcRegion => {
                // 1.5px outline dashed-style frame
                let bx = D2D_RECT_F { left: cx - 7.0 * s, top: cy - 5.5 * s, right: cx + 7.0 * s, bottom: cy + 5.5 * s };
                rt.DrawRectangle(&bx, b, 1.5 * s, None);
                let d = 2.4 * s;
                rt.DrawLine(pt(cx + 7.0 * s, cy + 5.5 * s), pt(cx + 7.0 * s + d, cy + 5.5 * s), b, 1.5 * s, None);
                rt.DrawLine(pt(cx + 7.0 * s, cy + 5.5 * s), pt(cx + 7.0 * s, cy + 5.5 * s + d), b, 1.5 * s, None);
            }
            ItemId::SrcWindow => {
                // 1.5px outline window frame with titlebar line
                let rr = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F { left: cx - 7.5 * s, top: cy - 6.0 * s, right: cx + 7.5 * s, bottom: cy + 6.0 * s },
                    radiusX: 2.0 * s,
                    radiusY: 2.0 * s,
                };
                rt.DrawRoundedRectangle(&rr, b, 1.5 * s, None);
                rt.DrawLine(pt(cx - 7.5 * s, cy - 2.0 * s), pt(cx + 7.5 * s, cy - 2.0 * s), b, 1.5 * s, None);
            }
            _ => {
                let ch: u16 = match id {
                    ItemId::SrcFull => 0xE740,
                    ItemId::Speaker => 0xE767,
                    ItemId::Mic => 0xE720,
                    ItemId::More => 0xE712,
                    ItemId::Close => 0xE711,
                    _ => return,
                };
                let glyph = [ch];
                rt.DrawText(&glyph, &self.icon_font, r, b, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
            }
        }
    }

    fn emit(&self, action: ToolbarAction) {
        let code = encode_action(action);
        unsafe {
            let _ = PostMessageW(Some(self.notify_hwnd), WM_APP_TOOLBAR_ACTION, WPARAM(code), LPARAM(0));
        }
    }

    fn activate(&mut self, idx: usize) {
        let Some(id) = self.items.get(idx).map(|i| i.id) else {
            return;
        };
        match id {
            ItemId::ModeSwitch => {
                if !self.record_enabled {
                    return;
                }
                let next = if self.mode == CaptureMode::Screenshot {
                    CaptureMode::Record
                } else {
                    CaptureMode::Screenshot
                };
                self.set_mode(next);
                self.emit(ToolbarAction::SetMode(next));
            }
            ItemId::SrcRegion => {
                self.source = SourceType::Rectangle;
                self.position_and_render();
                self.emit(ToolbarAction::SetSource(SourceType::Rectangle));
            }
            ItemId::SrcWindow => {
                self.source = SourceType::Window;
                self.position_and_render();
                self.emit(ToolbarAction::SetSource(SourceType::Window));
            }
            ItemId::SrcFull => {
                self.source = SourceType::Screen;
                self.position_and_render();
                self.emit(ToolbarAction::SetSource(SourceType::Screen));
            }
            ItemId::Speaker => {
                self.speaker_on = !self.speaker_on;
                self.position_and_render();
                self.emit(ToolbarAction::ToggleSpeaker);
            }
            ItemId::Mic => {
                self.mic_on = !self.mic_on;
                self.position_and_render();
                self.emit(ToolbarAction::ToggleMic);
            }
            ItemId::StartRecord => self.emit(ToolbarAction::StartRecord),
            ItemId::More => self.emit(ToolbarAction::MoreMenu),
            ItemId::Close => self.emit(ToolbarAction::Cancel),
        }
    }

    fn set_mode(&mut self, mode: CaptureMode) {
        self.mode = mode;
        self.thumb_target = if mode == CaptureMode::Record { 1.0 } else { 0.0 };
        if self.anim_enabled {
            unsafe {
                let _ = SetTimer(Some(self.hwnd), TIMER_ANIM, 16, None);
            }
        } else {
            self.thumb_t = self.thumb_target;
        }
        self.position_and_render();
    }

    fn hide_tooltip(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_TOOLTIP);
            if let Some(tip) = self.tooltip_hwnd {
                let _ = ShowWindow(tip, SW_HIDE);
            }
        }
        self.pending_tip_idx = None;
        self.tip_shown_idx = None;
    }

    fn show_tooltip_now(&mut self, idx: usize) {
        let Some(it) = self.items.get(idx) else {
            return;
        };
        if self.is_source_selected(it.id) {
            return;
        }
        let text = it.tooltip;
        let cx = it.x + it.w * 0.5;
        let by = it.y + it.h;
        unsafe {
            let mut wr = windows::Win32::Foundation::RECT::default();
            let _ = GetWindowRect(self.hwnd, &mut wr);
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let tip = match self.tooltip_hwnd {
                Some(t) => t,
                None => {
                    let Ok(t) = CreateWindowExW(
                        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                        w!("STATIC"),
                        w!(""),
                        WS_POPUP | WS_BORDER | WINDOW_STYLE(1),
                        0, 0, 140, 24,
                        Some(self.hwnd),
                        None,
                        Some(hinst.into()),
                        None,
                    ) else {
                        return;
                    };
                    self.tooltip_hwnd = Some(t);
                    t
                }
            };
            let wt = to_wide(text);
            let _ = SetWindowTextW(tip, windows::core::PCWSTR(wt.as_ptr()));
            let tw = ((text.len() as f32 * 6.8 + 18.0) * self.scale).ceil() as i32;
            let th = (24.0 * self.scale).ceil() as i32;
            let _ = SetWindowPos(
                tip,
                Some(HWND_TOPMOST),
                wr.left + cx as i32 - tw / 2,
                wr.top + by as i32 + (8.0 * self.scale) as i32,
                tw,
                th,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
        self.tip_shown_idx = Some(idx);
    }
}

pub fn encode_action(a: ToolbarAction) -> usize {
    match a {
        ToolbarAction::SetMode(CaptureMode::Screenshot) => 1,
        ToolbarAction::SetMode(CaptureMode::Record) => 2,
        ToolbarAction::SetSource(SourceType::Rectangle) => 10,
        ToolbarAction::SetSource(SourceType::Freeform) => 11,
        ToolbarAction::SetSource(SourceType::Window) => 12,
        ToolbarAction::SetSource(SourceType::Screen) => 13,
        ToolbarAction::SetSource(SourceType::All) => 14,
        ToolbarAction::ToggleSpeaker => 15,
        ToolbarAction::ToggleMic => 16,
        ToolbarAction::StartRecord => 20,
        ToolbarAction::MoreMenu => 21,
        ToolbarAction::Cancel => 99,
    }
}

pub fn decode_action(v: usize) -> Option<ToolbarAction> {
    match v {
        1 => Some(ToolbarAction::SetMode(CaptureMode::Screenshot)),
        2 => Some(ToolbarAction::SetMode(CaptureMode::Record)),
        10 => Some(ToolbarAction::SetSource(SourceType::Rectangle)),
        11 => Some(ToolbarAction::SetSource(SourceType::Freeform)),
        12 => Some(ToolbarAction::SetSource(SourceType::Window)),
        13 => Some(ToolbarAction::SetSource(SourceType::Screen)),
        14 => Some(ToolbarAction::SetSource(SourceType::All)),
        15 => Some(ToolbarAction::ToggleSpeaker),
        16 => Some(ToolbarAction::ToggleMic),
        20 => Some(ToolbarAction::StartRecord),
        21 => Some(ToolbarAction::MoreMenu),
        99 => Some(ToolbarAction::Cancel),
        _ => None,
    }
}

pub struct Toolbar {
    pub hwnd: HWND,
    state: *mut ToolbarState,
}

impl Toolbar {
    pub fn show(
        notify_hwnd: HWND,
        monitor_rect: Rect,
        mode: CaptureMode,
        source: SourceType,
        record_enabled: bool,
        speaker_on: bool,
        mic_on: bool,
    ) -> Result<Self> {
        let d2d = create_d2d_factory()?;
        let dwrite = create_dwrite_factory()?;
        let scale = dpi_scale_at(
            monitor_rect.x + monitor_rect.width as i32 / 2,
            monitor_rect.y + monitor_rect.height as i32 / 2,
        );
        let icon_font = make_icon_format(&dwrite, 16.0 * scale)?;
        let ui_font = make_ui_format(&dwrite, 13.0 * scale, false)?;
        let ui_bold = make_ui_format(&dwrite, 13.0 * scale, true)?;
        let anim_enabled = animations_enabled();

        let hinst = unsafe { GetModuleHandleW(None)? };
        let class = w!("FastShotToolbarLayered");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
            lpszClassName: class,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassExW(&wc);
        }

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
                class,
                w!("FastShot Toolbar"),
                WS_POPUP,
                monitor_rect.x,
                monitor_rect.y,
                360,
                96,
                None,
                None,
                Some(hinst.into()),
                None,
            )
            .context("CreateWindowExW toolbar failed")?
        };

        let eff_mode = if record_enabled { mode } else { CaptureMode::Screenshot };
        let tt = if eff_mode == CaptureMode::Record { 1.0 } else { 0.0 };
        let state = Box::into_raw(Box::new(ToolbarState {
            hwnd,
            notify_hwnd,
            mode: eff_mode,
            source,
            speaker_on,
            mic_on,
            record_enabled,
            scale,
            monitor_rect,
            bar_w: 300.0,
            bar_h: 48.0,
            items: Vec::new(),
            hover_idx: None,
            pressed_idx: None,
            focus_idx: 0,
            tracking: false,
            thumb_t: tt,
            thumb_target: tt,
            fade_t: if anim_enabled { 0.25 } else { 1.0 },
            anim_enabled,
            d2d,
            dwrite,
            icon_font,
            ui_font,
            ui_bold,
            dc_rt: None,
            tooltip_hwnd: None,
            pending_tip_idx: None,
            tip_shown_idx: None,
        }));

        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
            (*state).position_and_render();
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            if anim_enabled {
                let _ = SetTimer(Some(hwnd), TIMER_ANIM, 16, None);
            }
        }
        Ok(Self { hwnd, state })
    }

    pub fn set_mode(&mut self, mode: CaptureMode) {
        unsafe {
            if !self.state.is_null() {
                (*self.state).set_mode(mode);
            }
        }
    }

    pub fn set_source(&mut self, source: SourceType) {
        unsafe {
            if !self.state.is_null() {
                (*self.state).source = source;
                (*self.state).position_and_render();
            }
        }
    }
}

impl Drop for Toolbar {
    fn drop(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_TOOLTIP);
            let _ = KillTimer(Some(self.hwnd), TIMER_ANIM);
            if !self.state.is_null() {
                if let Some(tip) = (*self.state).tooltip_hwnd.take() {
                    let _ = DestroyWindow(tip);
                }
            }
            let _ = DestroyWindow(self.hwnd);
            if !self.state.is_null() {
                drop(Box::from_raw(self.state));
                self.state = std::ptr::null_mut();
            }
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ToolbarState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let st = &mut *ptr;
    match msg {
        WM_TIMER => {
            if wparam.0 == TIMER_TOOLTIP {
                let _ = KillTimer(Some(hwnd), TIMER_TOOLTIP);
                if let Some(idx) = st.pending_tip_idx {
                    st.show_tooltip_now(idx);
                }
            } else if wparam.0 == TIMER_ANIM {
                let mut active = false;
                if st.fade_t < 1.0 {
                    st.fade_t = (st.fade_t + 0.16).min(1.0);
                    active = true;
                }
                let diff = st.thumb_target - st.thumb_t;
                if diff.abs() > 0.01 {
                    st.thumb_t += diff * 0.32;
                    active = true;
                } else {
                    st.thumb_t = st.thumb_target;
                }
                st.position_and_render();
                if !active {
                    let _ = KillTimer(Some(hwnd), TIMER_ANIM);
                }
            }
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
            }
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let hit = st.hit_test(x, y);
            if hit != st.hover_idx {
                st.hover_idx = hit;
                st.hide_tooltip();
                if let Some(idx) = hit {
                    st.pending_tip_idx = Some(idx);
                    let _ = SetTimer(Some(hwnd), TIMER_TOOLTIP, 400, None);
                }
                st.position_and_render();
            }
            LRESULT(0)
        }
        0x02A3 /* WM_MOUSELEAVE */ => {
            st.tracking = false;
            st.hover_idx = None;
            st.pressed_idx = None;
            st.hide_tooltip();
            st.position_and_render();
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            st.pressed_idx = st.hit_test(x, y);
            st.position_and_render();
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let hit = st.hit_test(x, y);
            let was = st.pressed_idx.take();
            if hit.is_some() && hit == was {
                st.hide_tooltip();
                st.activate(hit.unwrap());
            } else {
                st.position_and_render();
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            if vk == VK_ESCAPE.0 {
                st.emit(ToolbarAction::Cancel);
            } else if vk == VK_RIGHT.0 || vk == VK_TAB.0 {
                if !st.items.is_empty() {
                    st.focus_idx = (st.focus_idx + 1) % st.items.len();
                    st.position_and_render();
                }
            } else if vk == VK_LEFT.0 {
                if !st.items.is_empty() {
                    st.focus_idx = (st.focus_idx + st.items.len() - 1) % st.items.len();
                    st.position_and_render();
                }
            } else if vk == VK_RETURN.0 || vk == VK_SPACE.0 {
                st.activate(st.focus_idx);
            }
            LRESULT(0)
        }
        WM_CTLCOLORSTATIC => {
            let hdc = HDC(wparam.0 as *mut _);
            let _ = SetTextColor(hdc, COLORREF(0x00F7F5F5));
            let _ = SetBkColor(hdc, COLORREF(0x002F2A2A)); // #2A2A2F in BGR
            use std::sync::atomic::{AtomicIsize, Ordering};
            static BR: AtomicIsize = AtomicIsize::new(0);
            let mut raw = BR.load(Ordering::Relaxed);
            if raw == 0 {
                raw = CreateSolidBrush(COLORREF(0x002F2A2A)).0 as isize;
                BR.store(raw, Ordering::Relaxed);
            }
            LRESULT(raw)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
