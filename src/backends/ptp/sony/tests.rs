//! The driver against a scripted body. Real USB exchanges are covered by the
//! simulator: see `tests/ptp_simulator.rs`.

use std::cell::RefCell;
use std::rc::Rc;

use super::*;
use crate::backends::ptp::transport::{Phase, Reply, Transport};

const JPEG: [u8; 4] = [0xFF, 0xD8, 0xFF, 0xD9];
const FORMAT_RAW: u16 = 0xB101;
const AUTO: i64 = 0xFF_FFFF;

struct Prop {
    code: u16,
    data_type: u16,
    settable: bool,
    value: i64,
    options: Vec<i64>,
}

/// What a body remembers, and what the host did to it.
#[derive(Default)]
struct Body {
    operations: Vec<u16>,
    properties: Vec<Prop>,
    /// Outcome of the autofocus.
    focus: i64,
    /// Times to answer "busy" to the shutter.
    busy: u32,
    /// Formats of the files a shot produces, then those to fetch.
    shot: Vec<u16>,
    memory: Vec<u16>,
    log: Vec<(u16, Vec<u32>)>,
    buttons: Vec<(u16, u8)>,
}

impl Body {
    fn property(&mut self, code: u16) -> &mut Prop {
        self.properties.iter_mut().find(|p| p.code == code).unwrap()
    }

    fn value(&self, code: u16) -> i64 {
        self.properties.iter().find(|p| p.code == code).unwrap().value
    }

    fn with(mut self, code: u16, value: i64) -> Self {
        self.property(code).value = value;
        self
    }

    fn shoot(&mut self) {
        let shot = self.shot.clone();
        self.memory.extend(shot);
        self.count();
    }

    fn count(&mut self) {
        let waiting = self.memory.len() as i64;
        self.property(prop::PICTURES).value = if waiting == 0 { 0 } else { PICTURES_READY | waiting };
    }

    fn describe(&self) -> Vec<u8> {
        let mut out = (self.properties.len() as u64).to_le_bytes().to_vec();
        for p in &self.properties {
            out.extend([p.code, p.data_type].map(u16::to_le_bytes).concat());
            out.extend([1, if p.settable { 1 } else { 2 }]);
            out.extend([bytes(p.data_type, 0), bytes(p.data_type, p.value)].concat());
            out.push(2);
            // The first list is not the one to follow.
            out.extend([1, 0]);
            out.extend(bytes(p.data_type, 0x77));
            out.extend((p.options.len() as u16).to_le_bytes());
            p.options.iter().for_each(|o| out.extend(bytes(p.data_type, *o)));
        }
        out
    }
}

fn bytes(data_type: u16, value: i64) -> Vec<u8> {
    let size = [0, 1, 1, 2, 2, 4, 4][usize::from(data_type)];
    value.to_le_bytes()[..size].to_vec()
}

struct Link(Rc<RefCell<Body>>);

impl Transport for Link {
    fn transact(&mut self, op: u16, params: &[u32], phase: Phase<'_>) -> Result<Reply, PtpError> {
        let mut b = self.0.borrow_mut();
        b.log.push((op, params.to_vec()));
        let mut reply = Reply { code: rc::OK, ..Reply::default() };
        match op {
            ptp::GET_DEVICE_INFO => {
                reply.data = vec![0; 11]; // versions, empty description, mode
                reply.data.extend((b.operations.len() as u32).to_le_bytes());
                b.operations.iter().for_each(|o| reply.data.extend(o.to_le_bytes()));
                reply.data.extend([0; 18]); // empty lists and strings
            }
            op::GET_EXT_DEVICE_INFO => reply.data = vec![0; 10],
            op::GET_ALL_PROPERTIES => reply.data = b.describe(),
            op::SET_PROPERTY => {
                let Phase::Write(data) = phase else { panic!("no data") };
                let p = b.property(params[0] as u16);
                assert!(p.settable);
                p.value = *p.options.iter().find(|o| bytes(p.data_type, **o) == data).unwrap();
            }
            op::CONTROL => {
                let Phase::Write(data) = phase else { panic!("no data") };
                let (button, pressed) = (params[0] as u16, data == [2, 0]);
                if button == button::FULL_PRESS && pressed && b.busy > 0 {
                    b.busy -= 1;
                    reply.code = rc::DEVICE_BUSY;
                    return Ok(reply);
                }
                b.buttons.push((button, data[0]));
                match (button, pressed) {
                    (button::HALF_PRESS, true) => b.property(prop::FOCUS_INDICATION).value = b.focus,
                    (button::HALF_PRESS, false) => b.property(prop::FOCUS_INDICATION).value = 1,
                    (button::FULL_PRESS, true) => b.shoot(),
                    _ => {}
                }
            }
            ptp::GET_OBJECT_INFO if params[0] == LIVE_VIEW => reply.data = vec![0; 8],
            ptp::GET_OBJECT if params[0] == LIVE_VIEW => {
                reply.data = [&[8, 0, 0, 0, 4, 0, 0, 0][..], &JPEG, &[9; 5]].concat();
            }
            ptp::GET_OBJECT_INFO => {
                reply.data = vec![0; 4];
                reply.data.extend(b.memory[0].to_le_bytes());
            }
            ptp::GET_OBJECT => {
                b.memory.remove(0);
                b.count();
                reply.data = JPEG.to_vec();
            }
            _ => {}
        }
        Ok(reply)
    }
}

