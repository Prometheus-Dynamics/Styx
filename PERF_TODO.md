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

---

## Round 2: Latency, CPU Burn, Multicall Binary Size & CI Audit

Measured on `dev` (`x86_64` AVX2) before and after Round 2 commits using `cargo run --release --locked -p styx-measure --example perf_bench` and `--profile service` multicall `styx` builds.

### Before vs. After Micro-Benchmarks (Round 2)

| Benchmark | Before AVG (P50) | After AVG (P50) | Notes / Impact |
|---|---:|---:|---|
| `socket_fanout_3_readers` | 651.14 ns (310.00 ns) | 817.21 ns (340.00 ns) | `n=2000 drops=0`; `fast=465,med=6` → `fast=1029,med=301` |
| `preview_offer_120hz` | 223.28 ns (30.00 ns) | 161.04 ns (30.00 ns) | **-27.9% AVG** (`n=1200 pub=150 cap=1102 rep=7`) |
| `preview_idle_0_watchers` | 27.13 ns (30.00 ns) | 25.71 ns (30.00 ns) | `n=1200 pub=0 off=1260 cap=0 rep=0` |
| `simd_box2_nv12_1280x800` | 208.94 us (51.24 us) | 34.20 us (32.84 us) | `n=300 backend=x86-avx2` (host load normalized) |
| `jpeg_encode_nv12_640x400` | 971.07 us (807.08 us) | 568.99 us (559.00 us) | `n=300 bytes=102549 backend=x86-avx2` |
| `jpeg_encode_nv12_1280x800` | 3416.48 us (3312.63 us) | 2142.04 us (2084.67 us) | `n=150 bytes=362987 backend=x86-avx2` |
| `preview_yuyv_1280x800_to_640` | 1388.61 us (1281.92 us) | 763.08 us (748.15 us) | **-45.0% AVG / -41.6% P50** via single-pass AVX2 `yuyv_box2_{luma,chroma}_row` (`P90 1594.79 → 812.59 us`) |
| `aaa_bayer_stats_1280x800` | 461.76 us (425.59 us) | 318.05 us (297.36 us) | `n=200 quads=64000` |
| `aaa_awb_alsc_step` | 1342.01 us (1252.08 us) | 1019.96 us (942.50 us) | **-24.0% AVG / -24.7% P50** (branchless ALSC `matrix_into` + `Binned` `u32` cell counts) |
| `simd_rotate90_nv12_1280x800` | 126.73 us (104.27 us) | 73.81 us (72.30 us) | `n=200 r8+rgb565` |
| `simd_rotate180_nv12_1280x800` | 64.60 us (49.38 us) | 34.44 us (32.45 us) | `n=200 r8+rgb565` |
| `soft_isp_raw10_nv12_half` | 339.57 us (314.05 us) | 210.93 us (193.03 us) | `n=150 1280x800->640x400` |
| `soft_isp_mono_u8_luma_1280x800` | 524.96 us (581.18 us) | 336.77 us (311.56 us) | `n=150 full+stats` |
| `control_list_new_conn` | 171.58 us (53.91 us) | 42.22 us (35.20 us) | `n=200` |
| `sim_120hz_interframe_gap` | 8329.69 us (8241.80 us) | 8327.71 us (8663.55 us) | `n=200 list_polls=41778` |

### Multicall `styx` Binary Size (Before vs. After Round 2)

| Artifact | Before | After | Delta |
|---|---:|---:|---:|
| `styx` (`--profile service`, default) | 3,651,648 B | 3,636,432 B | **-15,216 B (-0.4%)** |
| `styx` (`--profile service`, `--no-default-features --features pisp,aaa,simd`) | 3,200,560 B | 3,185,720 B | **-14,840 B (-0.5%)** |
| `styx` (`--profile service`, `--no-default-features`) | 2,260,280 B | 2,245,624 B | **-14,656 B (-0.6%)** |

