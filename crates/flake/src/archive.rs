//! Unpacking archives.

use std::{
    fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
};

use flate2::bufread::MultiGzDecoder;
use liblzma::bufread::XzDecoder;

use crate::{Error, Result, error::IoContext as _};

/// Unpacks a tar archive, which may be compressed, to the empty `directory`.
///
/// Returns where its files are, without the directory at its top if there is only one, and the time of its latest
/// change in seconds.
pub(crate) fn unpack(url: &str, archive: impl Read, directory: &Path) -> Result<(PathBuf, u64)> {
    let failed = |message: String| Error::Archive { url: url.to_owned(), message };
    let mut archive = BufReader::new(archive);
    let start = archive.fill_buf().map_err(|error| failed(error.to_string()))?;
    let archive: Box<dyn Read> = if start.starts_with(b"\x1f\x8b") {
        Box::new(MultiGzDecoder::new(archive))
    } else if start.starts_with(b"\xfd7zXZ\0") {
        Box::new(XzDecoder::new_multi_decoder(archive))
    } else if start.starts_with(b"\x28\xb5\x2f\xfd") {
        let decoder = zstd::stream::read::Decoder::with_buffer(archive);
        Box::new(decoder.map_err(|error| failed(error.to_string()))?)
    } else if start.starts_with(b"BZh") || start.starts_with(b"PK") {
        return Err(Error::Unsupported("an archive in the format of bzip2 or zip".to_owned()));
    } else {
        Box::new(archive)
    };
    let mut archive = tar::Archive::new(archive);
    archive.set_preserve_mtime(false);
    let mut last_modified = 0;
    for entry in archive.entries().map_err(|error| failed(error.to_string()))? {
        let mut entry = entry.map_err(|error| failed(error.to_string()))?;
        if entry.header().entry_type().is_pax_global_extensions() {
            continue;
        }
        last_modified = last_modified.max(entry.header().mtime().unwrap_or_default());
        entry.unpack_in(directory).map_err(|error| failed(error.to_string()))?;
    }
    let entries =
        fs::read_dir(directory).and_then(Iterator::collect::<Result<Vec<_>, _>>).at(directory)?;
    let files = match &entries[..] {
        [entry] if entry.path().is_dir() => entry.path(),
        _ => directory.to_owned(),
    };
    Ok((files, last_modified))
}
