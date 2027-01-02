//! Building blocks of the parameters, for vendors whose values are numbers.

use super::protocol::PtpError;
use crate::camera::{CameraParameter, ParameterOption, ParameterType};

pub fn parse_value(value: &str) -> Result<i64, PtpError> {
    value.parse().map_err(|_| PtpError::Other(format!("invalid value: {value}")))
}

pub fn options(values: impl IntoIterator<Item = i64>, label: fn(i64) -> String) -> Vec<ParameterOption> {
    values.into_iter().map(|v| ParameterOption { label: label(v), value: v.to_string() }).collect()
}

/// An autofocus switch, then the mode of the autofocus, as in the Nikon SDK
/// backend. `modes` leaves manual focus out; `last` is the mode to return to.
pub fn focus_switch(
    modes: Vec<i64>,
    last: Option<i64>,
    manual: bool,
    settable: bool,
    can_be_manual: bool,
    label: fn(i64) -> String,
) -> Vec<CameraParameter> {
    let Some(first) = modes.first().copied() else { return Vec::new() };
    vec![
        CameraParameter::Boolean {
            param_type: ParameterType::FocusAuto,
            current: !manual,
            disabled: !settable || !can_be_manual,
        },
        CameraParameter::Select {
            param_type: ParameterType::FocusMode,
            current: last.unwrap_or(first).to_string(),
            options: options(modes, label),
            disabled: manual || !settable,
        },
    ]
}

pub fn aperture(hundredths: i64) -> String {
    format!("f/{}", hundredths as f64 / 100.0)
}

/// A fraction of a second: numerator in the high half, denominator in the low one.
pub fn shutter(code: i64) -> String {
    match (code >> 16 & 0xFFFF, code & 0xFFFF) {
        (_, 0) => format!("{code:#x}"),
        (n, d) if n > 0 && n % d == 0 => format!("{}s", n / d),
        (1, d) => format!("1/{d}"),
        // Long speeds are in tenths of seconds on some bodies.
        (n, d) if n > d || d == 10 => format!("{:.1}s", n as f64 / d as f64),
        (n, d) => format!("1/{:.1}", d as f64 / n.max(1) as f64),
    }
}

/// Thousandths of a stop, thirds being truncated or rounded to tenths.
pub fn compensation(code: i64) -> String {
    let (stops, rest) = (code.abs() / 1000, code.abs() % 1000);
    let fraction = match rest {
        0 => "",
        300 | 333 => "⅓",
        500 => "½",
        666 | 667 | 700 => "⅔",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert_eq!([560, 1600, 180].map(aperture), ["f/5.6", "f/16", "f/1.8"]);
        let speeds = [0x1_00FA, 0x1E_0001, 300 << 16 | 10, 13 << 16 | 10, 8 << 16 | 10, 10 << 16 | 13];
        assert_eq!(speeds.map(shutter), ["1/250", "30s", "30s", "1.3s", "0.8s", "1/1.3"]);
        assert_eq!([0, 333, -1666, 5000, -500].map(compensation), ["0", "+⅓", "-1⅔", "+5", "-½"]);
        assert_eq!([300, -1700].map(compensation), ["+⅓", "-1⅔"]);
    }
}
