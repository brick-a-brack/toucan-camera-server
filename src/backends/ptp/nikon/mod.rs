//! Nikon bodies: Z series, and DSLRs that can shoot to the computer.
//!
//! Unlike Canon, Nikon builds on the standard: settings are PTP properties, each
//! describing its value, the accepted ones and whether it can be changed, so they
//! are read when needed rather than mirrored. Vendor operations add the live view
//! and captures to the memory of the camera.
//!
//! Sources: libgphoto2, which knows real bodies of both kinds, and the fake-camera
//! simulator, which Nikon's own SDK accepts as a Z body.

mod records;
mod values;

use std::time::{Duration, Instant};

use super::driver::Driver;
use super::protocol::{object_format, op as ptp, rc, DeviceInfo, Form, Property, PtpError, FORMAT_JPEG};
use super::session::Session;
use crate::camera::{CameraParameter, ParameterOption, ParameterType};
use records::View;

/// Nikon operations.
mod op {
    pub const CAPTURE_TO_MEMORY: u16 = 0x90C0;
    pub const AF_DRIVE: u16 = 0x90C1;
    pub const CHANGE_CAMERA_MODE: u16 = 0x90C2;
    pub const DELETE_FROM_MEMORY: u16 = 0x90C3;
    pub const GET_EVENT: u16 = 0x90C7;
    pub const DEVICE_READY: u16 = 0x90C8;
    pub const START_LIVE_VIEW: u16 = 0x9201;
    pub const END_LIVE_VIEW: u16 = 0x9202;
    pub const GET_LIVE_VIEW_IMAGE: u16 = 0x9203;
    pub const CHANGE_AF_AREA: u16 = 0x9205;
    pub const CAPTURE: u16 = 0x9207;
    pub const GET_EVENT_EX: u16 = 0x941C;
    pub const GET_LIVE_VIEW_IMAGE_EX: u16 = 0x9428;
}

/// Standard and Nikon properties.
mod prop {
    pub const IMAGE_FORMAT: u16 = 0x5004;
    pub const WHITE_BALANCE: u16 = 0x5005;
    pub const APERTURE: u16 = 0x5007;
    pub const FOCUS_MODE: u16 = 0x500A;
    /// 16-bit ISO, for bodies without `ISO_EX`.
    pub const ISO: u16 = 0x500F;
    pub const EXPOSURE_COMPENSATION: u16 = 0x5010;
    pub const DRIVE_MODE: u16 = 0x5013;
    pub const COLOR_TEMPERATURE: u16 = 0xD01E;
    pub const ISO_AUTO: u16 = 0xD054;
    /// Focus mode of photos on a Z, in live view on a DSLR.
    pub const LIVE_FOCUS_MODE: u16 = 0xD061;
    pub const ISO_EX: u16 = 0xD0B4;
    pub const SHUTTER: u16 = 0xD100;
    pub const RECORDING_MEDIA: u16 = 0xD10B;
    pub const LIVE_VIEW_PROHIBITION: u16 = 0xD1A4;
    pub const LIVE_VIEW_SIZE: u16 = 0xD1AC;
    /// Width of the area shown by the live view, 0 for the whole picture.
    pub const LIVE_VIEW_ZOOM: u16 = 0xD1BD;
}

/// Events.
mod ev {
    pub const OBJECT_ADDED: u16 = 0x4002;
    pub const OBJECT_ADDED_IN_MEMORY: u16 = 0xC101;
}

/// Responses.
mod nrc {
    pub const OUT_OF_FOCUS: u16 = 0xA002;
    pub const INVALID_STATUS: u16 = 0xA004;
    pub const NOT_LIVE_VIEW: u16 = 0xA00B;
    pub const BULB_RELEASE_BUSY: u16 = 0xA200;
    pub const SILENT_RELEASE_BUSY: u16 = 0xA201;
    pub const WAITING_SECOND_RELEASE: u16 = 0xA207;
}

