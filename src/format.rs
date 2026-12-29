//! Destructive, allocation-free formatter for a single exFAT partition.
//!
//! The formatter creates one MBR basic-data partition spanning all available
//! sectors after LBA 0. It is deliberately exclusive: callers must own the
//! device exclusively and surface an explicit confirmation before invoking it.

use crate::core::boot::{
    BOOT_SECTORS, EOC, MIN_VOLUME_BYTES, checksum_sector, cluster_count, fat_sectors,
};
use crate::{AsyncBlockDevice, Error, Scratch};

const FAT_OFFSET: u32 = BOOT_SECTORS;

// ASCII mappings followed by a compressed identity run through U+FFFF.
const UPCASE_BYTES: u64 = (128 + 2) * 2;

/// Erase the previous filesystem metadata and create a fresh exFAT volume.
///
/// This is intentionally a whole-device operation. It installs an MBR with a
/// single type-0x07 partition at LBA 1 and does not preserve any prior data,
/// partition table, volume label, or files.
pub async fn format_exfat<D: AsyncBlockDevice>(
    device: &mut D,
    scratch: &mut Scratch<'_>,
) -> Result<(), Error<D::Error>> {
    format_exfat_with_progress(device, scratch, |_, _| {}).await
}

/// Same destructive operation as [format_exfat]. Reports completed and total
/// metadata sectors in batches. Completion is reported only after flush.
pub async fn format_exfat_with_progress<D: AsyncBlockDevice>(
    device: &mut D,
    scratch: &mut Scratch<'_>,
    report: impl FnMut(u64, u64),
) -> Result<(), Error<D::Error>> {
    format_volume(device, scratch, report, false).await
}

/// Replace all partitions with a single empty exFAT volume. Leaves old file
/// contents and unused FAT sectors on the medium. This is not a secure erase.
/// Reports completed and total metadata sectors as in [format_exfat_with_progress].
pub async fn quick_format_exfat<D: AsyncBlockDevice>(
    device: &mut D,
    scratch: &mut Scratch<'_>,
    report: impl FnMut(u64, u64),
) -> Result<(), Error<D::Error>> {
    format_volume(device, scratch, report, true).await
}

async fn format_volume<D: AsyncBlockDevice>(
    device: &mut D,
    scratch: &mut Scratch<'_>,
    mut report: impl FnMut(u64, u64),
    quick: bool,
) -> Result<(), Error<D::Error>> {
    let size = device.sector_size();
    if size != 512 {
        return Err(Error::UnsupportedSectorSize);
    }
    scratch
        .require(size)
        .map_err(|_| Error::InvalidSectorSize)?;
    let total = device.sector_count();
    if total <= MIN_VOLUME_BYTES / 512 || total - 1 > u64::from(u32::MAX) {
        return Err(Error::InvalidPartitionTable);
    }
    let layout = Layout::new(total - 1);
    let sectors_per_cluster = layout.spc;
    let reserved_clusters = layout.reserved_clusters();
    if reserved_clusters > layout.clusters {
        return Err(Error::Corrupt);
    }

    // The bitmap controls allocation. Only system chains need FAT entries
    // on an empty volume. Keep the full FAT extent in both boot regions.
    let fat_writes = if quick {
        (reserved_clusters + 2).div_ceil(128)
    } else {
        layout.fat
    };
    let boot = 1 + u64::from(BOOT_SECTORS);
    let total_writes = boot
        + u64::from(fat_writes)
        + layout.bitmap_bytes().div_ceil(512)
        + 1
        + u64::from(sectors_per_cluster);
    let mut completed = 0;
    let mut advance = |count: u64| {
        completed += count;
        report(completed, total_writes);
    };
    write_mbr(device, scratch, layout.length as u32).await?;
    for start in [1, 13] {
        let checksum = write_boot_region(device, scratch, start, &layout).await?;
        write_boot_checksum(device, scratch, start + 11, checksum).await?;
    }
    advance(boot);
    write_fat(&mut advance, device, scratch, fat_writes, &layout).await?;
    write_bitmap(&mut advance, device, scratch, &layout).await?;
    let upcase_checksum = write_upcase(device, scratch, &layout).await?;
    advance(1);
    // Old directory entries beyond the first sector must never reappear
    // as the new directory grows. Publish the first sector last.
    let root = layout.cluster_lba(2);
    scratch.sector(512).fill(0);
    for offset in 1..sectors_per_cluster {
        device
            .write_sector(root + u64::from(offset), scratch.sector(512))
            .await
            .map_err(Error::Device)?;
        advance(1);
    }
    write_root(device, scratch, &layout, upcase_checksum).await?;
    device.flush().await.map_err(Error::Device)?;
    advance(1);
    Ok(())
}

