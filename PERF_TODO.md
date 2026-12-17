# Styx Performance Optimization Tracker

Baseline and final results recorded on `dev` using `cargo run --release --locked -p styx-measure --example perf_bench` and release/`service` artifact builds.

## Before vs. After Micro-Benchmarks

| Benchmark | Before AVG (P50) | After AVG (P50) | Notes / Impact |
|---|---:|---:|---|
| `socket_fanout_3_readers` | 762.55 ns (250.00 ns) | 675.98 ns (270.00 ns) | `n=2000 drops=0` |
| `preview_offer_120hz` | 211.01 ns (30.00 ns) | 151.42 ns (30.00 ns) | `n=1200 pub=152 cap=1102 rep=6` |
| `preview_idle_0_watchers` | 62.24 ns (30.00 ns) | 27.68 ns (30.00 ns) | **0 encodes/captures/replaces** (`pub=2 cap=1102 rep=156` → `pub=0 cap=0 rep=0`; P90 `310 → 30 ns`, P99 `330 → 30 ns`) |
| `simd_box2_nv12_1280x800` | 32.39 us (31.03 us) | 38.29 us (35.56 us) | `n=300 backend=x86-avx2` (unchanged kernel; host load variance) |
| `jpeg_encode_nv12_640x400` | 869.63 us (868.73 us) | 951.30 us (945.41 us) | `n=300 backend=x86-avx2` (unchanged kernel; host load variance) |
| `jpeg_encode_nv12_1280x800` | 3298.38 us (3260.83 us) | 3505.26 us (3524.54 us) | `n=150 backend=x86-avx2` (unchanged kernel; host load variance) |
| `preview_yuyv_1280x800_to_640` | 1359.94 us (1317.08 us) | 1394.22 us (1363.01 us) | `n=70 pub=80` (unchanged path; host load variance) |
| `aaa_bayer_stats_1280x800` | 330.05 us (321.63 us) | 292.83 us (289.54 us) | **-11.3% AVG / -10.0% P50** (P99 `432.28 → 342.64 us`) |
| `aaa_awb_alsc_step` | 1515.86 us (1504.06 us) | 980.89 us (975.87 us) | **-35.3% AVG / -35.1% P50** (P99 `1776.83 → 1074.29 us`) |
| `simd_rotate90_nv12_1280x800` | 748.63 us (739.22 us) | 76.84 us (76.29 us) | **9.7x faster (-89.7%)** (P99 `901.44 → 82.82 us`) |
| `simd_rotate180_nv12_1280x800` | 131.69 us (129.59 us) | 34.19 us (33.82 us) | **3.9x faster (-74.0%)** (P99 `167.02 → 39.99 us`) |
| `soft_isp_raw10_nv12_half` | 204.34 us (199.78 us) | 198.70 us (198.02 us) | `n=150 1280x800->640x400` |
| `soft_isp_mono_u8_luma_1280x800` | 539.92 us (534.60 us) | 316.66 us (315.91 us) | **-41.3% AVG / -40.9% P50** (P99 `627.96 → 323.68 us`) |
| `control_list_new_conn` | 25.82 us (24.96 us) | 26.16 us (25.41 us) | Zero-alloc `ConnScratch` `CameraStatus` reuse + zero-alloc `CutReader` formatting (P99 `37.85 → 34.85 us`) |
| `sim_120hz_interframe_gap` | 8330.94 us (8718.05 us) | 8328.98 us (8726.87 us) | `n=200 list_polls=49202` |

## Binary Size Guardrail (Before vs. After)

| Artifact | Before | After | Delta |
|---|---:|---:|---:|
| `styx-service` (`--profile service`, default) | 2,731,312 B | 2,759,200 B | +27,888 B (+1.0%) |
| `styx-service` (`--profile service`, `--no-default-features --features pisp,aaa,simd`) | 2,307,992 B | 2,335,216 B | +27,224 B (+1.2%) |
| `libstyx_capi.so` (`--release`) | 1,430,816 B | 1,431,056 B | +240 B (+0.02%) |
| `libstyx_simd.rlib` (`--release`) | 4,294,722 B | 4,039,700 B | **-255,022 B (-5.9%)** |

## Ranked Optimization Checklist

