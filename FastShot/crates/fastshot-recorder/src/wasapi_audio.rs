//! WASAPI audio capture for system loopback and microphone, resampled to 48 kHz stereo i16 PCM.
//! - Uses a silent timestamp-based gap filler so loopback silence never breaks A/V sync.
//! - Mixes system + mic without clipping (i32 sum clamped to i16).
//! - Microphone device is NOT opened unless requested.
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const TARGET_SAMPLE_RATE: u32 = 48_000;
pub const TARGET_CHANNELS: u16 = 2;

#[cfg(feature = "mf-probe")]
use windows::Win32::Media::Audio::*;
#[cfg(feature = "mf-probe")]
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};

/// Thread-safe FIFO buffer of interleaved 48 kHz stereo i16 samples.
struct PcmQueue {
    samples: VecDeque<i16>,
    sample_rate: u32,
    channels: u16,
}

impl PcmQueue {
    fn new(max_samples: usize) -> Self {
        Self {
            samples: VecDeque::with_capacity(max_samples),
            sample_rate: TARGET_SAMPLE_RATE,
            channels: TARGET_CHANNELS,
        }
    }

    fn push_frame_stereo(&mut self, l: i16, r: i16, cap: usize) {
        if self.samples.len() + 2 > cap {
            let _ = self.samples.pop_front();
            let _ = self.samples.pop_front();
        }
        self.samples.push_back(l);
        self.samples.push_back(r);
    }

    fn pop_stereo(&mut self) -> (i16, i16) {
        let l = self.samples.pop_front().unwrap_or(0);
        let r = self.samples.pop_front().unwrap_or(0);
        (l, r)
    }

    fn len_frames(&self) -> usize {
        self.samples.len() / 2
    }
}

#[cfg(feature = "mf-probe")]
fn read_format_info(wf: *const WAVEFORMATEX) -> (u32, u16, u16, bool) {
    unsafe {
        let rate = (*wf).nSamplesPerSec;
        let ch = (*wf).nChannels.max(1);
        let bits = (*wf).wBitsPerSample;
        // WAVE_FORMAT_IEEE_FLOAT = 3, WAVE_FORMAT_EXTENSIBLE = 0xFFFE
        let is_float = (*wf).wFormatTag == 3
            || ((*wf).wFormatTag == 0xFFFE && bits == 32);
        let _ = (TARGET_SAMPLE_RATE, TARGET_CHANNELS);
        (rate, ch, bits, is_float)
    }
}

#[cfg(feature = "mf-probe")]
fn sample_to_i16(bytes: &[u8], bits: u16, is_float: bool) -> i16 {
    if is_float && bits == 32 && bytes.len() >= 4 {
        let v = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        (v.clamp(-1.0, 1.0) * 32767.0) as i16
    } else if bits == 16 && bytes.len() >= 2 {
        i16::from_le_bytes([bytes[0], bytes[1]])
    } else if bits == 32 && bytes.len() >= 4 {
        let v = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        (v >> 16) as i16
    } else if bits == 8 && !bytes.is_empty() {
        ((bytes[0] as i16) - 128) * 256
    } else {
        0
    }
}

