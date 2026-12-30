//! Row kernels of the software ISP (`styx-soft`), in the pattern of the kernels above: the
//! scalar kernels ([`scalar`]) are the correctness oracle; x86 (SSE2, SSSE3, AVX2, chosen at run
//! time from the CPU's features), AArch64 and 32-bit Arm NEON and RISC-V vector leaves must
//! produce exactly the scalar result. A leaf handles a prefix of the row and the dispatcher
//! finishes it with the scalar kernel. Cargo features `x86`, `neon` and `rvv` compile the
//! backends in, and [`crate::SimdPolicy::Scalar`] runs the oracle everywhere.
//!
//! Every dispatcher returns the [`SimdBackend`] that did the vector part of the work.

use alloc::boxed::Box;
#[cfg(test)]
use std::vec::Vec;

#[cfg(feature = "ae-awb")]
pub mod ae_awb;
#[cfg(feature = "bayer8")]
pub mod bayer8;
pub mod f16;
pub mod half;
pub mod poly;
pub mod scalar;

#[cfg(feature = "jpeg-enc")]
pub use crate::jpeg_enc::{
    jpeg_restart_interval_mcus, jpeg_stitch_restart_bands, jpeg_write_headers_with_dri,
    r8_jpeg_encode_mcu_rows_band, r8_jpeg_encode_mcu_rows_band_decimated, r8_to_jpeg,
    r8_to_jpeg_decimated, rgb565_jpeg_encode_mcu_rows_band,
    rgb565_jpeg_encode_mcu_rows_band_decimated, rgb565_le_to_jpeg, rgb565_le_to_jpeg_decimated,
    uyvy_jpeg_encode_mcu_rows_band, uyvy_to_jpeg, uyvy_to_jpeg_decimated,
};
#[cfg(feature = "mcu-extra")]
pub use crate::mcu::{
    Affine2x3Q12, BRIEF256_PATCH_RADIUS, BTC4X4_DELTA_RECORD_BYTES, BatteryIconStyle, Blob,
    BlobConnectivity, BlobMoments, BlobOverlayStyle, Brief256, BriefMatch, BrightSpotQ4, Btc4x4,
    Btc4x4Block, Btc4x4DeltaRecord, COLORMAP_HEATMAP_RGB565, COLORMAP_TURBO_RGB565,
    COLORMAP_VIRIDIS_RGB565, ChromaChannel, Clahe4x4Luts, ColorGate, ColormapPreset,
    CompassHeadingStyle, DepthLegendStyle, ExposureHistogramStyle, FastCorner, FlatFieldGrid,
    FlowMotion, FlowTrack, FocusSharpness, GaugeBarOrientation, GaugeBarStyle, Homography3x3Q12,
    HorizonPitchRollStyle, I8NormMode, KeyValueTableStyle, Line2dFitQ12, MiniMapLandmark,
    MiniMapStyle, ModalToastStyle, MotionBandStats, ProgressRingStyle, R8Level, RadarArcStyle,
    Rgb888Order, RgbI8NormMode, Rigid2dEstimate, SignalBarsStyle, SparklineU16Style,
    StatusPillStyle, StripeSample, TabBarStyle, TagCardStyle, TargetReticleStyle, TemplateMatch,
    TouchButton, TouchButtonStyle, TouchSlider, TouchSliderStyle, TouchToggle, TouchToggleStyle,
    UndistortGrid, Yuv422Order, bilinear_upscale_2x_r8_band, bilinear_upscale_2x_r8_row,
    bilinear_upscale_2x_rgb565_be_band, bilinear_upscale_2x_rgb565_be_row,
    bilinear_upscale_2x_rgb565_le_band, bilinear_upscale_2x_rgb565_le_row,
    blend_rect_rgb565_be_band, blend_rect_rgb565_le_band, blit_rgb565_alpha_band,
    blit_rgb565_alpha_rect, blit_rgb565_alpha_row, blit_rgb565_colorkey_band,
    blit_rgb565_colorkey_rect, blit_rgb565_colorkey_row, box_downscale_rgb565_be_2x_band,
    box_downscale_rgb565_be_2x_row, box_downscale_rgb565_le_2x_band,
    box_downscale_rgb565_le_2x_row, brief256_hamming, brief256_match_knn2, brief256_match_ratio,
    build_rgb565_colormap_lut, census_stereo_disparity_band, contrast_stretch_r8_band,
    contrast_stretch_r8_row, decode_btc4x4_delta, decode_btc4x4_to_rgb565_be_band,
    decode_btc4x4_to_rgb565_le_band, decode_btc4x4_to_rgb565_scale2x_be_band,
    decode_btc4x4_to_rgb565_scale2x_le_band, decode_r8_btc4x4_band, dilate_3x3_r8_band,
    dilate_3x3_r8_row, disparity_to_obstacle_sectors, draw_3d_wireframe_cube_rgb565,
    draw_arrow_rgb565, draw_battery_icon_rgb565, draw_blobs_rgb565, draw_compass_heading_rgb565,
    draw_crosshair_target_rgb565, draw_depth_legend_rgb565, draw_exposure_histogram_rgb565,
    draw_fault_banner_rgb565, draw_gauge_bar_rgb565, draw_horizon_pitch_roll_rgb565,
    draw_key_value_table_rgb565, draw_line_rgb565_be, draw_line_rgb565_le, draw_mini_map_rgb565,
    draw_modal_toast_rgb565, draw_polyline_rgb565, draw_progress_ring_rgb565, draw_quad_rgb565_be,
    draw_quad_rgb565_le, draw_radar_arc_rgb565, draw_signal_bars_rgb565, draw_sparkline_rgb565_be,
    draw_sparkline_rgb565_le, draw_sparkline_u16_rgb565, draw_status_pill_rgb565,
    draw_tab_bar_rgb565, draw_tag_card_rgb565, draw_text_rgb565_be, draw_text_rgb565_le,
    draw_thick_line_rgb565_be, draw_thick_line_rgb565_le, draw_touch_button_rgb565,
    draw_touch_slider_rgb565, draw_touch_toggle_rgb565, draw_u32_badge_rgb565_be,
    draw_u32_badge_rgb565_le, draw_wireframe_box_rgb565_be, draw_wireframe_box_rgb565_le,
    encode_btc4x4_delta, encode_btc4x4_delta_in_place_ref, encode_r8_btc4x4_band,
    erode_3x3_r8_band, erode_3x3_r8_row, estimate_rigid_2d_ransac_q12,
    fill_flatfield_grid_radial_q8, fill_undistort_grid_radial_q12, fit_line_2d_ransac_q12,
    flow_estimate_motion_q4, focus_peaking_rgb565_band, focus_peaking_rgb565_row,
    focus_sharpness_r8_band, gaussian_3x3_r8_band, gaussian_3x3_r8_row, gaussian_5x5_r8_band,
    gaussian_5x5_r8_row, hit_test_tab_bar, integral_image_r8, integral_rect_mean_r8,
    integral_rect_r8, median_3x3_r8_band, median_3x3_r8_row, mono1_diff_pages_mask,
    nv12_to_rgb565_band, prefix_sum_r8_row, r8_adaptive_thresh_integral_band,
    r8_adaptive_threshold_band, r8_affine_warp_q12_band, r8_apply_lut_band,
    r8_auto_contrast_build_lut, r8_blob_moments_in_bbox, r8_box_downscale_2x_band,
    r8_box_downscale_2x_row, r8_box_downscale_4x_band, r8_box_downscale_4x_row,
    r8_brief256_extract, r8_canny_edges_band, r8_census_3x3_band, r8_chamfer_l1_dist,
    r8_clahe_4x4_apply_band, r8_clahe_4x4_build_luts, r8_colormap_to_rgb565_band,
    r8_dilate_3x3_band, r8_disparity_lrc_check_band, r8_disparity_median_3x3_valid_band,
    r8_downsample_to_rgb565_be_u32_band, r8_downsample_to_rgb565_le_u32_band, r8_erode_3x3_band,
    r8_fast9_corners_band, r8_find_blobs, r8_find_bright_spots_q4, r8_find_stripe_centers_q4,
    r8_flatfield_correct_band, r8_flip_h_band, r8_frame_diff_thresh_band, r8_gaussian_3x3_band,
    r8_integral_rect_u32, r8_integral_u32, r8_median_3x3_band, r8_normalize_to_i8_band,
    r8_perspective_warp_q12_band, r8_pyr_down_2x_band, r8_pyr_up_2x_band, r8_rectify_quad_q12,
    r8_resize_bilinear_band, r8_rotate90_cw_tiled, r8_sobel_mag_band, r8_template_match_sad,
    r8_to_mono1_dither, r8_to_mono1_dither_page_band, r8_to_rgb565_be_colormap_band,
    r8_to_rgb565_be_colormap_row, r8_to_rgb565_le_colormap_band, r8_to_rgb565_le_colormap_row,
    r8_track_corners_pyramidal_sad_band, r8_track_corners_sad_band, r8_undistort_grid_band,
    r8_unsharp_mask_3x3_band, rgb565_be_to_r8_band, rgb565_be_to_r8_row, rgb565_be_to_rgb888_band,
    rgb565_be_to_rgb888_row, rgb565_chroma_mask_be_band, rgb565_chroma_mask_le_band,
    rgb565_color_mask_band, rgb565_le_to_r8_band, rgb565_le_to_r8_row, rgb565_le_to_rgb888_band,
    rgb565_le_to_rgb888_row, rgb565_perspective_warp_q12_band, rgb565_resize_nearest_band,
    rgb565_resize_to_rgb_i8_band, rgb565_rotate90_ccw_tiled, rgb565_rotate90_cw_tiled,
    rgb565_scale2x_aligned_band, rgb565_swap_endian_band, rgb565_swap_endian_in_place,
    rgb565_swap_endian_in_place_band, rgb565_swap_endian_row, rgb565_undistort_grid_be_band,
    rgb565_undistort_grid_le_band, rgb888_to_r8_band, rgb888_to_r8_row, rgb888_to_rgb565_band,
    rgb888_to_rgb565_be_dither_band, rgb888_to_rgb565_be_dither_row,
    rgb888_to_rgb565_le_dither_band, rgb888_to_rgb565_le_dither_row, rgb888_to_ycbcr_bt601,
    rgba8888_alpha_over_rgb565_be_band, rgba8888_alpha_over_rgb565_be_row,
    rgba8888_alpha_over_rgb565_le_band, rgba8888_alpha_over_rgb565_le_row,
    rgba8888_to_rgb565_be_dither_band, rgba8888_to_rgb565_be_dither_row,
    rgba8888_to_rgb565_le_dither_band, rgba8888_to_rgb565_le_dither_row, sobel_mag_r8_band,
    sobel_mag_r8_row, uyvy_to_rgb565_be_and_r8_band, uyvy_to_rgb565_be_and_r8_row,
    uyvy_to_rgb565_le_and_r8_band, uyvy_to_rgb565_le_and_r8_row, yuyv_to_r8_band,
    yuyv_to_rgb565_band, yuyv_to_rgb565_be_and_r8_band, yuyv_to_rgb565_be_and_r8_row,
    yuyv_to_rgb565_le_and_r8_band, yuyv_to_rgb565_le_and_r8_row,
};
#[cfg(feature = "ae-awb")]
pub use ae_awb::{
    AeAwbStats, AeConfig, AeDecision, AePolicy, AePriority, AeState, AutoExposureConfig,
    AutoExposureController, AutoExposureOutput, BayerStats, BitplaneBbox, BitplaneBoundarySummary,
    BitplaneMoments, BitplaneOp, BitplaneRunStats, BitplaneTileGrid8x6, BoundaryMode,
    CameraAeBarSpec, CoarseRemapGridQ4, DownsampleRule, ExecutiveSummarySpec, ExecutiveVerdict,
    FONT_5X7_ASCII, FleetTileSpec, FocusSharpnessStats, FrameHealthStats, FrameHealthVerdict,
    GammaCurve, GammaLut, Histogram256, LumaStats, MorphKernel, MotionDiff, MotionSadStats,
    PoseTelemetrySpec, RgbLumaStats, RoiScaleMode, StageBudgetMetrics, YuvRange,
    apply_luma_lut_r8_band, apply_luma_lut_r8_in_place_band, apply_luma_lut_r8_in_place_row,
    apply_luma_lut_r8_row, bayer8_ae_awb_stats_band, bayer8_stats_band, bitplane_bbox_band,
    bitplane_boundary_3x3_band, bitplane_centroid_band, bitplane_close_3x3_band,
    bitplane_combine_band, bitplane_dilate_3x3_band, bitplane_downsample_2x_u32_band,
    bitplane_erode_3x3_band, bitplane_morph_3x3_band, bitplane_open_3x3_band,
    bitplane_overlay_rgb565_be_band, bitplane_overlay_rgb565_le_band, bitplane_popcount_band,
    bitplane_run_stats_band, bitplane_tile_grid_8x6_band, bitplane_to_r8_mask_band,
    bitplane_xor_diff_stats_band, box_blur_3x3_r8_band, box_blur_3x3_r8_row,
    btc4_to_r8_and_rgb565_be_u32_band, btc4_to_r8_and_rgb565_le_u32_band, btc4_to_r8_band,
    btc4_to_r8_u32_band, btc4_to_rgb565_be_band, btc4_to_rgb565_be_u32_band,
    btc4_to_rgb565_le_band, btc4_to_rgb565_le_u32_band, build_contrast_stretch_lut_r8,
    build_gain_lut_q8, build_gamma_lut_u8, build_percentile_stretch_lut,
    build_radial_undistort_grid_q4, build_srgb_lut_u8, compute_ae_decision,
    compute_ae_exposure_step, compute_gray_world_gains_q8, histogram_r8_band, hit_test_tab_bar_u32,
    i420_to_nv12_uv_pack_band, luma_stats_r8_band, motion_diff_r8_band, r8_abs_diff_u32_band,
    r8_adaptive_thresh_5x5_band, r8_adaptive_thresh_5x5_to_bitplane_band,
    r8_apply_lut_in_place_band, r8_apply_lut_u32_band, r8_blend_ema_u32_band, r8_box_blur_3x3_band,
    r8_box_blur_3x3_u32_band, r8_build_equalize_lut_from_hist,
    r8_build_percentile_stretch_lut_from_hist, r8_downsample_2x2_band, r8_flip_h_in_place_band,
    r8_flip_h_u32_band, r8_focus_sharpness_band, r8_frame_health_band, r8_gaussian_3x3_u32_band,
    r8_gray_dilate_3x3_band, r8_gray_erode_3x3_band, r8_hist256_band, r8_histogram_256,
    r8_histogram_u32_band, r8_laplacian_3x3_abs_band, r8_mask_to_bitplane_band,
    r8_median_3x3_u32_band, r8_otsu_threshold, r8_otsu_threshold_from_hist,
    r8_otsu_threshold_image, r8_rotate_90_ccw_u32_band, r8_rotate_90_cw_u32_band,
    r8_rotate_180_u32_band, r8_sad_motion_band, r8_sharpen_3x3_band, r8_sobel_grad_mag_band,
    r8_sobel_to_bitplane_band, r8_threshold_to_bitplane_band, r8_unsharp_mask_3x3_u32_band,
    r8_upsample_2x2_nearest_band, remap_r8_bilinear_band, remap_uyvy_luma_to_r8_band,
    rgb565_be_to_btc4_decimated_band, rgb565_blend_rect_u32, rgb565_blit_colorkey_u32,
    rgb565_blit_rect_u32, rgb565_draw_ar_cube_shaded_u32, rgb565_draw_ascii_5x7_u32,
    rgb565_draw_axes_triad_u32, rgb565_draw_calib_grid_8x6_u32, rgb565_draw_camera_ae_bar_u32,
    rgb565_draw_circle_u32, rgb565_draw_crosshair_u32, rgb565_draw_executive_summary_card_u32,
    rgb565_draw_fault_banner_u32, rgb565_draw_fleet_tile_row_u32, rgb565_draw_glyph_1bpp_u32,
    rgb565_draw_hud_pill_u32, rgb565_draw_latency_badge_u32, rgb565_draw_line_u32,
    rgb565_draw_metric_row_u32, rgb565_draw_pose_telemetry_card_u32, rgb565_draw_progress_bar_u32,
    rgb565_draw_quad_u32, rgb565_draw_rect_outline_u32, rgb565_draw_rounded_rect_outline_u32,
    rgb565_draw_segmented_bar_u32, rgb565_draw_signed_metric_row_u32, rgb565_draw_sparkline_u32,
    rgb565_draw_stage_budget_card_u32, rgb565_draw_tab_bar_u32, rgb565_draw_tag_card_u32,
    rgb565_draw_wireframe_cube_u32, rgb565_fill_circle_u32, rgb565_fill_convex_quad_u32,
    rgb565_fill_rect_u32, rgb565_fill_rounded_rect_u32, rgb565_fill_triangle_u32,
    rgb565_flip_h_in_place_band, rgb565_flip_h_u32_band, rgb565_le_frame_health_band,
    rgb565_le_to_btc4_5_2_band, rgb565_le_to_btc4_5x_band, rgb565_le_to_btc4_decimated_band,
    rgb565_le_to_r8_2x_band, rgb565_le_to_r8_4x_band, rgb565_le_to_r8_pyramid_2x_4x_band,
    rgb565_le_to_r8_roi_band, rgb565_le_to_rgb565_be_2x_band, rgb565_le_to_rgb565_be_4x_band,
    rgb565_le_to_rgb565_le_2x_band, rgb565_le_to_rgb565_le_4x_band,
    rgb565_overlay_focus_peaking_be_band, rgb565_overlay_focus_peaking_le_band,
    rgb565_rotate_90_ccw_u32_band, rgb565_rotate_90_cw_u32_band, rgb565_rotate_180_u32_band,
    rgb565_tint_convex_quad_u32, rgb565_tint_rect_u32, rgb565_tint_rounded_rect_u32,
    rgb565_tint_triangle_u32, sharpen_3x3_r8_band, sharpen_3x3_r8_row, uyvy_ae_stats_band,
    uyvy_color_range_to_bitplane_band, uyvy_focus_sharpness_band, uyvy_frame_health_band,
    uyvy_half_to_rgb565_be_band, uyvy_half_to_rgb565_le_band, uyvy_luma_histogram_band,
    uyvy_luma_lut_to_r8_quarter_band, uyvy_quarter_color_range_to_bitplane_band,
    uyvy_rgb_means_band, uyvy_sad_motion_band, uyvy_to_btc4_5x_band, uyvy_to_btc4_decimated_band,
    uyvy_to_btc4_lut_decimated_band, uyvy_to_i420_quarter_band, uyvy_to_nv12_quarter_band,
    uyvy_to_r8_2x_band, uyvy_to_r8_4x_band, uyvy_to_r8_box8_band, uyvy_to_r8_decimated_band,
    uyvy_to_r8_eighth_band, uyvy_to_r8_lut_decimated_band, uyvy_to_r8_pyramid_4x_8x_band,
    uyvy_to_r8_pyramid_band, uyvy_to_r8_quarter_band, uyvy_to_r8_roi_band,
    uyvy_to_rgb565_be_2x_band, uyvy_to_rgb565_be_4x_band, uyvy_to_rgb565_be_quarter_band,
    uyvy_to_rgb565_le_2x_band, uyvy_to_rgb565_le_4x_band, uyvy_to_rgb565_le_decimated_band,
    uyvy_to_rgb565_le_quarter_band, uyvy_to_rgb565_le_roi_scale_band, yuyv_to_btc4_5x_band,
};
#[cfg(feature = "bayer8")]
pub use bayer8::{
    Bayer3aStats, Rgb565WbLut, VignetteModelQ8, bayer8_3a_stats_band, bayer8_crop_r8_band,
    bayer8_crop_rgb565_be_wb_band, bayer8_crop_rgb565_le_wb_band,
    bayer8_full_luma_and_half_rgb565_be_band, bayer8_full_luma_and_half_rgb565_be_row,
    bayer8_full_luma_and_half_rgb565_be_wb_band, bayer8_full_luma_and_half_rgb565_be_wb_row,
    bayer8_full_luma_and_half_rgb565_le_band, bayer8_full_luma_and_half_rgb565_le_row,
    bayer8_full_luma_and_half_rgb565_le_wb_band, bayer8_full_luma_and_half_rgb565_le_wb_row,
    bayer8_full_luma_and_rgb565_be_wb_band, bayer8_full_luma_and_rgb565_be_wb_row,
    bayer8_full_luma_and_rgb565_le_wb_aligned_band, bayer8_full_luma_and_rgb565_le_wb_band,
    bayer8_full_luma_and_rgb565_le_wb_row, bayer8_full_luma_band, bayer8_full_luma_row,
    bayer8_full_rgb565_be_band, bayer8_full_rgb565_be_row, bayer8_full_rgb565_be_wb_band,
    bayer8_full_rgb565_be_wb_row, bayer8_full_rgb565_le_band, bayer8_full_rgb565_le_row,
    bayer8_full_rgb565_le_wb_aligned_band, bayer8_full_rgb565_le_wb_band,
    bayer8_full_rgb565_le_wb_row, bayer8_half_color_mask_wb_band,
    bayer8_half_luma_and_rgb565_be_wb_band, bayer8_half_luma_and_rgb565_le_wb_band,
    bayer8_half_rgb565_be_wb_band, bayer8_half_rgb565_le_wb_band, bayer8_hot_pixel_fix_band,
    bayer8_quad_luma_and_rgb565_be_band, bayer8_quad_luma_and_rgb565_be_row,
    bayer8_quad_luma_and_rgb565_be_wb_band, bayer8_quad_luma_and_rgb565_be_wb_row,
    bayer8_quad_luma_and_rgb565_le_band, bayer8_quad_luma_and_rgb565_le_row,
    bayer8_quad_luma_and_rgb565_le_wb_band, bayer8_quad_luma_and_rgb565_le_wb_row,
    bayer8_quad_luma_band, bayer8_quad_luma_row, bayer8_quad_rgb565_be_band,
    bayer8_quad_rgb565_be_row, bayer8_quad_rgb565_be_wb_band, bayer8_quad_rgb565_be_wb_row,
    bayer8_quad_rgb565_le_band, bayer8_quad_rgb565_le_row, bayer8_quad_rgb565_le_wb_band,
    bayer8_quad_rgb565_le_wb_row, bayer8_quad2x2_rgb565_and_half_luma_be_wb_aligned_band,
    bayer8_quad2x2_rgb565_and_half_luma_le_wb_aligned_band,
    bayer8_quad2x2_rgb565_be_wb_aligned_band, bayer8_quad2x2_rgb565_le_wb_aligned_band,
    bayer8_quarter_luma_and_rgb565_be_wb_aligned_band,
    bayer8_quarter_luma_and_rgb565_le_wb_aligned_band, bayer8_quarter_rgb565_be_wb_band,
    bayer8_quarter_rgb565_le_wb_band, bayer8_resize_to_rgb_i8_wb_band, bayer8_to_btc4x4_half_band,
    bayer8_to_btc4x4_quarter_band, bayer8_to_r8_half_band, bayer8_to_r8_half_row,
    bayer8_to_r8_quarter_band, bayer8_to_r8_quarter_row, bayer8_vignette_gain_band,
    box2_downscale_band, fill_bayer8_bars_band, fill_bayer8_bars_row, raw10_full_luma_band,
    raw10_full_luma_row, raw10_quad_luma_band, raw10_quad_luma_u8_row, raw10_quad_rgb565_be_band,
    raw10_quad_rgb565_be_row, raw10_quad_rgb565_be_wb_band, raw10_quad_rgb565_be_wb_row,
    raw10_quad_rgb565_le_band, raw10_quad_rgb565_le_row, raw10_quad_rgb565_le_wb_band,
    raw10_quad_rgb565_le_wb_row, unpack_raw10_u8_row,
};

