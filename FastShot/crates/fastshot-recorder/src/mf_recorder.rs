//! Media Foundation Sink Writer H.264 + optional AAC fragmented MP4 recorder.
//! - Hardware transforms enabled when available; falls back automatically to software H.264 MFT.
//! - Fixed 3-frame pool between capture and encode threads (drops late frames, never grows queue).
//! - Single monotonic clock (Instant/QPC) with pause/resume time subtraction.
//! - Rounds dimensions down to even numbers for NV12 compatibility.
use anyhow::{bail, ensure, Context, Result};
use fastshot_capture_core::{logger, Capture, Rect};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const STATE_RUNNING: u8 = 0;
const STATE_PAUSED: u8 = 1;
const STATE_STOPPING: u8 = 2;

const FRAME_POOL_SIZE: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioMode {
    None,
    System,
    Mic,
    Both,
}

#[derive(Clone, Debug)]
pub struct MfRecordingOptions {
    pub display_id: usize,
    pub region: Option<Rect>,
    pub fps: u32,
    pub bitrate: u32,
    pub path: PathBuf,
    pub force_gdi: bool,
    pub force_sw_encoder: bool,
    pub audio_mode: AudioMode,
}

#[derive(Clone, Debug, Default)]
pub struct MfRecordingStats {
    pub written_frames: u64,
    pub dropped_frames: u64,
    pub elapsed_ms: u64,
    pub encoder_kind: String,
    pub capture_backend: String,
    pub output_path: PathBuf,
    pub warning: Option<String>,
}

/// Shared bounded 3-slot frame ring between capture thread and encode thread.
struct FrameSlot {
    bgra: Vec<u8>,
    timestamp_hns: i64,
    duration_hns: i64,
}

struct BoundedPool {
    ready: Vec<FrameSlot>,
    free: Vec<Vec<u8>>,
    closed: bool,
}

impl BoundedPool {
    fn new(slots: usize, buf_len: usize) -> Self {
        let mut free = Vec::with_capacity(slots);
        for _ in 0..slots {
            free.push(vec![0u8; buf_len]);
        }
        Self {
            ready: Vec::with_capacity(slots),
            free,
            closed: false,
        }
    }
}

/// Fast tightly-packed top-down BGRA8 -> NV12 (BT.601 studio range) for even (w, h).
/// Uses unchecked row slices and single-pass Y+UV computation to cut conversion time significantly.
pub fn bgra_to_nv12(bgra: &[u8], w: usize, h: usize, nv12: &mut [u8]) {
    let y_size = w * h;
    let stride = w * 4;
    debug_assert!(w % 2 == 0 && h % 2 == 0);
    debug_assert!(bgra.len() >= y_size * 4);
    debug_assert!(nv12.len() >= y_size + y_size / 2);

    let (y_plane, uv_plane) = nv12.split_at_mut(y_size);
    let mut uv_off = 0usize;
    let mut y = 0usize;
    while y < h {
        let r0 = &bgra[y * stride..(y + 1) * stride];
        let r1 = &bgra[(y + 1) * stride..(y + 2) * stride];
        let (y0, y1) = y_plane[y * w..(y + 2) * w].split_at_mut(w);
        let mut x = 0usize;
        while x < w {
            let i = x * 4;
            let b0 = r0[i] as i32;
            let g0 = r0[i + 1] as i32;
            let r_0 = r0[i + 2] as i32;
            let b1 = r0[i + 4] as i32;
            let g1 = r0[i + 5] as i32;
            let r_1 = r0[i + 6] as i32;
            let b2 = r1[i] as i32;
            let g2 = r1[i + 1] as i32;
            let r_2 = r1[i + 2] as i32;
            let b3 = r1[i + 4] as i32;
            let g3 = r1[i + 5] as i32;
            let r_3 = r1[i + 6] as i32;

            y0[x] = (((66 * r_0 + 129 * g0 + 25 * b0 + 128) >> 8) + 16) as u8;
            y0[x + 1] = (((66 * r_1 + 129 * g1 + 25 * b1 + 128) >> 8) + 16) as u8;
            y1[x] = (((66 * r_2 + 129 * g2 + 25 * b2 + 128) >> 8) + 16) as u8;
            y1[x + 1] = (((66 * r_3 + 129 * g3 + 25 * b3 + 128) >> 8) + 16) as u8;

            let b = (b0 + b1 + b2 + b3) >> 2;
            let g = (g0 + g1 + g2 + g3) >> 2;
            let r = (r_0 + r_1 + r_2 + r_3) >> 2;
            uv_plane[uv_off] = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128) as u8;
            uv_plane[uv_off + 1] = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128) as u8;
            uv_off += 2;
            x += 2;
        }
        y += 2;
    }
}

