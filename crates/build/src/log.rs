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

/// The length from which a line is reported although it goes on. Its rest is another line.
const MAX_LINE: usize = 1 << 16;

/// The output of a builder: a file where Nix keeps it, and its lines for `report`.
pub(crate) struct BuildLog<F> {
    path: PathBuf,
    file: BzEncoder<File>,
    end: Vec<u8>,
    /// The last line, as far as it is there.
    line: Vec<u8>,
    report: F,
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

/// Adds `output` to `line`, and calls `report` with each line that is complete, without its end.
fn split(line: &mut Vec<u8>, output: &[u8], mut report: impl FnMut(&[u8])) {
    for part in output.split_inclusive(|&byte| byte == b'\n') {
        if line.len() >= MAX_LINE && part != b"\n" {
            report(line);
            line.clear();
        }
        line.extend(part);
        if line.ends_with(b"\n") {
            line.pop();
            report(line);
            line.clear();
        }
    }
}

impl<F: FnMut(&[u8])> BuildLog<F> {
    /// Creates the log of the derivation at `path`, in place of that of an earlier build.
    pub(crate) fn create(store: &LocalStore, path: &StorePath, report: F) -> Result<Self> {
        let (directory, name) = path.base_name().split_at(2);
        let state = store.state_dir();
        let logs = state.parent().unwrap_or(state).join("log/nix/drvs");
        let directory = logs.join(directory);
        fs::create_dir_all(&directory).at(&directory)?;
        let path = directory.join(format!("{name}.bz2"));
        let file = BzEncoder::new(File::create(&path).at(&path)?, Compression::best());
        Ok(Self { path, file, end: Vec::new(), line: Vec::new(), report })
    }

    pub(crate) fn write(&mut self, output: &[u8]) -> Result<()> {
        split(&mut self.line, output, &mut self.report);
        self.end.extend(output);
        if self.end.len() > 2 * END {
            self.end.drain(..self.end.len() - END);
        }
        self.file.write_all(output).at(&self.path)
    }

    /// Completes the file, and returns the last `count` lines, as far as they are kept.
    pub(crate) fn finish(mut self, count: usize) -> Result<String> {
        if !self.line.is_empty() {
            (self.report)(&self.line);
        }
        self.file.try_finish().at(&self.path)?;
        let end = String::from_utf8_lossy(&self.end);
        let lines: Vec<_> = end.lines().collect();
        Ok(lines[lines.len().saturating_sub(count)..].join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lines of what is written in `parts`, and what is there of the last one.
    fn lines(parts: &[&[u8]]) -> (Vec<Vec<u8>>, Vec<u8>) {
        let (mut lines, mut line) = (Vec::new(), Vec::new());
        for part in parts {
            split(&mut line, part, |line| lines.push(line.to_owned()));
            assert!(line.capacity() <= 4 * MAX_LINE);
        }
        (lines, line)
    }

    #[test]
    fn output_is_split_into_lines() {
        let (lines, line) = lines(&[b"a\n\nb", b"c\n", b"", b"\nd"]);
        assert_eq!(lines, [&b"a"[..], b"", b"bc", b""]);
        assert_eq!(line, b"d");
    }

    #[test]
    fn the_end_of_a_long_line_is_no_line() {
        let long = vec![b'x'; MAX_LINE];
        assert_eq!(lines(&[&long, b"\n", b"y"]), (vec![long.clone()], b"y".to_vec()));
    }

    /// A builder may write without ever ending a line.
    #[test]
    fn a_long_line_is_reported_in_parts() {
        let (lines, line) = lines(&vec![&[b'x'; 1 << 12][..]; 1000]);
        assert_eq!(lines.concat().len() + line.len(), 1000 << 12);
        assert!(lines.iter().all(|line| line.len() == MAX_LINE));
    }
}
