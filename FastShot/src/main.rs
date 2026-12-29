#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod clipboard;
mod d2d;
mod editor;
mod overlay;
mod rec_overlay;
mod rec_pill;
mod search;
mod settings;
mod toast;
mod toolbar;

fn run_bench(force_gdi: bool) -> anyhow::Result<()> {
    use fastshot_capture_core::{
        capture_region_bgra, list_displays, probe_capabilities, sample_non_black, Capture,
    };
    use std::time::Instant;

    let caps = probe_capabilities();
    println!("=== FastShot Capabilities ===");
    println!("{}", serde_json::to_string_pretty(&caps)?);

    let d = caps
        .displays
        .first()
        .ok_or_else(|| anyhow::anyhow!("No displays found"))?;
    println!(
        "\n=== Stage 1 Real Capture Verification ({}x{}) ===",
        d.rect.width, d.rect.height
    );

    // GDI 50-run QPC/Instant benchmark
    let mut gdi_ms = Vec::with_capacity(50);
    let mut last_bgra = Vec::new();
    for _ in 0..50 {
        let t0 = Instant::now();
        last_bgra = capture_region_bgra(d.rect, false)?;
        gdi_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    gdi_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let (nb, total) = sample_non_black(&last_bgra);
    println!(
        "GDI capture (50 runs): P50={:.2}ms  P95={:.2}ms  P99={:.2}ms  non-black={}/{}",
        gdi_ms[25], gdi_ms[47], gdi_ms[49], nb, total
    );

    // Save real PNG and verify dimensions + non-black
    let out_png = std::env::temp_dir().join("fastshot-stage1-verify.png");
    let t_png = Instant::now();
    clipboard::save_png_atomic_bgra(&last_bgra, d.rect.width, d.rect.height, &out_png)?;
    let png_ms = t_png.elapsed().as_secs_f64() * 1000.0;
    let decoded = image::open(&out_png)?;
    println!(
        "PNG atomic save: {:.2}ms -> {} ({}x{})",
        png_ms,
        out_png.display(),
        decoded.width(),
        decoded.height()
    );

    // Capture::open (DXGI if available, else GDI)
    let mut cap = Capture::open_with_options(d.id, force_gdi)?;
    println!("Capture::open backend: {}", cap.backend_name());
    let f = cap.fresh()?;
    let (fnb, ftotal) = sample_non_black(&f.rgba);
    println!(
        "Capture::fresh: {}x{} non-black={}/{}",
        f.rect.width, f.rect.height, fnb, ftotal
    );

    // Clean up our test PNG
    let _ = std::fs::remove_file(&out_png);
    let _ = list_displays();
    Ok(())
}

fn main() -> anyhow::Result<()> {
    fastshot_capture_core::enable_dpi_awareness();
    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "--diag") {
        let caps = fastshot_capture_core::probe_capabilities();
        println!("{}", serde_json::to_string_pretty(&caps)?);
        return Ok(());
    }

    let force_gdi = args.iter().any(|a| a == "--force-gdi");
    let force_sw_encoder = args.iter().any(|a| a == "--force-sw-encoder");

    if args.iter().any(|a| a == "--bench") {
        return run_bench(force_gdi);
    }

    if let Some(pos) = args.iter().position(|a| a == "--record-test" || a == "--record-audio-test") {
        let with_audio = args[pos] == "--record-audio-test";
        let secs: u64 = args.get(pos + 1).and_then(|s| s.parse().ok()).unwrap_or(10);
        let out = args
            .get(pos + 2)
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("fastshot-record-test.mp4"));
        let opts = fastshot_recorder::mf_recorder::MfRecordingOptions {
            display_id: 0,
            region: None,
            fps: 30,
            bitrate: 4_000_000,
            path: out.clone(),
            force_gdi,
            force_sw_encoder,
            audio_mode: if with_audio {
                fastshot_recorder::mf_recorder::AudioMode::System
            } else {
                fastshot_recorder::mf_recorder::AudioMode::None
            },
        };
        let rec = fastshot_recorder::mf_recorder::MfRecorder::start(opts)?;
        println!("Recording {secs}s ({} / {}) -> {}", rec.capture_backend(), rec.encoder_kind(), out.display());
        std::thread::sleep(std::time::Duration::from_secs(secs));
        let stats = rec.stop()?;
        let size = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
        println!(
            "DONE: written={} dropped={} elapsed={}ms bytes={} encoder={} backend={}",
            stats.written_frames, stats.dropped_frames, stats.elapsed_ms, size, stats.encoder_kind, stats.capture_backend
        );
        return Ok(());
    }

    app::run(force_gdi, force_sw_encoder)
}