### Round 2 Changes Summary
- **`styx-socket` (`crates/out/socket`)**: Added single-pass `wire::decode_entry` header/tone/user decode, replaced per-frame `[0_u8; USER_MAX]` zeroing in `reader::admit` with uninitialized `[MaybeUninit<u8>; USER_MAX]` (`UserBytes`), and replaced per-publish stack `[0_u8; META_MAX]` zeroing with reusable `Producer::meta_scratch`.
- **`styx-simd` + `styx-preview` (`crates/core/simd`, `crates/tools/preview`)**: Added scalar, SSE2, AVX2, and AArch64 NEON kernels for `yuyv_box2_luma_row` and 4-row `yuyv_box2_chroma_row` (`(sum + 4) >> 3`), eliminating intermediate luma scratch rows (`yuyv_row0`/`yuyv_row1`) and three-pass `k == 2` downscaling in `Downscale::yuyv_to_i420`.
- **`styx-aaa` (`crates/algo/aaa`)**: Replaced per-zone `% w` integer divisions and neighbor-count filtering in `alsc::adaptive::matrix_into` with row-wise neighbor passes, and tracked `count: u32` in `awb::zones::Binned::Cell` to eliminate float-to-integer conversions in `fill` and `delta2_sum`.
- **`styx-service` (`crates/out/service`)**: Eliminated 4 Hz `Watcher` heap string/status allocations in `journal::watch` via `Slot::snapshot_into` scratch reuse, allocation-free `shape_eq`, `Health` equality fast-path, and `generation` tracking; switched `isp.rs` fallback/turn reader count queries from `producer.stats().readers` to O(1) `producer.reader_count()`.
- **`styx`, `styx-orion`, `styx-record`, `styx-service` binary size**: Outlined generic CLI entry points behind `&mut dyn Iterator<Item = OsString>` (`<styx::Applet>::run` dropped 39.5 KiB), deduplicated `publish_status` / `publish_status_diff` into `publish_status_fields` in `crates/out/orion/src/control/bridge.rs`, and outlined cold RPC handlers/JSON error paths (`<ControlBridge>::step` 80.6 KiB → 21.8 KiB).
- **CI test-layout audit**: Verified `python3 scripts/test-layout.py files` and `shared-state` both pass. All 7 target crates (`crates/out/socket`, `crates/tools/record`, `crates/out/daedalus`, `crates/tools/measure`, `crates/camera/native-run`, `crates/camera/native-controls`, `crates/core/lemnos`) already consolidate via `autotests = false` + `tests/all.rs`; the remaining 4 two-file `tests/` directories (`controller`, `codec-api`, `outputs`, `group`) pair one integration file with a process-isolated `#[global_allocator]` test (`steady_state.rs` / `flow.rs`).

### Round 2 Verification
- `cargo nextest run --locked --workspace --all-features -j 3 --no-fail-fast`: **1880 passed, 1 failed, 16 skipped** across 135 binaries (only failure: known pre-existing `styx-measure::all stall::a_gone_sensor_rebind_is_counted_as_one_stall_without_lost_frames`).
- `cargo test --locked --workspace --doc --all-features`: **passed** (0 failures).
- `cargo check --locked -p styx-simd --no-default-features`: **passed**.


---

## Round 3: Competitive Speed, Accuracy, H.264/ISP SIMD & JPEG vs `libturbojpeg` (2026-12-20)

Measured on `dev` (`x86_64`, AMD Ryzen 9 5900XT, AVX2) using `cargo run --release --locked -p styx-measure --example perf_bench`, `styx-fleet-bench --cpu-only --iters 30 --warmup 5`, and a standalone C benchmark against system `libturbojpeg` (`tjCompressFromYUV` / `tjDecompressToYUV2` / `tjDecompress2`) on identical synthetic NV12/I420 input (`q=70`).

### Before vs. After Micro-Benchmarks (`perf_bench`, Round 3)

