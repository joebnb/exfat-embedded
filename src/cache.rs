//! Exclusive two-level sector cache. Both slices belong to the caller.
//! Keep these buffers in memory addressable by your underlying driver.
//!
//! ```no_run
//! use exfat_embedded::{AsyncBlockDevice, FileSystem, Scratch, Error, Workspace};
//! use exfat_embedded::cache::{CacheLine, CachedDevice, CacheError, WritePolicy};
//!
//! async fn cached<D: AsyncBlockDevice>(
//!     device: &mut D, l1: &mut [CacheLine<512>], l2: &mut [CacheLine<512>],
//!     scratch: &mut Scratch<'_>, work: &mut Workspace,
//! ) -> Result<(), Error<CacheError<D::Error>>> {
//!     let cache = CachedDevice::new(device, l1, l2, WritePolicy::Through)
//!         .map_err(Error::Device)?;
//!     let mut fs = FileSystem::mount(cache, scratch).await?;
//!     fs.session(scratch, work).append("events", b"ready\n").await?;
//!     fs.flush(scratch).await
//! }
//! ```

use crate::AsyncBlockDevice;

/// How sector writes reach the backing store.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WritePolicy {
    /// Forward each write before updating the cache.
    Through,
    /// Defer writes until eviction or explicit flush. Not a transaction.
    Back,
}

/// Sector payload and its cache bookkeeping.
pub struct CacheLine<const N: usize = 512> {
    data: [u8; N],
    lba: Option<u64>,
    used: u64,
    dirty: bool,
}

impl<const N: usize> CacheLine<N> {
    /// Empty line. Arrays can use `[const { CacheLine::EMPTY }; 4]`.
    pub const EMPTY: Self = Self {
        data: [0; N],
        lba: None,
        used: 0,
        dirty: false,
    };
}

/// Counters for tuning cache sizes. Hits and misses include write lookups.
#[derive(Default, Debug, Clone, Copy, Eq, PartialEq)]
pub struct Stats {
    /// Requests served from the first level.
    pub l1_hits: u64,
    /// Promotions from the second level.
    pub l2_hits: u64,
    /// Requests absent from both levels.
    pub misses: u64,
    /// Dirty lines successfully submitted to the backing store.
    pub writebacks: u64,
}

/// Cache configuration, request or underlying I/O error.
#[derive(Debug, Eq, PartialEq)]
pub enum CacheError<E> {
    /// L1 must be nonempty and line size must match the device.
    InvalidLayout,
    /// Invalid LBA or sector buffer size.
    InvalidRequest,
    /// Backing driver error.
    Device(E),
}

/// Exclusive LRU cache. L1 holds hot sectors, L2 holds displaced sectors.
/// Dropping a write-back cache without flushing loses pending changes.
#[must_use = "flush cached data before releasing the device"]
pub struct CachedDevice<'a, D, const N: usize = 512> {
    device: D,
    l1: &'a mut [CacheLine<N>],
    l2: &'a mut [CacheLine<N>],
    policy: WritePolicy,
    clock: u64,
    stats: Stats,
    pending: bool,
}

fn victim<const N: usize>(lines: &[CacheLine<N>]) -> usize {
    lines
        .iter()
        .enumerate()
        .min_by_key(|(_, l)| (l.lba.is_some(), l.used))
        .map_or(0, |(i, _)| i)
}

impl<'a, D: AsyncBlockDevice, const N: usize> CachedDevice<'a, D, N> {
    /// Start with empty cache levels. Pass an empty L2 for a single level.
    pub fn new(
        device: D,
        l1: &'a mut [CacheLine<N>],
        l2: &'a mut [CacheLine<N>],
        policy: WritePolicy,
    ) -> Result<Self, CacheError<D::Error>> {
        if l1.is_empty() || N == 0 || device.sector_size() != N {
            return Err(CacheError::InvalidLayout);
        }
        for line in l1.iter_mut().chain(l2.iter_mut()) {
            line.lba = None;
            line.dirty = false;
        }
        Ok(Self {
            device,
            l1,
            l2,
            policy,
            clock: 0,
            stats: Stats::default(),
            pending: false,
        })
    }

    /// Current counters.
    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Number of sectors waiting to be written.
    pub fn dirty_lines(&self) -> usize {
        self.l1
            .iter()
            .chain(self.l2.iter())
            .filter(|l| l.dirty)
            .count()
    }

