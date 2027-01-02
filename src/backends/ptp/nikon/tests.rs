//! The driver against a scripted body. Real USB exchanges are covered by the
//! simulator: see `tests/ptp_simulator.rs`.

use std::cell::RefCell;
use std::rc::Rc;

use super::*;
use crate::backends::ptp::transport::{Phase, Reply, Transport};

const JPEG: [u8; 4] = [0xFF, 0xD8, 0xFF, 0xD9];
const FORMAT_RAW: u16 = 0x3000;
const BULB: i64 = 0xFFFF_FFFF;

/// What a body remembers, and what the host did to it.
#[derive(Default)]
struct Body {
    operations: Vec<u16>,
    /// (property, data type, settable, value, accepted values)
    properties: Vec<(u16, u16, bool, i64, Vec<i64>)>,
    /// Whether there is a live view, and why there cannot be.
    live: bool,
    obstacle: bool,
    /// Response to the autofocus, once started.
    focus: u16,
    /// Responses to the next captures, before one is accepted.
    refusals: Vec<u16>,
    /// Formats of the files a shot produces, then those in memory.
    shot: Vec<u16>,
    memory: Vec<u16>,
    events: Vec<(u16, u32)>,
    ready: u16,
    log: Vec<(u16, Vec<u32>)>,
}

impl Body {
    fn property(&mut self, code: u32) -> Option<&mut (u16, u16, bool, i64, Vec<i64>)> {
        self.properties.iter_mut().find(|p| u32::from(p.0) == code)
    }

    fn value(&self, code: u16) -> i64 {
        self.properties.iter().find(|p| p.0 == code).unwrap().3
    }

    fn with(mut self, code: u16, value: i64) -> Self {
        self.property(code.into()).unwrap().3 = value;
        self
    }

    fn calls(&self, op: u16) -> Vec<Vec<u32>> {
        self.log.iter().filter(|(o, _)| *o == op).map(|(_, p)| p.clone()).collect()
    }

    fn shoot(&mut self) {
        for format in self.shot.clone() {
            self.memory.push(format);
            self.events.push((ev::OBJECT_ADDED_IN_MEMORY, self.memory.len() as u32));
        }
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
            ptp::GET_PROPERTY_DESC => match b.property(params[0]) {
                None => reply.code = 0x200A,
                Some((code, kind, settable, value, options)) => {
                    reply.data.extend(code.to_le_bytes());
                    reply.data.extend(kind.to_le_bytes());
                    reply.data.push(u8::from(*settable));
                    reply.data.extend([bytes(*kind, 0), bytes(*kind, *value)].concat());
                    reply.data.push(2);
                    reply.data.extend((options.len() as u16).to_le_bytes());
                    options.iter().for_each(|o| reply.data.extend(bytes(*kind, *o)));
                }
            },
            ptp::SET_PROPERTY_VALUE => {
                let Phase::Write(data) = phase else { panic!("no data") };
                let p = b.property(params[0]).unwrap();
                p.3 = *p.4.iter().find(|o| bytes(p.1, **o) == data).unwrap();
            }
            op::GET_EVENT => {
                let events = std::mem::take(&mut b.events);
                reply.data.extend((events.len() as u16).to_le_bytes());
                for (code, param) in events {
                    reply.data.extend(code.to_le_bytes());
                    reply.data.extend(param.to_le_bytes());
                }
            }
            op::START_LIVE_VIEW if b.obstacle => reply.code = nrc::INVALID_STATUS,
            op::START_LIVE_VIEW => b.live = true,
            op::END_LIVE_VIEW => b.live = false,
            op::GET_LIVE_VIEW_IMAGE if !b.live => reply.code = nrc::NOT_LIVE_VIEW,
            op::GET_LIVE_VIEW_IMAGE => reply.data = [&[0; 64][..], &JPEG].concat(),
            op::AF_DRIVE => b.ready = b.focus,
            op::DEVICE_READY => reply.code = std::mem::replace(&mut b.ready, rc::OK),
            op::CAPTURE | op::CAPTURE_TO_MEMORY => match b.refusals.pop() {
                Some(code) => reply.code = code,
                None => b.shoot(),
            },
            ptp::GET_OBJECT_INFO => {
                reply.data = vec![0; 4];
                reply.data.extend(b.memory[params[0] as usize - 1].to_le_bytes());
            }
            ptp::GET_OBJECT => reply.data = JPEG.to_vec(),
            _ => {}
        }
        Ok(reply)
    }
}

