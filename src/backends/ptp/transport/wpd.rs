//! Windows transport: MTP vendor-extension commands of Windows Portable Devices.
//!
//! The system driver owns the PTP session, so operations are only ever sent
//! inside it; OpenSession / CloseSession are never ours to send. Consequence: the
//! state a program leaves in the camera survives that program.

use std::marker::PhantomData;

use windows::core::{GUID, PCWSTR, PROPVARIANT, PWSTR};
use windows::Win32::Devices::PortableDevices::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED,
};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;

use super::{Phase, Port, Reply, Transport};
use crate::backends::ptp::protocol::PtpError;

impl From<windows::core::Error> for PtpError {
    fn from(e: windows::core::Error) -> Self {
        PtpError::Transport(e.to_string())
    }
}

/// Keeps COM initialized on the current thread.
struct Com(PhantomData<*const ()>);

impl Com {
    /// `None` when the thread already runs in another apartment model: COM is
    /// usable there as well, it just is not ours to uninitialize.
    fn new() -> Option<Self> {
        // SAFETY: balanced by the CoUninitialize of `drop`, on the same thread
        // (the PhantomData makes the guard !Send).
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok().then_some(Self(PhantomData))
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: only built after a successful CoInitializeEx on this thread.
        unsafe { CoUninitialize() }
    }
}

fn create<T: windows::core::Interface>(class: &GUID) -> Result<T, PtpError> {
    // SAFETY: plain COM activation.
    Ok(unsafe { CoCreateInstance(class, None, CLSCTX_INPROC_SERVER) }?)
}

/// USB vendor id in a PnP id such as
/// `\\?\usb#vid_04a9&pid_32f1#012345678901#{6ac27878-a6fa-4155-ba85-f98f491d4f33}`.
fn usb_vendor(pnp_id: &str) -> Option<u16> {
    let (_, rest) = pnp_id.split_once("usb#vid_")?;
    u16::from_str_radix(rest.get(..4)?, 16).ok()
}

/// Copies then frees a string allocated by COM. Lowercased: PnP ids are
/// case-insensitive, and their case is not guaranteed to be stable.
///
/// # Safety
/// `s` is null or a NUL-terminated CoTaskMem string, not used afterwards.
unsafe fn take_pnp_id(s: PWSTR) -> String {
    if s.is_null() {
        return String::new();
    }
    let text = s.to_string().unwrap_or_default().to_lowercase();
    CoTaskMemFree(Some(s.0 as *const _));
    text
}

pub fn enumerate() -> Result<Vec<Port>, PtpError> {
    let _com = Com::new();
    let manager: IPortableDeviceManager = create(&PortableDeviceManager)?;
    let mut count = 0;
    // SAFETY: the first GetDevices only asks for the count; the second fills at
    // most `count` pointers, freed by `take_pnp_id`.
    let ids = unsafe {
        manager.RefreshDeviceList()?;
        manager.GetDevices(std::ptr::null_mut(), &mut count)?;
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut ids = vec![PWSTR::null(); count as usize];
        manager.GetDevices(ids.as_mut_ptr(), &mut count)?;
        ids.truncate(count as usize);
        ids
    };
    let mut ports = Vec::new();
    for id in ids {
        // SAFETY: allocated by GetDevices, and read only here.
        let native_id = unsafe { take_pnp_id(id) };
        if let Some(vendor_id) = usb_vendor(&native_id) {
            ports.push(Port { vendor_id, native_id });
        }
    }
    Ok(ports)
}

pub fn open(native_id: &str) -> Result<Box<dyn Transport>, PtpError> {
    let com = Com::new();
    let device: IPortableDevice = create(&PortableDeviceFTM)?;
    let client: IPortableDeviceValues = create(&PortableDeviceValues)?;
    let id: Vec<u16> = native_id.encode_utf16().chain([0]).collect();
    // SAFETY: `id` is NUL-terminated and outlives the call.
    unsafe {
        client.SetStringValue(&WPD_CLIENT_NAME, windows::core::w!("camera-server"))?;
        client.SetUnsignedIntegerValue(&WPD_CLIENT_MAJOR_VERSION, 1)?;
        client.SetUnsignedIntegerValue(&WPD_CLIENT_MINOR_VERSION, 0)?;
        client.SetUnsignedIntegerValue(&WPD_CLIENT_REVISION, 0)?;
        device.Open(PCWSTR(id.as_ptr()), &client)?;
    }
    Ok(Box::new(Wpd { device, _com: com }))
}