fn cluster_sectors(sectors: u64) -> u32 {
    // Trade more slack in small files for fewer single-block writes on large cards.
    if sectors >= 64 * 1024 * 1024 {
        256
    } else if sectors >= 8 * 1024 * 1024 {
        128
    } else if sectors >= 1_048_576 {
        64
    } else if sectors >= 131_072 {
        16
    } else {
        1
    }
}

// One partition at LBA 1, root at cluster 2, bitmap at cluster 3,
// followed by the single-cluster compressed UpCase table.
struct Layout {
    length: u64,
    spc: u32,
    fat: u32,
    heap: u32,
    clusters: u32,
}
impl Layout {
    fn new(sectors: u64) -> Self {
        let spc = cluster_sectors(sectors);
        // Find the smallest FAT that covers the remaining heap. Iterating
        // fat = required(fat) can oscillate between adjacent sector counts.
        let mut low = 1;
        let mut high = fat_sectors(cluster_count(sectors, FAT_OFFSET, spc), 512) as u32;
        while low < high {
            let mid = low + (high - low) / 2;
            let clusters = cluster_count(sectors, FAT_OFFSET + mid, spc);
            if fat_sectors(clusters, 512) > u64::from(mid) {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        let heap = FAT_OFFSET + low;
        Self {
            length: sectors,
            spc,
            fat: low,
            heap,
            clusters: cluster_count(sectors, heap, spc),
        }
    }
    fn bitmap_bytes(&self) -> u64 {
        u64::from(self.clusters).div_ceil(8)
    }
    fn upcase(&self) -> u32 {
        3 + self.bitmap_bytes().div_ceil(512 * u64::from(self.spc)) as u32
    }
    fn reserved_clusters(&self) -> u32 {
        self.upcase() - 1
    }
    fn cluster_lba(&self, cluster: u32) -> u64 {
        1 + u64::from(self.heap) + u64::from(cluster - 2) * u64::from(self.spc)
    }
}

async fn write_mbr<D: AsyncBlockDevice>(
    device: &mut D,
    scratch: &mut Scratch<'_>,
    sectors: u32,
) -> Result<(), Error<D::Error>> {
    let out = scratch.sector(512);
    out.fill(0);
    out[446 + 4] = 0x07;
    out[454..458].copy_from_slice(&1u32.to_le_bytes());
    out[458..462].copy_from_slice(&sectors.to_le_bytes());
    out[510..512].copy_from_slice(&[0x55, 0xaa]);
    device.write_sector(0, out).await.map_err(Error::Device)
}

async fn write_boot_region<D: AsyncBlockDevice>(
    device: &mut D,
    scratch: &mut Scratch<'_>,
    start: u64,
    layout: &Layout,
) -> Result<u32, Error<D::Error>> {
    let Layout {
        length,
        fat,
        heap,
        clusters,
        spc,
    } = *layout;
    let mut checksum = 0u32;
    for sector in 0..11u64 {
        let out = scratch.sector(512);
        out.fill(0);
        if sector == 0 {
            out[..3].copy_from_slice(&[0xeb, 0x76, 0x90]);
            out[3..11].copy_from_slice(b"EXFAT   ");
            out[64..72].copy_from_slice(&1u64.to_le_bytes());
            out[72..80].copy_from_slice(&length.to_le_bytes());
            out[80..84].copy_from_slice(&FAT_OFFSET.to_le_bytes());
            out[84..88].copy_from_slice(&fat.to_le_bytes());
            out[88..92].copy_from_slice(&heap.to_le_bytes());
            out[92..96].copy_from_slice(&clusters.to_le_bytes());
            out[96..100].copy_from_slice(&2u32.to_le_bytes());
            out[100..104].copy_from_slice(&0x5445_5359u32.to_le_bytes());
            out[104..106].copy_from_slice(&0x0100u16.to_le_bytes());
            out[108] = 9;
            out[109] = spc.trailing_zeros() as u8;
            out[110] = 1;
            out[111] = 0x80;
            out[112] = 0xff; // PercentInUse is not tracked on disk.
            // The exFAT specification requires unused boot code bytes to be
            // initialized to F4 rather than left as zero.  Some desktop
            // implementations validate this even though our own boot parser
            // does not execute boot code.
            out[120..510].fill(0xf4);
            out[510..512].copy_from_slice(&[0x55, 0xaa]);
        } else if sector <= 8 {
            // Extended boot sectors carry a 32-bit little-endian
            // ExtendedBootSignature (AA550000h), not a normal MBR signature.
            out[508..512].copy_from_slice(&[0x00, 0x00, 0x55, 0xaa]);
        }
        // Sectors 9 and 10 are, respectively, OEM Parameters and Reserved.
        // With no OEM parameters they must remain entirely zero (a sequence
        // of Null Parameters); writing 55 AA into either violates the on-disk
        // format and is rejected by stricter host implementations.
        checksum = checksum_sector(checksum, sector, out);
        device
            .write_sector(start + sector, out)
            .await
            .map_err(Error::Device)?;
    }
    Ok(checksum)
}

async fn write_boot_checksum<D: AsyncBlockDevice>(
    device: &mut D,
    scratch: &mut Scratch<'_>,
    lba: u64,
    checksum: u32,
) -> Result<(), Error<D::Error>> {
    let out = scratch.sector(512);
    for word in out.chunks_exact_mut(4) {
        word.copy_from_slice(&checksum.to_le_bytes());
    }
    device.write_sector(lba, out).await.map_err(Error::Device)
}

async fn write_fat<D: AsyncBlockDevice>(
    advance: &mut impl FnMut(u64),
    device: &mut D,
    scratch: &mut Scratch<'_>,
    fat_len: u32,
    layout: &Layout,
) -> Result<(), Error<D::Error>> {
    let upcase = layout.upcase();
    let batch_sectors = (scratch.len() / 512).max(1) as u32;
    let mut first_sector = 0u32;
    while first_sector < fat_len {
        let count = (fat_len - first_sector).min(batch_sectors);
        let out = scratch.sectors(512);
        for offset in 0..count {
            let sector = first_sector + offset;
            let data = &mut out[offset as usize * 512..(offset as usize + 1) * 512];
            data.fill(0);
            for index in 0..128u32 {
                let cluster = sector * 128 + index;
                if cluster > upcase {
                    break; // Remaining entries are already zero.
                }
                let value = if cluster == 0 {
                    0xffff_fff8
                } else if (3..upcase - 1).contains(&cluster) {
                    cluster + 1
                } else {
                    EOC
                };
                data[index as usize * 4..index as usize * 4 + 4]
                    .copy_from_slice(&value.to_le_bytes());
            }
        }
        device
            .write_sectors(
                1 + u64::from(FAT_OFFSET + first_sector),
                &out[..count as usize * 512],
            )
            .await
            .map_err(Error::Device)?;
        advance(u64::from(count));
        first_sector += count;
    }
    Ok(())
}

async fn write_bitmap<D: AsyncBlockDevice>(
    advance: &mut impl FnMut(u64),
    device: &mut D,
    scratch: &mut Scratch<'_>,
    layout: &Layout,
) -> Result<(), Error<D::Error>> {
    let mut left = layout.bitmap_bytes();
    let mut lba = layout.cluster_lba(3);
    let reserved = layout.reserved_clusters();
    let first_lba = lba;
    while left > 0 {
        let count = core::cmp::min(left.div_ceil(512), (scratch.len() / 512) as u64) as usize;
        let out = scratch.sectors(512);
        out[..count * 512].fill(0);
        if lba == first_lba {
            for bit in 0..reserved {
                out[(bit / 8) as usize] |= 1 << (bit % 8);
            }
        }
        device
            .write_sectors(lba, &out[..count * 512])
            .await
            .map_err(Error::Device)?;
        let written = core::cmp::min(left, (count * 512) as u64);
        left -= written;
        advance(count as u64);
        lba += count as u64;
    }
    Ok(())
}
async fn write_upcase<D: AsyncBlockDevice>(
    device: &mut D,
    scratch: &mut Scratch<'_>,
    layout: &Layout,
) -> Result<u32, Error<D::Error>> {
    let out = scratch.sector(512);
    out.fill(0);
    for (code, word) in out[..256].chunks_exact_mut(2).enumerate() {
        word.copy_from_slice(&u16::from((code as u8).to_ascii_uppercase()).to_le_bytes());
    }
    out[256..258].copy_from_slice(&0xffff_u16.to_le_bytes());
    out[258..260].copy_from_slice(&0xff80_u16.to_le_bytes());
    let sum = out[..UPCASE_BYTES as usize]
        .iter()
        .fold(0u32, |sum, &byte| {
            sum.rotate_right(1).wrapping_add(u32::from(byte))
        });
    device
        .write_sector(layout.cluster_lba(layout.upcase()), out)
        .await
        .map_err(Error::Device)?;
    Ok(sum)
}
async fn write_root<D: AsyncBlockDevice>(
    device: &mut D,
    scratch: &mut Scratch<'_>,
    layout: &Layout,
    checksum: u32,
) -> Result<(), Error<D::Error>> {
    let out = scratch.sector(512);
    out.fill(0);
    out[0] = 0x81;
    out[20..24].copy_from_slice(&3u32.to_le_bytes());
    out[24..32].copy_from_slice(&layout.bitmap_bytes().to_le_bytes());
    out[32] = 0x82;
    out[36..40].copy_from_slice(&checksum.to_le_bytes());
    out[52..56].copy_from_slice(&layout.upcase().to_le_bytes());
    out[56..64].copy_from_slice(&UPCASE_BYTES.to_le_bytes());
    device
        .write_sector(layout.cluster_lba(2), out)
        .await
        .map_err(Error::Device)
}