fn body() -> Body {
    let p = |code, data_type, settable, value, options: &[i64]| Prop {
        code,
        data_type,
        settable,
        value,
        options: options.to_vec(),
    };
    Body {
        operations: vec![
            op::CONNECT,
            op::GET_EXT_DEVICE_INFO,
            op::SET_PROPERTY,
            op::CONTROL,
            op::GET_ALL_PROPERTIES,
        ],
        properties: vec![
            p(prop::APERTURE, 4, false, 560, &[400, 560]),
            p(prop::EXPOSURE_COMPENSATION, 3, true, -300, &[300, 0, -300]),
            p(prop::SHUTTER, 6, true, 0x1_007D, &[values::BULB, 8 << 16 | 10, 0x1_007D]),
            p(prop::ISO, 6, true, 400, &[AUTO, 0x1000_0032, 100, 400]),
            p(prop::EXPOSURE_MODE, 6, false, 1, &[]),
            p(prop::FOCUS_MODE, 4, true, 0x8004, &[1, 2, 0x8004]),
            p(prop::FOCUS_INDICATION, 2, false, 1, &[]),
            p(prop::PICTURES, 4, false, 0, &[]),
            p(prop::DESTINATION, 4, true, 0x11, &[1, 0x10, 0x11]),
            p(prop::DRIVE_MODE, 6, true, 0x1_0002, &[1, 0x1_0002]),
            p(prop::JPEG_QUALITY, 2, true, 2, &[1, 2, 3]),
            p(prop::FILE_FORMAT, 2, true, 2, &[1, 2, 3]),
            p(prop::PRIORITY, 2, true, 0, &[0, 1]),
        ],
        focus: 2,
        shot: vec![FORMAT_JPEG as u16],
        ..Body::default()
    }
}

/// Connected long enough ago to shoot.
fn connect(body: Body) -> (Rc<RefCell<Body>>, Sony, Session) {
    let body = Rc::new(RefCell::new(body));
    let mut session = Session::open(Box::new(Link(body.clone()))).unwrap();
    assert!(driver(&session.info).is_some());
    let mut sony = Sony::default();
    sony.open(&mut session).unwrap();
    sony.connected_at = None;
    (body, sony, session)
}

#[test]
fn a_camera_in_file_transfer_mode_has_no_driver() {
    let info = DeviceInfo { operations: vec![ptp::GET_OBJECT, ptp::GET_OBJECT_INFO], model: String::new() };
    assert!(driver(&info).is_none());
}

#[test]
fn connecting_then_disconnecting_gives_the_settings_back() {
    let (body, mut sony, mut session) = connect(body());
    let values = |codes: [u16; 4]| codes.map(|c| body.borrow().value(c));
    let codes = [prop::PRIORITY, prop::DESTINATION, prop::DRIVE_MODE, prop::FILE_FORMAT];
    assert_eq!(values(codes), [1, 1, 1, values::JPEG]);
    let steps: Vec<_> = body.borrow().log.iter().filter(|(o, _)| *o == op::CONNECT).map(|c| c.1[0]).collect();
    assert_eq!(steps, [1, 2, 3]);

    sony.close(&mut session);
    assert_eq!(values(codes)[..2], [0, 0x11]);
}

