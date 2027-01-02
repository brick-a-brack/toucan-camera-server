//! Meaning of the property values, from libgphoto2 and the fake-camera simulator.

/// Lowest of the shutter codes that are not a duration: Time, flash sync, Bulb.
pub const FIRST_SPECIAL_SHUTTER: i64 = 0xFFFF_FFFD;
pub const WB_COLOR_TEMPERATURE: i64 = 0x8012;

pub fn aperture(hundredths: i64) -> String {
    format!("f/{}", hundredths as f64 / 100.0)
}

/// Numerator in the high half, denominator in the low one.
pub fn shutter(code: i64) -> String {
    match (code >> 16 & 0xFFFF, code & 0xFFFF) {
        (_, 0) => format!("{code:#x}"),
        (n, 1) => format!("{n}s"),
        (1, d) => format!("1/{d}"),
        (n, d) if n > d => format!("{:.1}s", n as f64 / d as f64),
        (n, d) => format!("1/{:.1}", d as f64 / n.max(1) as f64),
    }
}

/// Thousandths of a stop, thirds being truncated.
pub fn compensation(code: i64) -> String {
    let (stops, rest) = (code.abs() / 1000, code.abs() % 1000);
    let fraction = match rest {
        0 => "",
        333 => "⅓",
        500 => "½",
        666 | 667 => "⅔",
        _ => return format!("{:+.1}", code as f64 / 1000.0),
    };
    let sign = match code.signum() {
        0 => return "0".into(),
        1 => '+',
        _ => '-',
    };
    let stops = if stops == 0 { String::new() } else { stops.to_string() };
    format!("{sign}{stops}{fraction}")
}

pub fn white_balance(code: i64) -> String {
    let label = match code {
        1 => "Manual",
        2 => "Auto",
        4 => "Daylight",
        5 => "Fluorescent",
        6 => "Tungsten",
        7 => "Flash",
        0x8010 => "Cloudy",
        0x8011 => "Shade",
        WB_COLOR_TEMPERATURE => "Color temperature",
        0x8013 => "Preset",
        0x8016 => "Natural light auto",
        _ => return format!("{code:#06x}"),
    };
    label.into()
}

/// Focus modes; see [`is_manual_focus`] for the missing ones.
pub fn focus_mode(code: i64) -> String {
    let label = match code {
        0 => "AF-S",
        1 => "AF-C",
        2 => "AF-F",
        5 => "AF-A",
        _ => return code.to_string(),
    };
    label.into()
}

/// Chosen in the menus.
pub const MANUAL_FOCUS: i64 = 4;

/// Manual focus is either chosen, or imposed by a switch or the lens (3).
pub fn is_manual_focus(code: i64) -> bool {
    matches!(code, 3 | MANUAL_FOCUS)
}

/// The JPEG qualities among image formats, as (code, label), from the worst.
///
/// Nikon has two numberings. Bodies up to about 2016 have Basic, Normal and Fine
/// (0 to 2), then TIFF, RAW and RAW+JPEG up to 7. Recent ones have each in two
/// variants, the second one ("*") favouring quality over a constant file size (0
/// to 5), and RAW+JPEG from 8 on, by which they are told apart. A single variant
/// is kept there, the better one, as in the Nikon SDK backend.
pub fn jpeg_qualities(formats: &[i64]) -> Vec<(i64, &'static str)> {
    let recent = formats.iter().any(|f| *f > 7);
    let levels: [(&[i64], &str); 3] = if recent {
        [(&[1, 0], "JPEG Basic"), (&[3, 2], "JPEG Normal"), (&[5, 4], "JPEG Fine")]
    } else {
        [(&[0], "JPEG Basic"), (&[1], "JPEG Normal"), (&[2], "JPEG Fine")]
    };
    let offered = |codes: &[i64]| codes.iter().copied().find(|c| formats.contains(c));
    levels.into_iter().filter_map(|(codes, label)| Some((offered(codes)?, label))).collect()
}

/// The listed quality a format amounts to, `None` if it is not JPEG alone.
pub fn jpeg_quality(formats: &[i64], format: i64) -> Option<i64> {
    let listed = |code: i64| jpeg_qualities(formats).into_iter().map(|(c, _)| c).find(|c| *c == code);
    // The other variant of a recent body comes just before the one listed.
    listed(format).or_else(|| (format % 2 == 0).then(|| listed(format + 1)).flatten().filter(|c| *c > 0))
}

/// Why an operation was refused, in plain words.
pub fn refusal(code: u16) -> Option<&'static str> {
    Some(match code {
        0x200C => "the card is full",
        0x200F => "the camera does not allow it at the moment",
        0x2013 => "there is no card",
        0xA001 => "hardware error",
        0xA002 => "autofocus failed",
        0xA004 => "the camera is not in the right state",
        0xA008 | 0xA204 => "the shutter speed is Bulb or Time",
        0xA009 => "the mirror is up",
        0xA021 | 0xA022 => "the card is unusable",
        _ => return None,
    })
}

/// Why the live view cannot start, from `LiveViewProhibitionCondition`.
pub fn live_view_obstacle(condition: i64) -> String {
    const REASONS: [(u32, &str); 12] = [
        (8, "the battery is exhausted"),
        (17, "the camera is too hot"),
        (9, "TTL error"),
        (22, "the mirror is up"),
        (5, "the aperture ring is not at its minimum aperture"),
        (15, "the camera is processing a picture"),
        (31, "the exposure mode is not P, S, A or M"),
        (21, "the shutter speed is Bulb"),
        (20, "the card is not formatted"),
        (19, "card error"),
        (18, "the card is write-protected"),
        (14, "there is no usable card"),
    ];
    let reason = REASONS.iter().find(|(bit, _)| condition >> bit & 1 == 1);
    reason.map_or_else(|| format!("condition {condition:#x}"), |(_, text)| text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert_eq!([560, 1600, 180].map(aperture), ["f/5.6", "f/16", "f/1.8"]);
        let speeds = [0x1_00FA, 0x1E_0001, 13 << 16 | 10, 10 << 16 | 13];
        assert_eq!(speeds.map(shutter), ["1/250", "30s", "1.3s", "1/1.3"]);
        assert_eq!([0, 333, -1666, 5000, -500].map(compensation), ["0", "+⅓", "-1⅔", "+5", "-½"]);
    }

    #[test]
    fn jpeg_qualities_in_both_numberings() {
        let codes = |formats: &[i64]| jpeg_qualities(formats).iter().map(|q| q.0).collect::<Vec<_>>();
        let z5ii = [0, 1, 2, 3, 4, 5, 7, 8, 9, 10, 11, 12, 13];
        assert_eq!(codes(&z5ii), [1, 3, 5]);
        assert_eq!(jpeg_quality(&z5ii, 4), Some(5));
        assert_eq!(jpeg_quality(&z5ii, 7), None);
        assert_eq!(jpeg_quality(&z5ii, 12), None);

        let z50 = [0, 2, 4, 7, 8, 10, 12];
        assert_eq!(codes(&z50), [0, 2, 4]);
        assert_eq!(jpeg_quality(&z50, 2), Some(2));

        let d90 = [0, 1, 2, 4, 5, 6, 7];
        assert_eq!(codes(&d90), [0, 1, 2]);
        assert_eq!(jpeg_quality(&d90, 0), Some(0));
        assert_eq!(jpeg_quality(&d90, 4), None); // RAW there, Fine on a Z
    }
}
