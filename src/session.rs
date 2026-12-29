//! Borrowed path and stream APIs. All buffers are owned by the caller.
mod buffered;
mod options;
pub(crate) mod walk;
pub use buffered::{BufReader, BufWriter};
pub use options::OpenOptions;
pub use walk::Walk;

use crate::{
    AsyncBlockDevice, DirectoryEntry, Error, File, FileSystem, FileSystemType, Scratch, Workspace,
};

/// A short-lived binding of a mounted volume to reusable I/O and path buffers.
/// Drop this borrow to use detached handles or access the underlying device.
pub struct Session<'a, D> {
    fs: &'a mut FileSystem<D>,
    scratch: Scratch<'a>,
    work: &'a mut Workspace,
}

/// An open stream with a cursor and exclusive access to the I/O buffer.
/// Call [Self::close] or [Self::flush] to commit pending device writes.
/// Dropping a stream ends the borrow without asynchronous I/O.
pub struct OpenFile<'a, D> {
    fs: &'a mut FileSystem<D>,
    scratch: Scratch<'a>,
    file: File,
    mode: Mode,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Read,
    Update,
    Append,
}

/// Space in the volume's allocatable data area, in bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Space {
    /// Capacity excluding boot and FAT sectors.
    pub total: u64,
    /// Bytes available for new clusters.
    pub free: u64,
}
impl Space {
    /// Allocated bytes including system clusters and slack.
    pub fn used(&self) -> u64 {
        self.total.saturating_sub(self.free)
    }
}

impl<D: AsyncBlockDevice> FileSystem<D> {
    /// Bind both caller-owned buffers once for a sequence of operations.
    pub fn session<'a>(
        &'a mut self,
        scratch: &'a mut Scratch<'_>,
        work: &'a mut Workspace,
    ) -> Session<'a, D> {
        Session {
            fs: self,
            scratch: Scratch::new(scratch.bytes),
            work,
        }
    }
}

