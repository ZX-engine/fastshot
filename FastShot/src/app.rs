//! Silent tray application: single instance, global hotkeys, instant freeze-first toolbar & overlay.
//! Zero timers or polling when idle (~0% CPU).
use crate::clipboard::{copy_bgra_to_clipboard, save_png_async};
use crate::d2d::to_wide;
use crate::editor::open_editor;
use crate::overlay::{CapturedRegion, Overlay, WM_APP_OVERLAY_CANCEL, WM_APP_OVERLAY_DONE};
use crate::rec_overlay::{RecBorder, RecPicker, WM_APP_RECPICK_CANCEL, WM_APP_RECPICK_DONE};
use crate::rec_pill::{RecPill, WM_APP_REC_PAUSE, WM_APP_REC_STOP};
use crate::search::{SearchOverlay, WM_APP_SEARCH_DONE};
use crate::settings::{CaptureMode, Settings, SourceType};
use crate::toast::{Toast, ToastAction, WM_APP_TOAST_ACTION};
use crate::toolbar::{decode_action, Toolbar, ToolbarAction, WM_APP_TOOLBAR_ACTION};
use anyhow::{bail, Context, Result};
use fastshot_capture_core::{
    capture_region_bgra, list_displays, logger, virtual_screen_rect, Rect,
};
use fastshot_recorder::mf_recorder::{AudioMode, MfRecorder, MfRecordingOptions};
use std::path::PathBuf;
use windows::core::w;
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_NOREPEAT,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_APP_TRAY: u32 = WM_APP + 100;
const WM_APP_SAVE_DONE: u32 = WM_APP + 105;
const WM_APP_TRIGGER_CAPTURE: u32 = WM_APP + 106;

const HK_SCREENSHOT: i32 = 1;
const HK_SCREENSHOT_4: i32 = 2;
const HK_RECORD: i32 = 3;
const HK_SEARCH: i32 = 4;

const MENU_SCREENSHOT: usize = 1001;
const MENU_RECORD: usize = 1002;
const MENU_SEARCH: usize = 1006;
const MENU_OPEN_FOLDER: usize = 1003;
const MENU_TOGGLE_DIRECT_EDIT: usize = 1004;
const MENU_EXIT: usize = 1005;
const MENU_MORE_FREEFORM: usize = 1101;
const MENU_MORE_ALL: usize = 1102;
const MENU_FPS_15: usize = 1110;
const MENU_FPS_24: usize = 1111;
const MENU_FPS_30: usize = 1112;

struct AppState {
    hwnd: HWND,
    settings: Settings,
    force_gdi: bool,
    force_sw_encoder: bool,
    toolbar: Option<Toolbar>,
    overlay: Option<Overlay>,
    toast: Option<Toast>,
    rec_picker: Option<RecPicker>,
    rec_border: Option<RecBorder>,
    rec_pill: Option<RecPill>,
    search_overlay: Option<SearchOverlay>,
    recorder: Option<MfRecorder>,
    last_recording_path: Option<PathBuf>,
    last_capture: Option<CapturedRegion>,
    last_saved_path: Option<PathBuf>,
    last_save_error: Option<String>,
    capture_mode: CaptureMode,
    source_type: SourceType,
    speaker_on: bool,
    mic_on: bool,
    _mutex: HANDLE,
}

impl AppState {
    fn cancel_session(&mut self) {
        self.search_overlay = None;
        self.rec_picker = None;
        self.overlay = None;
        self.toolbar = None;
    }