    /// Flush and discard cached copies before switching access modes.
    pub async fn invalidate(&mut self) -> Result<(), CacheError<D::Error>> {
        self.flush().await?;
        for line in self.l1.iter_mut().chain(self.l2.iter_mut()) {
            line.lba = None;
        }
        Ok(())
    }

    /// Release only after all writes have been flushed. Otherwise return
    /// the cache itself so the caller can retry.
    pub fn try_into_inner(self) -> Result<D, Self> {
        if self.pending {
            Err(self)
        } else {
            Ok(self.device)
        }
    }

    async fn submit(
        device: &mut D,
        line: &mut CacheLine<N>,
        stats: &mut Stats,
    ) -> Result<(), CacheError<D::Error>> {
        if let Some(lba) = line.lba
            && line.dirty
        {
            device
                .write_sector(lba, &line.data)
                .await
                .map_err(CacheError::Device)?;
            stats.writebacks = stats.writebacks.saturating_add(1);
        }
        Ok(())
    }

    async fn locate(&mut self, lba: u64) -> Result<usize, CacheError<D::Error>> {
        self.clock = self.clock.saturating_add(1);
        let idx = if let Some(i) = self.l1.iter().position(|l| l.lba == Some(lba)) {
            self.stats.l1_hits = self.stats.l1_hits.saturating_add(1);
            i
        } else {
            let i = victim(self.l1);
            if let Some(j) = self.l2.iter().position(|l| l.lba == Some(lba)) {
                self.stats.l2_hits = self.stats.l2_hits.saturating_add(1);
                core::mem::swap(&mut self.l1[i], &mut self.l2[j]);
            } else {
                self.stats.misses = self.stats.misses.saturating_add(1);
                if self.l1[i].lba.is_some() && !self.l2.is_empty() {
                    let j = victim(self.l2);
                    Self::submit(&mut self.device, &mut self.l2[j], &mut self.stats).await?;
                    core::mem::swap(&mut self.l1[i], &mut self.l2[j]);
                } else {
                    Self::submit(&mut self.device, &mut self.l1[i], &mut self.stats).await?;
                }
                // Do not tag a line until its entire sector is available.
                self.l1[i].lba = None;
                self.l1[i].dirty = false;
            }
            i
        };
        self.l1[idx].used = self.clock;
        Ok(idx)
    }
}

impl<D: AsyncBlockDevice, const N: usize> AsyncBlockDevice for CachedDevice<'_, D, N> {
    type Error = CacheError<D::Error>;
    fn sector_size(&self) -> usize {
        N
    }
    fn sector_count(&self) -> u64 {
        self.device.sector_count()
    }
    fn atomic_sector_writes(&self) -> bool {
        self.policy == WritePolicy::Through && self.device.atomic_sector_writes()
    }
    async fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), Self::Error> {
        if out.len() != N || lba >= self.sector_count() {
            return Err(CacheError::InvalidRequest);
        }
        let i = self.locate(lba).await?;
        let line = &mut self.l1[i];
        if line.lba.is_none() {
            self.device
                .read_sector(lba, &mut line.data)
                .await
                .map_err(CacheError::Device)?;
            line.lba = Some(lba);
        }
        out.copy_from_slice(&line.data);
        Ok(())
    }
    async fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), Self::Error> {
        if data.len() != N || lba >= self.sector_count() {
            return Err(CacheError::InvalidRequest);
        }
        let i = self.locate(lba).await?;
        let line = &mut self.l1[i];
        self.pending = true;
        if self.policy == WritePolicy::Through {
            // Even a failed or cancelled write can change a sector.
            line.lba = None;
            self.device
                .write_sector(lba, data)
                .await
                .map_err(CacheError::Device)?;
        }
        line.data.copy_from_slice(data);
        line.lba = Some(lba);
        line.dirty = self.policy == WritePolicy::Back;
        Ok(())
    }
    async fn flush(&mut self) -> Result<(), Self::Error> {
        for line in self.l2.iter_mut().chain(self.l1.iter_mut()) {
            Self::submit(&mut self.device, line, &mut self.stats).await?;
        }
        self.device.flush().await.map_err(CacheError::Device)?;
        // Retain dirty data across submission failures and failed barriers.
        for line in self.l2.iter_mut().chain(self.l1.iter_mut()) {
            line.dirty = false;
        }
        self.pending = false;
        Ok(())
    }
}