pub use crate::{SimdBackend, X86FeatureSet, strongest_backend};

use styx_format::CfaOrder;
#[cfg(not(feature = "std"))]
use styx_math::Float as _;

#[cfg(all(feature = "neon", target_arch = "aarch64"))]
mod neon;
#[cfg(all(
    feature = "neon",
    feature = "std",
    target_arch = "arm",
    target_os = "linux"
))]
mod neon32;
#[cfg(all(feature = "rvv", target_arch = "riscv64", target_os = "linux"))]
mod rvv;
#[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
mod x86;

#[cfg(test)]
mod post_tests;
#[cfg(test)]
mod tests;

/// The colours of one mosaic row: which columns are green, and whether the other colour on the
/// row (`X`; the rows above and below carry `Y`) is red.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowKind {
    pub green_even: bool,
    pub x_is_red: bool,
}

impl RowKind {
    /// The kind of row `y` of a mosaic with `pattern`.
    pub fn of(pattern: CfaOrder, y: usize) -> Self {
        let odd_row = y & 1 == 1;
        let (green_even, x_is_red) = match pattern {
            CfaOrder::Rggb => (odd_row, !odd_row),
            CfaOrder::Bggr => (odd_row, odd_row),
            CfaOrder::Grbg => (!odd_row, !odd_row),
            CfaOrder::Gbrg => (!odd_row, odd_row),
        };
        Self {
            green_even,
            x_is_red,
        }
    }