    fn open_search_session(&mut self) {
        if self.search_overlay.is_some() {
            self.search_overlay = None;
            return;
        }
        self.cancel_session();
        self.toast = None;
        let t0 = std::time::Instant::now();
        let vrect = virtual_screen_rect();
        let frozen = match capture_region_bgra(vrect, false) {
            Ok(px) => px,
            Err(e) => {
                logger::log_error(&format!("Search freeze capture failed: {e:#}"));
                return;
            }
        };
        match SearchOverlay::show(self.hwnd, vrect, frozen) {
            Ok(so) => {
                self.search_overlay = Some(so);
                logger::log_info(&format!(
                    "Search mode opened in {:.1} ms ({}x{})",
                    t0.elapsed().as_secs_f64() * 1000.0,
                    vrect.width,
                    vrect.height
                ));
            }
            Err(e) => {
                logger::log_error(&format!("SearchOverlay failed: {e:#}"));
            }
        }
    }

    fn monitor_under_cursor(&self) -> Rect {
        let displays = list_displays().unwrap_or_default();
        let mut cur = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut cur);
        }
        displays
            .iter()
            .find(|d| d.rect.contains_point(cur.x, cur.y))
            .or_else(|| displays.first())
            .map(|d| d.rect)
            .unwrap_or_else(virtual_screen_rect)
    }

    fn start_capture_session(&mut self, mode: CaptureMode) {
        // If actively recording and Ctrl+Alt+R is pressed, stop recording.
        if self.recorder.is_some() {
            if mode == CaptureMode::Record {
                self.stop_recording();
            }
            return;
        }
        // If already open, switch mode in place (Screenshot = frozen, Record = live).
        if self.toolbar.is_some() {
            if self.capture_mode == mode {
                self.cancel_session();
            } else {
                self.switch_mode(mode);
            }
            return;
        }
        self.toast = None;
        self.capture_mode = mode;
        self.source_type = if mode == CaptureMode::Screenshot {
            SourceType::Rectangle
        } else {
            SourceType::Screen
        };

        let t0 = std::time::Instant::now();
        let vrect = virtual_screen_rect();
        let displays = list_displays().unwrap_or_default();
        let mon_rect = self.monitor_under_cursor();

        // Screenshot freezes the frame first; Record stays live (no frozen overlay).
        let overlay = if mode == CaptureMode::Screenshot {
            let frozen = match capture_region_bgra(vrect, false) {
                Ok(px) => px,
                Err(e) => {
                    logger::log_error(&format!("Freeze capture failed: {e:#}"));
                    return;
                }
            };
            match Overlay::show(
                self.hwnd,
                vrect,
                displays,
                frozen,
                self.source_type,
                Vec::new(),
            ) {
                Ok(o) => Some(o),
                Err(e) => {
                    logger::log_error(&format!("Overlay creation failed: {e:#}"));
                    return;
                }
            }
        } else {
            None
        };

        let toolbar = match Toolbar::show(
            self.hwnd,
            mon_rect,
            self.capture_mode,
            self.source_type,
            true,
            self.speaker_on,
            self.mic_on,
        ) {
            Ok(t) => t,
            Err(e) => {
                logger::log_error(&format!("Toolbar creation failed: {e:#}"));
                return;
            }
        };
        unsafe {
            let _ = SetWindowPos(
                toolbar.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
        self.overlay = overlay;
        self.toolbar = Some(toolbar);
        logger::log_info(&format!(
            "Session opened ({:?}) in {:.1} ms ({}x{})",
            mode,
            t0.elapsed().as_secs_f64() * 1000.0,
            vrect.width,
            vrect.height
        ));
    }

    fn switch_mode(&mut self, mode: CaptureMode) {
        self.capture_mode = mode;
        self.settings.last_mode = mode;
        if mode == CaptureMode::Record {
            // Drop frozen overlay immediately so screen is live.
            self.overlay = None;
            self.source_type = SourceType::Screen;
        } else {
            self.source_type = SourceType::Rectangle;
            let vrect = virtual_screen_rect();
            let displays = list_displays().unwrap_or_default();
            if let Ok(frozen) = capture_region_bgra(vrect, false) {
                if let Ok(o) = Overlay::show(
                    self.hwnd,
                    vrect,
                    displays,
                    frozen,
                    self.source_type,
                    Vec::new(),
                ) {
                    self.overlay = Some(o);
                }
            }
        }
        if let Some(tb) = self.toolbar.as_mut() {
            tb.set_mode(mode);
            tb.set_source(self.source_type);
            unsafe {
                let _ = SetWindowPos(
                    tb.hwnd,
                    Some(HWND_TOPMOST),
                    0, 0, 0, 0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
    }

    fn start_recording(&mut self) {
        if matches!(self.source_type, SourceType::Rectangle | SourceType::Window) {
            let vrect = virtual_screen_rect();
            let src = self.source_type;
            self.cancel_session();
            match RecPicker::show(self.hwnd, vrect, src, Vec::new()) {
                Ok(picker) => self.rec_picker = Some(picker),
                Err(e) => {
                    logger::log_error(&format!("RecPicker failed: {e:#}"));
                    show_msg_box(self.hwnd, "FastShot", &format!("Failed to open region picker:\n{e:#}"));
                }
            }
            return;
        }
        self.start_recording_rect(None);
    }

    fn start_recording_rect(&mut self, region: Option<Rect>) {
        let mon_rect = self.monitor_under_cursor();
        let displays = list_displays().unwrap_or_default();
        let display_id = displays
            .iter()
            .find(|d| {
                if let Some(r) = region {
                    d.rect.intersection(r).is_some()
                } else {
                    d.rect == mon_rect
                }
            })
            .map(|d| d.id)
            .unwrap_or(0);
        let audio_mode = match (self.speaker_on, self.mic_on) {
            (true, true) => AudioMode::Both,
            (true, false) => AudioMode::System,
            (false, true) => AudioMode::Mic,
            (false, false) => AudioMode::None,
        };
        self.cancel_session();
        let out_path = self.settings.next_output_path("mp4");
        let fps = self.settings.recording_fps.max(15);
        let opts = MfRecordingOptions {
            display_id,
            region,
            fps,
            bitrate: 4_000_000,
            path: out_path.clone(),
            force_gdi: self.force_gdi,
            force_sw_encoder: self.force_sw_encoder,
            audio_mode,
        };
        match MfRecorder::start(opts) {
            Ok(rec) => {
                logger::log_info(&format!(
                    "Recording started: {} / {} region={:?} -> {}",
                    rec.capture_backend(),
                    rec.encoder_kind(),
                    region,
                    out_path.display()
                ));
                self.recorder = Some(rec);
                self.last_recording_path = Some(out_path);
                if let Some(r) = region {
                    self.rec_border = RecBorder::show(r).ok();
                }
                self.rec_pill = RecPill::show(self.hwnd, mon_rect).ok();
            }
            Err(e) => {
                logger::log_error(&format!("Start recording failed: {e:#}"));
                show_msg_box(self.hwnd, "FastShot Recording Error", &format!("Failed to start recording:\n{e:#}"));
            }
        }
    }

    fn stop_recording(&mut self) {
        self.rec_pill = None;
        self.rec_border = None;
        let Some(rec) = self.recorder.take() else { return; };
        let mon_rect = self.monitor_under_cursor();
        match rec.stop() {
            Ok(stats) => {
                logger::log_info(&format!(
                    "Recording stopped: {} frames ({} dropped), {} ms -> {}",
                    stats.written_frames,
                    stats.dropped_frames,
                    stats.elapsed_ms,
                    stats.output_path.display()
                ));
                self.last_recording_path = Some(stats.output_path);
                let _ = Toast::show_recording(self.hwnd, mon_rect, Vec::new(), 0, 0)
                    .map(|t| self.toast = Some(t));
            }
            Err(e) => {
                logger::log_error(&format!("Stop recording failed: {e:#}"));
                show_msg_box(self.hwnd, "FastShot Recording Error", &format!("{e:#}"));
            }
        }
    }

    fn handle_toolbar_action(&mut self, action: ToolbarAction) {
        match action {
            ToolbarAction::SetMode(m) => {
                self.switch_mode(m);
            }
            ToolbarAction::SetSource(s) => {
                self.source_type = s;
                self.settings.last_source = s;
                let _ = self.settings.save();
                if let Some(ov) = self.overlay.as_mut() {
                    ov.set_source(s);
                }
            }
            ToolbarAction::ToggleSpeaker => {
                self.speaker_on = !self.speaker_on;
            }
            ToolbarAction::ToggleMic => {
                self.mic_on = !self.mic_on;
            }
            ToolbarAction::StartRecord => {
                self.start_recording();
            }
            ToolbarAction::MoreMenu => self.show_more_menu(),
            ToolbarAction::Cancel => self.cancel_session(),
        }
    }

    fn handle_overlay_done(&mut self) {
        let Some(region) = self.overlay.as_mut().and_then(|o| o.take_result()) else {
            self.cancel_session();
            return;
        };
        let mon_rect = self.monitor_under_cursor();
        self.cancel_session();

        let t0 = std::time::Instant::now();
        if self.settings.auto_copy {
            if let Err(e) = copy_bgra_to_clipboard(&region.bgra, region.rect.width, region.rect.height) {
                logger::log_error(&format!("Clipboard copy failed: {e:#}"));
                show_msg_box(self.hwnd, "FastShot", &format!("Failed to copy to clipboard:\n{e}"));
            }
        }
        logger::log_info(&format!(
            "Capture {}x{} copied in {:.1} ms",
            region.rect.width,
            region.rect.height,
            t0.elapsed().as_secs_f64() * 1000.0
        ));

        self.last_saved_path = None;
        if self.settings.auto_save {
            self.trigger_save_bg(&region);
        }

        let open_direct = self.settings.open_editor_directly;
        let bgra_clone = region.bgra.clone();
        let w = region.rect.width;
        let h = region.rect.height;
        self.last_capture = Some(region);

        if open_direct {
            let _ = open_editor(bgra_clone, w, h, None);
        } else {
            match Toast::show(self.hwnd, mon_rect, bgra_clone, w, h) {
                Ok(t) => self.toast = Some(t),
                Err(e) => logger::log_error(&format!("Toast creation failed: {e:#}")),
            }
        }
    }

    fn trigger_save_bg(&self, region: &CapturedRegion) {
        let out_path = self.settings.next_output_path("png");
        let hwnd_raw = self.hwnd.0 as isize;
        save_png_async(
            region.bgra.clone(),
            region.rect.width,
            region.rect.height,
            out_path,
            move |res| {
                let hwnd = HWND(hwnd_raw as *mut _);
                let ok = res.is_ok();
                if let Err(e) = &res {
                    logger::log_error(&format!("Background PNG save failed: {e:#}"));
                }
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_APP_SAVE_DONE, WPARAM(ok as usize), LPARAM(0));
                }
            },
        );
    }

    fn handle_toast_action(&mut self, action: ToastAction) {
        match action {
            ToastAction::Close => {
                self.toast = None;
            }
            ToastAction::Save => {
                if let Some(c) = &self.last_capture {
                    self.trigger_save_bg(c);
                }
                self.toast = None;
            }
            ToastAction::Edit => {
                self.toast = None;
                if let Some(c) = &self.last_capture {
                    let _ = open_editor(
                        c.bgra.clone(),
                        c.rect.width,
                        c.rect.height,
                        self.last_saved_path.clone(),
                    );
                }
            }
            ToastAction::Play | ToastAction::ShowFolder => {
                self.toast = None;
                let target = if matches!(action, ToastAction::Play) {
                    self.last_recording_path
                        .clone()
                        .unwrap_or_else(|| PathBuf::from(&self.settings.save_folder))
                } else {
                    let _ = std::fs::create_dir_all(&self.settings.save_folder);
                    PathBuf::from(&self.settings.save_folder)
                };
                let path = to_wide(&target.display().to_string());
                unsafe {
                    let _ = windows::Win32::UI::Shell::ShellExecuteW(
                        Some(self.hwnd),
                        w!("open"),
                        windows::core::PCWSTR(path.as_ptr()),
                        None,
                        None,
                        SW_SHOW,
                    );
                }
            }
        }
    }

    fn show_more_menu(&mut self) {
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
            let Ok(menu) = CreatePopupMenu() else { return; };
            if self.capture_mode == CaptureMode::Screenshot {
                let _ = AppendMenuW(menu, MF_STRING, MENU_MORE_FREEFORM, w!("Freeform region"));
                let _ = AppendMenuW(menu, MF_STRING, MENU_MORE_ALL, w!("All monitors"));
            } else {
                for (id, fps, label) in [
                    (MENU_FPS_15, 15u32, w!("15 FPS")),
                    (MENU_FPS_24, 24u32, w!("24 FPS")),
                    (MENU_FPS_30, 30u32, w!("30 FPS")),
                ] {
                    let fl = if self.settings.recording_fps == fps {
                        MF_STRING | MF_CHECKED
                    } else {
                        MF_STRING
                    };
                    let _ = AppendMenuW(menu, fl, id, label);
                }
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
                let _ = AppendMenuW(menu, MF_STRING, MENU_OPEN_FOLDER, w!("Output folder"));
            }
            let _ = SetForegroundWindow(self.hwnd);
            let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON, pt.x, pt.y, None, self.hwnd, None);
            let _ = PostMessageW(Some(self.hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
        }
    }

    fn show_tray_menu(&mut self) {
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
            let Ok(menu) = CreatePopupMenu() else {
                return;
            };
            let s_label = to_wide(&format!(
                "Screenshot (Shift+Alt+{} / 4)",
                char::from(self.settings.screenshot_key)
            ));
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                MENU_SCREENSHOT,
                windows::core::PCWSTR(s_label.as_ptr()),
            );
            let r_label = to_wide(&format!(
                "Record (Shift+Alt+{})",
                char::from(self.settings.record_key)
            ));
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                MENU_RECORD,
                windows::core::PCWSTR(r_label.as_ptr()),
            );
            let _ = AppendMenuW(menu, MF_STRING, MENU_SEARCH, w!("Search screen (Shift+Alt+V)"));
            let _ = AppendMenuW(menu, MF_STRING, MENU_OPEN_FOLDER, w!("Open save folder"));
            let flags = if self.settings.open_editor_directly {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            let _ = AppendMenuW(
                menu,
                flags,
                MENU_TOGGLE_DIRECT_EDIT,
                w!("Open editor directly"),
            );
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(menu, MF_STRING, MENU_EXIT, w!("Exit FastShot"));

            let _ = SetForegroundWindow(self.hwnd);
            let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON, pt.x, pt.y, None, self.hwnd, None);
            let _ = PostMessageW(Some(self.hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
        }
    }
}

fn show_msg_box(hwnd: HWND, title: &str, msg: &str) {
    let t = to_wide(title);
    let m = to_wide(msg);
    unsafe {
        let _ = MessageBoxW(
            Some(hwnd),
            windows::core::PCWSTR(m.as_ptr()),
            windows::core::PCWSTR(t.as_ptr()),
            MB_OK | MB_ICONWARNING,
        );
    }
}

fn create_tray_icon() -> HICON {
    unsafe {
        use windows::Win32::Graphics::Gdi::*;
        let size = 16i32;
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size,
                biHeight: -size,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let Ok(color_bmp) = CreateDIBSection(Some(screen), &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(mem);
            let _ = ReleaseDC(None, screen);
            return LoadIconW(None, IDI_APPLICATION).unwrap_or_default();
        };
        let px = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (size * size) as usize);
        for y in 0..size {
            for x in 0..size {
                let border = x == 0 || y == 0 || x == size - 1 || y == size - 1;
                let dx = x as f32 - 7.5;
                let dy = y as f32 - 8.5;
                let dist = (dx * dx + dy * dy).sqrt();
                let color = if border {
                    0xFF202020u32
                } else if y >= 5 && y <= 13 && x >= 2 && x <= 13 {
                    if dist <= 3.2 && dist >= 1.8 {
                        0xFF202020u32
                    } else if dist < 1.8 {
                        0xFFFFFFFFu32
                    } else {
                        0xFF4CC2FFu32 // #4CC2FF accent
                    }
                } else if y >= 3 && y <= 4 && x >= 5 && x <= 10 {
                    0xFF4CC2FFu32
                } else {
                    0xFF202020u32
                };
                px[(y * size + x) as usize] = color;
            }
        }
        let mask_bmp = CreateBitmap(size, size, 1, 1, None);
        let ii = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&ii).unwrap_or_else(|_| LoadIconW(None, IDI_APPLICATION).unwrap_or_default());
        let _ = DeleteObject(HGDIOBJ(mask_bmp.0));
        let _ = DeleteObject(HGDIOBJ(color_bmp.0));
        let _ = DeleteDC(mem);
        let _ = ReleaseDC(None, screen);
        icon
    }
}

