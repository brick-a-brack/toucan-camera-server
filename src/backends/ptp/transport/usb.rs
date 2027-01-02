//! Linux / macOS transport: PTP over USB bulk pipes (USB still image class).

use std::time::Duration;

use nusb::descriptors::TransferType;
use nusb::transfer::{Buffer, Bulk, In, Out, TransferError};
use nusb::{DeviceInfo, Endpoint, MaybeFuture};

use super::{Phase, Port, Reply, Transport};
use crate::backends::ptp::protocol::{op, rc, PtpError, Reader};

/// Class and subclass of the PTP interface.
const STILL_IMAGE: (u8, u8) = (6, 1);

const SESSION_ID: u32 = 1;
const HEADER: usize = 12;
/// Kernels limit the size of a single transfer.
const CHUNK: usize = 256 * 1024;
/// A body may hold its answer while it focuses (8 s seen by libgphoto2).
const TIMEOUT: Duration = Duration::from_secs(20);

/// Container types.
const COMMAND: u16 = 1;
const DATA: u16 = 2;
const RESPONSE: u16 = 3;

fn failed(what: &str, e: impl std::fmt::Display) -> PtpError {
    PtpError::Transport(format!("{what}: {e}"))
}

fn ptp_interface(device: &DeviceInfo) -> Option<u8> {
    device
        .interfaces()
        .find(|i| (i.class(), i.subclass()) == STILL_IMAGE)
        .map(|i| i.interface_number())
}

/// The serial number when the body has one, else where it is plugged.
fn native_id(device: &DeviceInfo) -> String {
    let place = match device.serial_number().map(str::trim) {
        Some(serial) if !serial.is_empty() => serial.to_string(),
        _ => {
            let ports: Vec<String> = device.port_chain().iter().map(u8::to_string).collect();
            format!("bus{}-{}", device.bus_id(), ports.join("."))
        }
    };
    format!("{:04x}:{:04x}:{place}", device.vendor_id(), device.product_id())
}

fn devices() -> Result<impl Iterator<Item = (DeviceInfo, u8)>, PtpError> {
    let all = nusb::list_devices().wait().map_err(|e| failed("cannot list USB devices", e))?;
    Ok(all.filter_map(|d| ptp_interface(&d).map(|i| (d, i))))
}

pub fn enumerate() -> Result<Vec<Port>, PtpError> {
    Ok(devices()?
        .map(|(d, _)| Port { vendor_id: d.vendor_id(), native_id: native_id(&d) })
        .collect())
}

pub fn open(wanted: &str) -> Result<Box<dyn Transport>, PtpError> {
    let (info, number) = devices()?
        .find(|(d, _)| native_id(d) == wanted)
        .ok_or_else(|| PtpError::Transport("the camera is no longer on the USB bus".into()))?;
    let device = info.open().wait().map_err(|e| failed("cannot open the camera", e))?;
    let interface = device
        .detach_and_claim_interface(number)
        .wait()
        .map_err(|e| failed("cannot take control of the camera (used by another program?)", e))?;

    let (mut input, mut output) = (None, None);
    if let Some(descriptor) = interface.descriptor() {
        for e in descriptor.endpoints().filter(|e| e.transfer_type() == TransferType::Bulk) {
            let pipe = if e.address() & 0x80 != 0 { &mut input } else { &mut output };
            pipe.get_or_insert(e.address());
        }
    }
    let (Some(input), Some(output)) = (input, output) else {
        return Err(PtpError::Transport("the camera has no PTP pipes".into()));
    };
    Ok(Box::new(Usb {
        output: interface.endpoint::<Bulk, Out>(output).map_err(|e| failed("cannot use the PTP pipes", e))?,
        input: interface.endpoint::<Bulk, In>(input).map_err(|e| failed("cannot use the PTP pipes", e))?,
        transaction: 0,
    }))
}

struct Usb {
    output: Endpoint<Bulk, Out>,
    input: Endpoint<Bulk, In>,
    /// Number of the next transaction.
    transaction: u32,
}

struct Container {
    kind: u16,
    code: u16,
    transaction: u32,
    payload: Vec<u8>,
}

fn encode(kind: u16, code: u16, transaction: u32, payload: &[u8]) -> Vec<u8> {
    let mut c = Vec::with_capacity(HEADER + payload.len());
    c.extend(((HEADER + payload.len()) as u32).to_le_bytes());
    c.extend(kind.to_le_bytes());
    c.extend(code.to_le_bytes());
    c.extend(transaction.to_le_bytes());
    c.extend(payload);
    c
}

