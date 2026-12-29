//! Borrowed, allocation-free adapters for small reads and writes.
use super::{AsyncBlockDevice, Error, Mode, OpenFile};

/// Read ahead into caller storage. Only consumed bytes advance the file cursor.
pub struct BufReader<'b, 'a, D> {
    stream: &'b mut OpenFile<'a, D>,
    buf: &'b mut [u8],
    start: usize,
    end: usize,
}

/// Batch small writes. Explicitly flush before dropping the adapter.
/// After a device error discard the handle and remount before recovery.
#[must_use = "buffered bytes require an explicit flush or finish"]
pub struct BufWriter<'b, 'a, D> {
    stream: &'b mut OpenFile<'a, D>,
    buf: &'b mut [u8],
    used: usize,
}

impl<'a, D: AsyncBlockDevice> OpenFile<'a, D> {
    /// Borrow a nonempty read-ahead buffer. A sector multiple is recommended.
    pub fn buffered_reader<'b>(
        &'b mut self,
        buf: &'b mut [u8],
    ) -> Result<BufReader<'b, 'a, D>, Error<D::Error>> {
        if buf.is_empty() {
            return Err(Error::BufferTooSmall { required: 1 });
        }
        Ok(BufReader {
            stream: self,
            buf,
            start: 0,
            end: 0,
        })
    }

    /// Borrow a nonempty write buffer. Dropping it discards pending writes.
    pub fn buffered_writer<'b>(
        &'b mut self,
        buf: &'b mut [u8],
    ) -> Result<BufWriter<'b, 'a, D>, Error<D::Error>> {
        if self.mode == Mode::Read {
            return Err(Error::ReadOnly);
        }
        if buf.is_empty() {
            return Err(Error::BufferTooSmall { required: 1 });
        }
        Ok(BufWriter {
            stream: self,
            buf,
            used: 0,
        })
    }
}

impl<D: AsyncBlockDevice> BufReader<'_, '_, D> {
    async fn refill(&mut self) -> Result<(), Error<D::Error>> {
        if self.start == self.end {
            // A multi-sector read can suspend after advancing the cursor.
            // Restore it on success, failure and cancellation without copying
            // the detached handle into the future.
            struct RestoreCursor<'a> {
                pos: u64,
                file: &'a mut crate::File,
            }
            impl Drop for RestoreCursor<'_> {
                fn drop(&mut self) {
                    self.file.position = self.pos;
                }
            }
            let cursor = RestoreCursor {
                pos: self.stream.position(),
                file: &mut self.stream.file,
            };
            self.end = self
                .stream
                .fs
                .read(cursor.file, self.buf, &mut self.stream.scratch)
                .await?;
            self.start = 0;
        }
        Ok(())
    }

    /// Inspect unread data without advancing. An empty slice means EOF.
    pub async fn fill_buf(&mut self) -> Result<&[u8], Error<D::Error>> {
        self.refill().await?;
        Ok(&self.buf[self.start..self.end])
    }

    /// Advance by up to the number of bytes currently buffered.
    pub fn consume(&mut self, count: usize) {
        let count = count.min(self.end - self.start);
        self.start += count;
        self.stream.file.position += count as u64;
    }

    /// Copy available bytes, refilling at most once.
    pub async fn read(&mut self, out: &mut [u8]) -> Result<usize, Error<D::Error>> {
        if out.is_empty() {
            return Ok(0);
        }
        self.refill().await?;
        let n = out.len().min(self.end - self.start);
        out[..n].copy_from_slice(&self.buf[self.start..self.start + n]);
        self.consume(n);
        Ok(n)
    }

    /// Read through LF, including the terminator. Returns a final unterminated
    /// line once, then zero at EOF. An oversized line is consumed in full
    /// and BufferTooSmall reports its byte length, including any CR/LF.
    pub async fn read_line(&mut self, out: &mut [u8]) -> Result<usize, Error<D::Error>> {
        self.read_until(b'\n', out).await
    }

    /// Read one UTF-8 line, stripping LF and its optional preceding CR.
    /// Empty lines return `Some("")`. Only EOF returns `None`. The buffer
    /// must fit the terminator. Invalid UTF-8 consumes just that line.
    pub async fn read_line_str<'o>(
        &mut self,
        out: &'o mut [u8],
    ) -> Result<Option<&'o str>, Error<D::Error>> {
        let n = self.read_line(out).await?;
        if n == 0 {
            return Ok(None);
        }
        let mut line = &out[..n];
        if let Some(body) = line.strip_suffix(b"\n") {
            line = body.strip_suffix(b"\r").unwrap_or(body);
        }
        core::str::from_utf8(line)
            .map(Some)
            .map_err(|_| Error::InvalidUtf8)
    }

    /// Read through the delimiter, including it. Oversized records are
    /// consumed before returning the required size, just like read_line.
    pub async fn read_until(
        &mut self,
        delimiter: u8,
        out: &mut [u8],
    ) -> Result<usize, Error<D::Error>> {
        let mut total = 0u64;
        loop {
            self.refill().await?;
            let bytes = &self.buf[self.start..self.end];
            if bytes.is_empty() {
                break;
            }
            let boundary = bytes.iter().position(|&v| v == delimiter);
            let n = boundary.map_or(bytes.len(), |i| i + 1);
            if total < out.len() as u64 {
                let offset = total as usize;
                let amount = n.min(out.len() - offset);
                out[offset..offset + amount].copy_from_slice(&bytes[..amount]);
            }
            self.consume(n);
            total += n as u64;
            if boundary.is_some() {
                break;
            }
        }
        if total > out.len() as u64 {
            return Err(Error::BufferTooSmall { required: total });
        }
        Ok(total as usize)
    }
}

impl<D: AsyncBlockDevice> BufWriter<'_, '_, D> {
    /// Bytes still held in memory.
    pub fn pending(&self) -> usize {
        self.used
    }

    async fn drain(&mut self) -> Result<(), Error<D::Error>> {
        while self.used != 0 {
            let n = self.stream.write(&self.buf[..self.used]).await?;
            if n == 0 {
                return Err(Error::EndOfFile);
            }
            self.buf.copy_within(n..self.used, 0);
            self.used -= n;
        }
        Ok(())
    }

    /// Accept one chunk, draining a full buffer first. Large writes can
    /// bypass the buffer. Cancellation may leave a partial device write.
    pub async fn write(&mut self, data: &[u8]) -> Result<usize, Error<D::Error>> {
        if data.is_empty() {
            return Ok(0);
        }
        if self.used == self.buf.len() {
            self.drain().await?;
        }
        if self.used == 0 && data.len() >= self.buf.len() {
            return self.stream.write(data).await;
        }
        let n = data.len().min(self.buf.len() - self.used);
        self.buf[self.used..self.used + n].copy_from_slice(&data[..n]);
        self.used += n;
        Ok(n)
    }

    /// Buffer all bytes, draining as necessary.
    pub async fn write_all(&mut self, mut data: &[u8]) -> Result<(), Error<D::Error>> {
        while !data.is_empty() {
            let n = self.write(data).await?;
            if n == 0 {
                return Err(Error::EndOfFile);
            }
            data = &data[n..];
        }
        Ok(())
    }

    /// Write pending bytes and flush the device.
    pub async fn flush(&mut self) -> Result<(), Error<D::Error>> {
        self.drain().await?;
        self.stream.flush().await
    }

    /// Flush and release the borrow of the stream.
    pub async fn finish(mut self) -> Result<(), Error<D::Error>> {
        self.flush().await
    }
}