    /// Whether column `x` is green.
    #[inline(always)]
    pub fn is_green(self, x: usize) -> bool {
        (x & 1 == 0) == self.green_even
    }
}

/// RGB to YCbCr coefficients: luma in Q8 (non-negative, summing to at most 256) plus an
/// offset, chroma in Q7 (each sign's coefficients summing to at most 128 in magnitude).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct YuvCoeffs {
    pub y: [u16; 3],
    pub y_offset: u16,
    pub u: [i16; 3],
    pub v: [i16; 3],
}

impl YuvCoeffs {
    /// BT.601 full range (JFIF / sYCC).
    pub const BT601_FULL: Self = Self {
        y: [77, 150, 29],
        y_offset: 0,
        u: [-22, -42, 64],
        v: [64, -54, -10],
    };
    /// BT.709 limited range (16..235 luma, 16..240 chroma).
    pub const BT709_LIMITED: Self = Self {
        y: [47, 157, 16],
        y_offset: 16,
        u: [-13, -43, 56],
        v: [56, -51, -5],
    };
}

/// The first compiled-in backend leaf's result: `Some((backend, pixels done))` when it handled
/// a prefix of the row, `None` when no leaf applies.
macro_rules! leaf {
    ($name:ident($($arg:expr),* $(,)?)) => {{
        #[allow(unused_mut, unused_assignments)]
        let mut outcome: Option<(SimdBackend, usize)> = None;
        if crate::vector_enabled() {
        #[cfg(all(feature = "neon", target_arch = "aarch64"))]
        {
            outcome = neon::$name($($arg),*);
        }
        #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
        {
            outcome = x86::$name(X86FeatureSet::detect(), $($arg),*);
        }
        #[cfg(all(feature = "neon", feature = "std", target_arch = "arm", target_os = "linux"))]
        {
            outcome = neon32::$name($($arg),*);
        }
        #[cfg(all(feature = "rvv", target_arch = "riscv64", target_os = "linux"))]
        {
            outcome = rvv::$name($($arg),*);
        }
        }
        outcome
    }};
}