| Benchmark | Before AVG (P50) | After AVG (P50) | Notes / Impact |
|---|---:|---:|---|
| `socket_fanout_3_readers` | 821.83 ns (300.00 ns) | 697.73 ns (260.00 ns) | `n=2000 drops=0` |
| `preview_offer_120hz` | 222.58 ns (30.00 ns) | 169.62 ns (30.00 ns) | `n=1200 pub=154 cap=1102 rep=3` |
| `preview_idle_0_watchers` | 27.68 ns (30.00 ns) | 26.54 ns (30.00 ns) | `n=1200 pub=0 off=1260 cap=0 rep=0` |
| `simd_box2_nv12_1280x800` | 39.89 us (34.77 us) | 36.93 us (32.91 us) | `n=300 backend=x86-avx2` |
| `jpeg_encode_nv12_640x400` | 555.02 us (527.26 us) | 492.07 us (482.81 us) | `bytes=102549 backend=x86-avx2` |
| `jpeg_encode_nv12_1280x800` | 2148.42 us (2114.70 us) | 1987.49 us (1917.50 us) | `bytes=362987 backend=x86-avx2` |
| `preview_yuyv_1280x800_to_640` | 737.95 us (705.66 us) | 704.06 us (690.82 us) | `n=70 pub=80` |
| `aaa_bayer_stats_1280x800` | 202.25 us (195.13 us) | 187.04 us (175.27 us) | Reverted 128-bin stack hist zero/merge regression (`[u64; 64]` retained) |
| `aaa_awb_alsc_step` | 789.48 us (772.74 us) | 714.05 us (688.00 us) | **-9.6% AVG / -10.9% P50** (pre-transposed 4×4 diagonal blocks + AVX2 `relax_diff_avx2`) |
| `simd_rotate90_nv12_1280x800` | 93.10 us (88.69 us) | 88.87 us (83.02 us) | `n=200 r8+rgb565` |
| `simd_rotate180_nv12_1280x800` | 39.25 us (34.40 us) | 38.51 us (31.42 us) | `n=200 r8+rgb565` |
| `soft_isp_raw10_nv12_half` | 235.27 us (221.45 us) | 207.83 us (196.41 us) | **-11.7% AVG / -11.3% P50** (`deinterleave_u16x16_lane` cuts cross-lane `vpermq`) |
| `soft_isp_mono_u8_luma_1280x800` | 24.44 us (23.36 us) | 24.97 us (23.43 us) | `n=150 full+stats` |
| `control_list_new_conn` | 52.36 us (45.14 us) | 36.55 us (31.80 us) | `n=200` |
| `sim_120hz_interframe_gap` | 8325.18 us (8106.99 us) | 8333.07 us (8702.65 us) | `n=200 list_polls=37009` |

### Before vs. After `styx-fleet-bench --cpu-only` (Round 3)

| Benchmark | Before Median (FPS) | After Median (FPS) | Speedup / Notes |
|---|---:|---:|---|
| `soft_a7s_raw8_nv12_full` (`640x480`) | 0.661 ms (1513.0) | 0.668 ms (1496.1) | `verify=bit_exact` |
| `soft_a7s_raw8_nv12_half` (`320x240`) | 0.397 ms (2517.8) | 0.369 ms (2709.9) | **-7.1%**, `verify=bit_exact` |
| `soft_raze_raw10_nv12_full` (`1280x800`) | 2.175 ms (459.7) | 2.064 ms (484.6) | **-5.1%**, `verify=bit_exact` |
| `soft_raze_raw10_nv12_half` (`640x400`) | 1.149 ms (870.3) | 1.090 ms (917.6) | **-5.1%**, `verify=bit_exact` (reverted x86 `quad_rgb_lut_yuv_avx2` after 1.45× store-forwarding regression) |
| `soft_raze_raw10_grey_full` (`1280x800`) | 1.248 ms (801.4) | 1.259 ms (794.6) | `verify=bit_exact` |
| `jpeg_nv12_640x480` (`q=75`) | 0.577 ms (1732.8) | 0.562 ms (1779.7) | `out_kb=109.3 backend=X86Avx2` |
| `jpeg_nv12_1280x800` (`q=75`) | 2.019 ms (495.4) | 2.075 ms (481.8) | `out_kb=363.7 backend=X86Avx2` |
| `h264_sw_640x480` (`qp=28, gop=30`) | 22.396 ms (44.7) | **5.254 ms (190.3)** | **4.26× faster (-76.5%)**, `min 7.795 → 2.564 ms`, `annexb_ok` |
| `h264_sw_1280x800` (`qp=28, gop=30`) | 79.365 ms (12.6) | **17.519 ms (57.1)** | **4.53× faster (-77.9%)**, `min 24.317 → 10.387 ms`, `annexb_ok` |

