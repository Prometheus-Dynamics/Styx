//! Colour spaces and ranges.

/// The colour space of a frame's samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ColorSpace {
    /// sRGB.
    Srgb,
    /// Rec. 709.
    Bt709,
    /// Rec. 2020.
    Bt2020,
    /// Rec. 601: what a USB camera's YUV is unless it says otherwise (limited range), and JPEG's
    /// YCbCr (full range).
    Bt601,
    /// Not known.
    Unknown,
}

impl ColorSpace {
    /// A stable one-byte code for recordings and wire formats: 0 sRGB, 1 BT.709, 2 BT.2020,
    /// 3 unknown, 4 BT.601.
    pub const fn code(self) -> u8 {
        match self {
            Self::Srgb => 0,
            Self::Bt709 => 1,
            Self::Bt2020 => 2,
            Self::Unknown => 3,
            Self::Bt601 => 4,
        }
    }

    /// The colour space of [`ColorSpace::code`]; codes it does not know are `Unknown`.
    pub const fn from_code(code: u8) -> Self {
        match code {
            0 => Self::Srgb,
            1 => Self::Bt709,
            2 => Self::Bt2020,
            4 => Self::Bt601,
            _ => Self::Unknown,
        }
    }
}

/// Which part of the sample range carries the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ColorRange {
    /// Every code value (0 to 255 for 8 bits).
    Full,
    /// Video range (16 to 235 luma, 16 to 240 chroma for 8 bits).
    Limited,
    /// Not known.
    Unknown,
}

/// How a frame's code values relate to the light that made them: the transfer function its maker
/// applied. A consumer that needs linear light (an edge fit, a photometric measure) inverts it.
///
/// Whatever makes a frame says this only when it knows it is true: a control that changes the
/// curve after the label was given (a gamma control, say) makes it [`Transfer::Unknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Transfer {
    /// Not known.
    #[default]
    Unknown,
    /// Linear in light: a sensor's raw values (a black level pedestal may sit under them).
    Linear,
    /// The sRGB curve (IEC 61966-2-1).
    Srgb,
    /// The BT.709 curve (also BT.601's and BT.2020's at 10 bits and below).
    Bt709,
    /// A curve of the stream's own, given beside the stream as a [`crate::ToneCurve`]: for
    /// Styx's ISPs, the camera tuning's curve with the brightness and contrast controls in it.
    Curve,
}

impl Transfer {
    /// A stable code: 0 unknown, 1 linear, 2 sRGB, 3 BT.709, 4 curve. It fits in four bits.
    pub const fn code(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::Linear => 1,
            Self::Srgb => 2,
            Self::Bt709 => 3,
            Self::Curve => 4,
        }
    }

    /// The transfer of [`Transfer::code`]; codes it does not know are `Unknown`.
    pub const fn from_code(code: u8) -> Self {
        match code {
            1 => Self::Linear,
            2 => Self::Srgb,
            3 => Self::Bt709,
            4 => Self::Curve,
            _ => Self::Unknown,
        }
    }

    /// The name a status or a metadata field gives it (`unknown`, `linear`, `srgb`, `bt709`,
    /// `curve`).
    pub const fn name(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Linear => "linear",
            Self::Srgb => "srgb",
            Self::Bt709 => "bt709",
            Self::Curve => "curve",
        }
    }
}

/// The one-byte colour code the wire formats carry: the colour space's code
/// ([`ColorSpace::code`]) in the low four bits and the transfer's ([`Transfer::code`]) in the high
/// four.
pub const fn color_byte(color: ColorSpace, transfer: Transfer) -> u8 {
    color.code() | transfer.code() << 4
}

/// What [`color_byte`] packed, read back.
pub const fn split_color_byte(byte: u8) -> (ColorSpace, Transfer) {
    (
        ColorSpace::from_code(byte & 0x0f),
        Transfer::from_code(byte >> 4),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_colour_byte_carries_both_and_old_bytes_read_as_no_transfer() {
        let spaces = [
            ColorSpace::Srgb,
            ColorSpace::Bt709,
            ColorSpace::Bt2020,
            ColorSpace::Unknown,
            ColorSpace::Bt601,
        ];
        let transfers = [
            Transfer::Unknown,
            Transfer::Linear,
            Transfer::Srgb,
            Transfer::Bt709,
            Transfer::Curve,
        ];
        for color in spaces {
            assert_eq!(split_color_byte(color.code()), (color, Transfer::Unknown));
            for transfer in transfers {
                assert_eq!(
                    split_color_byte(color_byte(color, transfer)),
                    (color, transfer)
                );
                assert_eq!(Transfer::from_code(transfer.code()), transfer);
            }
        }
    }
}