use leaf;

pub mod post;

/// Finish the pixels after the leaf's prefix with the scalar kernel.
fn finish(
    outcome: Option<(SimdBackend, usize)>,
    width: usize,
    scalar_tail: impl FnOnce(usize, usize),
) -> SimdBackend {
    let (backend, done) = outcome.unwrap_or((SimdBackend::Scalar, 0));
    if done < width {
        scalar_tail(done, width - done);
    }
    backend
}

/// Bytes of a CSI-2 packed RAW10 row of `width` pixels.
pub const fn raw10_bytes(width: usize) -> usize {
    width.div_ceil(4) * 5
}

/// Bytes of a CSI-2 packed RAW12 row of `width` pixels.
pub const fn raw12_bytes(width: usize) -> usize {
    width.div_ceil(2) * 3
}

/// See [`scalar::unpack_raw10_row`]. `src` holds at least [`raw10_bytes`]`(width)` bytes.
pub fn unpack_raw10_row(src: &[u8], dst: &mut [u16], width: usize) -> SimdBackend {
    let (src, dst) = (&src[..raw10_bytes(width)], &mut dst[..width]);
    let outcome = leaf!(unpack_raw10_row(src, dst, width));
    finish(outcome, width, |d, n| {
        debug_assert_eq!(d % 4, 0);
        scalar::unpack_raw10_row(&src[d / 4 * 5..], &mut dst[d..], n)
    })
}

/// Whether [`front_raw10_row`] has a vector leaf on the current CPU.
pub fn has_fused_raw10() -> bool {
    if !crate::vector_enabled() {
        return false;
    }
    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
    {
        return true;
    }
    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
    {
        let f = X86FeatureSet::detect();
        return f.ssse3 || f.avx2;
    }
    #[allow(unreachable_code)]
    false
}

/// Fused CSI-2 RAW10 unpack + [`front_row`] (`shift = 6`) into `dst[..width]`.
pub fn front_raw10_row(
    src: &[u8],
    dst: &mut [u16],
    black: [u16; 2],
    gains: &[u16],
    width: usize,
) -> SimdBackend {
    let (src, dst, gains) = (&src[..raw10_bytes(width)], &mut dst[..width], &gains[..width]);
    let outcome = leaf!(front_raw10_row(src, dst, black, gains, width));
    finish(outcome, width, |d, n| {
        debug_assert_eq!(d % 4, 0);
        scalar::front_raw10_row(&src[d / 4 * 5..], &mut dst[d..], black, &gains[d..], n)
    })
}

/// Whether [`front_u8_row`] has a vector leaf on the current CPU.
pub fn has_fused_u8() -> bool {
    if !crate::vector_enabled() {
        return false;
    }
    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
    {
        return true;
    }
    #[allow(unreachable_code)]
    false
}

/// Fused 8-bit unpack + [`front_row`] (`shift = 8`) into `dst[..width]`.
pub fn front_u8_row(
    src: &[u8],
    dst: &mut [u16],
    black: [u16; 2],
    gains: &[u16],
    width: usize,
) -> SimdBackend {
    let (src, dst, gains) = (&src[..width], &mut dst[..width], &gains[..width]);
    #[allow(unused_mut, unused_assignments)]
    let mut outcome: Option<(SimdBackend, usize)> = None;
    if crate::vector_enabled() {
        #[cfg(all(feature = "neon", target_arch = "aarch64"))]
        {
            outcome = neon::front_u8_row(src, dst, black, gains, width);
        }
    }
    finish(outcome, width, |d, n| {
        debug_assert!(d.is_multiple_of(2));
        scalar::front_u8_row(&src[d..], &mut dst[d..], black, &gains[d..], n)
    })
}

/// See [`scalar::unpack_raw10_hi_le_row`]. `src` holds at least [`raw10_bytes`]`(width)` bytes
/// and `dst` holds at least `width * 2` bytes.
pub fn unpack_raw10_hi_le_row(src: &[u8], dst: &mut [u8], width: usize) -> SimdBackend {
    let (src, dst) = (&src[..raw10_bytes(width)], &mut dst[..width * 2]);
    let outcome = leaf!(unpack_raw10_hi_le_row(src, dst, width));
    finish(outcome, width, |d, n| {
        debug_assert_eq!(d % 4, 0);
        scalar::unpack_raw10_hi_le_row(&src[d / 4 * 5..], &mut dst[d * 2..], n)
    })
}

/// See [`scalar::widen_u8_hi_row`]. `src` holds at least `width` bytes and `dst` at least
/// `width * 2` bytes.
pub fn widen_u8_hi_row(src: &[u8], dst: &mut [u8], width: usize) -> SimdBackend {
    let (src, dst) = (&src[..width], &mut dst[..width * 2]);
    let outcome = leaf!(widen_u8_hi_row(src, dst, width));
    finish(outcome, width, |d, n| {
        scalar::widen_u8_hi_row(&src[d..], &mut dst[d * 2..], n)
    })
}

/// See [`scalar::shl_u16_le_row`]. `src` holds at least `width` samples and `dst` at least
/// `width * 2` bytes.
pub fn shl_u16_le_row(src: &[u16], dst: &mut [u8], shift: u32, width: usize) -> SimdBackend {
    let (src, dst) = (&src[..width], &mut dst[..width * 2]);
    let outcome = leaf!(shl_u16_le_row(src, dst, shift, width));
    finish(outcome, width, |d, n| {
        scalar::shl_u16_le_row(&src[d..], &mut dst[d * 2..], shift, n)
    })
}

