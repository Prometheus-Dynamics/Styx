//! Format-aware frame cropping: zero-copy sub-plane views (`read_cropped`, `FrameEntry::cropped`),
//! alignment checks, and counted ROI copy (`crop_into`).

use styx_format::{FourCc, LayoutError, MediaFormat, Resolution};
use styx_frame::{
    BufferSize, COPY_INTO, CropError, CropRect, FrameEntry, FramePool, Layouts, PlaneLayout,
    packed_layouts,
};

fn entry_with_stride(
    id: u64,
    code: FourCc,
    width: u32,
    height: u32,
    stride_align: Option<usize>,
) -> FrameEntry {
    let layouts = packed_layouts(code, width, height, stride_align, None).unwrap();
    let format = MediaFormat::with_defaults(code, Resolution::new(width, height).unwrap());
    FrameEntry::new(id, id * 100, format, layouts)
}

#[test]
fn grey_odd_and_bottom_right_crops_read_zero_copy() {
    let entry = entry_with_stride(1, FourCc::GREY, 16, 16, None);
    let pool: FramePool<()> = FramePool::host(1, BufferSize::new(256, 0)).unwrap();
    let mut lease = pool.acquire(entry).unwrap();
    {
        let mut w = lease.write().unwrap();
        let p = w.plane(0).unwrap();
        for y in 0..16usize {
            for x in 0..16usize {
                p.data[y * p.stride + x] = ((y << 4) | x) as u8;
            }
        }
    }

    let before_copies = COPY_INTO.bytes();
    // Odd origin + odd size extending all the way to the bottom-right corner (9+7=16, 7+9=16).
    let rect = CropRect::new(9, 7, 7, 9);
    let read = lease.read_cropped(rect).unwrap().unwrap();
    let plane = read.plane(0).unwrap();
    assert_eq!(plane.stride, 16);
    for row in 0..9usize {
        let slice = plane.row_bytes(row, 7).unwrap();
        for (col, &px) in slice.iter().enumerate() {
            assert_eq!(px, (((row + 7) << 4) | (col + 9)) as u8);
        }
    }
    assert!(plane.row_bytes(9, 7).is_none(), "past cropped height");
    drop(read);

    #[cfg(not(styx_portable_atomic))]
    {
        let erased = lease.erase();
        let eread = erased.read_cropped(rect).unwrap().unwrap();
        assert_eq!(
            eread.plane(0).unwrap().row_bytes(0, 7).unwrap()[0],
            ((7 << 4) | 9) as u8
        );
    }

    assert_eq!(
        COPY_INTO.bytes(),
        before_copies,
        "read_cropped copies nothing"
    );

    // Sole owner can also crop in place via set_entry.
    let cropped_entry = lease.cropped_entry(rect).unwrap();
    assert_eq!(cropped_entry.format.resolution.width.get(), 7);
    assert_eq!(cropped_entry.format.resolution.height.get(), 9);
    lease.set_entry(cropped_entry).unwrap();
    let read = lease.read().unwrap();
    assert_eq!(
        read.plane(0).unwrap().row_bytes(8, 7).unwrap()[6],
        ((15 << 4) | 15) as u8
    );
}

#[test]
fn rgb3_crop_advances_by_three_bytes_per_pixel() {
    let entry = entry_with_stride(2, FourCc::RGB3, 10, 8, Some(32));
    let span = entry.layouts.span().unwrap();
    let pool: FramePool<()> = FramePool::host(1, BufferSize::new(span, 0)).unwrap();
    let mut lease = pool.acquire(entry).unwrap();
    {
        let mut w = lease.write().unwrap();
        let p = w.plane(0).unwrap();
        for y in 0..8usize {
            for x in 0..10usize {
                let off = y * p.stride + x * 3;
                p.data[off] = x as u8;
                p.data[off + 1] = y as u8;
                p.data[off + 2] = (x + y) as u8;
            }
        }
    }

    let rect = CropRect::new(3, 2, 5, 4);
    let read = lease.read_cropped(rect).unwrap().unwrap();
    let plane = read.plane(0).unwrap();
    assert_eq!(plane.stride, 32);
    for row in 0..4usize {
        let bytes = plane.row_bytes(row, 5 * 3).unwrap();
        for col in 0..5usize {
            let x = col + 3;
            let y = row + 2;
            assert_eq!(bytes[col * 3], x as u8);
            assert_eq!(bytes[col * 3 + 1], y as u8);
            assert_eq!(bytes[col * 3 + 2], (x + y) as u8);
        }
    }
}

