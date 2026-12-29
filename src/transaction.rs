//! Bounded redo transactions with a dedicated, independently addressed log.
//! The log must be reserved exclusively for this volume. Its sector zero
//! starts all zero and must support atomic writes. Always begin here before
//! mounting after reset. Dropping an uncommitted transaction aborts it.
//!
//! Never expose the raw data device during commit or recovery. After an
//! interrupted commit the next begin determines which version is durable.
//! CRCs detect accidental corruption, not malicious modification.

//!
//! ```no_run
//! use exfat_embedded::{AsyncBlockDevice, Error, Scratch, Workspace};
//! use exfat_embedded::transaction::{Record, Transaction, TxError};
//!
//! async fn save_pair<D: AsyncBlockDevice, J: AsyncBlockDevice>(
//!     data: &mut D, log: &mut J, volume_id: u128, records: &mut [Record<512>],
//!     header: &mut [u8; 512], scratch: &mut Scratch<'_>, work: &mut Workspace,
//! ) -> Result<(), Error<TxError<D::Error, J::Error>>> {
//!     let tx = Transaction::begin(data, log, volume_id, records, header)
//!         .await.map_err(Error::Device)?;
//!     tx.run(scratch, work, async |sd| {
//!         sd.write("mode", "normal").await?;
//!         sd.write("revision", "2").await?;
//!         Ok(())
//!     }).await
//! }
//! ```

use crate::mount::{crc32, crc32_step};
use crate::{AsyncBlockDevice, Error, FileSystem, Scratch, Session, Workspace};

const MAGIC: &[u8; 8] = b"EXFATTX1";

/// Caller-owned storage for one distinct modified sector.
pub struct Record<const N: usize = 512> {
    lba: u64,
    bytes: [u8; N],
}

impl<const N: usize> Record<N> {
    /// Use an array of these in static memory for large transactions.
    pub const EMPTY: Self = Self {
        lba: 0,
        bytes: [0; N],
    };
}

/// Transaction recovery and transport errors.
#[derive(Debug, PartialEq, Eq)]
pub enum TxError<D, J> {
    /// The log cannot provide an atomic commit marker or geometry is invalid.
    InvalidLayout,
    /// This log belongs to a different volume or geometry.
    WrongVolume,
    /// Header or payload validation failed. No recovery writes were issued.
    CorruptLog,
    /// More record slots or log sectors are required.
    Full,
    /// Invalid LBA or buffer.
    InvalidRequest,
    /// A prior operation failed and this attempt cannot be committed.
    Aborted,
    /// Data device failure.
    Data(D),
    /// Journal device failure.
    Log(J),
}

type Failure<D, J> = TxError<<D as AsyncBlockDevice>::Error, <J as AsyncBlockDevice>::Error>;

/// Exclusive, read-your-writes view. Only [FileSystem::commit] publishes data.
/// In-transaction flushes check for errors but leave changes staged in RAM.
#[must_use = "dropping a transaction rolls back unpublished changes"]
pub struct Transaction<'a, D, J, const N: usize = 512> {
    data: &'a mut D,
    log: &'a mut J,
    volume_id: u128,
    records: &'a mut [Record<N>],
    header: &'a mut [u8; N],
    used: usize,
    aborted: bool,
}

impl<'a, D: AsyncBlockDevice, J: AsyncBlockDevice, const N: usize> Transaction<'a, D, J, N> {
    /// Recover a previous commit before returning a fresh transaction.
    /// Supply a unique nonzero volume ID, stable across resets. Use a new
    /// identity on reformat. Both devices must honor durable flush barriers.
    /// Reserve 1 + k + ceil(8*k/N) log sectors for k changed sectors.
    pub async fn begin(
        data: &'a mut D,
        log: &'a mut J,
        volume_id: u128,
        records: &'a mut [Record<N>],
        header: &'a mut [u8; N],
    ) -> Result<Self, Failure<D, J>> {
        if !matches!(N, 512 | 1024 | 2048 | 4096)
            || data.sector_size() != N
            || log.sector_size() != N
            || !log.atomic_sector_writes()
            || log.sector_count() < 3
            || volume_id == 0
            || records.is_empty()
        {
            return Err(TxError::InvalidLayout);
        }
        let mut tx = Self {
            data,
            log,
            volume_id,
            records,
            header,
            used: 0,
            aborted: false,
        };
        // A previous attempt to clear or publish the marker may have returned
        // an ambiguous flush error. Order it before reusing any payload slot.
        tx.log.flush().await.map_err(TxError::Log)?;
        tx.log
            .read_sector(0, tx.header)
            .await
            .map_err(TxError::Log)?;
        if tx.header.iter().any(|&b| b != 0) {
            tx.recover().await?;
        }
        Ok(tx)
    }

