//! Fast independent stdio MCP screenshot & live-watch server.
//! - Stdout carries ONLY JSON-RPC messages; all logs & timings go to stderr.
//! - Keeps capture session and preallocated BGRA/RGB buffers warm; releases after idle timeout.
//! - Tools: list_monitors, list_windows, screenshot, watch_start, watch_frames, watch_stop.
mod wic_jpeg;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use fastshot_capture_core::{
    capture_window, enable_dpi_awareness, list_displays, list_windows, probe_capabilities,
    sample_non_black, Capture, Rect,
};
use image::{
    codecs::png::{CompressionType, FilterType, PngEncoder},
    ColorType, ImageEncoder,
};
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router, ServerHandler, ServiceExt,
};
use serde::Deserialize;
use std::{
    collections::{HashMap, VecDeque},
    io::Cursor,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const IDLE_RELEASE: Duration = Duration::from_secs(30);
const WATCH_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const WATCH_MAX_BUFFER: usize = 8;

#[derive(Clone, Deserialize, schemars::JsonSchema)]
struct Region {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

impl From<Region> for Rect {
    fn from(r: Region) -> Self {
        Self {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
        }
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ScreenshotArgs {
    /// Zero-based monitor id from list_monitors. Defaults to 0 (primary).
    display_id: Option<usize>,
    /// Window id (hex string) from list_windows.
    window_id: Option<String>,
    /// Optional physical-pixel region to crop.
    region: Option<Region>,
    /// Maximum long edge in pixels (default 1568).
    max_edge: Option<u32>,
    /// JPEG quality 1..=100 (default 80).
    jpeg_quality: Option<u8>,
    /// When true, saves a full-resolution PNG to disk and returns its path.
    full_resolution: Option<bool>,
    /// Pass the hash returned by a previous call to receive "unchanged" if identical.
    last_hash: Option<String>,
    /// Set true to include per-stage timing breakdown (ms) in metadata.
    debug_timing: Option<bool>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct WatchStartArgs {
    /// Zero-based monitor id (default 0).
    display_id: Option<usize>,
    /// Window id (hex string) from list_windows.
    window_id: Option<String>,
    /// Optional physical-pixel region.
    region: Option<Region>,
    /// Target frames per second (1..=5, default 2).
    fps: Option<u32>,
    /// Maximum long edge in pixels (default 800).
    max_edge: Option<u32>,
    /// JPEG quality 1..=100 (default 75).
    jpeg_quality: Option<u8>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct WatchFramesArgs {
    /// Session id returned by watch_start.
    session_id: String,
    /// Return only the newest changed frame when true (default true). Max 4 frames when false.
    latest_only: Option<bool>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct WatchStopArgs {
    /// Session id returned by watch_start.
    session_id: String,
}

#[derive(Clone)]
struct EncodedShot {
    meta: serde_json::Value,
    jpeg_b64: String,
    hash: String,
    timestamp_ms: u64,
}

struct WarmShotResult {
    origin_x: i32,
    origin_y: i32,
    orig_w: u32,
    orig_h: u32,
    out_w: u32,
    out_h: u32,
    display_id: usize,
    backend: &'static str,
    hash: String,
    unchanged: bool,
    jpeg_bytes: Vec<u8>,
    png_path: Option<PathBuf>,
    capture_ms: f64,
    resize_ms: f64,
    encode_ms: f64,
    b64_ms: f64,
}

struct WarmCaptureRequest {
    display_id: usize,
    region: Option<Rect>,
    max_edge: u32,
    jpeg_quality: u8,
    full_resolution: bool,
    last_hash: Option<String>,
    reply: mpsc::Sender<Result<WarmShotResult, String>>,
}

struct WarmSession {
    capture: Capture,
    display_id: usize,
    bgra: Vec<u8>,
    has_frame: bool,
    last_used: Instant,
    rgb_buf: Vec<u8>,
}

#[derive(Clone)]
struct CaptureEngine {
    tx: Arc<Mutex<Option<mpsc::Sender<WarmCaptureRequest>>>>,
    force_gdi: bool,
}

impl CaptureEngine {
    fn new(force_gdi: bool) -> Self {
        Self {
            tx: Arc::new(Mutex::new(None)),
            force_gdi,
        }
    }

    fn ensure_worker(&self) -> Result<mpsc::Sender<WarmCaptureRequest>, String> {
        let mut guard = self.tx.lock().map_err(|e| e.to_string())?;
        if let Some(tx) = guard.as_ref() {
            return Ok(tx.clone());
        }
        let (tx, rx) = mpsc::channel::<WarmCaptureRequest>();
        let force_gdi = self.force_gdi;
        let tx_holder = self.tx.clone();
        thread::spawn(move || {
            let mut session: Option<WarmSession> = None;
            loop {
                match rx.recv_timeout(IDLE_RELEASE) {
                    Ok(req) => {
                        let res = handle_warm_request(&mut session, req.clone_meta(), force_gdi);
                        let _ = req.reply.send(res);
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(s) = &session {
                            if s.last_used.elapsed() >= IDLE_RELEASE {
                                eprintln!("[fastshot-ai] releasing idle capture session");
                                session = None;
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            if let Ok(mut g) = tx_holder.lock() {
                *g = None;
            }
        });
        *guard = Some(tx.clone());
        Ok(tx)
    }

    fn grab(&self, req: WarmCaptureRequest) -> Result<WarmShotResult, String> {
        let tx = self.ensure_worker()?;
        let (reply_tx, reply_rx) = mpsc::channel();
        let full_req = WarmCaptureRequest {
            display_id: req.display_id,
            region: req.region,
            max_edge: req.max_edge,
            jpeg_quality: req.jpeg_quality,
            full_resolution: req.full_resolution,
            last_hash: req.last_hash,
            reply: reply_tx,
        };
        tx.send(full_req).map_err(|e| e.to_string())?;
        reply_rx.recv().map_err(|e| e.to_string())?
    }
}

struct ReqParams {
    display_id: usize,
    region: Option<Rect>,
    max_edge: u32,
    jpeg_quality: u8,
    full_resolution: bool,
    last_hash: Option<String>,
}

impl WarmCaptureRequest {
    fn clone_meta(&self) -> ReqParams {
        ReqParams {
            display_id: self.display_id,
            region: self.region,
            max_edge: self.max_edge,
            jpeg_quality: self.jpeg_quality,
            full_resolution: self.full_resolution,
            last_hash: self.last_hash.clone(),
        }
    }
}

fn handle_warm_request(
    session: &mut Option<WarmSession>,
    p: ReqParams,
    force_gdi: bool,
) -> Result<WarmShotResult, String> {
    let t_cap = Instant::now();
    let need_open = session
        .as_ref()
        .map(|s| s.display_id != p.display_id)
        .unwrap_or(true);
    if need_open {
        let cap =
            Capture::open_with_options(p.display_id, force_gdi).map_err(|e| format!("{e:#}"))?;
        eprintln!(
            "[fastshot-ai] opened display {} using {}",
            p.display_id,
            cap.backend_name()
        );
        *session = Some(WarmSession {
            capture: cap,
            display_id: p.display_id,
            bgra: Vec::new(),
            has_frame: false,
            last_used: Instant::now(),
            rgb_buf: Vec::new(),
        });
    }
    let s = session.as_mut().unwrap();
    s.last_used = Instant::now();

    // Non-blocking DXGI update first; if we have no frame yet, grab one immediately.
    let got_new = s
        .capture
        .capture_bgra_into(0, false, &mut s.bgra)
        .map_err(|e| format!("{e:#}"))?;
    if !s.has_frame && !got_new {
        // Fallback immediate grab so a static desktop never stalls or returns empty.
        let rect = s.capture.display.rect;
        let bgra = fastshot_capture_core::capture_region_bgra(rect, false)
            .map_err(|e| format!("{e:#}"))?;
        s.bgra = bgra;
        s.has_frame = true;
    } else if got_new {
        s.has_frame = true;
    }
    let capture_ms = t_cap.elapsed().as_secs_f64() * 1000.0;

    let (nb, total) = sample_non_black(&s.bgra);
    if total == 0 || nb == 0 {
        return Err("Captured frame is empty or completely black".into());
    }

    let full_rect = s.capture.display.rect;
    let crop = p.region.unwrap_or(full_rect);
    if crop.width == 0 || crop.height == 0 || full_rect.intersection(crop) != Some(crop) {
        return Err("Region must be non-empty and inside the selected monitor".into());
    }

    let hash = fnv1a_bgra_region(&s.bgra, full_rect, crop);
    if p.last_hash.as_deref() == Some(hash.as_str()) {
        return Ok(WarmShotResult {
            origin_x: crop.x,
            origin_y: crop.y,
            orig_w: crop.width,
            orig_h: crop.height,
            out_w: crop.width,
            out_h: crop.height,
            display_id: p.display_id,
            backend: s.capture.backend_name(),
            hash,
            unchanged: true,
            jpeg_bytes: Vec::new(),
            png_path: None,
            capture_ms,
            resize_ms: 0.0,
            encode_ms: 0.0,
            b64_ms: 0.0,
        });
    }

    if p.full_resolution {
        let t_enc = Instant::now();
        let path = save_bgra_region_png(&s.bgra, full_rect, crop)?;
        let encode_ms = t_enc.elapsed().as_secs_f64() * 1000.0;
        return Ok(WarmShotResult {
            origin_x: crop.x,
            origin_y: crop.y,
            orig_w: crop.width,
            orig_h: crop.height,
            out_w: crop.width,
            out_h: crop.height,
            display_id: p.display_id,
            backend: s.capture.backend_name(),
            hash,
            unchanged: false,
            jpeg_bytes: Vec::new(),
            png_path: Some(path),
            capture_ms,
            resize_ms: 0.0,
            encode_ms,
            b64_ms: 0.0,
        });
    }

    // Fast direct BGRA -> RGB crop + nearest/bilinear resize into reused buffer (zero extra clones).
    let t_rs = Instant::now();
    let max_edge = p.max_edge.max(16);
    let long = crop.width.max(crop.height);
    let (out_w, out_h) = if long > max_edge {
        let scale = max_edge as f64 / long as f64;
        (
            ((crop.width as f64 * scale).round() as u32).max(1),
            ((crop.height as f64 * scale).round() as u32).max(1),
        )
    } else {
        (crop.width, crop.height)
    };
    crop_resize_bgra_to_rgb(&s.bgra, full_rect, crop, out_w, out_h, &mut s.rgb_buf);
    let resize_ms = t_rs.elapsed().as_secs_f64() * 1000.0;

    let t_enc = Instant::now();
    let jpeg_bytes = wic_jpeg::encode_bgr24_jpeg(&s.rgb_buf, out_w, out_h, p.jpeg_quality)
        .map_err(|e| format!("WIC JPEG encode failed: {e}"))?;
    let encode_ms = t_enc.elapsed().as_secs_f64() * 1000.0;

    Ok(WarmShotResult {
        origin_x: crop.x,
        origin_y: crop.y,
        orig_w: crop.width,
        orig_h: crop.height,
        out_w,
        out_h,
        display_id: p.display_id,
        backend: s.capture.backend_name(),
        hash,
        unchanged: false,
        jpeg_bytes,
        png_path: None,
        capture_ms,
        resize_ms,
        encode_ms,
        b64_ms: 0.0,
    })
}

/// Fast strided FNV-1a hash directly over a BGRA region (covers every row, sub-ms).
fn fnv1a_bgra_region(bgra: &[u8], full: Rect, crop: Rect) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    let fw = full.width as usize;
    let sx = (crop.x - full.x).max(0) as usize;
    let sy = (crop.y - full.y).max(0) as usize;
    let rw = crop.width as usize;
    let rh = crop.height as usize;
    let x_step = (rw / 256).max(1);
    let y_step = (rh / 128).max(1);
    let mut y = 0;
    while y < rh {
        let row_off = (sy + y) * fw + sx;
        let mut x = 0;
        while x < rw {
            let off = (row_off + x) * 4;
            if off + 2 < bgra.len() {
                let px = (bgra[off] as u64)
                    | ((bgra[off + 1] as u64) << 8)
                    | ((bgra[off + 2] as u64) << 16);
                h ^= px;
                h = h.wrapping_mul(0x100000001b3);
            }
            x += x_step;
        }
        y += y_step;
    }
    format!("{h:016x}")
}

/// Direct BGRA crop + fast nearest-neighbor resize into a preallocated BGR24 buffer (no R/B swap).
fn crop_resize_bgra_to_rgb(
    bgra: &[u8],
    full: Rect,
    crop: Rect,
    out_w: u32,
    out_h: u32,
    dst: &mut Vec<u8>,
) {
    let ow = out_w as usize;
    let oh = out_h as usize;
    dst.resize(ow * oh * 3, 0);
    let fw = full.width as usize;
    let sx = (crop.x - full.x).max(0) as usize;
    let sy = (crop.y - full.y).max(0) as usize;
    let cw = crop.width as usize;
    let ch = crop.height as usize;

    if ow == cw && oh == ch {
        for y in 0..oh {
            let src_row = ((sy + y) * fw + sx) * 4;
            let dst_row = y * ow * 3;
            let sp = &bgra[src_row..src_row + ow * 4];
            let dp = &mut dst[dst_row..dst_row + ow * 3];
            for x in 0..ow {
                let s = x * 4;
                let d = x * 3;
                dp[d] = sp[s];
                dp[d + 1] = sp[s + 1];
                dp[d + 2] = sp[s + 2];
            }
        }
        return;
    }

    for y in 0..oh {
        let src_y = sy + (y * ch) / oh;
        let src_row = src_y * fw + sx;
        let dst_row = y * ow * 3;
        let dp = &mut dst[dst_row..dst_row + ow * 3];
        for x in 0..ow {
            let src_x = (x * cw) / ow;
            let s = (src_row + src_x) * 4;
            let d = x * 3;
            dp[d] = bgra[s];
            dp[d + 1] = bgra[s + 1];
            dp[d + 2] = bgra[s + 2];
        }
    }
}

fn save_bgra_region_png(bgra: &[u8], full: Rect, crop: Rect) -> Result<PathBuf, String> {
    let fw = full.width as usize;
    let sx = (crop.x - full.x).max(0) as usize;
    let sy = (crop.y - full.y).max(0) as usize;
    let cw = crop.width as usize;
    let ch = crop.height as usize;
    let mut rgb = Vec::with_capacity(cw * ch * 3);
    for y in 0..ch {
        let src_row = ((sy + y) * fw + sx) * 4;
        for x in 0..cw {
            let s = src_row + x * 4;
            rgb.push(bgra[s + 2]);
            rgb.push(bgra[s + 1]);
            rgb.push(bgra[s]);
        }
    }
    let ts = fastshot_capture_core::now_ms();
    let path = std::env::temp_dir().join(format!("fastshot-ai-{ts}.png"));
    let mut out = Cursor::new(Vec::new());
    let enc = PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Sub);
    enc.write_image(&rgb, crop.width, crop.height, ColorType::Rgb8.into())
        .map_err(|e| format!("PNG encode failed: {e}"))?;
    std::fs::write(&path, out.into_inner()).map_err(|e| format!("Write PNG failed: {e}"))?;
    Ok(path)
}

fn rgba_to_bgra_in_place(buf: &mut [u8]) {
    for px in buf.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
}

struct WatchSession {
    stop: Arc<AtomicBool>,
    last_polled: Arc<Mutex<Instant>>,
    frames: Arc<Mutex<VecDeque<EncodedShot>>>,
}

#[derive(Clone)]
struct Server {
    tool_router: ToolRouter<Self>,
    engine: CaptureEngine,
    watches: Arc<Mutex<HashMap<String, WatchSession>>>,
    force_gdi: bool,
}

impl Server {
    fn new(force_gdi: bool) -> Self {
        Self {
            tool_router: Self::tool_router(),
            engine: CaptureEngine::new(force_gdi),
            watches: Arc::new(Mutex::new(HashMap::new())),
            force_gdi,
        }
    }

    fn stop_all_watches(&self) {
        if let Ok(mut map) = self.watches.lock() {
            for (_, w) in map.drain() {
                w.stop.store(true, Ordering::Release);
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop_all_watches();
    }
}

#[tool_router]
impl Server {
    #[tool(description = "List active monitors with physical pixel coordinates")]
    fn list_monitors(&self) -> CallToolResult {
        match list_displays() {
            Ok(v) => CallToolResult::success(vec![ContentBlock::text(
                serde_json::to_string(&v).unwrap_or_default(),
            )]),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("{e:#}"))]),
        }
    }

    #[tool(description = "List visible windows and their physical bounds")]
    fn list_windows(&self) -> CallToolResult {
        match list_windows() {
            Ok(v) => CallToolResult::success(vec![ContentBlock::text(
                serde_json::to_string(&v).unwrap_or_default(),
            )]),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("{e:#}"))]),
        }
    }

    #[tool(
        description = "Capture a monitor, window, or physical region. Returns MCP JPEG image (default q80, max_edge 1568) with original size, origin, scale factor, and hash. Set full_resolution=true to save PNG to disk. Pass last_hash to receive 'unchanged' when identical."
    )]
    fn screenshot(&self, Parameters(args): Parameters<ScreenshotArgs>) -> CallToolResult {
        let res = (|| -> Result<CallToolResult, String> {
            let max_edge = args.max_edge.unwrap_or(1568);
            let quality = args.jpeg_quality.unwrap_or(80);
            let full_res = args.full_resolution.unwrap_or(false);
            let region = args.region.map(Into::<Rect>::into);

            // Window path (on-demand)
            if let Some(wid) = args.window_id.as_deref() {
                let t0 = Instant::now();
                let (frame, did) = capture_window(wid).map_err(|e| format!("{e:#}"))?;
                let capture_ms = t0.elapsed().as_secs_f64() * 1000.0;
                let mut bgra = frame.rgba.to_vec();
                rgba_to_bgra_in_place(&mut bgra);
                let (nb, total) = sample_non_black(&bgra);
                if total == 0 || nb == 0 {
                    return Err("Window frame is empty or black".into());
                }
                let crop = region.unwrap_or(frame.rect);
                if frame.rect.intersection(crop) != Some(crop) {
                    return Err("Region outside window bounds".into());
                }
                let hash = fnv1a_bgra_region(&bgra, frame.rect, crop);
                if args.last_hash.as_deref() == Some(hash.as_str()) {
                    return Ok(CallToolResult::success(vec![ContentBlock::text(
                        serde_json::json!({"status":"unchanged","hash":hash}).to_string(),
                    )]));
                }
                if full_res {
                    let path = save_bgra_region_png(&bgra, frame.rect, crop)?;
                    return Ok(CallToolResult::success(vec![ContentBlock::text(
                        serde_json::json!({
                            "path": path.display().to_string(),
                            "format": "png",
                            "backend": "GDI window",
                            "hash": hash,
                            "display_id": did,
                            "origin_x": crop.x,
                            "origin_y": crop.y,
                            "original_width": crop.width,
                            "original_height": crop.height,
                            "image_width": crop.width,
                            "image_height": crop.height,
                            "scale_x": 1.0,
                            "scale_y": 1.0
                        })
                        .to_string(),
                    )]));
                }
                let long = crop.width.max(crop.height);
                let (ow, oh) = if long > max_edge {
                    let s = max_edge as f64 / long as f64;
                    (((crop.width as f64 * s).round() as u32).max(1), ((crop.height as f64 * s).round() as u32).max(1))
                } else {
                    (crop.width, crop.height)
                };
                let mut rgb = Vec::new();
                crop_resize_bgra_to_rgb(&bgra, frame.rect, crop, ow, oh, &mut rgb);
                let jpeg_bytes = wic_jpeg::encode_bgr24_jpeg(&rgb, ow, oh, quality)
                    .map_err(|e| format!("WIC JPEG encode failed: {e}"))?;
                let b64 = STANDARD.encode(jpeg_bytes);
                let meta = serde_json::json!({
                    "backend": "GDI window",
                    "hash": hash,
                    "display_id": did,
                    "origin_x": crop.x,
                    "origin_y": crop.y,
                    "original_width": crop.width,
                    "original_height": crop.height,
                    "image_width": ow,
                    "image_height": oh,
                    "scale_x": crop.width as f64 / ow as f64,
                    "scale_y": crop.height as f64 / oh as f64,
                    "mapping": "screen_xy = origin_xy + image_xy * scale_xy",
                    "timing_ms": { "capture": capture_ms }
                });
                return Ok(CallToolResult::success(vec![
                    ContentBlock::text(meta.to_string()),
                    ContentBlock::image(b64, "image/jpeg"),
                ]));
            }

            // Warm monitor/region path
            let did = args.display_id.unwrap_or(0);
            let (dummy_tx, _) = mpsc::channel();
            let mut shot = self.engine.grab(WarmCaptureRequest {
                display_id: did,
                region,
                max_edge,
                jpeg_quality: quality,
                full_resolution: full_res,
                last_hash: args.last_hash,
                reply: dummy_tx,
            })?;

            if shot.unchanged {
                return Ok(CallToolResult::success(vec![ContentBlock::text(
                    serde_json::json!({
                        "status": "unchanged",
                        "hash": shot.hash,
                        "display_id": shot.display_id,
                        "origin_x": shot.origin_x,
                        "origin_y": shot.origin_y,
                        "original_width": shot.orig_w,
                        "original_height": shot.orig_h
                    })
                    .to_string(),
                )]));
            }

            if let Some(path) = shot.png_path {
                return Ok(CallToolResult::success(vec![ContentBlock::text(
                    serde_json::json!({
                        "path": path.display().to_string(),
                        "format": "png",
                        "backend": shot.backend,
                        "hash": shot.hash,
                        "display_id": shot.display_id,
                        "origin_x": shot.origin_x,
                        "origin_y": shot.origin_y,
                        "original_width": shot.orig_w,
                        "original_height": shot.orig_h,
                        "image_width": shot.orig_w,
                        "image_height": shot.orig_h,
                        "scale_x": 1.0,
                        "scale_y": 1.0
                    })
                    .to_string(),
                )]));
            }

            let t_b64 = Instant::now();
            let b64 = STANDARD.encode(&shot.jpeg_bytes);
            shot.b64_ms = t_b64.elapsed().as_secs_f64() * 1000.0;

            let mut meta = serde_json::json!({
                "backend": shot.backend,
                "hash": shot.hash,
                "display_id": shot.display_id,
                "origin_x": shot.origin_x,
                "origin_y": shot.origin_y,
                "original_width": shot.orig_w,
                "original_height": shot.orig_h,
                "image_width": shot.out_w,
                "image_height": shot.out_h,
                "scale_x": shot.orig_w as f64 / shot.out_w as f64,
                "scale_y": shot.orig_h as f64 / shot.out_h as f64,
                "mapping": "screen_xy = origin_xy + image_xy * scale_xy"
            });
            if args.debug_timing.unwrap_or(false) {
                meta["timing_ms"] = serde_json::json!({
                    "capture": (shot.capture_ms * 100.0).round() / 100.0,
                    "resize": (shot.resize_ms * 100.0).round() / 100.0,
                    "jpeg": (shot.encode_ms * 100.0).round() / 100.0,
                    "base64": (shot.b64_ms * 100.0).round() / 100.0,
                    "total": ((shot.capture_ms + shot.resize_ms + shot.encode_ms + shot.b64_ms) * 100.0).round() / 100.0
                });
            }
            Ok(CallToolResult::success(vec![
                ContentBlock::text(meta.to_string()),
                ContentBlock::image(b64, "image/jpeg"),
            ]))
        })();
        res.unwrap_or_else(|e| CallToolResult::error(vec![ContentBlock::text(e)]))
    }

    #[tool(
        description = "Start live in-memory watching of a monitor, window, or region (fps 1..=5, max_edge default 800). Keeps max 8 frames, auto-stops after 60s without watch_frames calls. Returns session_id."
    )]
    fn watch_start(&self, Parameters(args): Parameters<WatchStartArgs>) -> CallToolResult {
        let fps = args.fps.unwrap_or(2).clamp(1, 5);
        let max_edge = args.max_edge.unwrap_or(800).clamp(64, 2560);
        let quality = args.jpeg_quality.unwrap_or(75).clamp(20, 95);
        let display_id = args.display_id.unwrap_or(0);
        let window_id = args.window_id.clone();
        let region = args.region.map(Into::<Rect>::into);
        let _force_gdi = self.force_gdi;

        let sid = format!("w-{}", fastshot_capture_core::now_ms());
        let stop = Arc::new(AtomicBool::new(false));
        let last_polled = Arc::new(Mutex::new(Instant::now()));
        let frames = Arc::new(Mutex::new(VecDeque::with_capacity(WATCH_MAX_BUFFER)));

        let t_stop = stop.clone();
        let t_polled = last_polled.clone();
        let t_frames = frames.clone();
        let t_engine = self.engine.clone();
        let interval = Duration::from_millis(1000 / fps as u64);

        thread::spawn(move || {
            let mut last_hash = String::new();

            while !t_stop.load(Ordering::Acquire) {
                if let Ok(lp) = t_polled.lock() {
                    if lp.elapsed() >= WATCH_IDLE_TIMEOUT {
                        eprintln!("[fastshot-ai] watch session timed out after 60s idle");
                        break;
                    }
                }
                let tick_start = Instant::now();

                let shot_opt: Option<(Vec<u8>, serde_json::Value, String, u64)> =
                    if let Some(wid) = window_id.as_deref() {
                        match capture_window(wid) {
                            Ok((f, did)) => {
                                let mut b = f.rgba.to_vec();
                                rgba_to_bgra_in_place(&mut b);
                                let c = region.unwrap_or(f.rect);
                                if f.rect.intersection(c) == Some(c) {
                                    let (nb, tot) = sample_non_black(&b);
                                    if tot > 0 && nb > 0 {
                                        let hash = fnv1a_bgra_region(&b, f.rect, c);
                                        if hash != last_hash {
                                            let long = c.width.max(c.height);
                                            let (ow, oh) = if long > max_edge {
                                                let s = max_edge as f64 / long as f64;
                                                (((c.width as f64 * s).round() as u32).max(1), ((c.height as f64 * s).round() as u32).max(1))
                                            } else { (c.width, c.height) };
                                            let mut bgr = Vec::new();
                                            crop_resize_bgra_to_rgb(&b, f.rect, c, ow, oh, &mut bgr);
                                            if let Ok(jpg) = wic_jpeg::encode_bgr24_jpeg(&bgr, ow, oh, quality) {
                                                let ts = fastshot_capture_core::now_ms();
                                                let meta = serde_json::json!({
                                                    "timestamp_ms": ts, "hash": hash, "backend": "GDI window",
                                                    "display_id": did, "origin_x": c.x, "origin_y": c.y,
                                                    "original_width": c.width, "original_height": c.height,
                                                    "image_width": ow, "image_height": oh
                                                });
                                                Some((jpg, meta, hash, ts))
                                            } else { None }
                                        } else { None }
                                    } else { None }
                                } else { None }
                            }
                            Err(_) => {
                                eprintln!("[fastshot-ai] watched window closed, stopping");
                                break;
                            }
                        }
                    } else {
                        // Reuse the SINGLE warm CaptureEngine (no second DXGI duplication -> no 0x80070057!)
                        let (dummy_tx, _) = mpsc::channel();
                        match t_engine.grab(WarmCaptureRequest {
                            display_id,
                            region,
                            max_edge,
                            jpeg_quality: quality,
                            full_resolution: false,
                            last_hash: if last_hash.is_empty() { None } else { Some(last_hash.clone()) },
                            reply: dummy_tx,
                        }) {
                            Ok(shot) if !shot.unchanged => {
                                let ts = fastshot_capture_core::now_ms();
                                let meta = serde_json::json!({
                                    "timestamp_ms": ts, "hash": shot.hash, "backend": shot.backend,
                                    "display_id": shot.display_id, "origin_x": shot.origin_x, "origin_y": shot.origin_y,
                                    "original_width": shot.orig_w, "original_height": shot.orig_h,
                                    "image_width": shot.out_w, "image_height": shot.out_h
                                });
                                Some((shot.jpeg_bytes, meta, shot.hash, ts))
                            }
                            _ => None,
                        }
                    };

                if let Some((jpeg_bytes, meta, hash, ts)) = shot_opt {
                    last_hash = hash.clone();
                    let item = EncodedShot {
                        meta,
                        jpeg_b64: STANDARD.encode(&jpeg_bytes),
                        hash,
                        timestamp_ms: ts,
                    };
                    if let Ok(mut q) = t_frames.lock() {
                        if q.len() >= WATCH_MAX_BUFFER {
                            q.pop_front();
                        }
                        q.push_back(item);
                    }
                }

                let spent = tick_start.elapsed();
                if spent < interval {
                    thread::sleep(interval - spent);
                }
            }
            t_stop.store(true, Ordering::Release);
            if let Ok(mut q) = t_frames.lock() {
                q.clear();
            }
        });

        if let Ok(mut map) = self.watches.lock() {
            map.insert(
                sid.clone(),
                WatchSession {
                    stop,
                    last_polled,
                    frames,
                },
            );
        }
        CallToolResult::success(vec![ContentBlock::text(
            serde_json::json!({
                "session_id": sid,
                "fps": fps,
                "max_edge": max_edge,
                "idle_timeout_sec": WATCH_IDLE_TIMEOUT.as_secs()
            })
            .to_string(),
        )])
    }

    #[tool(
        description = "Return changed frames since the last watch_frames call (latest only by default, max 4). Sends no image if nothing changed."
    )]
    fn watch_frames(&self, Parameters(args): Parameters<WatchFramesArgs>) -> CallToolResult {
        let map = match self.watches.lock() {
            Ok(m) => m,
            Err(e) => return CallToolResult::error(vec![ContentBlock::text(e.to_string())]),
        };
        let Some(ws) = map.get(&args.session_id) else {
            return CallToolResult::error(vec![ContentBlock::text(
                "Unknown or expired watch session_id",
            )]);
        };
        if let Ok(mut lp) = ws.last_polled.lock() {
            *lp = Instant::now();
        }
        let mut q = match ws.frames.lock() {
            Ok(q) => q,
            Err(e) => return CallToolResult::error(vec![ContentBlock::text(e.to_string())]),
        };
        if q.is_empty() {
            return CallToolResult::success(vec![ContentBlock::text(
                serde_json::json!({"status":"unchanged","frames":0}).to_string(),
            )]);
        }
        let latest_only = args.latest_only.unwrap_or(true);
        let picked: Vec<EncodedShot> = if latest_only {
            let last = q.pop_back().unwrap();
            q.clear();
            vec![last]
        } else {
            let take_n = q.len().min(4);
            let skip = q.len().saturating_sub(take_n);
            for _ in 0..skip {
                q.pop_front();
            }
            q.drain(..).collect()
        };
        let mut content = Vec::with_capacity(picked.len() * 2);
        for f in picked {
            let _ = (&f.hash, f.timestamp_ms);
            content.push(ContentBlock::text(f.meta.to_string()));
            content.push(ContentBlock::image(f.jpeg_b64, "image/jpeg"));
        }
        CallToolResult::success(content)
    }

    #[tool(description = "Stop a live watch session and release its capture resources")]
    fn watch_stop(&self, Parameters(args): Parameters<WatchStopArgs>) -> CallToolResult {
        if let Ok(mut map) = self.watches.lock() {
            if let Some(ws) = map.remove(&args.session_id) {
                ws.stop.store(true, Ordering::Release);
                return CallToolResult::success(vec![ContentBlock::text(
                    serde_json::json!({"status":"stopped","session_id":args.session_id})
                        .to_string(),
                )]);
            }
        }
        CallToolResult::success(vec![ContentBlock::text(
            serde_json::json!({"status":"not_found","session_id":args.session_id}).to_string(),
        )])
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    enable_dpi_awareness();
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--diag") {
        let caps = probe_capabilities();
        println!("{}", serde_json::to_string_pretty(&caps)?);
        return Ok(());
    }
    let force_gdi = args.iter().any(|a| a == "--force-gdi");
    eprintln!("[fastshot-ai] starting stdio MCP server (force_gdi={force_gdi})");
    let server = Server::new(force_gdi);
    let stop_handle = server.clone();
    let service = server.serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    stop_handle.stop_all_watches();
    Ok(())
}
