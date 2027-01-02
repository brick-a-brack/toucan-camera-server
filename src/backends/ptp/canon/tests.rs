//! The driver against a scripted body. Real USB exchanges are covered by the
//! simulator: see `tests/ptp_simulator.rs`.

use std::cell::RefCell;
use std::rc::Rc;

use super::*;
use crate::backends::ptp::transport::{Phase, Reply, Transport};

const JPEG: [u8; 4] = [0xFF, 0xD8, 0xFF, 0xD9];
const RAW_AND_JPEG: u32 = 0x0064_0013;
const RAW: u32 = 0x0064_FF0F;
const JPEG_FINE: u32 = 0x0013_FF0F;

/// What a body remembers, and what the host did to it.
#[derive(Default)]
struct Body {
    operations: Vec<u16>,
    /// Describes its state only when remote mode is entered, like a real one.
    remote: bool,
    /// (property, value, accepted values)
    properties: Vec<(u16, u32, Vec<u32>)>,
    events: Vec<u8>,
    /// Response parameter of the shutter.
    refusal: u32,
    /// Times to answer "busy" to the shutter.
    busy: u32,
    /// Formats of the files a shot produces.
    shot: Vec<u32>,
    log: Vec<(u16, Vec<u32>)>,
}

fn words(w: &[u32]) -> Vec<u8> {
    w.iter().flat_map(|w| w.to_le_bytes()).collect()
}

impl Body {
    fn push(&mut self, kind: u32, body: &[u8]) {
        self.events.extend(words(&[body.len() as u32 + 8, kind]));
        self.events.extend(body);
    }

    fn describe(&mut self) {
        for (prop, value, options) in self.properties.clone() {
            // A property dataset is that of its value, once the size is removed.
            let value = records::set_property(prop, value);
            self.push(0xC189, &value[4..]);
            let mut list = words(&[prop.into(), 3, options.len() as u32]);
            for o in options {
                list.extend(&records::set_property(prop, o)[8..]);
            }
            self.push(0xC18A, &list);
        }
    }

    fn value(&self, prop: u16) -> u32 {
        self.properties.iter().find(|p| p.0 == prop).unwrap().1
    }

    fn set(&mut self, data: &[u8]) {
        let prop = u16::from_le_bytes([data[4], data[5]]);
        let property = self.properties.iter_mut().find(|p| p.0 == prop).unwrap();
        let value = [RAW_AND_JPEG, RAW, JPEG_FINE]
            .into_iter()
            .find(|v| prop == prop::IMAGE_FORMAT && records::set_property(prop, *v) == data)
            .unwrap_or_else(|| u32::from_le_bytes(data[8..12].try_into().unwrap()));
        property.1 = value;
    }

    fn count(&self, op: u16) -> usize {
        self.log.iter().filter(|(o, _)| *o == op).count()
    }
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
            op::SET_REMOTE_MODE => {
                if params[0] != 0 && !b.remote {
                    b.describe();
                }
                b.remote = params[0] != 0;
            }
            op::GET_EVENT => {
                reply.data = std::mem::take(&mut b.events);
                reply.data.extend(words(&[8, 0]));
            }
            op::SET_PROPERTY => {
                let Phase::Write(data) = phase else { panic!("no data") };
                b.set(data);
            }
            op::REMOTE_RELEASE_ON if b.busy > 0 => {
                b.busy -= 1;
                reply.code = rc::DEVICE_BUSY;
            }
            op::REMOTE_RELEASE_ON => {
                reply.params = vec![b.refusal];
                if b.refusal == 0 {
                    for (n, format) in b.shot.clone().into_iter().enumerate() {
                        b.push(0xC186, &words(&[n as u32 + 1, format, 0, JPEG.len() as u32]));
                    }
                }
            }
            op::GET_PARTIAL_OBJECT => {
                let (from, length) = (params[1] as usize, params[2] as usize);
                reply.data = JPEG[from..from + length].to_vec();
            }
            _ => {}
        }
        Ok(reply)
    }
}

fn body() -> Body {
    Body {
        operations: vec![
            op::SET_REMOTE_MODE,
            op::SET_EVENT_MODE,
            op::GET_EVENT,
            op::SET_PROPERTY,
            op::REMOTE_RELEASE_ON,
            op::GET_PARTIAL_OBJECT,
        ],
        properties: vec![
            (prop::AE_MODE, 3, vec![]),
            (prop::TV, 0x70, vec![TV_BULB, 0x68, 0x70]),
            (prop::ISO, 0x58, vec![ISO_AUTO, 0x48, 0x58]),
            (prop::EXPOSURE_COMPENSATION, 0, vec![]),
            (prop::CAPTURE_DESTINATION, 2, vec![2, 4, 6]),
            (prop::IMAGE_FORMAT, JPEG_FINE, vec![RAW, RAW_AND_JPEG, JPEG_FINE]),
        ],
        shot: vec![FORMAT_JPEG],
        ..Body::default()
    }
}

