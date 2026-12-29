//! File, path, and directory mutation operations.

use super::{EntryLocator, File};
use crate::core::boot::EOC;
use crate::directory::EntrySet;
use crate::directory::codec::{entry_set_checksum_step, utf8_to_utf16};
use crate::{AsyncBlockDevice, Directory, DirectoryEntry, Error, FileSystem, Scratch, Workspace};

mod mount;
mod rename;
mod replace;

#[derive(Clone, Copy)]
enum Growth {
    Append,
    Reserve(u64),
    Stage,
}

mod vfat;

fn name_slot(units: &[u16]) -> [u8; 32] {
    let mut slot = [0; 32];
    slot[0] = 0xc1;
    for (out, unit) in slot[2..].chunks_exact_mut(2).zip(units) {
        out.copy_from_slice(&unit.to_le_bytes());
    }
    slot
}

struct NewEntrySet<'a> {
    name: &'a [u16],
    attributes: u16,
    first_cluster: u32,
    data_length: u64,
}

impl<D: AsyncBlockDevice> FileSystem<D> {
    async fn file_cluster_at(
        &mut self,
        file: &mut File,
        wanted: u64,
        scratch: &mut Scratch<'_>,
    ) -> Result<u32, Error<D::Error>> {
        let cluster_count = self.geometry.cluster_count;
        if wanted >= u64::from(cluster_count) {
            return Err(Error::Corrupt);
        }
        if file.no_fat_chain {
            return file
                .first_cluster
                .checked_add(u32::try_from(wanted).map_err(|_| Error::Corrupt)?)
                .filter(|cluster| (2..cluster_count.saturating_add(2)).contains(cluster))
                .ok_or(Error::Corrupt);
        }

        let (mut index, mut cluster) = match file.cached_cluster_index {
            Some(index) if index <= wanted => (index, file.cached_cluster),
            _ => (0, file.first_cluster),
        };
        if !(2..cluster_count.saturating_add(2)).contains(&cluster) {
            return Err(Error::Corrupt);
        }
        while index < wanted {
            let previous = cluster;
            cluster = self.next_cluster(previous, scratch).await?;
            let next_index = index + 1;
            if !(2..cluster_count.saturating_add(2)).contains(&cluster) {
                let fat_byte = u64::from(previous) * 4;
                return Err(Error::FileChainInvalid {
                    first_cluster: file.first_cluster,
                    cluster_index: next_index,
                    cluster: previous,
                    next_cluster: cluster,
                    fat_lba: self
                        .geometry
                        .fat_lba_for_byte(fat_byte)
                        .ok_or(Error::Corrupt)?,
                });
            }
            index = next_index;
        }
        file.cached_cluster_index = Some(wanted);
        file.cached_cluster = cluster;
        Ok(cluster)
    }

    /// Open a regular file without tying the returned handle to this
    /// filesystem borrow.  Mutation support extends this handle with the
    /// directory-entry locator while retaining the same public shape.
    pub async fn open(
        &mut self,
        path: &str,
        scratch: &mut Scratch<'_>,
    ) -> Result<File, Error<D::Error>> {
        let mut workspace = Workspace::new();
        self.open_with_workspace(path, scratch, &mut workspace)
            .await
    }

    /// Open a regular file using caller-owned path and entry-set storage.
    pub async fn open_with_workspace(
        &mut self,
        path: &str,
        scratch: &mut Scratch<'_>,
        workspace: &mut Workspace,
    ) -> Result<File, Error<D::Error>> {
        let entry = self.lookup_with_workspace(path, scratch, workspace).await?;
        Self::file_from_entry(&entry)
    }

    fn file_from_entry(entry: &DirectoryEntry) -> Result<File, Error<D::Error>> {
        if entry.is_directory {
            return Err(Error::IsDirectory);
        }
        Ok(File {
            read_only: entry.read_only,
            primary: entry.primary,
            stream: entry.stream,
            entry_locs: entry.entry_locs,
            entry_count: entry.entry_count,
            first_cluster: entry.first_cluster,
            data_length: entry.data_length,
            valid_length: entry.valid_length,
            position: 0,
            no_fat_chain: entry.no_fat_chain,
            cached_cluster_index: None,
            cached_cluster: 0,
        })
    }

    /// Move the cursor to an absolute byte offset through EOF. This does no I/O.
    /// Backward seeks restart FAT traversal on the next read when necessary.
    pub fn seek(&self, file: &mut File, offset: u64) -> Result<(), Error<D::Error>> {
        if offset > file.len() {
            return Err(Error::EndOfFile);
        }
        file.position = offset;
        Ok(())
    }

    /// Read a complete buffer, rejecting a short file before moving the cursor.
    /// A device failure can still leave a partially read buffer.
    pub async fn read_exact(
        &mut self,
        file: &mut File,
        out: &mut [u8],
        scratch: &mut Scratch<'_>,
    ) -> Result<(), Error<D::Error>> {
        if file.len().saturating_sub(file.position) < out.len() as u64 {
            return Err(Error::EndOfFile);
        }
        if self.read(file, out, scratch).await? != out.len() {
            return Err(Error::EndOfFile);
        }
        Ok(())
    }

    /// Read only initialized bytes, stopping at exFAT ValidDataLength.
    /// Useful for logs on preallocated media. Normal reads include the zero tail.
    pub async fn read_initialized(
        &mut self,
        file: &mut File,
        out: &mut [u8],
        scratch: &mut Scratch<'_>,
    ) -> Result<usize, Error<D::Error>> {
        let remaining = file.valid_len().saturating_sub(file.position());
        let n = remaining.min(out.len() as u64) as usize;
        self.read(file, &mut out[..n], scratch).await
    }

    // Only combine aligned sectors proven physically adjacent. Use the
    // supplied scratch as the transfer limit and keep DMA off user slices.
    async fn transfer_range(
        &mut self,
        file: &mut File,
        available: usize,
        scratch: &mut Scratch<'_>,
    ) -> Result<(u64, usize, usize), Error<D::Error>> {
        let g = self.geometry;
        let size = usize::from(g.bytes_per_sector);
        let bytes = u64::from(g.bytes_per_cluster());
        let mut index = file.position / bytes;
        let within = file.position % bytes;
        let mut cluster = self.file_cluster_at(file, index, scratch).await?;
        let lba = g.cluster_lba(cluster).ok_or(Error::Corrupt)? + within / size as u64;
        let offset = within as usize % size;
        if offset != 0 || available < size {
            return Ok((lba, offset, available.min(size - offset)));
        }
        let limit = available.min(scratch.len()) / size * size;
        if file.no_fat_chain {
            // The extent is contiguous. Validate its last referenced cluster
            // without probing every intervening cluster.
            let last = (file.position + limit as u64 - 1) / bytes;
            if last != index {
                self.file_cluster_at(file, last, scratch).await?;
            }
            return Ok((lba, 0, limit));
        }
        let mut count = limit.min((bytes - within) as usize);
        while count < limit {
            index += 1;
            let next = self.file_cluster_at(file, index, scratch).await?;
            if cluster.checked_add(1) != Some(next) {
                break;
            }
            cluster = next;
            count += (limit - count).min(bytes as usize);
        }
        Ok((lba, 0, count))
    }

