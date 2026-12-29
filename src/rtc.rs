//! Hardware-independent local calendar values.
//!
//! ```no_run
//! use exfat_embedded::{FileSystem, RtcTime};
//!
//! fn configure<D>(fs: &mut FileSystem<D>, board_time: fn() -> Option<RtcTime>) {
//!     fs.set_clock(board_time);
//! }
//! ```

use crate::{ExfatTimestamp, FileSystem};

/// Local wall time supplied by a board RTC. Invalid samples are ignored.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RtcTime {
    /// Year (1980–2107), month (1–12), day (1–31).
    pub date: (u16, u8, u8),
    /// Hours (0–23), minutes, seconds (0–59).
    pub time: (u8, u8, u8),
    /// Fractional milliseconds (0–999), rounded down to 10 ms.
    pub milliseconds: u16,
    /// Local minus UTC in minutes, including daylight saving, when known.
    pub utc_offset_minutes: Option<i16>,
}

impl RtcTime {
    /// Validate the calendar and encode the on-disk fields.
    pub fn encode(self) -> Option<ExfatTimestamp> {
        let (year, month, day) = self.date;
        let (hour, minute, second) = self.time;
        let leap =
            year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
        let days = match month {
            2 if leap => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            1..=12 => 31,
            _ => return None,
        };
        if !(1980..=2107).contains(&year)
            || !(1..=days).contains(&day)
            || hour >= 24
            || minute >= 60
            || second >= 60
            || self.milliseconds >= 1000
        {
            return None;
        }
        let utc_offset = match self.utc_offset_minutes {
            None => 0,
            Some(n) if n % 15 == 0 && (-960..=945).contains(&n) => 0x80 | ((n / 15) as u8 & 0x7f),
            _ => return None,
        };
        Some(ExfatTimestamp {
            date_time: (u32::from(year - 1980) << 25)
                | (u32::from(month) << 21)
                | (u32::from(day) << 16)
                | (u32::from(hour) << 11)
                | (u32::from(minute) << 5)
                | u32::from(second / 2),
            ten_millis: (second % 2) * 100 + (self.milliseconds / 10) as u8,
            utc_offset,
        })
    }
}

impl<D> FileSystem<D> {
    /// Register a synchronous clock for creation and modification. Return
    /// None when the RTC is unavailable. Reads never cause access-time writes.
    pub fn set_clock(&mut self, clock: fn() -> Option<RtcTime>) {
        self.clock = Some(clock);
    }
    /// Stop sampling the RTC. Existing timestamps are retained.
    pub fn clear_clock(&mut self) {
        self.clock = None;
    }

    pub(crate) fn now(&self) -> Option<ExfatTimestamp> {
        (self.clock?)()?.encode()
    }

    pub(crate) fn creation_time(&self) -> ExfatTimestamp {
        self.now().unwrap_or(ExfatTimestamp {
            date_time: 0x0021_0000,
            ten_millis: 0,
            utc_offset: 0,
        })
    }
}

pub(crate) fn modified(row: &mut [u8], stamp: ExfatTimestamp) {
    row[12..16].copy_from_slice(&stamp.date_time.to_le_bytes());
    row[21] = stamp.ten_millis;
    row[23] = stamp.utc_offset;
}
