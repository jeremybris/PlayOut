// Port of src/main/scrapers/image-sniff.test.ts.
use playout_shared::types::ArtKind;

use super::image_sniff::{
    accepts_kind, sniff_buffer, sniff_for_kind, sniff_image, ArtQuality, ImageFormat, ImageInfo,
};
use super::test_helpers::{ico_bytes, jpeg_bytes, png_bytes, webp_bytes};

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-sniff-")
        .tempdir()
        .expect("temp dir")
}

// --- sniffBuffer ---------------------------------------------------------------------------------------------------

#[test]
fn sniff_buffer_reads_jpeg_sof_dimensions_behind_an_app0_segment() {
    assert_eq!(
        sniff_buffer(&jpeg_bytes(300, 450)),
        Some(ImageInfo {
            format: ImageFormat::Jpg,
            width: 300,
            height: 450,
            alpha: false
        })
    );
}

#[test]
fn sniff_buffer_reads_png_ihdr_and_the_alpha_colour_types() {
    let with_alpha = sniff_buffer(&png_bytes(640, 360, Some(true))).expect("png");
    assert_eq!(with_alpha.format, ImageFormat::Png);
    assert_eq!(with_alpha.width, 640);
    assert_eq!(with_alpha.height, 360);
    assert!(with_alpha.alpha);
    let opaque = sniff_buffer(&png_bytes(640, 360, Some(false))).expect("png");
    assert_eq!(opaque.format, ImageFormat::Png);
    assert!(!opaque.alpha);
}

#[test]
fn sniff_buffer_reads_webp_vp8x_dimensions_and_the_alpha_flag() {
    assert_eq!(
        sniff_buffer(&webp_bytes(342, 482, Some(true))),
        Some(ImageInfo {
            format: ImageFormat::Webp,
            width: 342,
            height: 482,
            alpha: true
        })
    );
}

#[test]
fn sniff_buffer_reads_ico_and_gif_headers() {
    let ico = sniff_buffer(&ico_bytes(32)).expect("ico");
    assert_eq!(ico.format, ImageFormat::Ico);
    assert_eq!((ico.width, ico.height), (32, 32));
    let big = sniff_buffer(&ico_bytes(256)).expect("ico");
    assert_eq!((big.width, big.height), (256, 256));
    // 'GIF89a\x40\x01\xf0\x00' as latin1 bytes.
    let mut gif = b"GIF89a".to_vec();
    gif.extend_from_slice(&[0x40, 0x01, 0xf0, 0x00]);
    let gif = sniff_buffer(&gif).expect("gif");
    assert_eq!(gif.format, ImageFormat::Gif);
    assert_eq!((gif.width, gif.height), (320, 240));
}