    /// Read sequentially from a detached file handle.  The handle never
    /// borrows this filesystem; callers may keep it in a long-lived worker.
    pub async fn read(
        &mut self,
        file: &mut File,
        mut out: &mut [u8],
        scratch: &mut Scratch<'_>,
    ) -> Result<usize, Error<D::Error>> {
        scratch
            .require(self.geometry.bytes_per_sector.into())
            .map_err(|_| Error::InvalidSectorSize)?;
        if file.position >= file.data_length || out.is_empty() {
            return Ok(0);
        }
        let wanted = ::core::cmp::min(out.len() as u64, file.data_length - file.position) as usize;
        let sector_size = usize::from(self.geometry.bytes_per_sector);
        let mut done = 0usize;
        while done < wanted {
            let offset = file.position;
            if offset >= file.valid_length {
                out[..wanted - done].fill(0);
                file.position += (wanted - done) as u64;
                return Ok(wanted);
            }
            let available = ((wanted - done) as u64).min(file.valid_length - offset) as usize;
            let (lba, start, count) = self.transfer_range(file, available, scratch).await?;
            let buf = &mut scratch.bytes[..count.max(sector_size)];
            if count > sector_size {
                self.device
                    .read_sectors(lba, buf)
                    .await
                    .map_err(Error::Device)?;
            } else {
                self.device
                    .read_sector(lba, buf)
                    .await
                    .map_err(Error::Device)?;
            }
            out[..count].copy_from_slice(&buf[start..start + count]);
            file.position += count as u64;
            done += count;
            out = &mut out[count..];
        }
        Ok(done)
    }

    /// Write within the file's already allocated valid range.  Growth is
    /// deliberately handled by `append`/`truncate` so a failed metadata
    /// commit can never leave a newly visible uninitialised range.
    pub async fn write(
        &mut self,
        file: &mut File,
        input: &[u8],
        scratch: &mut Scratch<'_>,
    ) -> Result<usize, Error<D::Error>> {
        let n = self.write_data(file, input, scratch).await?;
        if n != 0 && self.clock.is_some() {
            self.update_stream(file, scratch).await?;
        }
        Ok(n)
    }

    async fn write_data(
        &mut self,
        file: &mut File,
        mut input: &[u8],
        scratch: &mut Scratch<'_>,
    ) -> Result<usize, Error<D::Error>> {
        scratch
            .require(self.geometry.bytes_per_sector.into())
            .map_err(|_| Error::InvalidSectorSize)?;
        if file.read_only {
            return Err(Error::ReadOnly);
        }
        if file.position >= file.valid_length || input.is_empty() {
            return Ok(0);
        }
        let wanted =
            ::core::cmp::min(input.len() as u64, file.valid_length - file.position) as usize;
        let sector_size = usize::from(self.geometry.bytes_per_sector);
        let mut done = 0usize;
        while done < wanted {
            let (lba, start, count) = self.transfer_range(file, wanted - done, scratch).await?;
            let buf = &mut scratch.bytes[..count.max(sector_size)];
            if count < sector_size {
                self.device
                    .read_sector(lba, buf)
                    .await
                    .map_err(Error::Device)?;
            }
            buf[start..start + count].copy_from_slice(&input[..count]);
            if count > sector_size {
                self.device
                    .write_sectors(lba, buf)
                    .await
                    .map_err(Error::Device)?;
            } else {
                self.device
                    .write_sector(lba, buf)
                    .await
                    .map_err(Error::Device)?;
            }
            file.position += count as u64;
            done += count;
            input = &input[count..];
        }
        Ok(done)
    }

    // Expose an initialized prefix only after any gap and the user's
    // bytes have reached the media. A failed write keeps the old length.
    /// Write at the cursor through logical EOF, initializing a reserved
    /// exFAT range when needed. Returns the number of bytes that fit.
    pub async fn write_in_place(
        &mut self,
        file: &mut File,
        data: &[u8],
        scratch: &mut Scratch<'_>,
    ) -> Result<usize, Error<D::Error>> {
        let end = file
            .position
            .saturating_add(data.len() as u64)
            .min(file.data_length);
        if data.is_empty() || end <= file.valid_length {
            return self.write(file, data, scratch).await;
        }
        let mut staged = *file;
        self.initialize_gap(&mut staged, file.position, scratch)
            .await?;
        staged.valid_length = end;
        let count = self.write_data(&mut staged, data, scratch).await?;
        self.update_stream(&staged, scratch).await?;
        *file = staged;
        Ok(count)
    }

    async fn initialize_gap(
        &mut self,
        file: &mut File,
        until: u64,
        scratch: &mut Scratch<'_>,
    ) -> Result<(), Error<D::Error>> {
        if file.valid_length < until {
            file.position = file.valid_length;
            file.valid_length = until;
            while file.position < until {
                let n = (until - file.position).min(128) as usize;
                self.write_data(file, &[0; 128][..n], scratch).await?;
            }
        }
        Ok(())
    }

    /// Publish any pending FAT32 FSInfo hint and flush the block device.
    pub async fn flush(&mut self, scratch: &mut Scratch<'_>) -> Result<(), Error<D::Error>> {
        self.flush_fs_info(scratch).await?;
        self.device.flush().await.map_err(Error::Device)
    }

    /// Create or truncate a file below an existing parent directory.
    #[inline(never)]
    pub async fn create(
        &mut self,
        path: &str,
        scratch: &mut Scratch<'_>,
    ) -> Result<File, Error<D::Error>> {
        let mut workspace = Workspace::new();
        self.create_with_workspace(path, scratch, &mut workspace)
            .await
    }

    /// Create or truncate a regular file using caller-owned path workspace.
    ///
    /// Long-lived embedded tasks should prefer this form and keep `workspace`
    /// in static storage; it avoids allocating the UTF-16 filename conversion
    /// buffer in the caller's stack frame.
    #[inline(never)]
    pub async fn create_with_workspace(
        &mut self,
        path: &str,
        scratch: &mut Scratch<'_>,
        workspace: &mut Workspace,
    ) -> Result<File, Error<D::Error>> {
        self.create_impl(path, scratch, workspace, false).await
    }

    /// Create a file only if no file or directory already has this name.
    pub async fn create_new(
        &mut self,
        path: &str,
        scratch: &mut Scratch<'_>,
    ) -> Result<File, Error<D::Error>> {
        self.create_new_with_workspace(path, scratch, &mut Workspace::new())
            .await
    }

