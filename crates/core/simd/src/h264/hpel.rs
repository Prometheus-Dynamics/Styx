//! The H.264 six-tap half-pel filter (8.4.2.2.1) over rows, and the rounded mean of two
//! blocks that makes quarter positions: an encoder's half-pel planes of a reference picture.
//! Rows are taken whole, so the caller lays out the clamped edges.

use super::super::SimdBackend;

/// The six-tap sums (`E − 5F + 20G + 20H − 5I + J`) of `src` at each output position `x`
/// over `src[x..x + 6]` into `sums`, and the half-pel samples `clip((sum + 16) >> 5)` into
/// `half`. `src` holds `sums.len() + 5` samples, `half` at least `sums.len()`.
pub fn hpel_h(src: &[u8], sums: &mut [i16], half: &mut [u8]) -> SimdBackend {
    let n = sums.len();
    assert!(src.len() >= n + 5 && half.len() >= n);
    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
    if crate::vector_enabled() && crate::X86FeatureSet::detect().avx2 && n >= 16 {
        // SAFETY: AVX2 support verified and slice lengths asserted above.
        let done = unsafe { crate::x86::h264::hpel_h_avx2(src, sums, half) };
        if done < n {
            hpel_h_scalar(&src[done..], &mut sums[done..], &mut half[done..]);
        }
        return SimdBackend::X86Avx2;
    }
    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
    if crate::vector_enabled() && n >= 8 {
        // SAFETY: NEON is part of the AArch64 baseline and slice lengths were asserted above.
        let done = unsafe { crate::neon::h264::hpel_h_neon(src, sums, half) };
        if done < n {
            hpel_h_scalar(&src[done..], &mut sums[done..], &mut half[done..]);
        }
        return SimdBackend::Neon;
    }
    #[cfg(all(feature = "rvv", target_arch = "riscv64", target_os = "linux"))]
    if super::super::rvv::h264_hpel::hpel_h(src, sums, half) {
        return SimdBackend::Rvv;
    }
    hpel_h_scalar(src, sums, half);
    SimdBackend::Scalar
}

/// The scalar [`hpel_h`].
pub fn hpel_h_scalar(src: &[u8], sums: &mut [i16], half: &mut [u8]) {
    for (x, (s, h)) in sums.iter_mut().zip(half.iter_mut()).enumerate() {
        let p = |k: usize| i32::from(src[x + k]);
        let v = p(0) + p(5) - 5 * (p(1) + p(4)) + 20 * (p(2) + p(3));
        *s = v as i16;
        *h = ((v + 16) >> 5).clamp(0, 255) as u8;
    }
}

/// The vertical half-pel samples between rows: `out[x]` from `rows[0..6][x]`, rounded and
/// clipped as [`hpel_h`]'s. Each row holds at least `out.len()` samples.
pub fn hpel_v(rows: [&[u8]; 6], out: &mut [u8]) -> SimdBackend {
    assert!(rows.iter().all(|r| r.len() >= out.len()));
    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
    if crate::vector_enabled() && crate::X86FeatureSet::detect().avx2 && out.len() >= 16 {
        // SAFETY: AVX2 support verified and slice lengths asserted above.
        let done = unsafe { crate::x86::h264::hpel_v_avx2(rows, out) };
        if done < out.len() {
            hpel_v_scalar(rows.map(|r| &r[done..]), &mut out[done..]);
        }
        return SimdBackend::X86Avx2;
    }
    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
    if crate::vector_enabled() && out.len() >= 8 {
        // SAFETY: NEON is part of the AArch64 baseline and slice lengths were asserted above.
        let done = unsafe { crate::neon::h264::hpel_v_neon(rows, out) };
        if done < out.len() {
            hpel_v_scalar(rows.map(|r| &r[done..]), &mut out[done..]);
        }
        return SimdBackend::Neon;
    }
    #[cfg(all(feature = "rvv", target_arch = "riscv64", target_os = "linux"))]
    if super::super::rvv::h264_hpel::hpel_v(rows, out) {
        return SimdBackend::Rvv;
    }
    hpel_v_scalar(rows, out);
    SimdBackend::Scalar
}

/// The scalar [`hpel_v`].
pub fn hpel_v_scalar(rows: [&[u8]; 6], out: &mut [u8]) {
    for (x, o) in out.iter_mut().enumerate() {
        let p = |k: usize| i32::from(rows[k][x]);
        let v = p(0) + p(5) - 5 * (p(1) + p(4)) + 20 * (p(2) + p(3));
        *o = ((v + 16) >> 5).clamp(0, 255) as u8;
    }
}

