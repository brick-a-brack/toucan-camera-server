//! Canon property codes and their labels.
//!
//! The EDSDK hands out the very codes the bodies use over PTP, so the tables are
//! shared by the two Canon implementations: `backend-canon` (EDSDK) and the Canon
//! driver of `backend-ptp`.

// ImageQuality is two 16-bit components: high word (bits 16-31) = 1st image,
// low word (bits 0-15) = 2nd image. Each word is [size:8 | format:4 | compression:4].
// Format nibble: 1 = JPEG, 6 = RAW (0x64) / cRAW (0x63), 8 = HEIF.
// 0xff0f means "no image".
const IQ_FORMAT_JPEG: u32 = 0x1;
pub const IQ_NO_IMAGE: u32 = 0xff0f; // "no second image" word (size 0xff, comp 0x0f)
pub const IQ_DEFAULT_JPEG: i32 = 0x0013ff0f; // L JPEG Fine, JPEG-only (fallback)

/// Returns true when the ImageQuality code produces JPEG only.
///
/// The first component is never JPEG in a RAW, cRAW or HEIF mode (with or
/// without a companion JPEG), so its format alone settles it. Accepting JPEG
/// rather than rejecting known formats keeps future ones out by default.
pub fn is_jpeg_only_quality(code: i32) -> bool {
    (code as u32 >> 20) & 0xF == IQ_FORMAT_JPEG
}

pub fn decode_av(code: i32) -> String {
    let label = match code {
        0x08 => "f/1",
        0x0B => "f/1.1",
        0x0C => "f/1.2",
        0x0D => "f/1.2 (1/3)",
        0x10 => "f/1.4",
        0x13 => "f/1.6",
        0x14 => "f/1.8",
        0x15 => "f/1.8 (1/3)",
        0x18 => "f/2",
        0x1B => "f/2.2",
        0x1C => "f/2.5",
        0x1D => "f/2.5 (1/3)",
        0x20 => "f/2.8",
        0x23 => "f/3.2",
        0x85 => "f/3.4",
        0x24 => "f/3.5",
        0x25 => "f/3.5 (1/3)",
        0x28 => "f/4",
        0x2B => "f/4.5",
        0x2C => "f/4.5",
        0x2D => "f/5",
        0x30 => "f/5.6",
        0x33 => "f/6.3",
        0x34 => "f/6.7",
        0x35 => "f/7.1",
        0x38 => "f/8",
        0x3B => "f/9",
        0x3C => "f/9.5",
        0x3D => "f/10",
        0x40 => "f/11",
        0x43 => "f/13 (1/3)",
        0x44 => "f/13",
        0x45 => "f/14",
        0x48 => "f/16",
        0x4B => "f/18",
        0x4C => "f/19",
        0x4D => "f/20",
        0x50 => "f/22",
        0x53 => "f/25",
        0x54 => "f/27",
        0x55 => "f/29",
        0x58 => "f/32",
        0x5B => "f/36",
        0x5C => "f/38",
        0x5D => "f/40",
        0x60 => "f/45",
        0x63 => "f/51",
        0x64 => "f/54",
        0x65 => "f/57",
        0x68 => "f/64",
        0x6B => "f/72",
        0x6C => "f/76",
        0x6D => "f/80",
        0x70 => "f/91",
        -1   => "Not valid", // 0xffffffff
        _ => return format!("0x{code:02X}"),
    };
    label.to_string()
}

