//! Sony's own datasets: the list of properties and live view frames.

use std::collections::HashMap;

use crate::backends::ptp::protocol::{Form, Property, Reader};

/// Codes start at 0x5000, so a smaller number is the size of a second list.
const LONGEST_LIST: u16 = 0x0200;
/// Data type of a string, and flag of an array.
const STRING: u16 = 0xFFFF;
const ARRAY: u16 = 0x4000;

/// Every property a camera announced, except strings and arrays.
#[derive(Debug, Default)]
pub struct Properties(HashMap<u16, Property>);

impl Properties {
    /// Parses the reply to `GetAllExtDevicePropInfo`. A malformed entry ends the
    /// list: there is no telling where the next one starts.
    pub fn parse(data: &[u8]) -> Self {
        let mut r = Reader::new(data);
        let count = r.u64().unwrap_or(0);
        let entries = (0..count).map_while(|_| entry(&mut r));
        Self(entries.filter_map(|(code, p)| Some((code, p?))).collect())
    }

    pub fn get(&self, code: u16) -> Option<&Property> {
        self.0.get(&code)
    }

    pub fn current(&self, code: u16) -> Option<i64> {
        self.get(code).map(|p| p.current)
    }

    /// A property that can be changed at the moment.
    pub fn settable(&self, code: u16) -> Option<&Property> {
        self.get(code).filter(|p| p.settable)
    }
}

/// Skips a string or an array.
fn skip(r: &mut Reader, data_type: u16) -> Option<()> {
    if data_type == STRING {
        return r.string().map(|_| ());
    }
    let count = usize::try_from(r.u32()?).ok()?;
    let size = match data_type & !ARRAY {
        1 | 2 => 1,
        3 | 4 => 2,
        5 | 6 => 4,
        7 | 8 => 8,
        _ => 16,
    };
    r.bytes(count.checked_mul(size)?).map(|_| ())
}

fn another_list(r: &Reader) -> bool {
    Reader::new(r.rest()).u16().is_some_and(|next| next < LONGEST_LIST)
}

/// Reads the lists of an enumeration with `read`, and returns the last one: all
/// the values come first, then on recent bodies those of the current mode.
fn lists<T>(r: &mut Reader, read: impl Fn(&mut Reader) -> Option<T>) -> Option<Vec<T>> {
    loop {
        let count = r.u16()?;
        let values = (0..count).map(|_| read(r)).collect::<Option<Vec<T>>>()?;
        if !another_list(r) {
            return Some(values);
        }
    }
}

/// Like a standard property, with one more byte and sometimes one more list.
fn entry(r: &mut Reader) -> Option<(u16, Option<Property>)> {
    let code = r.u16()?;
    let data_type = r.u16()?;
    let writable = r.u8()? != 0;
    // 1: available, 2: shown but greyed out, 0: meaningless now.
    let available = r.u8()? == 1;
    if data_type & ARRAY != 0 {
        skip(r, data_type)?;
        skip(r, data_type)?;
        if r.u8()? == 2 {
            lists(r, |r| skip(r, data_type))?;
        }
        return Some((code, None));
    }
    r.integer(data_type)?; // factory default
    let current = r.integer(data_type)?;
    let form = match r.u8()? {
        1 => Form::Range {
            min: r.integer(data_type)?,
            max: r.integer(data_type)?,
            step: r.integer(data_type)?,
        },
        2 => Form::List(lists(r, |r| r.integer(data_type))?),
        _ => Form::Any,
    };
    Some((code, Some(Property { data_type, settable: writable && available, current, form })))
}

/// The JPEG of a live view frame: its position and size come first. What follows
/// it describes the focus frames and the level.
pub fn picture(data: &[u8]) -> Option<&[u8]> {
    let mut r = Reader::new(data);
    let start = usize::try_from(r.u32()?).ok()?;
    let size = usize::try_from(r.u32()?).ok()?;
    let picture = data.get(start..)?;
    let picture = picture.get(..size).unwrap_or(picture);
    picture.starts_with(&[0xFF, 0xD8]).then_some(picture)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A string, a byte with two lists, an array, a greyed out range.
    fn sample() -> Vec<u8> {
        let mut d = vec![4, 0, 0, 0, 0, 0, 0, 0];
        d.extend([0x40, 0xD0, 0xFF, 0xFF, 0, 1, 0, 2, b'1', 0, 0, 0, 0]);
        d.extend([0x53, 0xD2, 2, 0, 1, 1, 3, 2, 2, 3, 0, 1, 2, 3, 2, 0, 2, 3]);
        d.extend([0x01, 0xE0, 2, 0x40, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 9, 0]);
        d.extend([0x0F, 0xD2, 4, 0, 1, 2, 0, 0, 0x88, 0x13, 1, 0xC4, 9, 0xAC, 0x26, 100, 0]);
        d
    }

    #[test]
    fn properties_are_parsed() {
        let all = Properties::parse(&sample());
        assert_eq!(all.0.len(), 2);
        let format = all.settable(0xD253).unwrap();
        assert_eq!((format.current, format.options()), (2, &[2, 3][..]));
        let temperature = all.get(0xD20F).unwrap();
        assert!(all.settable(0xD20F).is_none());
        assert_eq!(temperature.current, 5000);
        assert!(temperature.accepts(9900) && !temperature.accepts(9950));
    }

    #[test]
    fn truncated_lists_keep_what_was_read() {
        let data = sample();
        for n in 0..data.len() {
            assert!(Properties::parse(&data[..n]).0.len() < 2, "{n} bytes");
        }
    }

    #[test]
    fn the_picture_is_where_the_header_says() {
        let frame = [8, 0, 0, 0, 3, 0, 0, 0, 0xFF, 0xD8, 1, 9, 9];
        assert_eq!(picture(&frame), Some(&[0xFF, 0xD8, 1][..]));
        assert_eq!(picture(&frame[..9]), None);
        assert_eq!(picture(&[200, 0, 0, 0, 3, 0, 0, 0]), None);
    }
}