/// See [`scalar::unpack_raw12_row`]. `src` holds at least [`raw12_bytes`]`(width)` bytes.
pub fn unpack_raw12_row(src: &[u8], dst: &mut [u16], width: usize) -> SimdBackend {
    let (src, dst) = (&src[..raw12_bytes(width)], &mut dst[..width]);
    let outcome = leaf!(unpack_raw12_row(src, dst, width));
    finish(outcome, width, |d, n| {
        debug_assert_eq!(d % 2, 0);
        scalar::unpack_raw12_row(&src[d / 2 * 3..], &mut dst[d..], n)
    })
}

/// See [`scalar::front_row`].
pub fn front_row(
    row: &mut [u16],
    black: [u16; 2],
    gains: &[u16],
    shift: u32,
    width: usize,
) -> SimdBackend {
    let (row, gains) = (&mut row[..width], &gains[..width]);
    let outcome = leaf!(front_row(row, black, gains, shift, width));
    finish(outcome, width, |d, n| {
        // Leaves stop on even columns, so the black-level parity is unchanged.
        debug_assert_eq!(d % 2, 0);
        scalar::front_row(&mut row[d..], black, &gains[d..], shift, n)
    })
}

/// See [`scalar::demosaic_bilinear_row`].
pub fn demosaic_bilinear_row(
    rows: [&[u16]; 3],
    out: [&mut [u16]; 3],
    width: usize,
    kind: RowKind,
) -> SimdBackend {
    let rows = rows.map(|r| &r[..width + 2]);
    let [r, g, b] = out;
    let (r, g, b) = (&mut r[..width], &mut g[..width], &mut b[..width]);
    let outcome = leaf!(demosaic_bilinear_row(
        rows,
        [&mut *r, &mut *g, &mut *b],
        width,
        kind
    ));
    finish(outcome, width, |d, n| {
        debug_assert_eq!(d % 2, 0);
        scalar::demosaic_bilinear_row(
            rows.map(|row| &row[d..]),
            [&mut r[d..], &mut g[d..], &mut b[d..]],
            n,
            kind,
        )
    })
}

/// See [`scalar::demosaic_mhc_row`].
pub fn demosaic_mhc_row(
    rows: [&[u16]; 5],
    out: [&mut [u16]; 3],
    width: usize,
    kind: RowKind,
) -> SimdBackend {
    let rows = rows.map(|r| &r[..width + 4]);
    let [r, g, b] = out;
    let (r, g, b) = (&mut r[..width], &mut g[..width], &mut b[..width]);
    let outcome = leaf!(demosaic_mhc_row(
        rows,
        [&mut *r, &mut *g, &mut *b],
        width,
        kind
    ));
    finish(outcome, width, |d, n| {
        debug_assert_eq!(d % 2, 0);
        scalar::demosaic_mhc_row(
            rows.map(|row| &row[d..]),
            [&mut r[d..], &mut g[d..], &mut b[d..]],
            n,
            kind,
        )
    })
}

/// See [`scalar::demosaic_edge_row`].
pub fn demosaic_edge_row(
    rows: [&[u16]; 5],
    out: [&mut [u16]; 3],
    width: usize,
    kind: RowKind,
) -> SimdBackend {
    let rows = rows.map(|r| &r[..width + 4]);
    let [r, g, b] = out;
    let (r, g, b) = (&mut r[..width], &mut g[..width], &mut b[..width]);
    let outcome = leaf!(demosaic_edge_row(
        rows,
        [&mut *r, &mut *g, &mut *b],
        width,
        kind
    ));
    finish(outcome, width, |d, n| {
        debug_assert_eq!(d % 2, 0);
        scalar::demosaic_edge_row(
            rows.map(|row| &row[d..]),
            [&mut r[d..], &mut g[d..], &mut b[d..]],
            n,
            kind,
        )
    })
}

/// See [`scalar::bayer_luma_row`].
pub fn bayer_luma_row(rows: [&[u16]; 3], dst: &mut [u16], width: usize) -> SimdBackend {
    let rows = rows.map(|r| &r[..width + 2]);
    let dst = &mut dst[..width];
    let outcome = leaf!(bayer_luma_row(rows, dst, width));
    finish(outcome, width, |d, n| {
        scalar::bayer_luma_row(rows.map(|row| &row[d..]), &mut dst[d..], n)
    })
}

/// See [`scalar::bayer_luma_u8_row`]: the luma of 8-bit source rows, scaled as 12-bit samples.
/// The mirrored edge columns are done one by one; the interior is the leaves' (prefix), then
/// the scalar kernel finishes it.
pub fn bayer_luma_u8_row(
    rows: [&[u8]; 3],
    x0: usize,
    dst: &mut [u16],
    n: usize,
    width: usize,
) -> SimdBackend {
    let dst = &mut dst[..n];
    // Output i is interior when its neighbours are in the frame.
    let lo = usize::from(x0 == 0).min(n);
    let hi = if x0 + n == width {
        n.saturating_sub(1).max(lo)
    } else {
        n
    };
    for (i, d) in dst[..lo].iter_mut().enumerate() {
        *d = scalar::bayer_luma_u8_one(rows, x0 + i, width);
    }
    for (i, d) in dst[hi..].iter_mut().enumerate() {
        *d = scalar::bayer_luma_u8_one(rows, x0 + hi + i, width);
    }
    let base = x0 + lo;
    let part = &mut dst[lo..hi];
    let (backend, done) = bayer_luma_u8_leaves(rows, base, part);
    if done < part.len() {
        scalar::bayer_luma_u8_interior(rows, base + done, &mut part[done..]);
    }
    backend
}

/// The leaves of [`bayer_luma_u8_row`] over `dst`'s interior columns from `base`: the backend
/// and the outputs done.
#[allow(unused_variables)]
fn bayer_luma_u8_leaves(rows: [&[u8]; 3], base: usize, dst: &mut [u16]) -> (SimdBackend, usize) {
    #[allow(unused_mut, unused_assignments)]
    let mut outcome: Option<(SimdBackend, usize)> = None;
    if crate::vector_enabled() {
        #[cfg(all(feature = "neon", target_arch = "aarch64"))]
        {
            outcome = neon::bayer_luma_u8_row(rows, base, dst);
        }
        #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
        if outcome.is_none() {
            outcome = x86::bayer_luma_u8_row(X86FeatureSet::detect(), rows, base, dst);
        }
    }
    outcome.unwrap_or((SimdBackend::Scalar, 0))
}

/// See [`scalar::bayer_tone_u8_row`]: the tone table applied to the byte sums in one pass.
pub fn bayer_tone_u8_row(
    rows: [&[u8]; 3],
    x0: usize,
    dst: &mut [u8],
    n: usize,
    width: usize,
    table: &[u8; 4096],
) {
    scalar::bayer_tone_u8_row(rows, x0, dst, n, width, table);
}

/// See [`scalar::quad_tone_u8_row`]; `width` is the output (half) width.
pub fn quad_tone_u8_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
    table: &[u8; 4096],
) {
    scalar::quad_tone_u8_row(top, bottom, dst, width, table);
}

/// See [`scalar::quad_luma_u8_row`]; `width` is the output (half) width.
pub fn quad_luma_u8_row(top: &[u8], bottom: &[u8], dst: &mut [u16], width: usize) -> SimdBackend {
    let (top, bottom, dst) = (&top[..2 * width], &bottom[..2 * width], &mut dst[..width]);
    #[allow(unused_mut, unused_assignments)]
    let mut outcome: Option<(SimdBackend, usize)> = None;
    if crate::vector_enabled() {
        #[cfg(all(feature = "neon", target_arch = "aarch64"))]
        {
            outcome = neon::quad_luma_u8_row(top, bottom, dst, width);
        }
        #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
        if outcome.is_none() {
            outcome = x86::quad_luma_u8_row(X86FeatureSet::detect(), top, bottom, dst, width);
        }
    }
    let (backend, done) = outcome.unwrap_or((SimdBackend::Scalar, 0));
    if done < width {
        scalar::quad_luma_u8_row(
            &top[2 * done..],
            &bottom[2 * done..],
            &mut dst[done..],
            width - done,
        );
    }
    backend
}

