//! Sony Alpha and Cinema Line bodies, in "PC Remote" USB mode.
//!
//! Sony has its own operations to read every property at once, change one, and
//! press the buttons of the body. Pictures and live view frames are objects with
//! a fixed handle. Nothing explains why a picture was not taken.
//!
//! Sources: libgphoto2, which knows real bodies, and the fake-camera simulator,
//! which Sony's own SDK accepts as one. Bodies older than 2020 move the exposure
//! settings step by step instead of accepting a value: those are then not listed.

mod records;
mod values;

use std::time::{Duration, Instant};

use super::driver::Driver;
use super::parameters::{aperture, compensation, focus_switch, options, parse_value, shutter};
use super::protocol::{object_format, op as ptp, rc, DeviceInfo, Form, PtpError, FORMAT_JPEG};
use super::session::Session;
use crate::camera::{CameraParameter, ParameterType};
use records::Properties;

/// Sony operations.
mod op {
    pub const CONNECT: u16 = 0x9201;
    pub const GET_EXT_DEVICE_INFO: u16 = 0x9202;
    pub const SET_PROPERTY: u16 = 0x9205;
    pub const CONTROL: u16 = 0x9207;
    pub const GET_ALL_PROPERTIES: u16 = 0x9209;
}

mod prop {
    pub const WHITE_BALANCE: u16 = 0x5005;
    pub const APERTURE: u16 = 0x5007;
    pub const FOCUS_MODE: u16 = 0x500A;
    pub const EXPOSURE_MODE: u16 = 0x500E;
    pub const EXPOSURE_COMPENSATION: u16 = 0x5010;
    pub const DRIVE_MODE: u16 = 0x5013;
    pub const AF_WITH_SHUTTER: u16 = 0xD1AD;
    pub const SHUTTER: u16 = 0xD20D;
    pub const COLOR_TEMPERATURE: u16 = 0xD20F;
    pub const FOCUS_INDICATION: u16 = 0xD213;
    /// Pictures waiting for the computer: their number, plus `PICTURES_READY`.
    pub const PICTURES: u16 = 0xD215;
    pub const ISO: u16 = 0xD21E;
    pub const DESTINATION: u16 = 0xD222;
    pub const JPEG_QUALITY: u16 = 0xD252;
    pub const FILE_FORMAT: u16 = 0xD253;
    /// Who decides of the settings, the body or the computer.
    pub const PRIORITY: u16 = 0xD25A;
}

/// Buttons of the body.
mod button {
    pub const HALF_PRESS: u16 = 0xD2C1;
    pub const FULL_PRESS: u16 = 0xD2C2;
}

/// Responses.
mod nrc {
    pub const INVALID_OBJECT: u16 = 0x2009;
    pub const ACCESS_DENIED: u16 = 0x200F;
}

/// Objects with a fixed handle.
const PICTURE: u32 = 0xFFFF_C001;
const LIVE_VIEW: u32 = 0xFFFF_C002;

/// Version 3.00 of the protocol; older bodies answer with their own.
const PROTOCOL: u32 = 300;
const RELEASED: u16 = 1;
const PRESSED: u16 = 2;
const PICTURES_READY: i64 = 0x8000;
const DRIVE_SINGLE: i64 = 1;
const DESTINATION_HOST: i64 = 1;
const PRIORITY_CAMERA: i64 = 0;
const PRIORITY_HOST: i64 = 1;
const AF_WITH_SHUTTER_OFF: i64 = 1;

const POLL: Duration = Duration::from_millis(20);
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);
const DESCRIPTION_TIMEOUT: Duration = Duration::from_secs(3);
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a new value may take to show.
const SETTING_TIMEOUT: Duration = Duration::from_secs(1);
const AF_TIMEOUT: Duration = Duration::from_secs(4);
/// Many bodies ignore the shutter in the 3 seconds after they are connected (libgphoto2).
const WARM_UP: Duration = Duration::from_secs(3);
/// Time the shutter button is held: too short a press goes unnoticed.
const PRESS: Duration = Duration::from_millis(50);
/// Time to develop and announce a picture, on top of its exposure.
const PROCESSING_TIMEOUT: Duration = Duration::from_secs(15);
/// Assumed when the camera chooses the speed without telling it.
const LONGEST_EXPOSURE: f64 = 30.0;

