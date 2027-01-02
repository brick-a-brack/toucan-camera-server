//! PTP (ISO 15740) codes, errors and datasets, common to every vendor.

use thiserror::Error;

use crate::camera::CameraError;

/// Standard operations.
pub mod op {
    pub const GET_DEVICE_INFO: u16 = 0x1001;
    #[cfg(not(windows))]
    pub const OPEN_SESSION: u16 = 0x1002;
    #[cfg(not(windows))]
    pub const CLOSE_SESSION: u16 = 0x1003;
    pub const GET_OBJECT_INFO: u16 = 0x1008;
    pub const GET_OBJECT: u16 = 0x1009;
    pub const GET_PROPERTY_DESC: u16 = 0x1014;
    pub const SET_PROPERTY_VALUE: u16 = 0x1016;
    pub const GET_PARTIAL_OBJECT: u16 = 0x101B;
}

/// Response codes.
pub mod rc {
    pub const OK: u16 = 0x2001;
    pub const PARAMETER_NOT_SUPPORTED: u16 = 0x2006;
    pub const DEVICE_BUSY: u16 = 0x2019;
    #[cfg(not(windows))]
    pub const SESSION_ALREADY_OPEN: u16 = 0x201E;
}

/// Object format of a JPEG picture (EXIF/JPEG).
pub const FORMAT_JPEG: u32 = 0x3801;

#[derive(Debug, Error)]
pub enum PtpError {
    /// The link to the camera failed: nothing is known of what the camera did.
    #[error("camera communication failed: {0}")]
    Transport(String),
    /// The camera answered, and refused.
    #[error("the camera refused operation {op:#06x}: {} ({code:#06x})", response_name(*code))]
    Refused { op: u16, code: u16 },
    #[error("operation not supported by this camera")]
    NotSupported,
    /// A failure explained in plain words.
    #[error("{0}")]
    Other(String),
}

impl PtpError {
    pub fn is_response(&self, wanted: u16) -> bool {
        matches!(self, PtpError::Refused { code, .. } if *code == wanted)
    }
}

impl From<PtpError> for CameraError {
    fn from(e: PtpError) -> Self {
        match e {
            PtpError::NotSupported => CameraError::NotSupported,
            e => CameraError::Backend(e.to_string()),
        }
    }
}

fn response_name(code: u16) -> &'static str {
    match code {
        0x2002 => "general error",
        0x2003 => "session not open",
        0x2005 => "operation not supported",
        0x2006 => "parameter not supported",
        0x2009 => "invalid object handle",
        0x200A => "property not supported",
        0x200C => "storage full",
        0x200F => "access denied",
        0x2013 => "storage not available",
        0x2019 => "device busy",
        0x201B => "invalid property format",
        0x201C => "invalid property value",
        0x201D => "invalid parameter",
        0x201E => "session already open",
        _ => "unexpected response",
    }
}

/// Little-endian dataset reader. Every read returns `None` past the end, so a
/// truncated or malformed dataset can never panic.
pub struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self(data)
    }

    pub fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n)?;
        self.0 = tail;
        Some(head)
    }

    pub fn u8(&mut self) -> Option<u8> {
        self.bytes(1).map(|b| b[0])
    }

    pub fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.bytes(2)?.try_into().ok()?))
    }

    pub fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.bytes(4)?.try_into().ok()?))
    }

    pub fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.bytes(8)?.try_into().ok()?))
    }

    /// PTP string: character count including the NUL, then UCS-2.
    pub fn string(&mut self) -> Option<String> {
        let count = usize::from(self.u8()?);
        let units: Vec<u16> = self
            .bytes(count * 2)?
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&c| c != 0)
            .collect();
        Some(String::from_utf16_lossy(&units))
    }

    pub fn array16(&mut self) -> Option<Vec<u16>> {
        let count = usize::try_from(self.u32()?).ok()?;
        let bytes = self.bytes(count.checked_mul(2)?)?;
        Some(bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect())
    }

    /// An integer of the given PTP data type; `None` for strings and arrays.
    pub fn integer(&mut self, data_type: u16) -> Option<i64> {
        Some(match data_type {
            1 => i64::from(self.u8()? as i8),
            2 => i64::from(self.u8()?),
            3 => i64::from(self.u16()? as i16),
            4 => i64::from(self.u16()?),
            5 => i64::from(self.u32()? as i32),
            6 => i64::from(self.u32()?),
            7 | 8 => self.u64()? as i64,
            _ => return None,
        })
    }

    pub fn rest(&self) -> &'a [u8] {
        self.0
    }
}

/// The parts of the DeviceInfo dataset the backend uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceInfo {
    pub operations: Vec<u16>,
    pub model: String,
}

impl DeviceInfo {
    pub fn parse(data: &[u8]) -> Option<Self> {
        let mut r = Reader::new(data);
        r.u16()?; // standard version
        r.u32()?; // vendor extension id
        r.u16()?; // vendor extension version
        r.string()?; // vendor extension description
        r.u16()?; // functional mode
        let operations = r.array16()?;
        r.array16()?; // events
        r.array16()?; // device properties
        r.array16()?; // capture formats
        r.array16()?; // image formats
        r.string()?; // manufacturer
        let model = r.string()?.trim().to_string();
        Some(Self { operations, model })
    }

