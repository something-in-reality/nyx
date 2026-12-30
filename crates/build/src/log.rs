//! The log of a build.

use std::fs::{self, File};
use std::io::Write as _;
use std::path::PathBuf;

use bzip2::Compression;
use bzip2::write::BzEncoder;
use store::{LocalStore, StorePath};

use crate::Result;
use crate::error::IoContext as _;

/// The file with the output of a builder, where Nix keeps it.
pub(crate) struct LogFile {
    path: PathBuf,
    file: BzEncoder<File>,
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
        Ok(Self { path, file })
    }

    pub(crate) fn write(&mut self, output: &[u8]) -> Result<()> {
        self.file.write_all(output).at(&self.path)
    }

    pub(crate) fn finish(mut self) -> Result<()> {
        self.file.try_finish().at(&self.path)
    }
}
