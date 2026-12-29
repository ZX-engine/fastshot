//! Bounded desktop recording to a recoverable, sequential MJPEG AVI stream or Media Foundation MP4.
pub mod mf_recorder;
pub mod wasapi_audio;
use anyhow::{bail, ensure, Context, Result};
use fastshot_capture_core::{Capture, Frame, Rect};
use image::{codecs::jpeg::JpegEncoder, imageops::FilterType, ExtendedColorType};
use std::{
    fs::File,
    io::{Seek, SeekFrom, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicU8, Ordering},
        mpsc, Arc, Condvar, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct RecordingOptions {
    pub display_id: usize,
    pub region: Option<Rect>,
    pub output_size: Option<(u32, u32)>,
    pub fps: u32,
    pub quality: u8,
    pub path: PathBuf,
}

#[derive(Default, Debug)]
pub struct RecordingStats {
    pub written_frames: u64,
    pub dropped_frames: u64,
    pub elapsed_ms: u128,
}

pub struct Recorder {
    state: Arc<AtomicU8>,
    thread: Option<JoinHandle<Result<RecordingStats>>>,
}

impl Recorder {
    pub fn start(options: RecordingOptions) -> Result<Self> {
        ensure!(
            [15, 24, 30, 60].contains(&options.fps),
            "Unsupported frame rate"
        );
        ensure!(
            (1..=100).contains(&options.quality),
            "Quality must be 1 to 100"
        );
        let state = Arc::new(AtomicU8::new(0));
        let worker_state = state.clone();
        let (ready_tx, ready_rx) = mpsc::channel();
        let worker =
            thread::spawn(move || -> Result<RecordingStats> {
                let init = (|| -> Result<_> {
                    let mut capture = Capture::open(options.display_id)?;
                    let first = capture.fresh()?;
                    let rect = options.region.unwrap_or(first.rect);
                    ensure!(
                        rect.width > 0
                            && rect.height > 0
                            && first.rect.intersection(rect) == Some(rect),
                        "Invalid recording region"
                    );
                    let (w, h) = options.output_size.unwrap_or((rect.width, rect.height));
                    ensure!(
                        w > 0
                            && h > 0
                            && w <= 32767
                            && h <= 32767
                            && u64::from(w) * u64::from(h) <= 64_000_000,
                        "Invalid output size"
                    );
                    let avi = Avi::new(&options.path, w, h, options.fps)?;
                    Ok((capture, rect, w, h, avi))
                })();
                let (mut capture, rect, w, h, avi) = match init {
                    Ok(v) => {
                        let _ = ready_tx.send(Ok(()));
                        v
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("{e:#}")));
                        return Err(e);
                    }
                };
                let queue = Arc::new((Mutex::new(Queue::default()), Condvar::new()));
                let encoder_queue = queue.clone();
                let encoder =
                    thread::spawn(move || -> Result<u64> {
                        let result =
                            (|| -> Result<u64> {
                                let mut avi = avi;
                                let mut count = 0;
                                let mut previous: Option<Vec<u8>> = None;
                                loop {
                                    let (lock, ready) = &*encoder_queue;
                                    let mut q = lock.lock().unwrap();
                                    while q.frame.is_none() && !q.closed {
                                        q = ready.wait(q).unwrap();
                                    }
                                    let Some((frame, tick)) = q.frame.take() else {
                                        break;
                                    };
                                    drop(q);
                                    let (image, _) = fastshot_image::crop(&frame, Some(rect))?;
                                    let image = if image.dimensions() == (w, h) {
                                        image
                                    } else {
                                        image::imageops::resize(&image, w, h, FilterType::Triangle)
                                    };
                                    let rgb = image::DynamicImage::ImageRgba8(image).to_rgb8();
                                    let mut jpeg = Vec::new();
                                    JpegEncoder::new_with_quality(&mut jpeg, options.quality)
                                        .encode(rgb.as_raw(), w, h, ExtendedColorType::Rgb8)?;
                                    // Repeat the last image for missed clock ticks so playback keeps its duration.
                                    while count < tick {
                                        avi.frame(previous.as_deref().unwrap_or(&jpeg))?;
                                        count += 1;
                                    }
                                    avi.frame(&jpeg)?;
                                    count += 1;
                                    previous = Some(jpeg);
                                }
                                Ok(count)
                            })();
                        let (lock, ready) = &*encoder_queue;
                        lock.lock().unwrap().closed = true;
                        ready.notify_all();
                        result
                    });
                let started = Instant::now();
                let interval = Duration::from_secs_f64(1.0 / f64::from(options.fps));
                let mut next = Instant::now();
                let mut dropped = 0;
                let mut failure = None;
                let mut paused_at = None;
                let mut paused_time = Duration::ZERO;
                while worker_state.load(Ordering::Relaxed) != 2 {
                    if worker_state.load(Ordering::Relaxed) == 1 {
                        paused_at.get_or_insert_with(Instant::now);
                        thread::sleep(Duration::from_millis(30));
                        next = Instant::now();
                        continue;
                    }
                    if let Some(at) = paused_at.take() {
                        paused_time += at.elapsed();
                    }
                    if let Some(delay) = next.checked_duration_since(Instant::now()) {
                        thread::sleep(delay);
                    }
                    match capture.fresh() {
                        Ok(frame) => {
                            let tick = ((started.elapsed().saturating_sub(paused_time).as_nanos()
                                * u128::from(options.fps))
                                / 1_000_000_000) as u64;
                            let (lock, ready) = &*queue;
                            let mut q = lock.lock().unwrap();
                            if q.closed {
                                break;
                            }
                            if q.frame.replace((frame, tick)).is_some() {
                                dropped += 1;
                            }
                            ready.notify_one();
                        }
                        Err(e) => {
                            failure = Some(e);
                            break;
                        }
                    }
                    next += interval;
                    if next < Instant::now() {
                        next = Instant::now() + interval;
                    }
                }
                let (lock, ready) = &*queue;
                lock.lock().unwrap().closed = true;
                ready.notify_all();
                let written = encoder
                    .join()
                    .map_err(|_| anyhow::anyhow!("Encoder panicked"))??;
                if let Some(e) = failure {
                    return Err(e);
                }
                Ok(RecordingStats {
                    written_frames: written,
                    dropped_frames: dropped,
                    elapsed_ms: started.elapsed().saturating_sub(paused_time).as_millis(),
                })
            });
        match ready_rx.recv().context("Recording worker failed")? {
            Ok(()) => Ok(Self {
                state,
                thread: Some(worker),
            }),
            Err(e) => {
                let _ = worker.join();
                bail!("{e}")
            }
        }
    }
    pub fn pause(&self) {
        self.state.store(1, Ordering::Relaxed);
    }
    pub fn resume(&self) {
        self.state.store(0, Ordering::Relaxed);
    }
    pub fn stop(mut self) -> Result<RecordingStats> {
        self.state.store(2, Ordering::Relaxed);
        self.thread
            .take()
            .unwrap()
            .join()
            .map_err(|_| anyhow::anyhow!("Recording worker panicked"))?
    }
}
impl Drop for Recorder {
    fn drop(&mut self) {
        self.state.store(2, Ordering::Relaxed);
    }
}
#[derive(Default)]
struct Queue {
    frame: Option<(Frame, u64)>,
    closed: bool,
}

