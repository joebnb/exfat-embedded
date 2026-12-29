//! Reusable open policies for readable file handles.
use super::{AsyncBlockDevice, Error, Mode, OpenFile, Session};

/// Options for [Session::open_with]. Every handle can read. By default
/// the file must exist and writes are disabled. Append enables writing.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OpenOptions {
    write: bool,
    append: bool,
    create: bool,
    create_new: bool,
    truncate: bool,
}

impl OpenOptions {
    /// Open an existing file for reading.
    pub const fn new() -> Self {
        Self {
            write: false,
            append: false,
            create: false,
            create_new: false,
            truncate: false,
        }
    }
    /// Permit writes at the current cursor.
    pub const fn write(mut self, enabled: bool) -> Self {
        self.write = enabled;
        self
    }
    /// Force each write to EOF, including after a seek.
    pub const fn append(mut self, enabled: bool) -> Self {
        self.append = enabled;
        self
    }
    /// Create a missing file. Existing data is preserved by default.
    pub const fn create(mut self, enabled: bool) -> Self {
        self.create = enabled;
        self
    }
    /// Require a new file. Takes precedence over create and truncate.
    pub const fn create_new(mut self, enabled: bool) -> Self {
        self.create_new = enabled;
        self
    }
    /// Empty an existing file on open. Incompatible with append.
    pub const fn truncate(mut self, enabled: bool) -> Self {
        self.truncate = enabled;
        self
    }
}

impl<D: AsyncBlockDevice> Session<'_, D> {
    /// Open with a reusable policy. Invalid options fail before device I/O.
    pub async fn open_with(
        &mut self,
        path: &str,
        options: OpenOptions,
    ) -> Result<OpenFile<'_, D>, Error<D::Error>> {
        let writable = options.write || options.append;
        if (!writable && (options.create || options.create_new || options.truncate))
            || (options.append && options.truncate && !options.create_new)
        {
            return Err(Error::InvalidOpenOptions);
        }
        let mut f = if options.create_new {
            self.fs
                .create_new_with_workspace(path, &mut self.scratch, self.work)
                .await?
        } else {
            match self
                .fs
                .open_with_workspace(path, &mut self.scratch, self.work)
                .await
            {
                Ok(mut file) => {
                    if writable && file.read_only {
                        return Err(Error::ReadOnly);
                    }
                    if options.truncate {
                        self.fs.truncate(&mut file, 0, &mut self.scratch).await?;
                    }
                    file
                }
                Err(Error::PathNotFound) if options.create => {
                    self.fs
                        .create_new_with_workspace(path, &mut self.scratch, self.work)
                        .await?
                }
                Err(e) => return Err(e),
            }
        };
        let mode = if options.append {
            f.position = f.len();
            Mode::Append
        } else if writable {
            Mode::Update
        } else {
            Mode::Read
        };
        Ok(self.bind(f, mode))
    }
}
