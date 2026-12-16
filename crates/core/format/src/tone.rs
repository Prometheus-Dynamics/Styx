//! A stream's tone curve: the piecewise-linear map from linear light to code value that the
//! frames labelled [`Transfer::Curve`](crate::Transfer::Curve) were made with.

/// The most knots a [`ToneCurve`] holds.
pub const MAX_TONE_KNOTS: usize = 65;

/// A tone curve as knots `[linear, code]`, both on a 16-bit scale (0 to 65535 is 0 to 1),
/// linear rising strictly from 0 to 65535 and code never falling: the curve is the straight line
/// between each pair of neighbours. Fixed size, no heap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ToneCurve {
    knots: [[u16; 2]; MAX_TONE_KNOTS],
    len: u8,
}

impl ToneCurve {
    /// The curve through `knots`, or `None` when there are fewer than 2 or more than
    /// [`MAX_TONE_KNOTS`], when the first does not start at linear 0 or the last end at 65535,
    /// or when linear does not rise or code falls between two neighbours.
    pub fn new(knots: &[[u16; 2]]) -> Option<Self> {
        if !(2..=MAX_TONE_KNOTS).contains(&knots.len())
            || knots[0][0] != 0
            || knots[knots.len() - 1][0] != u16::MAX
            || knots
                .windows(2)
                .any(|w| w[1][0] <= w[0][0] || w[1][1] < w[0][1])
        {
            return None;
        }
        let mut out = Self {
            knots: [[0; 2]; MAX_TONE_KNOTS],
            len: knots.len() as u8,
        };
        out.knots[..knots.len()].copy_from_slice(knots);
        Some(out)
    }

    /// The curve through `points` given as fractions (0 to 1, each rounded to the 16-bit
    /// scale), with [`ToneCurve::new`]'s rules after rounding.
    pub fn from_unit_points(points: &[(f64, f64)]) -> Option<Self> {
        if points.len() > MAX_TONE_KNOTS {
            return None;
        }
        let mut knots = [[0_u16; 2]; MAX_TONE_KNOTS];
        for (knot, &(x, y)) in knots.iter_mut().zip(points) {
            *knot = [unit_to_u16(x), unit_to_u16(y)];
        }
        Self::new(&knots[..points.len()])
    }

    /// The knots, `[linear, code]` on the 16-bit scale.
    pub fn knots(&self) -> &[[u16; 2]] {
        &self.knots[..usize::from(self.len)]
    }

    /// The code value (0 to 1) the curve gives linear light `x` (0 to 1, clamped).
    pub fn encode(&self, x: f64) -> f64 {
        let x = x.clamp(0.0, 1.0) * f64::from(u16::MAX);
        let knots = self.knots();
        let i = knots
            .windows(2)
            .position(|w| x <= f64::from(w[1][0]))
            .unwrap_or(knots.len() - 2);
        let ([x0, y0], [x1, y1]) = (knots[i], knots[i + 1]);
        let (x0, y0, x1, y1) = (f64::from(x0), f64::from(y0), f64::from(x1), f64::from(y1));
        (y0 + (x - x0) * (y1 - y0) / (x1 - x0)) / f64::from(u16::MAX)
    }
}

fn unit_to_u16(v: f64) -> u16 {
    // `as` saturates, and NaN becomes 0.
    (v.clamp(0.0, 1.0) * f64::from(u16::MAX) + 0.5) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_curve_keeps_its_knots_and_refuses_what_is_no_curve() {
        let curve = ToneCurve::new(&[[0, 0], [16384, 40000], [65535, 65535]]).expect("a curve");
        assert_eq!(curve.knots(), &[[0, 0], [16384, 40000], [65535, 65535]]);
        for bad in [
            &[[0, 0]][..],
            &[[1, 0], [65535, 65535]],
            &[[0, 0], [65534, 65535]],
            &[[0, 0], [100, 9], [100, 10], [65535, 65535]],
            &[[0, 0], [100, 9], [200, 8], [65535, 65535]],
        ] {
            assert_eq!(ToneCurve::new(bad), None, "{bad:?}");
        }
        assert_eq!(ToneCurve::new(&[[0, 0]; MAX_TONE_KNOTS + 1]), None);
    }

    #[test]
    fn unit_points_round_to_the_scale_and_encode_between_knots() {
        let curve =
            ToneCurve::from_unit_points(&[(0.0, 0.0), (0.25, 0.5), (1.0, 1.0)]).expect("a curve");
        assert_eq!(curve.knots(), &[[0, 0], [16384, 32768], [65535, 65535]]);
        assert_eq!(curve.encode(0.0), 0.0);
        assert_eq!(curve.encode(1.0), 1.0);
        assert_eq!(curve.encode(2.0), 1.0, "clamped");
        let half = curve.encode(16384.0 / 65535.0);
        assert!((half - 32768.0 / 65535.0).abs() < 1e-12, "{half}");
        let mid = curve.encode(0.625);
        assert!((mid - 0.75).abs() < 1e-4, "{mid}");
    }
}
