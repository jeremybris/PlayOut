//! Tables for full (Redump) Xbox / Xbox 360 disc dumps: the dump sizes and video partition "waves" that
//! tell where the game partition starts (XISOSharp's `XgdTables`).

use super::Image;

/// Offset of the game partition by XISO type: XGD1, XGD2, XGD2 hybrid, XGD3.
pub const XISO_OFFSET: [u64; 4] = [0x1830_0000, 0x0FD9_0000, 0x89D8_0000, 0x0208_0000];

/// Length of the game partition by XISO type (part of the table set; the helper only needs the offsets).
#[allow(dead_code)]
pub const XISO_LENGTH: [u64; 4] = [0x1_A2DB_0000, 0x1_B388_0000, 0x0_BF8A_0000, 0x2_0451_0000];

/// The lengths a Redump dump has, by Redump type.
pub const REDUMP_ISO_LENGTH: [u64; 9] = [
    0x1_D330_C000,
    0x1_D26A_8000,
    0x1_D330_1800,
    0x1_D2FE_F800,
    0x1_D308_2000,
    0x1_D339_0000,
    0x1_D31A_0000,
    0x2_08E0_5800,
    0x2_08E0_3800,
];

/// Length of the video partition by video type (part of the table set; the helper only needs the types).
#[allow(dead_code)]
pub const VIDEO_LENGTH: [u64; 19] = [
    0x0E80_C000,
    0x00DA_8000,
    0x000B_1800,
    0x006D_F800,
    0x0055_2000,
    0x0975_0000,
    0x0AD7_0000,
    0x0A8B_0000,
    0x0B73_0000,
    0x0B81_0000,
    0x0AB9_0000,
    0x0AB7_0000,
    0x1147_0000,
    0x1151_0000,
    0x11CF_0000,
    0x961A_0000,
    0x030E_5800,
    0x030F_5800,
    0x030F_3800,
];

/// The creation stamps of the video partition's volume descriptor, one per pressing wave.
const WAVE_PVD: [&[u8; 16]; 24] = [
    b"2004083110334900",
    b"2005100712184600",
    b"2006030621090700",
    b"2009011416000000",
    b"2009082417000000",
    b"2009100517000000",
    b"2009102917000000",
    b"2010022116000000",
    b"2010090417000000",
    b"2010091517000000",
    b"2010102817000000",
    b"2011011816000000",
    b"2011061217000000",
    b"2011071217000000",
    b"2011120716000000",
    b"2012022116000000",
    b"2012062117000000",
    b"2012110716000000",
    b"2012111816000000",
    b"2013082617000000",
    b"2015042617000000",
    b"2006041012132800",
    b"2001091310425500",
    b"2010121616000000",
];

/// The Redump type a dump of this length is, or `None`.
pub fn redump_iso_type_by_size(length: u64) -> Option<usize> {
    REDUMP_ISO_LENGTH.iter().position(|&l| l == length)
}

/// The XISO type (index into [`XISO_OFFSET`]) of a Redump type.
pub fn xgd_type(redump_type: usize) -> Option<usize> {
    match redump_type {
        0 | 1 => Some(0),
        2..=5 => Some(1),
        6 => Some(2),
        7 | 8 => Some(3),
        _ => None,
    }
}

/// The wave the dump's video partition belongs to.
fn wave(image: &mut Image) -> std::io::Result<Option<usize>> {
    let mut stamp = [0u8; 16];
    if image.read_at(0x832D, &mut stamp)? != stamp.len() {
        return Ok(None);
    }
    Ok(WAVE_PVD.iter().position(|w| **w == stamp))
}

/// The video type of a dump of the given Redump type; the ambiguous types are told apart by their wave.
pub fn video_type(image: &mut Image, redump_type: usize) -> std::io::Result<Option<usize>> {
    Ok(match redump_type {
        0..=4 => Some(redump_type),
        5 => match wave(image)? {
            Some(0) => Some(2),
            Some(1) => Some(3),
            Some(2) => Some(4),
            Some(3) => Some(5),
            Some(4..=7) => Some(6),
            Some(8 | 9) => Some(7),
            Some(10..=12) => Some(8),
            Some(13) => Some(9),
            Some(14 | 15) => Some(10),
            Some(16) => Some(11),
            Some(17 | 18) => Some(12),
            Some(19) => Some(13),
            Some(20) => Some(14),
            Some(21) => Some(15),
            Some(22) => Some(0),
            _ => None,
        },
        6 => Some(15),
        7 => Some(if wave(image)? == Some(23) { 16 } else { 17 }),
        8 => Some(18),
        _ => None,
    })
}

/// The XISO type of a video type.
pub fn xiso_type_from_video(video: usize) -> Option<usize> {
    match video {
        0 | 1 => Some(0),
        2..=14 => Some(1),
        15 => Some(2),
        16..=18 => Some(3),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redump_sizes_map_to_partition_offsets() {
        assert_eq!(redump_iso_type_by_size(0x1_D26A_8000), Some(1));
        assert_eq!(redump_iso_type_by_size(12345), None);
        assert_eq!(xgd_type(1).map(|t| XISO_OFFSET[t]), Some(0x1830_0000));
        assert_eq!(xgd_type(8).map(|t| XISO_OFFSET[t]), Some(0x0208_0000));
        assert_eq!(xiso_type_from_video(15).map(|t| XISO_OFFSET[t]), Some(0x89D8_0000));
        assert_eq!(VIDEO_LENGTH.len(), 19);
        assert_eq!(XISO_LENGTH.len(), XISO_OFFSET.len());
    }
}
