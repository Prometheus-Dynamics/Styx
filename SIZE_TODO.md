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

---

## Round 2: Dependency, Feature & Public-Hygiene Audit (2026-12-17)

### Checklist

- [x] **1. Bump & dedupe dependencies (`Cargo.lock`)**
  - Ran `cargo update` keeping all pinned git revisions intact (`Lemnos` `abcf8070`, `Daedalus` `14ee61df`, `Orion` `b1a557bc`); updated 20 crates.io packages (`autocfg`, `cc`, `cpufeatures`, `find-msvc-tools`, `hybrid-array`, `indexmap`, `mio`, `rustc-hash`, `serde`, `serde_core`, `serde_derive`, `socket2`, `tokio`, `tracing`, `tracing-attributes`, `tracing-core`, `version-compare`, `zlib-rs`, `zune-core`, `zune-jpeg`).
  - Audited all `14` duplicate package names in `Cargo.lock` (`566` packages, `552` unique names) via `cargo tree -d` / `cargo tree -i`: all workspace crates already use `thiserror 2.0.21` and every duplicate edge originates in pinned upstream crates (`bindgen` `0.70.1`/`0.72.1`, `hashbrown` `0.16.1`/`0.17.2`, `itertools` `0.13.0`/`0.15.0`, `libloading` `0.8.9`/`0.9.1`, `miniz_oxide` `0.8.9`/`0.9.1`, `nom` `7.1.3`/`8.0.0`, `rustc-hash` `1.1.0`/`2.1.5`, `shlex` `1.3.0`/`2.0.1`, `syn` `2.0.119`/`3.0.10`, `system-deps` `7.0.8`/`9.0.1`, `thiserror`/`thiserror-impl` `1.0.69`/`2.0.21` via `libcamera =0.8.0`, `toml_datetime` `0.6.11`/`1.1.3` & `winnow` `0.5.40`/`1.0.5` via `libcamera -> num_enum -> proc-macro-crate -> toml_edit 0.19.15`).

- [x] **2. External dependency feature cuts (`default-features = false`) & unused-dep check**
  - Added 14 shared crates.io entries (`flate2`, `jpeg-decoder`, `libc`, `libm`, `lz4_flex`, `png`, `rustix`, `serde`, `serde_json`, `thiserror`, `tokio`, `toml`, `zune-core`, `zune-jpeg`) with `default-features = false` in root `Cargo.toml` `[workspace.dependencies]`.
  - Converted all audited workspace crates (`crates/algo/{aaa,controller,tuning}`, `crates/core/{controls,format,frame,lemnos,math,simd}`, `crates/isp/{gpu,k230,pisp,rkisp,settings,soft}`, `crates/media/dng`, `crates/codec/{decode,jpeg}`, `crates/bridge/{gst,pipewire}`, `crates/camera/libcamera`, `crates/out/{daedalus-source,orion,service}`, `crates/tools/{measure,preview,record,tune}`) to `default-features = false` + minimal needed features while preserving SIMD/arch performance (`libm/arch`, `zune-jpeg` `x86`/`neon`).
  - Checked `RUSTFLAGS="-W unused-crate-dependencies"` across `--workspace --all-features --lib --bins` and default features: only `styx-math` in `no_std` crates (`styx-aaa`, `styx-dng`, `styx-simd`) and example-target deps in `styx-examples` (`styx-daedalus`, `daedalus-cpu-author`, `styx-jpeg`) warn under host `std` lib checks; zero genuinely unused dependencies remain.