/// See [`scalar::quad_rgb_row`]; `width` is the output (half) width.
pub fn quad_rgb_row(
    top: &[u16],
    bottom: &[u16],
    out: [&mut [u16]; 3],
    width: usize,
    pattern: CfaOrder,
) -> SimdBackend {
    let (top, bottom) = (&top[..2 * width], &bottom[..2 * width]);
    let [r, g, b] = out;
    let (r, g, b) = (&mut r[..width], &mut g[..width], &mut b[..width]);
    let outcome = leaf!(quad_rgb_row(
        top,
        bottom,
        [&mut *r, &mut *g, &mut *b],
        width,
        pattern
    ));
    finish(outcome, width, |d, n| {
        scalar::quad_rgb_row(
            &top[2 * d..],
            &bottom[2 * d..],
            [&mut r[d..], &mut g[d..], &mut b[d..]],
            n,
            pattern,
        )
    })
}

/// See [`scalar::quad_luma_row`]; `width` is the output (half) width.
pub fn quad_luma_row(top: &[u16], bottom: &[u16], dst: &mut [u16], width: usize) -> SimdBackend {
    let (top, bottom, dst) = (&top[..2 * width], &bottom[..2 * width], &mut dst[..width]);
    let outcome = leaf!(quad_luma_row(top, bottom, dst, width));
    finish(outcome, width, |d, n| {
        scalar::quad_luma_row(&top[2 * d..], &bottom[2 * d..], &mut dst[d..], n)
    })
}

/// See [`scalar::ccm_row`].
pub fn ccm_row(planes: [&mut [u16]; 3], m: &[i16; 9], width: usize) -> SimdBackend {
    let [r, g, b] = planes;
    let (r, g, b) = (&mut r[..width], &mut g[..width], &mut b[..width]);
    let outcome = leaf!(ccm_row([&mut *r, &mut *g, &mut *b], m, width));
    finish(outcome, width, |d, n| {
        scalar::ccm_row([&mut r[d..], &mut g[d..], &mut b[d..]], m, n)
    })
}

/// See [`scalar::narrow_row`].
pub fn narrow_row(src: &[u16], dst: &mut [u8], width: usize) -> SimdBackend {
    let (src, dst) = (&src[..width], &mut dst[..width]);
    let outcome = leaf!(narrow_row(src, dst, width));
    finish(outcome, width, |d, n| {
        scalar::narrow_row(&src[d..], &mut dst[d..], n)
    })
}

/// A tone curve from 12-bit working values to 8 bits: 257 nodes 16 input codes apart,
/// interpolated linearly, `out(x) = (n[x >> 4] (16 - f) + n[(x >> 4) + 1] f + 8) >> 4` with
/// `f = x & 15` (inputs above 4095 clamp), read from the expanded 4096-entry table.
///
/// NEON clamps eight samples in a vector, moves them to two general registers and looks the
/// eight bytes up from the 4 KiB table with shifts and masks, storing them as one word (1.5x
/// the scalar loop on the Cortex-A76). Interpolating the nodes with `tbl` (eight 4-register
/// lookups per 16 pixels) measured slower than scalar loads. AVX2 looks both nodes up with
/// `vpshufb` cascades and interpolates them, bit for bit the table (2x the scalar loop on Zen 3;
/// gathers measured 2x slower than scalar loads).
#[derive(Clone, PartialEq, Eq)]
pub struct ToneLut {
    nodes: [u8; 257],
    full: Box<[u8; 4096]>,
    /// `n[i]` and `n[i + 1]` for `i` in `0..256` as `vpshufb` cascades.
    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
    cascades: Box<[x86::tone::Cascade; 2]>,
}

impl core::fmt::Debug for ToneLut {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ToneLut")
            .field("nodes", &&self.nodes[..])
            .finish()
    }
}

impl ToneLut {
    pub fn from_nodes(nodes: [u8; 257]) -> Self {
        let mut lut = Self {
            nodes,
            full: Box::new([0u8; 4096]),
            #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
            cascades: Box::new([x86::tone::cascade(|_| 0), x86::tone::cascade(|_| 0)]),
        };
        lut.set_nodes(nodes);
        lut
    }

    /// Nodes sampled from `curve` (0..1 to 0..1) at inputs `16 k / 4095`.
    pub fn from_curve(curve: impl Fn(f32) -> f32) -> Self {
        Self::from_nodes(Self::curve_nodes(curve))
    }

    /// [`Self::from_nodes`] written into this table (no allocation).
    pub fn set_nodes(&mut self, nodes: [u8; 257]) {
        self.nodes = nodes;
        for (x, v) in self.full.iter_mut().enumerate() {
            let (i, f) = (x >> 4, (x & 15) as u32);
            *v = ((nodes[i] as u32 * (16 - f) + nodes[i + 1] as u32 * f + 8) >> 4) as u8;
        }
        #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
        {
            *self.cascades = [
                x86::tone::cascade(|i| nodes[i]),
                x86::tone::cascade(|i| nodes[i + 1]),
            ];
        }
    }

    /// [`Self::from_curve`] written into this table (no allocation).
    pub fn set_curve(&mut self, curve: impl Fn(f32) -> f32) {
        self.set_nodes(Self::curve_nodes(curve));
    }

    fn curve_nodes(curve: impl Fn(f32) -> f32) -> [u8; 257] {
        core::array::from_fn(|k| {
            let x = (k as f32 * 16.0 / scalar::WORK_MAX as f32).min(1.0);
            (curve(x) * 255.0).round().clamp(0.0, 255.0) as u8
        })
    }

    pub fn nodes(&self) -> &[u8; 257] {
        &self.nodes
    }

    pub fn full(&self) -> &[u8; 4096] {
        &self.full
    }
}

/// See [`scalar::lut_row`] and [`ToneLut`].
pub fn lut_row(src: &[u16], dst: &mut [u8], lut: &ToneLut, width: usize) -> SimdBackend {
    let (src, dst) = (&src[..width], &mut dst[..width]);
    let outcome = leaf!(lut_row(src, dst, lut, width));
    finish(outcome, width, |d, n| {
        scalar::lut_row(&src[d..], &mut dst[d..], lut.full(), n)
    })
}

/// See [`poly::PolyTone`] (AVX2 on x86, NEON on AArch64).
pub fn poly_row(src: &[u16], dst: &mut [u8], poly: &poly::PolyTone, width: usize) -> SimdBackend {
    let (src, dst) = (&src[..width], &mut dst[..width]);
    let outcome = leaf!(poly_row(src, dst, poly, width));
    finish(outcome, width, |d, n| {
        poly::poly_row(&src[d..], &mut dst[d..], poly, n)
    })
}

/// See [`scalar::interleave_rgb_row`].
pub fn interleave_rgb_row(planes: [&[u8]; 3], dst: &mut [u8], width: usize) -> SimdBackend {
    let planes = planes.map(|p| &p[..width]);
    let dst = &mut dst[..width * 3];
    let outcome = leaf!(interleave_rgb_row(planes, dst, width));
    finish(outcome, width, |d, n| {
        scalar::interleave_rgb_row(planes.map(|p| &p[d..]), &mut dst[d * 3..], n)
    })
}

/// See [`scalar::rgb_to_y_row`].
pub fn rgb_to_y_row(
    planes: [&[u8]; 3],
    dst: &mut [u8],
    width: usize,
    c: &YuvCoeffs,
) -> SimdBackend {
    let planes = planes.map(|p| &p[..width]);
    let dst = &mut dst[..width];
    let outcome = leaf!(rgb_to_y_row(planes, dst, width, c));
    finish(outcome, width, |d, n| {
        scalar::rgb_to_y_row(planes.map(|p| &p[d..]), &mut dst[d..], n, c)
    })
}

/// See [`scalar::rgb_to_uv_row`]; `width` is the chroma (half) width.
pub fn rgb_to_uv_row(
    top: [&[u8]; 3],
    bottom: [&[u8]; 3],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    c: &YuvCoeffs,
    interleaved: bool,
) -> SimdBackend {
    let (top, bottom) = (
        top.map(|p| &p[..2 * width]),
        bottom.map(|p| &p[..2 * width]),
    );
    let (u, v) = if interleaved {
        (&mut u[..2 * width], &mut v[..0])
    } else {
        (&mut u[..width], &mut v[..width])
    };
    let outcome = leaf!(rgb_to_uv_row(
        top,
        bottom,
        &mut *u,
        &mut *v,
        width,
        c,
        interleaved
    ));
    finish(outcome, width, |d, n| {
        let (uo, vo) = if interleaved { (2 * d, 0) } else { (d, d) };
        scalar::rgb_to_uv_row(
            top.map(|p| &p[2 * d..]),
            bottom.map(|p| &p[2 * d..]),
            &mut u[uo..],
            &mut v[vo..],
            n,
            c,
            interleaved,
        )
    })
}

