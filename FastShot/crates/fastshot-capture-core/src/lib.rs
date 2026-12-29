//! Shared Windows desktop capture and physical-pixel geometry.
//! Pure `windows` crate implementation — no `windows-capture` dependency.
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

mod dxgi_capture;
mod gdi_capture;
pub mod logger;
mod window_capture;

pub use dxgi_capture::{feature_level_name, probe_adapters, AdapterInfo, DxgiCapture, DxgiFrameStatus};
pub use gdi_capture::{bgra_to_rgba_in_place, draw_cursor_onto_dc, GdiSurface};
pub use window_capture::{capture_window, enumerate_windows, window_at_point, window_bounds};

#[derive(Clone, Debug, Serialize)]
pub struct CaptureCapabilities {
    pub displays: Vec<Display>,
    pub adapters: Vec<AdapterInfo>,
    pub windows_build: u32,
    pub borderless_wgc_likely: bool,
    pub preferred_backend: String,
}

pub fn windows_build_number() -> u32 {
    unsafe {
        type RtlGetVersionFn = unsafe extern "system" fn(*mut OSVERSIONINFOW) -> i32;
        #[repr(C)]
        struct OSVERSIONINFOW {
            dw_os_version_info_size: u32,
            dw_major_version: u32,
            dw_minor_version: u32,
            dw_build_number: u32,
            dw_platform_id: u32,
            sz_csd_version: [u16; 128],
        }
        let ntdll = windows::Win32::System::LibraryLoader::GetModuleHandleW(windows::core::w!("ntdll.dll"));
        if let Ok(h) = ntdll {
            if let Some(proc) = windows::Win32::System::LibraryLoader::GetProcAddress(h, windows::core::s!("RtlGetVersion")) {
                let f: RtlGetVersionFn = std::mem::transmute(proc);
                let mut info = std::mem::zeroed::<OSVERSIONINFOW>();
                info.dw_os_version_info_size = std::mem::size_of::<OSVERSIONINFOW>() as u32;
                if f(&mut info) == 0 {
                    return info.dw_build_number;
                }
            }
        }
    }
    0
}

pub fn probe_capabilities() -> CaptureCapabilities {
    let displays = list_displays().unwrap_or_default();
    let adapters = probe_adapters();
    let windows_build = windows_build_number();
    let borderless_wgc_likely = windows_build >= 20348;
    let preferred_backend = if let Some(d) = displays.first() {
        match DxgiCapture::open_for_rect(d.rect) {
            Ok(dxgi) => format!(
                "DXGI Duplication (adapter='{}', FL={})",
                dxgi.adapter_name,
                feature_level_name(dxgi.feature_level)
            ),
            Err(e) => format!("GDI (DXGI failed: {e})"),
        }
    } else {
        "GDI (no display found)".into()
    };
    CaptureCapabilities {
        displays,
        adapters,
        windows_build,
        borderless_wgc_likely,
        preferred_backend,
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub fn intersection(self, other: Self) -> Option<Self> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let r = (i64::from(self.x) + i64::from(self.width))
            .min(i64::from(other.x) + i64::from(other.width));
        let b = (i64::from(self.y) + i64::from(self.height))
            .min(i64::from(other.y) + i64::from(other.height));
        (r > i64::from(x) && b > i64::from(y)).then(|| Self {
            x,
            y,
            width: (r - i64::from(x)) as u32,
            height: (b - i64::from(y)) as u32,
        })
    }

    pub fn contains_point(self, x: i32, y: i32) -> bool {
        x >= self.x
            && y >= self.y
            && x < self.x + self.width as i32
            && y < self.y + self.height as i32
    }

    pub fn round_down_even(self) -> Self {
        Self {
            x: self.x,
            y: self.y,
            width: self.width & !1,
            height: self.height & !1,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Display {
    pub id: usize,
    pub name: String,
    pub rect: Rect,
}

#[derive(Debug, Serialize)]
pub struct WindowInfo {
    pub id: String,
    pub title: String,
    pub rect: Rect,
}

#[derive(Clone)]
pub struct Frame {
    pub rect: Rect,
    pub rgba: Arc<[u8]>,
    pub frame_id: u64,
    pub content_changed_at: u64,
    pub confirmed_current_at: u64,
}

/// Platform abstraction for desktop capture backends (enables future Linux backend).
pub trait CaptureBackend {
    fn backend_name(&self) -> &'static str;
    fn capture_bgra(&mut self, timeout_ms: u32, draw_cursor: bool, dst: &mut Vec<u8>) -> Result<bool>;
}

pub fn enable_dpi_awareness() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

pub fn virtual_screen_rect() -> Rect {
    unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as u32;
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as u32;
        Rect { x, y, width: w, height: h }
    }
}

pub fn list_displays() -> Result<Vec<Display>> {
    struct State {
        displays: Vec<Display>,
    }
    unsafe extern "system" fn callback(
        hmon: HMONITOR,
        _hdc: HDC,
        _lprect: *mut RECT,
        lparam: LPARAM,
    ) -> windows::core::BOOL {
        let state = &mut *(lparam.0 as *mut State);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmon, (&mut info as *mut MONITORINFOEXW).cast()).as_bool() {
            let r = info.monitorInfo.rcMonitor;
            let name_len = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let name = String::from_utf16_lossy(&info.szDevice[..name_len]);
            let id = state.displays.len();
            state.displays.push(Display {
                id,
                name,
                rect: Rect {
                    x: r.left,
                    y: r.top,
                    width: (r.right - r.left).max(0) as u32,
                    height: (r.bottom - r.top).max(0) as u32,
                },
            });
        }
        true.into()
    }
    let mut state = State {
        displays: Vec::new(),
    };
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(callback),
            LPARAM((&mut state as *mut State).cast::<()>() as isize),
        );
    }
    if state.displays.is_empty() {
        bail!("No monitors found");
    }
    Ok(state.displays)
}

