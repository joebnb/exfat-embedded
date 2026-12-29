//! Optional embedded-io-async 0.7 adapters.
use crate::{AsyncBlockDevice, BufReader, BufWriter, Error, OpenFile};
use core::fmt::Debug;
use embedded_io_async::{BufRead, ErrorKind, ErrorType, Read, Seek, SeekFrom, Write};

impl<E: Debug> embedded_io_async::Error for Error<E> {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::PathNotFound | Self::PartitionNotFound => ErrorKind::NotFound,
            Self::ReadOnly => ErrorKind::PermissionDenied,
            Self::AlreadyExists => ErrorKind::AlreadyExists,
            Self::AtomicReplaceUnsupported
            | Self::UnsupportedSectorSize
            | Self::UnsupportedClusterSize
            | Self::UnexpectedFileSystem => ErrorKind::Unsupported,
            Self::InvalidOpenOptions
            | Self::InvalidPath
            | Self::NameTooLong
            | Self::EndOfFile
            | Self::BufferTooSmall { .. }
            | Self::InvalidSectorSize
            | Self::IsDirectory
            | Self::NotDirectory => ErrorKind::InvalidInput,
            Self::Device(_) | Self::FileTooLarge | Self::DirectoryNotEmpty | Self::NoSpace => {
                ErrorKind::Other
            }
            _ => ErrorKind::InvalidData,
        }
    }
}

impl<D: AsyncBlockDevice> ErrorType for OpenFile<'_, D>
where
    D::Error: Debug,
{
    type Error = Error<D::Error>;
}
impl<D: AsyncBlockDevice> Read for OpenFile<'_, D>
where
    D::Error: Debug,
{
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        OpenFile::read(self, buf).await
    }
}
impl<D: AsyncBlockDevice> Write for OpenFile<'_, D>
where
    D::Error: Debug,
{
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        OpenFile::write(self, buf).await
    }
    async fn flush(&mut self) -> Result<(), Self::Error> {
        OpenFile::flush(self).await
    }
}
impl<D: AsyncBlockDevice> Seek for OpenFile<'_, D>
where
    D::Error: Debug,
{
    async fn seek(&mut self, from: SeekFrom) -> Result<u64, Self::Error> {
        let offset = match from {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::End(delta) => self.len().checked_add_signed(delta),
            SeekFrom::Current(delta) => self.position().checked_add_signed(delta),
        }
        .ok_or(Error::EndOfFile)?;
        OpenFile::seek(self, offset)?;
        Ok(offset)
    }
}

impl<D: AsyncBlockDevice> ErrorType for BufReader<'_, '_, D>
where
    D::Error: Debug,
{
    type Error = Error<D::Error>;
}
impl<D: AsyncBlockDevice> Read for BufReader<'_, '_, D>
where
    D::Error: Debug,
{
    async fn read(&mut self, out: &mut [u8]) -> Result<usize, Self::Error> {
        BufReader::read(self, out).await
    }
}
impl<D: AsyncBlockDevice> BufRead for BufReader<'_, '_, D>
where
    D::Error: Debug,
{
    async fn fill_buf(&mut self) -> Result<&[u8], Self::Error> {
        BufReader::fill_buf(self).await
    }
    fn consume(&mut self, amt: usize) {
        BufReader::consume(self, amt)
    }
}
impl<D: AsyncBlockDevice> ErrorType for BufWriter<'_, '_, D>
where
    D::Error: Debug,
{
    type Error = Error<D::Error>;
}
impl<D: AsyncBlockDevice> Write for BufWriter<'_, '_, D>
where
    D::Error: Debug,
{
    async fn write(&mut self, data: &[u8]) -> Result<usize, Self::Error> {
        BufWriter::write(self, data).await
    }
    async fn flush(&mut self) -> Result<(), Self::Error> {
        BufWriter::flush(self).await
    }
}