/// See [`scalar::rgb8_pair_to_yuv420_rows`]; `width` is even.
#[allow(clippy::too_many_arguments)]
pub fn rgb8_pair_to_yuv420_rows(
    top: [&[u8]; 3],
    bottom: [&[u8]; 3],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    c: &YuvCoeffs,
    interleaved: bool,
) -> SimdBackend {
    debug_assert!(width.is_multiple_of(2));
    let (top, bottom) = (top.map(|p| &p[..width]), bottom.map(|p| &p[..width]));
    let (y0, y1) = (&mut y0[..width], &mut y1[..width]);
    let (u, v) = if interleaved {
        (&mut u[..width], &mut v[..0])
    } else {
        (&mut u[..width / 2], &mut v[..width / 2])
    };
    let outcome = leaf!(rgb8_pair_to_yuv420_rows(
        top,
        bottom,
        y0,
        y1,
        &mut *u,
        &mut *v,
        width,
        c,
        interleaved,
    ));
    finish(outcome, width, |d, n| {
        debug_assert!(d.is_multiple_of(2));
        let (uo, vo) = if interleaved { (d, 0) } else { (d / 2, d / 2) };
        scalar::rgb8_pair_to_yuv420_rows(
            top.map(|p| &p[d..]),
            bottom.map(|p| &p[d..]),
            &mut y0[d..],
            &mut y1[d..],
            &mut u[uo..],
            &mut v[vo..],
            n,
            c,
            interleaved,
        )
    })
}

/// Whether [`quad_rgb_narrow_yuv_rows`] has a vector leaf on the current CPU.
pub fn has_fused_quad_yuv() -> bool {
    if !crate::vector_enabled() {
        return false;
    }
    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
    {
        return true;
    }
    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
    {
        return X86FeatureSet::detect().avx2;
    }
    #[allow(unreachable_code)]
    false
}

/// Fused half-scale 4:2:0 output for two quad rows (`width` even output pixels per row):
/// [`quad_rgb_row`] + [`narrow_row`] + [`rgb_to_y_row`] + [`rgb_to_uv_row`].
#[allow(clippy::too_many_arguments)]
pub fn quad_rgb_narrow_yuv_rows(
    top0: &[u16],
    bot0: &[u16],
    top1: &[u16],
    bot1: &[u16],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    pattern: CfaOrder,
    c: &YuvCoeffs,
    interleaved: bool,
) -> SimdBackend {
    debug_assert!(width.is_multiple_of(2));
    let (top0, bot0, top1, bot1) = (
        &top0[..2 * width],
        &bot0[..2 * width],
        &top1[..2 * width],
        &bot1[..2 * width],
    );
    let (y0, y1) = (&mut y0[..width], &mut y1[..width]);
    let (u, v) = if interleaved {
        (&mut u[..width], &mut v[..0])
    } else {
        (&mut u[..width / 2], &mut v[..width / 2])
    };
    let outcome = leaf!(quad_rgb_narrow_yuv_rows(
        top0,
        bot0,
        top1,
        bot1,
        y0,
        y1,
        &mut *u,
        &mut *v,
        width,
        pattern,
        c,
        interleaved,
    ));
    finish(outcome, width, |d, n| {
        debug_assert!(d.is_multiple_of(2));
        let (uo, vo) = if interleaved { (d, 0) } else { (d / 2, d / 2) };
        scalar::quad_rgb_narrow_yuv_rows(
            &top0[2 * d..],
            &bot0[2 * d..],
            &top1[2 * d..],
            &bot1[2 * d..],
            &mut y0[d..],
            &mut y1[d..],
            &mut u[uo..],
            &mut v[vo..],
            n,
            pattern,
            c,
            interleaved,
        )
    })
}

/// Whether [`bilinear_lut_yuv420_rows`] has a vector leaf on the current CPU.
pub fn has_fused_bilinear_lut_yuv() -> bool {
    if !crate::vector_enabled() {
        return false;
    }
    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
    {
        return X86FeatureSet::detect().avx2;
    }
    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
    {
        return true;
    }
    #[allow(unreachable_code)]
    false
}

/// Fused full-scale bilinear demosaic + 4096-entry tone LUT + 4:2:0 YUV output for a pair of
/// rows (no CCM).
#[allow(clippy::too_many_arguments)]
pub fn bilinear_lut_yuv420_rows(
    rows: [&[u16]; 4],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    kind0: RowKind,
    lut: &[u8; 4096],
    c: &YuvCoeffs,
    interleaved: bool,
) -> SimdBackend {
    debug_assert!(width.is_multiple_of(2));
    let rows = rows.map(|r| &r[..width + 2]);
    let (y0, y1) = (&mut y0[..width], &mut y1[..width]);
    let (u, v) = if interleaved {
        (&mut u[..width], &mut v[..0])
    } else {
        (&mut u[..width / 2], &mut v[..width / 2])
    };
    #[allow(unused_mut, unused_assignments)]
    let mut outcome: Option<(SimdBackend, usize)> = None;
    if crate::vector_enabled() {
        #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
        {
            outcome = x86::bilinear_lut_yuv420_rows(
                X86FeatureSet::detect(),
                rows,
                y0,
                y1,
                &mut *u,
                &mut *v,
                width,
                kind0,
                lut,
                c,
                interleaved,
            );
        }
        #[cfg(all(feature = "neon", target_arch = "aarch64"))]
        {
            outcome = neon::bilinear_lut_yuv420_rows(
                rows,
                y0,
                y1,
                &mut *u,
                &mut *v,
                width,
                kind0,
                lut,
                c,
                interleaved,
            );
        }
    }
    finish(outcome, width, |d, n| {
        debug_assert!(d.is_multiple_of(2));
        let (uo, vo) = if interleaved { (d, 0) } else { (d / 2, d / 2) };
        let k0 = if d.is_multiple_of(2) {
            kind0
        } else {
            RowKind {
                green_even: !kind0.green_even,
                x_is_red: kind0.x_is_red,
            }
        };
        scalar::bilinear_lut_yuv420_rows(
            rows.map(|r| &r[d..]),
            &mut y0[d..],
            &mut y1[d..],
            &mut u[uo..],
            &mut v[vo..],
            n,
            k0,
            lut,
            c,
            interleaved,
        )
    })
}

/// Whether [`quad_rgb_lut_yuv_rows`] has a vector leaf on the current CPU.
pub fn has_fused_quad_lut_yuv() -> bool {
    if !crate::vector_enabled() {
        return false;
    }
    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
    {
        return X86FeatureSet::detect().avx2;
    }
    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
    {
        return true;
    }
    #[allow(unreachable_code)]
    false
}

/// Fused half-scale 4:2:0 output for two quad rows with a 4096-entry tone LUT (no CCM).
#[allow(clippy::too_many_arguments)]
pub fn quad_rgb_lut_yuv_rows(
    top0: &[u16],
    bot0: &[u16],
    top1: &[u16],
    bot1: &[u16],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    pattern: CfaOrder,
    lut: &[u8; 4096],
    c: &YuvCoeffs,
    interleaved: bool,
) -> SimdBackend {
    debug_assert!(width.is_multiple_of(2));
    let (top0, bot0, top1, bot1) = (
        &top0[..2 * width],
        &bot0[..2 * width],
        &top1[..2 * width],
        &bot1[..2 * width],
    );
    let (y0, y1) = (&mut y0[..width], &mut y1[..width]);
    let (u, v) = if interleaved {
        (&mut u[..width], &mut v[..0])
    } else {
        (&mut u[..width / 2], &mut v[..width / 2])
    };
    #[allow(unused_mut, unused_assignments)]
    let mut outcome: Option<(SimdBackend, usize)> = None;
    if crate::vector_enabled() {
        #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
        {
            outcome = x86::quad_rgb_lut_yuv_rows(
                X86FeatureSet::detect(),
                top0,
                bot0,
                top1,
                bot1,
                y0,
                y1,
                &mut *u,
                &mut *v,
                width,
                pattern,
                lut,
                c,
                interleaved,
            );
        }
        #[cfg(all(feature = "neon", target_arch = "aarch64"))]
        {
            outcome = neon::quad_rgb_lut_yuv_rows(
                top0,
                bot0,
                top1,
                bot1,
                y0,
                y1,
                &mut *u,
                &mut *v,
                width,
                pattern,
                lut,
                c,
                interleaved,
            );
        }
    }
    finish(outcome, width, |d, n| {
        debug_assert!(d.is_multiple_of(2));
        let (uo, vo) = if interleaved { (d, 0) } else { (d / 2, d / 2) };
        scalar::quad_rgb_lut_yuv_rows(
            &top0[2 * d..],
            &bot0[2 * d..],
            &top1[2 * d..],
            &bot1[2 * d..],
            &mut y0[d..],
            &mut y1[d..],
            &mut u[uo..],
            &mut v[vo..],
            n,
            pattern,
            lut,
            c,
            interleaved,
        )
    })
}

