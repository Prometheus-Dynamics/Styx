// The raw input and the front end (unpack, black level, gains, lens shading) of the integer
// arithmetic of `styx-softisp` (`simd::scalar`), bit for bit. Included after `common.glsl` by
// the shaders that read the raw frame.
//
// Specialization constants 0 and 1 let the driver fold away unused packing and lens-shading
// branches at pipeline compile time (keeping full shaders compact on V3D 7.1 QPUs).

layout(constant_id = 0) const uint SPEC_PACKING = 2u;
layout(constant_id = 1) const uint SPEC_LSC_ON = 1u;

// Lens shading: Q12 gains as u16 pairs, `[row parity][grid row][column]`, then per image row
// the grid row (low 16 bits) and the Q15 weight of the next (high 16 bits) from `lsc_ymap`.
layout(set = 0, binding = 2, std430) readonly buffer Lsc {
    uint lsc[];
};

layout(set = 1, binding = 0, std430) readonly buffer Raw {
    uint raw32[];
};

uint rb(uint i) {
    uint idx = P.in_offset + i;
    return (raw32[idx >> 2] >> ((idx & 3u) * 8u)) & 0xFFu;
}

// Read an aligned 4-pixel CSI-2 RAW10 group (2 aligned 32-bit loads instead of 5 byte loads).
void raw10_group(uint base, uint x4, out uint s0, out uint s1, out uint s2, out uint s3) {
    uint g = P.in_offset + base + (x4 >> 2) * 5u;
    uint wi = g >> 2;
    uint sh = (g & 3u) * 8u;
    uint w0 = raw32[wi];
    uint w1 = raw32[wi + 1u];
    uint packed4 = (sh == 0u) ? w0 : ((w0 >> sh) | (w1 << (32u - sh)));
    uint lo = (w1 >> sh) & 0xFFu;
    s0 = ((packed4 & 0xFFu) << 2) | (lo & 3u);
    s1 = (((packed4 >> 8) & 0xFFu) << 2) | ((lo >> 2) & 3u);
    s2 = (((packed4 >> 16) & 0xFFu) << 2) | ((lo >> 4) & 3u);
    s3 = ((packed4 >> 24) << 2) | ((lo >> 6) & 3u);
}

// Read an aligned even/odd 2-pixel CSI-2 RAW10 pair (2 aligned 32-bit loads instead of 3 byte loads).
void raw10_pair(uint base, uint x_even, out uint s0, out uint s1) {
    uint g = P.in_offset + base + (x_even >> 2) * 5u;
    uint wi = g >> 2;
    uint sh = (g & 3u) * 8u;
    uint w0 = raw32[wi];
    uint w1 = raw32[wi + 1u];
    uint packed4 = (sh == 0u) ? w0 : ((w0 >> sh) | (w1 << (32u - sh)));
    uint lane = x_even & 2u; // x_even is even: 0 or 2
    uint bshift = lane * 8u;
    uint lo = w1 >> (sh + 2u * lane);
    s0 = (((packed4 >> bshift) & 0xFFu) << 2) | (lo & 3u);
    s1 = (((packed4 >> (bshift + 8u)) & 0xFFu) << 2) | ((lo >> 2) & 3u);
}

uint raw_sample_at(uint base, uint x) {
    uint res;
    if (SPEC_PACKING == PACK_RAW10) {
        uint g = base + (x >> 2) * 5u;
        uint lane = x & 3u;
        res = (rb(g + lane) << 2) | ((rb(g + 4u) >> (2u * lane)) & 3u);
    } else if (SPEC_PACKING == PACK_RAW12) {
        uint g = base + (x >> 1) * 3u;
        uint lane = x & 1u;
        res = (rb(g + lane) << 4) | ((rb(g + 2u) >> (4u * lane)) & 15u);
    } else if (SPEC_PACKING == PACK_U16) {
        uint o = base + 2u * x;
        res = min(rb(o) | (rb(o + 1u) << 8), P.max_value);
    } else {
        res = rb(base + x);
    }
    return res;
}

uint lsc_entry(uint i) {
    return (lsc[i >> 1] >> (16u * (i & 1u))) & 0xFFFFu;
}

uint lsc_row_meta(uint y, out uint row_a, out uint row_b, out int f) {
    uint ym = lsc[P.lsc_ymap + y];
    uint i = ym & 0xFFFFu;
    f = int(ym >> 16);
    uint row0 = (y & 1u) * P.lsc_rows;
    uint half_w = P.width >> 1;
    row_a = (row0 + i) * half_w;
    row_b = (row0 + min(i + 1u, P.lsc_rows - 1u)) * half_w;
    return ym;
}

// Interpolate an even/odd gain pair sharing one `uint` word per row in `lsc[]`.
uvec2 lsc_pair(uint row_a, uint row_b, int f, uint x_even) {
    uint w_idx = x_even >> 1;
    uint wa = lsc[row_a + w_idx];
    uint wb = lsc[row_b + w_idx];
    int a0 = int(wa & 0xFFFFu), b0 = int(wb & 0xFFFFu);
    int a1 = int(wa >> 16), b1 = int(wb >> 16);
    uint g0 = uint(a0 + (((b0 - a0) * f) >> 15)) & 0xFFFFu;
    uint g1 = uint(a1 + (((b1 - a1) * f) >> 15)) & 0xFFFFu;
    return uvec2(g0, g1);
}

uint front_with_gain(uint v, uint bl, uint gain) {
    uint d = ((v > bl ? v - bl : 0u) << P.shift) & 0xFFFFu;
    return min((d * gain) >> 16, WORK_MAX);
}

uint front_row_sample(uint base, uint x, uint y_par, uint row_a, uint row_b, int f) {
    uint v = raw_sample_at(base, x);
    uint cell = y_par * 2u + (x & 1u);
    uint bl = P.black[cell];
    uint g;
    if (SPEC_LSC_ON == 0u) {
        g = P.flat_gain[cell];
    } else {
        uint word_idx = (x >> 1);
        uint sh = 16u * (x & 1u);
        uint a = (lsc[row_a + word_idx] >> sh) & 0xFFFFu;
        uint b = (lsc[row_b + word_idx] >> sh) & 0xFFFFu;
        g = uint(int(a) + (((int(b) - int(a)) * f) >> 15)) & 0xFFFFu;
    }
    return front_with_gain(v, bl, g);
}

// `simd::scalar::front_row` of the sample at column `x`, row `y` (inside the frame).
uint front(uint x, uint y) {
    uint row_a = 0u, row_b = 0u;
    int f = 0;
    if (SPEC_LSC_ON != 0u) {
        lsc_row_meta(y, row_a, row_b, f);
    }
    return front_row_sample(y * P.in_stride, x, y & 1u, row_a, row_b, f);
}
