//! Allocation-free UTF-8 paths shared by both formats.
use crate::{Error, directory::codec::validate_name};

pub(crate) fn components<E>(path: &str) -> Result<impl Iterator<Item = &str> + Clone, Error<E>> {
    if path.is_empty() {
        return Err(Error::InvalidPath);
    }
    let parts = path.split('/').filter(|s| !s.is_empty());
    for part in parts.clone() {
        validate_name(part)?;
    }
    Ok(parts)
}

/// Normalize absolute or root-relative paths into caller storage. Collapse
/// duplicate separators and reject dot segments, invalid names and empty input.
pub fn normalize_path<'a>(
    path: &str,
    out: &'a mut [u8],
) -> Result<&'a str, Error<core::convert::Infallible>> {
    normalize(path, out)
}

pub(crate) fn normalize<'a, E>(path: &str, out: &'a mut [u8]) -> Result<&'a str, Error<E>> {
    let parts = components(path)?;
    let required = parts.clone().map(|p| 1 + p.len()).sum::<usize>().max(1);
    if required > out.len() {
        return Err(Error::BufferTooSmall {
            required: required as u64,
        });
    }
    out[0] = b'/';
    let mut len = 0;
    for part in parts {
        out[len] = b'/';
        len += 1;
        out[len..len + part.len()].copy_from_slice(part.as_bytes());
        len += part.len();
    }
    core::str::from_utf8(&out[..required]).map_err(|_| Error::InvalidUtf8)
}
