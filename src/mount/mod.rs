//! Volume mounting and media discovery.

use crate::core::boot::{self, EOC};
use crate::{AllocationBitmap, AsyncBlockDevice, Error, Geometry, Partition, Scratch, UpCaseTable};

/// Read-only metadata discovered while mounting an exFAT volume.
pub struct Volume {
    pub(crate) geometry: Geometry,
    pub(crate) bitmap: AllocationBitmap,
    pub(crate) upcase: UpCaseTable,
    // ASCII case folding never reads the on-volume UpCase table. Keep track
    // of a deferred validation failure so non-ASCII operations can reject it
    // instead of consuming a corrupt mapping.
    pub(crate) upcase_valid: bool,
    pub(crate) usage_unknown: bool,
    pub(crate) label: VolumeLabel,
}

/// UTF-16 exFAT volume label (at most 11 code units).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VolumeLabel {
    units: [u16; 11],
    len: u8,
}

impl VolumeLabel {
    /// Empty label used when the volume has no label entry.
    pub const EMPTY: Self = Self {
        units: [0; 11],
        len: 0,
    };
    /// Label as UTF-16 units.
    pub fn utf16(&self) -> &[u16] {
        &self.units[..usize::from(self.len)]
    }
}

impl Volume {
    /// Parsed boot-sector geometry.
    pub fn geometry(&self) -> Geometry {
        self.geometry
    }
    /// Active allocation-bitmap location.
    pub fn allocation_bitmap(&self) -> AllocationBitmap {
        self.bitmap
    }
    /// UpCase-table location and checksum.
    pub fn upcase_table(&self) -> UpCaseTable {
        self.upcase
    }
    /// Whether the complete on-volume UpCase table passed validation.
    pub fn upcase_is_valid(&self) -> bool {
        self.upcase_valid
    }
    /// Optional volume label stored in the root directory.
    pub fn label(&self) -> VolumeLabel {
        self.label
    }

    /// Validate and discover an exFAT volume on `device`.
    pub async fn mount<D: AsyncBlockDevice>(
        device: &mut D,
        scratch: &mut Scratch<'_>,
    ) -> Result<Self, Error<D::Error>> {
        let partition = discover(device, scratch).await?;
        Self::mount_partition(device, partition, scratch).await
    }

    pub(crate) async fn mount_partition<D: AsyncBlockDevice>(
        device: &mut D,
        partition: Partition,
        scratch: &mut Scratch<'_>,
    ) -> Result<Self, Error<D::Error>> {
        let size = device.sector_size();
        // exFAT keeps a complete backup boot region immediately after the
        // primary one. A torn metadata write may leave the primary's checksum
        // invalid while the backup remains intact; mount from that verified
        // copy rather than treating a recoverable volume as unformatted.
        let geometry = match read_boot(device, partition, 0, scratch, size).await {
            Ok(geometry) => geometry,
            Err(Error::Device(error)) => return Err(Error::Device(error)),
            Err(primary) => match read_boot(device, partition, 12, scratch, size).await {
                Ok(geometry) => geometry,
                Err(Error::Device(error)) => return Err(Error::Device(error)),
                Err(_) => return Err(primary),
            },
        };
        let (bitmap, upcase, label) = discover_root_system_entries(device, geometry, scratch)
            .await
            .map_err(|error| match error {
                Error::Corrupt => Error::RootDirectoryCorrupt,
                error => error,
            })?;
        // ASCII has a fixed exFAT case mapping and does not consume this
        // table. Defer an on-media table-validation failure so a removable
        // volume with only that auxiliary metadata damaged can still service
        // ASCII paths (for example, recorder CSV export). Device errors still
        // fail the mount, and any non-ASCII lookup is rejected below.
        let upcase_valid = match scan_upcase(device, geometry, upcase, None, scratch).await {
            Ok(_) => true,
            Err(Error::Device(error)) => return Err(Error::Device(error)),
            Err(_) => false,
        };
        Ok(Self {
            geometry,
            bitmap,
            upcase,
            upcase_valid,
            usage_unknown: false,
            label,
        })
    }
}

