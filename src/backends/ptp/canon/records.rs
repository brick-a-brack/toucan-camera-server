//! Canon's own datasets: event list, live view frames and property values.
//!
//! Events and frames share one layout: records made of their size (`u32`, header
//! included), a type (`u32`) and a body.

use super::prop;
use crate::backends::canon_codes::IQ_NO_IMAGE;
use crate::backends::ptp::protocol::Reader;

/// Event types.
mod ev {
    pub const REQUEST_OBJECT_TRANSFER: u32 = 0xC186;
    pub const PROP_VALUE_CHANGED: u32 = 0xC189;
    pub const AVAIL_LIST_CHANGED: u32 = 0xC18A;
    pub const WILL_SOON_SHUTDOWN: u32 = 0xC18D;
    /// Bodies with 64-bit object sizes, then with long file names as well.
    pub const REQUEST_OBJECT_TRANSFER_64: u32 = 0xC1A9;
    pub const REQUEST_OBJECT_TRANSFER_64_LFN: u32 = 0xC1B8;
}

/// List form of a property that takes its value from the list.
const ENUMERATION: u32 = 3;

/// Record types of a live view frame.
mod view {
    /// 1 usually, 9 in movie mode, 11 on recent bodies (libgphoto2).
    pub const JPEG: [u32; 3] = [1, 9, 11];
    pub const ZOOM: u32 = 4;
    pub const ZOOM_POSITION: u32 = 5;
    pub const COORDINATES: u32 = 0xE;
}

/// Iterates over records, stopping at the terminator or at the first bad size.
fn records(data: &[u8]) -> impl Iterator<Item = (u32, &[u8])> {
    let mut reader = Reader::new(data);
    std::iter::from_fn(move || {
        let size = usize::try_from(reader.u32()?).ok()?;
        let kind = reader.u32()?;
        let body = reader.bytes(size.checked_sub(8)?)?;
        (kind != 0).then_some((kind, body))
    })
}

/// A picture waiting in the camera for the computer to fetch it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transfer {
    pub handle: u32,
    /// PTP object format.
    pub format: u32,
    pub size: u64,
    /// The body uses 64-bit offsets.
    pub wide: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Value { prop: u16, value: u32 },
    /// Values a property accepts now; empty when it cannot be changed.
    Options { prop: u16, options: Vec<u32> },
    Transfer(Transfer),
    WillShutDown,
    /// Anything else: counted, since it shows the queue was not empty.
    Other,
}

pub fn events(data: &[u8]) -> Vec<Event> {
    records(data).map(|(kind, body)| event(kind, body).unwrap_or(Event::Other)).collect()
}

fn event(kind: u32, body: &[u8]) -> Option<Event> {
    let mut r = Reader::new(body);
    Some(match kind {
        ev::PROP_VALUE_CHANGED => {
            let prop = u16::try_from(r.u32()?).ok()?;
            Event::Value { prop, value: value(prop, &mut r)? }
        }
        ev::AVAIL_LIST_CHANGED => {
            let prop = u16::try_from(r.u32()?).ok()?;
            let form = r.u32()?;
            let count = r.u32()?;
            let listed = (0..count).map_while(|_| value(prop, &mut r));
            let options = if form == ENUMERATION { listed.collect() } else { Vec::new() };
            Event::Options { prop, options }
        }
        ev::REQUEST_OBJECT_TRANSFER
        | ev::REQUEST_OBJECT_TRANSFER_64
        | ev::REQUEST_OBJECT_TRANSFER_64_LFN => {
            let wide = kind != ev::REQUEST_OBJECT_TRANSFER;
            let (handle, format) = (r.u32()?, r.u32()?);
            r.u32()?;
            let size = if wide { r.u64()? } else { r.u32()?.into() };
            Event::Transfer(Transfer { handle, format, size, wide })
        }
        ev::WILL_SOON_SHUTDOWN => Event::WillShutDown,
        _ => return None,
    })
}

/// Reads a property value as the code the EDSDK gives for it.
fn value(prop: u16, r: &mut Reader) -> Option<u32> {
    if prop == prop::IMAGE_FORMAT {
        return image_format(r);
    }
    // Some values are shorter than 32 bits.
    let mut word = [0; 4];
    let available = r.rest().len().min(4);
    word[..available].copy_from_slice(r.bytes(available)?);
    (available > 0).then(|| u32::from_le_bytes(word))
}

/// Image format: a count of files (1 or 2) then, for each, the size of its entry
/// (16), its type, its image size and its compression. Condensed into the
/// ImageQuality code described in `canon_codes`.
fn image_format(r: &mut Reader) -> Option<u32> {
    let mut words = [0, IQ_NO_IMAGE];
    let count = usize::try_from(r.u32()?).ok()?;
    for word in words.get_mut(..count).filter(|files| !files.is_empty())? {
        let length = usize::try_from(r.u32()?).ok()?.checked_sub(4)?;
        let mut entry = Reader::new(r.bytes(length)?);
        let (kind, size, compression) = (entry.u32()?, entry.u32()?, entry.u32()?);
        *word = (size & 0xFF) << 8 | (kind & 0xF) << 4 | compression & 0xF;
    }
    Some(words[0] << 16 | words[1])
}