    /// Non-overwriting creation using caller-owned path storage.
    pub async fn create_new_with_workspace(
        &mut self,
        path: &str,
        scratch: &mut Scratch<'_>,
        workspace: &mut Workspace,
    ) -> Result<File, Error<D::Error>> {
        self.create_impl(path, scratch, workspace, true).await
    }

    async fn create_impl(
        &mut self,
        path: &str,
        scratch: &mut Scratch<'_>,
        workspace: &mut Workspace,
        exclusive: bool,
    ) -> Result<File, Error<D::Error>> {
        let path = path.trim_start_matches('/');
        if path.is_empty() || path.ends_with('/') {
            return Err(Error::InvalidPath);
        }
        let (parent, name) = match path.rsplit_once('/') {
            Some((parent_path, name)) => {
                let entry = self
                    .lookup_with_workspace(parent_path, scratch, workspace)
                    .await?;
                (entry.directory().ok_or(Error::NotDirectory)?, name)
            }
            None => (Directory::root(self.geometry), path),
        };
        let len = utf8_to_utf16(name, &mut workspace.utf16)?;
        if self.find_child(parent, len, scratch, workspace).await? {
            if exclusive {
                return Err(Error::AlreadyExists);
            }
            let mut file = Self::file_from_entry(workspace.entry_set.entry())?;
            self.truncate(&mut file, 0, scratch).await?;
            return Ok(file);
        }
        if self.is_fat32() {
            self.vfat_create(parent, len, None, false, scratch, workspace)
                .await?;
            return self.open_with_workspace(path, scratch, workspace).await;
        }
        let names = len.div_ceil(15);
        let entries = 2 + names;
        let entry_locs = self
            .find_free_entries(parent, entries, scratch, workspace)
            .await?;
        self.write_entry_set(
            &entry_locs[..entries],
            NewEntrySet {
                name: &workspace.utf16[..len],
                attributes: 0,
                first_cluster: 0,
                data_length: 0,
            },
            scratch,
        )
        .await?;
        Ok(File {
            read_only: false,
            primary: entry_locs[0],
            stream: entry_locs[1],
            entry_locs,
            entry_count: entries as u8,
            first_cluster: 0,
            data_length: 0,
            valid_length: 0,
            position: 0,
            no_fat_chain: false,
            cached_cluster_index: None,
            cached_cluster: 0,
        })
    }

    /// Ensure every UTF-8 path component exists as a directory.
    #[inline(never)]
    pub async fn create_dir_all(
        &mut self,
        path: &str,
        scratch: &mut Scratch<'_>,
    ) -> Result<(), Error<D::Error>> {
        let mut workspace = Workspace::new();
        self.create_dir_all_with_workspace(path, scratch, &mut workspace)
            .await
    }

    /// Ensure every UTF-8 path component exists using caller-owned workspace.
    pub async fn create_dir_all_with_workspace(
        &mut self,
        path: &str,
        scratch: &mut Scratch<'_>,
        workspace: &mut Workspace,
    ) -> Result<(), Error<D::Error>> {
        let mut parent = Directory::root(self.geometry);
        for name in crate::path::components(path)? {
            let len = utf8_to_utf16(name, &mut workspace.utf16)?;
            if self.find_child(parent, len, scratch, workspace).await? {
                parent = workspace
                    .entry_set
                    .entry()
                    .directory()
                    .ok_or(Error::NotDirectory)?;
                continue;
            }
            if self.is_fat32() {
                let cluster = self
                    .vfat_create(parent, len, None, true, scratch, workspace)
                    .await?;
                parent = Directory::root(self.geometry);
                parent.first_cluster = cluster;
                continue;
            }
            let names = len.div_ceil(15);
            let entries = 2 + names;
            let entry_locs = self
                .find_free_entries(parent, entries, scratch, workspace)
                .await?;
            let cluster = self.allocate_cluster(scratch).await?;
            let cluster_bytes = u64::from(self.geometry.bytes_per_cluster());
            self.write_entry_set(
                &entry_locs[..entries],
                NewEntrySet {
                    name: &workspace.utf16[..len],
                    attributes: 0x10,
                    first_cluster: cluster,
                    data_length: cluster_bytes,
                },
                scratch,
            )
            .await?;
            parent = Directory {
                first_cluster: cluster,
                data_length: cluster_bytes,
                no_fat_chain: false,
                primary: Some(entry_locs[0]),
                stream: Some(entry_locs[1]),
                entry_locs,
                entry_count: entries as u8,
            };
        }
        Ok(())
    }

    /// Remove a file or empty directory and release its allocated clusters.
    ///
    /// Call [`Self::is_dir_empty`] before removing a directory. Recursive
    /// deletion is deliberately left to a caller-owned traversal so async
    /// operation does not introduce an unbounded future or hidden allocator.
    pub async fn remove(
        &mut self,
        path: &str,
        scratch: &mut Scratch<'_>,
    ) -> Result<(), Error<D::Error>> {
        let mut workspace = Workspace::new();
        self.remove_with_workspace(path, scratch, &mut workspace)
            .await
    }

    /// [`Self::remove`] using caller-owned path/entry workspace.
    pub async fn remove_with_workspace(
        &mut self,
        path: &str,
        scratch: &mut Scratch<'_>,
        workspace: &mut Workspace,
    ) -> Result<(), Error<D::Error>> {
        let entry = self.lookup_with_workspace(path, scratch, workspace).await?;
        self.remove_entry(entry, scratch, &mut workspace.entry_set)
            .await
    }

    /// Return whether `path` names an empty directory.
    ///
    /// This is a policy helper for callers that want to prompt before using
    /// [`Self::remove`]. Passing a regular file returns [`Error::NotDirectory`].
    pub async fn is_dir_empty(
        &mut self,
        path: &str,
        scratch: &mut Scratch<'_>,
    ) -> Result<bool, Error<D::Error>> {
        let mut workspace = Workspace::new();
        self.is_dir_empty_with_workspace(path, scratch, &mut workspace)
            .await
    }

    /// [`Self::is_dir_empty`] using caller-owned path/entry workspace.
    pub async fn is_dir_empty_with_workspace(
        &mut self,
        path: &str,
        scratch: &mut Scratch<'_>,
        workspace: &mut Workspace,
    ) -> Result<bool, Error<D::Error>> {
        let directory = if !path.is_empty() && path.trim_matches('/').is_empty() {
            Directory::root(self.geometry)
        } else {
            self.lookup_with_workspace(path, scratch, workspace)
                .await?
                .directory()
                .ok_or(Error::NotDirectory)?
        };
        self.directory_empty(directory, scratch, &mut workspace.entry_set)
            .await
    }

    async fn remove_entry(
        &mut self,
        entry: DirectoryEntry,
        scratch: &mut Scratch<'_>,
        set: &mut EntrySet,
    ) -> Result<(), Error<D::Error>> {
        if entry.read_only {
            return Err(Error::ReadOnly);
        }
        if let Some(directory) = entry.directory()
            && !self.directory_empty(directory, scratch, set).await?
        {
            return Err(Error::DirectoryNotEmpty);
        }
        self.retire_entry_set(&entry, scratch).await?;
        self.release_entry_clusters(&entry, scratch).await
    }