pub fn list_windows() -> Result<Vec<WindowInfo>> {
    Ok(window_capture::enumerate_windows(false))
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn sample_non_black(bgra_or_rgba: &[u8]) -> (usize, usize) {
    let px_count = bgra_or_rgba.len() / 4;
    if px_count == 0 {
        return (0, 0);
    }
    let step = (px_count / 4096).max(1);
    let mut sampled = 0usize;
    let mut non_black = 0usize;
    let mut i = 0usize;
    while i < px_count {
        let off = i * 4;
        if bgra_or_rgba[off] != 0 || bgra_or_rgba[off + 1] != 0 || bgra_or_rgba[off + 2] != 0 {
            non_black += 1;
        }
        sampled += 1;
        i += step;
    }
    (non_black, sampled)
}

/// One-shot fast GDI BGRA capture of any desktop rectangle (supports negative origins).
pub fn capture_region_bgra(rect: Rect, draw_cursor: bool) -> Result<Vec<u8>> {
    let mut surface = GdiSurface::default();
    Ok(surface.capture_bgra(rect, draw_cursor)?.to_vec())
}

/// One-shot fast GDI RGBA capture of any desktop rectangle.
pub fn capture_region_rgba(rect: Rect, draw_cursor: bool) -> Result<Vec<u8>> {
    let mut surface = GdiSurface::default();
    surface.capture_rgba(rect, draw_cursor)
}

/// A visible, capture-excluded indicator owned by the live capture thread.
pub struct LiveIndicator(windows::Win32::Foundation::HWND);
impl LiveIndicator {
    pub fn show(display: &Display) -> Result<Self> {
        use windows::{core::w, Win32::UI::WindowsAndMessaging::*};
        let r = display.rect;
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("FastShot live capture"),
                WS_POPUP | WS_BORDER | WINDOW_STYLE(1),
                r.x + (r.width as i32 - 190).max(0),
                r.y,
                190,
                28,
                None,
                None,
                None,
                None,
            )?;
            if let Err(e) = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) {
                let _ = DestroyWindow(hwnd);
                return Err(e.into());
            }
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            Ok(Self(hwnd))
        }
    }
    pub fn pump() {
        use windows::Win32::UI::WindowsAndMessaging::*;
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}
impl Drop for LiveIndicator {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(self.0);
        }
    }
}