// Mount verifies the entire table. Later lookups stop at the requested
// mapping and read each sector at most once, even for fragmented tables.
pub(crate) async fn scan_upcase<D: AsyncBlockDevice>(
    device: &mut D,
    geometry: Geometry,
    table: UpCaseTable,
    wanted: Option<u16>,
    scratch: &mut Scratch<'_>,
) -> Result<Option<u16>, Error<D::Error>> {
    if table.first_cluster < 2 || table.byte_length == 0 || !table.byte_length.is_multiple_of(2) {
        return Err(Error::UpcaseDescriptorInvalid {
            first_cluster: table.first_cluster,
            byte_length: table.byte_length,
        });
    }
    let sector_size = usize::from(geometry.bytes_per_sector);
    let mut remaining = table.byte_length;
    let mut cluster = table.first_cluster;
    let mut visited = 0u32;
    let mut checksum = 0u32;
    let mut code = 0u32;
    let mut run = false;
    while remaining != 0 {
        visited = visited.checked_add(1).ok_or(Error::Corrupt)?;
        if visited > geometry.cluster_count {
            return Err(Error::Corrupt);
        }
        let lba = geometry.cluster_lba(cluster).ok_or(Error::Corrupt)?;
        for sector in 0..geometry.sectors_per_cluster {
            if remaining == 0 {
                break;
            }
            device
                .read_sector(lba + u64::from(sector), scratch.sector(sector_size))
                .await
                .map_err(Error::Device)?;
            let count = ::core::cmp::min(remaining, sector_size as u64) as usize;
            let bytes = &scratch.sector(sector_size)[..count];
            if wanted.is_none() {
                for &byte in bytes {
                    checksum = checksum.rotate_right(1).wrapping_add(u32::from(byte));
                }
            }
            for word in bytes.chunks_exact(2) {
                let value = u16::from_le_bytes([word[0], word[1]]);
                if run {
                    let end = code + u32::from(value);
                    if value == 0
                        || end > 0x10000
                        || (code <= u32::from(b'z') && end > u32::from(b'a'))
                    {
                        return Err(Error::UpcaseTableCorrupt);
                    }
                    if wanted.is_some_and(|unit| (code..end).contains(&u32::from(unit))) {
                        return Ok(wanted);
                    }
                    code = end;
                    run = false;
                } else if value == 0xffff && code != 0xffff {
                    run = true;
                } else {
                    if code >= 0x10000
                        || (code < 128 && value != u16::from((code as u8).to_ascii_uppercase()))
                    {
                        return Err(Error::UpcaseTableCorrupt);
                    }
                    if wanted.map(u32::from) == Some(code) {
                        return Ok(Some(value));
                    }
                    code += 1;
                }
            }
            remaining -= count as u64;
        }
        if remaining != 0 {
            let current_cluster = cluster;
            let (next_cluster, fat_lba, raw) =
                next_cluster_on(device, geometry, cluster, scratch).await?;
            cluster = next_cluster;
            if !(2..geometry.cluster_count.saturating_add(2)).contains(&cluster) {
                return Err(Error::UpcaseChainInvalid {
                    cluster: current_cluster,
                    next_cluster: cluster,
                    fat_lba,
                    raw,
                });
            }
        }
    }
    if checksum != table.checksum {
        return Err(Error::UpcaseChecksumMismatch {
            expected: table.checksum,
            actual: checksum,
        });
    }
    if run || code != 0x10000 {
        return Err(Error::UpcaseTableCorrupt);
    }
    Ok(None)
}

