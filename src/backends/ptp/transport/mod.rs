//! How PTP transactions reach a camera.
//!
//! - Linux / macOS (`usb`): the still-image interface is claimed and driven
//!   directly.
//! - Windows (`wpd`): the system's MTP driver owns every PTP camera, and only
//!   lets go of it if the user replaces the driver (Zadig). WPD has a documented
//!   pass-through for vendor operations, so the stock driver is used as is.

use super::protocol::PtpError;

#[cfg(not(windows))]
mod usb;
#[cfg(not(windows))]
pub use usb::{enumerate, open};

#[cfg(windows)]
mod wpd;
#[cfg(windows)]
pub use wpd::{enumerate, open};

/// A PTP device on the bus. Nothing has been sent to it yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Port {
    pub vendor_id: u16,
    /// Identifies the device for [`open`], and stable across reconnections.
    pub native_id: String,
}

/// Data phase of a transaction.
pub enum Phase<'a> {
    None,
    /// From the camera.
    Read,
    /// To the camera.
    Write(&'a [u8]),
}

#[derive(Debug, Default)]
pub struct Reply {
    pub code: u16,
    pub params: Vec<u32>,
    pub data: Vec<u8>,
}

/// A connection to one camera. Bound to the thread that opened it.
pub trait Transport {
    /// Runs one transaction. An `Err` means the link failed; a refusal by the
    /// camera is an `Ok` whose code is not OK.
    fn transact(&mut self, op: u16, params: &[u32], phase: Phase<'_>) -> Result<Reply, PtpError>;

    /// Opens the PTP session, when the system has not done so itself.
    fn open_session(&mut self) -> Result<(), PtpError> {
        Ok(())
    }

    fn close_session(&mut self) {}
}
