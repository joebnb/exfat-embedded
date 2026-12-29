//! Streaming directory support.

pub(crate) mod codec;
mod entry;

pub use entry::{Directory, DirectoryEntry, ExfatTimestamp, FileName, Workspace};
pub(crate) use entry::{EntrySet, vfat};