pub fn name(model: &str) -> String {
    format!("Sony {model}")
}

/// Bodies only have these operations in "PC Remote" mode, not in the file
/// transfer ones.
pub fn driver(info: &DeviceInfo) -> Option<Box<dyn Driver>> {
    let needed =
        [op::CONNECT, op::GET_EXT_DEVICE_INFO, op::SET_PROPERTY, op::CONTROL, op::GET_ALL_PROPERTIES];
    needed.iter().all(|o| info.supports(*o)).then(|| Box::<Sony>::default() as Box<dyn Driver>)
}

/// A parameter whose options are the values listed by a property.
struct Choice {
    param_type: ParameterType,
    prop: u16,
    /// Ordered values (`RangeSelect`), rather than unrelated ones (`Select`).
    ordered: bool,
    label: fn(i64) -> String,
    keep: fn(i64) -> bool,
}

const CHOICES: &[Choice] = &[
    Choice {
        param_type: ParameterType::Aperture,
        prop: prop::APERTURE,
        ordered: true,
        label: aperture,
        keep: values::is_aperture,
    },
    Choice {
        param_type: ParameterType::ShutterSpeed,
        prop: prop::SHUTTER,
        ordered: true,
        label: shutter,
        keep: values::is_duration,
    },
    Choice {
        param_type: ParameterType::ExposureCompensation,
        prop: prop::EXPOSURE_COMPENSATION,
        ordered: true,
        label: compensation,
        keep: |_| true,
    },
    Choice {
        param_type: ParameterType::Iso,
        prop: prop::ISO,
        ordered: true,
        label: values::iso,
        keep: values::is_plain_iso,
    },
    Choice {
        param_type: ParameterType::WhiteBalance,
        prop: prop::WHITE_BALANCE,
        ordered: false,
        label: values::white_balance,
        keep: |_| true,
    },
    Choice {
        param_type: ParameterType::ImageQuality,
        prop: prop::JPEG_QUALITY,
        ordered: false,
        label: values::jpeg_quality,
        keep: |_| true,
    },
];

/// Every property, read again each time: the camera keeps them up to date.
fn read_all(s: &mut Session) -> Result<Properties, PtpError> {
    let data = s.retry_busy(BUSY_TIMEOUT, |s| s.read(op::GET_ALL_PROPERTIES, &[]))?;
    Ok(Properties::parse(&data))
}

fn press(s: &mut Session, button: u16, state: u16) -> Result<(), PtpError> {
    s.retry_busy(BUSY_TIMEOUT, |s| s.write(op::CONTROL, &[button.into()], &state.to_le_bytes()))
}

/// Changes a property, then waits for the camera to show it: it answers before.
fn change(
    s: &mut Session,
    all: &Properties,
    prop: u16,
    value: i64,
    label: fn(i64) -> String,
) -> Result<(), PtpError> {
    let p = all.get(prop).ok_or(PtpError::NotSupported)?;
    if !p.settable || !p.accepts(value) {
        let label = label(value);
        return Err(PtpError::Other(format!("the camera does not accept {label} at the moment")));
    }
    let data = p.encode(value);
    s.retry_busy(BUSY_TIMEOUT, |s| s.write(op::SET_PROPERTY, &[prop.into()], &data))?;
    let deadline = Instant::now() + SETTING_TIMEOUT;
    while read_all(s)?.current(prop) != Some(value) && Instant::now() < deadline {
        std::thread::sleep(POLL);
    }
    Ok(())
}

/// Changes a property if the camera has it and lets it change: a preparation step
/// the session can do without.
fn try_set(s: &mut Session, prop: u16, value: i64) -> Result<(), PtpError> {
    let all = read_all(s)?;
    if all.settable(prop).is_none_or(|p| p.current == value || !p.accepts(value)) {
        return Ok(());
    }
    match change(s, &all, prop, value, |v| format!("{v:#x}")) {
        Err(e @ PtpError::Transport(_)) => Err(e),
        Err(e) => {
            eprintln!("[ptp] {}: cannot set {prop:#06x} to {value:#x}: {e}", s.info.model);
            Ok(())
        }
        Ok(()) => Ok(()),
    }
}