const MEDIA_CARD: i64 = 0;
const MEDIA_MEMORY: i64 = 1;
const DRIVE_SINGLE: i64 = 1;
/// `FOCUS_MODE` of a lens or body switched to manual focus.
const FOCUS_MODE_MANUAL: i64 = 1;
/// Capture parameter: no autofocus. The only one accepted during live view.
const WITHOUT_AF: u32 = 0xFFFF_FFFF;
/// Handle of the picture in memory on bodies that do not tell it.
const PICTURE_IN_MEMORY: u32 = 0xFFFF_0001;

/// Same limit as for Canon: the longest exposure, then its dark frame.
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(120);
const CAPTURE_POLL: Duration = Duration::from_millis(20);
const AF_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a body may stay busy before a request is given up.
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);
const BUSY_TIMEOUT_SHUTTER: Duration = Duration::from_secs(5);
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(3);
/// Delay between two attempts to start the live view.
const LIVE_VIEW_RETRY: Duration = Duration::from_secs(1);
/// Frames sent for a while after a zoom request may still describe the old view.
const ZOOM_SETTLING: Duration = Duration::from_secs(1);

/// "Z 6_2" is how the camera calls a Z 6II.
pub fn name(model: &str) -> String {
    let model = model.replace("_2", "II").replace("_3", "III");
    let model = model.trim_start_matches("NIKON ").trim_start_matches("DSC ");
    format!("Nikon {model}")
}

pub fn driver(info: &DeviceInfo) -> Option<Box<dyn Driver>> {
    let all = [ptp::GET_PROPERTY_DESC, ptp::SET_PROPERTY_VALUE, op::DEVICE_READY];
    // Coolpix compacts and the first DSLRs cannot shoot to the computer.
    let any: [&[u16]; 2] = [&[op::GET_EVENT, op::GET_EVENT_EX], &[op::CAPTURE, op::CAPTURE_TO_MEMORY]];
    let supported = all.iter().all(|o| info.supports(*o))
        && any.iter().all(|ops| ops.iter().any(|o| info.supports(*o)));
    supported.then(|| Box::<Nikon>::default() as Box<dyn Driver>)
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
        label: values::aperture,
        // 0 is the only value without a lens.
        keep: |v| v > 0,
    },
    Choice {
        param_type: ParameterType::ShutterSpeed,
        prop: prop::SHUTTER,
        ordered: true,
        label: values::shutter,
        keep: |v| v < values::FIRST_SPECIAL_SHUTTER,
    },
    Choice {
        param_type: ParameterType::ExposureCompensation,
        prop: prop::EXPOSURE_COMPENSATION,
        ordered: true,
        label: values::compensation,
        keep: |_| true,
    },
    Choice {
        param_type: ParameterType::WhiteBalance,
        prop: prop::WHITE_BALANCE,
        ordered: false,
        label: values::white_balance,
        keep: |_| true,
    },
];

fn parse_value(value: &str) -> Result<i64, PtpError> {
    value.parse().map_err(|_| PtpError::Other(format!("invalid value: {value}")))
}

fn options(values: impl IntoIterator<Item = i64>, label: fn(i64) -> String) -> Vec<ParameterOption> {
    values.into_iter().map(|v| ParameterOption { label: label(v), value: v.to_string() }).collect()
}

/// Says in plain words why the camera refused to take a picture.
fn shooting_error(e: PtpError) -> PtpError {
    match &e {
        PtpError::Refused { code, .. } => match values::refusal(*code) {
            Some(reason) => PtpError::Other(format!("the camera did not take the picture: {reason}")),
            None => e,
        },
        _ => e,
    }
}

/// A picture announced by the camera.
#[derive(Debug, Clone, Copy)]
struct Picture {
    handle: u32,
    /// In the memory of the camera, which must be freed, rather than on a card.
    in_memory: bool,
}

#[derive(Default)]
struct Nikon {
    /// Pictures not handled yet.
    pictures: Vec<Picture>,
    view: Option<View>,
    zoomed_at: Option<Instant>,
    /// Last attempt to start the live view.
    started_at: Option<Instant>,
    /// Autofocus mode to return to from manual focus.
    autofocus: Option<i64>,
}

