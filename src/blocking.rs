//! Synchronous sector drivers and filesystem APIs. No executor or busy loop.
//!
//! ```no_run
//! use exfat_embedded::{blocking::{BlockDevice, FileSystem}, Error, Scratch, Workspace};
//!
//! fn save<D: BlockDevice>(card: &mut D, sector: &mut [u8], work: &mut Workspace)
//!     -> Result<(), Error<D::Error>>
//! {
//!     let mut scratch = Scratch::new(sector);
//!     let mut fs = FileSystem::mount(card, &mut scratch)?;
//!     let mut sd = fs.session(&mut scratch, work);
//!     sd.create_dir_all("/config")?;
//!     sd.write("/config/mode", "normal")?;
//!     sd.flush()
//! }
//! ```

use crate::{
    AsyncBlockDevice, DirectoryEntry, Error, FileSystemType, OpenOptions, RtcTime, Scratch, Space,
    Walk, Workspace,
};

/// Synchronous sector operations. Every method completes before it returns.
pub trait BlockDevice {
    /// Transport error.
    type Error;
    /// Bytes per logical sector.
    fn sector_size(&self) -> usize;
    /// Number of sectors.
    fn sector_count(&self) -> u64;
    /// Read exactly one sector.
    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), Self::Error>;
    /// Write exactly one sector.
    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), Self::Error>;
    /// Wait until earlier writes are durable.
    fn flush(&mut self) -> Result<(), Self::Error>;
    /// See [AsyncBlockDevice::atomic_sector_writes].
    fn atomic_sector_writes(&self) -> bool {
        false
    }
}

impl<D: BlockDevice + ?Sized> BlockDevice for &mut D {
    type Error = D::Error;
    fn sector_size(&self) -> usize {
        (**self).sector_size()
    }
    fn sector_count(&self) -> u64 {
        (**self).sector_count()
    }
    fn atomic_sector_writes(&self) -> bool {
        (**self).atomic_sector_writes()
    }
    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), Self::Error> {
        (**self).read_sector(lba, out)
    }
    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), Self::Error> {
        (**self).write_sector(lba, data)
    }
    fn flush(&mut self) -> Result<(), Self::Error> {
        (**self).flush()
    }
}

/// Use a blocking device with the async API. Calls run inline on the caller.
pub struct Adapter<D>(pub D);

impl<D: BlockDevice> AsyncBlockDevice for Adapter<D> {
    type Error = D::Error;
    fn sector_size(&self) -> usize {
        self.0.sector_size()
    }
    fn sector_count(&self) -> u64 {
        self.0.sector_count()
    }
    fn atomic_sector_writes(&self) -> bool {
        self.0.atomic_sector_writes()
    }
    async fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), Self::Error> {
        self.0.read_sector(lba, out)
    }
    async fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), Self::Error> {
        self.0.write_sector(lba, data)
    }
    async fn flush(&mut self) -> Result<(), Self::Error> {
        self.0.flush()
    }
}

// Only used with our own futures over Adapter. No user future can suspend.
fn ready<F: core::future::Future>(f: F) -> F::Output {
    use core::task::{Context, Poll, Waker};
    match core::pin::pin!(f).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => unreachable!("blocking adapter suspended"),
    }
}

/// Format a device, erasing the existing filesystem.
pub fn quick_format<D: BlockDevice>(
    device: &mut D,
    scratch: &mut Scratch<'_>,
    kind: FileSystemType,
    progress: impl FnMut(u64, u64),
) -> Result<(), Error<D::Error>> {
    ready(crate::quick_format(
        &mut Adapter(device),
        scratch,
        kind,
        progress,
    ))
}

/// Synchronous mounted filesystem.
pub struct FileSystem<D>(crate::FileSystem<Adapter<D>>);
/// Synchronous path operations.
pub struct Session<'a, D>(crate::Session<'a, Adapter<D>>);
/// Synchronous file stream.
pub struct OpenFile<'a, D>(crate::OpenFile<'a, Adapter<D>>);

impl<D: BlockDevice> FileSystem<D> {
    /// Detect and mount the existing volume.
    pub fn mount(device: D, scratch: &mut Scratch<'_>) -> Result<Self, Error<D::Error>> {
        ready(crate::FileSystem::mount(Adapter(device), scratch)).map(Self)
    }
    /// Require the specified filesystem type.
    pub fn mount_as(
        device: D,
        scratch: &mut Scratch<'_>,
        kind: FileSystemType,
    ) -> Result<Self, Error<D::Error>> {
        ready(crate::FileSystem::mount_as(Adapter(device), scratch, kind)).map(Self)
    }
    /// Select an RTC.
    pub fn set_clock(&mut self, clock: fn() -> Option<RtcTime>) {
        self.0.set_clock(clock)
    }
    /// Detected filesystem.
    pub fn kind(&self) -> FileSystemType {
        self.0.kind()
    }
    /// Bind reusable working storage.
    pub fn session<'a>(
        &'a mut self,
        scratch: &'a mut Scratch<'_>,
        work: &'a mut Workspace,
    ) -> Session<'a, D> {
        Session(self.0.session(scratch, work))
    }
    /// Return the device. Flush pending writes first.
    pub fn into_device(self) -> D {
        self.0.into_device().0
    }
}