#[test]
fn parameters_offer_what_can_be_set() {
    let (_, mut sony, mut session) = connect(body());
    let parameters = sony.parameters(&mut session).unwrap();
    let find = |wanted: ParameterType| {
        parameters.iter().find_map(|p| match p {
            CameraParameter::Select { param_type, current, options, .. }
            | CameraParameter::RangeSelect { param_type, current, options, .. }
                if *param_type == wanted =>
            {
                let labels: Vec<_> = options.iter().map(|o| o.label.clone()).collect();
                Some((current.clone(), labels.join(" ")))
            }
            _ => None,
        })
    };
    let list = |current: &str, labels: &str| Some((current.to_string(), labels.to_string()));
    assert_eq!(find(ParameterType::Aperture), None);
    assert_eq!(find(ParameterType::ShutterSpeed), list("65661", "0.8s 1/125"));
    assert_eq!(find(ParameterType::ExposureCompensation), list("-300", "+⅓ 0 -⅓"));
    assert_eq!(find(ParameterType::Iso), list("400", "50 100 400"));
    assert_eq!(find(ParameterType::FocusMode), list("32772", "AF-S AF-C"));
}

#[test]
fn automatic_modes_remember_what_they_replace() {
    let (body, mut sony, mut session) = connect(body());
    for (param_type, prop, automatic, manual) in [
        (ParameterType::IsoAuto, prop::ISO, AUTO, 400),
        (ParameterType::FocusAuto, prop::FOCUS_MODE, 0x8004, 1),
    ] {
        for (value, expected) in [("true", automatic), ("false", manual), ("true", automatic)] {
            sony.set_parameter(&mut session, param_type, value).unwrap();
            assert_eq!(body.borrow().value(prop), expected, "{param_type:?} {value}");
        }
    }
    // Never chosen by the user: the first one of the normal range.
    let (body, mut sony, mut session) = connect(self::body().with(prop::ISO, AUTO));
    sony.set_parameter(&mut session, ParameterType::IsoAuto, "false").unwrap();
    assert_eq!(body.borrow().value(prop::ISO), 100);
}

#[test]
fn values_the_camera_does_not_accept_are_not_sent() {
    let (body, mut sony, mut session) = connect(body());
    let writes = |b: &Body| b.log.iter().filter(|(o, _)| *o == op::SET_PROPERTY).count();
    let before = writes(&body.borrow());
    for (param_type, value) in [
        (ParameterType::Iso, "150"),
        (ParameterType::Iso, "16777215"),
        (ParameterType::Aperture, "400"),
        (ParameterType::ShutterSpeed, "0"),
        (ParameterType::ImageQuality, "4"),
        (ParameterType::LiveViewZoom, "1"),
    ] {
        assert!(sony.set_parameter(&mut session, param_type, value).is_err(), "{param_type:?}");
    }
    assert_eq!(writes(&body.borrow()), before);
}

#[test]
fn capture_returns_the_jpeg_and_leaves_nothing_behind() {
    let (body, mut sony, mut session) =
        connect(Body { shot: vec![FORMAT_RAW, FORMAT_JPEG as u16], ..body() });
    // Taken with the button of the body: not the picture asked for.
    body.borrow_mut().shoot();
    body.borrow_mut().busy = 2;
    assert_eq!(sony.capture(&mut session).unwrap(), JPEG);
    assert!(body.borrow().memory.is_empty());
    let (half, full) = (button::HALF_PRESS, button::FULL_PRESS);
    assert_eq!(body.borrow().buttons, [(half, 2), (full, 2), (full, 1), (half, 1)]);
}

#[test]
fn a_failed_autofocus_releases_the_button() {
    let (body, mut sony, mut session) = connect(Body { focus: 7, ..body() });
    let error = sony.capture(&mut session).unwrap_err().to_string();
    assert!(error.contains("autofocus failed"), "{error}");
    assert_eq!(body.borrow().buttons, [(button::HALF_PRESS, 2), (button::HALF_PRESS, 1)]);

    sony.set_parameter(&mut session, ParameterType::FocusAuto, "false").unwrap();
    sony.capture(&mut session).unwrap();
}

#[test]
fn bulb_and_movies_are_refused_up_front() {
    for (code, value, reason) in
        [(prop::SHUTTER, values::BULB, "Bulb"), (prop::EXPOSURE_MODE, 0x7_8053, "movie mode")]
    {
        let (body, mut sony, mut session) = connect(body().with(code, value));
        let error = sony.capture(&mut session).unwrap_err().to_string();
        assert!(error.contains(reason) && body.borrow().buttons.is_empty(), "{error}");
    }
}

#[test]
fn live_view_frames_are_cut_out_of_their_header() {
    let (_, mut sony, mut session) = connect(body());
    assert_eq!(sony.live_view_frame(&mut session).unwrap(), Some(JPEG.to_vec()));
}
