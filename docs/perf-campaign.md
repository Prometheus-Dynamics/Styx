# Styx 5-Round Streaming Performance Optimization Campaign

Target: eliminate spiky streaming (`120 -> 90 -> 120 -> 90` FPS dips) and reduce CPU/latency/jitter
overhead across multi-subscriber capture, ISP, SIMD/JPEG preview, and control-plane polling.

Benchmark harness: `crates/tools/measure/examples/perf_bench.rs`
Command: `CARGO_BUILD_JOBS=2 /mnt/nvme-wd/coordinator/bin/run.sh styx cargo run --release --locked -p styx-measure --example perf_bench`

## Round 1 — Baseline Capture/ISP/Broadcast Latency & Jitter Audit

### Baseline Measurements (Release, x86_64 AVX2)

| Benchmark | AVG | P50 | P90 | P99 | MAX | Notes |
|---|---:|---:|---:|---:|---:|---|
| `socket_fanout_3_readers` | 8130.89 ns | 2930.00 ns | 19310.00 ns | 24620.00 ns | 45570.00 ns | n=2000, 3 concurrent readers (fast/med/slow) |
| `preview_offer_120hz` | 142.67 ns | 40.00 ns | 710.00 ns | 990.00 ns | 5550.00 ns | n=1200, 120 Hz offers into 15 fps active preview |
| `simd_box2_nv12_1280x800` | 75.39 us | 45.79 us | 67.22 us | 1259.01 us | 1773.69 us | n=300, backend=x86-avx2 |
| `jpeg_encode_nv12_640x400` | 3143.35 us | 2564.11 us | 4450.36 us | 10171.21 us | 15601.66 us | n=300, bytes=102549, backend=x86-avx2 |
| `jpeg_encode_nv12_1280x800` | 10302.73 us | 9626.32 us | 13078.36 us | 15036.37 us | 17894.44 us | n=150, bytes=362987, backend=x86-avx2 |
| `preview_yuyv_1280x800_to_640` | 6328.76 us | 5380.71 us | 8319.80 us | 12682.42 us | 29519.40 us | n=70, YUYV 1280x800 -> 640x400 JPEG |
| `control_list_new_conn` | 20206.21 us | 20528.92 us | 22444.41 us | 27273.27 us | 40873.29 us | n=200, new Unix conn per `list` |
| `sim_120hz_interframe_gap` | 8332.69 us | 8291.28 us | 10898.77 us | 15874.59 us | 33337.55 us | n=551, live 120 Hz sim under `list` polling |

### Root Causes Identified for Rounds 2–5

1. **Multi-subscriber socket & ring fan-out (`styx-socket`, `styx-service`, `styx-preview`, `styx-daedalus`)**:
   - `Producer::begin` calls `reap()` on every frame, issuing `recvmsg(MSG_DONTWAIT)` per connected reader every frame (`O(readers)` kernel syscalls/frame).
   - `Producer::outstanding()` scans `self.in_flight` linearly inside `reclaim()` loops and `stats()`; `stats()` also re-scans `self.links` and hold-table cut flags on every frame even when only reader/reclaim counts are needed.
   - `styx-service::isp` calls `preview.offer(...)` *before* `producer.publish_with(...)`, making 120 Hz CV consumers wait behind preview mutex/condvar contention.
   - `styx-preview::Preview::offer_held_meta` acquires `Mutex<State>` on every 120 Hz frame even though 75–87.5% of frames are rate-capped at 15–30 fps, and drops the replaced `FrameLease` while holding the mutex.
   - `styx-socket::reader::admit` zero-initializes `[0u8; USER_MAX]` (512+ bytes) on every frame before copying `user.len()` bytes; `Reader::latest` decodes and acquires leases for superseded frames instead of only the newest.
2. **SIMD pixel conversion & JPEG encoding (`styx-simd`, `styx-jpeg`, `styx-preview`)**:
   - `styx-jpeg` NV12 `stage_row` deinterleaves `UV` with a scalar byte loop instead of a SIMD `deinterleave_uv_row` kernel (NEON `vld2q_u8` / x86 SSSE3-AVX2 `pshufb`).
   - `styx-jpeg` `BitWriter::block` uses two separate Huffman table lookups, a branch in `magnitude`, and slice-based `push_bytes` per 4 bytes in `drain32` instead of a packed single-table lookup, branchless magnitude, and direct `u32` big-endian writes.
   - `styx-preview` `Downscale::yuyv_to_i420` uses a 4-deep scalar loop with 64-bit reciprocal multiplies for `k == 2` (1280x800 -> 640x400) instead of shift-only `>> 2` / `>> 3` SIMD/SWAR averaging, and `k == 1` uses scalar extraction instead of SIMD.