async fn discover_root_system_entries<D: AsyncBlockDevice>(
    device: &mut D,
    geometry: Geometry,
    scratch: &mut Scratch<'_>,
) -> Result<(AllocationBitmap, UpCaseTable, VolumeLabel), Error<D::Error>> {
    let sector_size = usize::from(geometry.bytes_per_sector);
    let mut bitmap_ids = 0u8;
    let mut label_seen = false;
    let mut bitmap = None;
    let mut upcase = None;
    let mut label = VolumeLabel::EMPTY;
    let mut cluster = geometry.root_cluster;
    let mut visited = 0u32;
    'root: loop {
        visited = visited.checked_add(1).ok_or(Error::Corrupt)?;
        if visited > geometry.cluster_count {
            return Err(Error::Corrupt);
        }
        let lba = geometry.cluster_lba(cluster).ok_or(Error::Corrupt)?;
        for sector in 0..geometry.sectors_per_cluster {
            device
                .read_sector(lba + u64::from(sector), scratch.sector(sector_size))
                .await
                .map_err(Error::Device)?;
            for entry in scratch.sector(sector_size).chunks_exact(32) {
                match entry[0] {
                    0x00 => break 'root,
                    0x81 => {
                        if entry[1] & !1 != 0 {
                            return Err(Error::Corrupt);
                        }
                        let identifier = usize::from(entry[1] & 1);
                        if identifier >= usize::from(geometry.number_of_fats) {
                            return Err(Error::Corrupt);
                        }
                        if bitmap_ids & (1 << identifier) != 0 {
                            return Err(Error::Corrupt);
                        }
                        bitmap_ids |= 1 << identifier;
                        if identifier == usize::from(geometry.active_fat) {
                            bitmap = Some(AllocationBitmap {
                                first_cluster: le_u32(&entry[20..24]),
                                byte_length: le_u64(&entry[24..32]),
                            });
                        }
                    }
                    0x82 => {
                        if upcase.is_some() {
                            return Err(Error::Corrupt);
                        }
                        upcase = Some(UpCaseTable {
                            checksum: le_u32(&entry[4..8]),
                            first_cluster: le_u32(&entry[20..24]),
                            byte_length: le_u64(&entry[24..32]),
                        })
                    }
                    0x83 => {
                        if label_seen || entry[1] > 11 {
                            return Err(Error::Corrupt);
                        }
                        label_seen = true;
                        let len = usize::from(entry[1]);
                        let mut units = [0u16; 11];
                        for (index, word) in entry[2..24].chunks_exact(2).take(len).enumerate() {
                            units[index] = u16::from_le_bytes(word.try_into().unwrap());
                        }
                        label = VolumeLabel {
                            units,
                            len: len as u8,
                        };
                    }
                    _ => {}
                }
                // Keep scanning until the end marker so the volume label is
                // discovered even when it follows the system descriptors.
            }
        }
        let (next_cluster, _, _) = next_cluster_on(device, geometry, cluster, scratch).await?;
        cluster = next_cluster;
        if cluster == EOC {
            break;
        }
    }
    let (bitmap, upcase) = bitmap.zip(upcase).ok_or(Error::Corrupt)?;
    if bitmap_ids != (1 << geometry.number_of_fats) - 1
        || geometry.cluster_lba(bitmap.first_cluster).is_none()
        || bitmap.first_cluster == geometry.root_cluster
        || bitmap.first_cluster == upcase.first_cluster
        || bitmap.byte_length < u64::from(geometry.cluster_count).div_ceil(8)
        || bitmap.byte_length
            > u64::from(geometry.cluster_count) * u64::from(geometry.bytes_per_cluster())
    {
        return Err(Error::Corrupt);
    }
    Ok((bitmap, upcase, label))
}

async fn next_cluster_on<D: AsyncBlockDevice>(
    device: &mut D,
    geometry: Geometry,
    cluster: u32,
    scratch: &mut Scratch<'_>,
) -> Result<(u32, u64, [u8; 4]), Error<D::Error>> {
    let sector_size = usize::from(geometry.bytes_per_sector);
    let byte = u64::from(cluster) * 4;
    let lba = geometry.fat_lba_for_byte(byte).ok_or(Error::Corrupt)?;
    let offset = byte as usize % sector_size;
    device
        .read_sector(lba, scratch.sector(sector_size))
        .await
        .map_err(Error::Device)?;
    let raw: [u8; 4] = scratch.sector(sector_size)[offset..offset + 4]
        .try_into()
        .unwrap();
    Ok((u32::from_le_bytes(raw), lba, raw))
}