fn body() -> Body {
    Body {
        operations: vec![
            ptp::GET_PROPERTY_DESC,
            ptp::SET_PROPERTY_VALUE,
            op::AF_DRIVE,
            op::CHANGE_CAMERA_MODE,
            op::DELETE_FROM_MEMORY,
            op::GET_EVENT,
            op::DEVICE_READY,
            op::START_LIVE_VIEW,
            op::GET_LIVE_VIEW_IMAGE,
            op::CAPTURE,
        ],
        properties: vec![
            (prop::IMAGE_FORMAT, 2, true, 4, vec![0, 1, 2, 3, 4, 5, 7, 12]),
            (prop::APERTURE, 4, false, 560, vec![400, 560]),
            (prop::EXPOSURE_COMPENSATION, 3, true, -333, vec![333, 0, -333]),
            (prop::SHUTTER, 6, true, 0x1_007D, vec![BULB, 0x1_003C, 0x1_007D]),
            (prop::ISO_AUTO, 2, true, 1, vec![0, 1]),
            (prop::ISO_EX, 6, true, 100, vec![100, 200]),
            (prop::LIVE_FOCUS_MODE, 2, true, 1, vec![0, 1, 4]),
            (prop::RECORDING_MEDIA, 2, true, 0, vec![0, 1, 2]),
            (prop::LIVE_VIEW_PROHIBITION, 6, false, 0, vec![]),
        ],
        shot: vec![FORMAT_JPEG as u16],
        focus: rc::OK,
        ready: rc::OK,
        ..Body::default()
    }
}

fn connect(body: Body) -> (Rc<RefCell<Body>>, Box<dyn Driver>, Session) {
    let body = Rc::new(RefCell::new(body));
    let mut session = Session::open(Box::new(Link(body.clone()))).unwrap();
    let mut driver = driver(&session.info).expect("no driver");
    driver.open(&mut session).unwrap();
    (body, driver, session)
}

#[test]
fn names_are_those_on_the_body() {
    let names = ["Z5_2", "Z 6_2", "Z6_3", "Z f", "NIKON DSC D90", "D850"].map(name);
    let wanted = ["Z5II", "Z 6II", "Z6III", "Z f", "D90", "D850"].map(|n| format!("Nikon {n}"));
    assert_eq!(names, wanted);
}

#[test]
fn a_camera_that_cannot_shoot_to_the_computer_has_no_driver() {
    let mut info = DeviceInfo { operations: body().operations, model: String::new() };
    assert!(driver(&info).is_some());
    info.operations.retain(|o| *o != op::CAPTURE);
    assert!(driver(&info).is_none());
}

#[test]
fn connecting_then_disconnecting_restores_the_card() {
    let (body, mut driver, mut session) = connect(body());
    assert_eq!(body.borrow().value(prop::RECORDING_MEDIA), MEDIA_MEMORY);
    assert!(body.borrow().live);

    driver.close(&mut session);
    assert_eq!(body.borrow().value(prop::RECORDING_MEDIA), MEDIA_CARD);
    assert!(!body.borrow().live);
    assert_eq!(body.borrow().calls(op::CHANGE_CAMERA_MODE), [[1], [0]]);
}

#[test]
fn parameters_offer_what_can_be_set() {
    let (_, mut driver, mut session) = connect(body());
    let parameters = driver.parameters(&mut session).unwrap();
    let find = |wanted: ParameterType| {
        parameters.iter().find_map(|p| match p {
            CameraParameter::Select { param_type, current, options, disabled }
            | CameraParameter::RangeSelect { param_type, current, options, disabled }
                if *param_type == wanted =>
            {
                let labels: Vec<_> = options.iter().map(|o| o.label.clone()).collect();
                Some((current.clone(), labels.join(" "), *disabled))
            }
            _ => None,
        })
    };
    let list = |current: &str, labels: &str, disabled| Some((current.into(), labels.into(), disabled));
    assert_eq!(find(ParameterType::Aperture), None);
    assert_eq!(find(ParameterType::ShutterSpeed), list("65661", "1/60 1/125", false));
    assert_eq!(find(ParameterType::ExposureCompensation), list("-333", "+⅓ 0 -⅓", false));
    assert_eq!(find(ParameterType::Iso), list("100", "100 200", true));
    assert_eq!(find(ParameterType::FocusMode), list("1", "AF-S AF-C", false));
    // Fine, shown as its better variant.
    assert_eq!(find(ParameterType::ImageQuality), list("5", "JPEG Basic JPEG Normal JPEG Fine", false));
}

