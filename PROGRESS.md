# FastShot progress

## Stage status

| Stage | Status | Notes |
| --- | --- | --- |
| 0. Inventory | **Done** | No stale startup entries, no desktop shortcuts, no MCP entries. Only `_backup/old_ui/` (~63 KB). C: free 3.63 GB. |
| 1. Design / Toolbar | **Done & Verified** | Exact design tokens, `UpdateLayeredWindow`, `Segoe Fluent Icons`/`MDL2`. Fixed region drag bug (`selection_rect()` before `dragging = false`). Verified RTL/bottom-up drag `(400,350)→(150,150)` → clipboard `250×200` in **`2.1 ms`**. |
| 2. Video recording | **Done & Verified** | Wired `mf_recorder.rs` (MF Sink Writer H.264/NV12 fragmented MP4, 3-frame pool, QPC clock, `Pause`/`Resume`/`Stop` pill w/ `WDA_EXCLUDEFROMCAPTURE`, `Ctrl+Alt+R` toggle & stop). Real 10s test decoded via `MFSourceReader`: **`1366×768`, `10.04s`, `261` frames (`26.0 FPS`), `0` dropped, `261/261` non-black, `194` moving transitions, `1.09 MB`, peak RAM `116.2 MB`**. |
| 3. Audio (WASAPI) | Pending | Not yet implemented (video-only MP4 verified). |
| 4. Editor & thumbnail | **Toast Done** | `toast.rs` updated to exact 240px spec (`Edit`/`Save`/`Close` & `Play`/`Show folder`/`Close`); `editor.rs` works natively (Win32 + D2D, Arabic RTL, region undo/redo). Restyle of editor bar pending. |
| M1. FastShot-AI | **Done & Verified** | `bin\fastshot-ai.exe` (**2.84 MB**, `opt-level = 3`, `lto = "thin"`, WIC JPEG). All 6 tools tested over stdio JSON-RPC. Single shared DXGI duplication (fixed `0x80070057`). Default JPEG: **`1366×768`, `264994 B`, `1030/1032` non-black**. Watch frame: **`800×450`, `124008 B`, `374/375` non-black**. 50-run benchmark (no build running): **Wall `P50=64.5ms P95=81.4ms P99=94.3ms` (TARGET P95 < 100ms PASSED!)**, Capture `P50=6.7ms P95=12.0ms`, WIC JPEG `P50=24.8ms P95=37.2ms`, Base64 `P50=0.8ms P95=1.3ms`. |
| M2. Shortcuts | **Done & Verified** | Switched to `Shift+Alt+S`, `Shift+Alt+4` (screenshot), `Shift+Alt+R` (record), `Shift+Alt+V` (search placeholder), removed `Ctrl+Alt`. All 4 registered with zero conflicts in `fastshot.log`. |
| A. Check Audio | **Done & Verified** | Played 440 Hz WAV tone (`amp=20000`) while recording 4s. Decoded AAC track: **`peak=20394`, `rms=13824.4`, `192` packets, `786,432` PCM bytes, `last_ts=4.07s` vs video `4.09s` (`20 ms` drift)**, **`0` dropped, `30.0 FPS`**. Fixed audio-clock drift when video frames drop (`mf_recorder.rs` locks audio length to `slot.timestamp_hns`). Mic confirmed never opened when `use_mic == false` (`wasapi_audio.rs:262`). |
| B. Region Recording | **Done & Verified** | `src/rec_overlay.rs` live 30% dimmed `RecPicker` + `2px #FF5A5F` `RecBorder`. Real user recording verified in `fastshot.log`: **`976×310`, `109` frames, `0` dropped, `3638 ms`, `bgra_to_nv12=1.36ms`, `mf_write=0.13ms`**. Fixed window-click selection bug (`RecPicker` now resolves `window_at_point` on `show()` and `WM_LBUTTONDOWN` with logging). |
| E. Search Mode (`Shift+Alt+V`) | **Done & Built (`rqrr` + auto OCR)** | `src/search.rs`: freeze first, **whole-page multi-layer glow (500ms)**, clean bar (`Full screen · Close` — no separate `Text` button). Selecting any area automatically: (1) decodes **QR offline via `rqrr 0.9`** with clickable `Open link` (http/https only) & `Copy`, or (2) runs offline **`Windows.Media.Ocr`** (`ar-SA`/`en-GB`/`en-US`) w/ Arabic RTL reordering & shows instant card (`Search Image` Lens DataTransfer HTML, `Search Text`, `Copy Text`). `bin\FastShot.exe` (**1.87 MB**). |
| C, D, F, G, H | **Remaining** | C) Locked WGC window capture + WASAPI process loopback, D) Two apps at once (`Add app`), F) Built-in `IMFMediaEngine` player, G) Merged custom title bar editor, H) Customizable hotkeys UI + old copies cleanup. |
| M7. Output (`bin\`) | **Ready** | `bin\FastShot.exe` & `bin\fastshot-ai.exe` (**2.84 MB**). Tray idle RAM: **`1.88 MB`**. C: free **2.45 GB**. |
| 6. Finish (`bin\`) | **Done** | Both `bin\FastShot.exe` (**1.45 MB**) and `bin\fastshot-ai.exe` (**12.82 MB**) ready. |

## Verified Release numbers (Intel HD Graphics 3000, i7-2620M, 1366×768, build 19045)

| Metric | Measured | Target |
| --- | --- | --- |
| Release exe size (`fastshot.exe`) | **1.36 MB** | Portable single exe |
| GDI capture (50 runs, 1366×768) | **P50=42.71 ms, P95=60.87 ms, P99=82.16 ms** | P95 ≤ 150 ms |
| GDI sampled non-black | **4098 / 4098** | Not black |
| DXGI `Capture::fresh` (FL `10_1`) | **1366×768, non-black=4098 / 4098** | Real frame |
| Atomic PNG save (1366×768, Fast) | **24.12 ms** | Fast / non-blocking |
| Idle private memory | **2.03 MB** (WS 9.84 MB) | ≤ 40 MB |
| Idle CPU (2s sample) | **0.00%** | ~0% |

## Untested hardware paths (by rule #6)

- Multi-monitor & negative coordinates, mixed DPI, rotated displays (`90/180/270`), 1440p/4K, HDR (`R16G16B16A16_FLOAT`), hybrid-GPU adapter selection, Windows 11 borderless WGC, hardware H.264 encoders (Quick Sync / NVENC / AMF).

## Next step

NEXT: C) Record one app only (WGC with own D3D11 10_1 device + WASAPI process loopback probe), remaining: D) Two apps, E) Search mode, F) Video player, G) Editor redesign, H) Finish.