    /// Number of unique data sectors currently staged.
    pub fn staged_sectors(&self) -> usize {
        self.used
    }

    fn fits(&self, n: usize) -> bool {
        n <= self.records.len()
            && 1 + n as u64 + n.div_ceil(N / 8) as u64 <= self.log.sector_count()
    }

    fn payload_crc(&self) -> u32 {
        let mut value = u32::MAX;
        for record in &self.records[..self.used] {
            value = crc32_step(value, &record.lba.to_le_bytes());
            value = crc32_step(value, &record.bytes);
        }
        !value
    }

    async fn recover(&mut self) -> Result<(), Failure<D, J>> {
        let b = &self.header[..];
        if &b[..8] != MAGIC
            || b[48..52] != crc32(&b[..48]).to_le_bytes()
            || b[52..].iter().any(|&v| v != 0)
        {
            return Err(TxError::CorruptLog);
        }
        if b[8..24] != self.volume_id.to_le_bytes()
            || b[24..32] != self.data.sector_count().to_le_bytes()
            || b[44..48] != (N as u32).to_le_bytes()
        {
            return Err(TxError::WrongVolume);
        }
        let n = usize::try_from(u64::from_le_bytes(b[32..40].try_into().unwrap()))
            .map_err(|_| TxError::Full)?;
        let expected = u32::from_le_bytes(b[40..44].try_into().unwrap());
        if n == 0 {
            return Err(TxError::CorruptLog);
        }
        if !self.fits(n) {
            return Err(TxError::Full);
        }
        let per = N / 8;
        let payload = 1 + n.div_ceil(per) as u64;
        for i in 0..n {
            if i % per == 0 {
                self.log
                    .read_sector(1 + (i / per) as u64, self.header)
                    .await
                    .map_err(TxError::Log)?;
            }
            let offset = (i % per) * 8;
            let lba = u64::from_le_bytes(self.header[offset..offset + 8].try_into().unwrap());
            if lba >= self.data.sector_count() || self.records[..i].iter().any(|r| r.lba == lba) {
                return Err(TxError::CorruptLog);
            }
            self.records[i].lba = lba;
            self.log
                .read_sector(payload + i as u64, &mut self.records[i].bytes)
                .await
                .map_err(TxError::Log)?;
        }
        self.used = n;
        if self.payload_crc() != expected {
            return Err(TxError::CorruptLog);
        }
        self.apply().await
    }

    async fn publish(mut self) -> Result<(), Failure<D, J>> {
        if self.aborted {
            return Err(TxError::Aborted);
        }
        if self.used == 0 {
            return Ok(());
        }
        let records = &self.records[..self.used];
        let per = N / 8;
        for (i, group) in records.chunks(per).enumerate() {
            self.header.fill(0);
            for (r, slot) in group.iter().zip(self.header.chunks_exact_mut(8)) {
                slot.copy_from_slice(&r.lba.to_le_bytes());
            }
            self.log
                .write_sector(1 + i as u64, self.header)
                .await
                .map_err(TxError::Log)?;
        }
        let payload = 1 + self.used.div_ceil(per) as u64;
        for (i, r) in records.iter().enumerate() {
            self.log
                .write_sector(payload + i as u64, &r.bytes)
                .await
                .map_err(TxError::Log)?;
        }
        self.log.flush().await.map_err(TxError::Log)?;
        let checksum = self.payload_crc();
        let b = &mut self.header[..];
        b.fill(0);
        b[..8].copy_from_slice(MAGIC);
        b[8..24].copy_from_slice(&self.volume_id.to_le_bytes());
        b[24..32].copy_from_slice(&self.data.sector_count().to_le_bytes());
        b[32..40].copy_from_slice(&(self.used as u64).to_le_bytes());
        b[40..44].copy_from_slice(&checksum.to_le_bytes());
        b[44..48].copy_from_slice(&(N as u32).to_le_bytes());
        let sum = crc32(&b[..48]);
        b[48..52].copy_from_slice(&sum.to_le_bytes());
        self.log.write_sector(0, b).await.map_err(TxError::Log)?;
        self.log.flush().await.map_err(TxError::Log)?;
        self.apply().await
    }

