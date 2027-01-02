//! Canon EOS bodies.
//!
//! The protocol is undocumented. Operations, properties and datasets come from
//! libgphoto2 and from the fake-camera simulator, which the EDSDK itself accepts
//! as a real body. In short: the camera is put in remote mode and publishes
//! everything it knows (values, accepted values, pictures to fetch) through a
//! queue of events the host has to poll.

mod records;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::driver::Driver;
use super::protocol::{op as ptp, rc, DeviceInfo, PtpError, FORMAT_JPEG};
use super::session::Session;
use crate::backends::canon_codes::{
    decode_av, decode_color_temp, decode_ev, decode_image_quality, decode_iso, decode_tv, decode_wb,
    is_jpeg_only_quality, IQ_DEFAULT_JPEG, IQ_NO_IMAGE,
};
use crate::camera::{CameraParameter, ParameterOption, ParameterType};
use records::{Event, Transfer, View};

/// EOS operations.
mod op {
    pub const GET_PARTIAL_OBJECT: u16 = 0x9107;
    pub const REMOTE_RELEASE: u16 = 0x910F;
    pub const SET_PROPERTY: u16 = 0x9110;
    pub const SET_REMOTE_MODE: u16 = 0x9114;
    pub const SET_EVENT_MODE: u16 = 0x9115;
    pub const GET_EVENT: u16 = 0x9116;
    pub const TRANSFER_COMPLETE: u16 = 0x9117;
    pub const PC_HDD_CAPACITY: u16 = 0x911A;
    pub const KEEP_DEVICE_ON: u16 = 0x911D;
    pub const REMOTE_RELEASE_ON: u16 = 0x9128;
    pub const REMOTE_RELEASE_OFF: u16 = 0x9129;
    pub const GET_VIEWFINDER_DATA: u16 = 0x9153;
    pub const ZOOM: u16 = 0x9158;
    pub const ZOOM_POSITION: u16 = 0x9159;
    pub const GET_PARTIAL_OBJECT_64: u16 = 0x9172;
}

/// EOS properties.
mod prop {
    pub const AV: u16 = 0xD101;
    pub const TV: u16 = 0xD102;
    pub const ISO: u16 = 0xD103;
    pub const EXPOSURE_COMPENSATION: u16 = 0xD104;
    pub const AE_MODE: u16 = 0xD105;
    pub const DRIVE_MODE: u16 = 0xD106;
    pub const WHITE_BALANCE: u16 = 0xD109;
    pub const COLOR_TEMPERATURE: u16 = 0xD10A;
    pub const CAPTURE_DESTINATION: u16 = 0xD11C;
    pub const IMAGE_FORMAT: u16 = 0xD120;
    pub const EVF_OUTPUT_DEVICE: u16 = 0xD1B0;
    pub const EVF_MODE: u16 = 0xD1B1;
}

/// Response: no live view frame yet.
const NOT_READY: u16 = 0xA102;

/// Capture destination bit of the computer; the others are card slots.
const DESTINATION_HOST: u32 = 4;
const DRIVE_SINGLE: u32 = 0;
const ISO_AUTO: u32 = 0;
const TV_BULB: u32 = 0x0C;
/// Status bit some bodies set in the live view output once it runs.
const EVF_RUNNING: u32 = 0x8000_0000;
/// Both stages of the shutter button: focus, then fire.
const SHUTTER_COMPLETELY: u32 = 3;
/// Parameter of the live view request, as sent by every known host.
const VIEWFINDER_REQUEST: u32 = 0x0020_0000;

/// Same limits as the EDSDK backend: the longest exposure, then its dark frame.
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(120);
const CAPTURE_POLL: Duration = Duration::from_millis(20);
/// How long a body may stay busy before a request is given up.
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);
const BUSY_TIMEOUT_SHUTTER: Duration = Duration::from_secs(5);
/// Some bodies take over a second to start the live view.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(2);
/// Frames sent for a while after a zoom request still describe the old view.
const ZOOM_SETTLING: Duration = Duration::from_secs(1);

/// What sets a family of bodies apart. To support a new one, extend this rather
/// than testing model names elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Quirks {
    remote_mode: u32,
    /// Sent once the camera is ready, when its family wants another event mode.
    late_event_mode: Option<u32>,
    /// Live view output that streams to the computer.
    evf_output: u32,
}

