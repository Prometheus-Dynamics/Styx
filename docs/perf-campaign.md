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
