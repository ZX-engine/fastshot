//! Resident tray window, hotkeys and physical-pixel selection.
use crate::overlay::{Renderer, Visual};
use fastshot_capture_core::{list_displays, list_windows, Capture, Frame, Rect};
use std::{
    cell::RefCell,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
};
use windows::{
    core::w,
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM},
        Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, PAINTSTRUCT},
        System::LibraryLoader::GetModuleHandleW,
        UI::{Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
    },
};

thread_local! {
    static PAINTER: RefCell<Option<(Renderer,Option<Visual>)>> = const { RefCell::new(None) };
}
const TRAY: u32 = WM_APP + 1;
const TOOLBAR_ACTION: u32 = WM_APP + 2;

unsafe extern "system" fn toolbar_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_COMMAND {
        let command = (wp.0 & 0xffff) as usize;
        if command == 1 || command == 2 {
            let target = HWND(unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut _);
            let _ =
                unsafe { PostMessageW(Some(target), TOOLBAR_ACTION, WPARAM(command), LPARAM(0)) };
        }
        return LRESULT(0);
    }
    if msg == WM_CLOSE {
        let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

unsafe fn create_toolbar(tray: HWND, instance: HINSTANCE, bounds: Rect) -> anyhow::Result<HWND> {
    let class = WNDCLASSW {
        lpfnWndProc: Some(toolbar_proc),
        hInstance: instance,
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
        lpszClassName: w!("FastShotToolbar"),
        ..Default::default()
    };
    anyhow::ensure!(
        unsafe { RegisterClassW(&class) } != 0,
        "Register toolbar class failed"
    );
    let toolbar = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("FastShotToolbar"),
            w!("FastShot"),
            WS_POPUP | WS_CAPTION | WS_SYSMENU,
            bounds.x + (bounds.width as i32 - 250).max(0),
            bounds.y + 40,
            240,
            82,
            None,
            None,
            Some(instance),
            None,
        )?
    };
    unsafe {
        SetWindowLongPtrW(toolbar, GWLP_USERDATA, tray.0 as isize);
        for (id, title, x) in [(1, w!("Screenshot"), 8), (2, w!("Record"), 120)] {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                title,
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(0),
                x,
                5,
                105,
                28,
                Some(toolbar),
                Some(windows::Win32::UI::WindowsAndMessaging::HMENU(id as *mut _)),
                Some(instance),
                None,
            )?;
        }
        if SetWindowDisplayAffinity(toolbar, WDA_EXCLUDEFROMCAPTURE).is_ok() {
            let _ = ShowWindow(toolbar, SW_SHOWNOACTIVATE);
        }
    }
    Ok(toolbar)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_PAINT {
        let mut ps = PAINTSTRUCT::default();
        unsafe {
            BeginPaint(hwnd, &mut ps);
        }
        PAINTER.with(|p| {
            if let Ok(b) = p.try_borrow() {
                if let Some((renderer, visual)) = b.as_ref() {
                    if let Err(e) = renderer.paint(visual.as_ref()) {
                        eprintln!("overlay paint: {e}");
                    }
                }
            }
        });
        unsafe {
            let _ = EndPaint(hwnd, &ps);
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Rectangle,
    Freeform,
    Window,
}
fn cursor() -> (i32, i32) {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    (p.x, p.y)
}
fn selection(a: (i32, i32), b: (i32, i32)) -> Rect {
    Rect {
        x: a.0.min(b.0),
        y: a.1.min(b.1),
        width: a.0.abs_diff(b.0).max(1),
        height: a.1.abs_diff(b.1).max(1),
    }
}
fn bounds(displays: &[fastshot_capture_core::Display]) -> anyhow::Result<Rect> {
    let x = displays
        .iter()
        .map(|d| d.rect.x)
        .min()
        .ok_or_else(|| anyhow::anyhow!("No displays"))?;
    let y = displays.iter().map(|d| d.rect.y).min().unwrap();
    let r = displays
        .iter()
        .map(|d| i64::from(d.rect.x) + i64::from(d.rect.width))
        .max()
        .unwrap();
    let b = displays
        .iter()
        .map(|d| i64::from(d.rect.y) + i64::from(d.rect.height))
        .max()
        .unwrap();
    Ok(Rect {
        x,
        y,
        width: (r - i64::from(x)) as u32,
        height: (b - i64::from(y)) as u32,
    })
}
enum CaptureSource {
    Eco(Capture),
    Instant {
        latest: Arc<Mutex<Option<Frame>>>,
        stop: Arc<AtomicBool>,
    },
}

impl CaptureSource {
    fn open(id: usize, instant: bool) -> anyhow::Result<Self> {
        if !instant {
            return Ok(Self::Eco(Capture::open(id)?));
        }
        let latest = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let worker_latest = latest.clone();
        let worker_stop = stop.clone();
        let (ready, receive) = mpsc::channel();
        thread::spawn(move || {
            let initial = (|| -> anyhow::Result<_> {
                let mut capture = Capture::open(id)?;
                let frame = capture.fresh()?;
                Ok((capture, frame))
            })();
            let mut capture = match initial {
                Ok((capture, frame)) => {
                    *worker_latest.lock().unwrap() = Some(frame);
                    let _ = ready.send(Ok(()));
                    capture
                }
                Err(e) => {
                    let _ = ready.send(Err(e.to_string()));
                    return;
                }
            };
            while !worker_stop.load(Ordering::Relaxed) {
                match capture.update(200) {
                    Ok(frame) => *worker_latest.lock().unwrap() = frame.cloned(),
                    Err(e) => {
                        *worker_latest.lock().unwrap() = None;
                        eprintln!("Capture update failed: {e:#}");
                        thread::sleep(std::time::Duration::from_millis(500));
                    }
                }
            }
        });
        receive.recv()?.map_err(anyhow::Error::msg)?;
        Ok(Self::Instant { latest, stop })
    }

    fn frame(&mut self) -> anyhow::Result<Frame> {
        match self {
            Self::Eco(capture) => capture.fresh(),
            Self::Instant { latest, .. } => latest
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| anyhow::anyhow!("No current desktop frame")),
        }
    }
}