- [x] **3. Internal `[features]` cut audit & bare-metal `no_std` verification**
  - Verified `cargo check --locked` across:
    - `styx-simd`: `--no-default-features`, default, `mcu-extra`, `ae-awb`, `bayer8`, `jpeg-enc`, `mcu-extra,ae-awb,bayer8,jpeg-enc`, and `--all-features`.
    - `styx-service`: `--no-default-features`, `pisp,aaa,simd`, `v4l2`, `soft,aaa,simd`, default, and `--all-features`.
    - `styx-soft --no-default-features`, plus all 12 `no_std = true` crates (`aaa`, `controller`, `controls`, `format`, `frame`, `math`, `nostd-smoke`, `simd`, `settings`, `dng`, `group`, `wire`) with `--no-default-features --target thumbv7em-none-eabihf`.
    - Workspace scripts: `scripts/one-shm.py` (`7` shm crates, `169` Lemnos crates at `abcf8070`), `scripts/test-layout.py files`, and `scripts/test-layout.py shared-state`.
  - Re-measured release/service binaries after Round 2:
    - `styx-orion-bridge` (`control`, `--profile service`): `1,143,432` B -> **`1,122,336` B** (`-21,096` B / `-1.8%` from `serde` `alloc`-only + `serde_json` `default-features = false, features = ["alloc"]`).
    - `libstyx_capi.so` (`--release`, `unwind`): `1,431,184` B -> **`1,430,816` B** (`-368` B).
    - `styx-tune` (`--profile service`): `1,169,944` B -> **`1,169,800` B** (`-144` B).
    - `styx-service` (`--no-default-features`, `--profile service`): `1,406,296` B -> **`1,406,248` B** (`-48` B); default `2,731,312` B; `pisp,aaa,simd` `2,307,992` B; `styx-record` `502,968` B.

- [x] **4. Public-hygiene & anti-leak scrub**
  - Scrubbed local machine paths, worktree/cache paths, target kit paths, internal coordination labels, and stale revision notes across `AGENTS.md`, `TODO.md`, `crates/isp/rkisp/Cargo.toml`, `crates/out/orion/tests/common/mod.rs`, `crates/tools/measure/docs/board-run.md`, `docs/perf-campaign.md`, `scripts/{ab-target.sh,area.sh,cargo-home.sh,gate.py,gate.sh,pr-status.py,seed-bake.sh}`, and `testing/exposure-middle/RUN-SHEET.md` in favor of portable env vars (`$REPO_ROOT`, `$STYX_AREA`, `$STYX_TARGETS_DIR`, `$TMPDIR`, `${XDG_CACHE_HOME:-$HOME/.cache}/styx`). Verified zero remaining matches across all non-binary tracked files.

- [x] **5. Round 2 Verification**
  - `cargo test --locked -p styx-service --no-default-features --features pisp,aaa,simd --lib`: `101` passed, `0` failed.
  - `cargo test --locked -p styx-simd`: `75` passed + `1` policy (`0` failed); `--all-features`: `332` passed + `1` policy (`0` failed).
  - `cargo test --locked --workspace --doc --all-features`: all doctests passed (`0` failed).
  - `cargo nextest run --locked --workspace --all-features -j 3 --no-fail-fast`: `1,874` passed, `16` skipped, `1` failed (`styx-measure::all stall::a_gone_sensor_rebind_is_counted_as_one_stall_without_lost_frames`, pre-existing on baseline).


---

## Round 3: Symbol Bloat Audit, Outlining & Clippy Cleanliness (2026-12-20)

### Top Symbol Audit (`target/service/styx`, prior `Dec 18` build)
- Total `.text`: `3,559,121 B` (`data`: `73,153 B`, `bss`: `3,720 B`).
- Largest symbol buckets:
  - `toml::de` (`ValueDeserializer` monomorphizations): **`517,231 B` (`663` symbols, `14.5%` of `.text`)** — primary future size target.
  - `styx_orion`: `219,011 B` (`178` symbols).
  - `curve25519` / `ed25519` / `sha2`: `95,849 B` (`54` symbols).
  - `serde_json`: `76,078 B` (`192` symbols).
  - `std::backtrace_rs`: `46,546 B` (`28` symbols).
- Largest single functions: `styx_service::isp::run` (`48.6 KiB`), `styx_orion::bridge_cli::linux_main::run` (`30.9 KiB`), `styx_service::worker::run` (`30.4 KiB`), `styx_service::worker::pump_frames` (`29.4 KiB`), `<Agc as Algorithm>::process` (`25.7 KiB`).

### Final `--profile service` ELF Sizes (HEAD `1084b44` + Round 3)
| Artifact | File Size | `text` | `data` | `bss` | Notes |
|---|---:|---:|---:|---:|---|
| `target/service/styx` (default) | `3,784,352 B` | `3,700,271 B` | `79,225 B` | `3,952 B` | Rebuilt from `1084b44` (includes post-`Dec 18` `a805396` / `c3a2abf` changes + Round 3 SIMD/3A + cold `isp.rs` outlining) |
| `target/service/styx-service` (default) | `2,906,328 B` | `2,833,462 B` | `68,033 B` | `1,296 B` | Rebuilt from `1084b44` + Round 3 |