pub fn decode_tv(code: i32) -> String {
    let label = match code {
        0x0C => "Bulb",
        0x10 => "30s",
        0x13 => "25s",
        0x14 => "20s",
        0x15 => "20s (1/3)",
        0x18 => "15s",
        0x1B => "13s",
        0x1C => "10s",
        0x1D => "10s (1/3)",
        0x20 => "8s",
        0x23 => "6s",
        0x24 => "6s (1/3)",
        0x25 => "5s",
        0x28 => "4s",
        0x2B => "3.2s",
        0x2C => "3s",
        0x2D => "2.5s",
        0x30 => "2s",
        0x33 => "1.6s",
        0x34 => "1.5s",
        0x35 => "1.3s",
        0x38 => "1s",
        0x3B => "0.8s",
        0x3C => "0.7s",
        0x3D => "0.6s",
        0x40 => "0.5s",
        0x43 => "0.4s",
        0x44 => "0.3s (1/3)",
        0x45 => "0.3s",
        0x48 => "1/4",
        0x4B => "1/5 (1/3)",
        0x4C => "1/5",
        0x4D => "1/6 (1/3)",
        0x50 => "1/8",
        0x53 => "1/10 (1/3)",
        0x54 => "1/10",
        0x55 => "1/13",
        0x58 => "1/15",
        0x5B => "1/20 (1/3)",
        0x5C => "1/20",
        0x5D => "1/25",
        0x60 => "1/30",
        0x63 => "1/40",
        0x64 => "1/45",
        0x65 => "1/50",
        0x68 => "1/60",
        0x6B => "1/80",
        0x6C => "1/90",
        0x6D => "1/100",
        0x70 => "1/125",
        0x73 => "1/160",
        0x74 => "1/180",
        0x75 => "1/200",
        0x78 => "1/250",
        0x7B => "1/320",
        0x7C => "1/350",
        0x7D => "1/400",
        0x80 => "1/500",
        0x83 => "1/640",
        0x84 => "1/750",
        0x85 => "1/800",
        0x88 => "1/1000",
        0x8B => "1/1250",
        0x8C => "1/1500",
        0x8D => "1/1600",
        0x90 => "1/2000",
        0x93 => "1/2500",
        0x94 => "1/3000",
        0x95 => "1/3200",
        0x98 => "1/4000",
        0x9B => "1/5000",
        0x9C => "1/6000",
        0x9D => "1/6400",
        0xA0 => "1/8000",
        0xA3 => "1/10000",
        0xB8 => "1/64000",
        0xA5 => "1/12800",
        0xA8 => "1/16000",
        0xAB => "1/20000",
        0xAD => "1/25600",
        0xB0 => "1/32000",
        -1   => "Not valid", // 0xffffffff
        _ => return format!("0x{code:02X}"),
    };
    label.to_string()
}

pub fn decode_iso(code: i32) -> String {
    match code {
        0x00 => "Auto".to_string(),
        0x28 => "6".to_string(),
        0x30 => "12".to_string(),
        0x38 => "25".to_string(),
        0x40 => "50".to_string(),
        0x48 => "100".to_string(),
        0x4B => "125".to_string(),
        0x4D => "160".to_string(),
        0x50 => "200".to_string(),
        0x53 => "250".to_string(),
        0x55 => "320".to_string(),
        0x58 => "400".to_string(),
        0x5B => "500".to_string(),
        0x5D => "640".to_string(),
        0x60 => "800".to_string(),
        0x63 => "1000".to_string(),
        0x65 => "1250".to_string(),
        0x68 => "1600".to_string(),
        0x6B => "2000".to_string(),
        0x6D => "2500".to_string(),
        0x70 => "3200".to_string(),
        0x73 => "4000".to_string(),
        0x75 => "5000".to_string(),
        0x78 => "6400".to_string(),
        0x7B => "8000".to_string(),
        0x7D => "10000".to_string(),
        0x80 => "12800".to_string(),
        0x83 => "16000".to_string(),
        0x85 => "20000".to_string(),
        0x88 => "25600".to_string(),
        0x8B => "32000".to_string(),
        0x8D => "40000".to_string(),
        0x90 => "51200".to_string(),
        0x93 => "64000".to_string(),
        0x95 => "80000".to_string(),
        0x98 => "102400".to_string(),
        0xA0 => "204800".to_string(),
        0xA8 => "409600".to_string(),
        0xB0 => "819200".to_string(),
        _ => format!("0x{code:02X}"),
    }
}

pub fn decode_wb(code: i32) -> String {
    let label = match code {
        0  => "Auto",
        1  => "Daylight",
        2  => "Cloudy",
        3  => "Tungsten",
        4  => "Fluorescent",
        5  => "Flash",
        6  => "Custom",
        8  => "Shade",
        9  => "Color temperature",
        10 => "Custom WB 1",
        11 => "Custom WB 2",
        12 => "Custom WB 3",
        15 => "White paper 2",
        16 => "White paper 3",
        18 => "White paper 4",
        19 => "White paper 5",
        20 => "Custom WB 4",
        21 => "Custom WB 5",
        23 => "Auto white priority", // kEdsWhiteBalance_AwbWhite
        -1 => "Click WB",             // kEdsWhiteBalance_Click
        -2 => "Pasted",               // kEdsWhiteBalance_Pasted
        _ => return format!("0x{code:02X}"),
    };
    label.to_string()
}

pub fn decode_color_temp(code: i32) -> String {
    format!("{code}K")
}


