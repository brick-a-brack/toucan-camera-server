//! Nikon's own datasets: event lists and live view frames.

use crate::backends::ptp::protocol::Reader;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Event {
    pub code: u16,
    pub param: u32,
}

/// Parses the reply to `GetEvent`: a 16-bit count, then a code and a parameter.
pub fn events(data: &[u8]) -> Vec<Event> {
    let mut r = Reader::new(data);
    let count = r.u16().unwrap_or(0);
    let mut event = || Some(Event { code: r.u16()?, param: r.u32()? });
    (0..count).map_while(|_| event()).collect()
}

/// Parses the reply to `GetEventEx`, where events have any number of parameters.
pub fn events_ex(data: &[u8]) -> Vec<Event> {
    let mut r = Reader::new(data);
    let count = r.u32().unwrap_or(0);
    let mut event = || {
        let (code, params) = (r.u16()?, r.u16()?);
        let mut params = Reader::new(r.bytes(usize::from(params) * 4)?);
        Some(Event { code, param: params.u32().unwrap_or(0) })
    };
    (0..count).map_while(|_| event()).collect()
}

/// What the live view shows, in pixels of the whole picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct View {
    pub whole: (u32, u32),
    /// Size of the area shown; smaller than `whole` when magnified.
    pub area: (u32, u32),
    /// Its top-left corner.
    pub corner: (u32, u32),
}

impl View {
    pub fn is_magnified(&self) -> bool {
        self.area.0 < self.whole.0
    }

    /// Largest position of the corner. The whole picture has none: the area it
    /// would have at the first magnifications is assumed.
    pub fn limits(&self) -> (u32, u32) {
        let limit = |whole: u32, area: u32| whole - if self.is_magnified() { area } else { whole / 3 };
        (limit(self.whole.0, self.area.0), limit(self.whole.1, self.area.1))
    }

    /// The same view showing an area of that width, around the same point.
    pub fn magnified(&self, width: u32) -> Self {
        let whole = self.whole;
        if width == 0 || width >= whole.0 {
            return Self { area: whole, corner: (0, 0), ..*self };
        }
        let area = (width, width * whole.1 / whole.0);
        let centre = self.centre();
        Self { area, ..*self }.moved((
            centre.0.saturating_sub(area.0 / 2),
            centre.1.saturating_sub(area.1 / 2),
        ))
    }

    /// The same view at another position, kept inside the picture.
    pub fn moved(&self, corner: (u32, u32)) -> Self {
        let limits = self.limits();
        Self { corner: (corner.0.min(limits.0), corner.1.min(limits.1)), ..*self }
    }

    pub fn centre(&self) -> (u32, u32) {
        (self.corner.0 + self.area.0 / 2, self.corner.1 + self.area.1 / 2)
    }
}

/// The JPEG of a live view reply: it follows a header whose size depends on the
/// body, and which never contains the start of a JPEG (libgphoto2).
pub fn picture(data: &[u8]) -> Option<&[u8]> {
    let start = data.windows(3).position(|w| w == [0xFF, 0xD8, 0xFF])?;
    Some(&data[start..])
}

/// Reads the header of `GetLiveViewImageEx`, big-endian unlike everything else.
pub fn view(data: &[u8]) -> Option<View> {
    let number = |at: usize| Some(u32::from(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?)));
    let pair = |at: usize| Some((number(at)?, number(at + 2)?));
    let (whole, area, centre) = (pair(16)?, pair(20)?, pair(24)?);
    let inside = |area: u32, whole: u32| (1..=whole).contains(&area);
    if !inside(area.0, whole.0) || !inside(area.1, whole.1) {
        return None;
    }
    let corner = (centre.0.saturating_sub(area.0 / 2), centre.1.saturating_sub(area.1 / 2));
    Some(View { whole, area, corner }.moved(corner))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_parsed_in_both_formats() {
        let wanted = [Event { code: 0xC101, param: 7 }, Event { code: 0x400D, param: 0 }];
        let plain = [2, 0, 0x01, 0xC1, 7, 0, 0, 0, 0x0D, 0x40, 0, 0, 0, 0];
        assert_eq!(events(&plain), wanted);
        // Two parameters, then none.
        let ex = [2, 0, 0, 0, 0x01, 0xC1, 2, 0, 7, 0, 0, 0, 9, 0, 0, 0, 0x0D, 0x40, 0, 0];
        assert_eq!(events_ex(&ex), wanted);
        // Cut short.
        assert_eq!(events(&plain[..10]), wanted[..1]);
        assert_eq!(events_ex(&ex[..10]), []);
        assert_eq!(events(&[]), []);
    }

    #[test]
    fn views_are_read_and_kept_inside_the_picture() {
        let mut header = vec![0; 16];
        for v in [6000u16, 4000, 1500, 1000, 3000, 2000] {
            header.extend(v.to_be_bytes());
        }
        let v = view(&header).unwrap();
        assert_eq!(v, View { whole: (6000, 4000), area: (1500, 1000), corner: (2250, 1500) });
        assert_eq!(v.limits(), (4500, 3000));
        assert_eq!(v.moved((9999, 0)).corner, (4500, 0));
        assert_eq!(v.magnified(600).centre(), (3000, 2000));
        assert!(!v.magnified(0).is_magnified());
        assert_eq!(view(&[0; 64]), None);
        assert_eq!(view(&header[..20]), None);
    }

    #[test]
    fn the_picture_follows_the_header() {
        assert_eq!(picture(&[0, 0xFF, 0, 0xFF, 0xD8, 0xFF, 1]), Some(&[0xFF, 0xD8, 0xFF, 1][..]));
        assert_eq!(picture(&[0; 10]), None);
    }
}