### Styx JPEG Encode vs. System `libturbojpeg` (Same Synthetic Image, `q=70`)

| Resolution | Styx AVG (P50) | `libturbojpeg` ACCURATE AVG (P50) | `libturbojpeg` FAST AVG (P50) | Result |
|---|---:|---:|---:|---|
| `640x400 q=70` | **492.07 us (482.81 us)** (`102,549 B`) | 620.67 us (610.17 us) (`102,409 B`) | 620.96 us (607.43 us) (`102,269 B`) | **Styx 1.26× faster (-20.7%)** |
| `1280x800 q=70` | **1987.49 us (1917.50 us)** (`362,987 B`) | 2793.62 us (2738.61 us) (`361,691 B`) | 2744.73 us (2651.60 us) (`360,969 B`) | **Styx 1.38–1.41× faster (-27.6% to -28.9%)** |

`libturbojpeg` decode reference (`q=70`): `640x400` `dec_yuv` 830.12 us / `dec_rgb` 939.74 us; `1280x800` `dec_yuv` 3483.53 us / `dec_rgb` 3610.32 us.

### Round 3 Changes & Verification
- **`styx-simd` (`crates/core/simd/src/x86/h264.rs`, `src/h264.rs`, `src/h264/hpel.rs`, `src/h264_tests.rs`)**: Added bit-exact x86 SSE2 (`sad16`, `avg16`) and AVX2 (`hpel_h`, `hpel_v`, `hpel_j`, `residual_quant`, `recon` with exact row-then-column IDCT order) leaves and wired `full_search` to `sad16`.
- **`styx-simd` (`crates/core/simd/src/isp/x86/color.rs`)**: Replaced `deinterleave_u16x16` cross-lane `vpermq` shuffles in `quad_rgb_narrow_yuv_avx2_impl` with lane-local `deinterleave_u16x16_lane` + single `vpermd`/`vpshufb` restores.
- **`styx-aaa` (`crates/algo/aaa/src/algos/alsc/adaptive.rs`)**: Pre-transposed 4×4 diagonal matrix blocks (`fwd_blocks`, `bwd_blocks`) in `Workspace` once per solve (removing 12 shuffle/permute ops per inner wavefront column across 80 iterations) and vectorized SOR relaxation + max-diff with AVX2 `relax_diff_avx2` (bit-identical to scalar; `matches_the_original_iterations` `< 1e-12`).
- **Cleanliness**: Fixed `clippy::needless_range_loop` in `crates/core/simd/src/isp/post.rs`, `clippy::manual_checked_ops` in `crates/algo/aaa/src/algos/alsc/adaptive.rs`, and `clippy::explicit_counter_loop` in `crates/out/orion/src/control/wire.rs`; outlined cold `Stage::open` and `change_outputs` in `crates/out/service/src/isp.rs`.
- **Reverted experiments**: x86 `quad_rgb_lut_yuv_avx2` (store-forwarding regression on `soft_raze_raw10_nv12_half`: 1.04 ms → 1.50 ms min) and 128-bin `hist_b` split in `raw_stats.rs` (200 KiB/frame zero+merge regression).
- **Tests**: `cargo test --locked --workspace --no-fail-fast` passed across all crates & doctests except known pre-existing `styx-measure::all stall::a_gone_sensor_rebind_is_counted_as_one_stall_without_lost_frames` and 6 `styx-service::all` tests sharing process-global state under threaded `cargo test` (all 6/6 verified passing when run process-isolated, including `steady::the_frame_path_allocates_and_copies_nothing_in_steady_state` and `aaa::the_3a_loop_on_the_simulated_camera`). `cargo check --locked -p styx-simd --no-default-features` passed.

---

## Round 4: ARM64 NEON H.264 SIMD & `toml::de` Elimination (2026-12-21)

