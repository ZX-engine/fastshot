//! Native Win32 clipboard (CF_DIB + PNG with lock retry) and atomic background PNG saving.
use anyhow::{bail, Context, Result};
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ColorType, ImageEncoder};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use windows::core::w;
use windows::Win32::Foundation::{HANDLE, HGLOBAL};
use windows::Win32::Graphics::Gdi::{BITMAPINFOHEADER, BI_RGB};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

const CF_DIB_FMT: u32 = 8;

/// Encode tightly-packed BGRA8 pixels to fast-compressed PNG bytes.
pub fn encode_png_fast_bgra(bgra: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    let mut rgba = bgra.to_vec();
    for px in rgba.chunks_exact_mut(4) {
        px.swap(0, 2);
        px[3] = 255;
    }
    encode_png_fast_rgba(&rgba, width, height)
}

/// Encode tightly-packed RGBA8 pixels to fast-compressed PNG bytes.
pub fn encode_png_fast_rgba(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    let encoder = PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Sub);
    encoder
        .write_image(rgba, width, height, ColorType::Rgba8.into())
        .context("PNG encode failed")?;
    Ok(out.into_inner())
}

/// Atomically save BGRA8 pixels to a PNG file via a temp file + rename.
pub fn save_png_atomic_bgra(bgra: &[u8], width: u32, height: u32, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).context("Create output directory failed")?;
    }
    let png = encode_png_fast_bgra(bgra, width, height)?;
    let tmp = path.with_extension("png.tmp");
    std::fs::write(&tmp, &png).context("Write temp PNG failed")?;
    std::fs::rename(&tmp, path).context("Rename temp PNG failed")?;
    Ok(())
}

/// Spawn a background thread to save a PNG atomically, notifying completion via callback.
pub fn save_png_async(
    bgra: Vec<u8>,
    width: u32,
    height: u32,
    path: PathBuf,
    on_done: impl FnOnce(Result<PathBuf>) + Send + 'static,
) {
    std::thread::spawn(move || {
        let res = save_png_atomic_bgra(&bgra, width, height, &path).map(|()| path);
        on_done(res);
    });
}

fn alloc_global(bytes: &[u8]) -> Result<HANDLE> {
    unsafe {
        let hmem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, bytes.len()).context("GlobalAlloc failed")?;
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            bail!("GlobalLock returned null");
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
        let _ = GlobalUnlock(hmem);
        Ok(HANDLE(hmem.0))
    }
}

/// Copy tightly-packed top-down BGRA8 image to Windows clipboard as both CF_DIB and PNG.
/// Retries up to 12 times if the clipboard is temporarily locked by another process.
pub fn copy_bgra_to_clipboard(bgra: &[u8], width: u32, height: u32) -> Result<()> {
    let row_bytes = (width as usize) * 4;
    let hdr_size = std::mem::size_of::<BITMAPINFOHEADER>();
    let total_dib = hdr_size + row_bytes * (height as usize);
    let mut dib = vec![0u8; total_dib];

    let bih = BITMAPINFOHEADER {
        biSize: hdr_size as u32,
        biWidth: width as i32,
        biHeight: height as i32, // positive = bottom-up for maximum app compatibility (Paint, Word, etc.)
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: (row_bytes * height as usize) as u32,
        ..Default::default()
    };
    unsafe {
        std::ptr::copy_nonoverlapping(
            (&bih as *const BITMAPINFOHEADER).cast::<u8>(),
            dib.as_mut_ptr(),
            hdr_size,
        );
    }
    for y in 0..height as usize {
        let src_row = (height as usize - 1 - y) * row_bytes;
        let dst_row = hdr_size + y * row_bytes;
        dib[dst_row..dst_row + row_bytes].copy_from_slice(&bgra[src_row..src_row + row_bytes]);
    }

    // Encode PNG before opening the clipboard so we hold the clipboard lock minimally.
    let png_bytes = encode_png_fast_bgra(bgra, width, height).ok();

    unsafe {
        let mut opened = false;
        for _ in 0..12 {
            if OpenClipboard(None).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(12));
        }
        if !opened {
            bail!("Clipboard is locked by another application");
        }
        let res = (|| -> Result<()> {
            EmptyClipboard().context("EmptyClipboard failed")?;
            let h_dib = alloc_global(&dib)?;
            SetClipboardData(CF_DIB_FMT, Some(h_dib)).context("SetClipboardData(CF_DIB) failed")?;
            if let Some(png) = png_bytes {
                let png_fmt = RegisterClipboardFormatW(w!("PNG"));
                if png_fmt != 0 {
                    if let Ok(h_png) = alloc_global(&png) {
                        let _ = SetClipboardData(png_fmt, Some(h_png));
                    }
                }
            }
            Ok(())
        })();
        let _ = CloseClipboard();
        res
    }
}
