# FastShot

Windows screenshot application with a resident tray process, native selection overlay, and a glow-based image editor. See [progress](../PROGRESS.md) for unverified functionality and known limitations.

On the tested Intel HD 3000 machine, the DXGI dependency rejects the available Direct3D feature level. FastShot automatically uses a GDI compatibility backend there. GDI copies the full display and polls during live capture, so it has higher CPU cost and latency.

## Build

Install stable Rust and the Windows SDK/MSVC build tools, then run from the project root.

```text
cargo build --manifest-path FastShot/Cargo.toml --release
cargo test --manifest-path FastShot/Cargo.toml
cargo fmt --manifest-path FastShot/Cargo.toml --all --check
cargo clippy --manifest-path FastShot/Cargo.toml --all-targets
```

Run `FastShot/target/release/fastshot.exe` on an unlocked interactive Windows desktop. The GNU Windows target can also be used with a compatible MinGW toolchain.

The Windows GNU debug executable built on this machine is at `FastShot/target/x86_64-pc-windows-gnu/debug/fastshot.exe` from the project root.

## Use

Press Ctrl+Alt+S to capture. Drag to select a rectangle. During selection, press F for freeform, W for window, R for rectangle, A for all monitors, M for the monitor under the pointer, or Escape to cancel. Use the floating toolbar or right-click the tray icon for actions and settings. Hotkey and capture mode changes take effect after restarting the resident process. Start with Windows is opt-in in Settings.

The editor supports raster drawing, shaped text, crop, resize, rotate, opaque redaction, undo, redo, copy, and a native Save As dialog. Text is entered in the editor and placed by clicking the image. Mixed-script rendering has a unit test, but visual bidi accuracy still needs manual verification. Window selection uses visible desktop pixels and cannot recover obscured windows.

Settings are stored under `%LOCALAPPDATA%\FastShot\settings.json`. Auto-save is disabled by default. Preview transfers raw pixels to a separate editor process over a pipe.

Record the display under the pointer with Ctrl+Alt+R. Press it again to stop. The tray menu also offers region or window-bounds selection and pause or resume. Recordings are video-only MJPEG AVI files in the save folder. FPS and quality are configurable in settings. Recording is limited to one display. H.264, AAC, audio capture, and cursor controls are pending.

## Benchmark

```text
cargo run --manifest-path FastShot/Cargo.toml -p fastshot-capture-core --example bench --release
```

This benchmark needs an unlocked interactive desktop. It measures full-frame refresh and memory cloning, which are distinct from visible overlay latency.

## Recording checks

The following commands require an interactive desktop for recording. The stress example creates two new AVI files and decodes every complete JPEG chunk. Supply an unused path with sufficient free space.

```text
cargo run --manifest-path FastShot/Cargo.toml -p fastshot-recorder --example encoder_probe --features mf-probe
cargo run --manifest-path FastShot/Cargo.toml -p fastshot-recorder --example record_stress --release -- recording-test.avi 600
```

The Media Foundation probe enumerates H.264 encoders and tests media-type negotiation. It does not encode a frame or integrate H.264 into the recorder. The stress example also terminates a separate recording process and decodes the surviving chunks.