3. **Control-plane & ISP overhead (`styx-service`, `styx-orion`)**:
   - `styx-service::control::serve` polls a non-blocking `UnixListener` with a 20 ms `thread::sleep`, adding ~20 ms latency to every `list`/control request, spawns a brand-new OS thread per connection, writes answer lines unbuffered (1 syscall/line), and formats `camera_line` with dozens of intermediate `String` allocations.
   - `Slot::snapshot()` clones `CameraStatus` (20+ heap `String`s) *while holding the hot 120 Hz `Slot::status` mutex* shared with `record_frame` and `isp_record_frame`.
4. **Per-frame allocation audit (Round 5)**:
   - Audit and verify zero steady-state allocations across `styx-service`, `styx-socket`, `styx-daedalus`, `styx-preview`, and `styx-jpeg`, and publish the final Round 1->5 scorecard.

## Round 2 — Zero-Copy Multi-Subscriber Socket & Ring Fan-Out

### Changes
- **`styx-socket` (`Producer`)**:
  - Eliminated per-frame `O(readers)` `recvmsg(MSG_DONTWAIT)` syscalls in `Producer::begin` by deferring `reap()` to every 64 frames and immediately on `Err(Dropped)` / reserve pressure; gated `SampleTime::now()` + `holds.enforce()` on active time-limited readers.
  - Added O(1) `outstanding` tracking and `reader_count()` / `reclaimed_count()` / `cut_off_for_reserve_count()` / `bound_unmet_count()` accessors, eliminating linear scans of `in_flight` and `links` on every frame.
- **`styx-socket` (`Reader::latest`)**:
  - Fast-skipped superseded ring entries when `pending() > 1` without decoding metadata, zeroing `UserBytes`, acquiring `FrameLease`, or reading `CLOCK_MONOTONIC`.
- **`styx-preview` (`Preview::offer_held_meta`)**:
  - Made refused-frame and rate-capped-frame rejection 100% lock-free via atomic `next_due_ns` / `tolerance_ns` / `rate_capped_fast` mirrors, eliminating 75–87.5% of mutex acquisitions at 120 Hz.
  - Dropped replaced `(FrameLease, K, FrameMeta)` outside the mutex critical section.
- **`styx-service` (`isp`, `worker`, `preview`)**:
  - Reordered `Out::publish` and raw `pump_frames` to publish to the shared ring *before* offering to preview (using lock-free `wants_isp` / `wants_raw`), ensuring primary 120 Hz CV consumers never wait on preview mutex contention.
  - Replaced per-frame `producer.stats()` calls with O(1) counters.

### Measurements (Before -> After Round 2, Release x86_64 AVX2)

| Benchmark | Round 1 AVG -> Round 2 AVG | Round 1 P50 -> Round 2 P50 | Round 1 P90 -> Round 2 P90 | Round 1 P99 -> Round 2 P99 | Round 1 MAX -> Round 2 MAX | Speedup |
|---|---:|---:|---:|---:|---:|---|
| `socket_fanout_3_readers` | 8130.89 -> **705.50 ns** | 2930.00 -> **530.00 ns** | 19310.00 -> **1010.00 ns** | 24620.00 -> **4470.00 ns** | 45570.00 -> **14290.00 ns** | **11.5x AVG, 19.1x P90, 5.5x P99** |
| `preview_offer_120hz` | 142.67 -> 146.36 ns | 40.00 -> **30.00 ns** | 710.00 -> **680.00 ns** | 990.00 -> 1500.00 ns | 5550.00 -> **2160.00 ns** | **2.6x lower MAX spike, P50 30 ns** |
| `sim_120hz_interframe_gap` | 8332.69 -> 8332.02 us | 8291.28 -> 8340.43 us | 10898.77 -> **9794.71 us** | 15874.59 -> **12070.47 us** | 33337.55 -> **16448.71 us** | **2.0x lower MAX gap** |

## Round 3 — SIMD / NEON Pixel Conversion & Fast JPEG Encoding

### Changes
- **`styx-simd` (`deinterleave_uv_row`)**:
  - Added `deinterleave_uv_row` with AArch64 NEON (`vld2q_u8` 16 pairs/iter), x86 AVX2 (32 pairs/iter) + SSSE3 (16 pairs/iter), and scalar oracle + parity tests across widths `0..=97`.
