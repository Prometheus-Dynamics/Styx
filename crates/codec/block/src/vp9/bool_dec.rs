//! VP9 boolean (arithmetic range) entropy decoder (VP9 spec section 9.2).

use crate::bitstream::{Error, Result};

/// Boolean range decoder per VP9 specification section 9.2.
#[derive(Clone, Debug)]
pub struct BoolDecoder<'a> {
    data: &'a [u8],
    /// Next bit position to pull from `data` (MSB-first within each byte).
    bit_pos: usize,
    /// Current interval width (`128..=255` after renormalization).
    range: u32,
    /// Current 8-bit window inside the interval.
    value: u32,
}

impl<'a> BoolDecoder<'a> {
    /// Initializes a VP9 spec 9.2.1 boolean decoder over `data`, verifying the leading marker
    /// bit (`read_bool(128) == 0`).
    pub fn new(data: &'a [u8]) -> Result<Self> {
        let mut dec = Self::new_raw(data)?;
        if dec.read_bit()? {
            return Err(Error::Invalid("VP9 bool decoder marker bit must be 0"));
        }
        Ok(dec)
    }

    /// Initializes the decoder without consuming the VP9 marker bit (for general boolean streams
    /// and unit tests).
    pub fn new_raw(data: &'a [u8]) -> Result<Self> {
        let first = *data.first().ok_or(Error::Truncated)?;
        Ok(Self {
            data,
            bit_pos: 8,
            range: 255,
            value: u32::from(first),
        })
    }

    /// Reads one boolean symbol with probability `prob` of being `false` (0), in `0..=255`
    /// (VP9 spec 9.2.2).
    pub fn read_bool(&mut self, prob: u8) -> Result<bool> {
        let split = 1u32 + (((self.range - 1) * u32::from(prob)) >> 8);
        let bit = if self.value >= split {
            self.range -= split;
            self.value -= split;
            true
        } else {
            self.range = split;
            false
        };

        while self.range < 128 {
            self.range <<= 1;
            let next_bit = if self.bit_pos < self.data.len().saturating_mul(8) {
                let byte = self.data[self.bit_pos >> 3];
                self.bit_pos += 1;
                u32::from((byte >> (7 - ((self.bit_pos - 1) & 7))) & 1)
            } else {
                // VP9 allows zero-padding past end when remaining range still decodes symbols.
                self.bit_pos += 1;
                0
            };
            self.value = (self.value << 1) | next_bit;
        }

        Ok(bit)
    }

    /// Reads a single equiprobable bit (`read_bool(128)`).
    #[inline]
    pub fn read_bit(&mut self) -> Result<bool> {
        self.read_bool(128)
    }

    /// Reads an `n`-bit unsigned literal MSB-first (VP9 spec 9.2.3).
    pub fn read_literal(&mut self, n: u32) -> Result<u32> {
        if n > 32 {
            return Err(Error::Invalid("bool literal wider than 32 bits"));
        }
        let mut x = 0u32;
        for _ in 0..n {
            x = (x << 1) | u32::from(self.read_bit()?);
        }
        Ok(x)
    }

    /// Returns the number of bits consumed so far (approximate to the next input pull).
    #[inline]
    pub const fn bits_read(&self) -> usize {
        self.bit_pos
    }
}

/// Companion boolean encoder used by unit tests to synthesize exact VP9 compressed headers.
#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct BoolEncoder {
    out: Vec<u8>,
    low: u32,
    range: u32,
    count: i32,
}

#[cfg(test)]
impl BoolEncoder {
    pub fn new() -> Self {
        Self {
            out: Vec::new(),
            low: 0,
            range: 255,
            count: -24,
        }
    }

    pub fn write_bool(&mut self, bit: bool, prob: u8) {
        let split = 1u32 + (((self.range - 1) * u32::from(prob)) >> 8);
        if bit {
            self.low += split;
            self.range -= split;
        } else {
            self.range = split;
        }
        let shift = (self.range.leading_zeros() as i32) - 24;
        self.range <<= shift;
        self.count += shift;
        if self.count >= 0 {
            let offset = shift - self.count;
            if ((self.low << (offset - 1)) & 0x8000_0000) != 0 {
                // Propagate carry.
                let mut i = self.out.len();
                while i > 0 {
                    i -= 1;
                    self.out[i] = self.out[i].wrapping_add(1);
                    if self.out[i] != 0 {
                        break;
                    }
                }
            }
            self.out.push(((self.low >> (24 - offset)) & 0xff) as u8);
            self.low <<= offset;
            let shift2 = self.count;
            self.low &= 0x00ff_ffff;
            self.count -= 8;
            let _ = shift2;
        } else {
            self.low <<= shift;
        }
    }

    pub fn write_bit(&mut self, bit: bool) {
        self.write_bool(bit, 128);
    }

    pub fn write_literal(&mut self, val: u32, n: u32) {
        for i in (0..n).rev() {
            self.write_bit(((val >> i) & 1) != 0);
        }
    }

    pub fn finish(mut self) -> Vec<u8> {
        for _ in 0..32 {
            self.write_bit(false);
        }
        self.out
    }
}