#[test]
fn manual_focus_is_a_switch_that_remembers_the_mode() {
    let (body, mut driver, mut session) = connect(body());
    for (value, mode) in [("false", 4), ("false", 4), ("true", 1)] {
        driver.set_parameter(&mut session, ParameterType::FocusAuto, value).unwrap();
        assert_eq!(body.borrow().value(prop::LIVE_FOCUS_MODE), mode);
    }
}

#[test]
fn values_the_camera_does_not_accept_are_not_sent() {
    let (body, mut driver, mut session) = connect(body());
    let writes = body.borrow().calls(ptp::SET_PROPERTY_VALUE).len();
    for (param_type, value) in [
        (ParameterType::Iso, "150"),
        (ParameterType::Aperture, "400"),
        (ParameterType::ShutterSpeed, "4294967295"),
        (ParameterType::ImageQuality, "7"),
        (ParameterType::LiveViewPan, "10"),
    ] {
        assert!(driver.set_parameter(&mut session, param_type, value).is_err(), "{param_type:?}");
    }
    assert_eq!(body.borrow().calls(ptp::SET_PROPERTY_VALUE).len(), writes);
}

#[test]
fn capture_returns_the_jpeg_and_frees_every_file() {
    let (body, mut driver, mut session) =
        connect(Body { shot: vec![FORMAT_RAW, FORMAT_JPEG as u16], ..body() });
    // Taken with the button of the body: not the picture asked for.
    body.borrow_mut().shoot();
    body.borrow_mut().refusals = vec![rc::DEVICE_BUSY, nrc::INVALID_STATUS];
    assert_eq!(driver.capture(&mut session).unwrap(), JPEG);

    let body = body.borrow();
    assert_eq!(body.calls(ptp::GET_OBJECT), [[4]]);
    assert_eq!(body.calls(op::DELETE_FROM_MEMORY), [[1], [2], [3], [4]]);
    assert_eq!(body.calls(op::CAPTURE), [[WITHOUT_AF, 1]; 3]);
}

#[test]
fn raw_is_left_before_shooting() {
    let (body, mut driver, mut session) = connect(body().with(prop::IMAGE_FORMAT, 7));
    assert_eq!(body.borrow().value(prop::IMAGE_FORMAT), 5);
    body.borrow_mut().property(prop::IMAGE_FORMAT.into()).unwrap().3 = 12;
    driver.capture(&mut session).unwrap();
    assert_eq!(body.borrow().value(prop::IMAGE_FORMAT), 5);
}

#[test]
fn a_failed_capture_explains_why() {
    let error = |body: Body| {
        let (body, mut driver, mut session) = connect(body);
        let error = driver.capture(&mut session).unwrap_err().to_string();
        let attempts = body.borrow().calls(op::CAPTURE).len();
        (error, attempts)
    };
    let (text, attempts) = error(Body { focus: nrc::OUT_OF_FOCUS, ..body() });
    assert!(text.contains("autofocus failed") && attempts == 0, "{text}");
    let (text, attempts) = error(body().with(prop::SHUTTER, BULB));
    assert!(text.contains("Bulb") && attempts == 0, "{text}");
    let (text, attempts) = error(Body { refusals: vec![0x2013], ..body() });
    assert!(text.contains("no card") && attempts == 1, "{text}");
}

#[test]
fn autofocus_is_skipped_in_manual_focus() {
    let (body, mut driver, mut session) =
        connect(Body { focus: nrc::OUT_OF_FOCUS, ..body() }.with(prop::LIVE_FOCUS_MODE, 4));
    driver.capture(&mut session).unwrap();
    assert_eq!(body.borrow().calls(op::AF_DRIVE).len(), 0);
}

#[test]
fn pictures_can_be_taken_without_live_view() {
    let refusing = Body { obstacle: true, ..body() }.with(prop::LIVE_VIEW_PROHIBITION, 1 << 17);
    let (_, mut driver, mut session) = connect(refusing);
    assert_eq!(driver.capture(&mut session).unwrap(), JPEG);

    std::thread::sleep(LIVE_VIEW_RETRY);
    let error = driver.live_view_frame(&mut session).unwrap_err().to_string();
    assert!(error.contains("too hot"), "{error}");
}

#[test]
fn live_view_restarts_when_the_camera_stops_it() {
    let (body, mut driver, mut session) = connect(body());
    std::thread::sleep(LIVE_VIEW_RETRY);
    body.borrow_mut().live = false;
    assert_eq!(driver.live_view_frame(&mut session).unwrap(), None);
    assert_eq!(driver.live_view_frame(&mut session).unwrap(), Some(JPEG.to_vec()));
}