fn add_tray_icon(hwnd: HWND, tip_text: &str) {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_APP_TRAY,
        hIcon: create_tray_icon(),
        ..Default::default()
    };
    let tip = to_wide(tip_text);
    let n = tip.len().min(nid.szTip.len());
    nid.szTip[..n].copy_from_slice(&tip[..n]);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
    }
}

fn remove_tray_icon(hwnd: HWND) {
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

pub fn run(force_gdi: bool, force_sw_encoder: bool) -> Result<()> {
    // Enforce single instance.
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateMutexW(
            attrs: *const std::ffi::c_void,
            initial_owner: i32,
            name: *const u16,
        ) -> *mut std::ffi::c_void;
    }
    let mutex_name = to_wide("Local\\FastShotSingleInstanceMutex");
    let raw_mutex = unsafe { CreateMutexW(std::ptr::null(), 1, mutex_name.as_ptr()) };
    if raw_mutex.is_null() {
        bail!("CreateMutexW failed");
    }
    let mutex = HANDLE(raw_mutex);
    if unsafe { windows::Win32::Foundation::GetLastError() }
        == windows::Win32::Foundation::ERROR_ALREADY_EXISTS
    {
        // Trigger capture immediately in the already-running tray instance.
        if let Ok(existing) = unsafe { FindWindowW(w!("FastShotTrayHostClass"), None) } {
            if !existing.is_invalid() {
                unsafe {
                    let _ = PostMessageW(Some(existing), WM_APP_TRIGGER_CAPTURE, WPARAM(0), LPARAM(0));
                }
                return Ok(());
            }
        }
        bail!("FastShot is already running in the system tray.");
    }

    let settings = Settings::load();
    let hinst = unsafe { GetModuleHandleW(None)? };
    let class = w!("FastShotTrayHostClass");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinst.into(),
        lpszClassName: class,
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassExW(&wc);
    }

    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            w!("FastShotHost"),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinst.into()),
            None,
        )
        .context("CreateWindowExW host failed")?
    };

    // M2: Register Shift+Alt global hotkeys (S, 4 = screenshot; R = record; V = search).
    // Remove Ctrl+Alt hotkeys completely. Do NOT touch Win+Shift+S.
    let mods = HOT_KEY_MODIFIERS(0x0004 /* MOD_SHIFT */ | MOD_ALT.0 | MOD_NOREPEAT.0);
    let mut active_hk = format!("Shift+Alt+{}", char::from(settings.screenshot_key));
    let mut conflicts = Vec::new();
    if let Err(e) = unsafe { RegisterHotKey(Some(hwnd), HK_SCREENSHOT, mods, settings.screenshot_key as u32) } {
        logger::log_error(&format!("Could not register {active_hk}: {e}"));
        conflicts.push(active_hk.clone());
    }
    if let Err(e) = unsafe { RegisterHotKey(Some(hwnd), HK_SCREENSHOT_4, mods, b'4' as u32) } {
        logger::log_error(&format!("Could not register Shift+Alt+4: {e}"));
        conflicts.push("Shift+Alt+4".to_string());
    }
    let rec_name = format!("Shift+Alt+{}", char::from(settings.record_key));
    if let Err(e) = unsafe { RegisterHotKey(Some(hwnd), HK_RECORD, mods, settings.record_key as u32) } {
        logger::log_error(&format!("Could not register {rec_name}: {e}"));
        conflicts.push(rec_name);
    }
    if let Err(e) = unsafe { RegisterHotKey(Some(hwnd), HK_SEARCH, mods, b'V' as u32) } {
        logger::log_error(&format!("Could not register Shift+Alt+V: {e}"));
        conflicts.push("Shift+Alt+V".to_string());
    }
    if !conflicts.is_empty() {
        let msg = format!(
            "Hotkey conflict(s): {}\nAnother app may be using them. You can still click the FastShot tray icon.",
            conflicts.join(", ")
        );
        show_msg_box(hwnd, "FastShot Hotkey Conflict", &msg);
    }
    active_hk = format!("Shift+Alt+{} / 4 / R", char::from(settings.screenshot_key));

    let state = Box::into_raw(Box::new(AppState {
        hwnd,
        capture_mode: settings.last_mode,
        source_type: settings.last_source,
        speaker_on: true, // Device sound ON by default per M3 spec
        mic_on: false,    // Microphone OFF at every start per M3 spec
        force_gdi: force_gdi || settings.force_gdi,
        force_sw_encoder: force_sw_encoder || settings.force_sw_encoder,
        settings,
        toolbar: None,
        overlay: None,
        toast: None,
        rec_picker: None,
        rec_border: None,
        rec_pill: None,
        search_overlay: None,
        recorder: None,
        last_recording_path: None,
        last_capture: None,
        last_saved_path: None,
        last_save_error: None,
        _mutex: mutex,
    }));
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
    }
    add_tray_icon(hwnd, &format!("FastShot — {active_hk} to capture"));
    logger::log_info(&format!("FastShot started silently in tray (hotkey={active_hk})"));

    // Blocking message loop: 0% CPU when idle.
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = UnregisterHotKey(Some(hwnd), HK_SCREENSHOT);
        let _ = UnregisterHotKey(Some(hwnd), HK_SCREENSHOT_4);
        let _ = UnregisterHotKey(Some(hwnd), HK_RECORD);
        let _ = UnregisterHotKey(Some(hwnd), HK_SEARCH);
    }
    remove_tray_icon(hwnd);
    unsafe {
        drop(Box::from_raw(state));
    }
    Ok(())
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AppState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let st = &mut *ptr;
    match msg {
        WM_HOTKEY => {
            match wparam.0 as i32 {
                HK_SCREENSHOT | HK_SCREENSHOT_4 => st.start_capture_session(CaptureMode::Screenshot),
                HK_RECORD => st.start_capture_session(CaptureMode::Record),
                HK_SEARCH => {
                    st.open_search_session();
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_APP_TRIGGER_CAPTURE => {
            st.start_capture_session(CaptureMode::Screenshot);
            LRESULT(0)
        }
        WM_APP_TOOLBAR_ACTION => {
            if let Some(a) = decode_action(wparam.0) {
                st.handle_toolbar_action(a);
            }
            LRESULT(0)
        }
        WM_APP_SEARCH_DONE => {
            st.search_overlay = None;
            LRESULT(0)
        }
        WM_APP_RECPICK_DONE => {
            let rect = st.rec_picker.as_mut().and_then(|p| p.take_result());
            st.rec_picker = None;
            if let Some(r) = rect {
                st.start_recording_rect(Some(r));
            }
            LRESULT(0)
        }
        WM_APP_RECPICK_CANCEL => {
            st.rec_picker = None;
            LRESULT(0)
        }
        WM_APP_REC_STOP => {
            st.stop_recording();
            LRESULT(0)
        }
        WM_APP_REC_PAUSE => {
            if let Some(rec) = st.recorder.as_ref() {
                let next_paused = !rec.is_paused();
                if next_paused {
                    rec.pause();
                } else {
                    rec.resume();
                }
                if let Some(pill) = st.rec_pill.as_mut() {
                    pill.set_paused(next_paused);
                }
            }
            LRESULT(0)
        }
        WM_APP_OVERLAY_DONE => {
            st.handle_overlay_done();
            LRESULT(0)
        }
        WM_APP_OVERLAY_CANCEL => {
            st.cancel_session();
            LRESULT(0)
        }
        WM_APP_TOAST_ACTION => {
            let a = match wparam.0 {
                2 => Some(ToastAction::Save),
                3 => Some(ToastAction::Edit),
                4 => Some(ToastAction::Close),
                5 => Some(ToastAction::Play),
                6 => Some(ToastAction::ShowFolder),
                _ => None,
            };
            if let Some(action) = a {
                st.handle_toast_action(action);
            }
            LRESULT(0)
        }
        WM_APP_SAVE_DONE => {
            if wparam.0 == 0 {
                show_msg_box(
                    hwnd,
                    "FastShot Save Error",
                    "Failed to save screenshot. Check disk space and folder permissions (see fastshot.log).",
                );
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            logger::log_info("WM_DISPLAYCHANGE received — cancelling active overlay for re-detection");
            st.cancel_session();
            LRESULT(0)
        }
        WM_APP_TRAY => {
            let ev = (lparam.0 & 0xFFFF) as u32;
            if ev == WM_RBUTTONUP || ev == WM_CONTEXTMENU {
                st.show_tray_menu();
            } else if ev == WM_LBUTTONUP || ev == WM_LBUTTONDBLCLK {
                st.start_capture_session(CaptureMode::Screenshot);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = wparam.0 & 0xFFFF;
            match cmd {
                MENU_SCREENSHOT => st.start_capture_session(CaptureMode::Screenshot),
                MENU_RECORD => st.start_capture_session(CaptureMode::Record),
                MENU_SEARCH => st.open_search_session(),
                MENU_MORE_FREEFORM => {
                    st.source_type = SourceType::Freeform;
                    if let Some(ov) = st.overlay.as_mut() { ov.set_source(SourceType::Freeform); }
                    if let Some(tb) = st.toolbar.as_mut() { tb.set_source(SourceType::Freeform); }
                }
                MENU_MORE_ALL => {
                    st.source_type = SourceType::All;
                    if let Some(ov) = st.overlay.as_mut() { ov.set_source(SourceType::All); }
                    if let Some(tb) = st.toolbar.as_mut() { tb.set_source(SourceType::All); }
                }
                MENU_FPS_15 => { st.settings.recording_fps = 15; let _ = st.settings.save(); }
                MENU_FPS_24 => { st.settings.recording_fps = 24; let _ = st.settings.save(); }
                MENU_FPS_30 => { st.settings.recording_fps = 30; let _ = st.settings.save(); }
                MENU_OPEN_FOLDER => {
                    let _ = std::fs::create_dir_all(&st.settings.save_folder);
                    let path = to_wide(&st.settings.save_folder);
                    let _ = windows::Win32::UI::Shell::ShellExecuteW(
                        Some(hwnd),
                        w!("open"),
                        windows::core::PCWSTR(path.as_ptr()),
                        None,
                        None,
                        SW_SHOW,
                    );
                }
                MENU_TOGGLE_DIRECT_EDIT => {
                    st.settings.open_editor_directly = !st.settings.open_editor_directly;
                    let _ = st.settings.save();
                }
                MENU_EXIT => {
                    st.cancel_session();
                    PostQuitMessage(0);
                }
                _ => {}
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
