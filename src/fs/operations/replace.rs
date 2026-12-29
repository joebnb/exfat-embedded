//! Publish a fresh allocation at an existing directory entry.
use super::{AsyncBlockDevice, EOC, Error, FileSystem, Growth, Scratch};
use crate::Workspace;

impl<D: AsyncBlockDevice> FileSystem<D> {
    /// Replace an existing regular file using separate clusters. A single
    /// directory sector publishes the new stream after its data is flushed.
    /// Flush again before releasing old clusters. No open detached handles
    /// to this file may be reused. See [crate::Session::replace_atomic].
    pub(crate) async fn replace_existing(
        &mut self,
        path: &str,
        data: &[u8],
        scratch: &mut Scratch<'_>,
        work: &mut Workspace,
    ) -> Result<(), Error<D::Error>> {
        let old = self.lookup_with_workspace(path, scratch, work).await?;
        let mut staged = Self::file_from_entry(&old)?;
        if staged.read_only {
            return Err(Error::ReadOnly);
        }
        if !self.is_fat32() && staged.primary.lba != staged.stream.lba {
            return Err(Error::AtomicReplaceUnsupported);
        }
        // Reject an inconsistent chain before publishing anything. Only
        // release clusters that belonged to the old stream.
        let count = staged
            .len()
            .div_ceil(u64::from(self.geometry.bytes_per_cluster()));
        if count != 0 {
            let last = self
                .file_cluster_at(&mut staged, count - 1, scratch)
                .await?;
            if !staged.no_fat_chain && self.next_cluster(last, scratch).await? != EOC {
                return Err(Error::Corrupt);
            }
        } else if staged.first_cluster != 0 {
            return Err(Error::Corrupt);
        }
        staged.first_cluster = 0;
        staged.data_length = 0;
        staged.valid_length = 0;
        staged.no_fat_chain = false;
        staged.cached_cluster_index = None;
        self.grow(&mut staged, data, Growth::Stage, scratch).await?;
        self.flush(scratch).await?;
        self.update_stream(&staged, scratch).await?;
        self.flush(scratch).await?;
        self.release_entry_clusters(&old, scratch).await?;
        self.flush(scratch).await
    }
}