*(Prior on-disk `target/service/styx` was from `Dec 18 04:25`, before commits `a805396`, `c3a2abf`, `42a2170`, and `1084b44`.)*

### Cleanliness Fixes
- Outlined cold setup paths `Stage::open` and `change_outputs` with `#[inline(never)]` in `crates/out/service/src/isp.rs` (keeps hot `stage.frame` loop leaner without altering runtime speed).
- Cleared all clippy warnings across `styx-simd`, `styx-aaa`, `styx-h264`, `styx-soft`, `styx-jpeg`, `styx-service`, `styx`, `styx-orion`, `styx-record`, `styx-tune`, `styx-preview`, and `styx-measure` (`--lib --bins`):
  - `crates/core/simd/src/isp/post.rs:176` (`needless_range_loop`)
  - `crates/algo/aaa/src/algos/alsc/adaptive.rs:968` (`manual_checked_ops`)
  - `crates/out/orion/src/control/wire.rs:738` (`explicit_counter_loop`)
- Verified `cargo check --locked -p styx-simd --no-default-features` passes cleanly.

---

## Round 4: Eliminating `toml::de` (`517 KiB`) from `styx` and `styx-service` (2026-12-21)

### Approach
- Audited `toml` dependency edges: `styx` and `styx-service` pulled in `toml`, `toml_parser`, `toml_datetime`, `winnow`, and `serde_spanned` solely for two `toml::from_str` call sites (`styx_tuning::parse_toml` and `styx_service::config::Config::parse`), while `serde_json` (`features = ["alloc", "float_roundtrip"]`) was already compiled into both binaries via `styx-aaa` and `styx-orion`.
- Added zero-dependency strict TOML-to-JSON translator `crates/algo/tuning/src/toml_lite.rs` (handling comments, CRLF/LF, bare/quoted/dotted keys, `[table]`/`[[array_of_tables]]` with strict redefinition/duplicate checks, basic/literal/multiline strings with full escapes, booleans, decimal/hex/oct/bin integers with underscores and range checks, floats, arrays, and inline tables).
- Moved `toml` from `[dependencies]` to `[dev-dependencies]` in `crates/algo/tuning/Cargo.toml` and `crates/out/service/Cargo.toml`, replacing runtime parsing with `toml_lite::toml_to_json` + existing `serde_json::from_str` (keeping all `serde::Deserialize` derives untouched). Shared the single `toml_lite.rs` file across `styx-service` (`use styx_tuning::toml_lite` with `aaa`, `#[path = "../../../algo/tuning/src/toml_lite.rs"]` without `aaa`).
- Confirmed via `cargo tree --locked -p styx -e normal` and `-p styx-service -e normal` that `toml`, `toml_parser`, `toml_datetime`, `winnow`, and `serde_spanned` are completely absent from both binaries.
- Verified exact parity against the real `toml` crate across every bundled file in `data/tuning/*.toml` (JSON `Value` and `styx_aaa::Tuning` equality), syntax edge cases, and 18 invalid-TOML rejection cases.

### Before vs. After `--profile service` ELF Sizes (`llvm-size`)

| Artifact | Before File | After File | File Delta | Before `.text` | After `.text` | `.text` Delta |
|---|---:|---:|---:|---:|---:|---:|
| `target/service/styx` | `3,784,352 B` | **`3,387,824 B`** | **`-396,528 B` (`-10.5%` / `-387.2 KiB`)** | `3,700,271 B` | **`3,307,577 B`** | **`-392,694 B` (`-10.6%` / `-383.5 KiB`)** |
| `target/service/styx-service` | `2,906,328 B` | **`2,546,896 B`** | **`-359,432 B` (`-12.4%` / `-351.0 KiB`)** | `2,833,462 B` | **`2,477,005 B`** | **`-356,457 B` (`-12.6%` / `-348.1 KiB`)** |

*Additional sections:* `styx` `data` `79,225 → 75,369 B`, `bss` `3,952 → 3,168 B`; `styx-service` `data` `68,033 → 65,001 B`, `bss` `1,296 → 4,392 B`.

### Cross-compiled Artifact
- `target/aarch64-unknown-linux-gnu/service/styx-fleet-bench`: `1.2 MiB`, `text=1,114,510 B`, `data=40,992 B`, `bss=3,952 B`.
