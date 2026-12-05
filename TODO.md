# Styx `next`: what is open, and the record

Work lands on `next` directly. Sections A to H are the record of how `next` was built: each row
has a brief in `docs/prs/`, and `python3 scripts/pr-status.py` lists them. Needs named `X<n>` are
outside blocks, listed in `docs/design.md`.

## Open now (2026-12-04)

Each row is on the coordinator's word, in this order. The full text of each is in its section below.

1. Pins: Daedalus is at `826cbeca` (round 2). Lemnos (`daa163ae`) moves to `553b481c` in one
   commit with Orion (`d409789e`), once an Orion revision pins that Lemnos: `styx-orion` hands
   Orion the shared-ring types, so both must take them from one Lemnos (`scripts/one-shm.py`).
2. `PV-REPIN-CHAIN` (section F): after the pins.
3. H6: libcamera on a CM5. Waits on Gaia's `cm5-libcamera` image and a board slot. The kit is
   staged outside the repository.
4. Q3: the white-balance "outside" check under a warm lamp. Waits on a board slot.
5. H2b: ZERO 3E hardware encode. The off-board half is done; waits on the board.
6. H3: K230D camera. Not started; waits on a K230D slot.

Round 1 of 2026-12-04, landed: the plugin tests find their library in cargo 1.100's build layout
and the C proof follows the controls (ten tests red since `ed278c84`); the licence is
GPL-2.0-or-later; the docs describe the current shape; the gate's names check covers the general
layers only.

## A. Foundation

The frame type, formats, kernels, the Lemnos client and one simulated camera. Everything else builds on these.

- [x] [A1](docs/prs/A1.md) FrameLease, slimmed (wave 1; needs nothing)
- [x] [A2](docs/prs/A2.md) Formats (wave 1; needs nothing)
- [x] [A3](docs/prs/A3.md) SIMD kernels (wave 2; needs A1, A2)
- [x] [A4](docs/prs/A4.md) Controls and metadata (wave 2; needs A1)
- [x] [A5](docs/prs/A5.md) Lemnos client for cameras (wave 2; needs A1, X1)
- [x] [A6](docs/prs/A6.md) One simulated camera (wave 3; needs A5)
- [x] [A7](docs/prs/A7.md) no_std check (wave 2; needs A1, A2)

## B. Cameras

Every way a camera comes up: native on Lemnos, libcamera, V4L2, and the choice between them.

- [x] [B1](docs/prs/B1.md) Native: find and assemble a camera (wave 3; needs A5)
- [x] [B2](docs/prs/B2.md) Native: modes and start order (wave 4; needs B1)
- [x] [B3](docs/prs/B3.md) Native: controls on frame identities (wave 5; needs B2, A4)
- [x] [B4](docs/prs/B4.md) Native USB cameras (wave 3; needs A5)
- [x] [B5](docs/prs/B5.md) libcamera backend (wave 3; needs A1, A4)
- [x] [B6](docs/prs/B6.md) V4L2 backend, on lemnos-v4l2 (wave 3; needs A1, A4, X6)
- [x] [B7](docs/prs/B7.md) Choosing a backend (wave 4; needs B1, B5, B6)
- [x] [B8](docs/prs/B8.md) Hotplug (wave 5; needs B7, X6)

## C. 3A and tuning

Making the image good on the native path. Tuning ships with Styx.

- [x] [C1](docs/prs/C1.md) 3A algorithms (wave 3; needs A4)
- [x] [C2](docs/prs/C2.md) One controller (wave 4; needs C1)
- [x] [C3](docs/prs/C3.md) Tuning files (wave 4; needs C1)
- [x] [C4](docs/prs/C4.md) Autofocus (wave 5; needs C2, A5)

## D. ISPs

Turning 3A results into ISP jobs, and the software and GPU ISPs for chips without one.

- [x] [D1](docs/prs/D1.md) Neutral ISP settings (wave 5; needs C2)
- [x] [D2](docs/prs/D2.md) PiSP, slices included (wave 6; needs D1, A5, X6)
- [x] [D3](docs/prs/D3.md) rkisp (wave 6; needs D1, A5, X6)
- [x] [D4](docs/prs/D4.md) K230 ISP (wave 6; needs D1, A5, X6)
- [x] [D5](docs/prs/D5.md) ISP600 (wave 6; needs D1, A5, X6)
- [x] [D6](docs/prs/D6.md) Software ISP (wave 6; needs D1, A3)
- [x] [D7](docs/prs/D7.md) GPU ISP (wave 7; needs D6)
- [x] [D8](docs/prs/D8.md) Stills and DNG (wave 7; needs D6, B2)
- [x] [D9](docs/prs/D9.md) Sizes consumers ask for (wave 7; needs D2, D6)
- [x] D10 Back end reopened after a stop lost its jobs' completions (found 2026-11-30 in
  ISP-OUTPUT-RUNTIME). The cause was Styx's simulated ISP (`styx_sim::pisp_be`), not Lemnos:
  it kept the buffers it held for the consumer before, and published new frames into buffers of
  an earlier epoch, which reach no one. It now gives them up first (`buffer_current`, then a
  publish of 0 bytes), as Lemnos's be and fe drivers do. Tested: `styx-pisp --test live_reopen`,
  a mode switch on `isp = "auto"` (`styx-service --test aaa`), and a back end that stopped
  answering opened again (`styx-service --test isp`, case 13); each failed before the fix.

## E. Encode and decode

Own encoders and Lemnos codec blocks first, FFmpeg for coverage.

- [x] [E1](docs/prs/E1.md) Codec trait and registry (wave 2; needs A1, A2)
- [x] [E2](docs/prs/E2.md) JPEG encoder (wave 3; needs E1, A3)
- [x] [E3](docs/prs/E3.md) H.264 encoder (wave 3; needs E1, A3)
- [x] [E4](docs/prs/E4.md) MJPEG and raw decode (wave 3; needs E1)
- [x] [E5](docs/prs/E5.md) Hardware codecs on Lemnos (wave 3; needs E1, A5)
- [x] [E6](docs/prs/E6.md) Scaling and conversion on Lemnos (wave 3; needs E1, A5)
- [x] [E7](docs/prs/E7.md) FFmpeg for coverage (wave 3; needs E1)

## F. Frames out

The camera service and every way a frame leaves it.

- [x] [F1](docs/prs/F1.md) The camera service (wave 5; needs B7, A4)
- [x] [F2](docs/prs/F2.md) The shared ring, without Orion (wave 2; needs A1, X5)
- [x] [F3](docs/prs/F3.md) Orion: the ring as a topic (wave 3; needs F2)
- [x] [F4](docs/prs/F4.md) Daedalus value (wave 3; needs F2, X7)
- [x] [F5](docs/prs/F5.md) Multi-camera grouping (wave 2; needs A1)
- [x] [F6](docs/prs/F6.md) C API (wave 6; needs F1, F2)
- [x] [F7](docs/prs/F7.md) GStreamer and PipeWire (wave 3; needs F2)
- [ ] PV-REPIN-CHAIN (coordinator 2026-11-30; later row). **State 2026-12-04:** Eidos's step was done against Styx `765fe56a`; Styx has moved since, so the chain starts again from the Styx commit that carries the round-2 pins: that Styx, then an Eidos commit whose lock pins it, then photon-styx pinned to both. On the coordinator's word. The row as written 2026-11-30: photon-styx on Styx next with typed `StreamEnd::Reconfigured` and the control client's `mode_listing`, `switch_mode` and `set_isp_outputs`. The chain is Styx next, then an Eidos commit whose lock pins that Styx, then photon-styx pinned to both (it hands Styx frames to Eidos, so one Styx rev). Until then, photonvision branch `styx/photon-styx-reconfigured` (d72d1079, off the pv2027 pin 7543730c) talks to the newer service with the pinned crates (Styx 48186131, Eidos 1e1d0a3c): `Unknown(4)` for Reconfigured, and `modes`, `mode` and `isp` as control-socket lines. It also runs unchanged against the old service. Image and live-service checks are the coordinator's.

