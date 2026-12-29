//! Filesystem construction and block-device ownership accessors.

use crate::fs::Metadata;
use crate::{AsyncBlockDevice, Error, FileSystem, FileSystemType, Geometry, Scratch, Volume};

impl<D: AsyncBlockDevice> FileSystem<D> {
    /// Mount `device`, retaining it as this filesystem's exclusive backend.
    pub async fn mount(device: D, scratch: &mut Scratch<'_>) -> Result<Self, Error<D::Error>> {
        Self::mount_recoverable(device, scratch)
            .await
            .map_err(|(_, error)| error)
    }

    /// Mount only if the on-disk filesystem matches the requested type.
    /// This never formats or modifies the device.
    pub async fn mount_as(
        device: D,
        scratch: &mut Scratch<'_>,
        expected: FileSystemType,
    ) -> Result<Self, Error<D::Error>> {
        let fs = Self::mount(device, scratch).await?;
        if fs.kind() != expected {
            return Err(Error::UnexpectedFileSystem);
        }
        Ok(fs)
    }

    /// Auto-detect FAT32 or exFAT and return ownership on failure.
    #[inline(never)]
    pub async fn mount_recoverable(
        mut device: D,
        scratch: &mut Scratch<'_>,
    ) -> Result<Self, (D, Error<D::Error>)> {
        let result = async {
            let partition = crate::mount::discover(&mut device, scratch).await?;
            let size = device.sector_size();
            device
                .read_sector(partition.first_lba, scratch.sector(size))
                .await
                .map_err(Error::Device)?;
            let boot = scratch.sector(size);
            if crate::fat32::looks_like(boot) {
                let (g, f) = crate::fat32::parse(partition, boot)?;
                Ok((g, Metadata::Fat32(f)))
            } else {
                let volume = Volume::mount_partition(&mut device, partition, scratch).await?;
                Ok((volume.geometry(), Metadata::ExFat(volume)))
            }
        }
        .await;
        match result {
            Ok((geometry, metadata)) => Ok(Self {
                device,
                geometry,
                metadata,
                free_clusters: None,
                clock: None,
            }),
            Err(error) => Err((device, error)),
        }
    }

    /// Identify the mounted filesystem.
    pub fn kind(&self) -> FileSystemType {
        match self.metadata {
            Metadata::ExFat(_) => FileSystemType::ExFat,
            Metadata::Fat32(_) => FileSystemType::Fat32,
        }
    }
    /// Return exFAT-specific system entries only on exFAT volumes.
    pub fn exfat_volume(&self) -> Option<&Volume> {
        match &self.metadata {
            Metadata::ExFat(v) => Some(v),
            _ => None,
        }
    }
    pub(crate) fn is_fat32(&self) -> bool {
        self.kind() == FileSystemType::Fat32
    }

    /// Permit alternate 8.3 paths for entries with a VFAT long name (default).
    /// Disable this when application path rules depend on the displayed name.
    /// Native short-only entries remain accessible in either mode.
    pub fn set_short_aliases(&mut self, enabled: bool) {
        if let Metadata::Fat32(meta) = &mut self.metadata {
            meta.aliases = enabled;
        }
    }

    /// Parsed geometry of the mounted volume.
    pub fn geometry(&self) -> Geometry {
        self.geometry
    }

    /// Borrow the underlying block device.
    pub fn device(&self) -> &D {
        &self.device
    }

    /// Mutably borrow the underlying block device.
    pub fn device_mut(&mut self) -> &mut D {
        &mut self.device
    }

    /// Consume the filesystem and return its block device.
    pub fn into_device(self) -> D {
        self.device
    }
}
