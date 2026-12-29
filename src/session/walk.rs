use super::{AsyncBlockDevice, DirectoryEntry, Error, Session};
use crate::{Directory, directory::codec::validate_name};

/// What to do after visiting an entry in [Session::walk].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Walk {
    /// Visit descendants and continue with siblings.
    Continue,
    /// Omit descendants of this directory.
    Skip,
    /// Finish immediately.
    Stop,
}

pub(crate) fn append_name<E>(
    buf: &mut [u8],
    mut len: usize,
    entry: &DirectoryEntry,
) -> Result<usize, Error<E>> {
    let start = len;
    let mut encoded = [0; 4];
    for unit in char::decode_utf16(entry.name_utf16().iter().copied()) {
        let bytes = unit
            .map_err(|_| Error::Corrupt)?
            .encode_utf8(&mut encoded)
            .as_bytes();
        let end = len + bytes.len();
        if end <= buf.len() {
            buf[len..end].copy_from_slice(bytes);
        }
        len = end;
    }
    if len > buf.len() {
        return Err(Error::BufferTooSmall {
            required: len as u64,
        });
    }
    validate_name(core::str::from_utf8(&buf[start..len]).map_err(|_| Error::Corrupt)?)?;
    Ok(len)
}

impl<D: AsyncBlockDevice> Session<'_, D> {
    /// Walk descendants in depth-first disk order, passing absolute UTF-8
    /// paths to the visitor. Storage need only fit the longest path. Parents
    /// are rescanned on ascent so no recursion or heap stack is required.
    pub async fn walk(
        &mut self,
        path: &str,
        buf: &mut [u8],
        mut visit: impl FnMut(&str, &DirectoryEntry) -> Walk,
    ) -> Result<(), Error<D::Error>> {
        let base = crate::path::normalize(path, buf)?.len();
        let mut len = base;
        let mut resume = None;
        loop {
            let dir = if len == 1 {
                Directory::root(self.fs.geometry())
            } else {
                let path = core::str::from_utf8(&buf[..len]).map_err(|_| Error::Corrupt)?;
                self.metadata(path)
                    .await?
                    .directory()
                    .ok_or(Error::NotDirectory)?
            };
            let mut next = Ok(None);
            self.fs
                .read_directory_into(dir, &mut self.scratch, &mut self.work.entry_set, |entry| {
                    if let Some(locator) = resume {
                        if entry.is_directory && entry.primary == locator {
                            resume = None;
                        }
                        return true;
                    }
                    let start = if len == 1 { len } else { len + 1 };
                    if len != 1 && len < buf.len() {
                        buf[len] = b'/';
                    }
                    let end = match append_name(buf, start, entry) {
                        Ok(end) => end,
                        Err(e) => {
                            next = Err(e);
                            return false;
                        }
                    };
                    let Ok(name) = core::str::from_utf8(&buf[..end]) else {
                        next = Err(Error::Corrupt);
                        return false;
                    };
                    match visit(name, entry) {
                        Walk::Stop => {
                            next = Ok(Some(0));
                            false
                        }
                        Walk::Continue if entry.is_directory => {
                            next = Ok(Some(end));
                            false
                        }
                        _ => true,
                    }
                })
                .await?;
            if resume.is_some() {
                return Err(Error::Corrupt);
            }
            match next? {
                Some(0) => return Ok(()),
                Some(end) => len = end,
                None if len == base => return Ok(()),
                None => {
                    resume = Some(dir.primary.ok_or(Error::Corrupt)?);
                    len = buf[..len]
                        .iter()
                        .rposition(|&b| b == b'/')
                        .ok_or(Error::Corrupt)?
                        .max(1);
                }
            }
        }
    }
}