    async fn directory_empty(
        &mut self,
        directory: Directory,
        scratch: &mut Scratch<'_>,
        set: &mut EntrySet,
    ) -> Result<bool, Error<D::Error>> {
        let mut empty = true;
        self.read_directory_into(directory, scratch, set, |_| {
            empty = false;
            false
        })
        .await?;
        Ok(empty)
    }

    /// Append initialized bytes, allocating clusters and committing metadata.
    pub async fn append(
        &mut self,
        file: &mut File,
        input: &[u8],
        scratch: &mut Scratch<'_>,
    ) -> Result<usize, Error<D::Error>> {
        self.grow(file, input, Growth::Append, scratch).await
    }

    /// Grow logical EOF to at least `len` and reserve its clusters up front.
    /// The cursor is preserved. New bytes read as zero. Use cursor writes
    /// within the reservation, then truncate unused space before closing.
    /// Appending always starts at logical EOF, beyond the reservation.
    pub async fn preallocate(
        &mut self,
        file: &mut File,
        len: u64,
        scratch: &mut Scratch<'_>,
    ) -> Result<(), Error<D::Error>> {
        self.grow(file, &[], Growth::Reserve(len), scratch)
            .await
            .map(|_| ())
    }

    async fn grow(
        &mut self,
        file: &mut File,
        input: &[u8],
        growth: Growth,
        scratch: &mut Scratch<'_>,
    ) -> Result<usize, Error<D::Error>> {
        scratch
            .require(self.geometry.bytes_per_sector.into())
            .map_err(|_| Error::InvalidSectorSize)?;
        if file.read_only {
            return Err(Error::ReadOnly);
        }
        let target = match growth {
            Growth::Reserve(len) => len,
            _ => 0,
        };
        if input.is_empty() && target <= file.len() {
            return Ok(0);
        }
        let original = *file;
        macro_rules! restore_on_err {
            ($result:expr) => {
                match $result {
                    Ok(value) => value,
                    Err(error) => {
                        *file = original;
                        return Err(error);
                    }
                }
            };
        }
        let g = self.geometry;
        let cluster_bytes = u64::from(g.bytes_per_cluster());
        let old_len = file.data_length;
        let end = if input.is_empty() {
            target
        } else {
            old_len
                .checked_add(input.len() as u64)
                .ok_or(Error::NoSpace)?
        };
        if self.is_fat32() && end > u64::from(u32::MAX) {
            return Err(Error::FileTooLarge);
        }
        if end.div_ceil(cluster_bytes) > u64::from(g.cluster_count) {
            return Err(Error::NoSpace);
        }
        let allocated = old_len.div_ceil(cluster_bytes);
        let needed = end.div_ceil(cluster_bytes) - allocated;
        let preferred = if file.no_fat_chain {
            file.first_cluster.saturating_add(allocated as u32)
        } else {
            file.cached_cluster_index
                .map_or(file.first_cluster, |_| file.cached_cluster)
                .saturating_add(1)
        };
        self.check_growth(needed as u32, preferred, scratch).await?;
        // DataLength is the logical EOF. Only the allocation rounds up.
        file.data_length = old_len.div_ceil(cluster_bytes) * cluster_bytes;
        if file.first_cluster == 0 {
            file.no_fat_chain = !self.is_fat32();
        }
        while file.data_length < end {
            let last = if file.first_cluster == 0 {
                None
            } else if file.no_fat_chain {
                Some(restore_on_err!(
                    file.first_cluster
                        .checked_add(restore_on_err!(
                            u32::try_from(file.data_length / cluster_bytes - 1)
                                .map_err(|_| Error::Corrupt)
                        ),)
                        .ok_or(Error::NoSpace)
                ))
            } else {
                let last_index = file.data_length.saturating_sub(1) / cluster_bytes;
                Some(restore_on_err!(
                    self.file_cluster_at(file, last_index, scratch).await
                ))
            };
            let preferred = if let Some(last) = last {
                restore_on_err!(last.checked_add(1).ok_or(Error::NoSpace))
            } else {
                2
            };
            let new = restore_on_err!(self.allocate_cluster_preferred(preferred, scratch).await);
            if file.first_cluster == 0 {
                file.first_cluster = new;
            } else if file.no_fat_chain && new == preferred {
                // A contiguous extent remains a valid no-FAT-chain stream.
            } else {
                if file.no_fat_chain {
                    let allocated = file.data_length / cluster_bytes;
                    for index in 0..allocated.saturating_sub(1) {
                        let index =
                            restore_on_err!(u32::try_from(index).map_err(|_| Error::Corrupt));
                        let cluster = restore_on_err!(
                            file.first_cluster.checked_add(index).ok_or(Error::Corrupt)
                        );
                        restore_on_err!(
                            self.set_fat(
                                cluster,
                                restore_on_err!(cluster.checked_add(1).ok_or(Error::Corrupt)),
                                scratch,
                            )
                            .await
                        );
                    }
                    file.no_fat_chain = false;
                    file.cached_cluster_index = None;
                }
                restore_on_err!(
                    self.set_fat(restore_on_err!(last.ok_or(Error::Corrupt)), new, scratch,)
                        .await
                );
            }
            file.data_length = restore_on_err!(
                file.data_length
                    .checked_add(cluster_bytes)
                    .ok_or(Error::NoSpace)
            );
        }
        // Do not expose undefined media contents when extending a stream
        // with a host-reserved, not yet initialized tail (§7.6.6).
        file.data_length = end;
        if input.is_empty() {
            // FAT32 has no ValidDataLength. New clusters are already zeroed,
            // but an existing last cluster can contain stale bytes after EOF.
            if self.is_fat32() {
                let tail = (allocated * cluster_bytes).min(end);
                restore_on_err!(self.initialize_gap(file, tail, scratch).await);
                file.valid_length = end;
            }
            file.position = original.position;
            restore_on_err!(self.update_stream(file, scratch).await);
            return Ok(0);
        }
        restore_on_err!(self.initialize_gap(file, old_len, scratch).await);
        file.position = old_len;
        file.valid_length = end;
        let written = restore_on_err!(self.write_data(file, input, scratch).await);
        if written != input.len() {
            *file = original;
            return Err(Error::Corrupt);
        }
        if !matches!(growth, Growth::Stage) {
            restore_on_err!(self.update_stream(file, scratch).await);
        }
        Ok(written)
    }

