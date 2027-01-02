//! Meaning of the property values, from libgphoto2 and the fake-camera simulator.

/// Shutter speeds that are not a duration: Bulb, and nothing to show.
pub const BULB: i64 = 0;
const NO_SHUTTER: i64 = 0xFFFF_FFFF;
const WB_COLOR_TEMPERATURE: i64 = 0x8012;
pub const MANUAL_FOCUS: i64 = 1;
/// File format: JPEG alone.
pub const JPEG: i64 = 3;

/// Without a lens that tells it, the aperture is 0, 0xFFFE or 0xFFFF.
pub fn is_aperture(code: i64) -> bool {
    (1..0xFFFE).contains(&code)
}

pub fn is_duration(code: i64) -> bool {
    code & 0xFFFF != 0 && code != NO_SHUTTER
}

/// Seconds of a shutter speed, if it is a duration.
pub fn seconds(code: i64) -> Option<f64> {
    is_duration(code).then(|| (code >> 16 & 0xFFFF) as f64 / (code & 0xFFFF) as f64)
}

/// The sensitivity is in the low 24 bits, all set when automatic.
fn iso_number(code: i64) -> i64 {
    code & 0xFF_FFFF
}

pub fn is_iso_auto(code: i64) -> bool {
    iso_number(code) == 0xFF_FFFF
}

/// Above the sensitivity: a mode (multi-frame noise reduction, when not zero),
/// then whether it is out of the normal range of the sensor.
pub fn is_plain_iso(code: i64) -> bool {
    !is_iso_auto(code) && code >> 24 & 0xF == 0
}

pub fn is_normal_iso(code: i64) -> bool {
    is_plain_iso(code) && code >> 28 == 0
}

pub fn iso(code: i64) -> String {
    if is_iso_auto(code) {
        return "Auto".into();
    }
    iso_number(code).to_string()
}

pub fn white_balance(code: i64) -> String {
    let label = match code {
        2 => "Auto",
        4 => "Daylight",
        6 => "Incandescent",
        7 => "Flash",
        0x8001 => "Fluorescent: Warm White",
        0x8002 => "Fluorescent: Cool White",
        0x8003 => "Fluorescent: Day White",
        0x8004 => "Fluorescent: Daylight",
        0x8010 => "Cloudy",
        0x8011 => "Shade",
        WB_COLOR_TEMPERATURE => "Color temperature",
        0x8020 => "Custom 1",
        0x8021 => "Custom 2",
        0x8022 => "Custom 3",
        0x8030 => "Underwater Auto",
        _ => return format!("{code:#06x}"),
    };
    label.into()
}

pub fn focus_mode(code: i64) -> String {
    let label = match code {
        2 => "AF-S",
        0x8004 => "AF-C",
        0x8005 => "AF-A",
        0x8006 => "DMF",
        _ => return format!("{code:#06x}"),
    };
    label.into()
}

pub fn jpeg_quality(code: i64) -> String {
    let label = match code {
        1 => "JPEG Extra Fine",
        2 => "JPEG Fine",
        3 => "JPEG Standard",
        4 => "JPEG Light",
        _ => return format!("{code:#04x}"),
    };
    label.into()
}

/// Exposure modes of movies, then of slow and quick motion, grouped by the high half.
pub fn is_movie_mode(code: i64) -> bool {
    matches!(code >> 16, 7 | 9 | 0xA)
}

/// Outcome of the autofocus, `None` while it is searching.
pub fn is_focused(indication: i64) -> Option<bool> {
    match indication {
        // Single, tracking, continuous.
        2 | 5 | 6 => Some(true),
        3 | 7 => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitivities() {
        assert!(is_iso_auto(0xFF_FFFF) && is_iso_auto(0x1FF_FFFF) && !is_iso_auto(100));
        // Extended, then with noise reduction.
        assert!(is_plain_iso(0x1000_0032) && !is_normal_iso(0x1000_0032));
        assert!(!is_plain_iso(0x100_0064));
        assert_eq!(iso(0x1000_0032), "50");
    }

    #[test]
    fn durations() {
        assert_eq!(seconds(300 << 16 | 10), Some(30.0));
        assert_eq!([BULB, NO_SHUTTER].map(seconds), [None, None]);
    }
}