const EOS: Quirks = Quirks { remote_mode: 1, late_event_mode: None, evf_output: 2 };
/// EOS M bodies, and the PowerShots built on the same firmware.
const EOS_M: Quirks = Quirks { remote_mode: 0x15, late_event_mode: Some(2), evf_output: 8 };

impl Quirks {
    /// From the findings of libgphoto2 on real bodies.
    fn of(model: &str) -> Self {
        let model = model.strip_prefix("Canon ").unwrap_or(model);
        match model {
            // M bodies that behave like any other EOS.
            "EOS M6 Mark II" | "EOS M50m2" | "EOS M50 Mark II" => EOS,
            "PowerShot SX540 HS" | "PowerShot G5 X" => Quirks { remote_mode: 0x11, ..EOS_M },
            m if m.starts_with("EOS M") => EOS_M,
            m if m.starts_with("PowerShot SX") || m.starts_with("PowerShot G") => EOS_M,
            _ => EOS,
        }
    }
}

pub fn driver(info: &DeviceInfo) -> Option<Box<dyn Driver>> {
    // Compacts that speak another dialect, or none, lack these.
    let required = [op::SET_REMOTE_MODE, op::SET_EVENT_MODE, op::GET_EVENT, op::SET_PROPERTY];
    required.iter().all(|o| info.supports(*o)).then(|| {
        Box::new(Canon { quirks: Quirks::of(&info.model), ..Canon::default() }) as Box<dyn Driver>
    })
}

/// A parameter whose options are property codes.
struct Choice {
    param_type: ParameterType,
    prop: u16,
    /// Ordered values (`RangeSelect`), rather than unrelated ones (`Select`).
    ordered: bool,
    label: fn(i32) -> String,
    keep: fn(u32) -> bool,
}

const fn choice(param_type: ParameterType, prop: u16, ordered: bool, label: fn(i32) -> String) -> Choice {
    Choice { param_type, prop, ordered, label, keep: |_| true }
}

const CHOICES: &[Choice] = &[
    choice(ParameterType::Aperture, prop::AV, true, decode_av),
    choice(ParameterType::ExposureCompensation, prop::EXPOSURE_COMPENSATION, true, decode_ev),
    // Captures are JPEG only.
    Choice {
        keep: |code| is_jpeg_only_quality(code as i32),
        ..choice(ParameterType::ImageQuality, prop::IMAGE_FORMAT, false, decode_image_quality)
    },
    choice(ParameterType::WhiteBalance, prop::WHITE_BALANCE, false, decode_wb),
    choice(ParameterType::ColorTemperature, prop::COLOR_TEMPERATURE, false, decode_color_temp),
    Choice {
        keep: |code| code != TV_BULB,
        ..choice(ParameterType::ShutterSpeed, prop::TV, true, decode_tv)
    },
    Choice { keep: |code| code != ISO_AUTO, ..choice(ParameterType::Iso, prop::ISO, true, decode_iso) },
];

/// API values are the signed codes of the EDSDK backend.
fn api_value(code: u32) -> String {
    (code as i32).to_string()
}

fn parse_value(value: &str) -> Result<u32, PtpError> {
    value.parse::<i32>().map(|v| v as u32).map_err(|_| PtpError::Other(format!("invalid value: {value}")))
}

/// Magnifications of the EDSDK. No body has them all, and none says which.
const ZOOMS: [(u32, &str); 5] = [(1, "Fit"), (5, "5x"), (6, "6x"), (10, "10x"), (15, "15x")];

impl View {
    /// Largest position of the magnified area along a side of the sensor. The
    /// whole picture has none: 5x is assumed, the first step of most bodies.
    fn limit(&self, side: u32) -> u32 {
        side - side / if self.zoom > 1 { self.zoom } else { 5 }
    }
}

/// Why the shutter did not fire: low byte of the `EDS_ERR_TAKE_PICTURE_*` codes.
fn shutter_error(reason: u32) -> PtpError {
    let text = match reason {
        0x1 => "autofocus failed",
        0x3 => "the mirror is up",
        0x4 => "the sensor is being cleaned",
        0x5 => "silent operations are in progress",
        0x6 => "there is no card",
        0x7 => "the card is full or unusable",
        0x8 => "the card is write-protected",
        0xA => "the flash is charging",
        0xB => "there is no lens",
        0xC | 0xE => "the camera is in movie mode",
        0xF => "the lens is retracted",
        _ => return PtpError::Other(format!("the camera did not take the picture (reason {reason:#x})")),
    };
    PtpError::Other(format!("the camera did not take the picture: {text}"))
}