/// Spawn a WASAPI capture thread (loopback for system audio or regular capture for microphone).
#[cfg(feature = "mf-probe")]
fn spawn_wasapi_reader(
    is_loopback: bool,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    muted: Option<Arc<AtomicBool>>,
    queue: Arc<Mutex<PcmQueue>>,
    label: &'static str,
) -> JoinHandle<Result<()>> {
    thread::spawn(move || -> Result<()> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let res = (|| -> Result<()> {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                        .context("MMDeviceEnumerator failed")?;
                let data_flow = if is_loopback { eRender } else { eCapture };
                let device = enumerator
                    .GetDefaultAudioEndpoint(data_flow, eConsole)
                    .with_context(|| format!("No default audio endpoint for {label}"))?;
                let client: IAudioClient = {
                    use windows::core::Interface;
                    type ActivateFn = unsafe extern "system" fn(
                        this: *mut std::ffi::c_void,
                        iid: *const windows::core::GUID,
                        dw_cls_ctx: u32,
                        p_activation_params: *const std::ffi::c_void,
                        pp_interface: *mut *mut std::ffi::c_void,
                    ) -> windows::core::HRESULT;
                    let this = device.as_raw();
                    let vtbl = *(this as *const *const usize);
                    let act_fn: ActivateFn = std::mem::transmute(*vtbl.add(3));
                    let mut out_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
                    let hr = act_fn(this, &IAudioClient::IID, CLSCTX_ALL.0, std::ptr::null(), &mut out_ptr);
                    if hr.is_err() || out_ptr.is_null() {
                        anyhow::bail!("IMMDevice::Activate failed for {label}: hr=0x{:08X}", hr.0 as u32);
                    }
                    IAudioClient::from_raw(out_ptr)
                };
                let mix_fmt = client
                    .GetMixFormat()
                    .with_context(|| format!("GetMixFormat failed for {label}"))?;
                let (src_rate, src_ch, src_bits, is_float) = read_format_info(mix_fmt);
                let frame_bytes = ((*mix_fmt).nBlockAlign as usize).max(1);
                let sample_bytes = (src_bits as usize / 8).max(1);

                let stream_flags = if is_loopback {
                    AUDCLNT_STREAMFLAGS_LOOPBACK
                } else {
                    0
                };
                // 200ms buffer in 100ns units
                let hns_buf: i64 = 2_000_000;
                client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        stream_flags,
                        hns_buf,
                        0,
                        mix_fmt,
                        None,
                    )
                    .with_context(|| format!("IAudioClient::Initialize failed for {label}"))?;
                CoTaskMemFree(Some(mix_fmt.cast()));

                let capture: IAudioCaptureClient = client
                    .GetService()
                    .with_context(|| format!("GetService IAudioCaptureClient failed for {label}"))?;
                client
                    .Start()
                    .with_context(|| format!("IAudioClient::Start failed for {label}"))?;

                let max_samples = (TARGET_SAMPLE_RATE as usize) * 2 * 2; // 2s cap
                let mut frac: f64 = 0.0;
                let step = src_rate as f64 / TARGET_SAMPLE_RATE as f64;
                let mut last_packet = Instant::now();
                let _ = last_packet;

                while !stop.load(Ordering::Acquire) {
                    let is_paused = paused.load(Ordering::Acquire);
                    let is_muted = muted
                        .as_ref()
                        .map(|m| m.load(Ordering::Acquire))
                        .unwrap_or(false);

                    let mut packet_len = capture.GetNextPacketSize().unwrap_or(0);
                    let mut got_any = false;
                    while packet_len > 0 {
                        let mut data_ptr: *mut u8 = std::ptr::null_mut();
                        let mut frames_avail: u32 = 0;
                        let mut flags: u32 = 0;
                        if capture
                            .GetBuffer(&mut data_ptr, &mut frames_avail, &mut flags, None, None)
                            .is_err()
                        {
                            break;
                        }
                        got_any = true;
                        if !is_paused && frames_avail > 0 {
                            let silent = is_muted
                                || (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0
                                || data_ptr.is_null();
                            let raw_len = (frames_avail as usize) * frame_bytes;
                            let raw = if !silent {
                                std::slice::from_raw_parts(data_ptr, raw_len)
                            } else {
                                &[]
                            };

                            if let Ok(mut q) = queue.lock() {
                                let _ = (q.sample_rate, q.channels);
                                let mut idx_f = frac;
                                let max_f = frames_avail as f64;
                                while idx_f < max_f {
                                    let i = idx_f as usize;
                                    if silent {
                                        q.push_frame_stereo(0, 0, max_samples);
                                    } else {
                                        let base = i * frame_bytes;
                                        let l = sample_to_i16(
                                            &raw[base..base + sample_bytes],
                                            src_bits,
                                            is_float,
                                        );
                                        let r = if src_ch >= 2 && base + sample_bytes * 2 <= raw.len() {
                                            sample_to_i16(
                                                &raw[base + sample_bytes..base + sample_bytes * 2],
                                                src_bits,
                                                is_float,
                                            )
                                        } else {
                                            l
                                        };
                                        q.push_frame_stereo(l, r, max_samples);
                                    }
                                    idx_f += step;
                                }
                                frac = idx_f - max_f;
                            }
                        }
                        let _ = capture.ReleaseBuffer(frames_avail);
                        packet_len = capture.GetNextPacketSize().unwrap_or(0);
                    }

                    if got_any {
                        last_packet = Instant::now();
                    } else {
                        thread::sleep(Duration::from_millis(5));
                    }
                }
                let _ = client.Stop();
                Ok(())
            })();
            CoUninitialize();
            if let Err(e) = &res {
                fastshot_capture_core::logger::log_error(&format!("WASAPI {label} error: {e:#}"));
            }
            res
        }
    })
}