impl Drop for CaptureSource {
    fn drop(&mut self) {
        if let Self::Instant { stop, .. } = self {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

fn freeze(captures: &mut [CaptureSource], bounds: Rect) -> anyhow::Result<Frame> {
    if captures.len() == 1 {
        let frame = captures[0].frame()?;
        anyhow::ensure!(
            frame.rect == bounds,
            "Display layout changed; restart FastShot"
        );
        return Ok(frame);
    }
    let count = u64::from(bounds.width) * u64::from(bounds.height);
    anyhow::ensure!(count <= 100_000_000, "Virtual desktop is too large");
    let mut pixels = vec![0; count as usize * 4];
    let mut last = 0;
    for capture in captures {
        let f = capture.frame()?;
        anyhow::ensure!(
            bounds.intersection(f.rect) == Some(f.rect),
            "Display layout changed; restart FastShot"
        );
        let ox = (i64::from(f.rect.x) - i64::from(bounds.x)) as usize;
        let oy = (i64::from(f.rect.y) - i64::from(bounds.y)) as usize;
        for row in 0..f.rect.height as usize {
            let src = row * f.rect.width as usize * 4;
            let dst = ((oy + row) * bounds.width as usize + ox) * 4;
            pixels[dst..dst + f.rect.width as usize * 4]
                .copy_from_slice(&f.rgba[src..src + f.rect.width as usize * 4]);
        }
        last = last.max(f.confirmed_current_at);
    }
    Ok(Frame {
        rect: bounds,
        rgba: pixels.into(),
        frame_id: 0,
        content_changed_at: last,
        confirmed_current_at: last,
    })
}
fn show_error(message: &str) {
    let wide: Vec<u16> = message.encode_utf16().chain(Some(0)).collect();
    unsafe {
        MessageBoxW(
            None,
            windows::core::PCWSTR(wide.as_ptr()),
            w!("FastShot"),
            MB_OK | MB_ICONWARNING,
        );
    }
}
fn launch_editor(
    frame: Frame,
    rect: Rect,
    polygon: Vec<(i32, i32)>,
    settings: crate::settings::Settings,
) {
    thread::spawn(move || {
        let result = (|| -> anyhow::Result<()> {
            let (mut image, _) = fastshot_image::crop(&frame, Some(rect))?;
            if polygon.len() >= 3 {
                // Clear pixels outside the selected polygon in the exported raster.
                for y in 0..image.height() {
                    for x in 0..image.width() {
                        let px = i64::from(rect.x) + i64::from(x);
                        let py = i64::from(rect.y) + i64::from(y);
                        let mut inside = false;
                        let mut j = polygon.len() - 1;
                        for i in 0..polygon.len() {
                            let (xi, yi) = polygon[i];
                            let (xj, yj) = polygon[j];
                            if (i64::from(yi) > py) != (i64::from(yj) > py)
                                && (px as f64)
                                    < (i64::from(xj) - i64::from(xi)) as f64
                                        * (py - i64::from(yi)) as f64
                                        / (i64::from(yj) - i64::from(yi)) as f64
                                        + xi as f64
                            {
                                inside = !inside;
                            }
                            j = i;
                        }
                        if !inside {
                            image.put_pixel(x, y, image::Rgba([0, 0, 0, 0]));
                        }
                    }
                }
            }
            let image = Arc::new(image);
            let background = image.clone();
            thread::spawn(move || {
                if settings.auto_copy {
                    if let Ok(mut cb) = arboard::Clipboard::new() {
                        let _ = cb.set_image(arboard::ImageData {
                            width: background.width() as usize,
                            height: background.height() as usize,
                            bytes: std::borrow::Cow::Borrowed(background.as_raw()),
                        });
                    }
                }
                if settings.auto_save {
                    let result = (|| -> anyhow::Result<()> {
                        std::fs::create_dir_all(&settings.save_folder)?;
                        let name = settings
                            .filename_pattern
                            .replace("{timestamp}", &fastshot_capture_core::now_ms().to_string());
                        background.save(PathBuf::from(&settings.save_folder).join(name))?;
                        Ok(())
                    })();
                    if let Err(e) = result {
                        eprintln!("Auto-save failed: {e:#}");
                    }
                }
            });
            let mut child = Command::new(std::env::current_exe()?)
                .arg("--edit-stdin")
                .stdin(Stdio::piped())
                .spawn()?;
            if let Some(mut input) = child.stdin.take() {
                input.write_all(&image.width().to_le_bytes())?;
                input.write_all(&image.height().to_le_bytes())?;
                input.write_all(image.as_raw())?;
            }
            Ok(())
        })();
        if let Err(e) = result {
            eprintln!("preview: {e:#}");
        }
    });
}

unsafe fn tray_menu(hwnd: HWND, recording: bool, paused: bool) -> u32 {
    let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
        return 0;
    };
    unsafe {
        let _ = AppendMenuW(menu, MF_STRING, 1, w!("Screenshot"));
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            2,
            if recording {
                w!("Stop recording")
            } else {
                w!("Record display")
            },
        );
        if recording {
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                6,
                if paused {
                    w!("Resume recording")
                } else {
                    w!("Pause recording")
                },
            );
        } else {
            let _ = AppendMenuW(menu, MF_STRING, 5, w!("Record region or window"));
        }
        let _ = AppendMenuW(menu, MF_STRING, 3, w!("Settings"));
        let _ = AppendMenuW(menu, MF_STRING, 7, w!("Show toolbar"));
        let _ = AppendMenuW(menu, MF_STRING, 4, w!("Exit"));
        let (x, y) = cursor();
        let _ = SetForegroundWindow(hwnd);
        let cmd =
            TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY, x, y, None, hwnd, None).0 as u32;
        let _ = DestroyMenu(menu);
        cmd
    }
}

