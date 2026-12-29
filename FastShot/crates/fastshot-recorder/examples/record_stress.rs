//! Interactive recording and forced-termination test.
//! Usage: record_stress <new-output.avi> [seconds]
use anyhow::{bail, ensure, Context, Result};
use fastshot_recorder::{Recorder, RecordingOptions};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

fn decode(path: &Path, allow_partial: bool) -> Result<u64> {
    let mut file = File::open(path)?;
    let mut header = vec![0; 4096];
    let n = file.read(&mut header)?;
    header.truncate(n);
    ensure!(
        header.starts_with(b"RIFF") && header.get(8..12) == Some(b"AVI "),
        "Invalid AVI"
    );
    let start = header
        .windows(4)
        .position(|b| b == b"movi")
        .context("Missing movi")?
        + 4;
    file.seek(SeekFrom::Start(start as u64))?;
    let mut frames = 0;
    loop {
        let mut chunk = [0u8; 8];
        match file.read_exact(&mut chunk) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        }
        ensure!(&chunk[..4] == b"00dc", "Unexpected AVI chunk");
        let size = u32::from_le_bytes(chunk[4..].try_into()?) as usize;
        ensure!(size > 0 && size <= 128 * 1024 * 1024, "Invalid JPEG size");
        let mut jpeg = vec![0; size];
        match file.read_exact(&mut jpeg) {
            Ok(()) => {}
            Err(e) if allow_partial && e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        }
        image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)?;
        if size % 2 != 0 {
            let mut padding = [0];
            match file.read_exact(&mut padding) {
                Ok(()) => {}
                Err(e) if allow_partial && e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e.into()),
            }
        }
        frames += 1;
    }
    ensure!(frames > 0, "No decodable frames");
    Ok(frames)
}

fn record(path: PathBuf, seconds: u64, child: bool) -> Result<()> {
    fastshot_capture_core::enable_dpi_awareness();
    let recorder = Recorder::start(RecordingOptions {
        display_id: 1,
        region: None,
        output_size: None,
        fps: 15,
        quality: 75,
        path,
    })?;
    if child {
        println!("READY");
        std::io::stdout().flush()?;
    }
    std::thread::sleep(Duration::from_secs(seconds));
    let stats = recorder.stop()?;
    println!("{stats:?}");
    Ok(())
}

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let first = args.next().context("Supply a new AVI output path")?;
    if first == "--child" {
        let path = PathBuf::from(args.next().context("Missing child path")?);
        return record(path, 60, true);
    }
    let path = PathBuf::from(first);
    let seconds = args
        .next()
        .map(|v| v.to_string_lossy().parse::<u64>())
        .transpose()?
        .unwrap_or(600);
    ensure!(!path.exists(), "Output already exists");
    let interrupted = path.with_extension("interrupted.avi");
    ensure!(!interrupted.exists(), "Interrupted output already exists");
    record(path.clone(), seconds, false)?;
    println!("Normal recording decoded frames: {}", decode(&path, false)?);
    let mut child = Command::new(std::env::current_exe()?)
        .arg("--child")
        .arg(&interrupted)
        .stdout(Stdio::piped())
        .spawn()?;
    let mut line = String::new();
    BufReader::new(child.stdout.take().context("Missing child stdout")?).read_line(&mut line)?;
    if line.trim() != "READY" {
        let _ = child.wait();
        bail!("Recording child did not start");
    }
    std::thread::sleep(Duration::from_secs(3));
    child.kill()?;
    child.wait()?;
    println!(
        "Interrupted recording decoded frames: {}",
        decode(&interrupted, true)?
    );
    Ok(())
}