fn u16le(b: &mut Vec<u8>, v: u16) {
    b.extend_from_slice(&v.to_le_bytes());
}
fn u32le(b: &mut Vec<u8>, v: u32) {
    b.extend_from_slice(&v.to_le_bytes());
}
fn four(b: &mut Vec<u8>, v: &[u8; 4]) {
    b.extend_from_slice(v);
}
fn patch(b: &mut [u8], offset: usize, v: u32) {
    b[offset..offset + 4].copy_from_slice(&v.to_le_bytes());
}
struct Avi {
    file: File,
    total: usize,
    stream_len: usize,
    movi_size: usize,
    frames: u32,
}
impl Avi {
    fn new(path: &PathBuf, w: u32, h: u32, fps: u32) -> Result<Self> {
        let mut b = Vec::new();
        four(&mut b, b"RIFF");
        u32le(&mut b, 0);
        four(&mut b, b"AVI ");
        four(&mut b, b"LIST");
        let hdrl = b.len();
        u32le(&mut b, 0);
        four(&mut b, b"hdrl");
        four(&mut b, b"avih");
        u32le(&mut b, 56);
        u32le(&mut b, 1_000_000 / fps);
        u32le(&mut b, 0);
        u32le(&mut b, 0);
        u32le(&mut b, 0);
        let total = b.len();
        u32le(&mut b, 0);
        for v in [0, 1, 0, w, h, 0, 0, 0, 0] {
            u32le(&mut b, v);
        }
        four(&mut b, b"LIST");
        let strl = b.len();
        u32le(&mut b, 0);
        four(&mut b, b"strl");
        four(&mut b, b"strh");
        u32le(&mut b, 56);
        four(&mut b, b"vids");
        four(&mut b, b"MJPG");
        u32le(&mut b, 0);
        u16le(&mut b, 0);
        u16le(&mut b, 0);
        for v in [0, 1, fps, 0] {
            u32le(&mut b, v);
        }
        let stream_len = b.len();
        u32le(&mut b, 0);
        for v in [0, u32::MAX, 0] {
            u32le(&mut b, v);
        }
        for v in [0, 0, w as u16, h as u16] {
            u16le(&mut b, v);
        }
        four(&mut b, b"strf");
        u32le(&mut b, 40);
        u32le(&mut b, 40);
        u32le(&mut b, w);
        u32le(&mut b, h);
        u16le(&mut b, 1);
        u16le(&mut b, 24);
        four(&mut b, b"MJPG");
        for v in [w.saturating_mul(h).saturating_mul(3), 0, 0, 0, 0] {
            u32le(&mut b, v);
        }
        let end = b.len();
        patch(&mut b, strl, (end - strl - 4) as u32);
        patch(&mut b, hdrl, (end - hdrl - 4) as u32);
        four(&mut b, b"LIST");
        let movi_size = b.len();
        u32le(&mut b, 4);
        four(&mut b, b"movi");
        let end = b.len();
        patch(&mut b, 4, (end - 8) as u32);
        let mut file =
            File::create_new(path).with_context(|| format!("Create {}", path.display()))?;
        file.write_all(&b)?;
        file.flush()?;
        Ok(Self {
            file,
            total,
            stream_len,
            movi_size,
            frames: 0,
        })
    }
    fn frame(&mut self, jpeg: &[u8]) -> Result<()> {
        let end = self.file.stream_position()?;
        ensure!(
            end + 8 + jpeg.len() as u64 + 1 < u64::from(u32::MAX),
            "AVI size limit reached"
        );
        self.file.write_all(b"00dc")?;
        self.file.write_all(&(jpeg.len() as u32).to_le_bytes())?;
        self.file.write_all(jpeg)?;
        if jpeg.len() % 2 != 0 {
            self.file.write_all(&[0])?;
        }
        let end = self.file.stream_position()?;
        self.frames += 1;
        for (offset, value) in [
            (4, (end - 8) as u32),
            (self.total, self.frames),
            (self.stream_len, self.frames),
            (self.movi_size, (end - self.movi_size as u64 - 4) as u32),
        ] {
            self.file.seek(SeekFrom::Start(offset as u64))?;
            self.file.write_all(&value.to_le_bytes())?;
        }
        self.file.seek(SeekFrom::Start(end))?;
        self.file.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequential_avi_contains_decodable_jpeg_chunks() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "fastshot-avi-test-{}-{}.avi",
            std::process::id(),
            fastshot_capture_core::now_ms()
        ));
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 85).encode(
            &[255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255],
            2,
            2,
            ExtendedColorType::Rgb8,
        )?;
        let mut avi = Avi::new(&path, 2, 2, 30)?;
        avi.frame(&jpeg)?;
        avi.frame(&jpeg)?;
        drop(avi);
        let bytes = std::fs::read(&path)?;
        std::fs::remove_file(&path)?;
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes(bytes[4..8].try_into()?) as usize + 8,
            bytes.len()
        );
        let movi = bytes.windows(4).position(|w| w == b"movi").unwrap() + 4;
        let mut offset = movi;
        for _ in 0..2 {
            assert_eq!(&bytes[offset..offset + 4], b"00dc");
            let len = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into()?) as usize;
            let decoded = image::load_from_memory_with_format(
                &bytes[offset + 8..offset + 8 + len],
                image::ImageFormat::Jpeg,
            )?;
            assert_eq!((decoded.width(), decoded.height()), (2, 2));
            offset += 8 + len + len % 2;
        }
        assert_eq!(offset, bytes.len());
        Ok(())
    }
}