impl<D: AsyncBlockDevice> Session<'_, D> {
    /// Filesystem format detected at mount.
    pub fn kind(&self) -> FileSystemType {
        self.fs.kind()
    }

    /// Return total and free bytes. The first call scans allocation metadata.
    pub async fn space(&mut self) -> Result<Space, Error<D::Error>> {
        Ok(Space {
            total: self.fs.capacity_bytes().await,
            free: self.fs.free_space_bytes(&mut self.scratch).await?,
        })
    }

    /// Resolve a non-root entry, including its name, attributes and lengths.
    pub async fn metadata(&mut self, path: &str) -> Result<DirectoryEntry, Error<D::Error>> {
        self.fs
            .lookup_with_workspace(path, &mut self.scratch, self.work)
            .await
    }

    /// Check a path without suppressing media errors.
    pub async fn exists(&mut self, path: &str) -> Result<bool, Error<D::Error>> {
        self.fs
            .exists_with_workspace(path, &mut self.scratch, self.work)
            .await
    }

    /// Ensure the path and its parent directories exist.
    pub async fn create_dir_all(&mut self, path: &str) -> Result<(), Error<D::Error>> {
        self.fs
            .create_dir_all_with_workspace(path, &mut self.scratch, self.work)
            .await
    }

    /// Visit entries in disk order. Return false to stop early. Use "/" for root.
    pub async fn read_dir(
        &mut self,
        path: &str,
        visitor: impl FnMut(&DirectoryEntry) -> bool,
    ) -> Result<(), Error<D::Error>> {
        if path.is_empty() {
            return Err(Error::InvalidPath);
        }
        let dir = if path.trim_matches('/').is_empty() {
            crate::Directory::root(self.fs.geometry())
        } else {
            self.metadata(path)
                .await?
                .directory()
                .ok_or(Error::NotDirectory)?
        };
        self.fs
            .read_directory_into(dir, &mut self.scratch, &mut self.work.entry_set, visitor)
            .await
    }

    /// Rename in place within the same parent. The second argument is a name.
    pub async fn rename(&mut self, path: &str, new_name: &str) -> Result<(), Error<D::Error>> {
        self.fs
            .rename_with_workspace(path, new_name, &mut self.scratch, self.work)
            .await
    }

    /// Remove a file or an empty directory. Never deletes a tree.
    pub async fn remove(&mut self, path: &str) -> Result<(), Error<D::Error>> {
        self.fs
            .remove_with_workspace(path, &mut self.scratch, self.work)
            .await
    }

    /// Check for an empty directory without collecting the listing.
    pub async fn is_dir_empty(&mut self, path: &str) -> Result<bool, Error<D::Error>> {
        self.fs
            .is_dir_empty_with_workspace(path, &mut self.scratch, self.work)
            .await
    }

    fn bind(&mut self, file: File, mode: Mode) -> OpenFile<'_, D> {
        OpenFile {
            fs: self.fs,
            scratch: Scratch::new(self.scratch.bytes),
            file,
            mode,
        }
    }

    /// Open an existing file for reading.
    pub async fn open(&mut self, path: &str) -> Result<OpenFile<'_, D>, Error<D::Error>> {
        let f = self
            .fs
            .open_with_workspace(path, &mut self.scratch, self.work)
            .await?;
        Ok(self.bind(f, Mode::Read))
    }

    /// Open an existing file for in-place edits without truncating it.
    pub async fn open_rw(&mut self, path: &str) -> Result<OpenFile<'_, D>, Error<D::Error>> {
        let f = self
            .fs
            .open_with_workspace(path, &mut self.scratch, self.work)
            .await?;
        if f.read_only {
            return Err(Error::ReadOnly);
        }
        Ok(self.bind(f, Mode::Update))
    }

    /// Create a read/write stream, truncating any existing file.
    pub async fn create(&mut self, path: &str) -> Result<OpenFile<'_, D>, Error<D::Error>> {
        let f = self
            .fs
            .create_with_workspace(path, &mut self.scratch, self.work)
            .await?;
        Ok(self.bind(f, Mode::Update))
    }

    /// Create a read/write stream, returning AlreadyExists on a collision.
    pub async fn create_new(&mut self, path: &str) -> Result<OpenFile<'_, D>, Error<D::Error>> {
        let f = self
            .fs
            .create_new_with_workspace(path, &mut self.scratch, self.work)
            .await?;
        Ok(self.bind(f, Mode::Update))
    }

    /// Open or create a log. Writes always go to EOF, even after a read or seek.
    pub async fn open_append(&mut self, path: &str) -> Result<OpenFile<'_, D>, Error<D::Error>> {
        self.open_with(path, OpenOptions::new().append(true).create(true))
            .await
    }

    /// Read a whole file into caller memory. Never silently truncate a file.
    pub async fn read<'b>(
        &mut self,
        path: &str,
        out: &'b mut [u8],
    ) -> Result<&'b [u8], Error<D::Error>> {
        let mut file = self.open(path).await?;
        let len = file.len();
        if len > out.len() as u64 {
            return Err(Error::BufferTooSmall { required: len });
        }
        let data = &mut out[..len as usize];
        file.read_exact(data).await?;
        Ok(data)
    }

    /// Read a UTF-8 file. The text borrows only the output buffer.
    pub async fn read_str<'b>(
        &mut self,
        path: &str,
        out: &'b mut [u8],
    ) -> Result<&'b str, Error<D::Error>> {
        core::str::from_utf8(self.read(path, out).await?).map_err(|_| Error::InvalidUtf8)
    }

    /// Read up to one buffer starting at an absolute byte offset.
    pub async fn read_at(
        &mut self,
        path: &str,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Error<D::Error>> {
        let mut file = self.open(path).await?;
        file.seek(offset)?;
        file.read(out).await
    }

    /// Create or truncate a file, write all bytes and flush. Replacement
    /// is not atomic. Use write_new when the destination must be preserved.
    pub async fn write(
        &mut self,
        path: &str,
        data: impl AsRef<[u8]>,
    ) -> Result<(), Error<D::Error>> {
        let mut f = self.create(path).await?;
        f.write_all(data.as_ref()).await?;
        f.close().await
    }

    /// Stage a replacement for an existing file in separate clusters, flush,
    /// then switch its directory entry with one sector write. Requires space
    /// for both copies. A torn device write can still damage that sector.
    /// An error after publication may leave the new version visible. Remount
    /// after device failures. Discard earlier detached handles to this file.
    pub async fn replace(
        &mut self,
        path: &str,
        data: impl AsRef<[u8]>,
    ) -> Result<(), Error<D::Error>> {
        self.fs
            .replace_existing(path, data.as_ref(), &mut self.scratch, self.work)
            .await
    }

    /// Like [Self::replace], requiring a device that guarantees atomic sector
    /// writes. Refuses unsupported media and split exFAT metadata before any
    /// mutation. Only publication is atomic. Power loss can orphan clusters.
    pub async fn replace_atomic(
        &mut self,
        path: &str,
        data: impl AsRef<[u8]>,
    ) -> Result<(), Error<D::Error>> {
        if !self.fs.device().atomic_sector_writes() {
            return Err(Error::AtomicReplaceUnsupported);
        }
        self.replace(path, data).await
    }

    /// Create, write and flush a new file without replacing an existing entry.
    pub async fn write_new(
        &mut self,
        path: &str,
        data: impl AsRef<[u8]>,
    ) -> Result<(), Error<D::Error>> {
        let mut f = self.create_new(path).await?;
        f.write_all(data.as_ref()).await?;
        f.close().await
    }

    /// Append and flush, creating the file if needed.
    pub async fn append(
        &mut self,
        path: &str,
        data: impl AsRef<[u8]>,
    ) -> Result<(), Error<D::Error>> {
        let mut f = self.open_append(path).await?;
        f.write_all(data.as_ref()).await?;
        f.close().await
    }

    /// Copy into a new file with a caller-sized transfer buffer. Existing
    /// destinations are preserved. An I/O failure may leave a partial copy.
    pub async fn copy_new(
        &mut self,
        src: &str,
        dst: &str,
        buf: &mut [u8],
    ) -> Result<u64, Error<D::Error>> {
        if buf.is_empty() {
            return Err(Error::BufferTooSmall { required: 1 });
        }
        let mut input = self
            .fs
            .open_with_workspace(src, &mut self.scratch, self.work)
            .await?;
        let mut output = self
            .fs
            .create_new_with_workspace(dst, &mut self.scratch, self.work)
            .await?;
        while input.position() < input.len() {
            let count = self.fs.read(&mut input, buf, &mut self.scratch).await?;
            if count == 0 {
                return Err(Error::EndOfFile);
            }
            self.fs
                .append(&mut output, &buf[..count], &mut self.scratch)
                .await?;
        }
        self.flush().await?;
        Ok(output.len())
    }

    /// Flush pending filesystem and device metadata.
    pub async fn flush(&mut self) -> Result<(), Error<D::Error>> {
        self.fs.flush(&mut self.scratch).await
    }
}

