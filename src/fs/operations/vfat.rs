//! FAT32 directory traversal, short aliases and long name publication.
use super::*;
use crate::directory::vfat::{LongName, POS, checksum, equal};

fn set_cluster(raw: &mut [u8], cluster: u32) {
    raw[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
    raw[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
}

// Keep legal 8.3 names usable by readers without VFAT support.
fn direct_alias(name: &[u16]) -> Option<[u8; 11]> {
    let mut out = [b' '; 11];
    let mut i = 0;
    let mut extension = false;
    for &u in name {
        let c = u8::try_from(u).ok()?.to_ascii_uppercase();
        if c == b'.' && i != 0 && !extension {
            extension = true;
            i = 8;
        } else {
            if !(c.is_ascii_alphanumeric() || b"_-".contains(&c))
                || i >= if extension { 11 } else { 8 }
            {
                return None;
            }
            out[i] = c;
            i += 1;
        }
    }
    Some(out)
}

fn alias(name: &[u16], mut tail: u32) -> [u8; 11] {
    let mut out = [b' '; 11];
    let split = name
        .iter()
        .rposition(|&u| u == 46)
        .filter(|&n| n > 0)
        .unwrap_or(name.len());
    let mut end = 8;
    while tail > 0 {
        end -= 1;
        out[end] = b'0' + (tail % 10) as u8;
        tail /= 10;
    }
    end -= 1;
    out[end] = b'~';
    for (part, dst) in [
        (&name[..split], 0..end),
        (name.get(split + 1..).unwrap_or_default(), 8..11),
    ] {
        for (i, &u) in dst.zip(part.iter().filter(|&&u| u != 32 && u != 46)) {
            let c = u8::try_from(u).unwrap_or(b'_').to_ascii_uppercase();
            out[i] = if c.is_ascii_alphanumeric() || b"_-".contains(&c) {
                c
            } else {
                b'_'
            };
        }
    }
    if out[0] == b' ' {
        out[0] = b'_'
    }
    out
}

impl<D: AsyncBlockDevice> FileSystem<D> {
    pub(super) async fn vfat_scan(
        &mut self,
        dir: Directory,
        s: &mut Scratch<'_>,
        set: &mut EntrySet,
        mut stop: impl FnMut(&DirectoryEntry, &[u8]) -> bool,
    ) -> Result<bool, Error<D::Error>> {
        let g = self.geometry;
        let size = usize::from(g.bytes_per_sector);
        s.require(size).map_err(|_| Error::InvalidSectorSize)?;
        let mut cluster = dir.first_cluster;
        let mut long = LongName::default();
        for _ in 0..g.cluster_count {
            let base = g.cluster_lba(cluster).ok_or(Error::Corrupt)?;
            for sector in 0..g.sectors_per_cluster {
                let lba = base + u64::from(sector);
                let buf = s.sector(size);
                self.device
                    .read_sector(lba, buf)
                    .await
                    .map_err(Error::Device)?;
                for (i, b) in buf.chunks_exact(32).enumerate() {
                    if b[0] == 0 {
                        return Ok(false);
                    }
                    if long.push(
                        set,
                        b,
                        EntryLocator {
                            lba,
                            offset: (i * 32) as u16,
                        },
                    ) {
                        let e = set.entry();
                        if (e.is_directory || e.data_length != 0 || e.first_cluster != 0)
                            && g.cluster_lba(e.first_cluster).is_none()
                        {
                            return Err(Error::Corrupt);
                        }
                        if stop(e, b) {
                            return Ok(true);
                        }
                    }
                }
            }
            cluster = self.next_cluster(cluster, s).await?;
            if cluster == EOC {
                return Ok(false);
            }
        }
        Err(Error::Corrupt)
    }

    // Once a 00 end marker is reached every later slot is unused, even
    // when a previous writer left stale bytes behind it.
    pub(super) async fn vfat_slots(
        &mut self,
        dir: Directory,
        wanted: usize,
        s: &mut Scratch<'_>,
        w: &mut Workspace,
    ) -> Result<[EntryLocator; 21], Error<D::Error>> {
        let g = self.geometry;
        let size = usize::from(g.bytes_per_sector);
        let mut cluster = dir.first_cluster;
        let mut run = 0;
        let mut end = false;
        let limit = g.cluster_count.min(65536 / (g.bytes_per_cluster() / 32));
        for index in 0..limit {
            let base = g.cluster_lba(cluster).ok_or(Error::Corrupt)?;
            for sector in 0..g.sectors_per_cluster {
                let lba = base + u64::from(sector);
                let b = s.sector(size);
                self.device
                    .read_sector(lba, b)
                    .await
                    .map_err(Error::Device)?;
                for i in (0..size).step_by(32) {
                    if run == wanted {
                        if b[i] != 0 {
                            b[i] = 0;
                            self.device
                                .write_sector(lba, b)
                                .await
                                .map_err(Error::Device)?;
                        }
                        return Ok(w.locators);
                    }
                    end |= b[i] == 0;
                    if end || b[i] == 0xe5 {
                        w.locators[run] = EntryLocator {
                            lba,
                            offset: i as u16,
                        };
                        run += 1;
                        if run == wanted && !end {
                            return Ok(w.locators);
                        }
                    } else {
                        run = 0
                    }
                }
            }
            let next = self.next_cluster(cluster, s).await?;
            cluster = if next == EOC {
                if run == wanted {
                    return Ok(w.locators);
                }
                if index + 1 == limit {
                    return Err(Error::NoSpace);
                }
                let new = self.allocate_cluster_preferred(cluster + 1, s).await?;
                self.set_fat(cluster, new, s).await?;
                new
            } else {
                next
            };
        }
        Err(Error::NoSpace)
    }

    pub(super) async fn vfat_create(
        &mut self,
        parent: Directory,
        len: usize,
        old: Option<&DirectoryEntry>,
        directory: bool,
        s: &mut Scratch<'_>,
        w: &mut Workspace,
    ) -> Result<u32, Error<D::Error>> {
        if matches!(w.utf16[len - 1], 32 | 46) || w.utf16[..len].contains(&0xffff) {
            return Err(Error::InvalidPath);
        }
        let mut direct = direct_alias(&w.utf16[..len]);
        let mut seq = 1;
        let short = loop {
            let candidate = direct.take().unwrap_or_else(|| alias(&w.utf16[..len], seq));
            let mut printable = [0u16; 12];
            let mut raw = [0; 32];
            raw[..11].copy_from_slice(&candidate);
            let n = crate::directory::vfat::short_name(&raw, &mut printable);
            if !self
                .vfat_scan(parent, s, &mut w.entry_set, |e, b| {
                    b[..11] == candidate || equal(e.name_utf16(), &printable[..n])
                })
                .await?
            {
                break candidate;
            }
            seq += 1;
            if seq > 999999 {
                return Err(Error::NoSpace);
            }
        };
        let count = len.div_ceil(13);
        let slots = self.vfat_slots(parent, count + 1, s, w).await?;
        let size = usize::from(self.geometry.bytes_per_sector);
        let mut primary = [0u8; 32];
        let cluster = if let Some(entry) = old {
            let pos = entry.primary.offset as usize;
            self.device
                .read_sector(entry.primary.lba, s.sector(size))
                .await
                .map_err(Error::Device)?;
            primary.copy_from_slice(&s.sector(size)[pos..pos + 32]);
            entry.first_cluster
        } else {
            primary[11] = if directory { 0x10 } else { 0x20 };
            let stamp = self.creation_time();
            let date_time = stamp.date_time.to_le_bytes();
            primary[13] = stamp.ten_millis;
            primary[14..18].copy_from_slice(&date_time);
            primary[18..20].copy_from_slice(&date_time[2..]);
            primary[22..26].copy_from_slice(&date_time);
            if directory {
                let c = self.allocate_cluster(s).await?;
                let lba = self.geometry.cluster_lba(c).ok_or(Error::Corrupt)?;
                let b = s.sector(size);
                b.fill(0);
                for (i, child) in [
                    c,
                    if parent.first_cluster == self.geometry.root_cluster {
                        0
                    } else {
                        parent.first_cluster
                    },
                ]
                .into_iter()
                .enumerate()
                {
                    let dot = &mut b[i * 32..i * 32 + 32];
                    dot.copy_from_slice(&primary);
                    dot[..11].fill(b' ');
                    dot[..=i].fill(b'.');
                    set_cluster(dot, child);
                }
                self.device
                    .write_sector(lba, b)
                    .await
                    .map_err(Error::Device)?;
                c
            } else {
                0
            }
        };
        primary[..11].copy_from_slice(&short);
        primary[12] = 0;
        set_cluster(&mut primary, cluster);
        for (index, loc) in slots[..=count].iter().enumerate() {
            let b = s.sector(size);
            self.device
                .read_sector(loc.lba, b)
                .await
                .map_err(Error::Device)?;
            let pos = usize::from(loc.offset);
            let row = &mut b[pos..pos + 32];
            if index == count {
                row.copy_from_slice(&primary)
            } else {
                let ord = count - index;
                row.fill(0);
                row[0] = ord as u8 | if index == 0 { 0x40 } else { 0 };
                row[11] = 0x0f;
                row[13] = checksum(&short);
                for (j, p) in POS.into_iter().enumerate() {
                    let i = (ord - 1) * 13 + j;
                    let u = if i < len {
                        w.utf16[i]
                    } else if i == len {
                        0
                    } else {
                        0xffff
                    };
                    row[p..p + 2].copy_from_slice(&u.to_le_bytes());
                }
            }
            self.device
                .write_sector(loc.lba, b)
                .await
                .map_err(Error::Device)?;
        }
        Ok(cluster)
    }

    pub(super) async fn vfat_update(
        &mut self,
        file: &File,
        s: &mut Scratch<'_>,
    ) -> Result<(), Error<D::Error>> {
        let len = u32::try_from(file.valid_length).map_err(|_| Error::FileTooLarge)?;
        let b = s.sector(self.geometry.bytes_per_sector.into());
        self.device
            .read_sector(file.primary.lba, b)
            .await
            .map_err(Error::Device)?;
        let pos = usize::from(file.primary.offset);
        let raw = &mut b[pos..pos + 32];
        if matches!(raw[0], 0 | 0xe5) || raw[11] & 0x19 != 0 {
            return Err(Error::Corrupt);
        }
        set_cluster(raw, file.first_cluster);
        raw[11] |= 0x20;
        if let Some(stamp) = self.now() {
            raw[22..26].copy_from_slice(&stamp.date_time.to_le_bytes());
        }
        raw[28..32].copy_from_slice(&len.to_le_bytes());
        self.device
            .write_sector(file.primary.lba, b)
            .await
            .map_err(Error::Device)
    }
}
