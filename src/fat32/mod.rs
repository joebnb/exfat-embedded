//! Microsoft FAT32 BPB, 28-bit FAT entries and FSInfo.
use crate::{Error, Geometry, Partition};
mod format;
pub(crate) use format::format;

pub(crate) const MIN: u32 = 65525;
const MAX: u32 = 0x0fff_ffef - 1;
pub(crate) const MASK: u32 = 0x0fff_ffff;

pub(crate) struct Fat32 {
    pub mirrored: bool,
    pub aliases: bool,
    pub fs_info: Option<u64>,
    // FSInfo is a hint, never used as the source for allocation decisions.
    pub pending_free: Option<u32>,
}

fn word(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}
fn dword(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}

pub(crate) fn looks_like(b: &[u8]) -> bool {
    (b[0] == 0xe9 || (b[0] == 0xeb && b[2] == 0x90))
        && word(b, 11) as usize == b.len()
        && word(b, 17) == 0
        && word(b, 22) == 0
        && b[510..512] == [0x55, 0xaa]
}

pub(crate) fn parse<E>(partition: Partition, b: &[u8]) -> Result<(Geometry, Fat32), Error<E>> {
    let spc = u32::from(b[13]);
    let reserved = u32::from(word(b, 14));
    let fats = b[16];
    let length = dword(b, 32);
    let fat = dword(b, 36);
    let flags = word(b, 40);
    let mirrored = flags & 0x80 == 0;
    let active = if mirrored { 0 } else { (flags & 15) as u8 };
    let root = dword(b, 44);
    let info = u32::from(word(b, 48));
    if !looks_like(b)
        || !spc.is_power_of_two()
        || spc * b.len() as u32 > 32768
        || reserved == 0
        || !(1..=2).contains(&fats)
        || active >= fats
        || word(b, 19) != 0
        || word(b, 42) != 0
        || u64::from(length) > partition.sector_count
    {
        return Err(Error::BootGeometryCorrupt);
    }
    let heap = fat
        .checked_mul(u32::from(fats))
        .and_then(|n| n.checked_add(reserved))
        .ok_or(Error::BootGeometryCorrupt)?;
    let count = length.saturating_sub(heap) / spc;
    if !(MIN..=MAX).contains(&count)
        || !(2..count + 2).contains(&root)
        || u64::from(fat) * (b.len() as u64) < (u64::from(count) + 2) * 4
    {
        return Err(Error::BootGeometryCorrupt);
    }
    let geometry = Geometry {
        partition,
        bytes_per_sector: b.len() as u16,
        sectors_per_cluster: spc,
        fat_offset: reserved,
        fat_length: fat,
        number_of_fats: fats,
        active_fat: active,
        cluster_heap_offset: heap,
        cluster_count: count,
        root_cluster: root,
    };
    Ok((
        geometry,
        Fat32 {
            mirrored,
            aliases: true,
            pending_free: None,
            fs_info: (1..reserved)
                .contains(&info)
                .then(|| partition.first_lba + u64::from(info)),
        },
    ))
}
mod allocation;