/// Crop `region` (with even w,h) from a full display BGRA buffer.
fn crop_bgra(full: &[u8], full_w: u32, full_x: i32, full_y: i32, r: Rect, dst: &mut [u8]) {
    let sx = (r.x - full_x).max(0) as usize;
    let sy = (r.y - full_y).max(0) as usize;
    let rw = r.width as usize;
    let rh = r.height as usize;
    let fw = full_w as usize;
    for y in 0..rh {
        let s = ((sy + y) * fw + sx) * 4;
        let d = y * rw * 4;
        if s + rw * 4 <= full.len() && d + rw * 4 <= dst.len() {
            dst[d..d + rw * 4].copy_from_slice(&full[s..s + rw * 4]);
        }
    }
}

#[cfg(feature = "mf-probe")]
mod mf_sink {
    use super::*;
    use windows::core::{GUID, PCWSTR};
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED,
    };

    // {12E53D1A-2A1B-4C4D-9B7A-1A2B3C4D5E6F} placeholder avoided — use official MF constants.
    pub struct MfSession {
        writer: IMFSinkWriter,
        video_stream: u32,
        audio_stream: Option<u32>,
        pub encoder_kind: String,
        nv12: Vec<u8>,
        width: u32,
        height: u32,
    }

    unsafe impl Send for MfSession {}

    impl MfSession {
        pub fn create(
            path: &Path,
            width: u32,
            height: u32,
            fps: u32,
            bitrate: u32,
            force_sw: bool,
            enable_audio: bool,
        ) -> Result<Self> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup failed")?;

                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let wide: Vec<u16> = path
                    .as_os_str()
                    .to_string_lossy()
                    .encode_utf16()
                    .chain(Some(0))
                    .collect();

                let mut last_err = None;
                let attempts: &[bool] = if force_sw { &[false] } else { &[true, false] };
                for &try_hw in attempts {
                    let attrs: IMFAttributes = {
                        let mut a = None;
                        MFCreateAttributes(&mut a, 4)?;
                        let a = a.context("MFCreateAttributes returned null")?;
                        a.SetGUID(
                            &MF_TRANSCODE_CONTAINERTYPE,
                            &MFTranscodeContainerType_FMPEG4,
                        )
                        .ok();
                        a.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, u32::from(try_hw))
                            .ok();
                        a.SetUINT32(&MF_LOW_LATENCY, 1).ok();
                        a
                    };

                    let writer = match MFCreateSinkWriterFromURL(
                        PCWSTR(wide.as_ptr()),
                        None,
                        &attrs,
                    ) {
                        Ok(w) => w,
                        Err(e) => {
                            last_err = Some(anyhow::anyhow!(
                                "MFCreateSinkWriterFromURL (hw={try_hw}): {e}"
                            ));
                            continue;
                        }
                    };

                    let out_mt = MFCreateMediaType()?;
                    out_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                    out_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
                    out_mt.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
                    out_mt.SetUINT32(
                        &MF_MT_INTERLACE_MODE,
                        MFVideoInterlace_Progressive.0 as u32,
                    )?;
                    out_mt.SetUINT64(
                        &MF_MT_FRAME_SIZE,
                        ((width as u64) << 32) | (height as u64),
                    )?;
                    out_mt.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1)?;
                    out_mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
                    let _ = out_mt.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32);

                    let video_stream = match writer.AddStream(&out_mt) {
                        Ok(idx) => idx,
                        Err(e) => {
                            last_err = Some(anyhow::anyhow!("AddStream (hw={try_hw}): {e}"));
                            continue;
                        }
                    };

                    let in_mt = MFCreateMediaType()?;
                    in_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                    in_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                    in_mt.SetUINT32(
                        &MF_MT_INTERLACE_MODE,
                        MFVideoInterlace_Progressive.0 as u32,
                    )?;
                    in_mt.SetUINT64(
                        &MF_MT_FRAME_SIZE,
                        ((width as u64) << 32) | (height as u64),
                    )?;
                    in_mt.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1)?;
                    in_mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;

                    if let Err(e) = writer.SetInputMediaType(video_stream, &in_mt, None) {
                        last_err = Some(anyhow::anyhow!("SetInputMediaType (hw={try_hw}): {e}"));
                        continue;
                    }

                    // Optional 48 kHz stereo AAC audio stream
                    let mut audio_stream: Option<u32> = None;
                    if enable_audio {
                        let a_out = MFCreateMediaType()?;
                        a_out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                        a_out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
                        a_out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                        a_out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)?;
                        a_out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
                        a_out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000)?; // 192 kbps
                        match writer.AddStream(&a_out) {
                            Ok(idx) => {
                                let a_in = MFCreateMediaType()?;
                                a_in.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                                a_in.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
                                a_in.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                                a_in.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)?;
                                a_in.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
                                a_in.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
                                a_in.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 48_000 * 4)?;
                                if let Err(e) = writer.SetInputMediaType(idx, &a_in, None) {
                                    logger::log_error(&format!("AAC input type failed (continuing video-only): {e}"));
                                } else {
                                    audio_stream = Some(idx);
                                }
                            }
                            Err(e) => {
                                logger::log_error(&format!("AddStream(AAC) failed (continuing video-only): {e}"));
                            }
                        }
                    }

                    if let Err(e) = writer.BeginWriting() {
                        last_err = Some(anyhow::anyhow!("BeginWriting (hw={try_hw}): {e}"));
                        continue;
                    }

                    let kind = if try_hw {
                        "Hardware H.264 (MF)".to_string()
                    } else {
                        "Software H.264 (MF)".to_string()
                    };
                    logger::log_info(&format!(
                        "MF Sink Writer started: {kind}, {width}x{height}@{fps} {bitrate}bps audio={} -> {}",
                        audio_stream.is_some(),
                        path.display()
                    ));
                    return Ok(Self {
                        writer,
                        video_stream,
                        audio_stream,
                        encoder_kind: kind,
                        nv12: vec![0u8; (width as usize * height as usize * 3) / 2],
                        width,
                        height,
                    });
                }
                let _ = MFShutdown();
                CoUninitialize();
                Err(last_err.unwrap_or_else(|| anyhow::anyhow!("No working H.264 encoder found")))
            }
        }

        pub fn has_audio(&self) -> bool {
            self.audio_stream.is_some()
        }

        pub fn write_pcm(&mut self, pcm_bytes: &[u8], ts_hns: i64, dur_hns: i64) -> Result<()> {
            let Some(astream) = self.audio_stream else {
                return Ok(());
            };
            unsafe {
                let len = pcm_bytes.len() as u32;
                let buf = MFCreateMemoryBuffer(len)?;
                let mut ptr: *mut u8 = std::ptr::null_mut();
                buf.Lock(&mut ptr, None, None)?;
                std::ptr::copy_nonoverlapping(pcm_bytes.as_ptr(), ptr, pcm_bytes.len());
                buf.Unlock()?;
                buf.SetCurrentLength(len)?;

                let sample = MFCreateSample()?;
                sample.AddBuffer(&buf)?;
                sample.SetSampleTime(ts_hns)?;
                sample.SetSampleDuration(dur_hns)?;
                self.writer
                    .WriteSample(astream, &sample)
                    .context("IMFSinkWriter::WriteSample(audio) failed")?;
            }
            Ok(())
        }

        pub fn write_bgra(&mut self, bgra: &[u8], ts_hns: i64, dur_hns: i64) -> Result<(f64, f64)> {
            let t0 = Instant::now();
            bgra_to_nv12(
                bgra,
                self.width as usize,
                self.height as usize,
                &mut self.nv12,
            );
            let nv12_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let t1 = Instant::now();
            unsafe {
                let len = self.nv12.len() as u32;
                let buf = MFCreateMemoryBuffer(len)?;
                let mut ptr: *mut u8 = std::ptr::null_mut();
                buf.Lock(&mut ptr, None, None)?;
                std::ptr::copy_nonoverlapping(self.nv12.as_ptr(), ptr, self.nv12.len());
                buf.Unlock()?;
                buf.SetCurrentLength(len)?;

                let sample = MFCreateSample()?;
                sample.AddBuffer(&buf)?;
                sample.SetSampleTime(ts_hns)?;
                sample.SetSampleDuration(dur_hns)?;
                self.writer
                    .WriteSample(self.video_stream, &sample)
                    .context("IMFSinkWriter::WriteSample failed")?;
            }
            let write_ms = t1.elapsed().as_secs_f64() * 1000.0;
            Ok((nv12_ms, write_ms))
        }

        pub fn finalize(self) -> Result<()> {
            unsafe {
                let r = self.writer.Finalize().context("IMFSinkWriter::Finalize failed");
                drop(self.writer);
                let _ = MFShutdown();
                CoUninitialize();
                r
            }
        }
    }

    #[allow(dead_code)]
    fn _unused_guid(_: GUID) {}
}