struct Wpd {
    // Declared before `_com`: released first.
    device: IPortableDevice,
    _com: Option<Com>,
}

impl Drop for Wpd {
    fn drop(&mut self) {
        // SAFETY: open device; a failure leaves nothing to do.
        let _ = unsafe { self.device.Close() };
    }
}

/// A command for the driver, under construction.
struct Command(IPortableDeviceValues);

impl Command {
    fn new(command: &PROPERTYKEY) -> Result<Self, PtpError> {
        let values: IPortableDeviceValues = create(&PortableDeviceValues)?;
        // SAFETY: valid keys and values, copied by the callee (also below).
        unsafe {
            values.SetGuidValue(&WPD_PROPERTY_COMMON_COMMAND_CATEGORY, &command.fmtid)?;
            values.SetUnsignedIntegerValue(&WPD_PROPERTY_COMMON_COMMAND_ID, command.pid)?;
        }
        Ok(Self(values))
    }

    fn operation(command: &PROPERTYKEY, op: u16, params: &[u32]) -> Result<Self, PtpError> {
        let c = Self::new(command)?;
        let list: IPortableDevicePropVariantCollection = create(&PortableDevicePropVariantCollection)?;
        unsafe {
            for p in params {
                list.Add(&PROPVARIANT::from(*p))?;
            }
            c.0.SetUnsignedIntegerValue(&WPD_PROPERTY_MTP_EXT_OPERATION_CODE, op.into())?;
            c.0.SetIPortableDevicePropVariantCollectionValue(&WPD_PROPERTY_MTP_EXT_OPERATION_PARAMS, &list)?;
        }
        Ok(c)
    }

    fn transfer(command: &PROPERTYKEY, context: PCWSTR) -> Result<Self, PtpError> {
        let c = Self::new(command)?;
        unsafe { c.0.SetStringValue(&WPD_PROPERTY_MTP_EXT_TRANSFER_CONTEXT, context)? };
        Ok(c)
    }
}

/// Identifies a data phase in progress; freed on drop.
struct Context(PWSTR);

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: allocated by GetStringValue.
        unsafe { CoTaskMemFree(Some(self.0 .0 as *const _)) }
    }
}

impl Wpd {
    fn send(&self, command: &Command) -> Result<IPortableDeviceValues, PtpError> {
        // SAFETY: both objects are alive for the whole call.
        unsafe {
            let results = self.device.SendCommand(0, &command.0)?;
            results.GetErrorValue(&WPD_PROPERTY_COMMON_HRESULT)?.ok()?;
            Ok(results)
        }
    }

    fn read_data(&self, context: PCWSTR, total: u32) -> Result<Vec<u8>, PtpError> {
        let mut data = Vec::with_capacity(total as usize);
        while data.len() < total as usize {
            let wanted = total - data.len() as u32;
            let command = Command::transfer(&WPD_COMMAND_MTP_EXT_READ_DATA, context)?;
            // SAFETY: the driver wants an input buffer of the size to read, which
            // is copied; the returned one is a CoTaskMem allocation of `size`
            // bytes, freed once copied.
            unsafe {
                command.0.SetUnsignedIntegerValue(&WPD_PROPERTY_MTP_EXT_TRANSFER_NUM_BYTES_TO_READ, wanted)?;
                command.0.SetBufferValue(&WPD_PROPERTY_MTP_EXT_TRANSFER_DATA, &vec![0; wanted as usize])?;
                let results = self.send(&command)?;
                let read = results.GetUnsignedIntegerValue(&WPD_PROPERTY_MTP_EXT_TRANSFER_NUM_BYTES_READ)?;
                let (mut buffer, mut size) = (std::ptr::null_mut(), 0);
                results.GetBufferValue(&WPD_PROPERTY_MTP_EXT_TRANSFER_DATA, &mut buffer, &mut size)?;
                let length = read.min(size).min(wanted) as usize;
                if !buffer.is_null() {
                    data.extend_from_slice(std::slice::from_raw_parts(buffer, length));
                    CoTaskMemFree(Some(buffer as *const _));
                }
                if length == 0 {
                    break;
                }
            }
        }
        Ok(data)
    }

