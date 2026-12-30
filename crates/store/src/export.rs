//! Several store objects with what is known about them as one stream, as `nix-store --export`
//! writes it.
//!
//! Each object is a one, its archive, a magic number, its path, the number of its references, the
//! references, the derivation that it comes from or an empty text, and a zero. A zero is after the
//! last one. All numbers have 64 bits.

use std::collections::BTreeSet;
use std::io::{BufRead, Write};

use crate::nar::{Reader, malformed, restore_next, write_text};
use crate::store::sorted;
use crate::{Error, PathInfo, Result, Signatures, Store, StorePath, nar};

const MAGIC: u64 = 0x4558_494e;

/// The length of the longest store path.
const PATH_MAX: u64 = 255;

/// Writes `paths`, without their closures, to `out`. Each one is after those that it refers to.
///
/// # Errors
///
/// If one of the paths is not valid, or reading or writing fails.
pub fn export(
    store: &dyn Store,
    paths: &BTreeSet<StorePath>,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    for info in sorted(paths, |path| store.info(path), |path| paths.contains(path))? {
        number(out, 1)?;
        store.archive(&info.path, out)?;
        number(out, MAGIC)?;
        path(out, Some(&info.path))?;
        number(out, info.references.len() as u64)?;
        info.references.iter().try_for_each(|reference| path(out, Some(reference)))?;
        path(out, info.deriver.as_ref())?;
        number(out, 0)?;
    }
    number(out, 0)
}

/// Adds the objects that [`export`] has written to `store`, and returns their paths in the order in
/// which they are there. They have no signatures, so the caller vouches for them.
///
/// Each object is written to the directory for temporary files first.
///
/// # Errors
///
/// If the stream is malformed, or adding an object fails as in [`Store::add_all`].
pub fn import(store: &dyn Store, input: &mut impl BufRead) -> Result<Vec<StorePath>> {
    let mut paths = Vec::new();
    loop {
        match Reader(input).length()? {
            0 => return Ok(paths),
            1 => {}
            _ => return Err(malformed("neither an object nor an end")),
        }
        let directory = tempfile::tempdir().map_err(Error::Stream)?;
        let files = directory.path().join("object");
        restore_next(input, &files)?;
        let mut reader = Reader(input);
        if reader.length()? != MAGIC {
            return Err(malformed("no path after an object"));
        }
        let path = required_path(&mut reader)?;
        let count = reader.length()?;
        let references = (0..count).map(|_| required_path(&mut reader)).collect::<Result<_>>()?;
        let deriver = read_path(&mut reader)?;
        if reader.length()? != 0 {
            return Err(malformed("a signature, which is not supported"));
        }
        let (nar_hash, nar_size) = nar::hash(&files)?;
        let info = PathInfo {
            path: path.clone(),
            nar_hash,
            nar_size,
            references,
            deriver,
            signatures: Vec::new(),
            content_address: None,
            is_built_here: false,
        };
        let mut write = |_: &PathInfo, writer: &mut (dyn Write + Send)| nar::dump(&files, writer);
        store.add_all(&[info], Signatures::Ignored, &mut write)?;
        paths.push(path);
    }
}

fn number(out: &mut dyn Write, number: u64) -> Result<()> {
    out.write_all(&number.to_le_bytes()).map_err(Error::Stream)
}

fn path(mut out: &mut dyn Write, path: Option<&StorePath>) -> Result<()> {
    let text = path.map_or_default(ToString::to_string);
    write_text(&mut out, text.as_bytes()).map_err(Error::Stream)
}

fn required_path(reader: &mut Reader<'_, impl BufRead>) -> Result<StorePath> {
    read_path(reader)?.ok_or_else(|| malformed("an empty path"))
}

fn read_path(reader: &mut Reader<'_, impl BufRead>) -> Result<Option<StorePath>> {
    let text = reader.text(PATH_MAX)?;
    if text.is_empty() {
        return Ok(None);
    }
    str::from_utf8(&text).map_err(|_| malformed("a path that is not UTF-8"))?.parse().map(Some)
}