pub struct Capture {
    pub display: Display,
    dxgi: Option<DxgiCapture>,
    gdi: GdiSurface,
    gdi_fallback: bool,
    dxgi_verified: bool,
    next_id: u64,
    latest: Option<Frame>,
    bgra_scratch: Vec<u8>,
}

impl Capture {
    pub fn open(id: usize) -> Result<Self> {
        Self::open_with_options(id, false)
    }

    pub fn open_with_options(id: usize, force_gdi: bool) -> Result<Self> {
        if force_gdi {
            return Self::open_gdi_only(id);
        }
        let displays = list_displays()?;
        let display = displays
            .into_iter()
            .find(|d| d.id == id)
            .context("Monitor id not found")?;

        let dxgi = match DxgiCapture::open_for_rect(display.rect) {
            Ok(d) => Some(d),
            Err(e) => {
                logger::log_error(&format!(
                    "DXGI unavailable on display {}, falling back to GDI: {e:#}",
                    display.id
                ));
                None
            }
        };
        let gdi_fallback = dxgi.is_none();
        Ok(Self {
            display,
            dxgi,
            gdi: GdiSurface::default(),
            gdi_fallback,
            dxgi_verified: false,
            next_id: 1,
            latest: None,
            bgra_scratch: Vec::new(),
        })
    }

    pub fn open_gdi_only(id: usize) -> Result<Self> {
        let displays = list_displays()?;
        let display = displays
            .into_iter()
            .find(|d| d.id == id)
            .context("Monitor id not found")?;
        Ok(Self {
            display,
            dxgi: None,
            gdi: GdiSurface::default(),
            gdi_fallback: true,
            dxgi_verified: false,
            next_id: 1,
            latest: None,
            bgra_scratch: Vec::new(),
        })
    }

    /// Capture raw BGRA bytes into `dst`. Returns `Ok(true)` if a new frame was written.
    pub fn capture_bgra_into(&mut self, timeout_ms: u32, draw_cursor: bool, dst: &mut Vec<u8>) -> Result<bool> {
        if !self.gdi_fallback {
            if self.dxgi.is_none() {
                match DxgiCapture::open_for_rect(self.display.rect) {
                    Ok(d) => self.dxgi = Some(d),
                    Err(e) => {
                        logger::log_error(&format!("DXGI recreate failed, switching to GDI: {e:#}"));
                        self.gdi_fallback = true;
                    }
                }
            }
            if let Some(dxgi) = self.dxgi.as_mut() {
                match dxgi.acquire_bgra(timeout_ms, dst) {
                    Ok(DxgiFrameStatus::NewFrame) => {
                        if !self.dxgi_verified {
                            let (nb, _) = sample_non_black(dst);
                            if nb == 0 {
                                logger::log_error("DXGI returned all-black first frame, falling back to GDI");
                                self.dxgi = None;
                                self.gdi_fallback = true;
                            } else {
                                self.dxgi_verified = true;
                                if draw_cursor {
                                    // DXGI desktop frame usually includes cursor; keep fast path.
                                }
                                return Ok(true);
                            }
                        } else {
                            return Ok(true);
                        }
                    }
                    Ok(DxgiFrameStatus::Timeout | DxgiFrameStatus::PointerOnly) => {
                        return Ok(false);
                    }
                    Ok(DxgiFrameStatus::AccessLost) => {
                        self.dxgi = None;
                        self.dxgi_verified = false;
                        // Try immediate recreation once, else let GDI serve this frame.
                        if let Ok(new_dxgi) = DxgiCapture::open_for_rect(self.display.rect) {
                            self.dxgi = Some(new_dxgi);
                        }
                        return Ok(false);
                    }
                    Err(e) => {
                        logger::log_error(&format!("DXGI acquire error, switching to GDI: {e:#}"));
                        self.dxgi = None;
                        self.gdi_fallback = true;
                    }
                }
            }
        }
        let bgra = self.gdi.capture_bgra(self.display.rect, draw_cursor)?;
        dst.resize(bgra.len(), 0);
        dst.copy_from_slice(bgra);
        Ok(true)
    }

