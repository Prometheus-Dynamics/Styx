# Styx Code-Size & Footprint Optimization Tracker

Branch: `dev`

## Baseline vs Final Metrics (2026-12-17)

| Metric | Baseline (`1a518b0`) | Final (`dev`) | Delta |
| --- | --- | --- | --- |
| **Repository files** | `1,365` files (`19.4 MB`) | `1,035` files (`15.13 MB` / `14.43 MiB`) | `-330` files (`-4.27 MB`, `-22.0%`) |
| **Rust LOC** | `421,413` | `349,210` | `-72,203` (`-17.1%`) |
| **`Cargo.lock`** | `566` pkgs (`14` dup names) | `566` pkgs (`14` upstream-only dup names) | `0` Styx dup edges |
| **`vendor/rustix`** | `335` files, `74,322` LOC (`2.25 MiB`) | `0` files, `0` LOC (deleted) | `-335` files, `-74,322` LOC (`-2.25 MiB`) |
| **`libstyx_simd.rlib`** | `18.15 MiB` (`18,973,804` B debug) | `6,675,184` B debug (`6.37 MiB`) / `4,294,722` B release (`4.10 MiB`) | `-12,298,620` B debug (`-64.8%`) |
| **`libstyx_capi.so` (`--release`, `unwind`)** | `1,450,560` B | `1,431,184` B | `-19,376` B (`-1.3%`) |
| **`styx-service` (default, `--profile service`)** | `3,068,096` B (`--release`) | `2,730,704` B | `-337,392` B (`-11.0%`) |
| **`styx-service` (Raze Pi5 `pisp,aaa,simd`)** | `3,068,096` B (`--release`) | `2,307,480` B | `-760,616` B (`-24.8%`) |
| **`styx-service` (`--no-default-features`)** | `3,068,096` B (`--release`) | `1,406,296` B | `-1,661,800` B (`-54.2%`) |
| **`styx-tune` (`--profile service`)** | `1,305,392` B (`--release`) | `1,169,944` B | `-135,448` B (`-10.4%`) |
| **`styx-record` (`--profile service`)** | `520,824` B (`--release`) | `500,976` B | `-19,848` B (`-3.8%`) |
| **`styx-orion-bridge` (`control`, `--profile service`)** | `1,197,632` B (`--release`) | `1,143,432` B | `-54,200` B (`-4.5%`) |

---

## Optimization Checklist

- [x] **1. Feature-gate uncalled bulk in `styx-simd` (`59c3585`)**
  - Kept active `rotate*` / `flip_h_*` / `isp` kernels always enabled; gated unused `mcu-extra`, `ae-awb`, `bayer8`, `jpeg-enc`, and `font8x8` behind opt-in Cargo features in `crates/core/simd/Cargo.toml`.
  - Collapsed 12 repeated band loops in `crates/core/simd/src/mcu/extra.rs` via `band_rows_lut` / `checked_band_rows`.
  - Reduced `target/debug/libstyx_simd.rlib` from `18,973,804` B to `6,675,184` B (`-64.8%`) and `target/release/libstyx_simd.rlib` to `4,294,722` B (`4.10 MiB`); `cargo test -p styx-simd` (`75` unit + `1` policy) and `--all-features` (`332` unit + `1` policy) passed.

- [x] **2. Remove `vendor/rustix` (`ce08cae`)**
  - Replaced `rustix::fs::sync_file_range` with `crates/tools/record/src/sync_range.rs` (`libc::sync_file_range` on Linux + pipe `ESPIPE` unit test).
  - Removed `[patch.crates-io] rustix` and `exclude = ["vendor/*"]` from `Cargo.toml`, deleted `vendor/rustix/` (`335` files, `74,322` LOC, `2.25 MiB`).