#[derive(Debug, Default)]
struct Property {
    current: u32,
    options: Vec<u32>,
}

struct Canon {
    quirks: Quirks,
    /// Mirror of the camera, maintained from its events.
    properties: HashMap<u16, Property>,
    /// Pictures the camera wants fetched.
    transfers: Vec<Transfer>,
    shutting_down: bool,
    view: Option<View>,
    zoomed_at: Option<Instant>,
}

impl Default for Canon {
    fn default() -> Self {
        Self {
            quirks: EOS,
            properties: HashMap::new(),
            transfers: Vec::new(),
            shutting_down: false,
            view: None,
            zoomed_at: None,
        }
    }
}

impl Canon {
    fn current(&self, prop: u16) -> Option<u32> {
        self.properties.get(&prop).map(|p| p.current)
    }

    fn options(&self, prop: u16) -> &[u32] {
        self.properties.get(&prop).map_or(&[], |p| &p.options)
    }

    fn apply(&mut self, event: Event) {
        match event {
            Event::Value { prop, value } => self.properties.entry(prop).or_default().current = value,
            Event::Options { prop, options } => self.properties.entry(prop).or_default().options = options,
            Event::Transfer(t) => self.transfers.push(t),
            Event::WillShutDown => self.shutting_down = true,
            Event::Other => {}
        }
    }

    /// Empties the event queue of the camera.
    fn sync(&mut self, s: &mut Session) -> Result<(), PtpError> {
        // Bounded: a body that never stops talking must not hold the thread.
        for _ in 0..50 {
            let data = s.retry_busy(BUSY_TIMEOUT, |s| s.read(op::GET_EVENT, &[]))?;
            let events = records::events(&data);
            if events.is_empty() {
                break;
            }
            events.into_iter().for_each(|e| self.apply(e));
        }
        Ok(())
    }

