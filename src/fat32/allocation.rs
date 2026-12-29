use super::{MASK, dword};
use crate::{AsyncBlockDevice, Error, FileSystem, Scratch, fs::Metadata};

impl<D: AsyncBlockDevice> FileSystem<D> {
    pub(crate) async fn fat32_set(
        &mut self,
        cluster: u32,
        value: u32,
        s: &mut Scratch<'_>,
    ) -> Result<(), Error<D::Error>> {
        let Metadata::Fat32(meta) = &mut self.metadata else {
            return Err(Error::Corrupt);
        };
        let mut g = self.geometry;
        let size = usize::from(g.bytes_per_sector);
        s.require(size).map_err(|_| Error::InvalidSectorSize)?;
        let b = s.sector(size);
        if let Some(lba) = meta.fs_info
            && meta.pending_free.is_none()
        {
            self.device
                .read_sector(lba, b)
                .await
                .map_err(Error::Device)?;
            if &b[..4] == b"RRaA" && &b[484..488] == b"rrAa" && b[508..512] == [0, 0, 0x55, 0xaa] {
                // Invalidate before the first mutation. Republish at flush.
                let hint = dword(b, 488);
                meta.pending_free = Some(if hint <= g.cluster_count {
                    hint
                } else {
                    u32::MAX
                });
                b[488..496].fill(0xff);
                self.device
                    .write_sector(lba, b)
                    .await
                    .map_err(Error::Device)?;
            } else {
                meta.fs_info = None;
            }
        }
        let byte = u64::from(cluster) * 4;
        let pos = (byte % size as u64) as usize;
        let copies = if meta.mirrored { g.number_of_fats } else { 1 };
        let cached = self.free_clusters.take();
        let mut updated = cached;
        for copy in 0..copies {
            if meta.mirrored {
                g.active_fat = copy
            }
            let lba = g.fat_lba_for_byte(byte).ok_or(Error::Corrupt)?;
            self.device
                .read_sector(lba, b)
                .await
                .map_err(Error::Device)?;
            let old = dword(b, pos);
            if copy == 0 {
                let adjust = |n: u32| {
                    match (old & MASK == 0, value == 0) {
                        (false, true) => n.checked_add(1),
                        (true, false) => n.checked_sub(1),
                        _ => Some(n),
                    }
                    .filter(|&n| n <= g.cluster_count)
                };
                updated = cached.and_then(adjust);
                if let Some(hint) = meta.pending_free {
                    meta.pending_free = Some(updated.or_else(|| adjust(hint)).unwrap_or(u32::MAX));
                }
            }
            let new = (old & !MASK) | (value & MASK);
            b[pos..pos + 4].copy_from_slice(&new.to_le_bytes());
            if let Err(error) = self.device.write_sector(lba, b).await {
                meta.pending_free = Some(u32::MAX);
                return Err(Error::Device(error));
            }
        }
        self.free_clusters = updated;
        Ok(())
    }

    pub(crate) async fn flush_fs_info(
        &mut self,
        s: &mut Scratch<'_>,
    ) -> Result<(), Error<D::Error>> {
        let Metadata::Fat32(meta) = &mut self.metadata else {
            return Ok(());
        };
        if let (Some(lba), Some(count)) = (meta.fs_info, meta.pending_free) {
            let size = usize::from(self.geometry.bytes_per_sector);
            s.require(size).map_err(|_| Error::InvalidSectorSize)?;
            let b = s.sector(size);
            self.device
                .read_sector(lba, b)
                .await
                .map_err(Error::Device)?;
            b[488..492].copy_from_slice(&self.free_clusters.unwrap_or(count).to_le_bytes());
            self.device
                .write_sector(lba, b)
                .await
                .map_err(Error::Device)?;
            meta.pending_free = None;
        }
        Ok(())
    }

    pub(crate) async fn fat32_release(
        &mut self,
        mut cluster: u32,
        s: &mut Scratch<'_>,
    ) -> Result<(), Error<D::Error>> {
        if cluster == 0 {
            return Ok(());
        }
        for _ in 0..self.geometry.cluster_count {
            let next = self.next_cluster(cluster, s).await?;
            if next != u32::MAX && self.geometry.cluster_lba(next).is_none() {
                return Err(Error::Corrupt);
            }
            self.set_fat(cluster, 0, s).await?;
            if next == u32::MAX {
                return Ok(());
            }
            cluster = next;
        }
        Err(Error::Corrupt)
    }
}
