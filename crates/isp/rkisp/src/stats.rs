//! A statistics buffer as Styx's 3A input ([`statistics`]): the big raw AE block's zone means as
//! colour zones and the big raw histogram, decoded from the library's ISP21 or ISP30 layout.

use core::mem::{offset_of, size_of};

use styx_aaa::{ColourZone, Statistics};
use styx_lemnos::rkisp::Generation;
use styx_lemnos::rkisp::uapi::{self, isp3x, isp21, isp32, isp35, isp39};

use crate::bytes::{get_u16, get_u32};

/// The colour zones' grid: the big raw AE block's 15x15 zones.
pub const AE_ZONES: u32 = 15;
/// Zones the AE block reports (`AE_ZONES` squared).
const ZONES: usize = (AE_ZONES * AE_ZONES) as usize;
/// Bins the big raw histogram reports.
const BINS: usize = 256;
/// Full scale of the AE block's red and blue zone means (10 bits, as the 3A reads them).
pub const AE_RB_FULL: f64 = 1023.0;
/// Full scale of the AE block's green zone means (12 bits).
pub const AE_G_FULL: f64 = 4095.0;

/// How one generation encodes each 15x15 raw AE zone.
enum ZoneEncoding {
    /// Separate `u16` fields at offsets `(r, g, b)` inside each `zone_bytes`-wide element.
    U16 {
        zone_bytes: usize,
        r: usize,
        g: usize,
        b: usize,
    },
    /// Packed 32-bit word (`g` bits `0..12`, `b` bits `12..22`, `r` bits `22..32`), with optional
    /// row stride past 15 elements (`row_bytes`: `15 * 4` for flat arrays, `size_of::<mean_line>()`
    /// for 15-line structs with trailing `reserved`).
    Packed32 { row_bytes: usize },
}

/// Where one generation's statistics are in its buffer: the buffer's size, the AE zones (their
/// count is [`ZONES`]), and the histogram's bins.
struct Where {
    len: usize,
    zones: usize,
    encoding: ZoneEncoding,
    hist: usize,
}

/// The layout of `generation`'s statistics buffer across all six Rockchip ISP generations.
fn layout(generation: Generation) -> Where {
    match generation {
        Generation::Isp21 => {
            type Buf = isp21::rkisp_isp21_stat_buffer;
            type Zone = isp21::isp2x_rawae_meas_data;
            Where {
                len: uapi::ISP21_STATS_BYTES,
                zones: offset_of!(Buf, params.rawae3.data),
                encoding: ZoneEncoding::U16 {
                    zone_bytes: size_of::<Zone>(),
                    r: offset_of!(Zone, channelr_xy),
                    g: offset_of!(Zone, channelg_xy),
                    b: offset_of!(Zone, channelb_xy),
                },
                hist: offset_of!(Buf, params.rawhist1.hist_bin),
            }
        }
        Generation::Isp30 => {
            type Buf = isp3x::rkisp3x_isp_stat_buffer;
            type Zone = isp3x::isp2x_rawae_meas_data;
            Where {
                len: uapi::ISP30_STATS_BYTES,
                zones: offset_of!(Buf, params.rawae3.data),
                encoding: ZoneEncoding::U16 {
                    zone_bytes: size_of::<Zone>(),
                    r: offset_of!(Zone, channelr_xy),
                    g: offset_of!(Zone, channelg_xy),
                    b: offset_of!(Zone, channelb_xy),
                },
                hist: offset_of!(Buf, params.rawhist1.hist_bin),
            }
        }
        Generation::Isp32 => {
            type Buf = isp32::rkisp32_isp_stat_buffer;
            type Zone = isp32::isp32_rawae_meas_data;
            Where {
                len: uapi::ISP32_STATS_BYTES,
                zones: offset_of!(Buf, params.rawae3_0.data),
                encoding: ZoneEncoding::Packed32 {
                    row_bytes: AE_ZONES as usize * size_of::<Zone>(),
                },
                hist: offset_of!(Buf, params.rawhist3.hist_bin),
            }
        }
        Generation::Isp32Lite => {
            type Buf = isp32::rkisp32_lite_stat_buffer;
            type Zone = isp32::isp2x_rawae_meas_data;
            Where {
                len: uapi::ISP32_LITE_STATS_BYTES,
                zones: offset_of!(Buf, params.rawae3.data),
                encoding: ZoneEncoding::U16 {
                    zone_bytes: size_of::<Zone>(),
                    r: offset_of!(Zone, channelr_xy),
                    g: offset_of!(Zone, channelg_xy),
                    b: offset_of!(Zone, channelb_xy),
                },
                hist: offset_of!(Buf, params.rawhist3.hist_bin),
            }
        }
        Generation::Isp35 => {
            type Buf = isp35::rkisp35_stat_buffer;
            type Line = isp35::isp33_rawae_mean_line;
            Where {
                len: uapi::ISP35_STATS_BYTES,
                zones: offset_of!(Buf, stat.rawae3.blk_y),
                encoding: ZoneEncoding::Packed32 {
                    row_bytes: size_of::<Line>(),
                },
                hist: offset_of!(Buf, stat.rawhist3.bin),
            }
        }
        Generation::Isp39 => {
            type Buf = isp39::rkisp39_stat_buffer;
            type Line = isp39::isp39_rawae_mean_line;
            Where {
                len: uapi::ISP39_STATS_BYTES,
                zones: offset_of!(Buf, stat.rawae3.blk_y),
                encoding: ZoneEncoding::Packed32 {
                    row_bytes: size_of::<Line>(),
                },
                hist: offset_of!(Buf, stat.rawhist3.bin),
            }
        }
    }
}