#[test]
fn nv12_crop_offsets_y_and_uv_and_enforces_420_alignment() {
    let entry = entry_with_stride(3, FourCc::NV12, 16, 12, None);
    let span = entry.layouts.span().unwrap();
    let pool: FramePool<()> = FramePool::host(1, BufferSize::new(span, 0)).unwrap();
    let mut lease = pool.acquire(entry).unwrap();
    {
        let mut w = lease.write().unwrap();
        {
            let y_plane = w.plane(0).unwrap();
            for y in 0..12usize {
                for x in 0..16usize {
                    y_plane.data[y * y_plane.stride + x] = ((y << 4) | x) as u8;
                }
            }
        }
        {
            let uv_plane = w.plane(1).unwrap();
            for cy in 0..6usize {
                for cx in 0..8usize {
                    let off = cy * uv_plane.stride + cx * 2;
                    uv_plane.data[off] = (0x80 + cx) as u8;
                    uv_plane.data[off + 1] = (0xC0 + cy) as u8;
                }
            }
        }
    }

    assert!(matches!(
        lease.cropped_entry(CropRect::new(1, 0, 4, 4)),
        Err(CropError::Misaligned {
            x_align: 2,
            y_align: 2,
            width_align: 2,
            height_align: 2
        })
    ));
    assert!(matches!(
        lease.cropped_entry(CropRect::new(0, 0, 6, 5)),
        Err(CropError::Misaligned { .. })
    ));

    let rect = CropRect::new(4, 6, 8, 6);
    let read = lease.read_cropped(rect).unwrap().unwrap();
    let y_plane = read.plane(0).unwrap();
    for row in 0..6usize {
        let bytes = y_plane.row_bytes(row, 8).unwrap();
        for (col, &px) in bytes.iter().enumerate() {
            assert_eq!(px, (((row + 6) << 4) | (col + 4)) as u8);
        }
    }
    let uv_plane = read.plane(1).unwrap();
    for crow in 0..3usize {
        let bytes = uv_plane.row_bytes(crow, 8).unwrap();
        for ccol in 0..4usize {
            assert_eq!(bytes[ccol * 2], (0x80 + ccol + 2) as u8);
            assert_eq!(bytes[ccol * 2 + 1], (0xC0 + crow + 3) as u8);
        }
    }
}

#[test]
fn i420_crop_offsets_y_u_and_v_planes() {
    let entry = entry_with_stride(4, FourCc::I420, 16, 12, None);
    let span = entry.layouts.span().unwrap();
    let pool: FramePool<()> = FramePool::host(1, BufferSize::new(span, 0)).unwrap();
    let mut lease = pool.acquire(entry).unwrap();
    {
        let mut w = lease.write().unwrap();
        for cy in 0..6usize {
            for cx in 0..8usize {
                w.plane(1).unwrap().data[cy * 8 + cx] = (cy * 10 + cx) as u8;
                w.plane(2).unwrap().data[cy * 8 + cx] = (100 + cy * 10 + cx) as u8;
            }
        }
    }

    let rect = CropRect::new(6, 4, 6, 4);
    let read = lease.read_cropped(rect).unwrap().unwrap();
    let u = read.plane(1).unwrap();
    let v = read.plane(2).unwrap();
    for crow in 0..2usize {
        let u_row = u.row_bytes(crow, 3).unwrap();
        let v_row = v.row_bytes(crow, 3).unwrap();
        for ccol in 0..3usize {
            let cy = crow + 2;
            let cx = ccol + 3;
            assert_eq!(u_row[ccol], (cy * 10 + cx) as u8);
            assert_eq!(v_row[ccol], (100 + cy * 10 + cx) as u8);
        }
    }
}

#[test]
fn yuyv_bayer_and_csi2_raw10_alignment_rules() {
    // YUYV: x and width even, y and height unrestricted.
    let yuyv = entry_with_stride(5, FourCc::YUYV, 16, 8, None);
    assert!(yuyv.cropped(CropRect::new(2, 1, 6, 5)).is_ok());
    assert!(matches!(
        yuyv.cropped(CropRect::new(1, 0, 6, 4)),
        Err(CropError::Misaligned {
            x_align: 2,
            y_align: 1,
            width_align: 2,
            height_align: 1
        })
    ));

    // Bayer 8-bit: 2x2 mosaic alignment.
    let rggb = entry_with_stride(6, FourCc::RGGB, 16, 16, None);
    assert!(rggb.cropped(CropRect::new(2, 4, 8, 6)).is_ok());
    assert!(matches!(
        rggb.cropped(CropRect::new(2, 3, 8, 6)),
        Err(CropError::Misaligned {
            x_align: 2,
            y_align: 2,
            width_align: 2,
            height_align: 2
        })
    ));

    // CSI-2 10-bit packed Bayer (pBAA): 4 pixels = 5 bytes, plus 2-row CFA alignment.
    let pbaa = entry_with_stride(7, FourCc::new(*b"pBAA"), 32, 16, None);
    let cropped = pbaa.cropped(CropRect::new(8, 4, 12, 6)).unwrap();
    // 32px * 10 / 8 = 40-byte stride; x=8 -> 10 bytes; y=4 -> 160 bytes; offset = 170.
    // 12px * 10 / 8 = 15 bytes per row; 6 rows -> 5 * 40 + 15 = 215 bytes.
    assert_eq!(cropped.layouts[0].offset, 4 * 40 + 10);
    assert_eq!(cropped.layouts[0].stride, 40);
    assert_eq!(cropped.layouts[0].len, 5 * 40 + 15);

    assert!(matches!(
        pbaa.cropped(CropRect::new(2, 0, 8, 4)),
        Err(CropError::Misaligned {
            x_align: 4,
            y_align: 2,
            width_align: 4,
            height_align: 2
        })
    ));
    assert!(matches!(
        pbaa.cropped(CropRect::new(4, 0, 10, 4)),
        Err(CropError::Misaligned {
            x_align: 4,
            y_align: 2,
            width_align: 4,
            height_align: 2
        })
    ));
}

