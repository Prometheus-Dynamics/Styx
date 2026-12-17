# Styx Code-Size & Footprint Optimization Tracker

Branch: `dev`

## Baseline Metrics (2026-12-17)

- **Repository files**: `1,365` files (`19.4 MB`)
- **Rust LOC**: `421,413`
- **`Cargo.lock`**: `566` packages (`14` duplicate versions)
- **`vendor/rustix`**: `335` files, `74,322` LOC (`2.25 MiB`)
- **`styx-simd`**: `116,374` LOC (`18.15 MiB` `.rlib`)
- **Test fixtures & tuning data**: `3.90 MiB` uncompressed test fixtures, `data/tuning/ov9782.json` (`177 KB`)

---

## Optimization Checklist

- [ ] **1. Feature-gate uncalled bulk in `styx-simd` (`116,374` LOC, `18.15 MiB` rlib)**
  - Keep active rotate / used functions always enabled.
  - Gate unused MCU / AE-AWB / heavy ISP / JPEG encoder modules behind explicit opt-in Cargo features so default `styx-simd` builds do not compile 116k LOC of unreferenced code.
  - Collapse repeated band variants where applicable and keep `--all-features` / feature-enabled tests green.

- [ ] **2. Remove `vendor/rustix` (`335` files, `74,322` LOC, `2.25 MiB`)**
  - Replace `sync_file_range` usage (`crates/tools/record/src/queued.rs`, `tests/sync_range.rs`, `examples/channel_cost.rs`) with a tiny `libc::sync_file_range` wrapper (on Linux) or standard upstream `rustix` crate version already in `Cargo.lock`.
  - Remove `[patch.crates-io] rustix` and delete `vendor/rustix/`.

- [ ] **3. Prune/compress `3.90 MiB` uncompressed test fixtures & unloaded `data/tuning/ov9782.json` (`177 KB`)**
  - Inspect all references to oversized fixtures and `data/tuning/ov9782.json`.
  - Compress large raw/PPM fixtures or generate synthetic frames deterministically in tests (verifying every test passes) and delete unused fixtures.

- [ ] **4. `panic = "abort"` release binary profile + erase cold CAPI/service wrappers + trim `toml`/`serde`**
  - Add a `panic = "abort"` release/service profile for Styx binaries (`styx-service`, `styx-tune`, `styx-record`, `styx-orion-bridge` — keep `styx-capi` safe with `unwind` if required by C callers).
  - Erase `styx-capi::guard` (`36×`, `51.7 KB`) and `styx-service::with_slot` (`21×`, `38.4 KB`) to `&mut dyn FnMut`.
  - Reduce `toml` + `serde` deserializer monomorphization in `styx-tuning`, `styx-service`, and `styx-tune`.

- [ ] **5. Feature-gate board/camera/ISP backends in `crates/out/service/Cargo.toml`**
  - Gate `styx-v4l2`, `styx-pisp`, `styx-soft`, `styx-simd`, `styx-libcamera`, `styx-aaa` behind clean Cargo features defaulting to full compatibility while allowing lean board-specific builds (e.g., Raze Pi5 without redundant backends).
  - Measure both default and board-trimmed `styx-service` binary sizes.

- [ ] **6. Deduplicate cold ISP stage / bridge / folder-replayer plumbing & prune unused deps across 14 crates**
  - Factor shared boilerplate across ISP stages, bridges, folder replayers, and flicker helpers.
  - Prune unused `Cargo.toml` dependencies across the workspace crates and clean up `Cargo.lock` duplicate edges.

- [ ] **7. Final Verification & Reporting**
  - Run workspace tests (`cargo test` and `--all-features` where needed).
  - Build release binaries (`styx-service`, `styx-tune`, `styx-capi`) and record exact before/after byte & LOC numbers.