## G. Tools

Recording, replay, calibration, counters, preview, examples.

- [x] [G1](docs/prs/G1.md) Recording and replay (wave 4; needs A1, A6)
- [x] [G2](docs/prs/G2.md) Calibrate and tune (wave 7; needs C1, D6)
- [x] [G3](docs/prs/G3.md) Counters (wave 6; needs F1)
- [x] [G4](docs/prs/G4.md) Preview (wave 4; needs E2, F2)
- [x] [G5](docs/prs/G5.md) Examples (wave 6; needs F1, F2)

## H. Board runs and finish

Real hardware, then the lock and the docs.

Rulings of 2026-11-14 (the user): H2's camera capture (H2a) and H4 are dropped, H6 is kept.

- [x] [H1](docs/prs/H1.md) Raze CM5: OV9782 native (wave 7; needs D2, F1, F3, C3, X2; board run). **Closed (2026-12-03):** recorded in `testing/board-runs/H1.md` and `docs/guide/board-runs.md` (legacy `dev`/V4L2 column dropped by user ruling 2026-12-03). Live Raze #2 (`raze-bench-76ed357a`, `ondemand`) 1280×800 RAW10 @ `119.967 fps` PiSP (`NV12:raw` + `NV12:half`, `aaa=true`, calibrated `ov9782.toml`): `3236` raw / `3234` ISP frames, `0` gaps/drops/stalls, `isp0` P50/P99/MAX `11.403 / 12.976 / 15.809 ms`, `raw` `7.799 / 8.782 / 10.444 ms`, service CPU `1.337 ms/frame` (`16.0%` of 1 core), RSS `4.31 MiB`, reader CPU `19.2 us/frame` (`0` copies). Also combines Raze #1 `Q1` (24/24 `F+0`), `Q2` (`1.86%` ISP <= 2% bar), `Q8`, `Q9` (110/110 reattach), and Raze #2 `Q4`, `Q5` (56/56 stops < 250 ms), `Q6`, `Q7`, `Q10` (300/300 zero-copy FE->BE lend).
- [ ] ~~[H2](docs/prs/H2.md) ZERO 3E: rkcif and ISP21, camera capture (H2a)~~ dropped 2026-11-14: no camera on the bench ZERO 3E.
- [ ] H2b ZERO 3E rk-mpp hardware encode fed synthetic frames. Off-board half complete: `styx-block::rkvenc` wires `lemnos_driver_rkvenc::vepu541_h264::vepu540` directly (Lemnos `daa163ae`; local `vepu540.rs` transcription retired), `vepu540_facts()` has all six encodings, scratch sizing (`RFPW_H`/`RFPW_B`/`DSPW`), `pic_d8_m1`/`pic_fill`, `ADR_SRC2`, and L1/L2 intra defaults (`MISSING` empty, 0 copies / 0 steady-state allocations on `MppBlock` played kernel). **Blocked:** ZERO 3E board run (untested on board).
- [ ] [H3](docs/prs/H3.md) K230D AI-CAM, built-in camera (wave 7; needs D4, F1; board run). Not started. **Blocked:** a K230D board slot (queued after M1/M2/DEBT).
- [ ] ~~[H4](docs/prs/H4.md) Cubie A7~~ dropped 2026-11-14: no camera or cable, none will be bought.
- [x] [H5](docs/prs/H5.md) USB camera (wave 6; needs B4, B6, E4, F1; board run). **Closed (2026-12-03):** recorded in `testing/board-runs/H5.md` and `docs/guide/board-runs.md` on Raze #1 CM5 (`Creative Live! Cam Sync V3`, `041e:40a3`). V4L2 (`styx-service` + `styx-measure` + `styx-control-client`): 12 modes, 11 standard + 14 device controls, `640×480 YUYV` 150/150 frames @ `19.994 fps` (`0` copies, `0` drops), manual exposure readback + `ErrorKind::Range` refusal + live `switch_mode` to `1280×720 MJPG` (150/150 frames, `0` copies). Native Lemnos `uvc` (`camera.frames/1` + `styx-native-usb`): caught & fixed UVC `YUY2` (`0x32595559`) -> `FourCc::YUYV` normalization; streamed 150/150 live `640×480 YUYV` frames @ `20.006 fps` (`0` drops, `0` errors, `0` copies, `first_frame_ms = 487.64 ms`).
- [ ] [H6](docs/prs/H6.md) libcamera camera on a Pi (wave 6; needs B5, F1; board run). **Queued (2026-12-03):** user approved a CM5 Raze test image with `libcamera` included (dispatched to Gaia) to run `H6` on real hardware.
- [x] [H7](docs/prs/H7.md) Docs, lock, hand-over (wave 8; needs H1, H5, G5, F6, F7, G4). **Closed (2026-12-03):** all prerequisites (`H1`, `H5`, `G5`, `F6`, `F7`, `G4`) merged and board-verified; lock and guides (`docs/guide/README.md`, `docs/guide/board-runs.md`, `testing/board-runs/H1.md`, `testing/board-runs/H5.md`) refreshed.

## S. The simulated camera: Styx's copies go as Lemnos's lands

Styx tests against simulated drivers of its own (crate `styx-sim`, and until X15 nine copies of it in test modules). They are not the hardware's owner's, and they differed from hardware where it mattered: identity equal to sequence hid the frame-id defect, and frames paced at a mode's nominal rate hide any rate error. Lemnos builds a simulated camera chain a consumer can reach (its brief: SIM1, real drivers over simulated hardware). Styx's copies are deleted as each part lands, not kept beside it and not all at the end.