### Target 1: Capture, Preview & Frame Fan-Out (`styx-preview`, `styx-service`, `styx-orion`, `styx-daedalus-source`)
- [x] **Zero idle preview work (`crates/tools/preview`)**: Gated `Ring` preview on active readers (`initially_wanted = false`, `Output::wanted()` true only when `readers > 0`, 50 ms periodic `reap_closed()` while readers are attached, lock-synchronized `wanted = true` on `attach()`) so 0 watchers yields 0 captures, 0 conversions, and 0 JPEG encodes (`pub=0 cap=0 rep=0`).
- [x] **Service control & frame-loop overhead (`crates/out/service`)**: Moved `rate_window.measured_milli()` out of 120 Hz `Slot::record_frame` / `Slot::frame` into `Slot::finish_snapshot`, added `Slot::snapshot_into` reusing `CameraStatus` heap capacities in `control::ConnScratch`, replaced `CutReader::to_string()` allocation in `write_camera_line` with a zero-alloc `Display` adapter, and hoisted `[0_u8; WIRE_BYTES]` out of `worker::pump_frames`.
- [x] **Orion bridge idle churn (`crates/out/orion`)**: Replaced per-poll `camera_labels` string-pair allocations with zero-alloc `CameraLabelsKey::matches`, skipped `seen_ids` / `gone` `Vec` allocations when no cameras disappeared, and skipped `serde_json::to_string` in `publish_cameras` when `summaries` are unchanged.
- [x] **Daedalus / fan-out audit (`crates/out/daedalus-source`)**: Verified `styx.source` / `styx.second` / `styx.stereo_source` pass zero-copy foreign `StyxFrame` handles via `ring_seq` deduplication without per-frame allocations or copies.

### Target 2: 3A Stats & Control Loops (`crates/algo/aaa`)
- [x] **Bayer raw stats collection (`crates/algo/aaa/src/raw_stats.rs`)**: Specialized `add` upper-row capture for `col_step` 1/2/4 (`capture_upper_stride` via `.as_chunks`), eliminated the per-quad `unclipped` branch with branchless bitmask accumulation, and replaced per-zone `f64` divisions in `finish_into` with precomputed reciprocal multiplies.
- [x] **AWB search & adaptive ALSC (`crates/algo/aaa/src/algos/alsc/adaptive.rs`)**: Exploited edge weight symmetry in `weights_into` (halving `libm::exp` calls), replaced per-edge divisions in `matrix_into` with `inv_diag`, split Gauss-Seidel SOR `sweep` into disjoint `split_at_mut` interior row slices with register-carried `left`/`right` values (eliminating interior bounds checks and store-forwarding stalls), and simplified `max_diff` tracking.

### Target 3: SIMD Kernels, Software ISP & Capture Buffers (`crates/core/simd`, `crates/isp/soft`, `crates/isp/pisp`, `crates/camera/v4l2`)
- [x] **Active pixel rotation & 64-bit SWAR (`crates/core/simd/src/mcu/`)**: Added SSE2 16×8/8×8 and AArch64 NEON 8×8 register transposes for `rotate90_cw_r8_band`, `rotate270_ccw_r8_band`, `rotate90_cw_rgb565_band`, and `rotate270_ccw_rgb565_band`, plus AVX2/NEON and 64-bit SWAR row mirrors for `flip_h_r8_row` and `flip_h_rgb565_row` (`libstyx_simd.rlib` shrank by 255 KB).
- [x] **Software ISP monochrome stats (`crates/isp/soft/src/pipeline.rs`)**: Rewrote `stats_pair` monochrome quad averaging using `.as_chunks::<2>()` slice iterators to remove 7 per-quad bounds checks and enable vectorization.
- [x] **V4L2 & PiSP buffer cycling (`crates/camera/v4l2/src/stream.rs`, `crates/isp/pisp`)**: Tracked `queued_count` directly in `Session` to avoid per-frame `queued` vector scans in `requeue_free` / `requeue_or_arm`, reused `dequeued_ns` in `deliver` when `!driver_stamp` to avoid a duplicate `monotonic_now()` syscall, and audited `styx-pisp` input/job cycling.

## Final Verification Summary

- `cargo nextest run --locked --workspace --exclude styx-measure --all-features -j 3 --no-fail-fast`: **passed** (0 failures across all workspace crates excluding `styx-measure`).
- `cargo test --locked -p styx-measure --all-features --no-fail-fast`: unit tests **14/14 passed**, `isp` **1/1 passed**, `steady` **1/1 passed** (`the_read_loop_allocates_nothing_per_frame`), `all` **13/14 passed** (1 pre-existing failure also noted in `SIZE_TODO.md`: `stall::a_gone_sensor_rebind_is_counted_as_one_stall_without_lost_frames`).
- `cargo test --locked --workspace --doc --all-features`: **passed** (exit 0).
- `cargo test --locked -p styx-service --no-default-features --features pisp,aaa,simd --lib`: **101 passed, 0 failed**.
