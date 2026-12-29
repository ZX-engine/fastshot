# FastShot Tasks

## 1. The Product
FastShot: a tray-only Windows screenshot, screen recording and screen search tool, like the Windows 11 Snipping Tool but faster and with its own design. No main window. A hotkey shows a small toolbar at the top center.
FastShot-AI: a separate MCP server exe that lets an AI see my screen. It works without FastShot.
Native Win32 + Direct2D/DirectWrite, GNU toolchain. No egui, no OpenGL, no Electron.
Baseline PC (minimum, not only target): Windows 10 build 19045, i7-2620M (2 cores, no AVX2), Intel HD 3000 (D3D FL 10_1), 8 GB RAM, 1366x768, software H.264 encoder only.
Must run on any Windows 10/11 x64 PC: detect capabilities at runtime, fall back automatically, never hardcode this machine.

## 2. Done (keep it, do not rewrite, do not break)
- Screenshot capture: DXGI with GDI fallback, fast and accurate. Region, Window, Full screen work. Freeform and All monitors built (unverified manually).
- Layered toolbar with Screenshot/Record switch, and 240 px thumbnail.
- Hotkeys: Shift+Alt+S and Shift+Alt+4 (screenshot), Shift+Alt+R (record), Shift+Alt+V (registered for Search).
- Full-screen recording to MP4 with Pause, Resume, Stop, at 29-30 FPS.
- Audio in `wasapi_audio.rs`: device sound (on by default) and microphone (off at every start), AAC 48 kHz stereo, silence filling. Device audio track verified in decoded file.
- Editor works (drawing, Arabic text, undo, save), old design.
- FastShot-AI: all six tools work, real images, P95 81 ms. Do not touch it.

## 3. Design
Surface `#202024`, popup `#2A2A2F`, border 1px white 8%, text `#F5F5F7`, secondary `#A1A1AA`, hover white 8%, pressed white 12%, accent `#4CC2FF` (text `#001A2B`), record `#FF5A5F`. Radius: bar 12, button 8, popup 10. Shadow y8 blur24 black 35%. Spacing 4/8px. Segoe UI 13px. Segoe Fluent Icons else Segoe MDL2 Assets. Per-pixel alpha windows, DPI aware. Bar 48px high, 36x36 buttons. Only selected item shows icon + label in accent pill. Fade 120ms never delaying capture.

## 4. Not Done (in order)
- **A) CHECK AUDIO (short):** Play a test tone while recording; confirm decoded audio is non-silent. Check mic on, both together, mic never opened when off, Pause/Resume with audio. Fix only what fails.
- **B) REGION RECORDING:** Live screen dimmed 30%, drag, resize handles, W x H label, even dimensions. 2px red border outside area while recording.
- **C) RECORD ONE APP ONLY:** Pick window (hover highlight). Record only that window via WGC with own D3D11 device at detected feature level (no `windows-capture`). Handle resize, stop if closed, warn minimizing freezes. Verify no yellow border in video. Fallback to desktop crop if WGC fails. Add "This app only" audio (WASAPI process loopback, probe on 19045).
- **D) RECORD TWO APPS AT THE SAME TIME:** "Add app" on control pill (max 2). Separate MP4, timer, Pause, Stop. Shift+Alt+R stops all. Separate app sound; mic into first only. Warn if two windows of same app. Benchmark 2 software encodes.
- **E) SEARCH MODE (`Shift+Alt+V`):** Freeze first, 500ms edge glow (off if animations off). Top bar: Search area, Full screen, Text, Close. QR offline (`rqrr`), Text selection (`Windows.Media.Ocr`, RTL reorder, check `ar-SA`), right-docked 420px WebView2 results panel (`google.com/search?q=`, temporary HTML DataTransfer Lens upload deleted after 60s).
- **F) VIDEO PLAYER INSIDE FASTSHOT:** `IMFMediaEngine`, play/pause (Space), seek bar, time, volume, Show folder.
- **G) EDITOR REDESIGN:** Custom title bar merged with one tool row (`Crop Pen Arrow Shapes Text Blur | Undo Redo | Copy Save`), color/thickness popup only while drawing, centered <= 100%, full-res edits.
- **H) FINISH:** All exes in `fastshot\bin\`. List old copies before deleting. Customizable hotkeys w/ conflict display. Give MCP config.

## 5. Engine Rules
Show "recording" only after capture, encoder and file start. Fragmented H.264 MP4, fixed 3-4 frame pool, one QPC clock, sync < 80ms. `WDA_EXCLUDEFROMCAPTURE`. Draw cursor on GDI. Recover from DXGI `ACCESS_LOST`. One DXGI duplication per output per process. Low disk warning. Rotating log. Idle CPU ~0%, recording RAM < 250 MB flat.

## 6. Working Rules
- Write "NEXT: item, files, what remains" in `PROGRESS.md` before each item and update after each sub-part.
- Build, copy to `bin\`, test in real exe after each item.
- One item at a time. No browsing `target\`. No polling during builds. No web research.
- Same fix fails twice: note it and move on. No Git. Stop if C: < 1.5 GB free.
- Never report something as working if not run.