async fn read_boot<D: AsyncBlockDevice>(
    device: &mut D,
    partition: Partition,
    boot_offset: u64,
    scratch: &mut Scratch<'_>,
    sector_size: usize,
) -> Result<Geometry, Error<D::Error>> {
    if partition.sector_count < boot_offset + 12 {
        return Err(Error::InvalidBootSector);
    }
    let start = partition.first_lba + boot_offset;
    // VolumeFlags and PercentInUse in the backup are stale (§3.1).
    device
        .read_sector(partition.first_lba, scratch.sector(sector_size))
        .await
        .map_err(Error::Device)?;
    let active = scratch.sector(sector_size)[106] & 1;
    if boot_offset != 0 {
        device
            .read_sector(start, scratch.sector(sector_size))
            .await
            .map_err(Error::Device)?;
        scratch.sector(sector_size)[106] = active;
        scratch.sector(sector_size)[112] = 0xff;
    }
    // Parse the same bytes we checksum. Do not use the geometry for any
    // addressing until the entire boot region has been verified.
    let first = scratch.sector(sector_size);
    let geometry = parse_boot(partition, first, sector_size);
    let mut checksum = boot::checksum_sector(0, 0, first);
    for sector_index in 1..11u64 {
        device
            .read_sector(start + sector_index, scratch.sector(sector_size))
            .await
            .map_err(Error::Device)?;
        let bytes = scratch.sector(sector_size);
        if (1..=8).contains(&sector_index) && bytes[sector_size - 4..] != [0, 0, 0x55, 0xaa] {
            return Err(Error::InvalidBootSector);
        }
        checksum = boot::checksum_sector(checksum, sector_index, bytes);
    }
    device
        .read_sector(start + 11, scratch.sector(sector_size))
        .await
        .map_err(Error::Device)?;
    if scratch
        .sector(sector_size)
        .chunks_exact(4)
        .any(|word| le_u32(word) != checksum)
    {
        return Err(Error::InvalidBootSector);
    }
    geometry.map_err(|error| match error {
        Error::Corrupt => Error::BootGeometryCorrupt,
        error => error,
    })
}

fn checked_sector_size<E>(size: usize) -> Result<usize, Error<E>> {
    match size {
        512 | 1024 | 2048 | 4096 => Ok(size),
        _ => Err(Error::UnsupportedSectorSize),
    }
}

fn mbr_partition<E>(sector: &[u8]) -> Result<Partition, Error<E>> {
    if sector.len() < 512 || sector[510] != 0x55 || sector[511] != 0xaa {
        return Err(Error::InvalidPartitionTable);
    }
    for entry in sector[446..510].chunks_exact(16) {
        if matches!(entry[4], 0x07 | 0x0b | 0x0c) {
            let first_lba = le_u32(&entry[8..12]) as u64;
            let sector_count = le_u32(&entry[12..16]) as u64;
            if first_lba != 0 && sector_count != 0 {
                return Ok(Partition {
                    first_lba,
                    sector_count,
                });
            }
        }
    }
    Err(Error::PartitionNotFound)
}

fn has_protective_mbr(sector: &[u8]) -> bool {
    sector.len() >= 512
        && sector[446..510]
            .chunks_exact(16)
            .any(|entry| entry[4] == 0xee)
}

