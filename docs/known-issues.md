# Known issues and upstream reports

Status describes FastShot implementation and verification. Open includes work that exists in code but has not been verified on the required hardware.

| Report | Status | FastShot handling |
| --- | --- | --- |
| [ShareX mixed DPI](https://github.com/ShareX/ShareX/issues/9175) | Open | Per-Monitor V2 and physical coordinates implemented. Multi-monitor verification pending. |
| [ShareX DPI](https://github.com/ShareX/ShareX/issues/7713) | Open | Physical-pixel geometry used throughout. Mixed-scale testing pending. |
| [Flameshot monitor selection](https://github.com/flameshot-org/flameshot/issues/4731) | Open | One virtual desktop overlay is implemented. Two-monitor test pending. |
| [Flameshot spanning displays](https://github.com/flameshot-org/flameshot/discussions/4572) | Open | Selection spans the virtual desktop. Hardware verification pending. |
| [Greenshot DPI](https://github.com/greenshot/greenshot/issues/258) | Open | DPI awareness requested before UI creation. Scaling tests pending. |
| [Greenshot editor DPI](https://github.com/greenshot/greenshot/issues/115) | Open | Editor maps pointer positions to raster pixels. Visual tests pending. |
| [Windows MCP coordinates](https://github.com/sbroenne/mcp-windows/issues/21) | Open | Independent scale factors and physical origins returned. End-to-end pixel mapping pending. |
| [Chrome DevTools MCP crop](https://github.com/ChromeDevTools/chrome-devtools-mcp/issues/2684) | Open | Geometry is calculated after cropping and resizing. Real desktop test pending. |
| [Windows-MCP metadata](https://github.com/CursorTouch/Windows-MCP/issues/453) | Open | Frame id and geometry included. Client validation pending. |

Additional cases include frozen menus, first-frame validity, access loss, HDR and hybrid GPUs. The UI freezes before showing its overlay. Pointer-only updates are excluded from content changes. Access loss triggers duplication recreation. HDR tone mapping and adapter-specific or WGC fallback remain open. Protected content may appear black. FastShot does not attempt to bypass protection.

The MCP server has no input-control or recording tools. Those concerns are not applicable to its interface.