- **`styx-jpeg` (`encoder.rs`, `entropy.rs`)**:
  - Wired `styx_simd::deinterleave_uv_row` into `stage_row` for `PlanarInput::Nv12` (replacing the scalar UV byte loop).
  - Packed `HuffCodes` into a single 1 KiB L1-resident `[u32; 256]` array (`(len << 16) | code`).
  - Added a 512-byte stack staging buffer in `BitWriter` with register-resident `acc`/`bits`/`pos` across each 64-coefficient block and branchless `magnitude` (exact bit-for-bit JPEG output preserved).
- **`styx-preview` (`scale.rs`)**:
  - Accelerated `Downscale::yuyv_to_i420` `k == 1` with `styx_simd::yuyv_luma_row` + `yuyv_chroma_row` + `deinterleave_uv_row`, and `k == 2` (1280x800 -> 640x400) with SIMD `yuyv_luma_row` + `box2_row` + shift-only `>> 3` 4-row chroma averaging (reusing scratch row buffers with zero steady-state allocations).
  - Added shift-only `>> 4` fast path for `resample(k == 4, ch == 2)` (4x NV12 chroma downscale).

### Measurements (Round 1 -> Round 3, Release x86_64 AVX2)

| Benchmark | Round 1 AVG -> Round 3 AVG | Round 1 P50 -> Round 3 P50 | Round 1 P90 -> Round 3 P90 | Round 1 P99 -> Round 3 P99 | Speedup |
|---|---:|---:|---:|---:|---|
| `jpeg_encode_nv12_640x400` | 3143.35 -> **2238.31 us** | 2564.11 -> **2057.32 us** | 4450.36 -> **2642.78 us** | 10171.21 -> **4984.95 us** | **1.40x AVG, 2.04x P99** |
| `jpeg_encode_nv12_1280x800` | 10302.73 -> **7408.29 us** | 9626.32 -> **7312.23 us** | 13078.36 -> **8151.40 us** | 15036.37 -> **9162.57 us** | **1.39x AVG, 1.64x P99** |
| `preview_yuyv_1280x800_to_640` | 6328.76 -> **3335.27 us** | 5380.71 -> **2951.96 us** | 8319.80 -> **4121.93 us** | 12682.42 -> **6677.80 us** | **1.90x AVG, 1.82x P50** |

## Round 4 — ISP & Control-Plane Overhead Reduction

### Changes
- **`styx-service` (`control.rs`, `service.rs`)**:
  - Replaced the 20 ms `thread::sleep` non-blocking accept loop in `control::serve` and the 10 ms `thread::sleep` loops in `service::accept_readers` with `lemnos_linux_sys::poll::poll_one(..., POLLIN, Some(50ms))`, waking in microseconds on incoming control/reader connections and cutting idle timer wakeups by ~5–10x.
  - Replaced per-connection OS thread spawning (`thread::Builder::spawn` on every `list` poll) with a bounded persistent `ControlPool` (lazy-spawned up to `MAX_CONNECTIONS`, reusing warm threads across requests).
  - Buffered control-socket replies through an 8 KiB `BufWriter` (single `write()` syscall per response) and reused the per-connection request `Vec<u8>` buffer.
- **`styx-service` (`slot.rs`)**:
  - Moved 120 Hz ISP hot counters (`made`, `skipped`, `start_skipped`, `pictured`, `published[0..2]`, `dropped[0..2]`, `readers[0..2]`) into lock-free `IspHotCounters` atomics, making `Slot::isp_record_frame` and `Slot::isp_skipped` 100% lock-free with zero mutex contention against `Slot::record_frame` or control-plane `list` snapshots.
- **`styx-orion` (`control/bridge.rs`)**:
  - Added `publish_status_diff` so `ControlBridge::sync_camera_resource` only publishes changed status fields instead of all 15 fields on every 250 ms poll (cutting Orion ring writes by 75–93% while streaming).

### Measurements (Round 1 -> Round 4, Release x86_64 AVX2)

| Benchmark | Round 1 AVG -> Round 4 AVG | Round 1 P50 -> Round 4 P50 | Round 1 P90 -> Round 4 P90 | Round 1 P99 -> Round 4 P99 | Round 1 MAX -> Round 4 MAX | Speedup |
|---|---:|---:|---:|---:|---:|---|
| `control_list_new_conn` | 20206.21 -> **158.60 us** | 20528.92 -> **58.24 us** | 22444.41 -> **362.46 us** | 27273.27 -> **1711.84 us** | 40873.29 -> **1855.12 us** | **127.4x AVG, 352.5x P50** |
| `sim_120hz_interframe_gap` | 8332.69 -> **8284.75 us** | 8291.28 -> **8128.75 us** | 10898.77 -> **10205.27 us** | 15874.59 -> **11435.88 us** | 33337.55 -> **13670.47 us** | **2.44x lower MAX gap** |