/// The centre half-pel samples: the six-tap filter across six rows of [`hpel_h`]'s sums,
/// `clip((sum + 512) >> 10)`. Each row holds at least `out.len()` sums.
pub fn hpel_j(rows: [&[i16]; 6], out: &mut [u8]) -> SimdBackend {
    assert!(rows.iter().all(|r| r.len() >= out.len()));
    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
    if crate::vector_enabled() && crate::X86FeatureSet::detect().avx2 && out.len() >= 16 {
        // SAFETY: AVX2 support verified and slice lengths asserted above.
        let done = unsafe { crate::x86::h264::hpel_j_avx2(rows, out) };
        if done < out.len() {
            hpel_j_scalar(rows.map(|r| &r[done..]), &mut out[done..]);
        }
        return SimdBackend::X86Avx2;
    }
    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
    if crate::vector_enabled() && out.len() >= 8 {
        // SAFETY: NEON is part of the AArch64 baseline and slice lengths were asserted above.
        let done = unsafe { crate::neon::h264::hpel_j_neon(rows, out) };
        if done < out.len() {
            hpel_j_scalar(rows.map(|r| &r[done..]), &mut out[done..]);
        }
        return SimdBackend::Neon;
    }
    #[cfg(all(feature = "rvv", target_arch = "riscv64", target_os = "linux"))]
    if super::super::rvv::h264_hpel::hpel_j(rows, out) {
        return SimdBackend::Rvv;
    }
    hpel_j_scalar(rows, out);
    SimdBackend::Scalar
}

/// The scalar [`hpel_j`].
pub fn hpel_j_scalar(rows: [&[i16]; 6], out: &mut [u8]) {
    for (x, o) in out.iter_mut().enumerate() {
        let p = |k: usize| i32::from(rows[k][x]);
        let v = p(0) + p(5) - 5 * (p(1) + p(4)) + 20 * (p(2) + p(3));
        *o = ((v + 512) >> 10).clamp(0, 255) as u8;
    }
}

/// The rounded-up mean `(a + b + 1) >> 1` of two 16x16 blocks (rows `a_stride` and
/// `b_stride` apart) into `out`.
pub fn avg16(
    a: &[u8],
    a_stride: usize,
    b: &[u8],
    b_stride: usize,
    out: &mut [u8; 256],
) -> SimdBackend {
    assert!(a.len() >= 15 * a_stride + 16 && b.len() >= 15 * b_stride + 16);
    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
    if crate::vector_enabled()
        && (cfg!(target_arch = "x86_64") || crate::X86FeatureSet::detect().sse2)
    {
        // SAFETY: SSE2 support is guaranteed on x86_64 (or verified on x86) and slice lengths asserted above.
        unsafe { crate::x86::h264::avg16_sse2(a, a_stride, b, b_stride, out) };
        return SimdBackend::X86Sse2;
    }
    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
    if crate::vector_enabled() {
        // SAFETY: NEON is part of the AArch64 baseline and slice lengths were asserted above.
        unsafe { crate::neon::h264::avg16_neon(a, a_stride, b, b_stride, out) };
        return SimdBackend::Neon;
    }
    #[cfg(all(feature = "rvv", target_arch = "riscv64", target_os = "linux"))]
    if super::super::rvv::h264_hpel::avg16(a, a_stride, b, b_stride, out) {
        return SimdBackend::Rvv;
    }
    avg16_scalar(a, a_stride, b, b_stride, out);
    SimdBackend::Scalar
}

/// The scalar [`avg16`].
pub fn avg16_scalar(a: &[u8], a_stride: usize, b: &[u8], b_stride: usize, out: &mut [u8; 256]) {
    for r in 0..16 {
        let (x, y) = (&a[r * a_stride..][..16], &b[r * b_stride..][..16]);
        for ((o, &p), &q) in out[r * 16..][..16].iter_mut().zip(x).zip(y) {
            *o = ((u16::from(p) + u16::from(q) + 1) >> 1) as u8;
        }
    }
}