    /// Shorten a file and immediately return no-longer-needed clusters to the
    /// allocation bitmap. Growing through `truncate` is intentionally not
    /// supported; callers append initialized bytes instead.
    pub async fn truncate(
        &mut self,
        file: &mut File,
        len: u64,
        scratch: &mut Scratch<'_>,
    ) -> Result<(), Error<D::Error>> {
        scratch
            .require(self.geometry.bytes_per_sector.into())
            .map_err(|_| Error::InvalidSectorSize)?;
        if file.read_only {
            return Err(Error::ReadOnly);
        }
        if len > file.data_length {
            return Err(Error::EndOfFile);
        }
        let cluster_bytes = u64::from(self.geometry.bytes_per_cluster());
        let keep = len.div_ceil(cluster_bytes);
        let allocated = file.data_length.div_ceil(cluster_bytes);
        let contiguous = file.no_fat_chain;
        let mut release = file.first_cluster;
        let mut cut = None;
        if keep < allocated {
            if allocated > u64::from(self.geometry.cluster_count) {
                return Err(Error::Corrupt);
            }
            if contiguous {
                let last = release
                    .checked_add(allocated as u32 - 1)
                    .ok_or(Error::Corrupt)?;
                self.geometry.cluster_lba(last).ok_or(Error::Corrupt)?;
                release += keep as u32;
            } else {
                // Reject short, cyclic and overlong chains before touching
                // either the directory or allocation metadata.
                let mut current = release;
                for index in 0..allocated {
                    let next = self.next_cluster(current, scratch).await?;
                    if index + 1 == keep {
                        cut = Some(current);
                        release = next;
                    }
                    current = next;
                }
                if current != EOC {
                    return Err(Error::Corrupt);
                }
            }
        }
        // Publish the shorter stream first. A failed directory write must
        // never expose old file data through a cluster marked free.
        let mut shorter = *file;
        shorter.data_length = len;
        shorter.valid_length = file.valid_length.min(len);
        shorter.position = file.position.min(len);
        shorter.cached_cluster_index = None;
        if len == 0 {
            shorter.first_cluster = 0;
            shorter.no_fat_chain = false;
        }
        self.update_stream(&shorter, scratch).await?;
        *file = shorter;
        if let Some(last) = cut {
            self.set_fat(last, EOC, scratch).await?;
        }
        for index in keep..allocated {
            let next = if contiguous || index + 1 == allocated {
                release + 1
            } else {
                self.next_cluster(release, scratch).await?
            };
            self.set_fat(release, 0, scratch).await?;
            self.set_bitmap(release, false, scratch).await?;
            release = next;
        }
        Ok(())
    }

    /// Test for a file or directory. Propagates I/O and metadata errors.
    pub async fn exists(
        &mut self,
        path: &str,
        scratch: &mut Scratch<'_>,
    ) -> Result<bool, Error<D::Error>> {
        self.exists_with_workspace(path, scratch, &mut Workspace::new())
            .await
    }