#[cfg(feature = "mf-probe")]
pub struct MfRecorder {
    state: Arc<AtomicU8>,
    written: Arc<AtomicU64>,
    dropped: Arc<AtomicU64>,
    mic_muted: Arc<AtomicBool>,
    encoder_kind: String,
    capture_backend: String,
    thread: Option<JoinHandle<Result<MfRecordingStats>>>,
}

#[cfg(feature = "mf-probe")]
impl MfRecorder {
    pub fn start(opts: MfRecordingOptions) -> Result<Self> {
        ensure!(
            [15, 24, 30, 60].contains(&opts.fps),
            "Unsupported FPS: {}",
            opts.fps
        );
        let state = Arc::new(AtomicU8::new(STATE_RUNNING));
        let written = Arc::new(AtomicU64::new(0));
        let dropped = Arc::new(AtomicU64::new(0));
        let mic_muted = Arc::new(AtomicBool::new(false));

        let (ready_tx, ready_rx) = mpsc::channel::<Result<(String, String)>>();
        let st = state.clone();
        let wr = written.clone();
        let dr = dropped.clone();
        let muted_flag = mic_muted.clone();

        let thread = thread::spawn(move || -> Result<MfRecordingStats> {
            let enable_audio = opts.audio_mode != AudioMode::None;
            let init = (|| -> Result<_> {
                let mut cap = Capture::open_with_options(opts.display_id, opts.force_gdi)?;
                let full_rect = cap.display.rect;
                let raw_rect = opts.region.unwrap_or(full_rect);
                let rect = raw_rect
                    .intersection(full_rect)
                    .context("Recording region outside monitor")?
                    .round_down_even();
                ensure!(
                    rect.width >= 16 && rect.height >= 16,
                    "Recording region too small ({}x{})",
                    rect.width,
                    rect.height
                );
                let session = mf_sink::MfSession::create(
                    &opts.path,
                    rect.width,
                    rect.height,
                    opts.fps,
                    opts.bitrate,
                    opts.force_sw_encoder,
                    enable_audio,
                )?;
                let mixer = if session.has_audio() {
                    let use_sys = matches!(opts.audio_mode, AudioMode::System | AudioMode::Both);
                    let use_mic = matches!(opts.audio_mode, AudioMode::Mic | AudioMode::Both);
                    match crate::wasapi_audio::WasapiMixer::start(use_sys, use_mic, muted_flag) {
                        Ok(m) => Some(m),
                        Err(e) => {
                            logger::log_error(&format!("WASAPI mixer init failed (video-only): {e:#}"));
                            None
                        }
                    }
                } else {
                    None
                };
                let enc_kind = session.encoder_kind.clone();
                let backend = cap.backend_name().to_string();
                Ok((cap, rect, session, mixer, enc_kind, backend))
            })();

            let (mut cap, rect, mut session, mut mixer, enc_kind, backend) = match init {
                Ok(v) => {
                    let _ = ready_tx.send(Ok((v.4.clone(), v.5.clone())));
                    v
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(anyhow::anyhow!("{e:#}")));
                    return Err(e);
                }
            };

            let frame_bytes = (rect.width as usize) * (rect.height as usize) * 4;
            let pool = Arc::new((
                Mutex::new(BoundedPool::new(FRAME_POOL_SIZE, frame_bytes)),
                Condvar::new(),
            ));

            // Encode thread (video + optional synchronized 48 kHz stereo AAC audio)
            let enc_pool = pool.clone();
            let enc_wr = wr.clone();
            let enc_fps = opts.fps;
            let enc_st = st.clone();
            let enc_thread = thread::spawn(move || -> Result<()> {
                let mut nv12_sum = 0.0f64;
                let mut write_sum = 0.0f64;
                let mut count = 0u64;
                let mut pcm_buf = Vec::with_capacity(48_000 / 10 * 4);
                let audio_chunk_frames = (48_000u32 / enc_fps.max(1)) as usize;
                let audio_dur_hns = ((audio_chunk_frames as u128 * 10_000_000u128) / 48_000u128) as i64;
                loop {
                    let is_paused = enc_st.load(Ordering::Acquire) == STATE_PAUSED;
                    if let Some(m) = mixer.as_ref() {
                        m.set_paused(is_paused);
                    }
                    let slot = {
                        let (lock, cv) = &*enc_pool;
                        let mut g = lock.lock().unwrap();
                        while g.ready.is_empty() && !g.closed {
                            g = cv.wait(g).unwrap();
                        }
                        if g.ready.is_empty() && g.closed {
                            break;
                        }
                        g.ready.remove(0)
                    };
                    if let Some(m) = mixer.as_mut() {
                        // Lock audio duration to the video frame's monotonic timestamp so dropped
                        // video frames never cause audio to lag behind wall-clock time.
                        let target_total_frames = ((slot.timestamp_hns.max(0) as u128 * 48_000u128) / 10_000_000u128) as usize;
                        let emitted = m.emitted_frames() as usize;
                        let needed = if target_total_frames > emitted {
                            (target_total_frames - emitted).min(48_000 / 2)
                        } else {
                            audio_chunk_frames
                        };
                        let dur_hns = ((needed as u128 * 10_000_000u128) / 48_000u128) as i64;
                        let a_ts = m.pull_pcm(needed, &mut pcm_buf);
                        if let Err(e) = session.write_pcm(&pcm_buf, a_ts, dur_hns) {
                            logger::log_error(&format!("MF audio write error: {e:#}"));
                        }
                    }
                    let res = session.write_bgra(&slot.bgra, slot.timestamp_hns, slot.duration_hns);
                    {
                        let (lock, cv) = &*enc_pool;
                        let mut g = lock.lock().unwrap();
                        g.free.push(slot.bgra);
                        cv.notify_one();
                    }
                    match res {
                        Ok((nm, wm)) => {
                            nv12_sum += nm;
                            write_sum += wm;
                            count += 1;
                        }
                        Err(e) => {
                            logger::log_error(&format!("MF write error: {e:#}"));
                            break;
                        }
                    }
                    enc_wr.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(m) = mixer {
                    m.stop();
                }
                if count > 0 {
                    logger::log_info(&format!(
                        "Encode avg over {count} frames: bgra_to_nv12={:.2}ms mf_write={:.2}ms",
                        nv12_sum / count as f64,
                        write_sum / count as f64
                    ));
                }
                session.finalize()
            });

            // Capture loop with single monotonic clock, 1ms Windows timer precision, and pause subtraction.
            #[link(name = "winmm")]
            extern "system" {
                fn timeBeginPeriod(uPeriod: u32) -> u32;
                fn timeEndPeriod(uPeriod: u32) -> u32;
            }
            struct TimerGuard;
            impl Drop for TimerGuard {
                fn drop(&mut self) {
                    unsafe { let _ = timeEndPeriod(1); }
                }
            }
            unsafe { let _ = timeBeginPeriod(1); }
            let _timer_guard = TimerGuard;

            let frame_interval = Duration::from_nanos(1_000_000_000u64 / opts.fps as u64);
            let dur_hns = (10_000_000u64 / opts.fps as u64) as i64;
            let start = Instant::now();
            let mut paused_total = Duration::ZERO;
            let mut pause_start: Option<Instant> = None;
            let mut next_tick = start;
            let mut full_bgra = Vec::new();
            let mut last_full = Vec::new();

            loop {
                let s = st.load(Ordering::Acquire);
                if s == STATE_STOPPING {
                    break;
                }
                if s == STATE_PAUSED {
                    if pause_start.is_none() {
                        pause_start = Some(Instant::now());
                    }
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }
                if let Some(ps) = pause_start.take() {
                    paused_total += ps.elapsed();
                    next_tick = Instant::now();
                }

                let now = Instant::now();
                if now < next_tick {
                    thread::sleep(next_tick - now);
                }
                next_tick += frame_interval;
                let now_after = Instant::now();
                // Only resync if we fell more than 3 frames behind (prevents steady drift to 26 FPS).
                if next_tick + frame_interval * 3 < now_after {
                    next_tick = now_after;
                }

                let got = cap.capture_bgra_into(0, true, &mut full_bgra).unwrap_or(false);
                if got && !full_bgra.is_empty() {
                    std::mem::swap(&mut last_full, &mut full_bgra);
                }
                if last_full.is_empty() {
                    continue;
                }

                let active_elapsed = Instant::now()
                    .saturating_duration_since(start)
                    .saturating_sub(paused_total);
                let ts_hns = (active_elapsed.as_nanos() / 100) as i64;

                let (lock, cv) = &*pool;
                let mut g = lock.lock().unwrap();
                if let Some(mut buf) = g.free.pop() {
                    crop_bgra(
                        &last_full,
                        cap.display.rect.width,
                        cap.display.rect.x,
                        cap.display.rect.y,
                        rect,
                        &mut buf,
                    );
                    g.ready.push(FrameSlot {
                        bgra: buf,
                        timestamp_hns: ts_hns,
                        duration_hns: dur_hns,
                    });
                    cv.notify_one();
                } else {
                    // Pool exhausted: drop frame immediately (never grow queue).
                    dr.fetch_add(1, Ordering::Relaxed);
                }
            }

            {
                let (lock, cv) = &*pool;
                let mut g = lock.lock().unwrap();
                g.closed = true;
                cv.notify_all();
            }
            let enc_res = enc_thread.join().unwrap_or_else(|_| bail!("Encode thread panicked"));
            if let Err(e) = &enc_res {
                logger::log_error(&format!("Recorder finalize failed: {e:#}"));
            }
            let total_ms = start
                .elapsed()
                .saturating_sub(paused_total)
                .as_millis() as u64;
            Ok(MfRecordingStats {
                written_frames: wr.load(Ordering::Relaxed),
                dropped_frames: dr.load(Ordering::Relaxed),
                elapsed_ms: total_ms,
                encoder_kind: enc_kind,
                capture_backend: backend,
                output_path: opts.path,
                warning: enc_res.err().map(|e| format!("{e:#}")),
            })
        });

        let (encoder_kind, capture_backend) = ready_rx
            .recv()
            .context("Recorder thread exited before init")??;
        Ok(Self {
            state,
            written,
            dropped,
            mic_muted,
            encoder_kind,
            capture_backend,
            thread: Some(thread),
        })
    }

    pub fn encoder_kind(&self) -> &str {
        &self.encoder_kind
    }

    pub fn capture_backend(&self) -> &str {
        &self.capture_backend
    }

    pub fn written_frames(&self) -> u64 {
        self.written.load(Ordering::Relaxed)
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn pause(&self) {
        self.state.store(STATE_PAUSED, Ordering::Release);
    }

    pub fn resume(&self) {
        self.state.store(STATE_RUNNING, Ordering::Release);
    }

    pub fn is_paused(&self) -> bool {
        self.state.load(Ordering::Acquire) == STATE_PAUSED
    }

    pub fn set_mic_muted(&self, muted: bool) {
        self.mic_muted.store(muted, Ordering::Release);
    }

    pub fn stop(mut self) -> Result<MfRecordingStats> {
        self.state.store(STATE_STOPPING, Ordering::Release);
        self.thread
            .take()
            .context("Recorder already stopped")?
            .join()
            .map_err(|_| anyhow::anyhow!("Recorder thread panicked"))?
    }
}