impl Usb {
    fn send_chunk(&mut self, chunk: &[u8]) -> Result<(), PtpError> {
        let result = self.output.transfer_blocking(chunk.to_vec().into(), TIMEOUT).into_result();
        result.map(|_| ()).map_err(|e| self.fail(e))
    }

    fn send(&mut self, container: &[u8]) -> Result<(), PtpError> {
        for chunk in container.chunks(CHUNK) {
            self.send_chunk(chunk)?;
        }
        // A transfer that fills its last packet is ended by an empty one.
        if container.len() % self.output.max_packet_size() == 0 {
            self.send_chunk(&[])?;
        }
        Ok(())
    }

    /// Reads one transfer of at most `length` bytes, a multiple of the packet size.
    fn receive(&mut self, length: usize) -> Result<Buffer, PtpError> {
        let result = self.input.transfer_blocking(Buffer::new(length), TIMEOUT).into_result();
        result.map_err(|e| self.fail(e))
    }

    fn fail(&mut self, e: TransferError) -> PtpError {
        if e == TransferError::Stall {
            // Best effort: lets the next transaction go through.
            let _ = self.output.clear_halt().wait();
            let _ = self.input.clear_halt().wait();
        }
        failed("USB transfer", e)
    }

    fn receive_container(&mut self) -> Result<Container, PtpError> {
        let packet = self.input.max_packet_size();
        // One packet first, to learn the length. An empty one is the end of the
        // previous container.
        let mut data = self.receive(packet)?.into_vec();
        if data.is_empty() {
            data = self.receive(packet)?.into_vec();
        }
        let garbled = || PtpError::Transport("the camera sent a malformed container".into());
        let mut header = Reader::new(&data);
        let length = header.u32().ok_or_else(garbled)? as usize;
        let kind = header.u16().ok_or_else(garbled)?;
        let code = header.u16().ok_or_else(garbled)?;
        let transaction = header.u32().ok_or_else(garbled)?;
        if length < HEADER {
            return Err(garbled());
        }
        while data.len() < length {
            // Never more than what is left: the empty packet that would end a
            // larger read is not sent by every body.
            let left = (length - data.len()).next_multiple_of(packet);
            let chunk = self.receive(left.min(CHUNK.next_multiple_of(packet)))?;
            if chunk.is_empty() {
                return Err(garbled());
            }
            data.extend_from_slice(&chunk);
        }
        data.truncate(length);
        data.drain(..HEADER);
        Ok(Container { kind, code, transaction, payload: data })
    }
}

impl Transport for Usb {
    fn transact(&mut self, op: u16, params: &[u32], phase: Phase<'_>) -> Result<Reply, PtpError> {
        let transaction = self.transaction;
        // 0xFFFFFFFF is reserved.
        self.transaction = if transaction >= u32::MAX - 1 { 1 } else { transaction + 1 };

        let payload: Vec<u8> = params.iter().flat_map(|p| p.to_le_bytes()).collect();
        self.send(&encode(COMMAND, op, transaction, &payload))?;
        if let Phase::Write(data) = phase {
            self.send(&encode(DATA, op, transaction, data))?;
        }

        let mut data = Vec::new();
        loop {
            let c = self.receive_container()?;
            if c.transaction != transaction {
                continue; // late answer to a transaction that timed out
            }
            match c.kind {
                DATA => data = c.payload,
                RESPONSE => {
                    let mut r = Reader::new(&c.payload);
                    let params = std::iter::from_fn(|| r.u32()).collect();
                    return Ok(Reply { code: c.code, params, data });
                }
                _ => {}
            }
        }
    }

    fn open_session(&mut self) -> Result<(), PtpError> {
        for _ in 0..2 {
            self.transaction = 0;
            match self.transact(op::OPEN_SESSION, &[SESSION_ID], Phase::None)?.code {
                rc::OK => return Ok(()),
                // Left by a program that was killed: its state must not leak here.
                rc::SESSION_ALREADY_OPEN => self.close_session(),
                code => return Err(PtpError::Refused { op: op::OPEN_SESSION, code }),
            }
        }
        Err(PtpError::Refused { op: op::OPEN_SESSION, code: rc::SESSION_ALREADY_OPEN })
    }

    fn close_session(&mut self) {
        let _ = self.transact(op::CLOSE_SESSION, &[], Phase::None);
    }
}