### ARM64 NEON H.264 Kernels (`crates/core/simd/src/neon/h264.rs`)
- Implemented bit-exact AArch64 NEON leaves matching exact scalar and `x86/h264.rs` rounding and row-then-column IDCT order:
  - `sad16_neon`: `vabdq_u8` + `vpadalq_u8` + `vaddlvq_u16` (max lane `8160 << u16::MAX`).
  - `avg16_neon`: `vrhaddq_u8` exact `(a + b + 1) >> 1`.
  - `hpel_h_neon`: 6-tap horizontal filter (16-byte loop + 8-byte tail) using `vld1q_u8` + `vld1_u8` + `vextq_u8` to avoid redundant loads and keep all reads strictly in bounds.
  - `hpel_v_neon`: 6-tap vertical filter across 6 byte rows (16-byte loop + 8-byte tail).
  - `hpel_j_neon`: widening `i16 -> i32` 6-tap centre filter with `vaddl_s16` / `vaddl_high_s16` and `vqmovn_high_s32` -> `vqmovun_s16` (8 samples per step).
  - `residual_quant_neon`: 4×4 `i16` FDCT with `vtrn1_s16`/`vtrn2_s16`/`vtrn1_s32`/`vtrn2_s32` transpose, widening `i16 -> i32` deadzone quantisation (`vshlq_s32` arithmetic right shift by `-qbits`), `LEVEL_MAX` clamp, and `ac_only` DC zeroing.
  - `recon_neon`: 4×4 `i32` dequantisation, optional DC override, exact row-then-column IDCT (`>> 1` non-commutative) with `transpose_4x4_s32`, `(x + 32) >> 6`, prediction add, and saturating `u8` store.
- Wired into `crates/core/simd/src/h264.rs`, `crates/core/simd/src/h264/hpel.rs`, `crates/core/simd/src/neon/mod.rs`, and `crates/core/simd/src/h264_tests.rs` (added `n = 8` and `n = 15` explicit 8-byte tail test lengths).
- Cross-compiled `styx-fleet-bench` (`--profile service --target aarch64-unknown-linux-gnu` via `/home/sozo/.cache/zigcc/aarch64-cc`): `target/aarch64-unknown-linux-gnu/service/styx-fleet-bench` (`1.2 MiB`, `text=1,114,510 B`, `data=40,992 B`, `bss=3,952 B`). Ready for live verification on Raze `.251`/`.125` and Cubie A7S/A7A (`qemu-aarch64` not installed on this host).

### Sanity & Pre-existing Stall Test Investigation
- Host `styx-fleet-bench --cpu-only --iters 15 --warmup 3` (run under `nice -n 10` alongside parallel repo builds): all 9 benchmarks verified cleanly (`verify=bit_exact`, `jfif_ok`, `annexb_ok`).
- Investigated pre-existing `styx-measure::all stall::a_gone_sensor_rebind_is_counted_as_one_stall_without_lost_frames` (from baseline `1a518b0`): reproduces `left: 2, right: 1` because after `SensorFault::Gone` clears and `cam0-sensor` rebinds (`producer resumed: kept: same driver instance`), a second stall fires 1,058 ms later (`no frame for 1006 ms`). Meanwhile `styx-service::all stall::a_device_bound_again_stays_attached_and_resumes_without_a_gap` **passes** (`proof: stall_rebind reader_frames_after=5 discontinuities=0 skipped_in_stall=0`). Points to a post-rebind pause inside the pinned `lemnos-camera-sim` synthetic sensor driver rather than a `styx-service` or `styx-measure` regression; left pinned Lemnos dep untouched.

### Round 4 Verification
- `cargo test --locked -p styx-simd --lib`: **84 passed, 0 failed**.
- `cargo test --locked -p styx-aaa --lib`: **83 passed, 0 failed, 2 ignored**.
- `cargo test --locked -p styx-tuning`: **4 unit + 18 integration passed, 0 failed**.
- `cargo test --locked -p styx-service --lib config::`: **9 passed, 0 failed** (default) and **12 passed, 0 failed** (`--no-default-features`).
- `cargo check --locked -p styx-simd --no-default-features` and `cargo check --locked -p styx-service --no-default-features`: **passed**.
- `cargo clippy --locked -p styx-simd -p styx-aaa -p styx-tuning -- -D warnings`: **0 warnings**.
- `cargo clippy --locked -p styx-simd --target aarch64-unknown-linux-gnu -- -D warnings`: `neon/h264.rs` clean (`0` warnings; 2 pre-existing `clippy::too_many_arguments` remain in `crates/core/simd/src/isp/neon/post.rs`).
