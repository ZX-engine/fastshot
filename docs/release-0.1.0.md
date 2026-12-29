# FastShot 0.1.0 release and verification

This release contains two Windows executables: `bin/FastShot-0.1.0.exe`, the newly built desktop screenshot and recording app, and `bin/fastshot-ai-0.1.0.exe`, a local MCP server that exposes screenshot and live-frame tools to an AI client over stdio. Both original `bin` executable names were open during packaging, so the new builds were saved with versioned filenames instead of replacing the running files.

SHA-256:

- `FastShot-0.1.0.exe`: `9AA94CAF8E4BC3CE7E94E6E9BB38999E2449B52E92884240DCA98407C0EE35E`
- `fastshot-ai-0.1.0.exe`: `52AD57EC87F23E6EAD0289A9A74CE6F596BCA65FAF74F34D771CCF729DDBD963`

## Build and test results

- `cargo test --manifest-path FastShot/Cargo.toml`: passed; the app and its shared crates compile in the test profile. The app currently contains no Rust unit tests.
- `cargo test --manifest-path FastShot-AI/Cargo.toml`: passed after updating the stdio contract test to the current tool names. It reports one passing test and two ignored desktop tests.
- `cargo test --manifest-path FastShot-AI/Cargo.toml --test stdio real_capture -- --ignored --exact real_capture`: passed with desktop access. It initialized the MCP server, captured a screenshot, started and stopped live capture, and used DXGI on Intel HD Graphics 3000 / D3D11 feature level 10_1.
- The same desktop test initially failed inside the restricted process because Windows returned `Access is denied` for DXGI duplication and GDI `BitBlt`. It passed when rerun with desktop access.
- No HTML files or HTML test suite exist in this checkout. The closest end-to-end test is the Rust stdio MCP test described above.

The stdio contract test had stale tool names from an older API. It now checks `list_monitors`, `list_windows`, `screenshot`, `watch_start`, `watch_frames`, and `watch_stop`. The AI server implementation did not need changes for this mismatch.

## AI integration

FastShot-AI is a local Model Context Protocol (MCP) server. An AI desktop client starts the executable as a child process and sends JSON-RPC messages over stdin/stdout; stderr is reserved for diagnostics. It does not open a network listener. The six tools enumerate monitors and windows, take a screenshot, start a short-lived in-memory watch, return changed frames, and stop the watch. Images are returned as MCP image content, with geometry and timing metadata. The server exposes no input control or recording tool.

Build and run:

```text
cargo test --manifest-path FastShot-AI/Cargo.toml
cargo build --manifest-path FastShot-AI/Cargo.toml --release
```

Configure the AI client to run `FastShot-AI/target/release/fastshot-ai.exe` (or `bin/fastshot-ai-0.1.0.exe`). The desktop capture test needs an unlocked interactive Windows session. The optional stress test runs for at least ten minutes by default and was not run for this release verification.

## Recorded speed figures

The project progress log records these earlier measurements on Intel HD Graphics 3000, Core i7-2620M, 1366×768, Windows build 19045:

| Path | Recorded result | Context |
| --- | --- | --- |
| FastShot GDI capture | P50 42.71 ms, P95 60.87 ms, P99 82.16 ms | 50 runs |
| FastShot-AI stdio request | P50 64.5 ms, P95 81.4 ms, P99 94.3 ms | 50 runs; project log reports target P95 < 100 ms passed |
| FastShot-AI capture stage | P50 6.7 ms, P95 12.0 ms | Same 50-run AI benchmark |
| FastShot-AI WIC JPEG stage | P50 24.8 ms, P95 37.2 ms | Same 50-run AI benchmark |
| FastShot-AI Base64 stage | P50 0.8 ms, P95 1.3 ms | Same 50-run AI benchmark |
| Idle FastShot private memory | 2.03 MB | Project progress log |

These are previously recorded project measurements, not a new benchmark run during this release check. Performance depends on display size, graphics backend, and desktop load.

## Known limits

The project progress log marks audio capture as implemented and verified, while the main feature stage table still lists WASAPI audio as pending. Multi-monitor mixed-DPI and rotated-display cases, HDR, hybrid GPUs, Windows 11 borderless window capture, and several recorder/player/editor follow-ups remain untested or unfinished. The test runs here did not verify those paths.
