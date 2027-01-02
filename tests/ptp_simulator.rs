//! End-to-end test of the PTP backend against fake-camera, which plugs simulated
//! bodies into the machine: everything below the backend is real (USB, and the
//! MTP driver on Windows).
//!
//! Ignored by default, since it needs the simulator and the right to plug a
//! virtual USB device (root on Linux, usbip-win2 on Windows):
//!
//! ```text
//! FAKE_CAMERA=/path/to/fake-camera \
//!     cargo test --features backend-ptp --test ptp_simulator -- --ignored --nocapture
//! ```
//!
//! `FAKE_CAMERA_MODELS` ("EOS 600D,EOS R5") replaces the default list of bodies.
#![cfg(all(
    feature = "backend-ptp",
    not(feature = "backend-canon"),
    any(windows, target_os = "linux")
))]

use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use toucan_camera::backends::ptp::PtpBackend;
use toucan_camera::camera::{CameraBackend, CameraError, CameraParameter, DeviceId, ParameterType};

/// One body per family. Canon: classic DSLR, recent DSLR, EOS R, EOS M. Nikon: one
/// per generation of the Z series, APS-C included. Sony: an old compact, an Alpha
/// from before and after 2020, a Cinema Line body.
///
/// On Windows, the driver that comes with Sony's SDK (libusbK) takes the Sony
/// bodies it knows away from the system, and from this backend: all but the RX0 II.
const MODELS: &str = "EOS 600D,EOS 90D,EOS R5,EOS M50,Nikon Z 50,Nikon Z 6II,Nikon Z 9,Nikon Z5II,\
                      DSC-RX0M2,ILCE-7RM4,ILCE-7M4,ILME-FX3";

struct Simulator(Child);

impl Simulator {
    fn start(model: &str) -> Self {
        let program = std::env::var("FAKE_CAMERA").expect("FAKE_CAMERA is not set");
        let mut command = Command::new(program);
        command.arg(model).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
        Self(command.spawn().expect("cannot start the simulator"))
    }

    fn send(&mut self, line: &str) {
        writeln!(self.0.stdin.as_mut().unwrap(), "{line}").unwrap();
        std::thread::sleep(Duration::from_millis(500));
    }
}

impl Drop for Simulator {
    fn drop(&mut self) {
        // Unplugs the camera first, when given the time to.
        if let Some(mut stdin) = self.0.stdin.take() {
            let _ = writeln!(stdin, "quit");
        }
        std::thread::sleep(Duration::from_secs(1));
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Polls `f` until it returns something.
fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(value) = f() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn listed(backend: &PtpBackend, model: &str) -> Option<String> {
    let devices = backend.list_devices().unwrap();
    let device = devices.into_iter().find(|d| d.name.ends_with(model))?;
    Some(DeviceId::decode(&device.id).unwrap().native_id)
}

/// The type, value and accepted values of a list parameter that can be set.
fn settable(p: &CameraParameter) -> Option<(ParameterType, String, Vec<String>)> {
    match p {
        CameraParameter::Select { param_type, current, options, disabled: false }
        | CameraParameter::RangeSelect { param_type, current, options, disabled: false } => {
            Some((*param_type, current.clone(), options.iter().map(|o| o.value.clone()).collect()))
        }
        _ => None,
    }
}

fn is_sony(model: &str) -> bool {
    !model.starts_with("EOS") && !model.starts_with("Nikon")
}

fn exercise(model: &str) {
    let mut simulator = Simulator::start(model);
    let backend = PtpBackend::new();
    let id = wait_for("the camera to appear", || listed(&backend, model));

    backend.connect(&id).unwrap();
    assert!(backend.is_connected(&id));

    // The ISO cannot be chosen while the camera does it.
    let iso_is_auto = |p: &CameraParameter| {
        matches!(p, CameraParameter::Boolean { param_type: ParameterType::IsoAuto, current: true, .. })
    };
    if backend.get_parameters(&id).unwrap().iter().any(iso_is_auto) {
        backend.set_parameter(&id, ParameterType::IsoAuto, "false").unwrap();
    }

    let parameters = backend.get_parameters(&id).unwrap();
    let lists: Vec<_> = parameters.iter().filter_map(settable).collect();
    for wanted in [
        ParameterType::Aperture,
        ParameterType::ShutterSpeed,
        ParameterType::Iso,
        ParameterType::ImageQuality,
        ParameterType::WhiteBalance,
        ParameterType::LiveViewZoom,
    ] {
        // Sony bodies do not magnify the live view sent to the computer.
        if wanted == ParameterType::LiveViewZoom && is_sony(model) {
            continue;
        }
        assert!(lists.iter().any(|(t, ..)| *t == wanted), "{wanted:?} is missing");
    }
    for (param_type, current, values) in lists {
        // Frames describe the zoom with a delay, so it cannot be read back at once.
        let read_back = param_type != ParameterType::LiveViewZoom;
        for value in [values.first().unwrap(), values.last().unwrap(), &current] {
            backend.set_parameter(&id, param_type, value).unwrap();
            let after = backend.get_parameters(&id).unwrap();
            let after = after.iter().filter_map(settable).find(|(t, ..)| *t == param_type);
            assert!(!read_back || after.unwrap().1 == *value, "{param_type:?} = {value}");
        }
    }

    wait_for("a live view frame", || match backend.get_live_view_frame(&id) {
        Ok(frame) => {
            assert!(frame.starts_with(&[0xFF, 0xD8]));
            Some(())
        }
        Err(CameraError::SdkError(0xA102)) => None,
        Err(e) => panic!("live view failed: {e}"),
    });

    let jpeg = backend.capture_photo(&id).unwrap();
    assert!(jpeg.starts_with(&[0xFF, 0xD8]) && jpeg.ends_with(&[0xFF, 0xD9]));

    simulator.send("af fail");
    let error = backend.capture_photo(&id).unwrap_err().to_string();
    assert!(error.contains("autofocus"), "{error}");
    simulator.send("af ok");
    backend.capture_photo(&id).unwrap();

    backend.disconnect(&id).unwrap();
    backend.connect(&id).unwrap();
    backend.capture_photo(&id).unwrap();

    simulator.send("unplug");
    wait_for("the disconnection", || (!backend.is_connected(&id)).then_some(()));
    assert!(matches!(backend.capture_photo(&id), Err(CameraError::NotConnected)));
}

#[test]
#[ignore = "needs the fake-camera simulator"]
fn simulated_cameras_can_be_driven() {
    let models = std::env::var("FAKE_CAMERA_MODELS").unwrap_or_else(|_| MODELS.into());
    for model in models.split(',') {
        println!("{model}");
        exercise(model);
    }
}
