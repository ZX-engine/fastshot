//! Real desktop capture benchmark. Run on an unlocked interactive Windows desktop.
use fastshot_capture_core::{enable_dpi_awareness, Capture};
use std::time::Instant;

fn report(label: &str, mut ns: Vec<u128>) {
    ns.sort_unstable();
    let pct = |p: usize| ns[((ns.len() * p).div_ceil(100)).saturating_sub(1)];
    println!(
        "{label}: n={} p50={:.3}ms p95={:.3}ms p99={:.3}ms",
        ns.len(),
        pct(50) as f64 / 1e6,
        pct(95) as f64 / 1e6,
        pct(99) as f64 / 1e6
    );
}
fn main() -> anyhow::Result<()> {
    enable_dpi_awareness();
    let mut capture = Capture::open(1)?;
    let frame = capture.fresh()?;
    println!(
        "display={}x{}; backend={}",
        frame.rect.width,
        frame.rect.height,
        capture.backend_name()
    );
    let mut samples = Vec::new();
    for _ in 0..100 {
        let t = Instant::now();
        std::hint::black_box(capture.fresh()?);
        samples.push(t.elapsed().as_nanos());
    }
    report("fresh check and clone (readback on change)", samples);
    let mut samples = Vec::new();
    for _ in 0..1000 {
        let t = Instant::now();
        std::hint::black_box(frame.clone());
        samples.push(t.elapsed().as_nanos());
    }
    report("in-memory frame reference clone", samples);
    Ok(())
}
