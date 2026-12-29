//! `exfat-embedded` is a `no_std`, allocation-free exFAT and FAT32 implementation.
//!
//! The crate deliberately makes sector scratch storage an explicit caller
//! resource. It never buffers a whole exFAT cluster or directory, so cards
//! formatted with large (for example 128 KiB) clusters remain usable on
//! microcontrollers with modest internal RAM.
//!
//! # Example
//!
//! Bind buffers once with [FileSystem::session]. A [Session] borrows
//! the filesystem until its last use. An [OpenFile] borrows the session
//! until it is closed or dropped. No asynchronous I/O happens on drop.
//!
//! ```no_run
//! use exfat_embedded::{AsyncBlockDevice, Error, FileSystem, Scratch, Workspace};
//!
//! async fn log<D: AsyncBlockDevice>(card: &mut D, bytes: &mut [u8],
//!                                  work: &mut Workspace) -> Result<(), Error<D::Error>> {
//!     let mut scratch = Scratch::new(bytes);
//!     let mut fs = FileSystem::mount(card, &mut scratch).await?;
//!     let mut sd = fs.session(&mut scratch, work);
//!     sd.create_dir_all("/logs").await?;
//!     sd.append("/logs/boot.txt", "ready\n").await?;
//!     let mut file = sd.open("/logs/boot.txt").await?;
//!     let mut header = [0; 5];
//!     file.read_exact(&mut header).await?;
//!     Ok(())
//! }
//! ```
//!
//! With the `embedded-io` feature, [OpenFile] implements
//! `embedded_io_async` 0.7 Read, Write and Seek for debug-printable device errors.
//! [BufReader] implements Read and BufRead, and [BufWriter] implements Write.
//!
//! # Reading UTF-8 lines
//!
//! ```no_run
//! use exfat_embedded::{AsyncBlockDevice, Error, Session};
//!
//! async fn read_config<D: AsyncBlockDevice>(
//!     sd: &mut Session<'_, D>, cache: &mut [u8], line: &mut [u8],
//!     mut accept: impl FnMut(&str),
//! ) -> Result<(), Error<D::Error>> {
//!     let mut file = sd.open("config.txt").await?;
//!     let mut reader = file.buffered_reader(cache)?;
//!     while let Some(text) = reader.read_line_str(line).await? {
//!         accept(text);
//!     }
//!     Ok(())
//! }
//! ```

//! # Reusable open options and tree traversal
//!
//! ```no_run
//! use exfat_embedded::{AsyncBlockDevice, Error, OpenOptions, Session, Walk};
//!
//! async fn update<D: AsyncBlockDevice>(
//!     sd: &mut Session<'_, D>, path_buf: &mut [u8],
//! ) -> Result<(), Error<D::Error>> {
//!     let policy = OpenOptions::new().write(true).create(true);
//!     let mut file = sd.open_with("state.bin", policy).await?;
//!     file.write_all(b"OK").await?;
//!     file.close().await?;
//!     sd.walk("/", path_buf, |path, _| {
//!         if path == "/cache" { Walk::Skip } else { Walk::Continue }
//!     }).await
//! }
//! ```

#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]
// `as_chunks` is not available on every Rust toolchain used for ESP builds;
// the slice iterators below are equivalent and keep the MSRV surface narrow.
#![allow(clippy::chunks_exact_to_as_chunks)]

mod core;
mod directory;
mod format;
mod fs;
mod mount;
mod path;
mod rtc;
pub use path::normalize_path;
pub use rtc::RtcTime;

pub use core::device::{AsyncBlockDevice, Scratch};
pub use core::error::Error;
pub use core::geometry::{AllocationBitmap, Geometry, Partition, UpCaseTable};
pub use directory::{Directory, DirectoryEntry, ExfatTimestamp, FileName, Workspace};
pub use format::{format_exfat, format_exfat_with_progress, quick_format_exfat};
pub use fs::{File, FileSystem};
pub use mount::{Volume, VolumeLabel};

#[cfg(test)]
extern crate std;

#[cfg(test)]
mod tests;

mod fat32;

/// On-disk format of a mounted filesystem or a requested quick format.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileSystemType {
    /// Microsoft exFAT.
    ExFat,
    /// FAT32 with VFAT long filenames.
    Fat32,
}

impl FileSystemType {
    /// Conventional display name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExFat => "exFAT",
            Self::Fat32 => "FAT32",
        }
    }
}

/// Destructively replace all partitions with one empty volume, after
/// validating capacity and scratch size. Progress is in metadata sectors.
/// Call only after explicit user confirmation and with exclusive access.
pub async fn quick_format<D: AsyncBlockDevice>(
    device: &mut D,
    scratch: &mut Scratch<'_>,
    kind: FileSystemType,
    report: impl FnMut(u64, u64),
) -> Result<(), Error<D::Error>> {
    match kind {
        FileSystemType::ExFat => quick_format_exfat(device, scratch, report).await,
        FileSystemType::Fat32 => fat32::format(device, scratch, report).await,
    }
}

mod session;
pub use session::{BufReader, BufWriter, OpenFile, OpenOptions, Session, Space, Walk};

#[cfg(feature = "embedded-io")]
mod io;

#[cfg(feature = "blocking")]
pub mod blocking;

#[cfg(feature = "cache")]
pub mod cache;

#[cfg(feature = "transaction")]
pub mod transaction;

#[cfg(feature = "vfs")]
pub mod vfs;
