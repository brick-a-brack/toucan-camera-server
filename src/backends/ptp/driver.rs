//! What distinguishes one vendor from another.
//!
//! PTP standardizes the envelope (transactions, sessions, objects), but hardly
//! anything about remote control: live view, settings and shooting to the
//! computer are vendor extensions. Everything above and below is shared; a vendor
//! only implements [`Driver`], overriding what its cameras can do.
//!
//! Adding a vendor takes two steps:
//! 1. implement [`Driver`] in its own module (see `canon`);
//! 2. add a line to [`VENDORS`].

use super::protocol::{DeviceInfo, PtpError};
use super::session::Session;
use crate::camera::{CameraParameter, ParameterType};

/// Remote control of one connected camera.
///
/// Every method runs on the thread that owns the camera, so implementations need
/// no synchronization. The defaults describe a camera that can do nothing.
pub trait Driver {
    /// Puts the camera under remote control, ready to shoot and to stream.
    fn open(&mut self, session: &mut Session) -> Result<(), PtpError>;

    /// Gives the camera back to the photographer. Also called after a failed
    /// [`open`](Driver::open), so it must cope with a half-prepared camera.
    fn close(&mut self, _session: &mut Session) {}

    /// Called several times per second, whatever else is going on, to keep up
    /// with what changes on the body.
    fn poll(&mut self, _session: &mut Session) -> Result<(), PtpError> {
        Ok(())
    }

    /// Called every 30 s to prevent the camera from switching itself off.
    fn keep_alive(&mut self, _session: &mut Session) -> Result<(), PtpError> {
        Ok(())
    }

    fn parameters(&mut self, _session: &mut Session) -> Result<Vec<CameraParameter>, PtpError> {
        Ok(Vec::new())
    }

    fn set_parameter(
        &mut self,
        _session: &mut Session,
        _param_type: ParameterType,
        _value: &str,
    ) -> Result<(), PtpError> {
        Err(PtpError::NotSupported)
    }

    /// The latest live view frame as a JPEG, `None` when none is available yet.
    fn live_view_frame(&mut self, _session: &mut Session) -> Result<Option<Vec<u8>>, PtpError> {
        Err(PtpError::NotSupported)
    }

    /// Takes a picture and returns it as a JPEG.
    fn capture(&mut self, _session: &mut Session) -> Result<Vec<u8>, PtpError> {
        Err(PtpError::NotSupported)
    }
}

/// A brand this backend can drive.
pub struct Vendor {
    pub usb_id: u16,
    /// Name to show for a model, from the one in its DeviceInfo.
    pub name: fn(&str) -> String,
    /// A vendor SDK in this build already serves the brand. It takes precedence,
    /// and two drivers must not fight over the same camera.
    pub served_by_sdk: bool,
    /// Picks the driver of a model, `None` when it has no remote control.
    pub driver: fn(&DeviceInfo) -> Option<Box<dyn Driver>>,
}

const VENDORS: &[Vendor] = &[
    Vendor {
        usb_id: 0x04A9,
        name: str::to_string,
        served_by_sdk: cfg!(feature = "backend-canon"),
        driver: super::canon::driver,
    },
    Vendor {
        usb_id: 0x04B0,
        name: super::nikon::name,
        // That backend only exists on these systems.
        served_by_sdk: cfg!(all(feature = "backend-nikon-zs2", any(windows, target_os = "macos"))),
        driver: super::nikon::driver,
    },
    Vendor {
        usb_id: 0x054C,
        name: super::sony::name,
        served_by_sdk: cfg!(feature = "backend-sony"),
        driver: super::sony::driver,
    },
];

pub fn vendor(usb_id: u16) -> Option<&'static Vendor> {
    VENDORS.iter().find(|v| v.usb_id == usb_id && !v.served_by_sdk)
}