impl Nikon {
    /// Empties the event queue, of which only new pictures matter.
    fn sync(&mut self, s: &mut Session) -> Result<(), PtpError> {
        let events = if s.supports(op::GET_EVENT_EX) {
            records::events_ex(&s.retry_busy(BUSY_TIMEOUT, |s| s.read(op::GET_EVENT_EX, &[0]))?)
        } else {
            records::events(&s.retry_busy(BUSY_TIMEOUT, |s| s.read(op::GET_EVENT, &[]))?)
        };
        for event in events {
            let in_memory = match event.code {
                ev::OBJECT_ADDED_IN_MEMORY => true,
                ev::OBJECT_ADDED => false,
                _ => continue,
            };
            let handle = if event.param == 0 { PICTURE_IN_MEMORY } else { event.param };
            self.pictures.push(Picture { handle, in_memory });
        }
        Ok(())
    }

    /// Frees the memory of a picture. Bodies that do it by themselves once the
    /// picture is read refuse, which is fine.
    fn forget(&self, s: &mut Session, picture: Picture) -> Result<(), PtpError> {
        if !picture.in_memory || !s.supports(op::DELETE_FROM_MEMORY) {
            return Ok(());
        }
        match s.command(op::DELETE_FROM_MEMORY, &[picture.handle]) {
            Err(e @ PtpError::Transport(_)) => Err(e),
            _ => Ok(()),
        }
    }

    /// Forgets the pictures nobody asked for, taken with the button of the body.
    /// They would fill its memory, then prevent shooting and live view.
    fn discard(&mut self, s: &mut Session) -> Result<(), PtpError> {
        self.sync(s)?;
        std::mem::take(&mut self.pictures).into_iter().try_for_each(|p| self.forget(s, p))
    }

    fn set(&self, s: &mut Session, prop: u16, property: &Property, value: i64) -> Result<(), PtpError> {
        let data = property.encode(value);
        s.retry_busy(BUSY_TIMEOUT, |s| s.write(ptp::SET_PROPERTY_VALUE, &[prop.into()], &data))
    }

    /// Changes a property if the camera has it and lets it change: a preparation
    /// step the session can do without.
    fn try_set(&self, s: &mut Session, prop: u16, value: i64) -> Result<(), PtpError> {
        let Some(p) = s.property(prop)? else { return Ok(()) };
        if p.current == value || !p.settable || !p.accepts(value) {
            return Ok(());
        }
        match self.set(s, prop, &p, value) {
            Err(e @ PtpError::Transport(_)) => Err(e),
            Err(e) => {
                eprintln!("[ptp] {}: cannot set {prop:#06x} to {value:#x}: {e}", s.info.model);
                Ok(())
            }
            Ok(()) => Ok(()),
        }
    }

    /// Changes a property on request, explaining why it cannot be.
    fn change(
        &self,
        s: &mut Session,
        prop: u16,
        value: i64,
        label: fn(i64) -> String,
    ) -> Result<(), PtpError> {
        let p = s.property(prop)?.ok_or(PtpError::NotSupported)?;
        if !p.settable || !p.accepts(value) {
            let label = label(value);
            return Err(PtpError::Other(format!("the camera does not accept {label} at the moment")));
        }
        self.set(s, prop, &p, value)
    }

    /// Leaves RAW, RAW+JPEG and TIFF modes, which captures cannot return.
    fn force_jpeg(&self, s: &mut Session) -> Result<(), PtpError> {
        let Some(format) = s.property(prop::IMAGE_FORMAT)? else { return Ok(()) };
        if values::jpeg_quality(format.options(), format.current).is_some() {
            return Ok(());
        }
        match values::jpeg_qualities(format.options()).last() {
            Some((best, _)) => self.try_set(s, prop::IMAGE_FORMAT, *best),
            None => Ok(()),
        }
    }