    pub fn supports(&self, op: u16) -> bool {
        self.operations.contains(&op)
    }
}

/// Values a property accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Form {
    Any,
    Range { min: i64, max: i64, step: i64 },
    List(Vec<i64>),
}

/// The DevicePropDesc dataset of an integer property.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Property {
    pub data_type: u16,
    /// Whether the host may change it at the moment.
    pub settable: bool,
    pub current: i64,
    pub form: Form,
}

impl Property {
    /// `None` when malformed, and for strings and arrays.
    pub fn parse(data: &[u8]) -> Option<Self> {
        let mut r = Reader::new(data);
        r.u16()?; // property code
        let data_type = r.u16()?;
        let settable = r.u8()? != 0;
        r.integer(data_type)?; // factory default
        let current = r.integer(data_type)?;
        let form = match r.u8()? {
            1 => Form::Range {
                min: r.integer(data_type)?,
                max: r.integer(data_type)?,
                step: r.integer(data_type)?,
            },
            2 => {
                let count = r.u16()?;
                Form::List((0..count).map(|_| r.integer(data_type)).collect::<Option<_>>()?)
            }
            _ => Form::Any,
        };
        Some(Self { data_type, settable, current, form })
    }

    /// The accepted values, when they are listed.
    pub fn options(&self) -> &[i64] {
        match &self.form {
            Form::List(values) => values,
            _ => &[],
        }
    }

    pub fn accepts(&self, value: i64) -> bool {
        match &self.form {
            Form::Any => true,
            Form::Range { min, max, step } => {
                (*min..=*max).contains(&value) && (*step <= 1 || (value - min) % step == 0)
            }
            Form::List(values) => values.contains(&value),
        }
    }

    /// A value of this property as it travels.
    pub fn encode(&self, value: i64) -> Vec<u8> {
        let size = match self.data_type {
            1 | 2 => 1,
            3 | 4 => 2,
            5 | 6 => 4,
            _ => 8,
        };
        value.to_le_bytes()[..size].to_vec()
    }
}

/// The parts of the ObjectInfo dataset the backend uses: the format.
pub fn object_format(info: &[u8]) -> Option<u32> {
    let mut r = Reader::new(info);
    r.u32()?; // storage
    r.u16().map(u32::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn properties_are_parsed_in_every_form() {
        let media = Property::parse(&[0x0B, 0xD1, 2, 0, 1, 0, 1, 2, 3, 0, 0, 1, 2]).unwrap();
        assert_eq!((media.settable, media.current, media.options()), (true, 1, &[0, 1, 2][..]));
        assert!(media.accepts(2) && !media.accepts(3));

        // A signed 16-bit range: -10 to 10 by 5.
        let data = [0x10, 0x50, 3, 0, 0, 0, 0, 0xFB, 0xFF, 1, 0xF6, 0xFF, 10, 0, 5, 0];
        let range = Property::parse(&data).unwrap();
        assert_eq!((range.settable, range.current), (false, -5));
        assert!(range.accepts(-10) && !range.accepts(-9) && !range.accepts(15));
        assert_eq!(range.encode(-10), [0xF6, 0xFF]);

        for n in 0..data.len() {
            assert_eq!(Property::parse(&data[..n]), None, "{n} bytes");
        }
        // A string.
        assert_eq!(Property::parse(&[3, 0x50, 0xFF, 0xFF, 1, 0, 0, 0]), None);
    }

    fn string(s: &str) -> Vec<u8> {
        let mut out = vec![s.len() as u8 + 1];
        s.encode_utf16().chain([0]).for_each(|u| out.extend(u.to_le_bytes()));
        out
    }

    fn device_info(model: &str, operations: &[u16]) -> Vec<u8> {
        let mut d = vec![100, 0, 0x0B, 0, 0, 0, 100, 0, 0, 0, 0];
        d.extend((operations.len() as u32).to_le_bytes());
        operations.iter().for_each(|o| d.extend(o.to_le_bytes()));
        d.extend([0; 16]); // four empty arrays
        d.extend(string("Canon Inc."));
        d.extend(string(model));
        d
    }

    #[test]
    fn device_info_is_parsed() {
        let info = DeviceInfo::parse(&device_info("Canon EOS R5", &[0x1001, 0x9110])).unwrap();
        assert_eq!(info.model, "Canon EOS R5");
        assert!(info.supports(0x9110) && !info.supports(0x9128));
    }

    #[test]
    fn truncated_datasets_are_rejected_without_panicking() {
        let full = device_info("Canon EOS R5", &[0x1001]);
        for n in 0..full.len() {
            assert_eq!(DeviceInfo::parse(&full[..n]), None, "{n} bytes");
        }
        // An array count far larger than the data.
        assert_eq!(Reader::new(&[0xFF; 8]).array16(), None);
    }
}