    fn write_data(&self, context: PCWSTR, data: &[u8]) -> Result<(), PtpError> {
        let command = Command::transfer(&WPD_COMMAND_MTP_EXT_WRITE_DATA, context)?;
        // SAFETY: the buffer is copied by the callee.
        unsafe {
            command.0.SetUnsignedIntegerValue(
                &WPD_PROPERTY_MTP_EXT_TRANSFER_NUM_BYTES_TO_WRITE,
                data.len() as u32,
            )?;
            command.0.SetBufferValue(&WPD_PROPERTY_MTP_EXT_TRANSFER_DATA, data)?;
        }
        self.send(&command).map(|_| ())
    }

    /// Response code and parameters found in the results of the last command.
    fn response(results: &IPortableDeviceValues) -> Result<Reply, PtpError> {
        let mut reply = Reply::default();
        // SAFETY: the out-pointers are valid and writable, although the bindings
        // declare them const.
        unsafe {
            reply.code = results.GetUnsignedIntegerValue(&WPD_PROPERTY_MTP_EXT_RESPONSE_CODE)? as u16;
            // Absent when the camera sent no parameter.
            if let Ok(list) = results
                .GetIPortableDevicePropVariantCollectionValue(&WPD_PROPERTY_MTP_EXT_RESPONSE_PARAMS)
            {
                let mut count = 0u32;
                list.GetCount(&raw mut count)?;
                for i in 0..count {
                    let mut value = PROPVARIANT::default();
                    list.GetAt(i, &raw mut value)?;
                    reply.params.push(u32::try_from(&value).unwrap_or(0));
                }
            }
        }
        Ok(reply)
    }
}

impl Transport for Wpd {
    fn transact(&mut self, op: u16, params: &[u32], phase: Phase<'_>) -> Result<Reply, PtpError> {
        let kind = match phase {
            Phase::None => &WPD_COMMAND_MTP_EXT_EXECUTE_COMMAND_WITHOUT_DATA_PHASE,
            Phase::Read => &WPD_COMMAND_MTP_EXT_EXECUTE_COMMAND_WITH_DATA_TO_READ,
            Phase::Write(_) => &WPD_COMMAND_MTP_EXT_EXECUTE_COMMAND_WITH_DATA_TO_WRITE,
        };
        let command = Command::operation(kind, op, params)?;
        if let Phase::Write(data) = phase {
            let size = data.len() as u64;
            // SAFETY: plain value.
            unsafe {
                command.0.SetUnsignedLargeIntegerValue(&WPD_PROPERTY_MTP_EXT_TRANSFER_TOTAL_DATA_SIZE, size)?
            };
        }
        let started = self.send(&command)?;
        if matches!(phase, Phase::None) {
            return Self::response(&started);
        }

        // SAFETY: the string is owned by `context`, which outlives its uses.
        let context = Context(unsafe { started.GetStringValue(&WPD_PROPERTY_MTP_EXT_TRANSFER_CONTEXT)? });
        let id = PCWSTR(context.0 .0);
        let moved = match phase {
            Phase::Write(data) => self.write_data(id, data).map(|()| Vec::new()),
            _ => {
                // Absent when the camera went straight to its response.
                let total = unsafe {
                    started.GetUnsignedIntegerValue(&WPD_PROPERTY_MTP_EXT_TRANSFER_TOTAL_DATA_SIZE)
                };
                self.read_data(id, total.unwrap_or(0))
            }
        };
        // Always ended, or the driver refuses the operations that follow.
        let ended = self.send(&Command::transfer(&WPD_COMMAND_MTP_EXT_END_DATA_TRANSFER, id)?)?;
        let mut reply = Self::response(&ended)?;
        reply.data = moved?;
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::usb_vendor;

    #[test]
    fn vendor_is_read_from_pnp_ids() {
        assert_eq!(usb_vendor(r"\\?\usb#vid_04a9&pid_32f1#012345678901#{6ac27878}"), Some(0x04A9));
        // Function of a composite device.
        assert_eq!(usb_vendor(r"\\?\usb#vid_04a9&pid_3319&mi_00#6&2c0b#{6ac27878}"), Some(0x04A9));
        assert_eq!(usb_vendor(r"\\?\swd#wpdbusenum#{f5ce}#{6ac27878}"), None);
    }
}