    fn iso_property(&self, s: &mut Session) -> Result<Option<(u16, Property)>, PtpError> {
        for prop in [prop::ISO_EX, prop::ISO] {
            if let Some(p) = s.property(prop)? {
                return Ok(Some((prop, p)));
            }
        }
        Ok(None)
    }

    fn has_live_view(&self, s: &Session) -> bool {
        s.supports(op::START_LIVE_VIEW)
            && (s.supports(op::GET_LIVE_VIEW_IMAGE) || s.supports(op::GET_LIVE_VIEW_IMAGE_EX))
    }

    /// Asks for the live view; it takes a moment to start.
    fn start_live_view(&mut self, s: &mut Session) -> Result<(), PtpError> {
        self.started_at = Some(Instant::now());
        let started = s.command(op::START_LIVE_VIEW, &[]);
        match started {
            Err(e @ PtpError::Refused { .. }) if !e.is_response(rc::DEVICE_BUSY) => {
                let condition = s.property(prop::LIVE_VIEW_PROHIBITION)?.map_or(0, |p| p.current);
                if condition == 0 {
                    return Err(e);
                }
                let obstacle = values::live_view_obstacle(condition);
                Err(PtpError::Other(format!("the live view cannot start: {obstacle}")))
            }
            Err(e @ PtpError::Transport(_)) => Err(e),
            _ => Ok(()),
        }
    }

    fn is_manual_focus(&self, s: &mut Session) -> Result<bool, PtpError> {
        let live = s.property(prop::LIVE_FOCUS_MODE)?.is_some_and(|p| values::is_manual_focus(p.current));
        Ok(live || s.property(prop::FOCUS_MODE)?.is_some_and(|p| p.current == FOCUS_MODE_MANUAL))
    }

    /// Focuses as a half-pressed shutter button does. Separate from the capture,
    /// since bodies refuse captures with autofocus during live view.
    fn focus(&self, s: &mut Session) -> Result<(), PtpError> {
        if !s.supports(op::AF_DRIVE) || self.is_manual_focus(s)? {
            return Ok(());
        }
        let deadline = Instant::now() + AF_TIMEOUT;
        let mut outcome = s.command(op::AF_DRIVE, &[]);
        while outcome.is_ok() {
            match s.command(op::DEVICE_READY, &[]) {
                Err(e) if e.is_response(rc::DEVICE_BUSY) && Instant::now() < deadline => {
                    std::thread::sleep(CAPTURE_POLL);
                }
                Ok(_) => break,
                Err(e) => outcome = Err(e),
            }
        }
        match outcome {
            Err(e) if e.is_response(nrc::OUT_OF_FOCUS) => Err(e),
            Err(e @ PtpError::Transport(_)) => Err(e),
            // No autofocus with this lens or in this mode: shoot as is.
            _ => Ok(()),
        }
    }