fn pictures_waiting(all: &Properties) -> bool {
    // A count without the flag is a picture still in progress: bodies crash when
    // it is read (libgphoto2).
    all.current(prop::PICTURES).is_some_and(|n| n & PICTURES_READY != 0)
}

/// Downloads the next picture, `None` if it is not a JPEG. The camera forgets it
/// once read, which is the only way to get rid of one.
fn fetch(s: &mut Session) -> Result<Option<Vec<u8>>, PtpError> {
    let info = s.retry_busy(BUSY_TIMEOUT, |s| s.read(ptp::GET_OBJECT_INFO, &[PICTURE]))?;
    let data = s.retry_busy(BUSY_TIMEOUT, |s| s.read(ptp::GET_OBJECT, &[PICTURE]))?;
    Ok((object_format(&info) == Some(FORMAT_JPEG)).then_some(data))
}

/// Drops the pictures nobody asked for, taken with the button of the body. They
/// would otherwise be taken for the next one.
fn discard(s: &mut Session) -> Result<(), PtpError> {
    while pictures_waiting(&read_all(s)?) {
        fetch(s)?;
    }
    Ok(())
}

/// Waits for the autofocus that the half-pressed button started. Fails only if
/// the camera says that it did not succeed.
fn wait_for_focus(s: &mut Session) -> Result<(), PtpError> {
    let all = read_all(s)?;
    if all.current(prop::FOCUS_MODE) == Some(values::MANUAL_FOCUS)
        || all.current(prop::AF_WITH_SHUTTER) == Some(AF_WITH_SHUTTER_OFF)
    {
        return Ok(());
    }
    let deadline = Instant::now() + AF_TIMEOUT;
    while Instant::now() < deadline {
        let indication = read_all(s)?.current(prop::FOCUS_INDICATION);
        match indication.and_then(values::is_focused) {
            Some(true) => return Ok(()),
            Some(false) => {
                return Err(PtpError::Other("the camera did not take the picture: autofocus failed".into()))
            }
            None => std::thread::sleep(POLL),
        }
    }
    Ok(())
}

/// Focuses, then fires.
fn release_shutter(s: &mut Session) -> Result<(), PtpError> {
    press(s, button::HALF_PRESS, PRESSED)?;
    let fired = wait_for_focus(s).and_then(|()| {
        let fired = press(s, button::FULL_PRESS, PRESSED);
        std::thread::sleep(PRESS);
        let released = press(s, button::FULL_PRESS, RELEASED);
        fired.and(released)
    });
    // Never leave a button down.
    let released = press(s, button::HALF_PRESS, RELEASED);
    fired.and(released)
}

#[derive(Default)]
struct Sony {
    connected_at: Option<Instant>,
    /// Where the photographer wants pictures, to restore.
    destination: Option<i64>,
    /// Whether the last live view frame could be read.
    live: bool,
    /// Autofocus mode and sensitivity to return to from manual and automatic.
    autofocus: Option<i64>,
    iso: Option<i64>,
}

impl Sony {
    fn handshake(&mut self, s: &mut Session) -> Result<(), PtpError> {
        let step = |s: &mut Session, n| {
            s.retry_busy(BUSY_TIMEOUT, |s| s.read(op::CONNECT, &[n, 0, 0])).map(|_| ())
        };
        step(s, 1)?;
        step(s, 2)?;
        // Empty until the camera is ready.
        let deadline = Instant::now() + DESCRIPTION_TIMEOUT;
        while s.read(op::GET_EXT_DEVICE_INFO, &[PROTOCOL, 1])?.len() <= 2 && Instant::now() < deadline {
            std::thread::sleep(POLL);
        }
        step(s, 3)?;
        self.connected_at = Some(Instant::now());
        Ok(())
    }

    /// The sensitivity to use when leaving the automatic one.
    fn manual_iso(&self, values: &[i64]) -> Option<i64> {
        let normal = values.iter().copied().find(|v| values::is_normal_iso(*v));
        self.iso.filter(|v| values.contains(v)).or(normal)
    }
}

