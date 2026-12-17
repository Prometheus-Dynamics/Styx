# Styx Performance Optimization Tracker

Baseline recorded on `dev` using `cargo run --release --locked -p styx-measure --example perf_bench` and release/`service` artifact builds.

## Baseline Micro-Benchmarks (Before)

| Benchmark | AVG | P50 | P90 | P99 | MAX | Notes |
|---|---:|---:|---:|---:|---:|---|
| `socket_fanout_3_readers` | 762.55 ns | 250.00 ns | 3340.00 ns | 5060.00 ns | 13070.00 ns | `n=2000 drops=0 fast=1231 med=286 slow=3` |
| `preview_offer_120hz` | 211.01 ns | 30.00 ns | 870.00 ns | 1490.00 ns | 22700.00 ns | `n=1200 pub=156 cap=1102 rep=2` |
| `preview_idle_0_watchers` | 62.24 ns | 30.00 ns | 310.00 ns | 330.00 ns | 510.00 ns | `n=1200 pub=2 off=1260 cap=1102 rep=156` |
| `simd_box2_nv12_1280x800` | 32.39 us | 31.03 us | 33.14 us | 65.05 us | 113.65 us | `n=300 backend=x86-avx2` |
| `jpeg_encode_nv12_640x400` | 869.63 us | 868.73 us | 874.03 us | 884.91 us | 919.73 us | `n=300 bytes=102549 backend=x86-avx2` |
| `jpeg_encode_nv12_1280x800` | 3298.38 us | 3260.83 us | 3366.31 us | 3733.49 us | 4064.17 us | `n=150 bytes=362987 backend=x86-avx2` |
| `preview_yuyv_1280x800_to_640` | 1359.94 us | 1317.08 us | 1470.00 us | 1589.07 us | 1665.57 us | `n=70 pub=80` |
| `aaa_bayer_stats_1280x800` | 330.05 us | 321.63 us | 360.63 us | 432.28 us | 447.42 us | `n=200 quads=64000` |
| `aaa_awb_alsc_step` | 1515.86 us | 1504.06 us | 1528.86 us | 1776.83 us | 1859.67 us | `n=200 grid=32x32 n_iter=80` |
| `simd_rotate90_nv12_1280x800` | 748.63 us | 739.22 us | 757.46 us | 901.44 us | 1139.32 us | `n=200 r8+rgb565` |
| `simd_rotate180_nv12_1280x800` | 131.69 us | 129.59 us | 137.09 us | 167.02 us | 183.26 us | `n=200 r8+rgb565` |
| `soft_isp_raw10_nv12_half` | 204.34 us | 199.78 us | 210.99 us | 273.24 us | 307.79 us | `n=150 1280x800->640x400` |
| `soft_isp_mono_u8_luma_1280x800` | 539.92 us | 534.60 us | 552.82 us | 627.96 us | 656.25 us | `n=150 full+stats` |
| `control_list_new_conn` | 25.82 us | 24.96 us | 28.53 us | 37.85 us | 48.24 us | `n=200` |
| `sim_120hz_interframe_gap` | 8330.94 us | 8718.05 us | 8788.57 us | 8868.05 us | 8887.81 us | `n=200 list_polls=49807` |

## Baseline Binary Sizes (Guardrail: Preserve Round 1+2 Gains)

- `styx-service` (`--profile service`, default features): `2,731,312 B`
- `styx-service` (`--profile service`, `--no-default-features --features pisp,aaa,simd`): `2,307,992 B`
- `libstyx_capi.so` (`--release`): `1,430,816 B`
- `libstyx_simd.rlib` (`--release`): `4,294,722 B`

## Ranked Optimization Checklist

### Target 1: Capture, Preview & Frame Fan-Out (`styx-preview`, `styx-service`, `styx-orion`, `styx-daedalus-source`)
- [ ] **Zero idle preview work (`crates/tools/preview`)**: Gate `Ring` preview on active readers (`initially_wanted = false`, `Output::wanted()` true only when `readers > 0`, periodic `reap_closed()` via `tick()`, wake/enable on `attach()`) so 0 watchers produces 0 captures, 0 conversions, and 0 JPEG encodes (`pub=0 cap=0 rep=0`).
- [ ] **Service control & frame-loop overhead (`crates/out/service`)**: Defer `rate_window.measured_milli()` computation from 120 Hz `Slot::record_frame` to `Slot::snapshot_into`, reuse scratch `CameraStatus` across `list` slots in `control::ConnScratch`, and hoist `[0_u8; WIRE_BYTES]` stack buffer out of `worker::pump_frames` hot loop.
- [ ] **Orion bridge idle churn (`crates/out/orion`)**: Avoid per-250ms `refresh_mirror` heap allocations (`camera_labels`, `serde_json::to_string`, `StatusSnapshot` rebuilds) when camera set and status are unchanged.
- [ ] **Daedalus / fan-out audit (`crates/out/daedalus-source`)**: Inspect live frame delivery path for any unnecessary per-frame copies, clears, or lock contention.

### Target 2: 3A Stats & Control Loops (`crates/algo/aaa`)
- [ ] **Bayer raw stats collection (`crates/algo/aaa/src/raw_stats.rs`)**: Eliminate per-quad branch and sequential histogram store-forwarding hazard (banked histogram accumulation), specialize `upper` row capture for `col_step` 1/2/4, and replace per-zone `f64` divisions in `finish_into` with reciprocal multiplies.
- [ ] **AWB search & adaptive ALSC (`crates/algo/aaa/src/algos/{awb/search.rs,alsc/adaptive.rs}`)**: Replace per-zone divisions inside `Awb::search::within` with precomputed reciprocals and split ALSC Gauss-Seidel SOR `sweep` into a branchless interior `(1..h-1) x (1..w-1)` pass plus border rows/cols while keeping exact numerical parity.

### Target 3: SIMD Kernels, Software ISP & Capture Buffers (`crates/core/simd`, `crates/isp/soft`, `crates/isp/pisp`, `crates/camera/v4l2`)
- [ ] **Active pixel rotation & 64-bit SWAR (`crates/core/simd/src/mcu/mod.rs`)**: Add cache-tiled x86 SSE2/AVX2 and AArch64 NEON 8x8/16x16 transposes for `rotate90_cw_r8_band`, `rotate270_ccw_r8_band`, `rotate90_cw_rgb565_band`, and `rotate270_ccw_rgb565_band`, plus 64-bit SWAR row mirrors for `rotate180`, gated under existing `x86`/`neon` features without bloating `libstyx_simd.rlib`.
- [ ] **Software ISP monochrome & planar transforms (`crates/isp/soft`)**: Vectorize or chunk-accelerate `stats_pair` monochrome quad stats and inspect `SoftIsp` hot passes for redundant clears/allocations.
- [ ] **V4L2 & PiSP buffer cycling (`crates/camera/v4l2`, `crates/isp/pisp`)**: Track `queued_count` directly in `styx-v4l2` `Session` to eliminate per-frame queue scans, avoid duplicate `monotonic_now()` syscalls in `deliver`, and audit `styx-pisp` `LiveIsp` buffer cycling.

### Final Verification
- [ ] Full workspace nextest + doctests + `styx-service` minimal feature check (`pisp,aaa,simd`)
- [ ] Final Before vs. After `perf_bench` comparison & release/`service` binary size audit
- [ ] Update `PERF_TODO.md` and verify clean git state on `dev`