fn connect(body: Body) -> (Rc<RefCell<Body>>, Box<dyn Driver>, Session) {
    let body = Rc::new(RefCell::new(body));
    let mut session = Session::open(Box::new(Link(body.clone()))).unwrap();
    let mut driver = driver(&session.info).expect("a supported body");
    driver.open(&mut session).unwrap();
    (body, driver, session)
}

#[test]
fn a_camera_without_remote_control_has_no_driver() {
    assert!(driver(&DeviceInfo { operations: vec![0x1001, 0x101B], model: "Canon IXUS".into() }).is_none());
}

#[test]
fn quirks_follow_the_model() {
    for m in ["Canon EOS 600D", "Canon EOS R5", "Canon EOS M6 Mark II"] {
        assert_eq!(Quirks::of(m), EOS, "{m}");
    }
    for m in ["Canon EOS M50", "Canon EOS M", "Canon PowerShot SX70 HS"] {
        assert_eq!(Quirks::of(m), EOS_M, "{m}");
    }
    assert_eq!(Quirks::of("Canon PowerShot G5 X").remote_mode, 0x11);
}

#[test]
fn connecting_then_disconnecting_restores_the_card() {
    let (body, mut driver, mut session) = connect(body());
    assert_eq!(body.borrow().value(prop::CAPTURE_DESTINATION), DESTINATION_HOST);
    driver.close(&mut session);
    assert_eq!(body.borrow().value(prop::CAPTURE_DESTINATION), 2);
    assert!(!body.borrow().remote);
}

#[test]
fn a_body_left_in_remote_mode_is_taken_over() {
    let (_, mut driver, mut session) = connect(Body { remote: true, ..body() });
    assert!(!driver.parameters(&mut session).unwrap().is_empty());
}

#[test]
fn raw_modes_are_left_at_connection() {
    for quality in [RAW, RAW_AND_JPEG] {
        let mut body = body();
        body.properties.last_mut().unwrap().1 = quality;
        let (body, ..) = connect(body);
        assert_eq!(body.borrow().value(prop::IMAGE_FORMAT), JPEG_FINE);
    }
}

#[test]
fn parameters_offer_what_can_be_set() {
    let (_, mut driver, mut session) = connect(body());
    let options = |p: &CameraParameter| match p {
        CameraParameter::RangeSelect { param_type, options, .. }
        | CameraParameter::Select { param_type, options, .. } => {
            Some((*param_type, options.iter().map(|o| o.label.clone()).collect::<Vec<_>>()))
        }
        _ => None,
    };
    let listed: Vec<_> = driver.parameters(&mut session).unwrap().iter().filter_map(options).collect();
    // No exposure compensation (nothing accepted), no bulb, no RAW, no ISO auto.
    assert_eq!(
        listed,
        [
            (ParameterType::ImageQuality, vec!["L JPEG Fine".to_string()]),
            (ParameterType::ShutterSpeed, vec!["1/60".into(), "1/125".into()]),
            (ParameterType::Iso, vec!["100".into(), "400".into()]),
        ]
    );
}

#[test]
fn iso_auto_is_a_switch() {
    let (body, mut driver, mut session) = connect(body());
    driver.set_parameter(&mut session, ParameterType::IsoAuto, "true").unwrap();
    assert_eq!(body.borrow().value(prop::ISO), ISO_AUTO);
    let parameters = driver.parameters(&mut session).unwrap();
    assert!(parameters.iter().any(|p| matches!(
        p,
        CameraParameter::RangeSelect { param_type: ParameterType::Iso, disabled: true, .. }
    )));
    driver.set_parameter(&mut session, ParameterType::IsoAuto, "false").unwrap();
    assert_eq!(body.borrow().value(prop::ISO), 0x48);
}

#[test]
fn values_the_camera_does_not_list_are_not_sent() {
    let (body, mut driver, mut session) = connect(body());
    let sent = body.borrow().count(op::SET_PROPERTY);
    for value in ["12", "1", "fast"] {
        assert!(driver.set_parameter(&mut session, ParameterType::ShutterSpeed, value).is_err());
    }
    assert_eq!(body.borrow().count(op::SET_PROPERTY), sent);
}

#[test]
fn capture_returns_the_jpeg_and_frees_every_file() {
    const CR2: u32 = 0xB103;
    let (body, mut driver, mut session) = connect(Body { shot: vec![CR2, FORMAT_JPEG], ..body() });
    assert_eq!(driver.capture(&mut session).unwrap(), JPEG);
    assert_eq!(body.borrow().count(op::TRANSFER_COMPLETE), 2);
}

#[test]
fn capture_waits_for_a_busy_body() {
    let (body, mut driver, mut session) = connect(Body { busy: 2, ..body() });
    assert_eq!(driver.capture(&mut session).unwrap(), JPEG);
    assert_eq!(body.borrow().count(op::REMOTE_RELEASE_ON), 3);
}

#[test]
fn a_refused_capture_explains_why_and_releases_the_button() {
    let (body, mut driver, mut session) = connect(Body { refusal: 1, ..body() });
    let error = driver.capture(&mut session).unwrap_err().to_string();
    assert!(error.contains("autofocus failed"), "{error}");
    assert_eq!(body.borrow().count(op::REMOTE_RELEASE_OFF), 1);
}
