//! Allocation-free, statically dispatched filesystem namespace.
//! Mount two independent backends at a virtual root. Nest namespaces to
//! group additional volumes. Mount names are case sensitive.
//!
//! ```no_run
//! use exfat_embedded::vfs::{MountError, Namespace, Vfs};
//!
//! async fn save<A: Vfs, B: Vfs>(sd: &mut A, flash: &mut B)
//!     -> Result<(), MountError<A::Error, B::Error>>
//! {
//!     let mut files = Namespace::new(("sd", sd), ("flash", flash))?;
//!     files.write("/flash/mode", b"normal").await?;
//!     files.append("/sd/events", b"boot\n").await?;
//!     files.flush().await
//! }
//! ```

use crate::{AsyncBlockDevice, DirectoryEntry, Error, Session};

/// Portable metadata for a file or directory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Metadata {
    /// True for directories and virtual mount points.
    pub is_directory: bool,
    /// Logical size in bytes. Directory size is backend-specific.
    pub len: u64,
    /// Read-only file attribute.
    pub read_only: bool,
}
impl Metadata {
    /// Metadata for a virtual directory.
    pub const DIRECTORY: Self = Self {
        is_directory: true,
        len: 0,
        read_only: false,
    };
}
impl From<&DirectoryEntry> for Metadata {
    fn from(e: &DirectoryEntry) -> Self {
        Self {
            is_directory: e.is_directory,
            len: e.data_length,
            read_only: e.read_only,
        }
    }
}

/// Generic path interface for a session, a namespace or an application backend.
/// All paths are root-relative. Directory callbacks return false to stop.
#[allow(async_fn_in_trait)]
pub trait Vfs {
    /// Backend-specific error.
    type Error;
    /// Return the attributes of a file or directory.
    async fn metadata(&mut self, path: &str) -> Result<Metadata, Self::Error>;
    /// Read bytes at an absolute offset.
    async fn read_at(
        &mut self,
        path: &str,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Self::Error>;
    /// Create or replace contents and flush.
    async fn write(&mut self, path: &str, data: &[u8]) -> Result<(), Self::Error>;
    /// Create or append and flush.
    async fn append(&mut self, path: &str, data: &[u8]) -> Result<(), Self::Error>;
    /// Create missing directories.
    async fn create_dir_all(&mut self, path: &str) -> Result<(), Self::Error>;
    /// Remove a file or empty directory.
    async fn remove(&mut self, path: &str) -> Result<(), Self::Error>;
    /// Rename within the original parent.
    async fn rename(&mut self, path: &str, name: &str) -> Result<(), Self::Error>;
    /// Enumerate child names using caller-owned UTF-8 storage.
    async fn read_dir(
        &mut self,
        path: &str,
        buf: &mut [u8],
        visit: impl FnMut(&str, Metadata) -> bool,
    ) -> Result<(), Self::Error>;
    /// Flush all mounted backends.
    async fn flush(&mut self) -> Result<(), Self::Error>;
}

impl<D: AsyncBlockDevice> Vfs for Session<'_, D> {
    type Error = Error<D::Error>;
    async fn metadata(&mut self, path: &str) -> Result<Metadata, Self::Error> {
        if !path.is_empty() && path.trim_matches('/').is_empty() {
            return Ok(Metadata::DIRECTORY);
        }
        Ok(Metadata::from(&Session::metadata(self, path).await?))
    }
    async fn read_dir(
        &mut self,
        path: &str,
        buf: &mut [u8],
        mut visit: impl FnMut(&str, Metadata) -> bool,
    ) -> Result<(), Self::Error> {
        let mut result = Ok(());
        Session::read_dir(
            self,
            path,
            |entry| match crate::session::walk::append_name(buf, 0, entry)
                .and_then(|n| core::str::from_utf8(&buf[..n]).map_err(|_| Error::InvalidUtf8))
            {
                Ok(name) => visit(name, entry.into()),
                Err(e) => {
                    result = Err(e);
                    false
                }
            },
        )
        .await?;
        result
    }
    async fn flush(&mut self) -> Result<(), Self::Error> {
        Session::flush(self).await
    }
    async fn read_at(
        &mut self,
        path: &str,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Self::Error> {
        Session::read_at(self, path, offset, out).await
    }
    async fn write(&mut self, path: &str, data: &[u8]) -> Result<(), Self::Error> {
        Session::write(self, path, data).await
    }
    async fn append(&mut self, path: &str, data: &[u8]) -> Result<(), Self::Error> {
        Session::append(self, path, data).await
    }
    async fn create_dir_all(&mut self, path: &str) -> Result<(), Self::Error> {
        Session::create_dir_all(self, path).await
    }
    async fn remove(&mut self, path: &str) -> Result<(), Self::Error> {
        Session::remove(self, path).await
    }
    async fn rename(&mut self, path: &str, name: &str) -> Result<(), Self::Error> {
        Session::rename(self, path, name).await
    }
}

/// Namespace resolution or underlying filesystem error.
#[derive(Debug, Eq, PartialEq)]
pub enum MountError<A, B> {
    /// Invalid mount name, duplicate mount, or invalid path.
    InvalidPath,
    /// Unknown top-level name.
    NotMounted,
    /// The mount point itself cannot be changed or opened as a file.
    MountPoint,
    /// Failure on the first volume.
    First(A),
    /// Failure on the second volume.
    Second(B),
}

/// Two borrowed backends with independent error types.
pub struct Namespace<'a, A, B> {
    first: (&'a str, &'a mut A),
    second: (&'a str, &'a mut B),
}

