//! The local date and time, for the journal and the lessons.

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Stamp {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
}

impl Stamp {
    pub fn now() -> Self {
        // SAFETY: `localtime_r` fills the struct it is given from the time it is given.
        let t = unsafe {
            let now = libc::time(std::ptr::null_mut());
            let mut t: libc::tm = std::mem::zeroed();
            libc::localtime_r(&now, &mut t);
            t
        };
        Self {
            year: (t.tm_year + 1900) as u16,
            month: (t.tm_mon + 1) as u16,
            day: t.tm_mday as u16,
            hour: t.tm_hour as u16,
            minute: t.tm_min as u16,
            second: t.tm_sec as u16,
        }
    }

    /// `2026-12-19`
    pub fn date(&self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    /// `2026-12`
    pub fn month(&self) -> String {
        format!("{:04}-{:02}", self.year, self.month)
    }

    /// `14:05`
    pub fn hm(&self) -> String {
        format!("{:02}:{:02}", self.hour, self.minute)
    }

    /// `2026-12-19 14:05:09`
    pub fn full(&self) -> String {
        format!("{} {}:{:02}", self.date(), self.hm(), self.second)
    }

    /// Reads back what `full` wrote.
    pub fn parse(text: &str) -> Option<Self> {
        let (date, time) = text.trim().split_once(' ')?;
        let mut d = date.split('-').map(|p| p.parse::<u16>());
        let mut t = time.split(':').map(|p| p.parse::<u16>());
        Some(Self {
            year: d.next()?.ok()?,
            month: d.next()?.ok()?,
            day: d.next()?.ok()?,
            hour: t.next()?.ok()?,
            minute: t.next()?.ok()?,
            second: t.next().and_then(Result::ok).unwrap_or(0),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_round_trip() {
        let s = Stamp {
            year: 2026,
            month: 12,
            day: 9,
            hour: 7,
            minute: 5,
            second: 3,
        };
        assert_eq!(s.full(), "2026-12-09 07:05:03");
        assert_eq!(Stamp::parse(&s.full()), Some(s));
    }
}
