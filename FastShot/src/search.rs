//! Circle-to-Search style Smart Search overlay (Shift+Alt+V).
//! - Freezes the desktop first, plays a smooth 500ms whole-page edge glow (respects animations setting).
//! - Clean selection: smooth thin accent loop while dragging, NO ugly white bounding box.
//! - Once selected: dims outside subtly, reveals selection clearly, and opens a sleek 400px
//!   right-docked Side Panel with:
//!   - QR Code (offline via `rqrr`): clickable Open link (http/https only) & Copy
//!   - Auto-detected Arabic/English text (`Windows.Media.Ocr`): Search Google, Translate, Copy
//!   - Image Search: Google Lens via temp HTML DataTransfer upload (deleted after 60s)
//! - Bottom "Ask about your screen..." real text input box (Enter -> Google Search).
use crate::clipboard::{copy_bgra_to_clipboard, save_png_atomic_bgra};
use crate::d2d::to_wide;
use anyhow::{Context, Result};
use fastshot_capture_core::{logger, Rect};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::{resize, FilterType};
use image::{ColorType, GrayImage, RgbaImage};
use std::io::Cursor;
use std::path::PathBuf;
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, VK_ESCAPE, VK_RETURN};
use windows::Win32::UI::WindowsAndMessaging::*;

pub const WM_APP_SEARCH_DONE: u32 = WM_APP + 120;
const TIMER_GLOW: usize = 1;
const ID_ASK_EDIT: isize = 2001;

struct BarBtn {
    label: &'static str,
    rect: RECT,
    id: u8,
}

struct PanelBtn {
    label: &'static str,
    rect: RECT,
    id: u8, // 1=OpenQR, 2=CopyQR, 3=Lens, 4=CopyText, 5=SearchText, 6=Translate, 7=ClosePanel
    primary: bool,
}

struct SidePanel {
    rect: RECT,
    title: String,
    body: String,
    qr_url: Option<String>,
    ocr_text: Option<String>,
    sel_bgra: Vec<u8>,
    sel_w: u32,
    sel_h: u32,
    btns: Vec<PanelBtn>,
}

struct SearchState {
    hwnd: HWND,
    notify_hwnd: HWND,
    ask_edit: HWND,
    vrect: Rect,
    frozen_bgra: Vec<u8>,
    dib_full: (HDC, HBITMAP, HGDIOBJ),
    dib_dim: (HDC, HBITMAP, HGDIOBJ),
    dib_back: (HDC, HBITMAP, HGDIOBJ),
    dragging: bool,
    sel_rect: Option<Rect>,
    loop_pts: Vec<POINT>,
    glow_step: u32,
    glow_enabled: bool,
    bar_rect: RECT,
    bar_btns: Vec<BarBtn>,
    ask_bar_rect: RECT,
    ask_send_rect: RECT,
    font: HFONT,
    title_font: HFONT,
    small_font: HFONT,
    edit_bg: HBRUSH,
    panel: Option<SidePanel>,
}

fn anim_enabled() -> bool {
    let mut e: i32 = 1;
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&mut e as *mut i32).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
    e != 0
}

fn make_dib(screen: HDC, w: i32, h: i32, src: Option<&[u8]>) -> Result<(HDC, HBITMAP, HGDIOBJ)> {
    unsafe {
        let dc = CreateCompatibleDC(Some(screen));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(Some(screen), &info, DIB_RGB_COLORS, &mut bits, None, 0)
            .context("Search CreateDIBSection failed")?;
        let old = SelectObject(dc, HGDIOBJ(bmp.0));
        if let Some(s) = src {
            std::ptr::copy_nonoverlapping(s.as_ptr(), bits.cast::<u8>(), s.len());
        } else {
            std::ptr::write_bytes(bits, 0, (w as usize) * (h as usize) * 4);
        }
        Ok((dc, bmp, old))
    }
}

fn drop_dib(d: (HDC, HBITMAP, HGDIOBJ)) {
    unsafe {
        if !d.2.0.is_null() { let _ = SelectObject(d.0, d.2); }
        if !d.1.0.is_null() { let _ = DeleteObject(HGDIOBJ(d.1.0)); }
        if !d.0.0.is_null() { let _ = DeleteDC(d.0); }
    }
}