- [x] **3. Prune/compress oversized test fixtures & unloaded `data/tuning/ov9782.json` (`04ec7fc`)**
  - Deleted unused `data/tuning/ov9782.json` (`180,895` B).
  - Compressed large test fixtures (`replay-sim.jsonl` `2.35 MB -> 595 KB`, `dev-expected.jsonl` `461 KB -> 38.5 KB`, `alsc_gs_reference.json` `119 KB -> 53 KB`, `awb-tie-replay.jsonl` `78 KB -> 28 KB`, `tie-tuning.json` `39 KB -> 10 KB`, `awb-tie.jsonl` `25 KB -> 9 KB`, 6× `raze2-*.csv` `424 KB -> 173 KB`, 6× `dev-frame*.bin` `100 KB -> 5.4 KB`) using `flate2` (`zlib-rs`) in `[dev-dependencies]`.

- [x] **4. `panic = "abort"` service profile + erase cold wrappers + trim `toml`/`serde` (`c126756`)**
  - Added `[profile.service]` (`inherits = "release"`, `panic = "abort"`) in `Cargo.toml`, keeping `[profile.release]` (`panic = "unwind"`) for `styx-capi`.
  - Type-erased `styx-capi::guard` via `guard_dyn(&mut dyn FnMut() -> Res<()>)` and `styx-service::with_slot` via `with_slot_dyn(..., &mut dyn FnMut(&Slot) -> Vec<String>)`.
  - Replaced `#[serde(untagged)]` derives with manual `Deserialize` visitors in `styx-aaa` (`Pwl`), `styx-service` (`UserSpec`/`GroupSpec`, `Setting`), and shared non-inline `styx_tuning::parse_toml` across `styx-tuning` and `styx-tune`.

- [x] **5. Feature-gate board/camera/ISP backends in `crates/out/service` & `crates/camera/select` (`a492aad`)**
  - Added opt-out features (`default = ["v4l2", "libcamera", "pisp", "soft", "simd", "aaa"]`) with `aaa_stub.rs`, `be_hub_stub.rs`, and scalar rotation fallback when `simd` is disabled, preserving full default compatibility.
  - Measured `styx-service` (`--profile service`): default `2,730,704` B, Raze Pi5 (`pisp,aaa,simd`) `2,307,480` B (`-15.5%` vs default, `-24.8%` vs baseline), minimal raw (`--no-default-features`) `1,406,296` B (`-54.2%` vs baseline).

- [~] **6. Deduplicate cold plumbing & prune unused deps (`b2b064b`, `4fb189f`)**
  - Deduplicated folder-replayer setup/pool/timeline/acquire plumbing into `crates/tools/record/src/folder.rs` (shared by `jpeg_folder.rs` and `png_folder.rs`), CAPI close/control getters/text helpers in `crates/bridge/capi/src/surface.rs` (`close_box`, `controls_put`, `controls_text`), `LocalLink::ask` in `crates/bridge/capi/src/camera.rs`, and `copy_lines` in `crates/out/service/src/control.rs`.
  - Pruned unused `lemnos-contract-camera-frames` and moved `lemnos-contract-camera-sensor` to `[dev-dependencies]` in `crates/core/lemnos/Cargo.toml`; made `styx-settings` optional in `styx-service`.
  - Partial (`[~]`): kept `styx-math` in `styx-aaa`/`styx-dng`/`styx-simd` (required for `no_std` builds despite `unused_dependencies` lint under `std`) and retained the 14 `Cargo.lock` duplicate package names, as every duplicate edge originates in pinned upstream third-party crates (`bindgen`, `libcamera`, `system-deps`, `png`/`flate2`, `naga`/`wgpu`).

- [x] **7. Final Verification & Reporting**
  - `cargo nextest run --locked --workspace --all-features -j 3 --no-fail-fast`: `1,874` passed, `16` skipped, `1` failed (`styx-measure::all stall::a_gone_sensor_rebind_is_counted_as_one_stall_without_lost_frames`, verified pre-existing on baseline `1a518b0`).
  - `cargo test --locked --workspace --doc --all-features`: all doctests passed.
  - `cargo test -p styx-service --no-default-features --features pisp,aaa,simd --lib`: passed.
