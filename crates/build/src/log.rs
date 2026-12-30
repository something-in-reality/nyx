//! The log of a build.

use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use bzip2::Compression;
use bzip2::write::BzEncoder;
use store::{Store, StorePath};

use crate::Result;
use crate::error::IoContext as _;

/// The file with the output of a builder, where Nix keeps it.
pub(crate) struct Log {
    path: PathBuf,
    file: BzEncoder<File>,
}

impl Log {
    /// Creates the log of the derivation at `path`, in place of that of an earlier build.
    pub(crate) fn create(store: &Store, path: &StorePath) -> Result<Self> {
        let path = file(store, path);
        let directory = path.parent().unwrap_or(&path);
        fs::create_dir_all(directory).at(directory)?;
        let file = BzEncoder::new(File::create(&path).at(&path)?, Compression::best());
        Ok(Self { path, file })
    }

    pub(crate) fn write(&mut self, output: &[u8]) -> Result<()> {
        self.file.write_all(output).at(&self.path)
    }

    pub(crate) fn finish(mut self) -> Result<()> {
        self.file.try_finish().at(&self.path)
    }
}

/// The file with the log of the derivation at `path`, compressed with bzip2.
pub(crate) fn file(store: &Store, path: &StorePath) -> PathBuf {
    let (directory, name) = path.base_name().split_at(2);
    let state = store.state_dir();
    state
        .parent()
        .unwrap_or(state)
        .join(Path::new("log/nix/drvs"))
        .join(directory)
        .join(format!("{name}.bz2"))
}