    /// Takes remote control, upon which the camera describes its whole state.
    fn start(&mut self, s: &mut Session) -> Result<(), PtpError> {
        let mode = self.quirks.remote_mode;
        s.retry_busy(BUSY_TIMEOUT, |s| s.command(op::SET_REMOTE_MODE, &[mode]))?;
        s.retry_busy(BUSY_TIMEOUT, |s| s.command(op::SET_EVENT_MODE, &[1]))?;
        // The description may come a little late on a fast host.
        for _ in 0..10 {
            self.sync(s)?;
            if self.is_described() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    fn is_described(&self) -> bool {
        self.properties.contains_key(&prop::AE_MODE)
    }

    /// Changes a property, and learns what the change entails.
    fn set(&mut self, s: &mut Session, prop: u16, code: u32) -> Result<(), PtpError> {
        // Bodies may answer "busy" to a value that is already the current one.
        if self.current(prop) == Some(code) {
            return Ok(());
        }
        let data = records::set_property(prop, code);
        s.retry_busy(BUSY_TIMEOUT, |s| s.write(op::SET_PROPERTY, &[], &data))?;
        self.properties.entry(prop).or_default().current = code;
        self.sync(s)
    }

    /// Same as [`set`](Self::set) for a preparation step the session can do
    /// without.
    fn try_set(&mut self, s: &mut Session, prop: u16, code: u32) -> Result<(), PtpError> {
        if !self.properties.contains_key(&prop) {
            return Ok(());
        }
        match self.set(s, prop, code) {
            Err(e @ PtpError::Transport(_)) => Err(e),
            Err(e) => {
                eprintln!("[ptp] {}: cannot set {prop:#06x} to {code:#x}: {e}", s.info.model);
                Ok(())
            }
            Ok(()) => Ok(()),
        }
    }

    /// Leaves RAW, cRAW and HEIF modes, which captures cannot return.
    fn force_jpeg(&mut self, s: &mut Session) -> Result<(), PtpError> {
        let Some(current) = self.current(prop::IMAGE_FORMAT) else { return Ok(()) };
        if is_jpeg_only_quality(current as i32) {
            return Ok(());
        }
        let options: Vec<u32> = self.options(prop::IMAGE_FORMAT).to_vec();
        // The JPEG half of a RAW+JPEG mode, else the best quality, else any.
        let wanted = [current << 16 | IQ_NO_IMAGE, IQ_DEFAULT_JPEG as u32];
        let jpeg = |code: &u32| is_jpeg_only_quality(*code as i32);
        let target = wanted
            .into_iter()
            .filter(jpeg)
            .find(|code| options.contains(code))
            .or_else(|| options.iter().copied().find(jpeg));
        match target {
            Some(code) => self.try_set(s, prop::IMAGE_FORMAT, code),
            None => Ok(()),
        }
    }

    /// Sends the live view to the computer, or stops. The other outputs (the
    /// screen of the camera) are left alone.
    fn stream(&mut self, s: &mut Session, on: bool) -> Result<(), PtpError> {
        let outputs = self.current(prop::EVF_OUTPUT_DEVICE).unwrap_or(0) & !EVF_RUNNING;
        let ours = self.quirks.evf_output;
        self.try_set(s, prop::EVF_OUTPUT_DEVICE, if on { outputs | ours } else { outputs & !ours })
    }

    /// Presses the shutter button all the way, then releases it.
    fn press_shutter(&mut self, s: &mut Session) -> Result<(), PtpError> {
        let params = if s.supports(op::REMOTE_RELEASE_ON) {
            let pressed = s.retry_busy(BUSY_TIMEOUT_SHUTTER, |s| {
                s.command(op::REMOTE_RELEASE_ON, &[SHUTTER_COMPLETELY, 0])
            });
            // Whatever the outcome, or the button stays down.
            let released = s.command(op::REMOTE_RELEASE_OFF, &[SHUTTER_COMPLETELY]);
            let params = pressed?;
            released?;
            params
        } else if s.supports(op::REMOTE_RELEASE) {
            s.retry_busy(BUSY_TIMEOUT_SHUTTER, |s| s.command(op::REMOTE_RELEASE, &[]))?
        } else {
            return Err(PtpError::NotSupported);
        };
        match params.first() {
            None | Some(0) => Ok(()),
            Some(reason) => Err(shutter_error(*reason)),
        }
    }

    /// Lets the camera free the memory of a picture.
    fn release_picture(&self, s: &mut Session, t: &Transfer) -> Result<(), PtpError> {
        s.command(op::TRANSFER_COMPLETE, &[t.handle]).map(|_| ())
    }

    fn fetch(&self, s: &mut Session, t: &Transfer) -> Result<Vec<u8>, PtpError> {
        let data = if t.wide && s.supports(op::GET_PARTIAL_OBJECT_64) {
            s.download(t.size, |s, offset, length| {
                let params = [t.handle, offset as u32, length, (offset >> 32) as u32];
                s.read(op::GET_PARTIAL_OBJECT_64, &params)
            })
        } else {
            let vendor = s.supports(op::GET_PARTIAL_OBJECT);
            let operation = if vendor { op::GET_PARTIAL_OBJECT } else { ptp::GET_PARTIAL_OBJECT };
            s.download(t.size, |s, offset, length| s.read(operation, &[t.handle, offset as u32, length]))
        };
        // Also after a failure, or the camera keeps waiting for the computer.
        let released = self.release_picture(s, t);
        let data = data?;
        released?;
        Ok(data)
    }

    fn zoom(&mut self, s: &mut Session, zoom: u32) -> Result<(), PtpError> {
        if !ZOOMS.iter().any(|(z, _)| *z == zoom) {
            return Err(PtpError::Other(format!("invalid zoom: {zoom}")));
        }
        s.retry_busy(BUSY_TIMEOUT, |s| s.command(op::ZOOM, &[zoom]))?;
        self.zoomed_at = Some(Instant::now());
        let Some(view) = &mut self.view else { return Ok(()) };
        view.zoom = zoom;
        if zoom > 1 {
            let centered = View { x: view.limit(view.width) / 2, y: view.limit(view.height) / 2, ..*view };
            self.move_view(s, centered)?;
        }
        Ok(())
    }

    fn move_view(&mut self, s: &mut Session, view: View) -> Result<(), PtpError> {
        s.retry_busy(BUSY_TIMEOUT, |s| s.command(op::ZOOM_POSITION, &[view.x, view.y]))?;
        self.zoomed_at = Some(Instant::now());
        self.view = Some(view);
        Ok(())
    }

    fn has_live_view(&self, s: &Session) -> bool {
        s.supports(op::GET_VIEWFINDER_DATA) && self.properties.contains_key(&prop::EVF_OUTPUT_DEVICE)
    }

    fn view_parameters(&self, view: &View) -> Vec<CameraParameter> {
        let option = |(zoom, label): &(u32, &str)| ParameterOption {
            label: label.to_string(),
            value: zoom.to_string(),
        };
        let axis = |param_type, current: u32, side: u32| CameraParameter::Range {
            param_type,
            current: current as i32,
            min: 0,
            max: view.limit(side) as i32,
            step: 1,
            disabled: view.zoom == 1,
        };
        vec![
            CameraParameter::Select {
                param_type: ParameterType::LiveViewZoom,
                current: view.zoom.to_string(),
                options: ZOOMS.iter().map(option).collect(),
                disabled: false,
            },
            axis(ParameterType::LiveViewPan, view.x, view.width),
            axis(ParameterType::LiveViewTilt, view.y, view.height),
        ]
    }
}

impl Driver for Canon {
    fn open(&mut self, s: &mut Session) -> Result<(), PtpError> {
        self.start(s)?;
        if !self.is_described() {
            // A program that was killed left the camera in remote mode, in which
            // it only reports changes. Leave that mode to enter it again.
            let _ = s.command(op::SET_EVENT_MODE, &[0]);
            let _ = s.command(op::SET_REMOTE_MODE, &[0]);
            self.start(s)?;
        }
        if let Some(mode) = self.quirks.late_event_mode {
            s.command(op::SET_EVENT_MODE, &[mode])?;
        }

        // Stop motion takes one picture at a time, sent to the computer.
        self.try_set(s, prop::DRIVE_MODE, DRIVE_SINGLE)?;
        self.try_set(s, prop::CAPTURE_DESTINATION, DESTINATION_HOST)?;
        if s.supports(op::PC_HDD_CAPACITY) {
            // Free clusters, cluster size, reset: the camera refuses to shoot to a
            // computer it believes is full.
            s.command(op::PC_HDD_CAPACITY, &[0x0FFF_FFFF, 0x1000, 1])?;
        }
        self.force_jpeg(s)?;

        if self.has_live_view(s) {
            // Only a change starts the stream, so stop one left by another session.
            self.stream(s, false)?;
            self.try_set(s, prop::EVF_MODE, 1)?;
            self.stream(s, true)?;
            // The first frame tells what the zoom parameters apply to.
            let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
            while self.live_view_frame(s)?.is_none() && Instant::now() < deadline {
                std::thread::sleep(CAPTURE_POLL);
            }
        }
        Ok(())
    }

    fn close(&mut self, s: &mut Session) {
        // Best effort throughout: the camera may be half-prepared, or gone.
        for t in std::mem::take(&mut self.transfers) {
            let _ = self.release_picture(s, &t);
        }
        if self.has_live_view(s) {
            let _ = self.stream(s, false);
        }
        // Back to a card, or the camera alone would have nowhere to record.
        let card = self.options(prop::CAPTURE_DESTINATION).iter().copied().find(|d| d & DESTINATION_HOST == 0);
        if let Some(card) = card {
            let _ = self.try_set(s, prop::CAPTURE_DESTINATION, card);
        }
        let _ = s.command(op::SET_REMOTE_MODE, &[0]);
        let _ = s.command(op::SET_EVENT_MODE, &[0]);
    }

    fn poll(&mut self, s: &mut Session) -> Result<(), PtpError> {
        self.sync(s)?;
        if std::mem::take(&mut self.shutting_down) {
            self.keep_alive(s)?;
        }
        Ok(())
    }

    fn keep_alive(&mut self, s: &mut Session) -> Result<(), PtpError> {
        if s.supports(op::KEEP_DEVICE_ON) {
            s.command(op::KEEP_DEVICE_ON, &[])?;
        }
        Ok(())
    }

    fn parameters(&mut self, s: &mut Session) -> Result<Vec<CameraParameter>, PtpError> {
        self.sync(s)?;
        let mut parameters = Vec::new();
        for c in CHOICES {
            // No option: the exposure mode, or the camera, decides by itself.
            let Some(property) = self.properties.get(&c.prop) else { continue };
            let options: Vec<ParameterOption> = property
                .options
                .iter()
                .filter(|code| (c.keep)(**code))
                .map(|code| ParameterOption { label: (c.label)(*code as i32), value: api_value(*code) })
                .collect();
            let Some(first) = options.first() else { continue };
            let (param_type, mut current, mut disabled) = (c.param_type, api_value(property.current), false);

            if c.prop == prop::ISO {
                let auto = property.current == ISO_AUTO;
                if property.options.contains(&ISO_AUTO) {
                    parameters.push(CameraParameter::Boolean {
                        param_type: ParameterType::IsoAuto,
                        current: auto,
                        disabled: false,
                    });
                }
                if auto {
                    (current, disabled) = (first.value.clone(), true);
                }
            }
            parameters.push(if c.ordered {
                CameraParameter::RangeSelect { param_type, current, options, disabled }
            } else {
                CameraParameter::Select { param_type, current, options, disabled }
            });
        }

        if self.has_live_view(s) && s.supports(op::ZOOM) {
            if let Some(view) = &self.view {
                parameters.extend(self.view_parameters(view));
            }
        }
        Ok(parameters)
    }

    fn set_parameter(
        &mut self,
        s: &mut Session,
        param_type: ParameterType,
        value: &str,
    ) -> Result<(), PtpError> {
        match param_type {
            ParameterType::IsoAuto => {
                let auto = value == "true";
                if auto == (self.current(prop::ISO) == Some(ISO_AUTO)) {
                    return Ok(());
                }
                let code = self.options(prop::ISO).iter().copied().find(|c| (*c == ISO_AUTO) == auto);
                self.set(s, prop::ISO, code.ok_or(PtpError::NotSupported)?)
            }
            ParameterType::LiveViewZoom => self.zoom(s, parse_value(value)?),
            ParameterType::LiveViewPan | ParameterType::LiveViewTilt => {
                let mut view = self.view.ok_or_else(|| PtpError::Other("live view has not started".into()))?;
                let position = value.parse::<i32>().unwrap_or(0).max(0) as u32;
                if param_type == ParameterType::LiveViewPan {
                    view.x = position.min(view.limit(view.width));
                } else {
                    view.y = position.min(view.limit(view.height));
                }
                self.move_view(s, view)
            }
            _ => {
                let c = CHOICES.iter().find(|c| c.param_type == param_type).ok_or(PtpError::NotSupported)?;
                let code = parse_value(value)?;
                // Checked here because bodies answer "busy" to a wrong value.
                if !self.options(c.prop).contains(&code) || !(c.keep)(code) {
                    let label = (c.label)(code as i32);
                    return Err(PtpError::Other(format!("the camera does not accept {label} at the moment")));
                }
                self.set(s, c.prop, code)
            }
        }
    }

    fn live_view_frame(&mut self, s: &mut Session) -> Result<Option<Vec<u8>>, PtpError> {
        if !self.has_live_view(s) {
            return Err(PtpError::NotSupported);
        }
        let data = match s.read(op::GET_VIEWFINDER_DATA, &[VIEWFINDER_REQUEST, 0, 0]) {
            Err(e) if e.is_response(NOT_READY) || e.is_response(rc::DEVICE_BUSY) => return Ok(None),
            data => data?,
        };
        let Some(frame) = records::frame(&data) else { return Ok(None) };
        let settled = self.zoomed_at.is_none_or(|t| t.elapsed() >= ZOOM_SETTLING);
        if settled || self.view.is_none() {
            self.view = frame.view.or(self.view);
        }
        Ok(Some(frame.jpeg))
    }

    fn capture(&mut self, s: &mut Session) -> Result<Vec<u8>, PtpError> {
        // Pictures taken with the button of the camera: not the one asked for.
        self.sync(s)?;
        for t in std::mem::take(&mut self.transfers) {
            self.release_picture(s, &t)?;
        }
        // The photographer may have changed it on the camera.
        self.force_jpeg(s)?;

        self.press_shutter(s)?;
        let deadline = Instant::now() + CAPTURE_TIMEOUT;
        loop {
            self.sync(s)?;
            for t in std::mem::take(&mut self.transfers) {
                if t.format == FORMAT_JPEG {
                    return self.fetch(s, &t);
                }
                self.release_picture(s, &t)?;
            }
            if Instant::now() >= deadline {
                return Err(PtpError::Other("the camera did not deliver the picture in time".into()));
            }
            std::thread::sleep(CAPTURE_POLL);
        }
    }
}

#[cfg(test)]
mod tests;