/// The `SetDevicePropValueEx` dataset: total size, property, value.
pub fn set_property(prop: u16, code: u32) -> Vec<u8> {
    let mut words = vec![0, u32::from(prop)];
    if prop == prop::IMAGE_FORMAT {
        let files: Vec<u32> = [code >> 16, code & 0xFFFF].into_iter().filter(|w| *w != IQ_NO_IMAGE).collect();
        words.push(files.len() as u32);
        for f in files {
            words.extend([16, f >> 4 & 0xF, f >> 8, f & 0xF]);
        }
    } else {
        words.push(code);
    }
    words[0] = words.len() as u32 * 4;
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// What the live view shows, in sensor pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct View {
    pub zoom: u32,
    /// Top-left corner of the magnified area.
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Frame {
    pub jpeg: Vec<u8>,
    /// `None` when the body does not describe it.
    pub view: Option<View>,
}

/// Parses a live view frame, `None` when it holds no picture.
pub fn frame(data: &[u8]) -> Option<Frame> {
    let mut jpeg = None;
    let mut view = View { zoom: 1, ..View::default() };
    for (kind, body) in records(data) {
        let mut r = Reader::new(body);
        let mut pair = || Some((r.u32()?, r.u32()?));
        match kind {
            k if view::JPEG.contains(&k) => jpeg = jpeg.or(Some(body)),
            view::ZOOM => view.zoom = Reader::new(body).u32().unwrap_or(1),
            view::ZOOM_POSITION => (view.x, view.y) = pair().unwrap_or_default(),
            view::COORDINATES => (view.width, view.height) = pair().unwrap_or_default(),
            _ => {}
        }
    }
    let jpeg = jpeg.filter(|j| j.starts_with(&[0xFF, 0xD8]))?.to_vec();
    Some(Frame { jpeg, view: (view.width > 0 && view.height > 0).then_some(view) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(w: &[u32]) -> Vec<u8> {
        w.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    fn record(kind: u32, body: &[u8]) -> Vec<u8> {
        [words(&[body.len() as u32 + 8, kind]), body.to_vec()].concat()
    }

    #[test]
    fn events_are_parsed_up_to_the_terminator() {
        let data = [
            record(0xC189, &words(&[0xD102, 0x70])),
            // A value shorter than a word.
            record(0xC189, &[0x03, 0xD1, 0, 0, 0x48]),
            record(0xC18A, &words(&[0xD101, 3, 2, 0x28, 0x30])),
            // Read-only form: nothing can be chosen.
            record(0xC18A, &words(&[0xD105, 1, 1, 3])),
            record(0xC18B, &words(&[0])),
            words(&[8, 0]),
            record(0xC18D, &words(&[10])),
        ]
        .concat();
        assert_eq!(
            events(&data),
            [
                Event::Value { prop: 0xD102, value: 0x70 },
                Event::Value { prop: 0xD103, value: 0x48 },
                Event::Options { prop: 0xD101, options: vec![0x28, 0x30] },
                Event::Options { prop: 0xD105, options: vec![] },
                Event::Other,
            ]
        );
    }

    #[test]
    fn transfers_are_parsed_in_every_generation() {
        let classic = record(0xC186, &words(&[0x2000_0012, 0x3801, 0, 5_000_000, 0x2000_0010]));
        let large = record(0xC1A9, &words(&[0x2000_0012, 0x3801, 0, 5_000_000, 0, 0x2000_0010]));
        for (data, wide) in [(classic, false), (large, true)] {
            let wanted = Transfer { handle: 0x2000_0012, format: 0x3801, size: 5_000_000, wide };
            assert_eq!(events(&data), [Event::Transfer(wanted)]);
        }
    }

    #[test]
    fn image_formats_round_trip() {
        for code in [0x0013ff0f, 0x0012ff0f, 0x0e13ff0f, 0x1013ff0f, 0x0064ff0f, 0x00640013, 0x00630e12] {
            let data = set_property(prop::IMAGE_FORMAT, code);
            assert_eq!(data.len(), u32::from_le_bytes(data[..4].try_into().unwrap()) as usize);
            assert_eq!(value(prop::IMAGE_FORMAT, &mut Reader::new(&data[8..])), Some(code), "{code:#010x}");
        }
    }

    #[test]
    fn malformed_records_end_the_list() {
        assert_eq!(events(&words(&[4, 0xC189])), []); // smaller than its header
        assert_eq!(events(&words(&[100, 0xC189, 0xD102])), []); // longer than the data
        assert_eq!(events(&record(0xC189, &words(&[0xD120, 7]))), [Event::Other]); // 7 files
        assert_eq!(events(&record(0xC189, &words(&[0xD120, 0]))), [Event::Other]); // no file
    }

    #[test]
    fn frames_are_parsed() {
        let data = [
            record(1, &[0xFF, 0xD8, 0xFF]),
            record(4, &words(&[5])),
            record(5, &words(&[2400, 1600])),
            record(0xE, &words(&[6000, 4000])),
            words(&[0, 0]),
        ]
        .concat();
        let view = View { zoom: 5, x: 2400, y: 1600, width: 6000, height: 4000 };
        assert_eq!(frame(&data), Some(Frame { jpeg: vec![0xFF, 0xD8, 0xFF], view: Some(view) }));
        assert_eq!(frame(&record(1, &[0, 0])), None);
        assert_eq!(frame(&[]), None);
    }
}
