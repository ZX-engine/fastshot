# Architecture

## Workspaces

`FastShot` owns `fastshot-capture-core`, `fastshot-image`, and `fastshot-recorder`. `FastShot-AI` references the shared capture and image crates by path. Each workspace has its own lockfile and build commands.

## Capture

The shared engine uses Windows Desktop Duplication through `windows-capture`. Both executables request Per-Monitor V2 DPI awareness before enumerating displays. Rectangles are in physical screen pixels and can have negative origins. Display ids are enumeration indices and may change when the display topology changes.

The engine caches the most recent CPU RGBA frame. A successful duplication timeout updates the confirmation timestamp without changing the frame id. A new desktop frame updates both timestamps. Capture currently reads back the entire display when it changes. GPU-only caching, HDR tone mapping, and per-adapter device selection remain open. Individual window screenshots use Windows Graphics Capture on demand. The system capture border may appear.

## UI

The resident process creates the tray window, floating toolbar, hidden native overlay, and capture objects at startup. Instant mode waits for desktop updates on a background thread and retains one CPU frame per display. Eco mode captures on demand. On a screenshot hotkey it takes a snapshot before showing the overlay. Direct2D draws the frozen raster, selection, and magnifier. The editor and settings use eframe with the glow renderer. Clipboard and file work runs on a worker after selection. The overlay composites multiple monitor frames in CPU memory.

## MCP

The server uses the official `rmcp` SDK over stdio. A worker owns each requested display's duplication object. Live capture keeps a single newest frame and shows a capture-excluded indicator. The server encodes images only on request and does not write them to disk. Requests share a worker per display. The server attempts to warm display 1 at startup and creates other workers on first use.

Image coordinates map to physical screen coordinates using the returned origin and independent scale factors. Display crops must be contained within one display. Region requests currently crop after full-display readback. Window screenshots use WGC and reject mismatched window bounds.

## Recording

The recorder captures one display or a region within it and writes sequential MJPEG AVI. A single-slot queue replaces stale frames. The writer repeats the last JPEG for missed clock ticks and updates the RIFF and stream sizes after each frame. The stream has no seek index and is limited to 4 GiB. A crash during a chunk write can leave a partial final chunk. This is an experimental recoverable format.

H.264/AAC, Media Foundation encoder enumeration, WASAPI, audio synchronization, cursor controls and low-disk warnings remain open. The UI offers display and region selection, window bounds selection, pause, resume, stop, FPS and JPEG quality. Window selection records the visible pixels in those bounds.

