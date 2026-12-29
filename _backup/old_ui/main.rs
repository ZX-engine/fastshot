mod editor;
mod native;
mod overlay;
mod settings;

fn main() -> anyhow::Result<()> {
    fastshot_capture_core::enable_dpi_awareness();
    let args: Vec<_> = std::env::args_os().collect();
    if args.get(1).is_some_and(|a| a == "--edit") {
        let path = std::path::PathBuf::from(
            args.get(2)
                .ok_or_else(|| anyhow::anyhow!("Missing image path"))?,
        );
        let editor = editor::Editor::load(path.clone())?;
        eframe::run_native(
            "FastShot Editor",
            options(),
            Box::new(|_| Ok(Box::new(editor))),
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    } else if args.get(1).is_some_and(|a| a == "--edit-stdin") {
        use std::io::Read;
        let mut input = std::io::stdin().lock();
        let mut size = [0u8; 8];
        input.read_exact(&mut size)?;
        let w = u32::from_le_bytes(size[..4].try_into()?);
        let h = u32::from_le_bytes(size[4..].try_into()?);
        anyhow::ensure!(
            w > 0 && h > 0 && u64::from(w) * u64::from(h) <= 100_000_000,
            "Invalid image size"
        );
        let mut pixels = vec![0; w as usize * h as usize * 4];
        input.read_exact(&mut pixels)?;
        let image = image::RgbaImage::from_raw(w, h, pixels)
            .ok_or_else(|| anyhow::anyhow!("Invalid image"))?;
        let editor = editor::Editor::from_image(image)?;
        eframe::run_native(
            "FastShot Editor",
            options(),
            Box::new(|_| Ok(Box::new(editor))),
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    } else if args.get(1).is_some_and(|a| a == "--settings") {
        eframe::run_native(
            "FastShot Settings",
            options(),
            Box::new(|_| Ok(Box::new(settings::SettingsApp::new()))),
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    } else {
        native::run()?;
    }
    Ok(())
}

fn options() -> eframe::NativeOptions {
    eframe::NativeOptions {
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    }
}
