//! Cameras driven over PTP, without any vendor SDK.
//!
//! ```text
//! PtpBackend     CameraBackend: lists the cameras, owns the connections
//!  └ Connection  one thread per connected camera
//!     ├ Driver   what is specific to a vendor (`canon`, `nikon`, `sony`)
//!     └ Session  PTP transactions, common to every vendor
//!        └ Transport   WPD on Windows, USB elsewhere
//! ```
//!
//! See [`driver`] to add a vendor.

mod canon;
mod connection;
mod driver;
mod nikon;
mod parameters;
mod protocol;
mod session;
mod sony;
mod transport;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::camera::{
    dedup_key, CameraBackend, CameraError, CameraParameter, DeviceId, DeviceInfo, ParameterType,
};
use connection::Connection;
use driver::Vendor;
use transport::Port;

const BACKEND_ID: &str = "ptp";

/// "No live view frame yet", which the live view route waits out.
const NOT_READY: u32 = 0x0000_A102;

/// Covers the longest operation a disconnection may have to wait for: a capture.
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(130);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Default)]
pub struct PtpBackend {
    connections: Mutex<HashMap<String, Arc<Connection>>>,
    /// Model of the cameras seen on the bus, `None` for those without a driver.
    /// Asked to the camera itself: USB names are generic ("Canon Digital Camera").
    models: Mutex<HashMap<String, Option<String>>>,
    /// Cameras that could not be identified, to log each only once.
    unreadable: Mutex<HashSet<String>>,
    /// Held while a camera is being opened or closed: never two at a time.
    lifecycle: Mutex<()>,
}

/// None of the protected data can be left inconsistent by a panic.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn supported_ports() -> Result<Vec<(Port, &'static Vendor)>, CameraError> {
    let ports = transport::enumerate()?;
    Ok(ports.into_iter().filter_map(|p| driver::vendor(p.vendor_id).map(|v| (p, v))).collect())
}

impl PtpBackend {
    pub fn new() -> Self {
        Self::default()
    }

    /// The live connection to a camera.
    fn connection(&self, native_id: &str) -> Result<Arc<Connection>, CameraError> {
        let connection = lock(&self.connections).get(native_id).cloned();
        connection.filter(|c| c.is_alive()).ok_or(CameraError::NotConnected)
    }

    /// Model of a camera, `None` if it cannot be driven or read.
    fn model(&self, port: &Port, vendor: &Vendor) -> Option<String> {
        if let Ok(connection) = self.connection(&port.native_id) {
            return Some(connection.model.clone());
        }
        if let Some(known) = lock(&self.models).get(&port.native_id) {
            return known.clone();
        }
        let _guard = lock(&self.lifecycle);
        // Connected, or identified by a concurrent listing, in the meantime.
        if let Ok(connection) = self.connection(&port.native_id) {
            return Some(connection.model.clone());
        }
        if let Some(known) = lock(&self.models).get(&port.native_id) {
            return known.clone();
        }
        let info = transport::open(&port.native_id).and_then(|mut t| session::identify(t.as_mut()));
        match info {
            Ok(info) => {
                let model = (vendor.driver)(&info).map(|_| (vendor.name)(&info.model));
                lock(&self.models).insert(port.native_id.clone(), model.clone());
                lock(&self.unreadable).remove(&port.native_id);
                model
            }
            Err(e) => {
                // Asked again at the next listing: it may only be busy.
                if lock(&self.unreadable).insert(port.native_id.clone()) {
                    eprintln!("[ptp] cannot identify camera {}: {e}", port.native_id);
                }
                None
            }
        }
    }
}

impl CameraBackend for PtpBackend {
    fn backend_id(&self) -> &str {
        BACKEND_ID
    }

    /// Above gphoto2, below the vendor SDKs.
    fn dedup_priority(&self) -> i32 {
        5
    }

    fn list_devices(&self) -> Result<Vec<DeviceInfo>, CameraError> {
        let ports = supported_ports()?;
        let present = |id: &String| ports.iter().any(|(p, _)| p.native_id == *id);
        lock(&self.models).retain(|id, _| present(id));
        lock(&self.unreadable).retain(present);

        let mut devices = Vec::with_capacity(ports.len());
        for (port, vendor) in &ports {
            let Some(name) = self.model(port, vendor) else { continue };
            devices.push(DeviceInfo {
                id: DeviceId::new(BACKEND_ID, &port.native_id).encode(),
                dedup_key: Some(dedup_key(port.vendor_id, &name)),
                connected: self.is_connected(&port.native_id),
                name,
            });
        }
        Ok(devices)
    }

    fn connect(&self, native_id: &str) -> Result<(), CameraError> {
        let _guard = lock(&self.lifecycle);
        if self.is_connected(native_id) {
            return Ok(());
        }
        lock(&self.connections).remove(native_id);
        let (port, vendor) = supported_ports()?
            .into_iter()
            .find(|(p, _)| p.native_id == native_id)
            .ok_or_else(|| CameraError::DeviceNotFound(native_id.to_string()))?;
        let connection = Connection::open(vendor, &port.native_id)?;
        lock(&self.connections).insert(port.native_id, Arc::new(connection));
        Ok(())
    }

    fn disconnect(&self, native_id: &str) -> Result<(), CameraError> {
        let _guard = lock(&self.lifecycle);
        let connection = lock(&self.connections).remove(native_id);
        let connection =
            connection.ok_or_else(|| CameraError::DeviceNotFound(native_id.to_string()))?;
        connection.close(DISCONNECT_TIMEOUT);
        Ok(())
    }

    fn is_connected(&self, native_id: &str) -> bool {
        self.connection(native_id).is_ok()
    }

    fn get_parameters(&self, native_id: &str) -> Result<Vec<CameraParameter>, CameraError> {
        self.connection(native_id)?.call(|driver, session| driver.parameters(session))
    }

    fn get_live_view_frame(&self, native_id: &str) -> Result<Vec<u8>, CameraError> {
        self.connection(native_id)?
            .call(|driver, session| driver.live_view_frame(session))?
            .ok_or(CameraError::SdkError(NOT_READY))
    }

    fn set_parameter(
        &self,
        native_id: &str,
        param_type: ParameterType,
        value: &str,
    ) -> Result<(), CameraError> {
        let value = value.to_string();
        self.connection(native_id)?
            .call(move |driver, session| driver.set_parameter(session, param_type, &value))
    }

    fn capture_photo(&self, native_id: &str) -> Result<Vec<u8>, CameraError> {
        self.connection(native_id)?.call(|driver, session| driver.capture(session))
    }

    fn shutdown(&self) {
        let connections: Vec<_> = lock(&self.connections).drain().map(|(_, c)| c).collect();
        // In parallel, so that the limit holds however many cameras there are.
        std::thread::scope(|scope| {
            for connection in &connections {
                scope.spawn(|| connection.close(SHUTDOWN_TIMEOUT));
            }
        });
    }
}
