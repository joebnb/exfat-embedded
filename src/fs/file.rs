//! Detached, allocation-free file handles.

// A directory can span 21 slots. Keep the on-device address at full
// width without paying six bytes of padding per slot in each async frame.
// Read fields by value so the compiler handles unaligned LBAs.
#[repr(C, packed(2))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct EntryLocator {
    pub lba: u64,
    pub offset: u16,
}

/// Fixed-size detached handle for a regular file.
///
/// It does not borrow the filesystem; use it only with the filesystem that
/// opened or created it and serialize all access through that filesystem.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct File {
    pub(crate) read_only: bool,
    pub(crate) primary: EntryLocator,
    pub(crate) stream: EntryLocator,
    pub(crate) entry_locs: [EntryLocator; 21],
    pub(crate) entry_count: u8,
    pub(crate) first_cluster: u32,
    pub(crate) data_length: u64,
    pub(crate) valid_length: u64,
    pub(crate) position: u64,
    pub(crate) no_fat_chain: bool,
    // The last cluster resolved through a FAT chain. Sequential I/O can
    // continue from here instead of walking from the first cluster each time.
    pub(crate) cached_cluster_index: Option<u64>,
    pub(crate) cached_cluster: u32,
}

impl File {
    /// Logical EOF, including any zero-filled uninitialized exFAT tail.
    pub fn len(&self) -> u64 {
        self.data_length
    }
    /// Initialized prefix length (exFAT ValidDataLength, or the full FAT32 size).
    pub fn valid_len(&self) -> u64 {
        self.valid_length
    }
    /// Current sequential read/write position.
    pub fn position(&self) -> u64 {
        self.position
    }
    /// Whether the visible file length is zero.
    pub fn is_empty(&self) -> bool {
        self.data_length == 0
    }
}