#[test]
fn sniff_buffer_returns_null_for_unknown_or_truncated_data() {
    assert_eq!(
        sniff_buffer(br#"<svg xmlns="http://www.w3.org/2000/svg"/>"#),
        None
    );
    assert_eq!(sniff_buffer(&[0xff, 0xd8, 0xff]), None);
    assert_eq!(sniff_buffer(&[]), None);
}

// --- acceptsKind ---------------------------------------------------------------------------------------------------

fn info_of(width: u32, height: u32, format: ImageFormat, alpha: bool) -> ImageInfo {
    ImageInfo {
        format,
        width,
        height,
        alpha,
    }
}

/// `info(width, height)`: a JPEG without alpha.
fn info(width: u32, height: u32) -> ImageInfo {
    info_of(width, height, ImageFormat::Jpg, false)
}

#[test]
fn accepts_kind_classifies_covers_by_ratio_with_300x450_as_small_and_headers_rejected() {
    assert_eq!(
        accepts_kind(ArtKind::Cover, &info(600, 900)),
        Some(ArtQuality::Good)
    );
    assert_eq!(
        accepts_kind(ArtKind::Cover, &info(300, 450)),
        Some(ArtQuality::Small)
    );
    assert_eq!(
        accepts_kind(ArtKind::Cover, &info_of(342, 482, ImageFormat::Webp, false)),
        Some(ArtQuality::Small)
    );
    assert_eq!(
        accepts_kind(ArtKind::Cover, &info(1200, 1600)),
        Some(ArtQuality::Good)
    );
    assert_eq!(accepts_kind(ArtKind::Cover, &info(460, 215)), None);
    assert_eq!(accepts_kind(ArtKind::Cover, &info(171, 241)), None);
}

#[test]
fn accepts_kind_accepts_heroes_at_2_4_to_1_and_wider_16_to_9_only_as_a_fallback() {
    assert_eq!(
        accepts_kind(ArtKind::Hero, &info(1920, 620)),
        Some(ArtQuality::Good)
    );
    assert_eq!(
        accepts_kind(ArtKind::Hero, &info_of(1600, 650, ImageFormat::Webp, false)),
        Some(ArtQuality::Good)
    );
    assert_eq!(
        accepts_kind(ArtKind::Hero, &info(1920, 1080)),
        Some(ArtQuality::Fallback)
    );
    assert_eq!(
        accepts_kind(ArtKind::Hero, &info(1280, 720)),
        Some(ArtQuality::Fallback)
    );
    assert_eq!(accepts_kind(ArtKind::Hero, &info(192, 62)), None);
    assert_eq!(accepts_kind(ArtKind::Hero, &info(1024, 768)), None);
}

#[test]
fn accepts_kind_accepts_logos_that_are_pngs_with_alpha_at_any_shape_from_128_px_opaque_ones_only_wide_never_the_7f_jpg(
) {
    let logo = |w: u32, h: u32, format: ImageFormat, alpha: bool| {
        accepts_kind(ArtKind::Logo, &info_of(w, h, format, alpha))
    };
    assert_eq!(
        logo(640, 360, ImageFormat::Png, true),
        Some(ArtQuality::Good)
    );
    assert_eq!(
        logo(640, 200, ImageFormat::Png, false),
        Some(ArtQuality::Good)
    );
    // Real Steam logo.png files narrower than the 640x360 norm (appids 15320, 219740, 238960, 242920, ...).
    for (w, h) in [
        (360, 360),
        (392, 360),
        (354, 140),
        (391, 132),
        (259, 360),
        (167, 360),
    ] {
        assert_eq!(
            logo(w, h, ImageFormat::Png, true),
            Some(ArtQuality::Good),
            "{w}x{h}"
        );
    }
    assert_eq!(
        logo(300, 100, ImageFormat::Webp, true),
        Some(ArtQuality::Good)
    );
    // Icon-sized transparent PNGs and opaque narrow / tall files are not logos; nor is the square 7f jpg.
    assert_eq!(logo(64, 64, ImageFormat::Png, true), None);
    assert_eq!(logo(300, 100, ImageFormat::Png, false), None);
    assert_eq!(logo(400, 600, ImageFormat::Png, false), None);
    assert_eq!(accepts_kind(ArtKind::Logo, &info(1000, 1000)), None);
    assert_eq!(logo(640, 360, ImageFormat::Jpg, false), None);
}

#[test]
fn accepts_kind_accepts_square_icons_up_to_256_px() {
    assert_eq!(
        accepts_kind(ArtKind::Icon, &info(32, 32)),
        Some(ArtQuality::Good)
    );
    assert_eq!(
        accepts_kind(ArtKind::Icon, &info_of(112, 112, ImageFormat::Webp, false)),
        Some(ArtQuality::Good)
    );
    assert_eq!(accepts_kind(ArtKind::Icon, &info(329, 329)), None);
    assert_eq!(accepts_kind(ArtKind::Icon, &info(32, 48)), None);
}

#[test]
fn accepts_kind_accepts_landscape_screenshots() {
    assert_eq!(
        accepts_kind(ArtKind::Screenshot, &info(1920, 1080)),
        Some(ArtQuality::Good)
    );
    assert_eq!(accepts_kind(ArtKind::Screenshot, &info(600, 900)), None);
}

// --- sniffImage / sniffForKind ---------------------------------------------------------------------------------------

#[tokio::test]
async fn sniff_image_sniffs_a_file_by_its_header_regardless_of_the_extension() {
    let dir = temp_dir();
    let file = dir.path().join("library_600x900.jpg");
    tokio::fs::write(&file, png_bytes(600, 900, None))
        .await
        .expect("write");
    let info = sniff_image(&file).await.expect("an image");
    assert_eq!(info.format, ImageFormat::Png);
    assert_eq!((info.width, info.height), (600, 900));
    let cover = sniff_for_kind(&file, ArtKind::Cover)
        .await
        .expect("a cover");
    assert_eq!(cover.quality, ArtQuality::Good);
    assert_eq!(sniff_for_kind(&file, ArtKind::Hero).await, None);
}

#[tokio::test]
async fn sniff_image_returns_null_for_a_missing_file() {
    let dir = temp_dir();
    assert_eq!(sniff_image(dir.path().join("missing.jpg")).await, None);
}

/// Not in the TS suite: the second read (a JPEG whose SOF sits behind a block larger than the first 4 KiB).
#[tokio::test]
async fn sniff_image_reads_on_for_a_jpeg_whose_sof_sits_behind_a_large_block() {
    let dir = temp_dir();
    let file = dir.path().join("exif.jpg");
    // SOI, an APP1 segment of 8,000 bytes, then SOF0 for 600x900.
    let mut bytes = vec![0xff, 0xd8, 0xff, 0xe1];
    bytes.extend_from_slice(&8000u16.to_be_bytes());
    bytes.extend(std::iter::repeat(0u8).take(7998));
    bytes.extend_from_slice(&[0xff, 0xc0, 0x00, 0x11, 8]);
    bytes.extend_from_slice(&900u16.to_be_bytes());
    bytes.extend_from_slice(&600u16.to_be_bytes());
    bytes.extend(std::iter::repeat(0u8).take(16));
    tokio::fs::write(&file, bytes).await.expect("write");
    assert_eq!(
        sniff_image(&file).await,
        Some(ImageInfo {
            format: ImageFormat::Jpg,
            width: 600,
            height: 900,
            alpha: false
        })
    );
}