impl<D: BlockDevice> Session<'_, D> {
    /// Detected filesystem.
    pub fn kind(&self) -> FileSystemType {
        self.0.kind()
    }
    /// Blocking equivalent of [crate::Session::open].
    pub fn open(&mut self, path: &str) -> Result<OpenFile<'_, D>, Error<D::Error>> {
        ready(self.0.open(path)).map(OpenFile)
    }
    /// Blocking equivalent of [crate::Session::open_rw].
    pub fn open_rw(&mut self, path: &str) -> Result<OpenFile<'_, D>, Error<D::Error>> {
        ready(self.0.open_rw(path)).map(OpenFile)
    }
    /// Blocking equivalent of [crate::Session::open_append].
    pub fn open_append(&mut self, path: &str) -> Result<OpenFile<'_, D>, Error<D::Error>> {
        ready(self.0.open_append(path)).map(OpenFile)
    }
    /// Blocking equivalent of [crate::Session::create].
    pub fn create(&mut self, path: &str) -> Result<OpenFile<'_, D>, Error<D::Error>> {
        ready(self.0.create(path)).map(OpenFile)
    }
    /// Blocking equivalent of [crate::Session::create_new].
    pub fn create_new(&mut self, path: &str) -> Result<OpenFile<'_, D>, Error<D::Error>> {
        ready(self.0.create_new(path)).map(OpenFile)
    }
    /// Blocking equivalent of [crate::Session::open_with].
    pub fn open_with(
        &mut self,
        path: &str,
        options: OpenOptions,
    ) -> Result<OpenFile<'_, D>, Error<D::Error>> {
        ready(self.0.open_with(path, options)).map(OpenFile)
    }
    /// Blocking equivalent of [crate::Session::write].
    pub fn write(&mut self, path: &str, data: impl AsRef<[u8]>) -> Result<(), Error<D::Error>> {
        ready(self.0.write(path, data))
    }
    /// Blocking equivalent of [crate::Session::write_new].
    pub fn write_new(&mut self, path: &str, data: impl AsRef<[u8]>) -> Result<(), Error<D::Error>> {
        ready(self.0.write_new(path, data))
    }
    /// Blocking equivalent of [crate::Session::append].
    pub fn append(&mut self, path: &str, data: impl AsRef<[u8]>) -> Result<(), Error<D::Error>> {
        ready(self.0.append(path, data))
    }
    /// Blocking equivalent of [crate::Session::replace].
    pub fn replace(&mut self, path: &str, data: impl AsRef<[u8]>) -> Result<(), Error<D::Error>> {
        ready(self.0.replace(path, data))
    }
    /// Blocking equivalent of [crate::Session::replace_atomic].
    pub fn replace_atomic(
        &mut self,
        path: &str,
        data: impl AsRef<[u8]>,
    ) -> Result<(), Error<D::Error>> {
        ready(self.0.replace_atomic(path, data))
    }
    /// Blocking equivalent of [crate::Session::exists].
    pub fn exists(&mut self, path: &str) -> Result<bool, Error<D::Error>> {
        ready(self.0.exists(path))
    }
    /// Blocking equivalent of [crate::Session::is_dir_empty].
    pub fn is_dir_empty(&mut self, path: &str) -> Result<bool, Error<D::Error>> {
        ready(self.0.is_dir_empty(path))
    }
    /// Blocking equivalent of [crate::Session::metadata].
    pub fn metadata(&mut self, path: &str) -> Result<DirectoryEntry, Error<D::Error>> {
        ready(self.0.metadata(path))
    }
    /// Blocking equivalent of [crate::Session::create_dir_all].
    pub fn create_dir_all(&mut self, path: &str) -> Result<(), Error<D::Error>> {
        ready(self.0.create_dir_all(path))
    }
    /// Blocking equivalent of [crate::Session::remove].
    pub fn remove(&mut self, path: &str) -> Result<(), Error<D::Error>> {
        ready(self.0.remove(path))
    }
    /// Blocking equivalent of [crate::Session::space].
    pub fn space(&mut self) -> Result<Space, Error<D::Error>> {
        ready(self.0.space())
    }
    /// Blocking equivalent of [crate::Session::flush].
    pub fn flush(&mut self) -> Result<(), Error<D::Error>> {
        ready(self.0.flush())
    }
    /// Blocking equivalent of [crate::Session::read].
    pub fn read<'b>(&mut self, path: &str, out: &'b mut [u8]) -> Result<&'b [u8], Error<D::Error>> {
        ready(self.0.read(path, out))
    }
    /// Blocking equivalent of [crate::Session::read_str].
    pub fn read_str<'b>(
        &mut self,
        path: &str,
        out: &'b mut [u8],
    ) -> Result<&'b str, Error<D::Error>> {
        ready(self.0.read_str(path, out))
    }
    /// Blocking equivalent of [crate::Session::read_at].
    pub fn read_at(
        &mut self,
        path: &str,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Error<D::Error>> {
        ready(self.0.read_at(path, offset, out))
    }
    /// Blocking equivalent of [crate::Session::rename].
    pub fn rename(&mut self, path: &str, name: &str) -> Result<(), Error<D::Error>> {
        ready(self.0.rename(path, name))
    }
    /// Blocking equivalent of [crate::Session::copy_new].
    pub fn copy_new(
        &mut self,
        src: &str,
        dst: &str,
        buf: &mut [u8],
    ) -> Result<u64, Error<D::Error>> {
        ready(self.0.copy_new(src, dst, buf))
    }
    /// Blocking equivalent of [crate::Session::read_dir].
    pub fn read_dir(
        &mut self,
        path: &str,
        visitor: impl FnMut(&DirectoryEntry) -> bool,
    ) -> Result<(), Error<D::Error>> {
        ready(self.0.read_dir(path, visitor))
    }
    /// Blocking equivalent of [crate::Session::walk].
    pub fn walk(
        &mut self,
        path: &str,
        buf: &mut [u8],
        visit: impl FnMut(&str, &DirectoryEntry) -> Walk,
    ) -> Result<(), Error<D::Error>> {
        ready(self.0.walk(path, buf, visit))
    }
}
impl<D: BlockDevice> OpenFile<'_, D> {
    /// Absolute cursor position.
    pub fn position(&self) -> u64 {
        self.0.position()
    }
    /// Logical length.
    pub fn len(&self) -> u64 {
        self.0.len()
    }
    /// Initialized length.
    pub fn valid_len(&self) -> u64 {
        self.0.valid_len()
    }
    /// Whether length is zero.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    /// Seek to a byte offset.
    pub fn seek(&mut self, pos: u64) -> Result<(), Error<D::Error>> {
        self.0.seek(pos)
    }
    /// Seek to the beginning.
    pub fn rewind(&mut self) {
        self.0.rewind()
    }
    /// Flush and release the handle.
    pub fn close(self) -> Result<(), Error<D::Error>> {
        ready(self.0.close())
    }
    /// Blocking equivalent of [crate::OpenFile::read].
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, Error<D::Error>> {
        ready(self.0.read(buf))
    }
    /// Blocking equivalent of [crate::OpenFile::read_initialized].
    pub fn read_initialized(&mut self, buf: &mut [u8]) -> Result<usize, Error<D::Error>> {
        ready(self.0.read_initialized(buf))
    }
    /// Blocking equivalent of [crate::OpenFile::read_exact].
    pub fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), Error<D::Error>> {
        ready(self.0.read_exact(buf))
    }
    /// Blocking equivalent of [crate::OpenFile::write].
    pub fn write(&mut self, data: &[u8]) -> Result<usize, Error<D::Error>> {
        ready(self.0.write(data))
    }
    /// Blocking equivalent of [crate::OpenFile::write_all].
    pub fn write_all(&mut self, data: &[u8]) -> Result<(), Error<D::Error>> {
        ready(self.0.write_all(data))
    }
    /// Blocking equivalent of [crate::OpenFile::truncate].
    pub fn truncate(&mut self, len: u64) -> Result<(), Error<D::Error>> {
        ready(self.0.truncate(len))
    }
    /// Blocking equivalent of [crate::OpenFile::preallocate].
    pub fn preallocate(&mut self, len: u64) -> Result<(), Error<D::Error>> {
        ready(self.0.preallocate(len))
    }
    /// Blocking equivalent of [crate::OpenFile::flush].
    pub fn flush(&mut self) -> Result<(), Error<D::Error>> {
        ready(self.0.flush())
    }
    /// Blocking equivalent of [crate::OpenFile::complete_lines_len].
    pub fn complete_lines_len(&mut self, buf: &mut [u8]) -> Result<u64, Error<D::Error>> {
        ready(self.0.complete_lines_len(buf))
    }
    /// Blocking equivalent of [crate::OpenFile::recover_lines].
    pub fn recover_lines(&mut self, buf: &mut [u8]) -> Result<u64, Error<D::Error>> {
        ready(self.0.recover_lines(buf))
    }
}