/// Combined mixer that produces continuous 48 kHz stereo i16 PCM synced to a monotonic clock.
#[cfg(feature = "mf-probe")]
pub struct WasapiMixer {
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    sys_q: Option<Arc<Mutex<PcmQueue>>>,
    mic_q: Option<Arc<Mutex<PcmQueue>>>,
    threads: Vec<JoinHandle<Result<()>>>,
    emitted_frames: u64,
}

#[cfg(feature = "mf-probe")]
impl WasapiMixer {
    pub fn start(
        use_system: bool,
        use_mic: bool,
        mic_muted: Arc<AtomicBool>,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();

        let sys_q = if use_system {
            let q = Arc::new(Mutex::new(PcmQueue::new(TARGET_SAMPLE_RATE as usize * 4)));
            threads.push(spawn_wasapi_reader(
                true,
                stop.clone(),
                paused.clone(),
                None,
                q.clone(),
                "system-loopback",
            ));
            Some(q)
        } else {
            None
        };

        let mic_q = if use_mic {
            let q = Arc::new(Mutex::new(PcmQueue::new(TARGET_SAMPLE_RATE as usize * 4)));
            threads.push(spawn_wasapi_reader(
                false,
                stop.clone(),
                paused.clone(),
                Some(mic_muted),
                q.clone(),
                "microphone",
            ));
            Some(q)
        } else {
            None
        };

        Ok(Self {
            stop,
            paused,
            sys_q,
            mic_q,
            threads,
            emitted_frames: 0,
        })
    }

    pub fn set_paused(&self, p: bool) {
        self.paused.store(p, Ordering::Release);
    }

    pub fn emitted_frames(&self) -> u64 {
        self.emitted_frames
    }

    /// Pull exactly `needed_frames` stereo frames (48 kHz). Fills gaps with silence so sync never drifts.
    pub fn pull_pcm(&mut self, needed_frames: usize, out: &mut Vec<u8>) -> i64 {
        out.clear();
        out.reserve(needed_frames * 4);
        let ts_hns = ((self.emitted_frames as u128 * 10_000_000u128) / TARGET_SAMPLE_RATE as u128) as i64;

        let mut sys_guard = self.sys_q.as_ref().and_then(|q| q.lock().ok());
        let mut mic_guard = self.mic_q.as_ref().and_then(|q| q.lock().ok());

        for _ in 0..needed_frames {
            let (sl, sr) = sys_guard
                .as_mut()
                .filter(|q| q.len_frames() > 0)
                .map(|q| q.pop_stereo())
                .unwrap_or((0, 0));
            let (ml, mr) = mic_guard
                .as_mut()
                .filter(|q| q.len_frames() > 0)
                .map(|q| q.pop_stereo())
                .unwrap_or((0, 0));
            let l = (sl as i32 + ml as i32).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            let r = (sr as i32 + mr as i32).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            out.extend_from_slice(&l.to_le_bytes());
            out.extend_from_slice(&r.to_le_bytes());
        }
        self.emitted_frames += needed_frames as u64;
        ts_hns
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Release);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}