pub fn decode_image_quality(code: i32) -> String {
    let label = match code as u32 {
        0x0010ff0f => "L JPEG",
        0x0013ff0f => "L JPEG Fine",
        0x0012ff0f => "L JPEG Normal",
        0x0110ff0f => "M JPEG",
        0x0113ff0f => "M JPEG Fine",
        0x0112ff0f => "M JPEG Normal",
        0x0510ff0f => "M1 JPEG",
        0x0513ff0f => "M1 JPEG Fine",
        0x0512ff0f => "M1 JPEG Normal",
        0x0610ff0f => "M2 JPEG",
        0x0613ff0f => "M2 JPEG Fine",
        0x0612ff0f => "M2 JPEG Normal",
        0x0210ff0f => "S JPEG",
        0x0213ff0f => "S JPEG Fine",
        0x0212ff0f => "S JPEG Normal",
        0x0e10ff0f => "S1 JPEG",
        0x0e13ff0f => "S1 JPEG Fine",
        0x0e12ff0f => "S1 JPEG Normal",
        0x0f10ff0f => "S2 JPEG",
        0x0f13ff0f => "S2 JPEG Fine",
        0x0f12ff0f => "S2 JPEG Normal",
        0x1013ff0f => "S3 JPEG Fine",
        0x0064ff0f => "RAW",
        0x0164ff0f => "MRAW",
        0x0264ff0f => "SRAW",
        0x00640013 => "RAW + L Fine",
        0x00640012 => "RAW + L Normal",
        0x00640113 => "RAW + M Fine",
        0x00640112 => "RAW + M Normal",
        0x00640213 => "RAW + S Fine",
        0x00640212 => "RAW + S Normal",
        0x00640010 => "RAW + L JPEG",
        0x00640110 => "RAW + M JPEG",
        0x00640210 => "RAW + S JPEG",
        0x01640013 => "MRAW + L Fine",
        0x01640012 => "MRAW + L Normal",
        0x01640010 => "MRAW + L JPEG",
        0x02640013 => "SRAW + L Fine",
        0x02640012 => "SRAW + L Normal",
        0x02640010 => "SRAW + L JPEG",
        _ => return format!("{code:#010x}"),
    };
    label.to_string()
}

/// Exposure compensation, in eighths of a stop.
///
/// The code is a two's complement byte: -1/3 is `0xFD`, which reaches us either
/// zero-extended (253) or sign-extended (-3) depending on the source.
pub fn decode_ev(code: i32) -> String {
    let eighths = i32::from(code as u8 as i8);
    let (stops, rest) = (eighths.abs() / 8, eighths.abs() % 8);
    let fraction = match rest {
        0 => "",
        3 => "⅓",
        4 => "½",
        5 => "⅔",
        _ => return format!("{eighths:+}/8"),
    };
    match (eighths.signum(), stops) {
        (0, _) => "0".to_string(),
        (sign, stops) => {
            let sign = if sign > 0 { '+' } else { '-' };
            let stops = if stops == 0 { String::new() } else { stops.to_string() };
            format!("{sign}{stops}{fraction}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jpeg_qualities_are_kept_and_labelled() {
        for code in [
            0x0010ff0f, 0x0013ff0f, 0x0012ff0f, 0x0113ff0f, 0x0112ff0f, 0x0513ff0f,
            0x0612ff0f, 0x0213ff0f, 0x0e13ff0f, 0x0e12ff0f, 0x0f13ff0f, 0x0f12ff0f, 0x1013ff0f,
        ] {
            assert!(is_jpeg_only_quality(code), "{code:#010x}");
            assert!(!decode_image_quality(code).starts_with("0x"), "{code:#010x}");
        }
    }

    #[test]
    fn raw_craw_and_heif_qualities_are_rejected() {
        for code in [
            0x0064ff0f, 0x00640013, 0x0164ff0f, 0x02640010, // RAW / MRAW / SRAW
            // cRAW modes advertised by the EOS 850D
            0x0063ff0f, 0x00630013, 0x00630012, 0x00630113, 0x00630112, 0x00630e13,
            0x00630e12, 0x00630f13,
            0x0080ff0f, 0x0083ff0f, 0x0e82ff0f, 0x00640083, 0x00630080, // HEIF
            -1, // kEdsImageQuality_Unknown
        ] {
            assert!(!is_jpeg_only_quality(code), "{code:#010x}");
        }
    }

    #[test]
    fn exposure_compensation_labels_accept_both_representations() {
        for (code, label) in [
            (0, "0"), (3, "+⅓"), (4, "+½"), (21, "+2⅔"), (40, "+5"),
            (-3, "-⅓"), (0xFD, "-⅓"), (-24, "-3"), (0xE8, "-3"), (0xD8, "-5"),
        ] {
            assert_eq!(decode_ev(code), label, "{code}");
        }
    }
}
