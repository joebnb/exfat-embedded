//! FAT, allocation-bitmap, and cluster-allocation primitives.

use crate::core::boot::EOC;
use crate::{AsyncBlockDevice, Error, FileSystem, Scratch};

impl<D: AsyncBlockDevice> FileSystem<D> {
    /// Total allocatable bytes in the mounted volume.
    pub async fn capacity_bytes(&self) -> u64 {
        u64::from(self.geometry.cluster_count) * u64::from(self.geometry.bytes_per_cluster())
    }

    /// Return currently unallocated bytes, scanning the bitmap or FAT on
    /// the first query after mounting.
    ///
    /// Subsequent calls are O(1), and allocations/releases maintain the
    /// cached count. Call [`Self::refresh_free_space`] after another host
    /// might have modified removable media directly.
    pub async fn free_space_bytes(
        &mut self,
        scratch: &mut Scratch<'_>,
    ) -> Result<u64, Error<D::Error>> {
        if self.free_clusters.is_none() {
            self.refresh_free_clusters(scratch).await?;
        }
        Ok(u64::from(self.free_clusters.ok_or(Error::Corrupt)?)
            * u64::from(self.geometry.bytes_per_cluster()))
    }

    /// Rescan allocation metadata and refresh the cached free-space count.
    pub async fn refresh_free_space(
        &mut self,
        scratch: &mut Scratch<'_>,
    ) -> Result<u64, Error<D::Error>> {
        self.refresh_free_clusters(scratch).await?;
        self.free_space_bytes(scratch).await
    }

    pub(crate) async fn refresh_free_clusters(
        &mut self,
        scratch: &mut Scratch<'_>,
    ) -> Result<(), Error<D::Error>> {
        scratch
            .require(self.geometry.bytes_per_sector.into())
            .map_err(|_| Error::InvalidSectorSize)?;
        let (_, count) = self.scan_free(2, u32::MAX, scratch).await?;
        self.free_clusters = Some(count);
        Ok(())
    }

    /// A multi-cluster append must not publish any allocation until it
    /// knows the entire request fits. Stop scanning as soon as it does.
    pub(super) async fn check_growth(
        &mut self,
        needed: u32,
        preferred: u32,
        scratch: &mut Scratch<'_>,
    ) -> Result<(), Error<D::Error>> {
        if needed == 0 {
            return Ok(());
        }
        if let Some(free) = self.free_clusters {
            return if free >= needed {
                Ok(())
            } else {
                Err(Error::NoSpace)
            };
        }
        if needed > 1 {
            let (_, found) = self.scan_free(preferred, needed, scratch).await?;
            if found < needed {
                self.free_clusters = Some(found);
                return Err(Error::NoSpace);
            }
        }
        Ok(())
    }

    // Return the first free cluster and a count (possibly capped early).
    // Bound the two ranges separately, excluding bitmap padding on wrap.
    async fn scan_free(
        &mut self,
        preferred: u32,
        limit: u32,
        scratch: &mut Scratch<'_>,
    ) -> Result<(Option<u32>, u32), Error<D::Error>> {
        let g = self.geometry;
        let end = g.cluster_count + 2;
        let start = if (2..end).contains(&preferred) {
            preferred
        } else {
            2
        };
        let mut first = None;
        let mut free = 0;
        let size = usize::from(g.bytes_per_sector);
        for range in [start..end, 2..start] {
            let mut bitmap_cursor = None;
            let mut c = range.start;
            while c < range.end {
                if self.is_fat32() {
                    let byte = u64::from(c) * 4;
                    let lba = g.fat_lba_for_byte(byte).ok_or(Error::Corrupt)?;
                    let buf = scratch.sector(size);
                    self.device
                        .read_sector(lba, buf)
                        .await
                        .map_err(Error::Device)?;
                    let offset = (byte % size as u64) as usize;
                    for entry in buf[offset..].chunks_exact(4).take((range.end - c) as usize) {
                        if u32::from_le_bytes(entry.try_into().unwrap()) & crate::fat32::MASK == 0 {
                            first.get_or_insert(c);
                            free += 1;
                            if free >= limit {
                                return Ok((first, free));
                            }
                        }
                        c += 1;
                    }
                } else {
                    let (lba, offset) = self
                        .bitmap_location(u64::from(c - 2) / 8, &mut bitmap_cursor, scratch)
                        .await?;
                    let buf = scratch.sector(size);
                    self.device
                        .read_sector(lba, buf)
                        .await
                        .map_err(Error::Device)?;
                    for &byte in &buf[offset..] {
                        let shift = (c - 2) % 8;
                        let bits = (8 - shift).min(range.end - c);
                        let available = (!byte >> shift) & (u8::MAX >> (8 - bits));
                        if available != 0 {
                            first.get_or_insert(c + available.trailing_zeros());
                            free += available.count_ones();
                            if free >= limit {
                                return Ok((first, free));
                            }
                        }
                        c += bits;
                        if c == range.end {
                            break;
                        }
                    }
                }
            }
        }
        Ok((first, free))
    }