    /// Wait for a desktop update. A timeout confirms the cached frame is current.
    pub fn update(&mut self, timeout_ms: u32) -> Result<Option<&Frame>> {
        if self.gdi_fallback {
            if timeout_ms != 0 {
                std::thread::sleep(std::time::Duration::from_millis(u64::from(timeout_ms)));
            }
            let bgra = self.gdi.capture_bgra(self.display.rect, false)?;
            let mut rgba = bgra.to_vec();
            bgra_to_rgba_in_place(&mut rgba);
            let now = now_ms();
            match self.latest.as_mut() {
                Some(frame)
                    if frame.rgba.as_ref() == rgba.as_slice()
                        && frame.rect == self.display.rect =>
                {
                    frame.confirmed_current_at = now;
                }
                _ => {
                    self.latest = Some(Frame {
                        rect: self.display.rect,
                        rgba: rgba.into(),
                        frame_id: self.next_id,
                        content_changed_at: now,
                        confirmed_current_at: now,
                    });
                    self.next_id += 1;
                }
            }
            return Ok(self.latest.as_ref());
        }

        let mut scratch = std::mem::take(&mut self.bgra_scratch);
        let got_new = self.capture_bgra_into(timeout_ms, false, &mut scratch)?;
        if got_new {
            let mut rgba = scratch.clone();
            bgra_to_rgba_in_place(&mut rgba);
            let now = now_ms();
            self.latest = Some(Frame {
                rect: self.display.rect,
                rgba: rgba.into(),
                frame_id: self.next_id,
                content_changed_at: now,
                confirmed_current_at: now,
            });
            self.next_id += 1;
        } else if let Some(frame) = self.latest.as_mut() {
            frame.confirmed_current_at = now_ms();
        }
        self.bgra_scratch = scratch;
        Ok(self.latest.as_ref())
    }

    pub fn backend_name(&self) -> &'static str {
        if self.gdi_fallback {
            "GDI"
        } else {
            "DXGI (D3D11 10_1+)"
        }
    }

    pub fn fresh(&mut self) -> Result<Frame> {
        if let Some(frame) = self.update(0)? {
            return Ok(frame.clone());
        }
        for _ in 0..10 {
            if let Some(frame) = self.update(200)? {
                return Ok(frame.clone());
            }
        }
        // If DXGI produced only timeouts/pointer-only updates on an idle desktop,
        // grab a real frame immediately via GDI so callers never get blocked or empty.
        logger::log_info("DXGI returned no initial frame after retries, grabbing initial frame via GDI");
        let bgra = self.gdi.capture_bgra(self.display.rect, false)?;
        let mut rgba = bgra.to_vec();
        bgra_to_rgba_in_place(&mut rgba);
        let now = now_ms();
        let frame = Frame {
            rect: self.display.rect,
            rgba: rgba.into(),
            frame_id: self.next_id,
            content_changed_at: now,
            confirmed_current_at: now,
        };
        self.next_id += 1;
        self.latest = Some(frame.clone());
        Ok(frame)
    }
}

impl CaptureBackend for Capture {
    fn backend_name(&self) -> &'static str {
        self.backend_name()
    }
    fn capture_bgra(&mut self, timeout_ms: u32, draw_cursor: bool, dst: &mut Vec<u8>) -> Result<bool> {
        self.capture_bgra_into(timeout_ms, draw_cursor, dst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn intersect_negative_origin() {
        assert_eq!(
            Rect {
                x: -100,
                y: 0,
                width: 100,
                height: 80
            }
            .intersection(Rect {
                x: -20,
                y: 10,
                width: 40,
                height: 20
            }),
            Some(Rect {
                x: -20,
                y: 10,
                width: 20,
                height: 20
            })
        );
    }

    #[test]
    fn round_down_even_works() {
        assert_eq!(
            Rect { x: 0, y: 0, width: 1365, height: 767 }.round_down_even(),
            Rect { x: 0, y: 0, width: 1364, height: 766 }
        );
    }
}
