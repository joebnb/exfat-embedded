//! Shared on-disk rules from Microsoft exFAT §§2–4.
pub(crate) const MIN_VOLUME_BYTES: u64 = 1 << 20;
pub(crate) const MAX_CLUSTERS: u64 = (1 << 32) - 11;
pub(crate) const BOOT_SECTORS: u32 = 24;
pub(crate) const EOC: u32 = u32::MAX;

pub(crate) fn cluster_count(length: u64, heap: u32, spc: u32) -> u32 {
    (length.saturating_sub(u64::from(heap)) / u64::from(spc)).min(MAX_CLUSTERS) as u32
}

pub(crate) fn fat_sectors(clusters: u32, size: usize) -> u64 {
    ((u64::from(clusters) + 2) * 4).div_ceil(size as u64)
}

pub(crate) fn checksum_sector(mut sum: u32, index: u64, bytes: &[u8]) -> u32 {
    for (offset, &byte) in bytes.iter().enumerate() {
        if index != 0 || !matches!(offset, 106 | 107 | 112) {
            sum = sum.rotate_right(1).wrapping_add(u32::from(byte));
        }
    }
    sum
}