impl<D: AsyncBlockDevice> OpenFile<'_, D> {
    /// Logical byte length.
    pub fn len(&self) -> u64 {
        self.file.len()
    }
    /// Length of the initialized prefix.
    pub fn valid_len(&self) -> u64 {
        self.file.valid_len()
    }
    /// Whether the file has no bytes.
    pub fn is_empty(&self) -> bool {
        self.file.is_empty()
    }
    /// Cursor in bytes from the beginning.
    pub fn position(&self) -> u64 {
        self.file.position()
    }
    /// Bytes from the cursor to EOF.
    pub fn remaining(&self) -> u64 {
        self.len() - self.position()
    }
    /// Move to the start of the file.
    pub fn rewind(&mut self) {
        self.file.position = 0;
    }
    /// Seek to an absolute offset up to and including EOF.
    pub fn seek(&mut self, offset: u64) -> Result<(), Error<D::Error>> {
        self.fs.seek(&mut self.file, offset)
    }
    /// Read up to the buffer length. Zero indicates EOF or an empty buffer.
    pub async fn read(&mut self, out: &mut [u8]) -> Result<usize, Error<D::Error>> {
        self.fs.read(&mut self.file, out, &mut self.scratch).await
    }
    /// Read up to the end of initialized data, excluding any exFAT zero tail.
    pub async fn read_initialized(&mut self, out: &mut [u8]) -> Result<usize, Error<D::Error>> {
        self.fs
            .read_initialized(&mut self.file, out, &mut self.scratch)
            .await
    }
    /// Fill the entire buffer or return an error.
    pub async fn read_exact(&mut self, out: &mut [u8]) -> Result<(), Error<D::Error>> {
        self.fs
            .read_exact(&mut self.file, out, &mut self.scratch)
            .await
    }
    /// Write at the cursor, or at EOF in append mode. May stop at the
    /// boundary between an overwrite and growth. Use write_all to continue.
    pub async fn write(&mut self, data: &[u8]) -> Result<usize, Error<D::Error>> {
        if self.mode == Mode::Read {
            return Err(Error::ReadOnly);
        }
        if self.mode == Mode::Append || self.remaining() == 0 {
            return self
                .fs
                .append(&mut self.file, data, &mut self.scratch)
                .await;
        }
        self.fs
            .write_in_place(&mut self.file, data, &mut self.scratch)
            .await
    }
    /// Write the full slice, extending the file when necessary.
    pub async fn write_all(&mut self, mut data: &[u8]) -> Result<(), Error<D::Error>> {
        while !data.is_empty() {
            let n = self.write(data).await?;
            if n == 0 {
                return Err(Error::EndOfFile);
            }
            data = &data[n..];
        }
        Ok(())
    }
    /// Reserve space through absolute EOF without moving the cursor.
    /// Write from the cursor, then truncate to the final position.
    pub async fn preallocate(&mut self, len: u64) -> Result<(), Error<D::Error>> {
        if self.mode != Mode::Update {
            return Err(Error::ReadOnly);
        }
        self.fs
            .preallocate(&mut self.file, len, &mut self.scratch)
            .await
    }

    /// Find the byte after the last LF in initialized data without moving
    /// the cursor. Scan forward once so fragmented chains stay linear.
    pub async fn complete_lines_len(&mut self, buf: &mut [u8]) -> Result<u64, Error<D::Error>> {
        if buf.is_empty() {
            return Err(Error::BufferTooSmall { required: 1 });
        }
        let mut scan = self.file;
        scan.position = 0;
        let mut end = 0;
        loop {
            let n = self
                .fs
                .read_initialized(&mut scan, buf, &mut self.scratch)
                .await?;
            if n == 0 {
                return Ok(end);
            }
            if let Some(i) = buf[..n].iter().rposition(|&b| b == b'\n') {
                end = scan.position() - (n - i - 1) as u64;
            }
        }
    }

    /// Explicitly discard a torn final record and unused reservation in
    /// an LF-delimited log. A file with no LF becomes empty. Returns new EOF.
    /// This does not repair filesystem structures or validate record contents.
    pub async fn recover_lines(&mut self, buf: &mut [u8]) -> Result<u64, Error<D::Error>> {
        if self.mode != Mode::Update {
            return Err(Error::ReadOnly);
        }
        let end = self.complete_lines_len(buf).await?;
        if end < self.len() {
            self.truncate(end).await?;
        }
        self.seek(end)?;
        self.flush().await?;
        Ok(end)
    }

    /// Shorten the file and clamp the cursor to its new length.
    pub async fn truncate(&mut self, len: u64) -> Result<(), Error<D::Error>> {
        if self.mode != Mode::Update {
            return Err(Error::ReadOnly);
        }
        self.fs
            .truncate(&mut self.file, len, &mut self.scratch)
            .await
    }
    /// Flush the stream and underlying device.
    pub async fn flush(&mut self) -> Result<(), Error<D::Error>> {
        self.fs.flush(&mut self.scratch).await
    }
    /// Flush and end this stream's borrow of the session.
    pub async fn close(mut self) -> Result<(), Error<D::Error>> {
        self.flush().await
    }
}