/// `buf` (the ISP's statistics buffer of `generation`, from its statistics stream) as
/// [`Statistics`], written into `out` (its buffers reused): the AE block's zone means as colour
/// zones of `pixels_per_zone` pixels each, the histogram as the histogram. The raw blocks measure
/// before white balance and lens shading. `None` when `buf` is shorter than a statistics buffer.
pub fn statistics(
    generation: Generation,
    buf: &[u8],
    pixels_per_zone: u32,
    out: &mut Statistics,
) -> Option<()> {
    let w = layout(generation);
    let buf = buf.get(..w.len)?;
    let n = f64::from(pixels_per_zone.max(1));
    out.colour.width = AE_ZONES;
    out.colour.height = AE_ZONES;
    out.colour.zones.clear();
    match w.encoding {
        ZoneEncoding::U16 {
            zone_bytes,
            r,
            g,
            b,
        } => {
            out.colour.zones.extend((0..ZONES).map(|i| {
                let at = w.zones + i * zone_bytes;
                ColourZone {
                    r: f64::from(get_u16(buf, at + r)) / AE_RB_FULL * n,
                    g: f64::from(get_u16(buf, at + g)) / AE_G_FULL * n,
                    b: f64::from(get_u16(buf, at + b)) / AE_RB_FULL * n,
                    counted: pixels_per_zone,
                }
            }));
        }
        ZoneEncoding::Packed32 { row_bytes } => {
            out.colour.zones.extend((0..ZONES).map(|i| {
                let row = i / AE_ZONES as usize;
                let col = i % AE_ZONES as usize;
                let at = w.zones + row * row_bytes + col * 4;
                let packed = get_u32(buf, at);
                let g = packed & 0x0fff;
                let b = (packed >> 12) & 0x03ff;
                let r = (packed >> 22) & 0x03ff;
                ColourZone {
                    r: f64::from(r) / AE_RB_FULL * n,
                    g: f64::from(g) / AE_G_FULL * n,
                    b: f64::from(b) / AE_RB_FULL * n,
                    counted: pixels_per_zone,
                }
            }));
        }
    }
    out.luma = None;
    out.histogram
        .set_bins((0..BINS).map(|i| u64::from(get_u32(buf, w.hist + 4 * i))));
    out.focus = None;
    out.pdaf = None;
    out.before_wb = true;
    out.before_lsc = true;
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytes::put_u16;

    #[test]
    fn decodes_packed32_and_u16_lite_rawae_and_rawhist3() {
        let pack = |r: u32, g: u32, b: u32| (g & 0x0fff) | ((b & 0x03ff) << 12) | ((r & 0x03ff) << 22);

        for (generation, zones_off, row_bytes, hist_off, len) in [
            (
                Generation::Isp32,
                offset_of!(isp32::rkisp32_isp_stat_buffer, params.rawae3_0.data),
                AE_ZONES as usize * 4,
                offset_of!(isp32::rkisp32_isp_stat_buffer, params.rawhist3.hist_bin),
                uapi::ISP32_STATS_BYTES,
            ),
            (
                Generation::Isp35,
                offset_of!(isp35::rkisp35_stat_buffer, stat.rawae3.blk_y),
                size_of::<isp35::isp33_rawae_mean_line>(),
                offset_of!(isp35::rkisp35_stat_buffer, stat.rawhist3.bin),
                uapi::ISP35_STATS_BYTES,
            ),
            (
                Generation::Isp39,
                offset_of!(isp39::rkisp39_stat_buffer, stat.rawae3.blk_y),
                size_of::<isp39::isp39_rawae_mean_line>(),
                offset_of!(isp39::rkisp39_stat_buffer, stat.rawhist3.bin),
                uapi::ISP39_STATS_BYTES,
            ),
        ] {
            let mut buf = vec![0u8; len];
            // Write zone (row=1, col=2) => index 17.
            let word = pack(512, 2048, 256);
            buf[zones_off + row_bytes + 8..zones_off + row_bytes + 12]
                .copy_from_slice(&word.to_le_bytes());
            buf[hist_off + 12..hist_off + 16].copy_from_slice(&42u32.to_le_bytes());
            let mut out = Statistics::default();
            statistics(generation, &buf, 100, &mut out).expect("decode ok");
            assert_eq!(out.colour.zones.len(), ZONES);
            let z = out.colour.zones[17];
            assert!((z.r - 512.0 / 1023.0 * 100.0).abs() < 1e-6, "{generation:?} r");
            assert!((z.g - 2048.0 / 4095.0 * 100.0).abs() < 1e-6, "{generation:?} g");
            assert!((z.b - 256.0 / 1023.0 * 100.0).abs() < 1e-6, "{generation:?} b");
            assert_eq!(out.histogram.bins()[3], 42, "{generation:?} hist");
        }

        // Isp32Lite uses u16 channels.
        let mut lite = vec![0u8; uapi::ISP32_LITE_STATS_BYTES];
        let zoff = offset_of!(isp32::rkisp32_lite_stat_buffer, params.rawae3.data);
        let hoff = offset_of!(isp32::rkisp32_lite_stat_buffer, params.rawhist3.hist_bin);
        put_u16(&mut lite, zoff + offset_of!(isp32::isp2x_rawae_meas_data, channelr_xy), 511);
        put_u16(&mut lite, zoff + offset_of!(isp32::isp2x_rawae_meas_data, channelb_xy), 255);
        put_u16(&mut lite, zoff + offset_of!(isp32::isp2x_rawae_meas_data, channelg_xy), 1023);
        lite[hoff..hoff + 4].copy_from_slice(&99u32.to_le_bytes());
        let mut out = Statistics::default();
        statistics(Generation::Isp32Lite, &lite, 100, &mut out).expect("lite decode");
        let z = out.colour.zones[0];
        assert!((z.r - 511.0 / 1023.0 * 100.0).abs() < 1e-6);
        assert!((z.g - 1023.0 / 4095.0 * 100.0).abs() < 1e-6);
        assert!((z.b - 255.0 / 1023.0 * 100.0).abs() < 1e-6);
        assert_eq!(out.histogram.bins()[0], 99);
    }
}