    fn release_shutter(&self, s: &mut Session) -> Result<(), PtpError> {
        let deadline = Instant::now() + BUSY_TIMEOUT_SHUTTER;
        let mut params = vec![WITHOUT_AF, MEDIA_MEMORY as u32];
        loop {
            let released = if s.supports(op::CAPTURE) {
                s.command(op::CAPTURE, &params)
            } else {
                s.command(op::CAPTURE_TO_MEMORY, &[WITHOUT_AF])
            };
            match released {
                // The D3X takes the destination from RECORDING_MEDIA alone.
                Err(e) if e.is_response(rc::PARAMETER_NOT_SUPPORTED) && params.len() > 1 => params.truncate(1),
                // Some bodies answer "invalid status" instead of "busy".
                Err(e)
                    if (e.is_response(rc::DEVICE_BUSY) || e.is_response(nrc::INVALID_STATUS))
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(CAPTURE_POLL);
                }
                other => return other.map(|_| ()),
            }
        }
    }

    /// Whether the camera is done with the exposure; an error if it failed.
    fn check_exposure(&self, s: &mut Session) -> Result<(), PtpError> {
        const IN_PROGRESS: [u16; 4] = [
            rc::DEVICE_BUSY,
            nrc::BULB_RELEASE_BUSY,
            nrc::SILENT_RELEASE_BUSY,
            nrc::WAITING_SECOND_RELEASE,
        ];
        match s.command(op::DEVICE_READY, &[]) {
            Err(PtpError::Refused { code, .. }) if IN_PROGRESS.contains(&code) => Ok(()),
            other => other.map(|_| ()),
        }
    }

    /// Downloads a picture, `None` if it is not a JPEG.
    fn fetch(&self, s: &mut Session, picture: Picture) -> Result<Option<Vec<u8>>, PtpError> {
        let info = s.retry_busy(BUSY_TIMEOUT, |s| s.read(ptp::GET_OBJECT_INFO, &[picture.handle]))?;
        if object_format(&info) != Some(FORMAT_JPEG) {
            return Ok(None);
        }
        // In one piece: partial reads do not work from memory on every body.
        s.retry_busy(BUSY_TIMEOUT, |s| s.read(ptp::GET_OBJECT, &[picture.handle])).map(Some)
    }

    fn expose(&mut self, s: &mut Session) -> Result<Vec<u8>, PtpError> {
        self.release_shutter(s)?;
        let deadline = Instant::now() + CAPTURE_TIMEOUT;
        loop {
            self.check_exposure(s)?;
            self.sync(s)?;
            for picture in std::mem::take(&mut self.pictures) {
                let fetched = self.fetch(s, picture);
                self.forget(s, picture)?;
                if let Some(jpeg) = fetched? {
                    return Ok(jpeg);
                }
            }
            if Instant::now() >= deadline {
                return Err(PtpError::Other("the camera did not deliver the picture in time".into()));
            }
            std::thread::sleep(CAPTURE_POLL);
        }
    }

    fn quality_parameter(&self, s: &mut Session) -> Result<Option<CameraParameter>, PtpError> {
        let Some(format) = s.property(prop::IMAGE_FORMAT)?.filter(|p| p.settable) else { return Ok(None) };
        let qualities = values::jpeg_qualities(format.options());
        let current = values::jpeg_quality(format.options(), format.current).unwrap_or(format.current);
        let option = |(code, label): (i64, &str)| ParameterOption { label: label.into(), value: code.to_string() };
        Ok((!qualities.is_empty()).then(|| CameraParameter::Select {
            param_type: ParameterType::ImageQuality,
            current: current.to_string(),
            options: qualities.into_iter().map(option).collect(),
            disabled: false,
        }))
    }

    fn color_temperature_parameter(&self, s: &mut Session) -> Result<Option<CameraParameter>, PtpError> {
        let Some(p) = s.property(prop::COLOR_TEMPERATURE)?.filter(|p| p.settable) else { return Ok(None) };
        // DSLRs have a list of codes instead of a range in kelvins.
        let Form::Range { min, max, step } = p.form else { return Ok(None) };
        let white_balance = s.property(prop::WHITE_BALANCE)?.map(|p| p.current);
        Ok(Some(CameraParameter::Range {
            param_type: ParameterType::ColorTemperature,
            current: p.current as i32,
            min: min as i32,
            max: max as i32,
            step: step as i32,
            disabled: white_balance != Some(values::WB_COLOR_TEMPERATURE),
        }))
    }

    fn iso_parameters(&self, s: &mut Session) -> Result<Vec<CameraParameter>, PtpError> {
        let auto = s.property(prop::ISO_AUTO)?;
        let is_auto = auto.as_ref().is_some_and(|p| p.current != 0);
        let mut parameters = Vec::new();
        if auto.is_some_and(|p| p.settable) {
            parameters.push(CameraParameter::Boolean {
                param_type: ParameterType::IsoAuto,
                current: is_auto,
                disabled: false,
            });
        }
        if let Some((_, iso)) = self.iso_property(s)?.filter(|(_, p)| p.settable && !p.options().is_empty()) {
            parameters.push(CameraParameter::RangeSelect {
                param_type: ParameterType::Iso,
                current: iso.current.to_string(),
                options: options(iso.options().iter().copied(), |v| v.to_string()),
                disabled: is_auto,
            });
        }
        Ok(parameters)
    }

    /// Autofocus switch, then its mode, as in the Nikon SDK backend.
    fn focus_parameters(&mut self, s: &mut Session) -> Result<Vec<CameraParameter>, PtpError> {
        let Some(p) = s.property(prop::LIVE_FOCUS_MODE)? else { return Ok(Vec::new()) };
        let manual = values::is_manual_focus(p.current);
        if !manual {
            self.autofocus = Some(p.current);
        }
        let modes: Vec<i64> = p.options().iter().copied().filter(|m| !values::is_manual_focus(*m)).collect();
        let Some(first) = modes.first().copied() else { return Ok(Vec::new()) };
        Ok(vec![
            CameraParameter::Boolean {
                param_type: ParameterType::FocusAuto,
                current: !manual,
                disabled: !p.settable || !p.accepts(values::MANUAL_FOCUS),
            },
            CameraParameter::Select {
                param_type: ParameterType::FocusMode,
                current: self.autofocus.unwrap_or(first).to_string(),
                options: options(modes, values::focus_mode),
                disabled: manual || !p.settable,
            },
        ])
    }

    fn view_parameters(&self, s: &mut Session) -> Result<Vec<CameraParameter>, PtpError> {
        let (Some(view), Some(zoom)) = (self.view, s.property(prop::LIVE_VIEW_ZOOM)?) else {
            return Ok(Vec::new());
        };
        // From the whole picture to the smallest area.
        let mut widths = zoom.options().to_vec();
        widths.sort_by_key(|w| if *w == 0 { i64::MIN } else { -w });
        let option = |width: i64| {
            let label = if width == 0 {
                "Fit".to_string()
            } else {
                format!("{:.1}x", f64::from(view.whole.0) / width as f64)
            };
            ParameterOption { label, value: width.to_string() }
        };
        let axis = |param_type, current: u32, max: u32| CameraParameter::Range {
            param_type,
            current: current as i32,
            min: 0,
            max: max as i32,
            step: 1,
            disabled: !view.is_magnified(),
        };
        let limits = view.limits();
        let mut parameters = vec![CameraParameter::Select {
            param_type: ParameterType::LiveViewZoom,
            current: if view.is_magnified() { view.area.0.to_string() } else { "0".into() },
            options: widths.into_iter().map(option).collect(),
            disabled: false,
        }];
        if s.supports(op::CHANGE_AF_AREA) {
            parameters.push(axis(ParameterType::LiveViewPan, view.corner.0, limits.0));
            parameters.push(axis(ParameterType::LiveViewTilt, view.corner.1, limits.1));
        }
        Ok(parameters)
    }

    /// Follows what was just asked, until frames catch up.
    fn show(&mut self, view: Option<View>) {
        self.view = view;
        self.zoomed_at = Some(Instant::now());
    }

    fn move_view(&mut self, s: &mut Session, param_type: ParameterType, value: i64) -> Result<(), PtpError> {
        let view = self.view.ok_or_else(|| PtpError::Other("live view has not started".into()))?;
        let position = u32::try_from(value.max(0)).unwrap_or(u32::MAX);
        let corner = match param_type {
            ParameterType::LiveViewPan => (position, view.corner.1),
            _ => (view.corner.0, position),
        };
        // The magnified area is the one around the focus point.
        let view = view.moved(corner);
        let (x, y) = view.centre();
        s.retry_busy(BUSY_TIMEOUT, |s| s.command(op::CHANGE_AF_AREA, &[x, y]))?;
        self.show(Some(view));
        Ok(())
    }
}