fn b64_encode(data: &[u8]) -> String {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    let mut i = 0;
    while i < data.len() {
        let b0 = data[i];
        let b1 = if i + 1 < data.len() { data[i + 1] } else { 0 };
        let b2 = if i + 2 < data.len() { data[i + 2] } else { 0 };
        out.push(TBL[(b0 >> 2) as usize] as char);
        out.push(TBL[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(if i + 1 < data.len() { TBL[(((b1 & 0x0F) << 2) | (b2 >> 6)) as usize] as char } else { '=' });
        out.push(if i + 2 < data.len() { TBL[(b2 & 0x3F) as usize] as char } else { '=' });
        i += 3;
    }
    out
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn find_chrome() -> Option<PathBuf> {
    let mut candidates = vec![
        PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
        PathBuf::from(r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"),
    ];
    if let Some(la) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(PathBuf::from(la).join(r"Google\Chrome\Application\chrome.exe"));
    }
    candidates.into_iter().find(|p| p.exists())
}

fn open_in_browser(url: &str) {
    if let Some(chrome) = find_chrome() {
        if std::process::Command::new(chrome).arg(url).spawn().is_ok() {
            return;
        }
    }
    let wurl = to_wide(url);
    unsafe {
        let _ = windows::Win32::UI::Shell::ShellExecuteW(
            None,
            w!("open"),
            windows::core::PCWSTR(wurl.as_ptr()),
            None,
            None,
            SW_SHOW,
        );
    }
}

fn crop_bgra(src: &[u8], full: Rect, r: Rect) -> Vec<u8> {
    let fw = full.width as usize;
    let sx = (r.x - full.x).max(0) as usize;
    let sy = (r.y - full.y).max(0) as usize;
    let rw = r.width as usize;
    let rh = r.height as usize;
    let mut out = vec![0u8; rw * rh * 4];
    for y in 0..rh {
        let s = ((sy + y) * fw + sx) * 4;
        let d = y * rw * 4;
        if s + rw * 4 <= src.len() {
            out[d..d + rw * 4].copy_from_slice(&src[s..s + rw * 4]);
        }
    }
    out
}

fn is_safe_http_url(s: &str) -> bool {
    let l = s.trim().to_ascii_lowercase();
    l.starts_with("http://") || l.starts_with("https://")
}

fn has_arabic(s: &str) -> bool {
    s.chars().any(|c| ('\u{0600}'..='\u{06FF}').contains(&c) || ('\u{0750}'..='\u{077F}').contains(&c))
}

fn decode_qr_bgra(bgra: &[u8], width: u32, height: u32) -> Option<String> {
    let mut gray = Vec::with_capacity((width * height) as usize);
    for px in bgra.chunks_exact(4) {
        let luma = (px[2] as u32 * 77 + px[1] as u32 * 150 + px[0] as u32 * 29) >> 8;
        gray.push(luma as u8);
    }
    let img = GrayImage::from_raw(width, height, gray)?;
    let mut prepared = rqrr::PreparedImage::prepare(img);
    for grid in prepared.detect_grids() {
        if let Ok((_meta, content)) = grid.decode() {
            let trimmed = content.trim().to_string();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

fn copy_text_to_clipboard(text: &str) {
    use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    let wide = to_wide(text);
    let bytes = wide.len() * 2;
    unsafe {
        if OpenClipboard(None).is_ok() {
            let _ = EmptyClipboard();
            if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, bytes) {
                let ptr = GlobalLock(hmem);
                if !ptr.is_null() {
                    std::ptr::copy_nonoverlapping(wide.as_ptr().cast::<u8>(), ptr.cast::<u8>(), bytes);
                    let _ = GlobalUnlock(hmem);
                    let _ = SetClipboardData(13, Some(windows::Win32::Foundation::HANDLE(hmem.0)));
                }
            }
            let _ = CloseClipboard();
        }
    }
}

pub fn submit_image_to_lens(bgra: Vec<u8>, width: u32, height: u32) {
    std::thread::spawn(move || {
        let res = (|| -> Result<PathBuf> {
            let mut rgba = bgra.clone();
            for px in rgba.chunks_exact_mut(4) {
                px.swap(0, 2);
                px[3] = 255;
            }
            let img = RgbaImage::from_raw(width, height, rgba)
                .context("Invalid image for Lens upload")?;
            let long = width.max(height);
            let final_img = if long > 1600 {
                let s = 1600.0 / long as f64;
                resize(&img, ((width as f64 * s).round() as u32).max(1), ((height as f64 * s).round() as u32).max(1), FilterType::Triangle)
            } else {
                img
            };
            let mut rgb = Vec::with_capacity((final_img.width() * final_img.height() * 3) as usize);
            for px in final_img.chunks_exact(4) {
                rgb.push(px[0]);
                rgb.push(px[1]);
                rgb.push(px[2]);
            }
            let mut jpeg_buf = Cursor::new(Vec::new());
            JpegEncoder::new_with_quality(&mut jpeg_buf, 85)
                .encode(&rgb, final_img.width(), final_img.height(), ColorType::Rgb8.into())
                .context("JPEG encode failed")?;
            let b64 = b64_encode(&jpeg_buf.into_inner());
            let html = format!(
r#"<!doctype html><html><head><meta charset="utf-8"><title>FastShot Search</title>
<style>body{{background:#202024;color:#F5F5F7;font-family:'Segoe UI',sans-serif;display:flex;align-items:center;justify-content:center;height:100vh;margin:0}}</style></head>
<body><p>Uploading selection to Google Lens...</p>
<form id="f" method="POST" action="https://lens.google.com/v3/upload" enctype="multipart/form-data">
<input id="inp" type="file" name="encoded_image" hidden></form>
<script>
const b64="{b64}";
const bin=atob(b64);const bytes=new Uint8Array(bin.length);
for(let i=0;i<bin.length;i++)bytes[i]=bin.charCodeAt(i);
const file=new File([bytes],"fastshot.jpg",{{type:"image/jpeg"}});
const dt=new DataTransfer();dt.items.add(file);
document.getElementById("inp").files=dt.files;
document.getElementById("f").submit();
</script></body></html>"#
            );
            let ts = fastshot_capture_core::now_ms();
            let path = std::env::temp_dir().join(format!("fastshot-lens-{ts}.html"));
            std::fs::write(&path, html)?;
            Ok(path)
        })();
        match res {
            Ok(path) => {
                let url = format!("file:///{}", path.display().to_string().replace('\\', "/"));
                logger::log_info(&format!("Opening Lens upload page: {}", path.display()));
                open_in_browser(&url);
                std::thread::sleep(std::time::Duration::from_secs(60));
                let _ = std::fs::remove_file(&path);
            }
            Err(e) => {
                logger::log_error(&format!("Lens HTML upload failed ({e:#}); copying image & opening Lens"));
                let _ = copy_bgra_to_clipboard(&bgra, width, height);
                open_in_browser("https://lens.google.com/");
            }
        }
    });
}

fn run_windows_ocr(bgra: &[u8], width: u32, height: u32) -> Result<String> {
    let ts = fastshot_capture_core::now_ms();
    let png_path = std::env::temp_dir().join(format!("fastshot-ocr-{ts}.png"));
    save_png_atomic_bgra(bgra, width, height, &png_path)?;
    let ps_script = format!(
r#"
$ErrorActionPreference='Stop'
Add-Type -AssemblyName System.Runtime.WindowsRuntime
[Windows.Storage.StorageFile,Windows.Storage,ContentType=WindowsRuntime]|Out-Null
[Windows.Graphics.Imaging.BitmapDecoder,Windows.Graphics,ContentType=WindowsRuntime]|Out-Null
[Windows.Media.Ocr.OcrEngine,Windows.Foundation,ContentType=WindowsRuntime]|Out-Null
function Await($op,$t){{
  $m=[System.WindowsRuntimeSystemExtensions].GetMethods()|Where-Object{{$_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1'}}|Select-Object -First 1
  $tk=$m.MakeGenericMethod($t).Invoke($null,@($op));$tk.Wait(-1)|Out-Null;$tk.Result
}}
$f=Await ([Windows.Storage.StorageFile]::GetFileFromPathAsync('{0}')) ([Windows.Storage.StorageFile])
$s=Await ($f.OpenAsync([Windows.Storage.FileAccessMode]::Read)) ([Windows.Storage.Streams.IRandomAccessStream])
$d=Await ([Windows.Graphics.Imaging.BitmapDecoder]::CreateAsync($s)) ([Windows.Graphics.Imaging.BitmapDecoder])
$b=Await ($d.GetSoftwareBitmapAsync()) ([Windows.Graphics.Imaging.SoftwareBitmap])
$lang=[Windows.Globalization.Language]::new('ar-SA')
$eng=if([Windows.Media.Ocr.OcrEngine]::IsLanguageSupported($lang)){{[Windows.Media.Ocr.OcrEngine]::TryCreateFromLanguage($lang)}}else{{[Windows.Media.Ocr.OcrEngine]::TryCreateFromUserProfileLanguages()}}
if(-not $eng){{throw 'OCR engine unavailable'}}
$res=Await ($eng.RecognizeAsync($b)) ([Windows.Media.Ocr.OcrResult])
$lines=@()
foreach($ln in $res.Lines){{
  $txt=$ln.Text
  if($txt -match '[\u0600-\u06FF]'){{
    $words=$ln.Words|Sort-Object {{$_.BoundingRect.X}} -Descending|ForEach-Object{{$_.Text}}
    $lines+=($words -join ' ')
  }}else{{
    $lines+=$txt
  }}
}}
[Console]::OutputEncoding=[System.Text.Encoding]::UTF8
Write-Output ($lines -join "`n")
$s.Dispose()
"#,
        png_path.display().to_string().replace('\'', "''")
    );
    let out = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps_script])
        .output()
        .context("Failed to run Windows.Media.Ocr")?;
    let _ = std::fs::remove_file(&png_path);
    if !out.status.success() {
        anyhow::bail!("OCR failed");
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn get_edit_text(hwnd: HWND) -> String {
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
        String::from_utf16_lossy(&buf[..copied as usize]).trim().to_string()
    }
}

impl SearchState {
    fn loop_bbox(&self) -> Option<Rect> {
        if self.loop_pts.len() < 3 {
            return None;
        }
        let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        for p in &self.loop_pts {
            x0 = x0.min(p.x);
            y0 = y0.min(p.y);
            x1 = x1.max(p.x);
            y1 = y1.max(p.y);
        }
        let w = (x1 - x0).max(0) as u32;
        let h = (y1 - y0).max(0) as u32;
        (w >= 14 && h >= 14).then_some(Rect {
            x: self.vrect.x + x0,
            y: self.vrect.y + y0,
            width: w,
            height: h,
        })
    }

    fn open_side_panel(&mut self, rect: Rect) {
        let Some(clipped) = rect.intersection(self.vrect) else { return; };
        self.sel_rect = Some(clipped);
        self.loop_pts.clear();
        let px = crop_bgra(&self.frozen_bgra, self.vrect, clipped);

        let vw = self.vrect.width as i32;
        let vh = self.vrect.height as i32;
        let pw = 380i32;
        let panel_rect = RECT { left: vw - pw - 16, top: 72, right: vw - 16, bottom: vh - 76 };
        let bx = panel_rect.left + 16;
        let bw = pw - 32;
        let bh = 36;
        let gap = 8;

        // 1. Offline QR decode first
        if let Some(qr) = decode_qr_bgra(&px, clipped.width, clipped.height) {
            let safe_url = is_safe_http_url(&qr);
            let mut y = panel_rect.bottom - 16 - bh * 3 - gap * 2;
            let mut btns = Vec::new();
            if safe_url {
                btns.push(PanelBtn { label: "Open link in browser", rect: RECT { left: bx, top: y, right: bx + bw, bottom: y + bh }, id: 1, primary: true });
                y += bh + gap;
            }
            btns.push(PanelBtn { label: "Copy link / QR text", rect: RECT { left: bx, top: y, right: bx + bw, bottom: y + bh }, id: 2, primary: !safe_url });
            y += bh + gap;
            btns.push(PanelBtn { label: "Search Image (Google Lens)", rect: RECT { left: bx, top: y, right: bx + bw, bottom: y + bh }, id: 3, primary: false });
            btns.push(PanelBtn { label: "✕", rect: RECT { left: panel_rect.right - 42, top: panel_rect.top + 12, right: panel_rect.right - 12, bottom: panel_rect.top + 38 }, id: 7, primary: false });

            self.panel = Some(SidePanel {
                rect: panel_rect,
                title: "QR Code Detected".into(),
                body: qr.clone(),
                qr_url: Some(qr),
                ocr_text: None,
                sel_bgra: px,
                sel_w: clipped.width,
                sel_h: clipped.height,
                btns,
            });
            return;
        }

        // 2. Auto offline OCR (Arabic + English)
        let ocr_text = run_windows_ocr(&px, clipped.width, clipped.height)
            .ok()
            .filter(|t| !t.trim().is_empty());

        let mut btns = Vec::new();
        let mut y = panel_rect.bottom - 16 - bh * (if ocr_text.is_some() { 4 } else { 1 }) - gap * (if ocr_text.is_some() { 3 } else { 0 });
        if ocr_text.is_some() {
            btns.push(PanelBtn { label: "Search text on Google", rect: RECT { left: bx, top: y, right: bx + bw, bottom: y + bh }, id: 5, primary: true });
            y += bh + gap;
            btns.push(PanelBtn { label: "Translate text", rect: RECT { left: bx, top: y, right: bx + bw, bottom: y + bh }, id: 6, primary: false });
            y += bh + gap;
            btns.push(PanelBtn { label: "Copy text", rect: RECT { left: bx, top: y, right: bx + bw, bottom: y + bh }, id: 4, primary: false });
            y += bh + gap;
        }
        btns.push(PanelBtn { label: "Search Image (Google Lens)", rect: RECT { left: bx, top: y, right: bx + bw, bottom: y + bh }, id: 3, primary: ocr_text.is_none() });
        btns.push(PanelBtn { label: "✕", rect: RECT { left: panel_rect.right - 42, top: panel_rect.top + 12, right: panel_rect.right - 12, bottom: panel_rect.top + 38 }, id: 7, primary: false });

        let (title, body) = match &ocr_text {
            Some(t) => ("Text & Image Search".into(), t.clone()),
            None => ("Visual Search".into(), "Send this selected area to Google Lens, or ask a question below.".into()),
        };

        self.panel = Some(SidePanel {
            rect: panel_rect,
            title,
            body,
            qr_url: None,
            ocr_text,
            sel_bgra: px,
            sel_w: clipped.width,
            sel_h: clipped.height,
            btns,
        });
    }

    fn paint(&self, hdc: HDC) {
        let vw = self.vrect.width as i32;
        let vh = self.vrect.height as i32;
        let back = self.dib_back.0;
        unsafe {
            // Subtle dim only after a selection is active; full brightness before.
            let base_dc = if self.sel_rect.is_some() { self.dib_dim.0 } else { self.dib_full.0 };
            let _ = BitBlt(back, 0, 0, vw, vh, Some(base_dc), 0, 0, SRCCOPY);

            // Clean cutout of selected region (NO white box!)
            if let Some(r) = self.sel_rect {
                let lx = r.x - self.vrect.x;
                let ly = r.y - self.vrect.y;
                let lw = r.width as i32;
                let lh = r.height as i32;
                let _ = BitBlt(back, lx, ly, lw, lh, Some(self.dib_full.0), lx, ly, SRCCOPY);
                let pen = CreatePen(PS_SOLID, 2, COLORREF(0x00FFC24C));
                let op = SelectObject(back, HGDIOBJ(pen.0));
                let ob = SelectObject(back, GetStockObject(NULL_BRUSH));
                let _ = RoundRect(back, lx, ly, lx + lw, ly + lh, 12, 12);
                let _ = SelectObject(back, ob);
                let _ = SelectObject(back, op);
                let _ = DeleteObject(HGDIOBJ(pen.0));
            }

            // Smooth whole-page glow (500ms)
            if self.glow_enabled && self.glow_step < 24 {
                let phase = self.glow_step as f32 / 24.0;
                let base_color = if self.glow_step < 8 {
                    COLORREF(0x00FFC24C)
                } else if self.glow_step < 16 {
                    COLORREF(0x00F65C8B)
                } else {
                    COLORREF(0x005F5AFF)
                };
                let reach = ((1.0 - phase * 0.6) * 38.0).max(6.0) as i32;
                let ob = SelectObject(back, GetStockObject(NULL_BRUSH));
                for i in 0..5i32 {
                    let thick = (reach - i * (reach / 5)).max(2);
                    let inset = i * (reach / 10).max(2) + 1;
                    let pen = CreatePen(PS_SOLID, thick, base_color);
                    let op = SelectObject(back, HGDIOBJ(pen.0));
                    let _ = RoundRect(back, inset, inset, vw - inset, vh - inset, 28, 28);
                    let _ = SelectObject(back, op);
                    let _ = DeleteObject(HGDIOBJ(pen.0));
                }
                let _ = SelectObject(back, ob);
            }

            // Clean thin accent loop ONLY while actively dragging (disappears on release!)
            if self.dragging && self.loop_pts.len() >= 2 {
                let pen = CreatePen(PS_SOLID, 2, COLORREF(0x00FFC24C));
                let op = SelectObject(back, HGDIOBJ(pen.0));
                let _ = Polyline(back, &self.loop_pts);
                let _ = SelectObject(back, op);
                let _ = DeleteObject(HGDIOBJ(pen.0));
            }

            // Top bar: Full screen · Close
            Self::draw_rounded_card(back, &self.bar_rect, COLORREF(0x00242020), COLORREF(0x00454040), 16);
            let of = SelectObject(back, HGDIOBJ(self.font.0));
            let _ = SetBkMode(back, TRANSPARENT);
            for b in &self.bar_btns {
                Self::draw_btn(back, &b.rect, b.label, b.id == 1);
            }

            // Bottom "Ask about your screen" pill container
            Self::draw_rounded_card(back, &self.ask_bar_rect, COLORREF(0x00242020), COLORREF(0x00454040), 22);
            Self::draw_btn(back, &self.ask_send_rect, "Search", true);

            // Right-docked 380px Side Panel (Google Search style)
            if let Some(panel) = &self.panel {
                Self::draw_rounded_card(back, &panel.rect, COLORREF(0x00242020), COLORREF(0x00454040), 16);
                let _ = SelectObject(back, HGDIOBJ(self.title_font.0));
                let _ = SetTextColor(back, COLORREF(0x00FFC24C));
                let mut tr = RECT { left: panel.rect.left + 16, top: panel.rect.top + 14, right: panel.rect.right - 48, bottom: panel.rect.top + 42 };
                let mut tw = to_wide(&panel.title);
                let twl = tw.len() - 1;
                let _ = DrawTextW(back, &mut tw[..twl], &mut tr, DT_SINGLELINE | DT_LEFT | DT_VCENTER);

                // Divider
                let dp = CreatePen(PS_SOLID, 1, COLORREF(0x003A3636));
                let op = SelectObject(back, HGDIOBJ(dp.0));
                let _ = MoveToEx(back, panel.rect.left + 16, panel.rect.top + 48, None);
                let _ = LineTo(back, panel.rect.right - 16, panel.rect.top + 48);
                let _ = SelectObject(back, op);
                let _ = DeleteObject(HGDIOBJ(dp.0));

                // Body text (RTL if Arabic)
                let _ = SelectObject(back, HGDIOBJ(self.small_font.0));
                let _ = SetTextColor(back, COLORREF(0x00F7F5F5));
                let top_btn_y = panel.btns.iter().filter(|b| b.id != 7).map(|b| b.rect.top).min().unwrap_or(panel.rect.bottom - 60);
                let mut br = RECT { left: panel.rect.left + 16, top: panel.rect.top + 60, right: panel.rect.right - 16, bottom: top_btn_y - 16 };
                let preview: String = panel.body.chars().take(600).collect();
                let mut bw = to_wide(&preview);
                let bwl = bw.len() - 1;
                let flags = if has_arabic(&preview) {
                    DT_WORDBREAK | DT_RTLREADING | DT_RIGHT
                } else {
                    DT_WORDBREAK | DT_LEFT
                };
                let _ = DrawTextW(back, &mut bw[..bwl], &mut br, flags);

                let _ = SelectObject(back, HGDIOBJ(self.font.0));
                for pb in &panel.btns {
                    Self::draw_btn(back, &pb.rect, pb.label, pb.primary);
                }
            }
            let _ = SelectObject(back, of);

            let _ = BitBlt(hdc, 0, 0, vw, vh, Some(back), 0, 0, SRCCOPY);
        }
    }

    unsafe fn draw_rounded_card(dc: HDC, r: &RECT, fill: COLORREF, border: COLORREF, rad: i32) {
        let br = CreateSolidBrush(fill);
        let pn = CreatePen(PS_SOLID, 1, border);
        let ob = SelectObject(dc, HGDIOBJ(br.0));
        let op = SelectObject(dc, HGDIOBJ(pn.0));
        let _ = RoundRect(dc, r.left, r.top, r.right, r.bottom, rad, rad);
        let _ = SelectObject(dc, op);
        let _ = SelectObject(dc, ob);
        let _ = DeleteObject(HGDIOBJ(pn.0));
        let _ = DeleteObject(HGDIOBJ(br.0));
    }

    unsafe fn draw_btn(dc: HDC, r: &RECT, label: &str, primary: bool) {
        let br = CreateSolidBrush(if primary { COLORREF(0x00FFC24C) } else { COLORREF(0x00322D2D) });
        let ob = SelectObject(dc, HGDIOBJ(br.0));
        let op = SelectObject(dc, GetStockObject(NULL_PEN));
        let _ = RoundRect(dc, r.left, r.top, r.right, r.bottom, 10, 10);
        let _ = SelectObject(dc, op);
        let _ = SelectObject(dc, ob);
        let _ = DeleteObject(HGDIOBJ(br.0));
        let _ = SetTextColor(dc, if primary { COLORREF(0x002B1A00) } else { COLORREF(0x00F7F5F5) });
        let mut tr = *r;
        let mut wt = to_wide(label);
        let wl = wt.len() - 1;
        let _ = DrawTextW(dc, &mut wt[..wl], &mut tr, DT_SINGLELINE | DT_VCENTER | DT_CENTER);
    }

    fn submit_ask_query(&self) {
        let q = get_edit_text(self.ask_edit);
        if !q.is_empty() {
            open_in_browser(&format!("https://www.google.com/search?q={}", url_encode(&q)));
            unsafe {
                let _ = PostMessageW(Some(self.notify_hwnd), WM_APP_SEARCH_DONE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

pub struct SearchOverlay {
    pub hwnd: HWND,
    state: *mut SearchState,
}

impl SearchOverlay {
    pub fn show(notify_hwnd: HWND, vrect: Rect, frozen_bgra: Vec<u8>) -> Result<Self> {
        let w = vrect.width as i32;
        let h = vrect.height as i32;

        // Precompute subtle 25% dimmed background used only once a region is selected
        let mut dimmed = frozen_bgra.clone();
        for px in dimmed.chunks_exact_mut(4) {
            px[0] = ((px[0] as u16 * 190) >> 8) as u8;
            px[1] = ((px[1] as u16 * 190) >> 8) as u8;
            px[2] = ((px[2] as u16 * 190) >> 8) as u8;
        }

        let screen = unsafe { GetDC(None) };
        let dib_full = make_dib(screen, w, h, Some(&frozen_bgra))?;
        let dib_dim = make_dib(screen, w, h, Some(&dimmed))?;
        let dib_back = make_dib(screen, w, h, None)?;
        unsafe { let _ = ReleaseDC(None, screen); }

        let hinst = unsafe { GetModuleHandleW(None)? };
        let class = w!("FastShotSearchOverlay");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(search_proc),
            hInstance: hinst.into(),
            hCursor: unsafe { LoadCursorW(None, IDC_CROSS).unwrap_or_default() },
            lpszClassName: class,
            ..Default::default()
        };
        unsafe { let _ = RegisterClassExW(&wc); }

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                class,
                w!("FastShot Search"),
                WS_POPUP,
                vrect.x, vrect.y, w, h,
                None, None, Some(hinst.into()), None,
            )
            .context("CreateWindowExW search overlay failed")?
        };

        let bar_w = 216;
        let bar_h = 46;
        let bar_x = (w - bar_w) / 2;
        let bar_y = 14;
        let bar_rect = RECT { left: bar_x, top: bar_y, right: bar_x + bar_w, bottom: bar_y + bar_h };
        let bar_btns = vec![
            BarBtn { label: "Full screen", rect: RECT { left: bar_x + 8, top: bar_y + 6, right: bar_x + 120, bottom: bar_y + bar_h - 6 }, id: 1 },
            BarBtn { label: "Close", rect: RECT { left: bar_x + 128, top: bar_y + 6, right: bar_x + 208, bottom: bar_y + bar_h - 6 }, id: 2 },
        ];

        let ask_w = 500i32.min(w - 40);
        let ask_h = 44i32;
        let ask_x = (w - ask_w) / 2;
        let ask_y = h - ask_h - 20;
        let ask_bar_rect = RECT { left: ask_x, top: ask_y, right: ask_x + ask_w, bottom: ask_y + ask_h };
        let ask_send_rect = RECT { left: ask_bar_rect.right - 84, top: ask_y + 6, right: ask_bar_rect.right - 8, bottom: ask_y + ask_h - 6 };

        let font = unsafe { CreateFontW(-13, 0, 0, 0, FW_SEMIBOLD.0 as i32, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, DEFAULT_PITCH.0 as u32, w!("Segoe UI")) };
        let title_font = unsafe { CreateFontW(-16, 0, 0, 0, FW_BOLD.0 as i32, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, DEFAULT_PITCH.0 as u32, w!("Segoe UI")) };
        let small_font = unsafe { CreateFontW(-13, 0, 0, 0, FW_NORMAL.0 as i32, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, DEFAULT_PITCH.0 as u32, w!("Segoe UI")) };
        let edit_bg = unsafe { CreateSolidBrush(COLORREF(0x00242020)) };

        // Real dark EDIT box inside the bottom Ask bar
        let ask_edit = unsafe {
            let eh = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("EDIT"),
                w!(""),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(0x0080 /* ES_AUTOHSCROLL */),
                ask_bar_rect.left + 16,
                ask_y + 11,
                ask_w - 110,
                22,
                Some(hwnd),
                Some(HMENU(ID_ASK_EDIT as *mut _)),
                Some(hinst.into()),
                None,
            ).unwrap_or_default();
            let _ = SendMessageW(eh, WM_SETFONT, Some(WPARAM(small_font.0 as usize)), Some(LPARAM(1)));
            // Cue banner placeholder
            let cue = to_wide("Ask Google about your screen...");
            let _ = SendMessageW(eh, 0x1501 /* EM_SETCUEBANNER */, Some(WPARAM(1)), Some(LPARAM(cue.as_ptr() as isize)));
            eh
        };

        let glow_enabled = anim_enabled();
        let state = Box::into_raw(Box::new(SearchState {
            hwnd, notify_hwnd, ask_edit, vrect, frozen_bgra, dib_full, dib_dim, dib_back,
            dragging: false, sel_rect: None, loop_pts: Vec::new(),
            glow_step: 0, glow_enabled, bar_rect, bar_btns, ask_bar_rect, ask_send_rect,
            font, title_font, small_font, edit_bg, panel: None,
        }));

        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
            if glow_enabled {
                let _ = SetTimer(Some(hwnd), TIMER_GLOW, 22, None);
            }
        }
        Ok(Self { hwnd, state })
    }
}

impl Drop for SearchOverlay {
    fn drop(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_GLOW);
            let _ = DestroyWindow(self.hwnd);
            if !self.state.is_null() {
                let st = Box::from_raw(self.state);
                drop_dib(st.dib_full);
                drop_dib(st.dib_dim);
                drop_dib(st.dib_back);
                let _ = DeleteObject(HGDIOBJ(st.font.0));
                let _ = DeleteObject(HGDIOBJ(st.title_font.0));
                let _ = DeleteObject(HGDIOBJ(st.small_font.0));
                let _ = DeleteObject(HGDIOBJ(st.edit_bg.0));
                self.state = std::ptr::null_mut();
            }
        }
    }
}

fn pt_in(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x <= r.right && y >= r.top && y <= r.bottom
}

unsafe extern "system" fn search_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SearchState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let st = &mut *ptr;
    match msg {
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as *mut _);
            let _ = SetTextColor(hdc, COLORREF(0x00F7F5F5));
            let _ = SetBkColor(hdc, COLORREF(0x00242020));
            LRESULT(st.edit_bg.0 as isize)
        }
        WM_TIMER if wparam.0 == TIMER_GLOW => {
            st.glow_step += 1;
            if st.glow_step >= 24 {
                let _ = KillTimer(Some(hwnd), TIMER_GLOW);
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            st.paint(hdc);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;

            // Bottom Ask Search button
            if pt_in(&st.ask_send_rect, x, y) {
                st.submit_ask_query();
                return LRESULT(0);
            }
            if pt_in(&st.ask_bar_rect, x, y) {
                return LRESULT(0);
            }

            // Right-docked Side Panel buttons
            if let Some(panel) = &st.panel {
                if let Some(pb) = panel.btns.iter().find(|b| pt_in(&b.rect, x, y)) {
                    match pb.id {
                        1 => {
                            if let Some(url) = &panel.qr_url {
                                if is_safe_http_url(url) { open_in_browser(url); }
                            }
                            let _ = PostMessageW(Some(st.notify_hwnd), WM_APP_SEARCH_DONE, WPARAM(0), LPARAM(0));
                        }
                        2 => {
                            if let Some(qr) = &panel.qr_url { copy_text_to_clipboard(qr); }
                            let _ = PostMessageW(Some(st.notify_hwnd), WM_APP_SEARCH_DONE, WPARAM(0), LPARAM(0));
                        }
                        3 => {
                            submit_image_to_lens(panel.sel_bgra.clone(), panel.sel_w, panel.sel_h);
                            let _ = PostMessageW(Some(st.notify_hwnd), WM_APP_SEARCH_DONE, WPARAM(0), LPARAM(0));
                        }
                        4 => {
                            if let Some(txt) = &panel.ocr_text { copy_text_to_clipboard(txt); }
                            let _ = PostMessageW(Some(st.notify_hwnd), WM_APP_SEARCH_DONE, WPARAM(0), LPARAM(0));
                        }
                        5 => {
                            if let Some(txt) = &panel.ocr_text {
                                open_in_browser(&format!("https://www.google.com/search?q={}", url_encode(txt)));
                            }
                            let _ = PostMessageW(Some(st.notify_hwnd), WM_APP_SEARCH_DONE, WPARAM(0), LPARAM(0));
                        }
                        6 => {
                            if let Some(txt) = &panel.ocr_text {
                                let tl = if has_arabic(txt) { "en" } else { "ar" };
                                open_in_browser(&format!("https://translate.google.com/?sl=auto&tl={tl}&text={}", url_encode(txt)));
                            }
                            let _ = PostMessageW(Some(st.notify_hwnd), WM_APP_SEARCH_DONE, WPARAM(0), LPARAM(0));
                        }
                        7 => {
                            st.panel = None;
                            st.sel_rect = None;
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                        _ => {}
                    }
                    return LRESULT(0);
                }
                if pt_in(&panel.rect, x, y) {
                    return LRESULT(0);
                }
            }

            // Top bar
            if let Some(bb) = st.bar_btns.iter().find(|b| pt_in(&b.rect, x, y)) {
                match bb.id {
                    1 => {
                        st.open_side_panel(st.vrect);
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    2 => {
                        let _ = PostMessageW(Some(st.notify_hwnd), WM_APP_SEARCH_DONE, WPARAM(0), LPARAM(0));
                    }
                    _ => {}
                }
                return LRESULT(0);
            }

            // Start clean freeform selection
            st.panel = None;
            st.sel_rect = None;
            st.dragging = true;
            st.loop_pts.clear();
            st.loop_pts.push(POINT { x, y });
            let _ = SetCapture(hwnd);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if st.dragging {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                st.loop_pts.push(POINT { x, y });
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if st.dragging {
                let sel = st.loop_bbox();
                st.dragging = false;
                let _ = ReleaseCapture();
                if let Some(r) = sel {
                    st.open_side_panel(r);
                } else {
                    st.loop_pts.clear();
                }
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            if vk == VK_RETURN.0 {
                st.submit_ask_query();
            } else if vk == VK_ESCAPE.0 {
                if st.dragging {
                    st.dragging = false;
                    let _ = ReleaseCapture();
                }
                let _ = PostMessageW(Some(st.notify_hwnd), WM_APP_SEARCH_DONE, WPARAM(0), LPARAM(0));
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            if st.dragging {
                st.dragging = false;
                let _ = ReleaseCapture();
            }
            let _ = PostMessageW(Some(st.notify_hwnd), WM_APP_SEARCH_DONE, WPARAM(0), LPARAM(0));
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