#[test]
fn crop_into_copies_roi_sequentially_and_counts_bytes() {
    let src_entry = entry_with_stride(10, FourCc::NV12, 16, 16, None);
    let dst_entry = entry_with_stride(0, FourCc::NV12, 8, 6, None);

    let src_pool: FramePool<()> =
        FramePool::host(1, BufferSize::new(src_entry.layouts.span().unwrap(), 0)).unwrap();
    let dst_pool: FramePool<()> =
        FramePool::host(1, BufferSize::new(dst_entry.layouts.span().unwrap(), 0)).unwrap();

    let mut src = src_pool.acquire(src_entry).unwrap();
    {
        let mut w = src.write().unwrap();
        {
            let y_plane = w.plane(0).unwrap();
            for y in 0..16usize {
                for x in 0..16usize {
                    y_plane.data[y * 16 + x] = ((y << 4) | x) as u8;
                }
            }
        }
        {
            let uv_plane = w.plane(1).unwrap();
            for cy in 0..8usize {
                for cx in 0..8usize {
                    uv_plane.data[cy * 16 + cx * 2] = (0x10 + cx) as u8;
                    uv_plane.data[cy * 16 + cx * 2 + 1] = (0x90 + cy) as u8;
                }
            }
        }
    }

    let mut dst = dst_pool.acquire(dst_entry).unwrap();
    let before = COPY_INTO.bytes();
    let copied = src.crop_into(CropRect::new(6, 4, 8, 6), &mut dst).unwrap();
    let expected_bytes = 8 * 6 + 8 * 3;
    assert_eq!(copied, expected_bytes);
    assert_eq!(COPY_INTO.bytes() - before, expected_bytes);

    assert_eq!(dst.id(), 10);
    assert_eq!(dst.format().resolution.width.get(), 8);
    assert_eq!(dst.format().resolution.height.get(), 6);
    assert_eq!(dst.layouts()[0].stride, 8);

    let out = dst.read().unwrap();
    let y_out = out.plane(0).unwrap();
    for row in 0..6usize {
        for col in 0..8usize {
            assert_eq!(
                y_out.row_bytes(row, 8).unwrap()[col],
                (((row + 4) << 4) | (col + 6)) as u8
            );
        }
    }
    let uv_out = out.plane(1).unwrap();
    for crow in 0..3usize {
        let bytes = uv_out.row_bytes(crow, 8).unwrap();
        for ccol in 0..4usize {
            assert_eq!(bytes[ccol * 2], (0x10 + ccol + 3) as u8);
            assert_eq!(bytes[ccol * 2 + 1], (0x90 + crow + 2) as u8);
        }
    }
}

#[test]
fn crop_refuses_empty_oob_compressed_and_short_layouts() {
    let entry = entry_with_stride(20, FourCc::GREY, 16, 16, None);
    assert_eq!(
        entry.cropped(CropRect::new(0, 0, 0, 4)),
        Err(CropError::Empty)
    );
    assert_eq!(
        entry.cropped(CropRect::new(0, 0, 4, 0)),
        Err(CropError::Empty)
    );
    assert!(matches!(
        entry.cropped(CropRect::new(10, 0, 8, 4)),
        Err(CropError::OutOfBounds {
            frame_width: 16,
            frame_height: 16,
            ..
        })
    ));
    assert!(matches!(
        entry.cropped(CropRect::new(u32::MAX, 0, 1, 1)),
        Err(CropError::OutOfBounds { .. })
    ));

    let mjpg = FrameEntry::new(
        21,
        0,
        MediaFormat::with_defaults(FourCc::MJPG, Resolution::new(16, 16).unwrap()),
        Layouts::new(&[PlaneLayout::new(0, 0, 128)]).unwrap(),
    );
    assert_eq!(
        mjpg.cropped(CropRect::new(0, 0, 8, 8)),
        Err(CropError::Layout(LayoutError::Compressed(FourCc::MJPG)))
    );

    let short = FrameEntry::new(
        22,
        0,
        MediaFormat::with_defaults(FourCc::GREY, Resolution::new(16, 16).unwrap()),
        Layouts::new(&[PlaneLayout::new(0, 16, 64)]).unwrap(),
    );
    assert_eq!(
        short.cropped(CropRect::new(0, 4, 8, 8)),
        Err(CropError::InvalidLayout)
    );
}