- [x] S0 (now): X15, the nine test copies replaced by `styx-sim`, with a gate check that refuses a second definition. The pacing stays as it is, marked: no second copy of the frame-period arithmetic is written in Styx.
- [x] S1, after Lemnos SIM1 series 1 is in Styx's lock (`e37e50c2`): deleted `styx-sim`'s simulated sensor, receiver, front-end, and PiSP back-end (`drivers.rs`, `paced.rs`, `pisp_be.rs`, `camera.rs`, `rig.rs`, `scene.rs`, `crates/camera/sim/tests/`), leaving only `job_isp` and `memory` until `S3`, and tightened `scripts/gate.sh` `sim_drivers_outside_sim` to forbid `#[driver("sim-(sensor|receiver|isp)"` anywhere in `crates/`. Migrated `styx-lemnos`, `styx-native`, `styx-native-controls`, `styx-native-run`, `styx-still`, `styx-pisp`, `styx-service`, `styx-capi`, `styx-counters`, `styx-measure`, and `styx-examples` onto `lemnos-camera-sim` (real `ov9782`, `synth-sensor`, `sim-receiver`, and `pisp-be` drivers; `sim.camera/1` control contract; `LAW_BLACK64`).
- [x] BE-FAIRNESS (coordinator 2026-11-30): `styx-service` shares one open `LiveIsp` per `(lemnos_socket, device)` through `be_hub::BackEndHub` with a pre-allocated round-robin `TurnQueue` (alternating turns fairly across active cameras, zero wait when a peer is paused/stalled/gone, dynamic `keep`/`reserve` buffer-share adjustment + immediate shadow release, and transient `busy` / `identity-mismatch` job-end handling without dropping the stream). Proven on `lemnos-camera-sim` (`tests/be_fairness.rs`: dual 60 fps `36/35`, `cam1` paused `36/0`, resumed `36/36`, `cam1` gone `36`, plus real `lemnos-driver-pisp` `identity-mismatch` / lend fallback).
- Note for S1 (2026-11-30): the Lemnos sim's rendering law is `SimInfo.law` 1 = LEMNOS-BLACK64 (code = 64 + light x sens x 0.5 x (exp_us/10000) x (gain_code/16) x 959, clamped to 0..1023). Light 1.0 at 10 ms and 1x reads 543.5 there and 511.5 under styx-sim's law. Tests that read codes take the law by name from `info`; ISP tests set black level 64.
  - **Gate not met (Lemnos's answer, 2026-11-23).** e199fcb9 has everything above except three rows Lemnos has queued after its board-path rows: SIM-PISP-INSTANCE (two or more PiSP chains per process), SIM-SYNTH-SENSOR (sensor modes given as data, small sizes) and SIM-CAMERA-CONTRACT (`sim.camera/1`). `lemnos-camera-sim` as a git dev-dependency at the locked Lemnos rev is the intended use.
  - Done in one pass once the three land (coordinator 2026-11-23). A partial move would delete nothing and leave two simulators side by side.
- [x] S2, after series 2 (Lemnos `daa163ae`, `lemnos-camera-sim` Series 2): deleted Styx's local `sim-codec` (`crates/codec/block/tests/sim/mod.rs`) and `sim-scaler` (`crates/codec/scale/tests/sim/mod.rs`) drivers and migrated `styx-block` (`live.rs`, `race.rs` merged into `tests/all.rs` with zero process-wide globals; removed `live.rs` from `.config/shared-state.txt`) and `styx-scale` (`lemnos_sim.rs`) onto `Sim::builder().codec()` and `Sim::builder().scaler()`. Retired the local `crates/codec/block/src/vepu540.rs` copy in favor of `lemnos_driver_rkvenc::vepu541_h264::vepu540`. Added real PiSP FE `RawStatistics` e2e test in `styx-pisp` (`real_pisp_front_end_statistics_parse_into_aaa_and_follow_exposure_times_gain`), proved `styx-native-controls` control schedule against `"LEMB"` v1 embedded registers (`SynthSensor::embedded_registers()` in `sim_backend.rs`), added `ov9282`/`ov4688` `lemnos-camera-sim` e2e test in `styx-native-run`, and tightened `scripts/gate.sh` `sim_drivers_outside_sim` to forbid `sim-(sensor|receiver|isp|codec|scaler)` anywhere in `crates/`.
- [x] S3, after series 3 (Lemnos `8ddd1693` `SIM-MEMORY-ISP`, real `k230isp` and `rkisp` drivers over simulated hardware): migrated `styx-k230` (`tests/isp_sim.rs`) and `styx-rkisp` (`tests/job_sim.rs`) onto `lemnos-camera-sim` (`Sim::builder().k230isp()` / `.rkisp(RkispGeneration::Isp21)`, both `Memory::Memfd` and `Memory::DmaHeap`), removed `crates/isp/rkisp/tests/job_sim.rs` from `.config/shared-state.txt`, and deleted `crates/camera/sim` (`styx-sim`) from the workspace. Kept the gate check forbidding `#[driver("sim-(sensor|receiver|isp)"` anywhere in `crates/`.

## P. The HeliOS port's gaps (`docs/guide/dev-to-next.md`, Porting HeliOS)

Ordered by the coordinator; parked rows are recorded, not worked.

- [x] P1 (GAP 1) `styx-control-client`: the control socket's client, out of `styx-capi` (next 9ebbf67c).
- [x] P2 (GAP 5) lz4 MCAP chunks on import, `styx-record` feature `mcap-lz4` (next 593d5b18).
- [x] P3 isp_second as a companion of the isp0 frame in `styx-daedalus`: `StyxFrame::from_lease_with_second` / `from_ring_with_second` / `StyxFrame::second()` (zero-allocation in-build clone + `styx:frame_second` v1 foreign interface across plugins), `PairedFeed` (`next_value`, `latest_value`, `wait`, `PairedStats { paired, second_missing, unpaired }`, at most 1 unmatched `isp1` frame, never waits, independent ring holds), GPU nodes import `isp0` only, and `styx-service` publishes output 1 before output 0 on both PiSP and soft routes (documented in `config.rs` and `docs/guide/isp.md`). Proven in `crates/out/daedalus/tests/paired.rs`, `foreign.rs` (zero steady-state allocs), and `crates/out/service/tests/isp.rs` case 10 (`queued1 <= queued0`).
  - Pyramids are Eidos's (owner ruling 2026-11-21), so Styx builds no levels, scaler or pyramid type.
  - `StyxFrame::second()` gives the isp1 frame with the same id, held by the isp0 value for its Arc lifetime.
  - A `PairedFeed` pairs isp0 and isp1 by id.
  - The two are separate rings with their own pools and reserves, so the hold limit is not halved. A held value pins one frame on each, within each ring's share.
  - The feed keeps at most one unmatched isp1 frame.
  - (a) The service publishes output 1 before output 0 for each frame, so isp1 n is always there before isp0 n and the feed never holds back. This is free on PiSP. On the soft route it delays isp0 by output 1's time. The config doc must say: "isp_second on the soft route delays isp0 by output 1's time; it is for consumers that want a second stream, not for pyramids."
  - A missing companion is `None`, counted as `second_missing` (with `paired` and `unpaired`). The feed never waits.
  - A GPU node gets isp0 only: Daedalus moves the outer value, not the companion.
- [x] P5 CONTROLS-WAIT-NOT-POLL: measured in proof 2, item W (2026-11-23, Raze #2). Each watcher adds 0.1% of a core and 21 wakes/s to the service, against its idle 13.1% and 930 wakes/s; each watcher costs 0.14% itself. Negligible, so the 100 ms poll stays and no wait request is added. The original row: measure the service's idle CPU and wakes with 0, 1 and 2 `wait_controls_change` watchers on one camera (proof 2 sheet, item W).
  - If the cost is not negligible, add a wait the service answers: `wait <id> <seq> <timeout>`, or the seq on the frame socket. Not a different poll period.
- [x] ~~P6 (GAP 3) A run-time request for N pyramid levels.~~ **Closed/dropped (2026-12-03, user/coordinator ruling):** Eidos owns pyramids; `P3` (`isp_second`) covers dual hardware ISP outputs.
- [x] P7 (GAP 4, unparked 2026-11-30) A replay source inside the service, serving a recording as a camera. styx-service feature `replay` (off by default; without it `[camera.<id>] replay` is refused by name): `replay = "<file.styxrec>"`, `replay_repeat`. The frames come from memfd buffers (`Replay::with_memory`), restamped from id 0 on `CLOCK_MONOTONIC` at the open (`Replay::restamp_from`), paced to the recorded spacing, published like any camera's (`owner=replay`). Controls are refused. The end stops the camera (a manual `start` plays it again); with `replay_repeat` it plays on from the same pool (`Replay::restart`), ids and times carrying on. A file that cannot be read backs off like a failing camera. Tests: crates/out/service/tests/replay.rs. Also fixed: a socket bound after the producer started no longer resets `publish=publishing` to `waiting`.
- [x] P8 (GAP 6, unparked 2026-11-30) PNG replay. `styx_record::PngFolder` (styx-record feature `png`, off by default): a folder's `.png` images in name order, one frame each at a given rate, decoded by the `png` crate (pinned `=0.18.1`, crates.io checksum 60769b8b31b2a9f263dae2776c37b1b28ae246943cf719eb6946a1db05128a61, recorded in Cargo.toml and Cargo.lock) straight into the frame buffers. Grey images give `GREY` frames, colour (RGB, RGBA, palette) `RGB3`; 16-bit keeps the high byte, alpha is dropped; another size, or colour in a grey folder, refused naming the file. The service serves a folder named by `replay` with its feature `replay-png`, at `fps_milli` (default 30). The decoder allocates its own state per image (stated in the module docs); nothing else does. Tests: record tests/png_folder.rs, service tests/replay.rs.
- [x] P9a Sensor data in `styxrec` (format version 2): `Recorder::declare` / `sample`, `ClockPair` / `monotonic_from_boottime`, `Replay::next_item` (timestamp order, one frame of lookahead, late samples counted), v1 still read. Host cost in docs/guide/tools.md; the Raze figures are owed (kit /mnt/ssd-samsung/styx-targets/p9a-kit).
- [x] P9b `export_mcap` (lz4 by default; message indexes and summary), data channels as MCAP channels with encoding, schema and metadata; round trip through the `mcap` crate and `import_mcap` (tests/mcap_export.rs). Import keeps data topics as channels, moves `CLOCK_BOOTTIME` times by `/styx/clock`, counts what it drops in `ImportStats::losses`; zstd still refused.
- [x] P9c The `styx-record` command: `info` (header, channels with clocks and counts, frames, clean / not finished / truncated), `export` and `import` printing the counts and losses (`ExportStats::losses` new; data sequences count as lost only when not the channel's count). Static aarch64 musl build checked under qemu, byte-identical output to x86_64 (tests/cli.rs).
- [x] P9d `Replay::next_item` linear when its sample queue stays full (samples-only recordings, long gaps between frames): the queued byte count kept instead of summed per call, the queue a `VecDeque`, and the arena left with room for the queue again after a pack. A 57 MB recording of 210 000 samples: `styx-record info` 25.6 s -> 0.07 s (x86_64); tests/channels.rs `samples_only_replay_is_linear`.
- [x] RECORD-WRITEBACK (facts first; design approved by the coordinator 2026-11-30, built) What the recorder does when a write blocks: `Recorder` has no queue and no drop policy; `record` blocks its thread for as long as the kernel holds the write, and frames are dropped upstream (a producer's pool, or `ReaderStats::skipped` / `ConsumerFault` on the camera socket). Host SSD: longest `record` 26-27 ms, drops in 2 of 8 runs.
  - **Raze #2 `/data`** (proof 2 item B, 2026-11-23, with the user's OK; eMMC BJTD4R, ext4, `dirty_ratio` 20):
    - one 20 s run wrote 2.17 GB;
    - **280 of 2400 frames dropped (11.7%)**;
    - **the longest `record` blocked 2195 ms**, with 3 records over a frame interval;
    - Dirty reached 504 MB.
  - Done: `QueuedRecorder` (format v3). A bounded queue in bytes and a writer thread: the calls never wait for the disk; frames drop before samples, the header, end and declarations never; each drop counted in `stats()` and as a gap record (`Item::Gap`, `Replay::recorder_dropped`); `SyncMode::Fdatasync` every 8 MiB keeps dirty pages down. Queue: 64 MiB in the library, `WriteBehind::for_this_machine()` = min(256 MiB, MemTotal / 8) for a recording program, logged. Proof on the host with a held sink (tests/queued.rs): exact drops while held, a 2.2 s stall at 120 fps with the longest call 0.09 ms and every drop named by a gap; real file to NVMe, 10 s: `Recorder` 33/1200 dropped, longest 98.3 ms, Dirty 1139 MiB; queued 0 dropped, longest 1.9 ms, Dirty 102 MiB (docs/guide/tools.md). Board check owed.

- [x] RECORD-SYNC-RANGE (coordinator 2026-11-30; **board-measured & closed 2026-12-03 on Raze #1 `/data` eMMC**):
  - The code: `SyncMode::SyncRange { every_bytes }` and `Sink::write_back`, whose default is `sync`.
    `FileSink` on Linux starts write-out of the window just written, waits for the window before it,
    and drops that one from the cache. There is one `fdatasync` at the end.
  - rustix carries `sync_file_range` from `vendor/rustix`: 1.1.6 plus the `src/` half of upstream PR
    bytecodealliance/rustix#1718, through `[patch.crates-io]`. Drop the vendor copy when a rustix
    release has the call.
  - **Raze #1 `/data` eMMC (ext4, 2026-12-03; `WriteBehind::for_this_machine()` = 248 MiB, `channel_cost stream /data/... 10|20 imu-batch queued|queued-range|plain`, 1280x800 GREY 120 fps ~123 MB/s against ~55-60 MB/s sustained eMMC write bandwidth; `AVG / P50 / P90 / P99 / MAX`):**
    - `queued` (`Fdatasync { every_bytes: 8 MiB }`, 10s #1 / 10s #2 / 20s): 716/1200, 683/1200, 1192/2400 written (0 upstream drops, 0 records over frame interval, 0 sample drops, `Dirty` max 7-9 MiB, recorder CPU 1.20-1.78%); `record()` AVG 0.089-0.137 / P50 0.002-0.097 / P90 0.190-0.487 / P99 0.547-0.579 / MAX 0.659-0.727 ms; `write_all()` AVG 2.749-2.994 / P50 3.192-3.378 / P90 3.427-3.670 / P99 3.784-3.883 / MAX 3.815-4.782 ms; `sync()` AVG 163.3-169.0 / P50 151.5-157.0 / P90 188.4-196.8 / P99 299.6-383.7 / MAX 299.6-441.9 ms.
    - `queued-range` (`SyncRange { every_bytes: 8 MiB }`, 10s #1 / 10s #2 / 20s): 644/1200, 688/1200, 1222/2400 written (0 upstream drops, 0 records over frame interval, `Dirty` max 7-9 MiB, recorder CPU 1.23-1.77%); `record()` AVG 0.091-0.135 / P50 0.077-0.094 / P90 0.264-0.486 / P99 0.539-0.580 / MAX 0.699-0.728 ms; `write_all()` AVG 3.019-3.361 / P50 3.069-3.115 / P90 3.482-3.539 / P99 3.701-3.782 / MAX 145.202-167.011 ms; `write_back()` AVG 156.4-164.2 / P50 137.8-141.1 / P90 331.7-338.7 / P99 399.7-551.5 / MAX 407.4-551.5 ms.
    - `plain` (10s baseline): 834/1200 written (366 upstream drops, 248 records over frame interval, `Dirty` max 351 MiB, recorder CPU 6.73%); `record()` AVG 6.862 / P50 0.809 / P90 23.843 / P99 31.724 / MAX 363.462 ms.
  - **Decision:** `SyncMode::Fdatasync { every_bytes: 8 MiB }` **stays the default** — equal throughput and `Dirty` cap (7-9 MiB) with far tighter writer tails (`write_all` MAX 3.8-4.8 ms vs 145-167 ms; sync P90 188-197 ms vs 332-339 ms) plus per-window durability. `SyncRange` remains opt-in (see `docs/guide/tools.md`).

## Board checks owed (remaining non-Raze / hardware-pending runs)

Written and green off-board; each needs its target hardware to close.

- Q3 (fix 3): `awb_outside=` is set under a light past the tuning's warm end (now `1712.1 K` in calibrated `ov9782.toml`; Raze #2's warm lamp now settles on-curve at `1844 K` with `awb_outside=-`). Off-board `known_frames` covers both `isp=pisp` and `isp=soft`.
- H2b: ZERO 3E rk-mpp encode board run (off-board VEPU540 complete on Lemnos `daa163ae`, untested on board).
- H3: K230D built-in camera (a K230D slot).
- H6: `libcamera` on CM5 once Gaia builds the test image with `libcamera`.

## Q. Proof 2's misses (Raze #2, 2026-11-23) and the remaining list's open rows

Results: styx-notes/3A-PROOF-2-RESULTS.md (raw outputs and pictures beside it). Image raze-base dev.1406-b94d9b84, kit from next efab3cf0. Written down for when work resumes; no fixes yet.

- [x] Q1 (fix 4) A manual exposure lands one frame late. **Closed on Raze #1 (2026-12-03, `pv1513` + Styx `next`): 24/24 frame-exact on `F+0` (0 late, 0 early).** Root cause of Proof 2's +1 frame lag: Proof 2 (`efab3cf0`) predated `FRAME-POST` (`post_values_for`, Q14) and capture-side `take_manual` (`3f42bed7`); posting `post_values_at` on frame delivery (`+6.3 ms` at 120 fps RAW8, `+7.6 ms` at 60 fps RAW10) plus OV9782's `~3.8 ms` I2C write (Lemnos Slot 1 `f5456366`, 90/90 exact `landed == completed_in + 2`) straddled the `8.33 ms` 120 fps period into `F - 1`, landing on `F + 1`. With `NativeControls::post_ahead` calling `sensor.post_values_for(F, ...)` (verified active on Raze #1: `Ok(Landing { exposure: Some(F), latest: F })`), Lemnos writes I2C at the start of `F - 2`. Board proof on Raze #1: direct `NativeControls` 6/6 exact on Mode 0 (1280x800 RAW10 @ 60 fps, 2000<->14000 us) + 6/6 exact on Mode 1 (1280x800 RAW8 @ 120 fps, 1000<->7000 us); full `styx-service` (`isp=pisp, aaa=true, aaa_stats_every=4`) 6/6 exact on Mode 0 + 6/6 exact on Mode 1 — both `meta.exposure_us` and measured raw/NV12 pixel mean step on `F+0`.
- [x] Q2 (fix 5) The service's statistics share on PiSP against the 2% bar (was 3.39% in Proof 2: 2.351 ms/frame every frame, 1.504 ms at 1 in 4). **Closed on Raze #1 CM5 (2026-12-03): <= 2% bar passed (`1.86%` ISP thread / `1.96%` process at 120 fps RAW8 fixed 2.4 GHz; `1.02%` at 60 fps RAW10 on `ondemand`).** Added byte-path `BayerStats::add_row_u8`, compile-time CFA, precomputed zone runs, and compile-time stride chunking (`as_chunks` for `col_step = 1, 2, 4` + bounds-check elimination + `u32` luma/channel math in `raw_stats.rs`). Raze #1 CM5 measurements (`AVG / P50 / P90 / P99 / MAX`, 300 frames after 30 warmup):
  - `raw8_stats_cost` 1280x800 RAW8 step 4x2 (service default): widened AVG 323.4 / P50 323.0 / P90 324.7 / P99 328.8 / MAX 332.6 us (`0.97%` @120fps every 4th); `add_row_u8` as bytes AVG 311.9 / P50 311.6 / P90 311.9 / P99 315.7 / MAX 320.0 us (`3.74%` @120fps every frame -> **`0.94%`** @120fps every 4th; `0.47%` @60fps every 4th). Step 2x2: widened AVG 638.8 us, as bytes AVG 614.8 us.
  - `raw_stats_cost` 1280x800 RAW10 step 4x2: counting AVG 301.6 / P50 300.9 / P90 301.1 / P99 333.6 / MAX 335.5 us (`0.90%` @120fps every 4th); raw-only+unpack AVG 441.0 / P50 440.1 / P90 442.2 / P99 473.5 / MAX 474.1 us (`1.32%` @120fps every 4th).
  - Live `styx-service` PiSP (1280x800 RAW8 @ 120 fps, fixed 2.4 GHz, 10s windows): `aaa=false` 8.47% total / 7.08% ISP (`0.706 ms/frame`); `aaa=true, every=4` 11.07% total / 9.57% ISP (`0.922 ms/frame`, down from 1.504 ms); `aaa=true, every=1` 16.98% total / 15.18% ISP (`1.415 ms/frame`, down from 2.351 ms) -> marginal stats+3A share at `every=4` = **`1.86%` ISP thread (`1.96%` total process)** vs Proof 2's 3.39% (component breakdown on live uncached DMA-buf @ 2.4 GHz, n=120: `add_row_u8` AVG 333.1 / P50 331.6 / P90 337.0 / P99 348.5 / MAX 349.6 us = `1.00%` @120fps/4; `finish_into + Controller::process` AVG 95.7 / P50 63.1 / P90 188.4 / P99 287.0 / MAX 308.4 us = `0.29%` @120fps/4; `BackEndBuilder::update` tuned AVG 56.8 us). Under default `ondemand` governor (idle ~1.6 GHz), 120 fps RAW8 is `2.21%` ISP (`2.29%` total) and 60 fps RAW10 (PhotonVision's mode) is **`1.02%`** ISP.
- [x] Q3 (fix 3) `awb_outside` stays `-` at 2435 K, below the tuning's warm end (2860 K), on both routes. The gains go the right way (934/2875). Cause: `outside` was said only when the prior chose (too few zones fit); the auto mode's range (from 2500 K) carries the curve on past its last point (2860 K), where the zones fit, so the data chose 2446 K and nothing was said. Now a temperature past the curve's measured ends is said too, the estimate standing (`known_frames::a_light_just_past_the_curves_warm_end_is_said_to_be_outside`, both routes; red before). Board check owed.
- [x] Q4 (A.1) `isp_made` reads 1376/1378: `isp_skipped=2`, the two start-up frames, constant. The expected count should take the skipped start frames into account. Done: `isp_start_skipped=` (after `isp_skipped=`) counts the skips of each attempt's start, before its ISP thread made its first picture; a count of every frame made from the start expects `asked - isp_start_skipped` (`slot::tests::skips_before_an_attempts_first_picture_are_the_starts_and_later_ones_are_not`; docs/guide/isp.md). **Board-verified on Raze #2 (2026-12-03):** `isp_skipped=2 isp_start_skipped=2 isp_made=3234/3236` (`asked - isp_start_skipped == 3234`, 0 steady-state skips).
- [x] Q5 The receiver's `stop_us` is above `bound_us` (252-272 ms against 250 ms) in F.4 and F.6, with no log line and `stop idle`. **Closed on Raze #2 CM5 (2026-12-03, `raze-bench-76ed357a`, kernel `7.3.5-v8`, Lemnos `46143a55` w/ `3ecdd067`):** `56/56` `Session` start/stop cycles PASS across Mode 0 (1280×800 RAW10 @ 60 fps) and Mode 1 (1280×800 RAW8 @ 120 fps), `over_bound = 0`, `non_idle_state = 0`, `pinned_nonzero = 0`, `Total 0 objects, 0 bytes` in dma-buf `bufinfo` (`AVG / P50 / P90 / P99 / MAX`, vs `bound_us = 250_000 us`):
  - `stop=acked` (`n=31`): `stop_us` `4.871 / 6.000 / 7.000 / 7.000 / 7.000 us` (`Session::stop()` wall `2.507 / 2.498 / 2.849 / 2.903 / 2.903 ms`).
  - `stop=idle` (`n=25`): `stop_us` `22859.360 / 22563.000 / 26875.000 / 27629.000 / 27629.000 us` (`Session::stop()` wall `25.316 / 25.295 / 29.695 / 29.786 / 29.786 ms`).
  - `styx-service` stops: `stop=acked` `8–9 us`, `stop=idle` `20.856–23.573 ms`. Recorded in `testing/board-runs/H1.md` and `docs/guide/board-runs.md`.
- [x] Q6 `styx-measure read` leaves its service fields empty (`service_camera` null, `service_ns_per_frame`, requested, achieved, measured service), even with `--control`. The camera was found only by `--socket` written as the service writes it; another spelling of the same socket (relative, a symlink, `/var/run`) found none, and every service field was null with no word. Now the same file (device, inode) is found too, and with no camera the report says why (`service_camera.note`, and a table row) with the sockets the service lists (`control::socket_tests::a_socket_spelled_otherwise_finds_its_camera_as_the_same_file`; red before with name-only matching). **Board-verified on Raze #2 (2026-12-03):** `styx-measure read` via symlinked `--socket` and `--control` populated `service_camera.start/end`, `service_ns_per_frame`, `requested_fps`, `achieved_backend_fps`, and `measured_service_fps` (`note: null`) on `isp0`, `isp1`, and `raw`.
- [x] Q7 The service refuses `fps_milli` above 240000, and refuses it missing. Mode 4's own 259.787 fps should be accepted, and a missing rate should mean the mode's own. Cause: `Control::FrameRate`'s generic range (1 to 240 fps) was checked on the native start's initial rate before the mode was asked. The cap is removed (coordinator 2026-11-30): the mode alone bounds a rate, a rate past its ceiling answered at the ceiling and said, as before. No `fps_milli` asks for no rate: the chosen mode runs at its shortest frame; each start logs the mode and rate (`frame_rate::a_rate_past_240_fps_is_bounded_by_the_mode_alone`, red before with `OutOfRange { max: 240000, value: 259787 }`; `service::a_native_camera_with_no_rate_asked_runs_its_mode_at_the_modes_own_rate`). **Board-verified on Raze #2 (2026-12-03):** Mode 4 (`640x400 pBAA`, 10-bit) accepted `fps_milli = 259787` (clamped cleanly to sensor ceiling `223.809 fps`, measured `223.804 fps`, `411` frames, `0` drops) and omitted `fps_milli` (`223.809 fps` exact, `requested=none`, `mode_reason=exact`), each logging its chosen mode and rate at start.
- [x] Q8 (D, Lemnos's) The mode-4 frame (640x400 pBAA) had every odd row at black and no Bayer along a row on the pre-fix image. Live-verified glass-clean on `pv1513` via Lemnos `e37e50c2` (`WINDOW_400` 4-line OB + `0x4509=0x00`) + Styx `7333c330` (400p 3A `stats_steps`), zero odd-row black and zero 2x2 grid (`qspread = 0.18-0.58`).
- [x] Q9 (L-32/33) M33's reattach: the first frame after a reattach with no standby, and its time. **Closed on Raze #1 CM5 (2026-12-03, `pv1513`, `cam0-receiver` `frames`, `standby = false`, 9 × 1.28 MB `linux,cma` dma-bufs):** 110/110 live reattaches + 2/2 cold attaches (100 ms no consumer) passed with fresh dma-bufs, advancing sequence/timestamp, non-zero sampled image rows, gap-free follow-on frames, `rx_errors = 0`, and `Total 0 objects, 0 bytes` in `/sys/kernel/debug/dma_buf/bufinfo` after stop (`AVG / P50 / P90 / P99 / MAX`, ms):
  - Mode 0 (1280x800 RAW10 @ 59.984 fps, period 16.671 ms): cold attach `16.259 ms` (attach `3.200`, wait `13.059`, age `7.618`); same-client 0 ms gap (20/20) total `33.017 / 33.014 / 33.055 / 33.106 / 33.106` (attach `3.086 / 3.090 / 3.147 / 3.223 / 3.223`, wait `29.931 / 29.917 / 30.028 / 30.107 / 30.107`, age `7.620 / 7.620 / 7.630 / 7.648 / 7.648`); same-client 50 ms gap (20/20) total `32.986 / 33.024 / 33.093 / 33.099 / 33.099`; new-client 50 ms gap (15/15) total `32.965 / 32.985 / 33.051 / 33.051 / 33.051`.
  - Mode 1 (1280x800 RAW8 @ 119.989 fps, period 8.334 ms): cold attach `18.366 ms` (attach `3.138`, wait `15.229`, age `6.369`); same-client 0 ms gap (20/20) total `24.654 / 24.694 / 24.724 / 24.795 / 24.795` (attach `3.248 / 3.183 / 3.810 / 4.037 / 4.037`, wait `21.407 / 21.455 / 21.726 / 21.900 / 21.900`, age `6.366 / 6.363 / 6.372 / 6.398 / 6.398`); same-client 50 ms gap (20/20) total `24.670 / 24.692 / 24.704 / 24.776 / 24.776`; new-client 50 ms gap (15/15) total `24.637 / 24.665 / 24.750 / 24.799 / 24.799`. Recorded in `docs/guide/board-runs.md`.
- [x] Q10 (L-34) The lend path's board proof needs a live FE path upstream of the back end. **Closed on Raze #2 CM5 (2026-12-03, `raze-bench-76ed357a`, `cam0-isp` `lend = "output0"` bind-mounted for test then restored to stock):** `300/300` live 1280×800 @ 60 fps frames (`cam0-sensor` -> `cam0-fe` `BYR2` `output0` + hardware `RawStatistics` -> `LiveIsp::lend_from` -> `cam0-isp` `NV12` `1280x800` + `640x400`) completed with `live_be.lent() = 300`, `input_copies = 0`, `lend_fallbacks = 0`, `be_counters.lent = 300`, `lent_by_source = [300, 0, 0, 0]`, `last_lent_inode = 899 == expected_fe_inode = 899`, `0` drops/errors on FE and BE, `300/300` real FE `RawStatistics` parsed into `styx_aaa::Statistics`, BE lent job latency AVG `2.462` / P50 `2.782` / P90 `2.810` / P99 `2.870` / MAX `2.888 ms`, FE frame period AVG `16.671` / P50 `16.671` / P90 `16.672` / P99 `16.672` / MAX `16.674 ms`, refused-lend fallback verified (`lend_fallbacks = 1`, `input_copies = 1`, `dropped = 0`), and `Total 0 objects, 0 bytes` in dma-buf `bufinfo` after stop. Also covered off-board for dual-camera multi-source shared BE in `styx-pisp` (`fe_to_be_lend_zero_copy_on_dma_heap`, `e9139f31`). Recorded in `testing/board-runs/H1.md` and `docs/guide/board-runs.md`.
- [x] Q11 (C-T) OV9782 colour tuning (black level, AWB, CCM) from a chart. **Closed (2026-12-03):** ported the hardware-calibrated OV9782 NoIR low-noise tuning into `data/tuning/ov9782.toml` (measured per-channel black levels `r=0.06295 / g=0.06266 / b=0.06237`, calibrated lux reference `16400 us / 2.5x / 21.45 lux / Y=0.10390`, ColorChecker 24 + spectroradiometer indoor AWB points `1712.1 K / 2734.5 K / 2770.1 K` blended with stock daylight `3603..7580 K` and `auto` range `1700..7700 K`, identity CCM for NoIR, measured noise profile `15.42 / 3.002`, and GEQ `143.0 / 0.03137`).
- [x] Q12 A rate asked above the camera's ceiling allocates on the frame path. The service's steady test
  (`crates/out/service/tests/steady.rs`) with `fps_milli = 240000` against the simulated camera (it
  clamps to 120 fps) counted 953 allocations in 953 steady frames, one in every frame window; at
  60000 it counts 0 (2026-11-24). Found while shortening tests; held: speed is the only work now.
  Fixed (2026-11-28): the session compared the exposure report every frame by building one, which
  cloned the clamp's text (`Clamp::text`, clamp.rs:44) whenever the exposure was clamped, as it
  is at a rate above the ceiling; `NativeControls::exposure_report_is` compares in place, and a
  report is made only when it changed. steady.rs runs at 240000 too: 951 allocations in 951
  steady frames before, 0 after.
- [x] Q13 `styx-measure` `readers::keep_and_stall_readers_against_the_share_of_two` failed once
  (`crates/tools/measure/tests/readers.rs:126`: "the reader keeping 2 runs on ... it held a frame
  past the keep window ... after 290 frames delivered; frames held at the cut: 2"): the pair's
  reader keeping 2 was cut, not the stalled one. All-features runs with the slow tests started
  first (nextest priority; that order was not kept): 2 failures in 8, this one and one whose
  output was not kept. In the usual order: 0 in 3 runs and the day's gates (2026-11-24, load
  89-114). Cause not shown: a reproduction must give that line
  and message. Since the wrong reader was cut, it may be a race in the service's choice of which
  reader to cut, not only an effect of test order. Held: speed is the only work now.
  Reproduced (2026-11-28, logs/q14/old-5.log, newA-6.log: the workspace's tests under nextest at
  52 threads on 5 cores, 2 in 40 runs, load 44-80, nice 10): readers.rs:121, the stalled reader
  ended on the time with 1 frame, and the service cut the keeper. The service's choice is its
  rule (the reader holding the oldest frame past the window); the test's order was the race: the
  keeper started first, and a keeper slow to read still held two frames older than the one the
  stalled reader took. The test starts the keeper only once the stalled reader says it stalled
  (`styx-measure` prints "reader stalled: holding N frames"): a reader's first frame is the
  newest published, so the stalled reader's frame is then the oldest whenever the share is
  exceeded. 0 in 40 runs after (logs/q14/after-*.log).
- [x] Q14 `styx-service` `aaa` `the_3a_loop_on_the_simulated_camera` failed once
  (`crates/out/service/tests/aaa.rs:421`: "the manual exposure, to the line: 16444"): a manual
  exposure of 3000 us set for frame F (30 frames ahead) was not in effect at the first frame from F,
  which still had AE's 16444. 1 failure in 3 all-features runs at `--test-threads 78` (load
  214), 0 at 26 and 52 (2026-11-24). Starved (5 cores, `taskset -c 6-10`) at 52 threads it failed
  1 of 3 one assertion later (`aaa.rs:452`, "every frame from F has the manual gain": frame F
  had the old gain 8000, the 1500 began one frame after F); at 26 threads 0 of 5. Both are a
  frame-addressed control one frame late, as proof 2's fix 4 was on the board (+1 frame); not
  shown to be the same cause. The gate runs one test per core because of it. Cause not shown: a
  reproduction must give that line and message; it may be the set arriving after F under load
  (a test timing) or the frame-addressed control applied late (the service). Held: speed is the
  only work now. Also alone (2026-11-27, 20 runs of this test only, load 71-109, nice 10, not
  starved): the first line again ("the manual exposure, to the line: 16444", aaa.rs:458 since the
  Q15 diagnostics moved it) in 2 of 20 (logs/q15/run-15.log, run-20.log), about 1 s in.
  Cause shown (2026-11-28, traced posts in logs/q14/: the workspace's tests under nextest at 52
  threads on 5 cores): the manual value is posted in the right frame by Styx's count (F - delay)
  and Lemnos answers a landing one frame late (old-10: posted at 39 for 41, landed 42; newA-7:
  gain posted at 131 for 132, landed 133). By the sensor contract a post lands at the frame its
  write completes in plus the delay; a post written in the last frame that lands it on F
  completes in the next frame when the capture thread is held off the CPU past a frame start, and
  lands on F + 1. Not fixable in Styx: posting earlier lands it early, and there is no
  frame-addressed post in the sensor contract. Tried and not kept: deciding posts on the
  receiver's frame-start count instead of the frame handed out (a frame handed out behind the
  sensor); in 12 + 12 alternating starved runs it gave 2 failures and 14 late landings against
  0 and 4 (the extra receiver call before each post widens the window). What would fix it: a
  frame-addressed post (the driver holds the values and writes them at the start of F - delay),
  in Lemnos, or a capture thread the scheduler does not hold off (a priority the user grants).
  Rate seen: 1 in 16 and 0 in 12 starved runs before; 1 in 40 after the Q12/Q13 batch (no change
  to this path). The test stays as it is.
  Fixed (2026-11-28) with Lemnos FRAME-POST (`post_values_for`, method 19): a request whose
  write frame is still to come is posted for its frame as soon as it is made, and the driver
  writes it at the start of F - delay itself (`NativeControls::post_ahead`; the lanes keep it as
  sent and record it when its frame comes; a late post a value sent ahead lands over is
  superseded). A sensor that answers `NOT_SUPPORTED` is posted to in the write frame as before.
  The manual value is posted as soon as it is set (the 2-frame margin is gone). The simulated
  sensor (`paced.rs`) holds posts per write frame and lane and writes them as the receiver starts
  that frame. Fail-before: `landing::a_value_posted_for_its_frame_lands_on_it_however_late_the_
  capture_thread_runs` (the capture thread held off 1-4 frames past the write frame, delays 1-3)
  is red with frame posts off (landing.rs:254, delay 1 hold 1) and green on. Starved proof (the
  workspace's tests under nextest at 52 threads on cores 6-10, nice 10, load 51-107): this test
  failed 11 of 40 runs before (aaa.rs:458 x8, aaa.rs:489 x3; logs/pw/p-*.log) and 0 of 40 after
  (logs/q14p/q-*.log).
  The same runs had one red not seen before, `styx-control-client` `client.rs:243`
  (`an_answer_past_the_limits_is_a_protocol_error`: `Timeout`, not `Protocol`, at load 94-107, the
  set's highest): a wall-clock assert against the client's short test timeout, in code this does
  not touch. The sixth load-sensitive assert (coordinator, 2026-11-28): channels.rs:486,
  isp.rs:552, reconnect.rs:136, read.rs:231, isp.rs:445, client.rs:243.

- [x] Q15 `styx-service` `aaa` `the_3a_loop_on_the_simulated_camera` failed once at
  `crates/out/service/tests/aaa.rs:528` ("the ISP thread allocates nothing per frame": left 6,
  right 0; "passes=60 isp_thread_allocations=6", wb_gains 1000/1000), 3.5 s in, in a gate at load
  75-109, nice 10, one test per core (2026-11-27, logs/b13-gate2.log; the change gated touched only
  the gate's scripts). A third line of the same test after Q14's two; first seen. Held: a product
  fault, and speed is the only work. Cause not shown: a reproduction must give that line and count.
  Since then the test prints, when this check fails, each ISP-thread allocation of the checked
  window with its size, the frame the test was waiting for and a backtrace (test-only).
  Cause named (2026-11-27, logs/q15/run-6.log: the test alone, 20 runs at load 71-109, nice 10;
  1 failure, the same check and count, 6): product code. A frame the ISP thread missed under load
  (`missed > 0 || !made` in the pace, `crates/out/service/src/isp.rs`) starts the "ISP short"
  status: `write!` into the pace's text grows it from empty (8, 16, 32, 64, 134 bytes, isp.rs:472),
  and `Slot::set_text` copies it with `to_string` (134 bytes, slot.rs:417, from isp.rs:840). All 6
  while waiting for frame 49. That allocation fixed (user-approved, 2026-11-27): the pace's text
  is made with room for the longest when the ISP thread starts, and the status keeps the text's
  buffer through a clear (`Slot::isp_short`); the unit test `going_short_and_back_allocates_nothing`
  (isp.rs) counts 10 allocations before, 0 after. The aaa allocation check was green in every
  starved run since (2026-11-28: 40 runs, the workspace's tests under nextest at 52 threads on
  5 cores, load 41-86, nice 10; logs/q14/after-*.log).
- [x] Q16 `styx-service` `isp` `the_processed_stream_on_the_simulated_back_end` failed once at
  `crates/out/service/tests/isp.rs:445` (`largest_gap(&steady) <= 1`: ids 50 -> 53) in a starved
  run (logs/q14/after-28.log, load 81-86). Cause shown (2026-11-28, the assert's message given the
  status counts and the reader's own, 40 starved runs: the workspace's tests under nextest at 52
  threads on cores 6-10, load 37-96, nice 10; logs/gap/g-*.log; 4 failures): the machine. Every
  missing id was skipped at the ISP hand-off (`isp_skipped` moved by exactly the missing ids);
  none was dropped after it (`isp_dropped` 0, `skipped` 0, `lemnos_skipped` 0, the reader skipped
  0, queued 0). A frame is skipped there when the hand-off is full: 2 waiting and 1 in hand, at
  120 fps the ISP thread off the CPU for about 25 ms (33 ms for a gap of 2). The depth is the most
  the pool leaves while the raw stream keeps its reserve (`isp::hold_for`), so the frames could
  not be made. The assert stays as it is (the diagnostics were not kept: the load-sensitive
  asserts are not edited). The load-sensitive asserts, five now: channels.rs:486, isp.rs:552,
  reconnect.rs:136, read.rs:231, isp.rs:445. A red one is reported with the load, not rerun.
- [x] Q17 `styx-pipewire` `stalled` `a_full_ring_sends_its_oldest_frame_again…` failed once in
  40 starved runs (logs/gap/g-12.log): the consumer took 21 of its buffers in the 60 s limit, the
  stall cycles normal (3 each), one link failure (ENOENT) at the start. Not reproduced
  (2026-11-28, 40 more starved runs, the same setup as Q16: logs/pw/p-*.log): 40 passed in
  1.4-3.7 s (median 1.7). Fixed in `fdf6ad2e` (2026-12-03): eliminated the startup
  producer-not-yet-bound ENOENT race across `crates/bridge/pipewire/tests/{common/mod.rs,reconnect.rs,ended.rs}`
  (each producer creates its `Producer` and binds its `UnixListener` before signalling ready and
  starting the node, matching Q18's `reconnect.rs`), and `stalled.rs` now asserts
  `status.link.failures == 0`. Verified on 2026-12-04: 20/20 consecutive runs of
  `stalled::a_full_ring_sends_its_oldest_frame_again_and_the_consumer_sees_whole_frames` PASS
  (`1.41–1.60 s`, `status.link.failures == 0`) plus full `styx-pipewire --all-features` suite
  22/22 PASS (diagnostics kept in place).
- [x] Q18 `styx-gst` `reconnect` `the_source_keeps_running_across_its_producer_going_away_and_coming_back`
  failed at `crates/bridge/gst/tests/reconnect.rs:136` ("frames from the first producer: 0",
  6.17 s) in a gate at load 27-53, nice 10 (2026-11-29, logs/ffs-gate1.log; the change gated was
  styx-daedalus only, which styx-gst does not depend on). Fixed by its cause (coordinator,
  2026-11-29). Cause: the test spawned the producer and pulled at once, so the source's first
  attempt came before the bind and failed, and the source backed off (250 ms, 500, 1000); the
  phase was a fixed 1.5 s pull, so a loaded machine that missed two or three attempts passed it
  with no connect. Not reproduced red (the test alone, 5 runs at load 27, nice 10), but every one
  of those runs shows the race: the first phase ended with `failures: 1`, ENOENT or ECONNREFUSED.
  Now: the producer's start returns once it listens, each phase waits on its event (30 frames,
  3 attempts) with a hang-only bound of six backoff caps (30 s: a phase waits at most three
  backoff delays and a connect; twice that is left for load), and every assert's message gives
  each phase's time, frames (count, first and last id) and status, and the source's status at the
  panic. After: 5 runs alone, all green, the first phase with `failures: 0`.
  The other five load-sensitive asserts, checked for the same pattern (a wall-clock budget
  standing in for an event):
  - `control-client` `client.rs:243` (`an_answer_past_the_limits_is_a_protocol_error`, now
    line 246): the same pattern, fixed. `quick()`'s 500 ms deadline for the whole request stood in
    for "the answer arrives"; at load the server was still writing its 4097 lines and the answer
    was `Timeout`, not `Protocol`. Its deadline is now 30 s, a hang bound; the claim is the limits.
  - `record` `channels.rs:486` (`samples_only_replay_is_linear`, `took < 2 s`): not the pattern.
    The wall time is the claim (linear replay), so it can't wait on an event; making it
    load-independent means measuring the cost another way (for example N against 2N). Later.
  - `service` `isp.rs:445` (`largest_gap(&steady) <= 1`) and `isp.rs:556` (was 552, `at_switch <=
    1`): not the pattern. They count frames the ISP hand-off skipped while its thread was off the
    CPU (Q16: the machine). Later: account for those skips as `read.rs` does.
  - `measure` `read.rs:231` (`gaps <= skipped`): not the pattern, and already load-aware (it only
    asserts no gaps when the reader kept up).
  - Not one of the six, but Q17's failure shows one link failure (ENOENT) at its start: possibly
    the same producer-not-yet-bound race. Look there first when it shows again.
  The load-sensitive asserts are four now: channels.rs:486, isp.rs:445, isp.rs:556, read.rs:231.
- [x] Q19 Gate: steps stopped on wall-clock bounds under load (gate-s1a-2, 55fd3175, 2026-12-01).
  The gate was red with every test passing (1305 passed, 12 skipped) and two steps stopped at their
  wall bounds. Load1 99 at the start, 137 at the end (5-min 98.8 -> 133.7), nice 10, 26 CPUs.
  - `bare:thumbv7em` "no_std builds": 180 s bound, stopped with seven of eight crates built
    (aaa 45 s, controller 16, controls 58, format 19, frame 13, math 2, nostd-smoke 13; simd still
    building). riscv32imac and riscv32imc were then not run. Starved: it built at its share.
  - `host:checks` "one source for every shm crate": 60 s bound, stopped after printing its full
    result ("7 shm crates, one source each; 144 Lemnos crates, all at 07d6f06b"). The script does
    nothing after that line but exit (Python flushes at exit). The same script takes 1.4 s wall and
    0.9 CPU-s at load 129 alone, and took 7 s in gate-s1a-1, so it spent well over its CPU need
    waiting. On what is unknown: it captured cargo's stderr, where a lock wait or a fetch would show.
  Fixed: bounds count fair-share seconds, min(1, CPUs / load1) per wall second, with a hard stop at
  10x (docs/gate.md "Step bounds under load"). A stopped step logs its fair-share and wall seconds,
  load1 at start and stop, and each process of its group with state, wchan and CPU; every step logs
  load1 at start and end. one-shm.py lets cargo's stderr through and times each cargo call.
  Not fixed here, seen in the same gate: filling the gate's cargo homes took 1,681 s
  ("Updating git repository" for Lemnos and Orion, new revs) before any lane started; the lanes
  ran 573 s. The fetch has no bound and no progress line.