fn start_recording(
    settings: &crate::settings::Settings,
    displays: &[fastshot_capture_core::Display],
    region: Option<Rect>,
) -> anyhow::Result<fastshot_recorder::Recorder> {
    let pos = cursor();
    let point = Rect {
        x: pos.0,
        y: pos.1,
        width: 1,
        height: 1,
    };
    let display = if let Some(region) = region {
        displays
            .iter()
            .find(|d| d.rect.intersection(region) == Some(region))
    } else {
        displays
            .iter()
            .find(|d| d.rect.intersection(point).is_some())
            .or_else(|| displays.first())
    }
    .ok_or_else(|| anyhow::anyhow!("Recording must fit within one display"))?;
    std::fs::create_dir_all(&settings.save_folder)?;
    fastshot_recorder::Recorder::start(fastshot_recorder::RecordingOptions {
        display_id: display.id,
        region,
        output_size: None,
        fps: settings.recording_fps,
        quality: settings.recording_quality,
        path: PathBuf::from(&settings.save_folder)
            .join(format!("FastShot-{}.avi", fastshot_capture_core::now_ms())),
    })
}

pub fn run() -> anyhow::Result<()> {
    let settings = crate::settings::Settings::load();
    let displays = list_displays()?;
    let bounds = bounds(&displays)?;
    let mut captures = Vec::new();
    for display in &displays {
        captures.push(CaptureSource::open(display.id, settings.instant_capture)?);
    }
    unsafe {
        let module = GetModuleHandleW(None)?;
        let instance = HINSTANCE(module.0);
        let icon = LoadIconW(None, IDI_APPLICATION)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            hIcon: icon,
            hCursor: LoadCursorW(None, IDC_CROSS)?,
            lpszClassName: w!("FastShotNative"),
            ..Default::default()
        };
        anyhow::ensure!(RegisterClassW(&class) != 0, "RegisterClassW failed");
        let tray = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("FastShotNative"),
            w!("FastShot"),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )?;
        let toolbar = create_toolbar(tray, instance, bounds)?;
        let overlay = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("FastShotNative"),
            w!("FastShot selection"),
            WS_POPUP,
            bounds.x,
            bounds.y,
            bounds.width as i32,
            bounds.height as i32,
            None,
            None,
            Some(instance),
            None,
        )?;
        if let Err(e) = SetWindowDisplayAffinity(overlay, WDA_EXCLUDEFROMCAPTURE) {
            eprintln!("Overlay capture exclusion unavailable: {e}");
        }
        let renderer = Renderer::new(overlay, bounds.width, bounds.height)?;
        PAINTER.with(|p| *p.borrow_mut() = Some((renderer, None)));
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: tray,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: TRAY,
            hIcon: icon,
            ..Default::default()
        };
        for (dst, src) in data.szTip.iter_mut().zip("FastShot".encode_utf16()) {
            *dst = src;
        }
        anyhow::ensure!(
            Shell_NotifyIconW(NIM_ADD, &data).as_bool(),
            "Tray icon creation failed"
        );
        if let Err(e) = RegisterHotKey(
            Some(tray),
            1,
            MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
            settings.screenshot_key as u32,
        ) {
            show_error(&format!(
                "Screenshot hotkey is unavailable. Change it in Settings. {e}"
            ));
        }
        if let Err(e) = RegisterHotKey(
            Some(tray),
            2,
            MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
            settings.record_key as u32,
        ) {
            eprintln!("Record hotkey unavailable: {e}");
        }
        let mut frozen: Option<Frame> = None;
        let mut start: Option<(i32, i32)> = None;
        let mut path = Vec::new();
        let mut windows = Vec::new();
        let mut mode = Mode::Rectangle;
        let mut recorder: Option<fastshot_recorder::Recorder> = None;
        let mut paused = false;
        let mut recording_started: Option<std::time::Instant> = None;
        let mut pause_started: Option<std::time::Instant> = None;
        let mut pause_total = std::time::Duration::ZERO;
        let mut record_selection = false;
        let mut msg = MSG::default();
        loop {
            let status = GetMessageW(&mut msg, None, 0, 0).0;
            if status <= 0 {
                break;
            }
            let mut action = 0;
            if msg.hwnd == tray && msg.message == WM_HOTKEY {
                action = msg.wParam.0 as u32;
            }
            if msg.hwnd == tray && msg.message == TOOLBAR_ACTION {
                action = msg.wParam.0 as u32;
            }
            if msg.hwnd == tray
                && msg.message == TRAY
                && matches!(msg.lParam.0 as u32, WM_RBUTTONUP | WM_LBUTTONUP)
            {
                action = tray_menu(tray, recorder.is_some(), paused);
            }
            if (action == 1 || action == 5 && recorder.is_none()) && frozen.is_none() {
                record_selection = action == 5;
                match freeze(&mut captures, bounds) {
                    Ok(frame) => {
                        windows = list_windows().unwrap_or_default();
                        let result =
                            PAINTER.with(|p| p.borrow_mut().as_mut().unwrap().0.freeze(&frame));
                        if let Err(e) = result {
                            show_error(&format!("Overlay failed: {e}"));
                            continue;
                        }
                        frozen = Some(frame);
                        start = None;
                        path.clear();
                        mode = Mode::Rectangle;
                        PAINTER.with(|p| {
                            p.borrow_mut().as_mut().unwrap().1 = Some(Visual {
                                bounds,
                                selection: None,
                                cursor: cursor(),
                                path: Vec::new(),
                            })
                        });
                        let _ = SetWindowPos(
                            overlay,
                            Some(HWND_TOPMOST),
                            bounds.x,
                            bounds.y,
                            bounds.width as i32,
                            bounds.height as i32,
                            SWP_SHOWWINDOW,
                        );
                        let _ = SetForegroundWindow(overlay);
                        let _ = InvalidateRect(Some(overlay), None, false);
                    }
                    Err(e) => show_error(&format!("Capture failed: {e:#}")),
                }
            } else if action == 2 {
                if let Some(active) = recorder.take() {
                    match active.stop() {
                        Ok(stats) => show_error(&format!(
                            "Recording stopped. {} frames written, {} dropped.",
                            stats.written_frames, stats.dropped_frames
                        )),
                        Err(e) => show_error(&format!("Recording failed: {e:#}")),
                    }
                    paused = false;
                } else {
                    match start_recording(&settings, &displays, None) {
                        Ok(active) => recorder = Some(active),
                        Err(e) => show_error(&format!("Recording failed: {e:#}")),
                    }
                }
            } else if action == 6 {
                if let Some(active) = recorder.as_ref() {
                    if paused {
                        active.resume();
                    } else {
                        active.pause();
                    }
                    paused = !paused;
                }
            } else if action == 3 {
                let _ = Command::new(std::env::current_exe()?)
                    .arg("--settings")
                    .spawn();
            } else if action == 4 {
                break;
            } else if action == 7 {
                let _ = ShowWindow(toolbar, SW_SHOWNOACTIVATE);
            }
            if msg.hwnd == overlay && frozen.is_some() {
                let pos = cursor();
                let mut finish: Option<Rect> = None;
                let mut cancel = false;
                match msg.message {
                    WM_KEYDOWN => match msg.wParam.0 as u32 {
                        0x1b => cancel = true,
                        0x46 => {
                            mode = Mode::Freeform;
                            start = None;
                            path.clear();
                        }
                        0x52 => {
                            mode = Mode::Rectangle;
                            start = None;
                            path.clear();
                        }
                        0x57 => {
                            mode = Mode::Window;
                            start = None;
                            path.clear();
                        }
                        0x41 => finish = Some(bounds),
                        0x4d => {
                            finish = displays
                                .iter()
                                .find(|d| {
                                    d.rect
                                        .intersection(Rect {
                                            x: pos.0,
                                            y: pos.1,
                                            width: 1,
                                            height: 1,
                                        })
                                        .is_some()
                                })
                                .map(|d| d.rect)
                        }
                        _ => {}
                    },
                    WM_RBUTTONDOWN => cancel = true,
                    WM_LBUTTONDOWN => {
                        start = Some(pos);
                        path.clear();
                        path.push(pos);
                        let _ = SetCapture(overlay);
                    }
                    WM_MOUSEMOVE => {
                        if start.is_some() && mode == Mode::Freeform {
                            path.push(pos);
                        }
                    }
                    WM_LBUTTONUP => {
                        let _ = ReleaseCapture();
                        if let Some(a) = start.take() {
                            finish = if mode == Mode::Window {
                                windows
                                    .iter()
                                    .find(|w| {
                                        w.rect
                                            .intersection(Rect {
                                                x: pos.0,
                                                y: pos.1,
                                                width: 1,
                                                height: 1,
                                            })
                                            .is_some()
                                    })
                                    .map(|w| w.rect)
                            } else {
                                Some(selection(a, pos))
                            };
                        }
                    }
                    _ => {}
                }
                if cancel || finish.is_some() {
                    let _ = ShowWindow(overlay, SW_HIDE);
                    let _ = ReleaseCapture();
                    let frame = frozen.take().unwrap();
                    PAINTER.with(|p| p.borrow_mut().as_mut().unwrap().1 = None);
                    if let Some(rect) = finish.and_then(|r| r.intersection(bounds)) {
                        if record_selection {
                            match start_recording(&settings, &displays, Some(rect)) {
                                Ok(active) => recorder = Some(active),
                                Err(e) => show_error(&format!("Recording failed: {e:#}")),
                            }
                        } else {
                            launch_editor(
                                frame,
                                rect,
                                if mode == Mode::Freeform {
                                    path.clone()
                                } else {
                                    Vec::new()
                                },
                                settings.clone(),
                            );
                        }
                    }
                    record_selection = false;
                } else {
                    PAINTER.with(|p| {
                        if let Some((_, Some(v))) = p.borrow_mut().as_mut() {
                            v.cursor = pos;
                            v.selection = if mode == Mode::Window {
                                windows
                                    .iter()
                                    .find(|w| {
                                        w.rect
                                            .intersection(Rect {
                                                x: pos.0,
                                                y: pos.1,
                                                width: 1,
                                                height: 1,
                                            })
                                            .is_some()
                                    })
                                    .map(|w| w.rect)
                            } else {
                                start.map(|a| selection(a, pos))
                            };
                            v.path = if mode == Mode::Freeform {
                                path.clone()
                            } else {
                                Vec::new()
                            };
                        }
                    });
                    if matches!(msg.message, WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_KEYDOWN) {
                        let _ = InvalidateRect(Some(overlay), None, false);
                    }
                }
            }
            if recorder.is_some() {
                if recording_started.is_none() {
                    recording_started = Some(std::time::Instant::now());
                    SetTimer(Some(tray), 1, 1000, None);
                }
                if paused && pause_started.is_none() {
                    pause_started = Some(std::time::Instant::now());
                } else if !paused {
                    if let Some(at) = pause_started.take() {
                        pause_total += at.elapsed();
                    }
                }
                if msg.hwnd == tray && msg.message == WM_TIMER {
                    let elapsed = recording_started
                        .unwrap()
                        .elapsed()
                        .saturating_sub(pause_total)
                        .saturating_sub(pause_started.map(|at| at.elapsed()).unwrap_or_default())
                        .as_secs();
                    let title = windows::core::HSTRING::from(format!(
                        "FastShot  {:02}:{:02}:{:02}{}",
                        elapsed / 3600,
                        elapsed / 60 % 60,
                        elapsed % 60,
                        if paused { " Paused" } else { "" }
                    ));
                    let _ = SetWindowTextW(toolbar, windows::core::PCWSTR(title.as_ptr()));
                }
            } else if recording_started.take().is_some() {
                let _ = KillTimer(Some(tray), 1);
                pause_started = None;
                pause_total = std::time::Duration::ZERO;
                let _ = SetWindowTextW(toolbar, w!("FastShot"));
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = UnregisterHotKey(Some(tray), 1);
        if let Some(active) = recorder.take() {
            let _ = active.stop();
        }
        let _ = UnregisterHotKey(Some(tray), 2);
        let _ = Shell_NotifyIconW(NIM_DELETE, &data);
        let _ = DestroyWindow(overlay);
        let _ = DestroyWindow(toolbar);
        let _ = DestroyWindow(tray);
        PAINTER.with(|p| *p.borrow_mut() = None);
    }
    Ok(())
}