async fn gpt_partition<D: AsyncBlockDevice>(
    device: &mut D,
    scratch: &mut Scratch<'_>,
    sector_size: usize,
) -> Result<Partition, Error<D::Error>> {
    if device.sector_count() < 2 {
        return Err(Error::InvalidGpt);
    }
    device
        .read_sector(1, scratch.sector(sector_size))
        .await
        .map_err(Error::Device)?;
    let header = scratch.sector(sector_size);
    if &header[..8] != b"EFI PART" {
        return Err(Error::InvalidGpt);
    }
    let header_size = le_u32(&header[12..16]) as usize;
    if !(92..=sector_size).contains(&header_size) {
        return Err(Error::InvalidGpt);
    }
    let expected_header_crc = le_u32(&header[16..20]);
    header[16..20].fill(0);
    if crc32(&header[..header_size]) != expected_header_crc {
        return Err(Error::InvalidGpt);
    }
    let entries_lba = le_u64(&header[72..80]);
    let entry_count = le_u32(&header[80..84]);
    let entry_size = le_u32(&header[84..88]) as usize;
    let expected_entries_crc = le_u32(&header[88..92]);
    if entry_count == 0
        || entry_count > 16_384
        || entry_size < 128
        || entry_size > sector_size
        || !entry_size.is_multiple_of(8)
    {
        return Err(Error::InvalidGpt);
    }
    let table_bytes = u64::from(entry_count)
        .checked_mul(entry_size as u64)
        .ok_or(Error::InvalidGpt)?;
    let table_sectors = table_bytes
        .checked_add(sector_size as u64 - 1)
        .ok_or(Error::InvalidGpt)?
        / sector_size as u64;
    if entries_lba == 0
        || entries_lba
            .checked_add(table_sectors)
            .is_none_or(|end| end > device.sector_count())
    {
        return Err(Error::InvalidGpt);
    }
    let mut entries_crc = 0xffff_ffffu32;
    let mut candidate = None;
    for sector_index in 0..table_sectors {
        device
            .read_sector(entries_lba + sector_index, scratch.sector(sector_size))
            .await
            .map_err(Error::Device)?;
        let data = scratch.sector(sector_size);
        let base = sector_index * sector_size as u64;
        let usable = ::core::cmp::min(sector_size as u64, table_bytes - base) as usize;
        entries_crc = crc32_step(entries_crc, &data[..usable]);
        let mut offset = 0usize;
        while offset + entry_size <= sector_size {
            if base + offset as u64 >= table_bytes {
                break;
            }
            let entry = &data[offset..offset + entry_size];
            if entry[..16] == BASIC_DATA_GUID_LE && candidate.is_none() {
                let first_lba = le_u64(&entry[32..40]);
                let last_lba = le_u64(&entry[40..48]);
                if first_lba == 0 || last_lba < first_lba || last_lba >= device.sector_count() {
                    return Err(Error::InvalidGpt);
                }
                candidate = Some(Partition {
                    first_lba,
                    sector_count: last_lba - first_lba + 1,
                });
            }
            offset += entry_size;
        }
    }
    if entries_crc ^ 0xffff_ffff != expected_entries_crc {
        return Err(Error::InvalidGpt);
    }
    candidate.ok_or(Error::PartitionNotFound)
}

pub(crate) fn crc32(bytes: &[u8]) -> u32 {
    crc32_step(0xffff_ffff, bytes) ^ 0xffff_ffff
}

pub(crate) fn crc32_step(mut state: u32, bytes: &[u8]) -> u32 {
    for byte in bytes.iter().copied() {
        state ^= u32::from(byte);
        for _ in 0..8 {
            state = if state & 1 != 0 {
                (state >> 1) ^ 0xedb8_8320
            } else {
                state >> 1
            };
        }
    }
    state
}

