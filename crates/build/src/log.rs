//! The log of a build.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write as _};
use std::path::{Path, PathBuf};

use bzip2::Compression;
use bzip2::read::BzDecoder;
use bzip2::write::BzEncoder;
use store::{LocalStore, Store, StorePath};

use crate::Result;
use crate::error::IoContext as _;

/// The number of bytes of the output that are kept in memory.
const END: usize = 1 << 16;

/// The file with the output of a builder, where Nix keeps it.
pub(crate) struct LogFile {
    path: PathBuf,
    file: BzEncoder<File>,
    end: Vec<u8>,
}

/// Reads what the last builder of the derivation at `path` wrote. `store` is on this machine.
///
/// # Errors
///
/// If there is no log.
pub fn open_log(store: &dyn Store, path: &StorePath) -> io::Result<impl Read + use<>> {
    let directory = store.directory().and_then(Path::parent).ok_or(ErrorKind::Unsupported)?;
    let (start, end) = path.base_name().split_at(2);
    let file = directory.join("var/log/nix/drvs").join(start).join(format!("{end}.bz2"));
    Ok(BzDecoder::new(File::open(file)?))
}

impl LogFile {
    /// Creates the log of the derivation at `path`, in place of that of an earlier build.
    pub(crate) fn create(store: &LocalStore, path: &StorePath) -> Result<Self> {
        let (directory, name) = path.base_name().split_at(2);
        let state = store.state_dir();
        let logs = state.parent().unwrap_or(state).join("log/nix/drvs");
        let directory = logs.join(directory);
        fs::create_dir_all(&directory).at(&directory)?;
        let path = directory.join(format!("{name}.bz2"));
        let file = BzEncoder::new(File::create(&path).at(&path)?, Compression::best());
        Ok(Self { path, file, end: Vec::new() })
    }

    pub(crate) fn write(&mut self, output: &[u8]) -> Result<()> {
        self.end.extend(output);
        if self.end.len() > 2 * END {
            self.end.drain(..self.end.len() - END);
        }
        self.file.write_all(output).at(&self.path)
    }

    /// Completes the file, and returns the last `count` lines, as far as they are kept.
    pub(crate) fn finish(mut self, count: usize) -> Result<String> {
        self.file.try_finish().at(&self.path)?;
        let end = String::from_utf8_lossy(&self.end);
        let lines: Vec<_> = end.lines().collect();
        Ok(lines[lines.len().saturating_sub(count)..].join("\n"))
    }
}