    pub(crate) async fn set_fat(
        &mut self,
        cluster: u32,
        value: u32,
        scratch: &mut Scratch<'_>,
    ) -> Result<(), Error<D::Error>> {
        let g = self.geometry;
        let size = usize::from(g.bytes_per_sector);
        g.cluster_lba(cluster).ok_or(Error::Corrupt)?;
        if self.is_fat32() {
            return self.fat32_set(cluster, value, scratch).await;
        }
        let byte = u64::from(cluster) * 4;
        let lba = g.fat_lba_for_byte(byte).ok_or(Error::Corrupt)?;
        let offset = byte as usize % size;
        self.device
            .read_sector(lba, scratch.sector(size))
            .await
            .map_err(Error::Device)?;
        scratch.sector(size)[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        self.device
            .write_sector(lba, scratch.sector(size))
            .await
            .map_err(Error::Device)
    }
    async fn bitmap_location(
        &mut self,
        byte: u64,
        cursor: &mut Option<(u64, u32)>,
        scratch: &mut Scratch<'_>,
    ) -> Result<(u64, usize), Error<D::Error>> {
        let g = self.geometry;
        let size = usize::from(g.bytes_per_sector);
        let cluster_bytes = u64::from(g.bytes_per_cluster());
        let bitmap = self
            .exfat_volume()
            .ok_or(Error::Corrupt)?
            .allocation_bitmap();
        if byte >= bitmap.byte_length {
            return Err(Error::Corrupt);
        }
        // A caller scanning the bitmap can retain just its chain position.
        // Reset at a wrap so no mapping survives the current operation.
        let index = byte / cluster_bytes;
        if index >= u64::from(g.cluster_count) {
            return Err(Error::Corrupt);
        }
        let (start, mut cluster) = cursor
            .filter(|(i, _)| *i <= index)
            .unwrap_or((0, bitmap.first_cluster));
        for _ in start..index {
            cluster = self.next_cluster(cluster, scratch).await?;
            g.cluster_lba(cluster).ok_or(Error::Corrupt)?;
        }
        *cursor = Some((index, cluster));
        let within = byte % cluster_bytes;
        Ok((
            g.cluster_lba(cluster).ok_or(Error::Corrupt)? + within / size as u64,
            within as usize % size,
        ))
    }
    pub(crate) async fn set_bitmap(
        &mut self,
        cluster: u32,
        used: bool,
        scratch: &mut Scratch<'_>,
    ) -> Result<(), Error<D::Error>> {
        if self.is_fat32() {
            return Ok(());
        }
        self.geometry.cluster_lba(cluster).ok_or(Error::Corrupt)?;
        // PercentInUse is excluded from the boot checksum and may be
        // marked unknown. Invalidate a host-maintained value only once.
        if let super::Metadata::ExFat(v) = &mut self.metadata
            && !v.usage_unknown
        {
            let lba = self.geometry.partition.first_lba;
            let b = scratch.sector(self.geometry.bytes_per_sector.into());
            self.device
                .read_sector(lba, b)
                .await
                .map_err(Error::Device)?;
            if b[112] != 0xff {
                b[112] = 0xff;
                self.device
                    .write_sector(lba, b)
                    .await
                    .map_err(Error::Device)?;
            }
            v.usage_unknown = true;
        }
        let (byte, bit) = self
            .exfat_volume()
            .ok_or(Error::Corrupt)?
            .allocation_bitmap()
            .position_for(cluster)
            .ok_or(Error::Corrupt)?;
        let size = usize::from(self.geometry.bytes_per_sector);
        let (lba, offset) = self.bitmap_location(byte, &mut None, scratch).await?;
        self.device
            .read_sector(lba, scratch.sector(size))
            .await
            .map_err(Error::Device)?;
        let was_used = scratch.sector(size)[offset] & (1 << bit) != 0;
        if was_used == used {
            return Ok(());
        }
        let new_free_clusters = match self.free_clusters {
            Some(free_clusters) if used => {
                Some(free_clusters.checked_sub(1).ok_or(Error::Corrupt)?)
            }
            Some(free_clusters) => Some(
                free_clusters
                    .checked_add(1)
                    .filter(|count| *count <= self.geometry.cluster_count)
                    .ok_or(Error::Corrupt)?,
            ),
            None => None,
        };
        if used {
            scratch.sector(size)[offset] |= 1 << bit;
        } else {
            scratch.sector(size)[offset] &= !(1 << bit);
        }
        self.device
            .write_sector(lba, scratch.sector(size))
            .await
            .map_err(Error::Device)?;
        self.free_clusters = new_free_clusters;
        Ok(())
    }
    pub(crate) async fn allocate_cluster(
        &mut self,
        scratch: &mut Scratch<'_>,
    ) -> Result<u32, Error<D::Error>> {
        self.allocate_cluster_preferred(2, scratch).await
    }

    /// Allocate a zeroed cluster, trying `preferred` first and then wrapping
    /// through the allocation bitmap.  Appenders pass their previous tail +
    /// 1, preserving contiguous extents whenever removable media permits it
    /// without requiring an allocation cache or heap storage.
    pub(crate) async fn allocate_cluster_preferred(
        &mut self,
        preferred: u32,
        scratch: &mut Scratch<'_>,
    ) -> Result<u32, Error<D::Error>> {
        let g = self.geometry;
        let (first, _) = self.scan_free(preferred, 1, scratch).await?;
        let cluster = first.ok_or(Error::NoSpace)?;
        let first_lba = g.cluster_lba(cluster).ok_or(Error::Corrupt)?;
        let size = usize::from(g.bytes_per_sector);
        let capacity = (scratch.len() / size).min(g.sectors_per_cluster as usize);
        if capacity == 0 {
            return Err(Error::InvalidSectorSize);
        }
        let zeros = &mut scratch.bytes[..capacity * size];
        zeros.fill(0);
        let mut left = g.sectors_per_cluster as usize;
        let mut lba = first_lba;
        while left != 0 {
            let count = capacity.min(left);
            if count == 1 {
                self.device
                    .write_sector(lba, &zeros[..size])
                    .await
                    .map_err(Error::Device)?;
            } else {
                self.device
                    .write_sectors(lba, &zeros[..count * size])
                    .await
                    .map_err(Error::Device)?;
            }
            lba += count as u64;
            left -= count;
        }
        self.set_bitmap(cluster, true, scratch).await?;
        self.set_fat(cluster, EOC, scratch).await?;
        Ok(cluster)
    }
}
