//! AV1 LEB128 decoding, OBU splitting (AV1 spec 5.3), and AV1-specific bit-reader primitives
//! (`uvlc`, `le`, `su`, `ns`, `trailing_bits`).

use crate::bitstream::{BitReader, Error, Result};

/// AV1 OBU types (spec 6.2.2).
pub const OBU_SEQUENCE_HEADER: u8 = 1;
pub const OBU_TEMPORAL_DELIMITER: u8 = 2;
pub const OBU_FRAME_HEADER: u8 = 3;
pub const OBU_TILE_GROUP: u8 = 4;
pub const OBU_METADATA: u8 = 5;
pub const OBU_FRAME: u8 = 6;
pub const OBU_REDUNDANT_FRAME_HEADER: u8 = 7;
pub const OBU_TILE_LIST: u8 = 8;
pub const OBU_PADDING: u8 = 15;

/// Optional OBU extension header (AV1 spec 5.3.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObuExtension {
    pub temporal_id: u8,
    pub spatial_id: u8,
}

/// One parsed OBU slice inside a temporal unit / input buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Obu<'a> {
    pub obu_type: u8,
    pub extension: Option<ObuExtension>,
    pub has_size_field: bool,
    /// Byte offset of `raw[0]` inside the original input slice.
    pub offset: usize,
    /// Byte offset of `payload[0]` inside the original input slice.
    pub payload_offset: usize,
    /// Full OBU bytes including header and optional LEB128 size field.
    pub raw: &'a [u8],
    /// OBU payload bytes (excluding header, extension, and size field).
    pub payload: &'a [u8],
}

/// Reads an unsigned LEB128 integer (AV1 spec 5.3.2).
///
/// Returns `(value, bytes_consumed)`. Per spec, at most 8 bytes are read and the decoded value
/// must fit in `u32`.
pub fn read_leb128(data: &[u8]) -> Result<(u64, usize)> {
    let mut value = 0u64;
    for i in 0..8 {
        let byte = *data.get(i).ok_or(Error::Truncated)?;
        if i == 7 && (byte & 0x80) != 0 {
            return Err(Error::Invalid("leb128 exceeds 8 bytes"));
        }
        value |= u64::from(byte & 0x7f) << (i * 7);
        if (byte & 0x80) == 0 {
            if value > u32::MAX as u64 {
                return Err(Error::Invalid("leb128 exceeds u32::MAX"));
            }
            return Ok((value, i + 1));
        }
    }
    Err(Error::Invalid("leb128 exceeds 8 bytes"))
}

/// Iterator over OBUs in an AV1 low-overhead bitstream (AV1 spec 5.3.1).
#[derive(Clone, Debug)]
pub struct ObuIter<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Iterator for ObuIter<'a> {
    type Item = Result<Obu<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.data.len() {
            return None;
        }
        Some(self.parse_one())
    }
}

impl<'a> ObuIter<'a> {
    fn parse_one(&mut self) -> Result<Obu<'a>> {
        let start = self.pos;
        let header = *self.data.get(self.pos).ok_or(Error::Truncated)?;
        self.pos += 1;

        let forbidden = (header >> 7) & 1;
        if forbidden != 0 {
            return Err(Error::Invalid("obu_forbidden_bit must be 0"));
        }
        let obu_type = (header >> 3) & 0x0f;
        let has_extension = ((header >> 2) & 1) != 0;
        let has_size_field = ((header >> 1) & 1) != 0;
        let _reserved = header & 1;

        let extension = if has_extension {
            let ext = *self.data.get(self.pos).ok_or(Error::Truncated)?;
            self.pos += 1;
            Some(ObuExtension {
                temporal_id: (ext >> 5) & 0x07,
                spatial_id: (ext >> 3) & 0x03,
            })
        } else {
            None
        };

        let payload_len = if has_size_field {
            let (sz, consumed) = read_leb128(&self.data[self.pos..])?;
            self.pos += consumed;
            usize::try_from(sz).map_err(|_| Error::Invalid("obu_size overflow"))?
        } else {
            self.data.len() - self.pos
        };

        let payload_offset = self.pos;
        let end = self
            .pos
            .checked_add(payload_len)
            .filter(|&e| e <= self.data.len())
            .ok_or(Error::Truncated)?;
        let payload = &self.data[payload_offset..end];
        let raw = &self.data[start..end];
        self.pos = end;

