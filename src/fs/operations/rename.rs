//! Rename within a directory, retaining the original file and stream metadata.
use super::utf8_to_utf16;
use crate::{AsyncBlockDevice, Directory, Error, FileSystem, Scratch, Workspace};
impl<D: AsyncBlockDevice> FileSystem<D> {
    /// Rename a file or directory inside its current parent directory.
    ///
    /// The operation preserves all stream metadata and timestamps. If the
    /// new name needs more directory slots, it writes a replacement entry set
    /// in the same parent before retiring the original one.
    pub async fn rename(
        &mut self,
        path: &str,
        new_name: &str,
        scratch: &mut Scratch<'_>,
    ) -> Result<(), Error<D::Error>> {
        let mut workspace = Workspace::new();
        self.rename_with_workspace(path, new_name, scratch, &mut workspace)
            .await
    }

    /// [`Self::rename`] using caller-owned workspace.
    pub async fn rename_with_workspace(
        &mut self,
        path: &str,
        new_name: &str,
        scratch: &mut Scratch<'_>,
        workspace: &mut Workspace,
    ) -> Result<(), Error<D::Error>> {
        let entry = self.lookup_with_workspace(path, scratch, workspace).await?;
        // Look up the parent before encoding the new name. Both use the same workspace.
        let parent = match path.trim_matches('/').rsplit_once('/') {
            Some((parent, _)) => self
                .lookup_with_workspace(parent, scratch, workspace)
                .await?
                .directory()
                .ok_or(Error::NotDirectory)?,
            None => Directory::root(self.geometry),
        };
        let len = utf8_to_utf16(new_name, &mut workspace.utf16)?;
        if self.find_child(parent, len, scratch, workspace).await? {
            if workspace.entry_set.entry().primary != entry.primary {
                return Err(Error::AlreadyExists);
            }
            if entry.name_utf16() == &workspace.utf16[..len] {
                return Ok(());
            }
        }
        if entry.read_only {
            return Err(Error::ReadOnly);
        }
        if self.is_fat32() {
            self.vfat_create(
                parent,
                len,
                Some(&entry),
                entry.is_directory,
                scratch,
                workspace,
            )
            .await?;
            return self.retire_entry_set(&entry, scratch).await;
        }
        let old = &entry.entry_locs[..usize::from(entry.entry_count)];
        let count = 2 + len.div_ceil(15);
        let relocated;
        let slots = if count > old.len() {
            relocated = self
                .find_free_entries(parent, count, scratch, workspace)
                .await?;
            &relocated[..count]
        } else {
            &old[..count]
        };
        let name = &workspace.utf16[..len];
        let hash = self.upcase_name_hash(name, scratch).await?;
        let size = usize::from(self.geometry.bytes_per_sector);
        // Copy the original rows verbatim except for name fields and checksum.
        // In particular, valid data length may be smaller than allocated length.
        let mut header = [[0u8; 32]; 2];
        for (row, loc) in header.iter_mut().zip(old) {
            self.device
                .read_sector(loc.lba, scratch.sector(size))
                .await
                .map_err(Error::Device)?;
            let pos = usize::from(loc.offset);
            row.copy_from_slice(&scratch.sector(size)[pos..pos + 32]);
        }
        header[0][1] = (count - 1) as u8;
        header[1][3] = len as u8;
        header[1][4..6].copy_from_slice(&hash.to_le_bytes());
        self.publish_entry_set(slots, header, name, scratch).await?;
        // A shorter name uses fewer secondaries. Retire only the surplus slots.
        self.retire_slots(
            if count > old.len() {
                old
            } else {
                &old[count..]
            },
            scratch,
        )
        .await
    }
}