fn parse_boot<E>(
    partition: Partition,
    boot: &[u8],
    device_sector_size: usize,
) -> Result<Geometry, Error<E>> {
    if boot.len() < 512 || &boot[3..11] != b"EXFAT   " || boot[510] != 0x55 || boot[511] != 0xaa {
        return Err(Error::InvalidBootSector);
    }
    if boot[..3] != [0xeb, 0x76, 0x90]
        || boot[11..64].iter().any(|&byte| byte != 0)
        || boot[113..120].iter().any(|&byte| byte != 0)
        || boot[105] != 1
        || boot[104] > 99
        || !(boot[112] <= 100 || boot[112] == 0xff)
    {
        return Err(Error::Corrupt);
    }
    let sector_shift = boot[108];
    let cluster_shift = boot[109];
    if !(9..=12).contains(&sector_shift) || sector_shift >= usize::BITS as u8 {
        return Err(Error::UnsupportedSectorSize);
    }
    let bytes_per_sector = 1usize << sector_shift;
    if bytes_per_sector != device_sector_size {
        return Err(Error::InvalidBootSector);
    }
    if cluster_shift > 25 || sector_shift as u16 + cluster_shift as u16 > 25 {
        return Err(Error::UnsupportedClusterSize);
    }
    let sectors_per_cluster = 1u32 << cluster_shift;
    let fat_offset = le_u32(&boot[80..84]);
    let fat_length = le_u32(&boot[84..88]);
    let cluster_heap_offset = le_u32(&boot[88..92]);
    let cluster_count = le_u32(&boot[92..96]);
    let root_cluster = le_u32(&boot[96..100]);
    let volume_length = le_u64(&boot[72..80]);
    let number_of_fats = boot[110];
    if !matches!(number_of_fats, 1 | 2) {
        return Err(Error::Corrupt);
    }
    let active_fat = boot[106] & 1;
    let fat_end = u64::from(fat_offset) + u64::from(fat_length) * u64::from(number_of_fats);
    if active_fat >= number_of_fats
        || volume_length < boot::MIN_VOLUME_BYTES / bytes_per_sector as u64
        || volume_length > partition.sector_count
        || fat_offset < boot::BOOT_SECTORS
        || u64::from(fat_length) < boot::fat_sectors(cluster_count, bytes_per_sector)
        || fat_end > u64::from(cluster_heap_offset)
        || cluster_count
            != boot::cluster_count(volume_length, cluster_heap_offset, sectors_per_cluster)
        || !(2..cluster_count + 2).contains(&root_cluster)
    {
        return Err(Error::Corrupt);
    }
    Ok(Geometry {
        partition,
        bytes_per_sector: bytes_per_sector as u16,
        sectors_per_cluster,
        fat_offset,
        fat_length,
        number_of_fats,
        active_fat,
        cluster_heap_offset,
        cluster_count,
        root_cluster,
    })
}

const BASIC_DATA_GUID_LE: [u8; 16] = [
    0xa2, 0xa0, 0xd0, 0xeb, 0xe5, 0xb9, 0x33, 0x44, 0x87, 0xc0, 0x68, 0xb6, 0xb7, 0x26, 0x99, 0xc7,
];
fn le_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().unwrap())
}
fn le_u64(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[..8].try_into().unwrap())
}

pub(crate) async fn discover<D: AsyncBlockDevice>(
    device: &mut D,
    scratch: &mut Scratch<'_>,
) -> Result<Partition, Error<D::Error>> {
    if device.sector_count() == 0 {
        return Err(Error::InvalidPartitionTable);
    }
    let size = checked_sector_size(device.sector_size())?;
    scratch
        .require(size)
        .map_err(|_| Error::InvalidSectorSize)?;
    device
        .read_sector(0, scratch.sector(size))
        .await
        .map_err(Error::Device)?;
    // Removable media may contain a filesystem directly at LBA 0.
    // In that case the boot code at offset 446 is not a partition table.
    let partition = if &scratch.sector(size)[3..11] == b"EXFAT   "
        || crate::fat32::looks_like(scratch.sector(size))
    {
        Partition {
            first_lba: 0,
            sector_count: device.sector_count(),
        }
    } else if has_protective_mbr(scratch.sector(size)) {
        gpt_partition(device, scratch, size).await?
    } else {
        mbr_partition(scratch.sector(size))?
    };
    if partition.first_lba >= device.sector_count()
        || partition.sector_count > device.sector_count() - partition.first_lba
    {
        return Err(Error::InvalidPartitionTable);
    }
    Ok(partition)
}