impl Driver for Sony {
    fn open(&mut self, s: &mut Session) -> Result<(), PtpError> {
        self.handshake(s)?;
        try_set(s, prop::PRIORITY, PRIORITY_HOST)?;
        // Left by a session that was not closed.
        discard(s)?;

        // Stop motion takes one picture at a time, sent to the computer.
        self.destination = read_all(s)?.current(prop::DESTINATION);
        try_set(s, prop::DESTINATION, DESTINATION_HOST)?;
        try_set(s, prop::DRIVE_MODE, DRIVE_SINGLE)?;
        try_set(s, prop::FILE_FORMAT, values::JPEG)?;

        let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
        while Instant::now() < deadline {
            match self.live_view_frame(s) {
                Ok(None) => std::thread::sleep(POLL),
                Ok(Some(_)) => break,
                Err(e @ PtpError::Transport(_)) => return Err(e),
                // Pictures can be taken without.
                Err(e) => {
                    eprintln!("[ptp] {}: no live view: {e}", s.info.model);
                    break;
                }
            }
        }
        Ok(())
    }

    fn close(&mut self, s: &mut Session) {
        // Best effort throughout: the camera may be half-prepared, or gone.
        let _ = discard(s);
        if let Some(destination) = self.destination {
            let _ = try_set(s, prop::DESTINATION, destination);
        }
        let _ = try_set(s, prop::PRIORITY, PRIORITY_CAMERA);
    }

    /// Polling is also what keeps the camera awake.
    fn poll(&mut self, s: &mut Session) -> Result<(), PtpError> {
        discard(s)
    }

    fn parameters(&mut self, s: &mut Session) -> Result<Vec<CameraParameter>, PtpError> {
        let all = read_all(s)?;
        let mut parameters = Vec::new();
        for c in CHOICES {
            // Not settable: the exposure mode, or the camera, decides by itself.
            let Some(p) = all.settable(c.prop) else { continue };
            let kept: Vec<i64> = p.options().iter().copied().filter(|v| (c.keep)(*v)).collect();
            if kept.is_empty() {
                continue;
            }
            let (param_type, mut current, mut disabled) = (c.param_type, p.current, false);
            if c.prop == prop::ISO {
                let auto = values::is_iso_auto(p.current);
                if p.options().iter().any(|v| values::is_iso_auto(*v)) {
                    parameters.push(CameraParameter::Boolean {
                        param_type: ParameterType::IsoAuto,
                        current: auto,
                        disabled: false,
                    });
                }
                if auto {
                    (current, disabled) = (self.manual_iso(&kept).unwrap_or(kept[0]), true);
                }
            }
            let (current, options) = (current.to_string(), options(kept, c.label));
            parameters.push(if c.ordered {
                CameraParameter::RangeSelect { param_type, current, options, disabled }
            } else {
                CameraParameter::Select { param_type, current, options, disabled }
            });
        }
        // Greyed out by the camera unless the white balance uses it.
        if let Some(p) = all.get(prop::COLOR_TEMPERATURE) {
            if let Form::Range { min, max, step } = p.form {
                parameters.push(CameraParameter::Range {
                    param_type: ParameterType::ColorTemperature,
                    current: p.current as i32,
                    min: min as i32,
                    max: max as i32,
                    step: step as i32,
                    disabled: !p.settable,
                });
            }
        }
        if let Some(p) = all.get(prop::FOCUS_MODE) {
            let manual = p.current == values::MANUAL_FOCUS;
            if !manual {
                self.autofocus = Some(p.current);
            }
            let can_be_manual = p.accepts(values::MANUAL_FOCUS);
            let modes = p.options().iter().copied().filter(|m| *m != values::MANUAL_FOCUS).collect();
            let (last, label) = (self.autofocus, values::focus_mode);
            parameters.extend(focus_switch(modes, last, manual, p.settable, can_be_manual, label));
        }
        Ok(parameters)
    }

