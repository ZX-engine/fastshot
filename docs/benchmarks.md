# Benchmark report

## Machine

Windows 10 build 19045, Intel Core i7-2620M, Intel HD Graphics 3000, approximately 8 GB RAM. The installed Rust toolchain was 1.95.0. The Windows GNU target was available. No AVX2-specific compilation flags are used.

## Method

The capture-core `bench` example measures 100 calls to `fresh` and 1,000 frame reference clones using `Instant`, then reports P50, P95 and P99. The first frame is acquired before timing. Refresh can include full-display CPU readback when desktop content changes. Cloning shares the pixel allocation.

## Results

On this machine, windows-capture rejected the available Direct3D feature level. The compatibility GDI backend was used for the following debug-profile measurement on a 1366×768 display.

| Operation | Samples | P50 | P95 | P99 |
| --- | ---: | ---: | ---: | ---: |
| Fresh capture and clone | 100 | 271.082 ms | 1100.578 ms | 1449.717 ms |
| Shared frame reference clone | 1000 | <0.001 ms | <0.001 ms | <0.001 ms |

The clone values rounded to 0.000 ms. GDI copies and compares the entire display on each refresh. These debug results do not establish release performance or hotkey-to-overlay latency. Overlay visibility, preview and clipboard latency, idle CPU, memory stability, recording drift, and competitor comparisons remain unmeasured.

No third-party capture applications were installed for comparison. ShareX and Snipaste comparison remains open unless already installed and measurable.