    async fn apply(&mut self) -> Result<(), Failure<D, J>> {
        for r in &self.records[..self.used] {
            self.data
                .write_sector(r.lba, &r.bytes)
                .await
                .map_err(TxError::Data)?;
        }
        self.data.flush().await.map_err(TxError::Data)?;
        self.header.fill(0);
        self.log
            .write_sector(0, self.header)
            .await
            .map_err(TxError::Log)?;
        self.log.flush().await.map_err(TxError::Log)?;
        self.used = 0;
        Ok(())
    }

    /// Mount, run a group of operations and commit only on success. Propagate
    /// operation errors with ? to roll back the whole group automatically.
    pub async fn run<T>(
        self,
        scratch: &mut Scratch<'_>,
        work: &mut Workspace,
        body: impl AsyncFnOnce(&mut Session<'_, Self>) -> Result<T, Error<Failure<D, J>>>,
    ) -> Result<T, Error<Failure<D, J>>> {
        let mut fs = FileSystem::mount(self, scratch).await?;
        let value = body(&mut fs.session(scratch, work)).await?;
        fs.commit(scratch).await?;
        Ok(value)
    }
}

impl<D: AsyncBlockDevice, J: AsyncBlockDevice, const N: usize> AsyncBlockDevice
    for Transaction<'_, D, J, N>
{
    type Error = Failure<D, J>;
    fn sector_size(&self) -> usize {
        N
    }
    fn sector_count(&self) -> u64 {
        self.data.sector_count()
    }
    async fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), Self::Error> {
        if self.aborted {
            return Err(TxError::Aborted);
        }
        if lba >= self.sector_count() || out.len() != N {
            self.aborted = true;
            return Err(TxError::InvalidRequest);
        }
        if let Some(r) = self.records[..self.used].iter().find(|r| r.lba == lba) {
            out.copy_from_slice(&r.bytes);
            return Ok(());
        }
        self.aborted = true;
        self.data
            .read_sector(lba, out)
            .await
            .map_err(TxError::Data)?;
        self.aborted = false;
        Ok(())
    }
    async fn write_sector(&mut self, lba: u64, bytes: &[u8]) -> Result<(), Self::Error> {
        if self.aborted {
            return Err(TxError::Aborted);
        }
        if lba >= self.sector_count() || bytes.len() != N {
            self.aborted = true;
            return Err(TxError::InvalidRequest);
        }
        let i = if let Some(i) = self.records[..self.used].iter().position(|r| r.lba == lba) {
            i
        } else {
            if !self.fits(self.used + 1) {
                self.aborted = true;
                return Err(TxError::Full);
            }
            self.used += 1;
            self.used - 1
        };
        self.records[i].lba = lba;
        self.records[i].bytes.copy_from_slice(bytes);
        Ok(())
    }
    async fn flush(&mut self) -> Result<(), Self::Error> {
        if self.aborted {
            Err(TxError::Aborted)
        } else {
            Ok(())
        }
    }
}

impl<D: AsyncBlockDevice, J: AsyncBlockDevice, const N: usize>
    FileSystem<Transaction<'_, D, J, N>>
{
    /// Flush filesystem hints, commit the log and apply it. After an error
    /// or cancellation, call [Transaction::begin] before any further access.
    pub async fn commit(mut self, scratch: &mut Scratch<'_>) -> Result<(), Error<Failure<D, J>>> {
        self.flush(scratch).await?;
        self.into_device().publish().await.map_err(Error::Device)
    }
    /// Discard all staged writes, including filesystem allocation hints.
    pub fn rollback(self) {}
}
