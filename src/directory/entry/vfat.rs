//! Decode VFAT slots in disk order. Orphan LFN slots never hide a short entry.
use super::*;

pub(crate) const POS: [usize; 13] = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
pub(crate) fn checksum(alias: &[u8]) -> u8 {
    alias
        .iter()
        .fold(0u8, |n, b| n.rotate_right(1).wrapping_add(*b))
}

pub(crate) fn short_name(raw: &[u8], out: &mut [u16]) -> usize {
    let mut len = 0;
    for (part, lower) in [(&raw[..8], 8), (&raw[8..11], 16)] {
        if lower == 16 && part[0] != b' ' {
            out[len] = 46;
            len += 1
        }
        for &c in part.iter().take_while(|&&c| c != b' ') {
            let c = if len == 0 && c == 5 { 0xe5 } else { c };
            out[len] = u16::from(if raw[12] & lower != 0 {
                c.to_ascii_lowercase()
            } else {
                c
            });
            len += 1;
        }
    }
    len
}

pub(crate) fn equal(a: &[u16], b: &[u16]) -> bool {
    fn fold(u: u16) -> u16 {
        let Some(ch) = char::from_u32(u.into()) else {
            return u;
        };
        let mut upper = ch.to_uppercase();
        let first = upper.next().unwrap_or(ch);
        if upper.next().is_none() && first.len_utf16() == 1 {
            first as u16
        } else {
            u
        }
    }
    a.len() == b.len() && a.iter().zip(b).all(|(&x, &y)| x == y || fold(x) == fold(y))
}

#[derive(Default)]
pub(crate) struct LongName {
    left: u8,
    count: u8,
    sum: u8,
}

impl LongName {
    pub(crate) fn push(&mut self, set: &mut EntrySet, b: &[u8], loc: EntryLocator) -> bool {
        let e = &mut set.entry;
        if b[0] == 0xe5 {
            *self = Self::default();
            return false;
        }
        if b[11] == 0x0f {
            let ord = b[0] & !0x40;
            if b[0] & 0x40 != 0 {
                *self = Self {
                    left: ord,
                    count: ord,
                    sum: b[13],
                };
                e.name.fill(0xffff);
            }
            if !(1..=20).contains(&ord)
                || ord != self.left
                || b[13] != self.sum
                || b[12] != 0
                || le_u16(&b[26..]) != 0
            {
                *self = Self::default();
                return false;
            }
            e.entry_locs[(self.count - ord) as usize] = loc;
            self.left -= 1;
            for (index, pos) in POS.iter().enumerate() {
                let i = usize::from(ord - 1) * 13 + index;
                let u = le_u16(&b[*pos..]);
                if i < 255 {
                    e.name[i] = u
                } else if !matches!(u, 0 | 0xffff) {
                    *self = Self::default();
                    return false;
                }
            }
            return false;
        }
        let chain = core::mem::take(self);
        if b[11] & 8 != 0 || b[0] == b'.' {
            return false;
        }
        // VFAT omits the terminator when the name fills the last 13-unit slot.
        let capacity = (usize::from(chain.count) * 13).min(255);
        let len = e.name[..capacity]
            .iter()
            .position(|&u| u == 0)
            .unwrap_or(capacity);
        let long = chain.count != 0
            && chain.left == 0
            && chain.sum == checksum(&b[..11])
            && len.div_ceil(13) == usize::from(chain.count)
            && !e.name[..len].contains(&0xffff);
        let n = if long { chain.count } else { 0 };
        e.name_len = if long {
            len as u8
        } else {
            short_name(b, &mut e.name) as u8
        };
        e.entry_locs[n as usize] = loc;
        e.entry_count = n + 1;
        e.primary = loc;
        e.stream = loc;
        e.is_directory = b[11] & 16 != 0;
        e.read_only = b[11] & 1 != 0;
        e.no_fat_chain = false;
        e.first_cluster = (u32::from(le_u16(&b[20..]) & 0xfff) << 16) | u32::from(le_u16(&b[26..]));
        e.data_length = if e.is_directory {
            0
        } else {
            u64::from(le_u32(&b[28..]))
        };
        e.valid_length = e.data_length;
        e.created = ExfatTimestamp {
            date_time: le_u32(&b[14..]),
            ten_millis: b[13],
            utc_offset: 0,
        };
        e.modified = ExfatTimestamp {
            date_time: le_u32(&b[22..]),
            ten_millis: 0,
            utc_offset: 0,
        };
        e.accessed = ExfatTimestamp {
            date_time: u32::from(le_u16(&b[18..])) << 16,
            ten_millis: 0,
            utc_offset: 0,
        };
        true
    }
}