    /// Existence check using caller-owned path storage.
    pub async fn exists_with_workspace(
        &mut self,
        path: &str,
        scratch: &mut Scratch<'_>,
        workspace: &mut Workspace,
    ) -> Result<bool, Error<D::Error>> {
        if path.is_empty() {
            return Err(Error::InvalidPath);
        }
        if path.trim_matches('/').is_empty() {
            return Ok(true);
        }
        match self.lookup_with_workspace(path, scratch, workspace).await {
            Ok(_) => Ok(true),
            Err(Error::PathNotFound) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Resolve an absolute or relative UTF-8 path without allocating.
    #[inline(never)]
    pub async fn lookup(
        &mut self,
        path: &str,
        scratch: &mut Scratch<'_>,
    ) -> Result<DirectoryEntry, Error<D::Error>> {
        let mut workspace = Workspace::new();
        self.lookup_with_workspace(path, scratch, &mut workspace)
            .await
    }

    /// Resolve a UTF-8 path using caller-owned conversion and entry-set
    /// storage. Long-lived embedded tasks should use this form.
    pub async fn lookup_with_workspace(
        &mut self,
        path: &str,
        scratch: &mut Scratch<'_>,
        workspace: &mut Workspace,
    ) -> Result<DirectoryEntry, Error<D::Error>> {
        let mut directory = Directory::root(self.geometry);
        let mut segments = crate::path::components(path)?;
        let mut current = match segments.next() {
            Some(segment) => segment,
            None => return Err(Error::PathNotFound),
        };
        loop {
            let wanted_len = utf8_to_utf16(current, &mut workspace.utf16)?;
            if !self
                .find_child(directory, wanted_len, scratch, workspace)
                .await?
            {
                return Err(Error::PathNotFound);
            }
            // Keep the large decoded entry in caller-owned Workspace while
            // traversing intermediate path components. Only the public
            // lookup result needs an owned DirectoryEntry copy.
            let entry = workspace.entry_set.entry();
            match segments.next() {
                Some(next) => {
                    directory = entry.directory().ok_or(Error::NotDirectory)?;
                    current = next;
                }
                None if path.ends_with('/') && !entry.is_directory => {
                    return Err(Error::NotDirectory);
                }
                None => return Ok(entry.clone()),
            }
        }
    }

    async fn find_child(
        &mut self,
        directory: Directory,
        wanted_len: usize,
        scratch: &mut Scratch<'_>,
        workspace: &mut Workspace,
    ) -> Result<bool, Error<D::Error>> {
        if let crate::fs::Metadata::Fat32(meta) = &self.metadata {
            let allow_alias = meta.aliases;
            let wanted = &workspace.utf16[..wanted_len];
            let mut alias_only = false;
            let found = self
                .vfat_scan(directory, scratch, &mut workspace.entry_set, |e, raw| {
                    if crate::directory::vfat::equal(e.name_utf16(), wanted) {
                        return true;
                    }
                    let mut alias = [0; 12];
                    let n = crate::directory::vfat::short_name(raw, &mut alias);
                    alias_only = crate::directory::vfat::equal(&alias[..n], wanted);
                    alias_only
                })
                .await?;
            if alias_only && !allow_alias {
                return Err(Error::InvalidPath);
            }
            return Ok(found);
        }
        let geometry = self.geometry;
        let size = usize::from(geometry.bytes_per_sector);
        scratch
            .require(size)
            .map_err(|_| Error::InvalidSectorSize)?;
        let mut cluster = directory.first_cluster;
        let mut remaining = directory.data_length;
        let entries = &mut workspace.entry_set;
        entries.begin_directory();
        let mut visited = 0u32;
        loop {
            visited = visited.checked_add(1).ok_or(Error::Corrupt)?;
            if visited > geometry.cluster_count {
                return Err(Error::Corrupt);
            }
            let base = geometry.cluster_lba(cluster).ok_or(Error::Corrupt)?;
            for sector in 0..geometry.sectors_per_cluster {
                if directory.data_length != 0 && remaining == 0 {
                    return Ok(false);
                }
                let lba = base + u64::from(sector);
                self.device
                    .read_sector(lba, scratch.sector(size))
                    .await
                    .map_err(Error::Device)?;
                let usable = if directory.data_length == 0 {
                    size
                } else {
                    ::core::cmp::min(size as u64, remaining) as usize
                };
                for slot in 0..usable / 32 {
                    let offset = slot * 32;
                    if scratch.sector(size)[offset] == 0 {
                        return Ok(false);
                    }
                    let mut raw = [0u8; 32];
                    raw.copy_from_slice(&scratch.sector(size)[offset..offset + 32]);
                    if entries.push(
                        &raw,
                        EntryLocator {
                            lba,
                            offset: offset as u16,
                        },
                    )? {
                        if self
                            .names_match(
                                entries.entry().name_utf16(),
                                &workspace.utf16[..wanted_len],
                                scratch,
                            )
                            .await?
                        {
                            return Ok(true);
                        }
                        // UpCase lookup used the one caller-owned sector
                        // scratch.  Restore the directory sector before its
                        // next entry is inspected.
                        self.device
                            .read_sector(lba, scratch.sector(size))
                            .await
                            .map_err(Error::Device)?;
                    }
                }
                if directory.data_length != 0 {
                    remaining = remaining.saturating_sub(usable as u64);
                }
            }
            if directory.no_fat_chain {
                if remaining == 0 {
                    return Ok(false);
                }
                cluster = cluster.checked_add(1).ok_or(Error::Corrupt)?;
                continue;
            }
            cluster = self.next_cluster(cluster, scratch).await?;
            if cluster == EOC {
                return Ok(false);
            }
            if cluster < 2 {
                return Err(Error::Corrupt);
            }
        }
    }

    async fn names_match(
        &mut self,
        actual: &[u16],
        wanted: &[u16],
        scratch: &mut Scratch<'_>,
    ) -> Result<bool, Error<D::Error>> {
        if actual.len() != wanted.len() {
            return Ok(false);
        }
        for (&left, &right) in actual.iter().zip(wanted) {
            if self.upcase_unit(left, scratch).await? != self.upcase_unit(right, scratch).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn upcase_unit(
        &mut self,
        unit: u16,
        scratch: &mut Scratch<'_>,
    ) -> Result<u16, Error<D::Error>> {
        // The exFAT UpCase mapping for ASCII is fixed by the filesystem
        // specification: only `a`..`z` change, and every other ASCII code
        // point maps to itself.  Taking this path is important on removable
        // media: a filename such as `BOOT_0001.CSV` must not scan the on-card
        // (typically 128 KiB) UpCase table once per character merely to
        // calculate its entry-set hash. Non-ASCII names still use the volume
        // table below, so Unicode lookup remains fully table-driven.
        if unit <= 0x7f {
            return Ok(if (u16::from(b'a')..=u16::from(b'z')).contains(&unit) {
                unit - u16::from(b'a') + u16::from(b'A')
            } else {
                unit
            });
        }
        if !self.exfat_volume().ok_or(Error::Corrupt)?.upcase_is_valid() {
            return Err(Error::UpcaseTableCorrupt);
        }
        let table = self.exfat_volume().ok_or(Error::Corrupt)?.upcase_table();
        crate::mount::scan_upcase(&mut self.device, self.geometry, table, Some(unit), scratch)
            .await?
            .ok_or(Error::UpcaseTableCorrupt)
    }

    /// Visit each allocated entry in the root directory.  Directory clusters
    /// are read one sector at a time, including on media whose cluster size is
    /// much larger than available RAM.
    pub async fn read_root<F>(
        &mut self,
        scratch: &mut Scratch<'_>,
        visitor: F,
    ) -> Result<(), Error<D::Error>>
    where
        F: FnMut(&DirectoryEntry) -> bool,
    {
        let root = Directory::root(self.geometry);
        self.read_directory(root, scratch, visitor).await
    }

    /// Stream complete allocated entry sets in `directory` to `visitor`.
    ///
    /// Returning `false` from the visitor stops iteration successfully.
    pub async fn read_directory<F>(
        &mut self,
        directory: Directory,
        scratch: &mut Scratch<'_>,
        visitor: F,
    ) -> Result<(), Error<D::Error>>
    where
        F: FnMut(&DirectoryEntry) -> bool,
    {
        self.read_directory_into(directory, scratch, &mut EntrySet::new(), visitor)
            .await
    }

    pub(crate) async fn read_directory_into(
        &mut self,
        directory: Directory,
        scratch: &mut Scratch<'_>,
        entry_set: &mut EntrySet,
        mut visitor: impl FnMut(&DirectoryEntry) -> bool,
    ) -> Result<(), Error<D::Error>> {
        entry_set.begin_directory();
        if self.is_fat32() {
            self.vfat_scan(directory, scratch, entry_set, |e, _| !visitor(e))
                .await?;
            return Ok(());
        }
        let geometry = self.geometry;
        let sector_size = usize::from(geometry.bytes_per_sector);
        scratch
            .require(sector_size)
            .map_err(|_| Error::InvalidSectorSize)?;
        let mut cluster = directory.first_cluster;
        let mut remaining = directory.data_length;
        let mut visited = 0u32;
        loop {
            visited = visited.checked_add(1).ok_or(Error::Corrupt)?;
            if visited > geometry.cluster_count {
                return Err(Error::Corrupt);
            }
            let cluster_lba = geometry.cluster_lba(cluster).ok_or(Error::Corrupt)?;
            for sector_in_cluster in 0..geometry.sectors_per_cluster {
                if directory.data_length != 0 && remaining == 0 {
                    return Ok(());
                }
                self.device
                    .read_sector(
                        cluster_lba + u64::from(sector_in_cluster),
                        scratch.sector(sector_size),
                    )
                    .await
                    .map_err(Error::Device)?;
                let bytes = scratch.sector(sector_size);
                let usable = if directory.data_length == 0 {
                    sector_size
                } else {
                    ::core::cmp::min(sector_size as u64, remaining) as usize
                };
                for (slot, entry) in bytes[..usable].chunks_exact(32).enumerate() {
                    if entry[0] == 0 {
                        return Ok(());
                    }
                    let locator = EntryLocator {
                        lba: cluster_lba + u64::from(sector_in_cluster),
                        offset: (slot * 32) as u16,
                    };
                    if entry_set.push(entry, locator)? && !visitor(entry_set.entry()) {
                        return Ok(());
                    }
                }
                if directory.data_length != 0 {
                    remaining = remaining.saturating_sub(usable as u64);
                }
            }
            if directory.no_fat_chain {
                if remaining == 0 {
                    return Ok(());
                }
                cluster = cluster.checked_add(1).ok_or(Error::Corrupt)?;
                continue;
            }
            cluster = self.next_cluster(cluster, scratch).await?;
            if cluster == EOC {
                return Ok(());
            }
            if cluster < 2 {
                return Err(Error::Corrupt);
            }
        }
    }

    pub(crate) async fn next_cluster(
        &mut self,
        cluster: u32,
        scratch: &mut Scratch<'_>,
    ) -> Result<u32, Error<D::Error>> {
        let g = self.geometry;
        let sector_size = usize::from(g.bytes_per_sector);
        g.cluster_lba(cluster).ok_or(Error::Corrupt)?;
        let fat_byte = u64::from(cluster) * 4;
        let lba = g.fat_lba_for_byte(fat_byte).ok_or(Error::Corrupt)?;
        let offset = (fat_byte as usize) % sector_size;
        self.device
            .read_sector(lba, scratch.sector(sector_size))
            .await
            .map_err(Error::Device)?;
        let raw = u32::from_le_bytes(
            scratch.sector(sector_size)[offset..offset + 4]
                .try_into()
                .unwrap(),
        );
        if !self.is_fat32() {
            return Ok(raw);
        }
        let value = raw & crate::fat32::MASK;
        Ok(if value >= 0x0fff_fff8 { EOC } else { value })
    }

    async fn write_entry_set(
        &mut self,
        locators: &[EntryLocator],
        contents: NewEntrySet<'_>,
        scratch: &mut Scratch<'_>,
    ) -> Result<(), Error<D::Error>> {
        if !(3..=19).contains(&locators.len())
            || contents.name.len().div_ceil(15) + 2 != locators.len()
        {
            return Err(Error::Corrupt);
        }
        let name_hash = self.upcase_name_hash(contents.name, scratch).await?;
        let mut header = [[0u8; 32]; 2];
        let [primary, stream] = &mut header;
        primary[0] = 0x85;
        primary[1] = (locators.len() - 1) as u8;
        primary[4..6].copy_from_slice(&contents.attributes.to_le_bytes());
        let stamp = self.creation_time();
        for offset in [8, 12, 16] {
            primary[offset..offset + 4].copy_from_slice(&stamp.date_time.to_le_bytes());
        }
        primary[20..22].fill(stamp.ten_millis);
        primary[22..25].fill(stamp.utc_offset);
        stream[0] = 0xc0;
        // New directories have a FAT chain. Empty files cannot set NoFatChain.
        stream[1] = 1;
        stream[3] = contents.name.len() as u8;
        stream[4..6].copy_from_slice(&name_hash.to_le_bytes());
        stream[8..16].copy_from_slice(&contents.data_length.to_le_bytes());
        stream[20..24].copy_from_slice(&contents.first_cluster.to_le_bytes());
        stream[24..32].copy_from_slice(&contents.data_length.to_le_bytes());
        self.publish_entry_set(locators, header, contents.name, scratch)
            .await
    }

    async fn publish_entry_set(
        &mut self,
        slots: &[EntryLocator],
        mut header: [[u8; 32]; 2],
        name: &[u16],
        scratch: &mut Scratch<'_>,
    ) -> Result<(), Error<D::Error>> {
        let count = slots.len();
        let size = usize::from(self.geometry.bytes_per_sector);
        let mut checksum = entry_set_checksum_step(0, &header[0], true);
        checksum = entry_set_checksum_step(checksum, &header[1], false);
        for chunk in name.chunks(15) {
            checksum = entry_set_checksum_step(checksum, &name_slot(chunk), false);
        }
        header[0][2..4].copy_from_slice(&checksum.to_le_bytes());
        // Write secondaries before publishing the primary. Group slots by sector.
        let mut end = count;
        while end != 0 {
            let lba = slots[end - 1].lba;
            self.device
                .read_sector(lba, scratch.sector(size))
                .await
                .map_err(Error::Device)?;
            while end != 0 && slots[end - 1].lba == lba {
                end -= 1;
                let pos = usize::from(slots[end].offset);
                let row = if end < 2 {
                    header[end]
                } else {
                    name_slot(&name[(end - 2) * 15..])
                };
                scratch.sector(size)[pos..pos + 32].copy_from_slice(&row);
            }
            self.device
                .write_sector(lba, scratch.sector(size))
                .await
                .map_err(Error::Device)?;
        }
        Ok(())
    }

    async fn upcase_name_hash(
        &mut self,
        name: &[u16],
        scratch: &mut Scratch<'_>,
    ) -> Result<u16, Error<D::Error>> {
        let mut sum = 0u16;
        for unit in name.iter().copied() {
            for byte in self.upcase_unit(unit, scratch).await?.to_le_bytes() {
                sum = sum.rotate_right(1).wrapping_add(u16::from(byte));
            }
        }
        Ok(sum)
    }

    async fn find_free_entries(
        &mut self,
        mut directory: Directory,
        wanted: usize,
        scratch: &mut Scratch<'_>,
        workspace: &mut Workspace,
    ) -> Result<[EntryLocator; 21], Error<D::Error>> {
        if !(3..=19).contains(&wanted) {
            return Err(Error::Corrupt);
        }
        let g = self.geometry;
        let size = usize::from(g.bytes_per_sector);
        let locators = &mut workspace.locators;
        *locators = [EntryLocator { lba: 0, offset: 0 }; 21];
        let mut run = 0usize;
        let mut cluster = directory.first_cluster;
        let mut remaining = directory.data_length;
        let mut visited = 0u32;
        loop {
            visited = visited.checked_add(1).ok_or(Error::Corrupt)?;
            if visited > g.cluster_count {
                return Err(Error::Corrupt);
            }
            let base = g.cluster_lba(cluster).ok_or(Error::Corrupt)?;
            for sector in 0..g.sectors_per_cluster {
                if remaining == 0 && directory.data_length != 0 {
                    return Err(Error::NoSpace);
                }
                let lba = base + u64::from(sector);
                self.device
                    .read_sector(lba, scratch.sector(size))
                    .await
                    .map_err(Error::Device)?;
                let slots = if directory.data_length == 0 {
                    size / 32
                } else {
                    (::core::cmp::min(size as u64, remaining) as usize) / 32
                };
                for slot in 0..slots {
                    if scratch.sector(size)[slot * 32] & 0x80 == 0 {
                        if run < wanted {
                            locators[run] = EntryLocator {
                                lba,
                                offset: (slot * 32) as u16,
                            };
                        }
                        run += 1;
                        if run == wanted {
                            return Ok(*locators);
                        }
                    } else {
                        run = 0;
                    }
                }
                if directory.data_length != 0 {
                    remaining = remaining.saturating_sub(size as u64);
                }
            }
            if directory.no_fat_chain {
                if remaining != 0 {
                    cluster = cluster.checked_add(1).ok_or(Error::Corrupt)?;
                    continue;
                }
            } else {
                let next = self.next_cluster(cluster, scratch).await?;
                if next != EOC {
                    if next < 2 {
                        return Err(Error::Corrupt);
                    }
                    cluster = next;
                    continue;
                }
            }
            // exFAT directories are limited to 256 MiB (§6.2).
            if u64::from(visited + 1) * u64::from(g.bytes_per_cluster()) > 256 * 1024 * 1024 {
                return Err(Error::NoSpace);
            }
            // Commit in media order: zeroed cluster, allocation metadata,
            // then directory metadata.  If the final metadata write
            // fails, the old end marker still hides the linked cluster.
            let new = self
                .allocate_cluster_preferred(cluster.checked_add(1).ok_or(Error::NoSpace)?, scratch)
                .await?;
            if directory.no_fat_chain {
                for c in directory.first_cluster..cluster {
                    self.set_fat(c, c + 1, scratch).await?;
                }
                directory.no_fat_chain = false;
            }
            self.set_fat(cluster, new, scratch).await?;
            if directory.data_length != 0 {
                directory.data_length = directory
                    .data_length
                    .checked_add(u64::from(g.bytes_per_cluster()))
                    .ok_or(Error::NoSpace)?;
                let meta = File {
                    read_only: false,
                    primary: directory.primary.ok_or(Error::Corrupt)?,
                    stream: directory.stream.ok_or(Error::Corrupt)?,
                    entry_locs: directory.entry_locs,
                    entry_count: directory.entry_count,
                    first_cluster: directory.first_cluster,
                    data_length: directory.data_length,
                    valid_length: directory.data_length,
                    position: 0,
                    no_fat_chain: false,
                    cached_cluster_index: None,
                    cached_cluster: 0,
                };
                self.update_stream(&meta, scratch).await?;
            }
            // Continue the current free run through the zeroed cluster.
            // The existing end marker stays intact until publication.
            cluster = new;
            remaining = u64::from(g.bytes_per_cluster());
        }
    }

    async fn retire_entry_set(
        &mut self,
        entry: &DirectoryEntry,
        scratch: &mut Scratch<'_>,
    ) -> Result<(), Error<D::Error>> {
        self.retire_slots(&entry.entry_locs[..usize::from(entry.entry_count)], scratch)
            .await
    }

    async fn retire_slots(
        &mut self,
        slots: &[EntryLocator],
        scratch: &mut Scratch<'_>,
    ) -> Result<(), Error<D::Error>> {
        let size = usize::from(self.geometry.bytes_per_sector);
        for &locator in slots {
            let offset = usize::from(locator.offset);
            if offset + 32 > size {
                return Err(Error::Corrupt);
            }
            self.device
                .read_sector(locator.lba, scratch.sector(size))
                .await
                .map_err(Error::Device)?;
            // Clearing the in-use bit is the exFAT deletion marker. Preserve
            // the remainder for media recovery tools while making the slots
            // immediately reusable by `find_free_entries`.
            if self.is_fat32() {
                scratch.sector(size)[offset] = 0xe5
            } else {
                scratch.sector(size)[offset] &= !0x80;
            }
            self.device
                .write_sector(locator.lba, scratch.sector(size))
                .await
                .map_err(Error::Device)?;
        }
        Ok(())
    }

    async fn release_entry_clusters(
        &mut self,
        entry: &DirectoryEntry,
        scratch: &mut Scratch<'_>,
    ) -> Result<(), Error<D::Error>> {
        if self.is_fat32() {
            return self.fat32_release(entry.first_cluster, scratch).await;
        }
        if entry.first_cluster < 2 || entry.data_length == 0 {
            return Ok(());
        }
        let cluster_bytes = u64::from(self.geometry.bytes_per_cluster());
        let clusters = entry.data_length.div_ceil(cluster_bytes);
        let mut cluster = entry.first_cluster;
        for index in 0..clusters {
            let next = if index + 1 == clusters {
                None
            } else if entry.no_fat_chain {
                Some(cluster.checked_add(1).ok_or(Error::Corrupt)?)
            } else {
                Some(self.next_cluster(cluster, scratch).await?)
            };
            self.set_fat(cluster, 0, scratch).await?;
            self.set_bitmap(cluster, false, scratch).await?;
            if let Some(next) = next {
                if next < 2 || next >= self.geometry.cluster_count.saturating_add(2) {
                    return Err(Error::Corrupt);
                }
                cluster = next;
            }
        }
        Ok(())
    }

    async fn update_stream(
        &mut self,
        file: &File,
        scratch: &mut Scratch<'_>,
    ) -> Result<(), Error<D::Error>> {
        if self.is_fat32() {
            return self.vfat_update(file, scratch).await;
        }
        if file.entry_count < 2 || usize::from(file.entry_count) > file.entry_locs.len() {
            return Err(Error::Corrupt);
        }
        let size = usize::from(self.geometry.bytes_per_sector);

        // Build the replacement checksum before writing anything. In the
        // common single-sector case both fields commit in one sector write.
        let mut loaded = None;
        let mut checksum = 0;
        let mut stream = [0u8; 32];
        let mut primary = [0u8; 32];
        let stamp = self.now();
        let sector = scratch.sector(size);
        for (index, loc) in file.entry_locs[..usize::from(file.entry_count)]
            .iter()
            .enumerate()
        {
            if loaded != Some(loc.lba) {
                self.device
                    .read_sector(loc.lba, sector)
                    .await
                    .map_err(Error::Device)?;
                loaded = Some(loc.lba);
            }
            let offset = usize::from(loc.offset);
            let row = sector.get(offset..offset + 32).ok_or(Error::Corrupt)?;
            let data = match index {
                0 if row[0] != 0x85 || usize::from(row[1]) + 1 != usize::from(file.entry_count) => {
                    return Err(Error::Corrupt);
                }
                0 => {
                    primary.copy_from_slice(row);
                    if let Some(time) = stamp {
                        crate::rtc::modified(&mut primary, time);
                    }
                    &primary[..]
                }
                1 => {
                    if row[0] != 0xc0 {
                        return Err(Error::Corrupt);
                    }
                    stream.copy_from_slice(row);
                    stream[1] = if file.no_fat_chain { 3 } else { 1 };
                    stream[8..16].copy_from_slice(&file.valid_length.to_le_bytes());
                    stream[20..24].copy_from_slice(&file.first_cluster.to_le_bytes());
                    stream[24..32].copy_from_slice(&file.data_length.to_le_bytes());
                    &stream[..]
                }
                _ => row,
            };
            checksum = entry_set_checksum_step(checksum, data, index == 0);
        }
        if loaded != Some(file.stream.lba) {
            self.device
                .read_sector(file.stream.lba, sector)
                .await
                .map_err(Error::Device)?;
        }
        let offset = usize::from(file.stream.offset);
        sector[offset..offset + 32].copy_from_slice(&stream);
        if file.stream.lba != file.primary.lba {
            self.device
                .write_sector(file.stream.lba, sector)
                .await
                .map_err(Error::Device)?;
            self.device
                .read_sector(file.primary.lba, sector)
                .await
                .map_err(Error::Device)?;
        }
        let offset = usize::from(file.primary.offset);
        primary[2..4].copy_from_slice(&checksum.to_le_bytes());
        sector[offset..offset + 32].copy_from_slice(&primary);
        self.device
            .write_sector(file.primary.lba, sector)
            .await
            .map_err(Error::Device)
    }
}