        Ok(Obu {
            obu_type,
            extension,
            has_size_field,
            offset: start,
            payload_offset,
            raw,
            payload,
        })
    }
}

/// Splits an AV1 byte buffer into all OBUs it contains.
pub fn split_obus(data: &[u8]) -> Result<Vec<Obu<'_>>> {
    ObuIter { data, pos: 0 }.collect()
}

/// Returns a lazy iterator over OBUs in `data`.
pub const fn obu_iter(data: &[u8]) -> ObuIter<'_> {
    ObuIter { data, pos: 0 }
}

/// AV1 bit-reading helpers built on top of [`BitReader`].
pub(crate) struct Av1Bits<'a> {
    br: BitReader<'a>,
}

impl<'a> Av1Bits<'a> {
    pub const fn new(data: &'a [u8]) -> Self {
        Self {
            br: BitReader::new(data),
        }
    }

    #[allow(dead_code)]
    #[inline]
    pub const fn bit_pos(&self) -> usize {
        self.br.bit_pos()
    }

    #[allow(dead_code)]
    #[inline]
    pub const fn bits_left(&self) -> usize {
        self.br.bits_left()
    }

    #[inline]
    pub fn flag(&mut self) -> Result<bool> {
        self.br.flag()
    }

    #[inline]
    pub fn bits(&mut self, n: u32) -> Result<u32> {
        if n == 0 {
            return Ok(0);
        }
        self.br.bits(n)
    }

    #[inline]
    pub fn skip(&mut self, n: usize) -> Result<()> {
        self.br.skip(n)
    }

    /// `byte_alignment()` (AV1 5.3.5): advances to the next byte boundary reading zero bits.
    pub fn byte_alignment(&mut self) -> Result<()> {
        let rem = self.br.bit_pos() & 7;
        if rem != 0 {
            let pad = 8 - rem;
            self.br.skip(pad)?;
        }
        Ok(())
    }

    /// `uvlc()` (AV1 4.10.3).
    pub fn uvlc(&mut self) -> Result<u32> {
        let mut leading_zeros = 0u32;
        while !self.flag()? {
            leading_zeros += 1;
            if leading_zeros >= 32 {
                return Ok(u32::MAX);
            }
        }
        let val = self.bits(leading_zeros)?;
        Ok(val.wrapping_add((1u32 << leading_zeros) - 1))
    }

    /// `le(n)` (AV1 4.10.4): reads `n` bytes in little-endian order (must be byte aligned).
    #[allow(dead_code)]
    pub fn le(&mut self, n: u32) -> Result<u32> {
        if n > 4 {
            return Err(Error::Invalid("le(n) with n > 4"));
        }
        let mut t = 0u32;
        for i in 0..n {
            let byte = self.bits(8)?;
            t |= byte << (i * 8);
        }
        Ok(t)
    }

    /// `ns(n)` (AV1 4.10.7): non-symmetric unsigned coded integer in `0..n`.
    pub fn ns(&mut self, n: u32) -> Result<u32> {
        if n <= 1 {
            return Ok(0);
        }
        let w = floor_log2(n) + 1;
        let m = (1u32 << w) - n;
        let v = self.bits(w - 1)?;
        if v < m {
            Ok(v)
        } else {
            let extra = self.bits(1)?;
            Ok((v << 1) - m + extra)
        }
    }

    /// `su(n)` (AV1 4.10.6): signed two's-complement integer of width `n` (1..=32).
    pub fn su(&mut self, n: u32) -> Result<i32> {
        if n == 0 || n > 32 {
            return Err(Error::Invalid("su(n) width out of range"));
        }
        let value = self.bits(n)?;
        if n == 32 {
            return Ok(value as i32);
        }
        let sign_mask = 1u32 << (n - 1);
        if (value & sign_mask) != 0 {
            Ok((value as i32) - ((1u32 << n) as i32))
        } else {
            Ok(value as i32)
        }
    }

    /// Byte offset after aligning to the next byte boundary.
    pub fn byte_offset_aligned(&mut self) -> Result<usize> {
        self.byte_alignment()?;
        Ok(self.br.byte_offset())
    }
}

/// Floor of base-2 logarithm for positive integers (`x >= 1`).
#[inline]
pub const fn floor_log2(x: u32) -> u32 {
    if x == 0 {
        0
    } else {
        31 - x.leading_zeros()
    }
}
