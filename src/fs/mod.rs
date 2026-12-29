//! Mutable filesystem state and detached file handles.

use crate::Volume;

mod allocation;
mod file;
mod operations;

pub(crate) use file::EntryLocator;
pub use file::File;

/// A mounted filesystem which owns its block device, but never an implicit
/// cache or scratch buffer.  Callers keep sector-sized scratch storage where
/// their execution model permits it.
pub struct FileSystem<D> {
    pub(crate) device: D,
    pub(crate) clock: Option<fn() -> Option<crate::RtcTime>>,
    pub(crate) geometry: crate::Geometry,
    pub(crate) metadata: Metadata,
    // Discovered only if free space is queried. Keeping this lazy avoids a
    // whole-bitmap scan on the mount path used by the interactive browser.
    pub(crate) free_clusters: Option<u32>,
}

pub(crate) enum Metadata {
    ExFat(Volume),
    Fat32(crate::fat32::Fat32),
}