    fn set_parameter(
        &mut self,
        s: &mut Session,
        param_type: ParameterType,
        value: &str,
    ) -> Result<(), PtpError> {
        let all = read_all(s)?;
        match param_type {
            ParameterType::IsoAuto => {
                let p = all.get(prop::ISO).ok_or(PtpError::NotSupported)?;
                let auto = value == "true";
                if auto == values::is_iso_auto(p.current) {
                    return Ok(());
                }
                let target = if auto {
                    self.iso = Some(p.current);
                    p.options().iter().copied().find(|v| values::is_iso_auto(*v))
                } else {
                    self.manual_iso(p.options())
                };
                change(s, &all, prop::ISO, target.ok_or(PtpError::NotSupported)?, values::iso)
            }
            ParameterType::FocusAuto => {
                let p = all.get(prop::FOCUS_MODE).ok_or(PtpError::NotSupported)?;
                let manual = p.current == values::MANUAL_FOCUS;
                if manual != (value == "true") {
                    return Ok(());
                }
                let target = if manual {
                    let first = p.options().iter().copied().find(|m| *m != values::MANUAL_FOCUS);
                    self.autofocus.or(first).ok_or(PtpError::NotSupported)?
                } else {
                    self.autofocus = Some(p.current);
                    values::MANUAL_FOCUS
                };
                change(s, &all, prop::FOCUS_MODE, target, |v| format!("focus mode {v}"))
            }
            ParameterType::FocusMode => {
                change(s, &all, prop::FOCUS_MODE, parse_value(value)?, values::focus_mode)
            }
            ParameterType::ColorTemperature => {
                change(s, &all, prop::COLOR_TEMPERATURE, parse_value(value)?, |v| format!("{v}K"))
            }
            _ => {
                let c = CHOICES.iter().find(|c| c.param_type == param_type).ok_or(PtpError::NotSupported)?;
                let value = parse_value(value)?;
                if !(c.keep)(value) {
                    return Err(PtpError::Other(format!("unsupported value: {value}")));
                }
                change(s, &all, c.prop, value, c.label)
            }
        }
    }

    fn live_view_frame(&mut self, s: &mut Session) -> Result<Option<Vec<u8>>, PtpError> {
        // Every known host asks for the description of the object first.
        let ready = if self.live { Ok(()) } else { s.read(ptp::GET_OBJECT_INFO, &[LIVE_VIEW]).map(|_| ()) };
        let data = ready.and_then(|()| s.read(ptp::GET_OBJECT, &[LIVE_VIEW]));
        self.live = data.is_ok();
        match data {
            Ok(data) => Ok(records::picture(&data).map(<[u8]>::to_vec)),
            // Not started yet, interrupted by a capture, or asked too often.
            Err(PtpError::Refused { code: rc::DEVICE_BUSY | nrc::INVALID_OBJECT | nrc::ACCESS_DENIED, .. }) => {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    fn capture(&mut self, s: &mut Session) -> Result<Vec<u8>, PtpError> {
        if let Some(connected_at) = self.connected_at {
            std::thread::sleep(WARM_UP.saturating_sub(connected_at.elapsed()));
        }
        discard(s)?;
        // The photographer may have changed them on the camera.
        try_set(s, prop::DRIVE_MODE, DRIVE_SINGLE)?;
        try_set(s, prop::FILE_FORMAT, values::JPEG)?;
        let all = read_all(s)?;
        // The shutter button does nothing there.
        if all.current(prop::EXPOSURE_MODE).is_some_and(values::is_movie_mode) {
            return Err(PtpError::Other("the camera is in a movie mode, which cannot take pictures".into()));
        }
        let speed = all.current(prop::SHUTTER);
        // The camera would wait for the button to end the exposure.
        if speed == Some(values::BULB) {
            return Err(PtpError::Other("choose a shutter speed other than Bulb".into()));
        }

        release_shutter(s)?;
        // Twice the exposure: a dark frame of the same length may follow.
        let exposure = speed.and_then(values::seconds).unwrap_or(LONGEST_EXPOSURE);
        let deadline = Instant::now() + PROCESSING_TIMEOUT + Duration::from_secs_f64(exposure * 2.0);
        while Instant::now() < deadline {
            if !pictures_waiting(&read_all(s)?) {
                std::thread::sleep(POLL);
            } else if let Some(jpeg) = fetch(s)? {
                return Ok(jpeg);
            }
        }
        Err(PtpError::Other(
            "the camera did not take the picture: check its screen, the lens and the battery".into(),
        ))
    }
}

#[cfg(test)]
mod tests;