impl Driver for Nikon {
    fn open(&mut self, s: &mut Session) -> Result<(), PtpError> {
        if s.supports(op::CHANGE_CAMERA_MODE) {
            // Control by the computer. Bodies that refuse work all the same.
            match s.retry_busy(BUSY_TIMEOUT, |s| s.command(op::CHANGE_CAMERA_MODE, &[1])) {
                Err(e @ PtpError::Transport(_)) => return Err(e),
                Err(e) => eprintln!("[ptp] {}: no remote mode: {e}", s.info.model),
                Ok(_) => {}
            }
        }
        // Left by a session that was not closed.
        self.discard(s)?;

        // Stop motion takes one picture at a time, sent to the computer.
        self.try_set(s, prop::RECORDING_MEDIA, MEDIA_MEMORY)?;
        self.try_set(s, prop::DRIVE_MODE, DRIVE_SINGLE)?;
        self.force_jpeg(s)?;

        if self.has_live_view(s) {
            let largest = s.property(prop::LIVE_VIEW_SIZE)?.and_then(|p| p.options().iter().copied().max());
            if let Some(largest) = largest {
                self.try_set(s, prop::LIVE_VIEW_SIZE, largest)?;
            }
            // Wait for a frame, which tells what the zoom parameters apply to.
            let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
            while Instant::now() < deadline {
                match self.live_view_frame(s) {
                    Ok(None) => std::thread::sleep(CAPTURE_POLL),
                    Ok(Some(_)) => break,
                    Err(e @ PtpError::Transport(_)) => return Err(e),
                    // Pictures can be taken without.
                    Err(e) => {
                        eprintln!("[ptp] {}: {e}", s.info.model);
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    fn close(&mut self, s: &mut Session) {
        // Best effort throughout: the camera may be half-prepared, or gone.
        if self.has_live_view(s) {
            let _ = s.command(op::END_LIVE_VIEW, &[]);
        }
        let _ = self.discard(s);
        // Back to the card, or the camera alone would have nowhere to record.
        let _ = self.try_set(s, prop::RECORDING_MEDIA, MEDIA_CARD);
        if s.supports(op::CHANGE_CAMERA_MODE) {
            let _ = s.command(op::CHANGE_CAMERA_MODE, &[0]);
        }
    }

    /// Polling is also what keeps the camera awake.
    fn poll(&mut self, s: &mut Session) -> Result<(), PtpError> {
        self.discard(s)
    }

    fn parameters(&mut self, s: &mut Session) -> Result<Vec<CameraParameter>, PtpError> {
        let mut parameters = Vec::new();
        for c in CHOICES {
            // Not settable: the exposure mode, or the camera, decides by itself.
            let Some(p) = s.property(c.prop)?.filter(|p| p.settable) else { continue };
            let options = options(p.options().iter().copied().filter(|v| (c.keep)(*v)), c.label);
            if options.is_empty() {
                continue;
            }
            let (param_type, current, disabled) = (c.param_type, p.current.to_string(), false);
            parameters.push(if c.ordered {
                CameraParameter::RangeSelect { param_type, current, options, disabled }
            } else {
                CameraParameter::Select { param_type, current, options, disabled }
            });
        }
        parameters.extend(self.color_temperature_parameter(s)?);
        parameters.extend(self.iso_parameters(s)?);
        parameters.extend(self.quality_parameter(s)?);
        parameters.extend(self.focus_parameters(s)?);
        parameters.extend(self.view_parameters(s)?);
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
                self.change(s, prop::ISO_AUTO, i64::from(value == "true"), |v| format!("ISO auto {v}"))
            }
            ParameterType::Iso => {
                let (prop, _) = self.iso_property(s)?.ok_or(PtpError::NotSupported)?;
                self.change(s, prop, parse_value(value)?, |v| format!("ISO {v}"))
            }
            ParameterType::ColorTemperature => {
                self.change(s, prop::COLOR_TEMPERATURE, parse_value(value)?, |v| format!("{v}K"))
            }
            ParameterType::ImageQuality => {
                let value = parse_value(value)?;
                let format = s.property(prop::IMAGE_FORMAT)?.ok_or(PtpError::NotSupported)?;
                if values::jpeg_quality(format.options(), value).is_none() {
                    return Err(PtpError::Other("only JPEG image qualities are supported".into()));
                }
                self.change(s, prop::IMAGE_FORMAT, value, |v| format!("image quality {v}"))
            }
            ParameterType::FocusAuto => {
                let p = s.property(prop::LIVE_FOCUS_MODE)?.ok_or(PtpError::NotSupported)?;
                let manual = values::is_manual_focus(p.current);
                if manual != (value == "true") {
                    return Ok(());
                }
                let target = if manual {
                    let first = p.options().iter().copied().find(|m| !values::is_manual_focus(*m));
                    self.autofocus.or(first).ok_or(PtpError::NotSupported)?
                } else {
                    self.autofocus = Some(p.current);
                    values::MANUAL_FOCUS
                };
                self.change(s, prop::LIVE_FOCUS_MODE, target, |v| format!("focus mode {v}"))
            }
            ParameterType::FocusMode => {
                self.change(s, prop::LIVE_FOCUS_MODE, parse_value(value)?, values::focus_mode)
            }
            ParameterType::LiveViewZoom => {
                let width = parse_value(value)?;
                self.change(s, prop::LIVE_VIEW_ZOOM, width, |v| format!("zoom {v}"))?;
                self.show(self.view.map(|v| v.magnified(width as u32)));
                Ok(())
            }
            ParameterType::LiveViewPan | ParameterType::LiveViewTilt => {
                self.move_view(s, param_type, parse_value(value)?)
            }
            _ => {
                let c = CHOICES.iter().find(|c| c.param_type == param_type).ok_or(PtpError::NotSupported)?;
                let value = parse_value(value)?;
                if !(c.keep)(value) {
                    return Err(PtpError::Other(format!("unsupported value: {value}")));
                }
                self.change(s, c.prop, value, c.label)
            }
        }
    }

    fn live_view_frame(&mut self, s: &mut Session) -> Result<Option<Vec<u8>>, PtpError> {
        if !self.has_live_view(s) {
            return Err(PtpError::NotSupported);
        }
        let extended = s.supports(op::GET_LIVE_VIEW_IMAGE_EX);
        let operation = if extended { op::GET_LIVE_VIEW_IMAGE_EX } else { op::GET_LIVE_VIEW_IMAGE };
        let data = match s.read(operation, &[]) {
            Err(e) if e.is_response(rc::DEVICE_BUSY) || e.is_response(nrc::INVALID_STATUS) => return Ok(None),
            // Not started yet, or stopped by the camera: after a while, a capture...
            Err(e) if e.is_response(nrc::NOT_LIVE_VIEW) => {
                if self.started_at.is_none_or(|t| t.elapsed() >= LIVE_VIEW_RETRY) {
                    self.start_live_view(s)?;
                }
                return Ok(None);
            }
            data => data?,
        };
        let Some(jpeg) = records::picture(&data) else { return Ok(None) };
        let settled = self.zoomed_at.is_none_or(|t| t.elapsed() >= ZOOM_SETTLING);
        if extended && (settled || self.view.is_none()) {
            self.view = records::view(&data).or(self.view);
        }
        Ok(Some(jpeg.to_vec()))
    }

    fn capture(&mut self, s: &mut Session) -> Result<Vec<u8>, PtpError> {
        self.discard(s)?;
        // The photographer may have changed it on the camera.
        self.force_jpeg(s)?;
        // The camera would wait for a second press to end the exposure.
        let shutter = s.property(prop::SHUTTER)?;
        if shutter.is_some_and(|p| p.current >= values::FIRST_SPECIAL_SHUTTER) {
            return Err(PtpError::Other("choose a shutter speed other than Bulb and Time".into()));
        }
        self.focus(s).map_err(shooting_error)?;
        self.expose(s).map_err(shooting_error)
    }
}

#[cfg(test)]
mod tests;
