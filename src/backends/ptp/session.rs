//! An open PTP session: what the vendor drivers talk to.

use std::thread;
use std::time::{Duration, Instant};

use super::protocol::{op, rc, DeviceInfo, Property, PtpError};
use super::transport::{Phase, Reply, Transport};

const BUSY_RETRY_DELAY: Duration = Duration::from_millis(50);

/// Largest block asked from a camera at once. The EOS R is known to choke on
/// 5 MB requests and to be fine with 1 MB ones (libgphoto2).
const BLOCK_SIZE: u32 = 1024 * 1024;

pub struct Session {
    transport: Box<dyn Transport>,
    pub info: DeviceInfo,
}

/// Reads the identity of a camera. Needs no session, so it does not disturb it.
pub fn identify(transport: &mut dyn Transport) -> Result<DeviceInfo, PtpError> {
    let reply = transact(transport, op::GET_DEVICE_INFO, &[], Phase::Read)?;
    DeviceInfo::parse(&reply.data)
        .ok_or_else(|| PtpError::Other("the camera sent an unreadable description of itself".into()))
}

/// Runs one transaction and turns any response but OK into an error.
fn transact(
    transport: &mut dyn Transport,
    op: u16,
    params: &[u32],
    phase: Phase<'_>,
) -> Result<Reply, PtpError> {
    let reply = transport.transact(op, params, phase)?;
    match reply.code {
        rc::OK => Ok(reply),
        code => Err(PtpError::Refused { op, code }),
    }
}

impl Session {
    pub fn open(mut transport: Box<dyn Transport>) -> Result<Self, PtpError> {
        let info = identify(transport.as_mut())?;
        transport.open_session()?;
        Ok(Self { transport, info })
    }

    pub fn close(&mut self) {
        self.transport.close_session();
    }

    pub fn supports(&self, op: u16) -> bool {
        self.info.supports(op)
    }

    /// Whether the camera still answers, after a transport error.
    pub fn is_alive(&mut self) -> bool {
        identify(self.transport.as_mut()).is_ok()
    }

    /// Runs an operation without data; returns the response parameters.
    pub fn command(&mut self, op: u16, params: &[u32]) -> Result<Vec<u32>, PtpError> {
        transact(self.transport.as_mut(), op, params, Phase::None).map(|r| r.params)
    }

    /// Runs an operation by which the camera sends data.
    pub fn read(&mut self, op: u16, params: &[u32]) -> Result<Vec<u8>, PtpError> {
        transact(self.transport.as_mut(), op, params, Phase::Read).map(|r| r.data)
    }

    /// Runs an operation by which the camera receives data.
    pub fn write(&mut self, op: u16, params: &[u32], data: &[u8]) -> Result<(), PtpError> {
        transact(self.transport.as_mut(), op, params, Phase::Write(data)).map(|_| ())
    }

    /// Repeats `f` while the camera answers that it is busy, for up to `limit`.
    pub fn retry_busy<T>(
        &mut self,
        limit: Duration,
        mut f: impl FnMut(&mut Self) -> Result<T, PtpError>,
    ) -> Result<T, PtpError> {
        let deadline = Instant::now() + limit;
        loop {
            match f(self) {
                Err(e) if e.is_response(rc::DEVICE_BUSY) && Instant::now() < deadline => {
                    thread::sleep(BUSY_RETRY_DELAY);
                }
                result => return result,
            }
        }
    }

    /// Reads a standard property: value, accepted values, access. `None` when the
    /// camera does not have it.
    pub fn property(&mut self, code: u16) -> Result<Option<Property>, PtpError> {
        match self.read(op::GET_PROPERTY_DESC, &[code.into()]) {
            Ok(data) => Ok(Property::parse(&data)),
            Err(PtpError::Refused { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Downloads `size` bytes block by block. `read(session, offset, length)` runs
    /// the partial-read operation of the vendor.
    pub fn download(
        &mut self,
        size: u64,
        mut read: impl FnMut(&mut Self, u64, u32) -> Result<Vec<u8>, PtpError>,
    ) -> Result<Vec<u8>, PtpError> {
        let mut data = Vec::new();
        while (data.len() as u64) < size {
            let offset = data.len() as u64;
            let length = (size - offset).min(u64::from(BLOCK_SIZE)) as u32;
            let block = read(self, offset, length)?;
            if block.is_empty() {
                return Err(PtpError::Other(format!("the picture stopped at {offset} of {size} bytes")));
            }
            data.extend(block);
        }
        Ok(data)
    }
}