/// Fused [`zone_sums`] + [`luma_bins_row`]; inputs are 12-bit (`bins <= 4096`).
pub fn zone_sums_and_bins(
    rgb: [&[u16]; 3],
    dst_bins: &mut [u16],
    bins: u16,
    width: usize,
    sat: u16,
) -> ([u32; 5], SimdBackend) {
    assert!(bins <= 4096, "at most 4096 bins");
    let rgb = [&rgb[0][..width], &rgb[1][..width], &rgb[2][..width]];
    let dst_bins = &mut dst_bins[..width];
    #[allow(unused_mut, unused_assignments)]
    let mut outcome: Option<(SimdBackend, usize, [u32; 5])> = None;
    if crate::vector_enabled() {
        #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
        {
            outcome = x86::zone_sums_and_bins(
                crate::X86FeatureSet::detect(),
                rgb,
                dst_bins,
                bins,
                width,
                sat,
            );
        }
        #[cfg(all(feature = "neon", target_arch = "aarch64"))]
        {
            outcome = neon::zone_sums_and_bins(rgb, dst_bins, bins, width, sat);
        }
    }
    let (backend, done, mut sums) = outcome.unwrap_or((SimdBackend::Scalar, 0, [0; 5]));
    if done < width {
        let tail = scalar::zone_sums_and_bins(
            [&rgb[0][done..], &rgb[1][done..], &rgb[2][done..]],
            &mut dst_bins[done..],
            bins,
            width - done,
            sat,
        );
        sums[0] += tail[0];
        sums[1] += tail[1];
        sums[2] += tail[2];
        sums[3] += tail[3];
        sums[4] += tail[4];
    }
    (sums, backend)
}

/// Fused [`mono_zone_sums`] + [`mono_luma_bins_row`]; inputs are 12-bit (`bins <= 4096`).
pub fn mono_zone_sums_and_bins(
    luma: &[u16],
    dst_bins: &mut [u16],
    bins: u16,
    width: usize,
    sat: u16,
) -> ([u32; 3], SimdBackend) {
    assert!(bins <= 4096, "at most 4096 bins");
    let (luma, dst_bins) = (&luma[..width], &mut dst_bins[..width]);
    #[allow(unused_mut, unused_assignments)]
    let mut outcome: Option<(SimdBackend, usize, [u32; 3])> = None;
    if crate::vector_enabled() {
        #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
        {
            outcome = x86::mono_zone_sums_and_bins(
                crate::X86FeatureSet::detect(),
                luma,
                dst_bins,
                bins,
                width,
                sat,
            );
        }
        #[cfg(all(feature = "neon", target_arch = "aarch64"))]
        {
            outcome = neon::mono_zone_sums_and_bins(luma, dst_bins, bins, width, sat);
        }
    }
    let (backend, done, mut sums) = outcome.unwrap_or((SimdBackend::Scalar, 0, [0; 3]));
    if done < width {
        let tail = scalar::mono_zone_sums_and_bins(
            &luma[done..],
            &mut dst_bins[done..],
            bins,
            width - done,
            sat,
        );
        sums[0] += tail[0];
        sums[1] += tail[1];
        sums[2] += tail[2];
    }
    (sums, backend)
}

/// See [`scalar::luma_bins_row`]; inputs are 12-bit.
pub fn luma_bins_row(rgb: [&[u16]; 3], dst: &mut [u16], bins: u16, width: usize) -> SimdBackend {
    assert!(bins <= 4096, "at most 4096 bins");
    let rgb = rgb.map(|p| &p[..width]);
    let dst = &mut dst[..width];
    let outcome = leaf!(luma_bins_row(rgb, dst, bins, width));
    finish(outcome, width, |d, n| {
        scalar::luma_bins_row(rgb.map(|p| &p[d..]), &mut dst[d..], bins, n)
    })
}

/// See [`scalar::zone_sums`]; inputs are 12-bit.
pub fn zone_sums(rgb: [&[u16]; 3], width: usize, sat: u16) -> ([u32; 5], SimdBackend) {
    let rgb = rgb.map(|p| &p[..width]);
    #[allow(unused_mut, unused_assignments)]
    let mut outcome: Option<(SimdBackend, usize, [u32; 5])> = None;
    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
    {
        outcome = neon::zone_sums(rgb, width, sat);
    }
    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
    {
        outcome = x86::zone_sums(X86FeatureSet::detect(), rgb, width, sat);
    }
    #[cfg(all(
        feature = "neon",
        feature = "std",
        target_arch = "arm",
        target_os = "linux"
    ))]
    {
        outcome = neon32::zone_sums(rgb, width, sat);
    }
    #[cfg(all(feature = "rvv", target_arch = "riscv64", target_os = "linux"))]
    {
        outcome = rvv::zone_sums(rgb, width, sat);
    }
    let (backend, done, mut sums) = outcome.unwrap_or((SimdBackend::Scalar, 0, [0; 5]));
    let tail = scalar::zone_sums(rgb.map(|p| &p[done..]), width - done, sat);
    for (s, t) in sums.iter_mut().zip(tail) {
        *s += t;
    }
    (sums, backend)
}

/// See [`scalar::mono_luma_bins_row`]; inputs are 12-bit.
pub fn mono_luma_bins_row(
    luma: &[u16],
    dst: &mut [u16],
    bins: u16,
    width: usize,
) -> SimdBackend {
    assert!(bins <= 4096, "at most 4096 bins");
    let (luma, dst) = (&luma[..width], &mut dst[..width]);
    let outcome = leaf!(mono_luma_bins_row(luma, dst, bins, width));
    finish(outcome, width, |d, n| {
        scalar::mono_luma_bins_row(&luma[d..], &mut dst[d..], bins, n)
    })
}

/// See [`scalar::mono_zone_sums`]; inputs are 12-bit.
pub fn mono_zone_sums(luma: &[u16], width: usize, sat: u16) -> ([u32; 3], SimdBackend) {
    let luma = &luma[..width];
    #[allow(unused_mut, unused_assignments)]
    let mut outcome: Option<(SimdBackend, usize, [u32; 3])> = None;
    if crate::vector_enabled() {
        #[cfg(all(feature = "neon", target_arch = "aarch64"))]
        {
            outcome = neon::mono_zone_sums(luma, width, sat);
        }
        #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
        {
            outcome = x86::mono_zone_sums(X86FeatureSet::detect(), luma, width, sat);
        }
    }
    let (backend, done, mut sums) = outcome.unwrap_or((SimdBackend::Scalar, 0, [0; 3]));
    let tail = scalar::mono_zone_sums(&luma[done..], width - done, sat);
    for (s, t) in sums.iter_mut().zip(tail) {
        *s += t;
    }
    (sums, backend)
}

/// See [`scalar::lsc_lerp_row`]; `f_q15 <= 32768`.
pub fn lsc_lerp_row(
    a: &[u16],
    b: &[u16],
    dst: &mut [u16],
    f_q15: u16,
    width: usize,
) -> SimdBackend {
    assert!(f_q15 <= 32768, "Q15 weight must be <= 32768");
    let (a, b, dst) = (&a[..width], &b[..width], &mut dst[..width]);
    if f_q15 == 0 {
        dst.copy_from_slice(a);
        return SimdBackend::Scalar;
    }
    if f_q15 == 32768 {
        dst.copy_from_slice(b);
        return SimdBackend::Scalar;
    }
    let outcome = leaf!(lsc_lerp_row(a, b, dst, f_q15, width));
    finish(outcome, width, |d, n| {
        scalar::lsc_lerp_row(&a[d..], &b[d..], &mut dst[d..], f_q15, n)
    })
}