enum Route<'a> {
    Root,
    First(&'a str),
    Second(&'a str),
}

impl<'a, A: Vfs, B: Vfs> Namespace<'a, A, B> {
    /// Bind two different single-component names, for example "sd" and "flash".
    pub fn new(
        first: (&'a str, &'a mut A),
        second: (&'a str, &'a mut B),
    ) -> Result<Self, MountError<A::Error, B::Error>> {
        if first.0 == second.0 {
            return Err(MountError::InvalidPath);
        }
        for name in [first.0, second.0] {
            crate::directory::codec::validate_name::<()>(name)
                .map_err(|_| MountError::InvalidPath)?;
        }
        Ok(Self { first, second })
    }

    fn route<'p>(&self, path: &'p str) -> Result<Route<'p>, MountError<A::Error, B::Error>> {
        let mut parts = crate::path::components::<()>(path).map_err(|_| MountError::InvalidPath)?;
        let Some(name) = parts.next() else {
            return Ok(Route::Root);
        };
        let tail = path.trim_start_matches('/')[name.len()..].trim_start_matches('/');
        let child = if tail.is_empty() { "/" } else { tail };
        if name == self.first.0 {
            Ok(Route::First(child))
        } else if name == self.second.0 {
            Ok(Route::Second(child))
        } else {
            Err(MountError::NotMounted)
        }
    }
}

impl<A: Vfs, B: Vfs> Vfs for Namespace<'_, A, B> {
    type Error = MountError<A::Error, B::Error>;
    async fn metadata(&mut self, path: &str) -> Result<Metadata, Self::Error> {
        match self.route(path)? {
            Route::Root | Route::First("/") | Route::Second("/") => Ok(Metadata::DIRECTORY),
            Route::First(p) => self.first.1.metadata(p).await.map_err(MountError::First),
            Route::Second(p) => self.second.1.metadata(p).await.map_err(MountError::Second),
        }
    }
    async fn read_dir(
        &mut self,
        path: &str,
        buf: &mut [u8],
        mut visit: impl FnMut(&str, Metadata) -> bool,
    ) -> Result<(), Self::Error> {
        match self.route(path)? {
            Route::Root => {
                if visit(self.first.0, Metadata::DIRECTORY) {
                    visit(self.second.0, Metadata::DIRECTORY);
                }
                Ok(())
            }
            Route::First(p) => self
                .first
                .1
                .read_dir(p, buf, visit)
                .await
                .map_err(MountError::First),
            Route::Second(p) => self
                .second
                .1
                .read_dir(p, buf, visit)
                .await
                .map_err(MountError::Second),
        }
    }
    async fn flush(&mut self) -> Result<(), Self::Error> {
        let first = self.first.1.flush().await.map_err(MountError::First);
        let second = self.second.1.flush().await.map_err(MountError::Second);
        first.and(second)
    }
    async fn read_at(
        &mut self,
        path: &str,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Self::Error> {
        match self.route(path)? {
            Route::Root | Route::First("/") | Route::Second("/") => Err(MountError::MountPoint),
            Route::First(p) => self
                .first
                .1
                .read_at(p, offset, out)
                .await
                .map_err(MountError::First),
            Route::Second(p) => self
                .second
                .1
                .read_at(p, offset, out)
                .await
                .map_err(MountError::Second),
        }
    }
    async fn write(&mut self, path: &str, data: &[u8]) -> Result<(), Self::Error> {
        match self.route(path)? {
            Route::Root | Route::First("/") | Route::Second("/") => Err(MountError::MountPoint),
            Route::First(p) => self.first.1.write(p, data).await.map_err(MountError::First),
            Route::Second(p) => self
                .second
                .1
                .write(p, data)
                .await
                .map_err(MountError::Second),
        }
    }
    async fn append(&mut self, path: &str, data: &[u8]) -> Result<(), Self::Error> {
        match self.route(path)? {
            Route::Root | Route::First("/") | Route::Second("/") => Err(MountError::MountPoint),
            Route::First(p) => self
                .first
                .1
                .append(p, data)
                .await
                .map_err(MountError::First),
            Route::Second(p) => self
                .second
                .1
                .append(p, data)
                .await
                .map_err(MountError::Second),
        }
    }
    async fn create_dir_all(&mut self, path: &str) -> Result<(), Self::Error> {
        match self.route(path)? {
            Route::Root | Route::First("/") | Route::Second("/") => Ok(()),
            Route::First(p) => self
                .first
                .1
                .create_dir_all(p)
                .await
                .map_err(MountError::First),
            Route::Second(p) => self
                .second
                .1
                .create_dir_all(p)
                .await
                .map_err(MountError::Second),
        }
    }
    async fn remove(&mut self, path: &str) -> Result<(), Self::Error> {
        match self.route(path)? {
            Route::Root | Route::First("/") | Route::Second("/") => Err(MountError::MountPoint),
            Route::First(p) => self.first.1.remove(p).await.map_err(MountError::First),
            Route::Second(p) => self.second.1.remove(p).await.map_err(MountError::Second),
        }
    }
    async fn rename(&mut self, path: &str, name: &str) -> Result<(), Self::Error> {
        crate::directory::codec::validate_name::<()>(name).map_err(|_| MountError::InvalidPath)?;
        match self.route(path)? {
            Route::Root | Route::First("/") | Route::Second("/") => Err(MountError::MountPoint),
            Route::First(p) => self
                .first
                .1
                .rename(p, name)
                .await
                .map_err(MountError::First),
            Route::Second(p) => self
                .second
                .1
                .rename(p, name)
                .await
                .map_err(MountError::Second),
        }
    }
}
