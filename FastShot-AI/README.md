# FastShot-AI

Local screenshot MCP server over stdio. It does not require the FastShot UI. No network listener, recording, input control, or image files are exposed.

The capture engine selects DXGI when desktop duplication is available and falls back to GDI when access is denied or unavailable. On the Intel HD Graphics 3000 test machine, the real desktop integration test used DXGI when run with desktop access; sandboxed processes may be denied access to both paths. The Windows GNU release executable is at `FastShot-AI/target/x86_64-pc-windows-gnu/release/fastshot-ai.exe` from the project root, and the portable release copy is in `bin/`.

## Build and run

```text
cargo build --manifest-path FastShot-AI/Cargo.toml --release
cargo test --manifest-path FastShot-AI/Cargo.toml
cargo test --manifest-path FastShot-AI/Cargo.toml --test stdio real_capture -- --ignored
```

The ignored test requires an unlocked interactive desktop and briefly displays the live indicator. Standard output is reserved for MCP messages. Diagnostic output goes to standard error.

The ignored `real_capture_stress` test performs 100 screenshots, 1,000 latest-frame requests, and 16 concurrent outstanding requests. It then observes live capture for 600 seconds and samples process memory and CPU time every minute. Set `FASTSHOT_LIVE_SECONDS` to 1800 for a 30-minute observation.

## Client configuration

Replace the executable path with the absolute path to the built executable.

```json
{
  "mcpServers": {
    "fastshot": {
      "command": "C:\\Users\\HP\\Desktop\\fastshot\\FastShot-AI\\target\\release\\fastshot-ai.exe",
      "args": []
    }
  }
}
```

## Tools

| Tool | Arguments | Result |
| --- | --- | --- |
| `list_displays` | none | Display ids and physical bounds |
| `list_windows` | none | Window titles and physical bounds |
| `take_screenshot` | `display_id`, `window_id`, `region`, `max_long_edge`, `max_visual_tokens`, `format` | Image and geometry |
| `start_live_capture` | `display_id` | Start the newest-frame worker and visible indicator |
| `stop_live_capture` | `display_id` | Stop live updates and hide the indicator |
| `get_latest_frame` | `display_id`, `region`, `max_age_ms`, `since_frame_id`, image limits | Image and geometry, or `unchanged` |

Optional arguments may be omitted. The default display is id 1. Region coordinates are physical screen coordinates, with `x`, `y`, `width`, and `height`. A region must fit within the selected display. PNG and JPEG are supported. Display images default to 1568 pixels on the long edge and 1568 patches of 28 by 28 pixels. Regions retain full detail by default. Encoded images larger than 8 MiB are rejected.

Image metadata includes `frame_id`, `origin_x`, `origin_y`, `captured_width`, `captured_height`, `image_width`, `image_height`, `scale_x`, `scale_y`, `display_id`, `content_changed_at`, and `confirmed_current_at`. Timestamps are Unix milliseconds. Map an image point to the screen with `screen_x = origin_x + image_x * scale_x` and the equivalent expression for y. Static screens retain their frame id while confirmation time advances.

Use a `window_id` from `list_windows` for an on-demand WGC screenshot. Minimized windows are rejected. Windows may display a capture border. Protected content may appear black. A locked or disconnected desktop may prevent capture. Live capture supports displays only.