/// Fused SAD of `src` (16x16, rows `src_stride` apart) against the rounded-up mean
/// `(a + b + 1) >> 1` of two 16x16 blocks (rows `a_stride` and `b_stride` apart).
pub fn sad_avg16(
    src: &[u8],
    src_stride: usize,
    a: &[u8],
    a_stride: usize,
    b: &[u8],
    b_stride: usize,
) -> u32 {
    assert!(
        src.len() >= 15 * src_stride + 16
            && a.len() >= 15 * a_stride + 16
            && b.len() >= 15 * b_stride + 16
    );
    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
    if crate::vector_enabled()
        && (cfg!(target_arch = "x86_64") || crate::X86FeatureSet::detect().sse2)
    {
        // SAFETY: SSE2 support is guaranteed on x86_64 (or verified on x86) and slice lengths asserted above.
        return unsafe { crate::x86::h264::sad_avg16_sse2(src, src_stride, a, a_stride, b, b_stride) };
    }
    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
    if crate::vector_enabled() {
        // SAFETY: NEON is part of the AArch64 baseline and slice lengths were asserted above.
        return unsafe { crate::neon::h264::sad_avg16_neon(src, src_stride, a, a_stride, b, b_stride) };
    }
    sad_avg16_scalar(src, src_stride, a, a_stride, b, b_stride)
}

/// Fused SAD of `src` against the rounded-up mean `(a + b + 1) >> 1` with early exit: if the
/// partial sum reaches `limit`, returns a value `>= limit`; otherwise returns the exact SAD.
pub fn sad_avg16_limit(
    src: &[u8],
    src_stride: usize,
    a: &[u8],
    a_stride: usize,
    b: &[u8],
    b_stride: usize,
    limit: u32,
) -> u32 {
    assert!(
        src.len() >= 15 * src_stride + 16
            && a.len() >= 15 * a_stride + 16
            && b.len() >= 15 * b_stride + 16
    );
    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
    if crate::vector_enabled()
        && (cfg!(target_arch = "x86_64") || crate::X86FeatureSet::detect().sse2)
    {
        if crate::X86FeatureSet::detect().avx2 {
            // SAFETY: AVX2 support verified and slice lengths asserted above.
            return unsafe {
                crate::x86::h264::sad_avg16_limit_avx2(
                    src.as_ptr(),
                    src_stride,
                    a.as_ptr(),
                    a_stride,
                    b.as_ptr(),
                    b_stride,
                    limit,
                )
            };
        }
        // SAFETY: SSE2 support is guaranteed on x86_64 (or verified on x86) and slice lengths asserted above.
        return unsafe {
            crate::x86::h264::sad_avg16_limit_sse2(
                src.as_ptr(),
                src_stride,
                a.as_ptr(),
                a_stride,
                b.as_ptr(),
                b_stride,
                limit,
            )
        };
    }
    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
    if crate::vector_enabled() {
        // SAFETY: NEON is part of the AArch64 baseline and slice lengths were asserted above.
        return unsafe {
            crate::neon::h264::sad_avg16_limit_neon(
                src.as_ptr(),
                src_stride,
                a.as_ptr(),
                a_stride,
                b.as_ptr(),
                b_stride,
                limit,
            )
        };
    }
    sad_avg16_limit_scalar(src, src_stride, a, a_stride, b, b_stride, limit)
}

/// The scalar early-exit [`sad_avg16_limit`].
#[cold]
#[inline(never)]
pub fn sad_avg16_limit_scalar(
    src: &[u8],
    src_stride: usize,
    a: &[u8],
    a_stride: usize,
    b: &[u8],
    b_stride: usize,
    limit: u32,
) -> u32 {
    let mut s = 0u32;
    for r in 0..16 {
        let sr = &src[r * src_stride..][..16];
        let ar = &a[r * a_stride..][..16];
        let br = &b[r * b_stride..][..16];
        for ((&sv, &av), &bv) in sr.iter().zip(ar).zip(br) {
            let avg = ((u16::from(av) + u16::from(bv) + 1) >> 1) as u8;
            s += u32::from(sv.abs_diff(avg));
        }
        if s >= limit {
            return s;
        }
    }
    s
}

/// The scalar [`sad_avg16`].
#[cold]
#[inline(never)]
pub fn sad_avg16_scalar(
    src: &[u8],
    src_stride: usize,
    a: &[u8],
    a_stride: usize,
    b: &[u8],
    b_stride: usize,
) -> u32 {
    let mut s = 0u32;
    for r in 0..16 {
        let sr = &src[r * src_stride..][..16];
        let ar = &a[r * a_stride..][..16];
        let br = &b[r * b_stride..][..16];
        for ((&sv, &av), &bv) in sr.iter().zip(ar).zip(br) {
            let avg = ((u16::from(av) + u16::from(bv) + 1) >> 1) as u8;
            s += u32::from(sv.abs_diff(avg));
        }
    }
    s
}
