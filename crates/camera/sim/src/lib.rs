//! Remaining test helpers until S3 retires `styx-sim`:
//!
//! - [`job_isp`]: memory-fed `camera.isp/1` fake for the K230 and Rockchip ISP tests.
//! - [`memory`]: board-stream memory selector (`Shared` vs `DmaBuf`) and dma-heap availability probe.
//!
//! Simulated camera chains (sensor, receiver, front end, and PiSP back end) live in Lemnos's
//! `lemnos-camera-sim`.

pub mod job_isp;
pub mod memory;
