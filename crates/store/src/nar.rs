//! Nix archives: file system objects as streams of bytes.
//!
//! An archive holds what identifies a file system object: names, contents, targets of symbolic
//! links and whether a file is executable. The same object always gives the same archive.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, symlink};
use std::path::Path;

use bstr::ByteSlice as _;

use crate::error::IoContext as _;
use crate::object::{Contents, Kind, Object, Step, Tree, kind};
use crate::{Algorithm, Error, Hash, Hasher, Result};

const MAGIC: &[u8] = b"nix-archive-1";

/// The length of the longest name of a file.
const NAME_MAX: u64 = 255;

/// The length of the longest target of a symbolic link.
const TARGET_MAX: u64 = 4095;

const BUFFER: usize = 1 << 16;

/// Whether names that differ only in case get a suffix on disk, as Nix does on macOS, where file
/// systems usually ignore case.
const CASE_HACK: bool = cfg!(target_os = "macos");

const CASE_SUFFIX: &[u8] = b"~nix~case~hack~";

/// Writes the archive of the object at `path` to `out`.
///
/// Others may change the files meanwhile. No link is followed, so the archive has only what was in the object.
///
/// # Errors
///
/// If reading or writing fails, or a file is neither regular, a directory nor a symbolic link.
pub fn dump(path: &Path, out: impl Write) -> Result<()> {
    dump_filtered(path, |_, _| Ok(true), out)
}

/// Writes the archive of the object at `path` to `out`, without the files inside it for which
/// `filter` returns `false`.
///
/// # Errors
///
/// As [`dump`], and if `filter` fails.
pub fn dump_filtered<E: From<Error>>(
    path: &Path,
    filter: impl FnMut(&Path, Kind) -> Result<bool, E>,
    out: impl Write,
) -> Result<(), E> {
    Dumper { out: BufWriter::with_capacity(BUFFER, out), case_hack: CASE_HACK }.dump(path, filter)
}

/// The SHA-256 hash and the size of the archive of the object at `path`.
///
/// # Errors
///
/// As [`dump`].
pub fn hash(path: &Path) -> Result<(Hash, u64)> {
    let mut hasher = Hasher::new(Algorithm::Sha256);
    dump(path, &mut hasher)?;
    let size = hasher.written();
    Ok((hasher.finish(), size))
}

/// The archive of a regular file with the given contents that is not executable.
#[must_use]
pub fn of_file(contents: &[u8]) -> Vec<u8> {
    let mut archive = Vec::with_capacity(contents.len() + 128);
    for text in [MAGIC, b"(", b"type", b"regular", b"contents", contents, b")"] {
        archive.extend((text.len() as u64).to_le_bytes());
        archive.extend(text);
        archive.extend(padding(text.len() as u64));
    }
    archive
}

/// The contents of the file in an archive that [`of_file`] returned.
///
/// # Errors
///
/// If the archive is another one.
pub fn contents(archive: &[u8]) -> Result<&[u8]> {
    let empty = of_file(&[]);
    // After the header follow the length of the contents and `)` as a text.
    let (header, _) = empty.split_at(empty.len() - 24);
    archive
        .strip_prefix(header)
        .and_then(|rest| rest.split_first_chunk())
        .and_then(|(length, rest)| rest.get(..usize::try_from(u64::from_le_bytes(*length)).ok()?))
        .ok_or_else(|| malformed("more than a file that is not executable"))
}

/// Creates the object of `archive` at `path`, where nothing exists.
///
/// Reads `archive` to its end. After an error, part of the object may exist.
///
/// # Errors
///
/// If reading or writing fails, or the archive is not one that [`dump`] writes.
pub fn restore(archive: impl Read, path: &Path) -> Result<()> {
    let mut archive = BufReader::with_capacity(BUFFER, archive);
    restore_next(&mut archive, path)?;
    match archive.fill_buf().map_err(Error::Stream)? {
        [] => Ok(()),
        _ => Err(malformed("data after the end")),
    }
}

/// Creates the object of the archive that `input` starts with at `path`, where nothing exists.
///
/// # Errors
///
/// As [`restore`].
pub(crate) fn restore_next(input: &mut impl BufRead, path: &Path) -> Result<()> {
    Restorer { archive: Reader(input), case_hack: CASE_HACK }.restore(path)
}

/// Writes a text as archives contain it.
pub(crate) fn write_text(out: &mut impl Write, text: &[u8]) -> io::Result<()> {
    let length = text.len() as u64;
    out.write_all(&length.to_le_bytes())?;
    out.write_all(text)?;
    out.write_all(padding(length))
}

/// The zeros that follow a text of the given length.
fn padding(length: u64) -> &'static [u8] {
    &[0; 8][..(length.wrapping_neg() % 8) as usize]
}

struct Dumper<W: Write> {
    out: BufWriter<W>,
    case_hack: bool,
}

impl<W: Write> Dumper<W> {
    fn dump<E: From<Error>>(
        mut self,
        path: &Path,
        mut filter: impl FnMut(&Path, Kind) -> Result<bool, E>,
    ) -> Result<(), E> {
        self.texts(&[MAGIC])?;
        let mut tree = Tree::new(path)?;
        while let Some(step) = tree.next() {
            if step == Step::Object {
                let object = tree.object();
                if tree.is_inside() {
                    let name = self.name(object.name);
                    self.texts(&[b"entry", b"(", b"name", name, b"node"])?;
                }
                self.texts(&[b"(", b"type"])?;
                match kind(&object.stat()?) {
                    Kind::Directory => {
                        self.texts(&[b"directory"])?;
                        let Contents { file, entries } = object.open_directory()?;
                        let entries = self.select(object.path, entries, &mut filter)?;
                        tree.enter(file, entries)?;
                        continue;
                    }
                    Kind::File => self.file(&object)?,
                    Kind::Symlink => {
                        let target = object.read_link()?;
                        self.texts(&[b"symlink", b"target", target.as_bytes()])?;
                    }
                    Kind::Other => return Err(Error::FileType(object.path.to_owned()).into()),
                }
            }
            self.texts(&[b")"])?;
            if tree.is_inside() {
                // The end of the entry.
                self.texts(&[b")"])?;
            }
        }
        self.out.flush().map_err(Error::Stream)?;
        Ok(())
    }

    /// The name in the archive of what has `name` on disk.
    fn name<'n>(&self, name: &'n OsStr) -> &'n [u8] {
        let name = name.as_bytes();
        let end = if self.case_hack { name.find(CASE_SUFFIX) } else { None };
        &name[..end.unwrap_or(name.len())]
    }

    /// The entries of a directory that `filter` includes, sorted by their names in the archive.
    fn select<E: From<Error>>(
        &self,
        directory: &Path,
        mut entries: Vec<(OsString, Kind)>,
        filter: &mut impl FnMut(&Path, Kind) -> Result<bool, E>,
    ) -> Result<Vec<OsString>, E> {
        entries.sort_unstable_by(|(a, _), (b, _)| self.name(a).cmp(self.name(b)));
        let mut pairs = entries.array_windows();
        if let Some([_, (name, _)]) = pairs.find(|[a, b]| self.name(&a.0) == self.name(&b.0)) {
            let path = directory.join(name);
            return Err(Error::Archive(format!("{} exists twice", path.display())).into());
        }
        let mut selected = Vec::with_capacity(entries.len());
        for (name, kind) in entries {
            if filter(&directory.join(&name), kind)? {
                selected.push(name);
            }
        }
        Ok(selected)
    }

    fn file(&mut self, object: &Object<'_>) -> Result<()> {
        let mut file = object.open_file()?;
        let metadata = file.metadata().at(object.path)?;
        self.texts(&[b"regular"])?;
        if metadata.mode() & 0o100 != 0 {
            self.texts(&[b"executable", b""])?;
        }
        self.texts(&[b"contents"])?;
        let size = metadata.len();
        self.bytes(&size.to_le_bytes())?;
        let copied = io::copy(&mut Read::by_ref(&mut file).take(size), &mut self.out);
        if copied.at(object.path)? != size {
            let path = object.path.display();
            return Err(Error::Archive(format!("{path} shrank while it was read")));
        }
        self.bytes(padding(size))
    }

    fn texts(&mut self, texts: &[&[u8]]) -> Result<()> {
        texts.iter().try_for_each(|text| write_text(&mut self.out, text)).map_err(Error::Stream)
    }

    fn bytes(&mut self, bytes: &[u8]) -> Result<()> {
        self.out.write_all(bytes).map_err(Error::Stream)
    }
}

struct Restorer<'r, R> {
    archive: Reader<'r, R>,
    case_hack: bool,
}

/// Reads the parts of an archive.
pub(crate) struct Reader<'r, R>(pub(crate) &'r mut R);

/// A directory whose entries are being read.
#[derive(Default)]
struct Directory {
    /// The name of the last entry.
    last: Vec<u8>,
    /// The lowercase names so far with the number of entries after the first, for the case hack.
    names: HashMap<Vec<u8>, u64>,
}

impl<R: BufRead> Restorer<'_, R> {
    fn restore(mut self, path: &Path) -> Result<()> {
        self.archive.expect(MAGIC)?;
        let mut path = path.to_owned();
        let mut directories: Vec<Directory> = Vec::new();
        loop {
            if self.object(&path)? {
                directories.push(Directory::default());
            } else if !directories.is_empty() {
                self.archive.expect(b")")?;
                path.pop();
            }
            // Leaves the directories that end here, up to the next entry.
            loop {
                let Some(directory) = directories.last_mut() else { return Ok(()) };
                match self.archive.text(5)?.as_slice() {
                    b"entry" => {
                        path.push(OsStr::from_bytes(&self.name(directory)?));
                        break;
                    }
                    b")" => {}
                    _ => return Err(malformed("neither an entry nor the end of a directory")),
                }
                directories.pop();
                if !directories.is_empty() {
                    self.archive.expect(b")")?;
                    path.pop();
                }
            }
        }
    }

    /// Creates the object at `path`. Returns whether it is a directory, whose entries follow.
    fn object(&mut self, path: &Path) -> Result<bool> {
        self.archive.expect(b"(")?;
        self.archive.expect(b"type")?;
        match self.archive.text(9)?.as_slice() {
            b"directory" => {
                fs::create_dir(path).at(path)?;
                return Ok(true);
            }
            b"regular" => {
                let mut token = self.archive.text(10)?;
                let is_executable = token == b"executable";
                if is_executable {
                    self.archive.expect(b"")?;
                    token = self.archive.text(8)?;
                }
                if token != b"contents" {
                    return Err(malformed("a file without contents"));
                }
                let mode = if is_executable { 0o777 } else { 0o666 };
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(mode)
                    .open(path)
                    .at(path)?;
                let size = self.archive.length()?;
                let copied =
                    io::copy(&mut Read::by_ref(self.archive.0).take(size), &mut file).at(path)?;
                if copied != size {
                    return Err(Error::Stream(io::ErrorKind::UnexpectedEof.into()));
                }
                self.archive.padding(size)?;
            }
            b"symlink" => {
                self.archive.expect(b"target")?;
                let target = self.archive.text(TARGET_MAX)?;
                symlink(OsStr::from_bytes(&target), path).at(path)?;
            }
            _ => return Err(malformed("an object of unknown type")),
        }
        self.archive.expect(b")")?;
        Ok(false)
    }

    /// Reads the start of an entry after `entry`, up to its object. Returns its name on disk.
    fn name(&mut self, directory: &mut Directory) -> Result<Vec<u8>> {
        self.archive.expect(b"(")?;
        self.archive.expect(b"name")?;
        let mut name = self.archive.text(NAME_MAX)?;
        self.archive.expect(b"node")?;
        if matches!(name.as_slice(), b"" | b"." | b"..")
            || name.contains(&b'/')
            || name.contains(&0)
            || (self.case_hack && name.contains_str(CASE_SUFFIX))
        {
            return Err(malformed("an invalid name"));
        }
        if name <= directory.last {
            return Err(malformed("names that are not sorted"));
        }
        directory.last.clone_from(&name);
        if self.case_hack {
            let count = directory.names.entry(name.to_ascii_lowercase()).or_default();
            if *count > 0 {
                name.extend(CASE_SUFFIX);
                name.extend(count.to_string().bytes());
            }
            *count += 1;
        }
        Ok(name)
    }
}

impl<R: BufRead> Reader<'_, R> {
    fn expect(&mut self, token: &[u8]) -> Result<()> {
        if self.text(token.len() as u64)? == token {
            Ok(())
        } else {
            Err(malformed(&format!("another token instead of `{}`", token.as_bstr())))
        }
    }

    /// Reads a text of at most `max` bytes.
    pub(crate) fn text(&mut self, max: u64) -> Result<Vec<u8>> {
        let length = self.length()?;
        if length > max {
            return Err(malformed("a token that is too long"));
        }
        let mut text = Vec::new();
        Read::by_ref(self.0).take(length).read_to_end(&mut text).map_err(Error::Stream)?;
        if text.len() as u64 != length {
            return Err(Error::Stream(io::ErrorKind::UnexpectedEof.into()));
        }
        self.padding(length)?;
        Ok(text)
    }

    pub(crate) fn length(&mut self) -> Result<u64> {
        let mut length = [0; 8];
        self.0.read_exact(&mut length).map_err(Error::Stream)?;
        Ok(u64::from_le_bytes(length))
    }

    fn padding(&mut self, length: u64) -> Result<()> {
        let expected = padding(length);
        let mut padding = [0; 8];
        let padding = &mut padding[..expected.len()];
        self.0.read_exact(padding).map_err(Error::Stream)?;
        if padding == expected { Ok(()) } else { Err(malformed("padding that is not zero")) }
    }
}

pub(crate) fn malformed(what: &str) -> Error {
    Error::Archive(format!("it has {what}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn archive(path: &Path, case_hack: bool) -> Vec<u8> {
        let mut archive = Vec::new();
        let out = BufWriter::new(&mut archive);
        Dumper { out, case_hack }.dump(path, |_, _| Ok::<_, Error>(true)).unwrap();
        archive
    }

    /// Writes the texts of an archive after the magic one.
    fn texts(texts: &[&str]) -> Vec<u8> {
        let mut dumper = Dumper { out: BufWriter::new(Vec::new()), case_hack: false };
        dumper.texts(&[MAGIC]).unwrap();
        for text in texts {
            dumper.texts(&[text.as_bytes()]).unwrap();
        }
        dumper.out.into_inner().unwrap()
    }

    fn example(directory: &Path) -> PathBuf {
        let root = directory.join("a");
        fs::create_dir_all(root.join("directory/empty")).unwrap();
        fs::write(root.join("file"), "contents").unwrap();
        fs::write(root.join("program"), vec![b'x'; 100_000]).unwrap();
        fs::set_permissions(root.join("program"), PermissionsExt::from_mode(0o700)).unwrap();
        symlink("../nowhere", root.join("directory/link")).unwrap();
        root
    }

    #[test]
    fn restore_reverses_dump() {
        let directory = tempfile::tempdir().unwrap();
        let root = example(directory.path());
        let archive = archive(&root, false);
        let copy = directory.path().join("b");
        restore(archive.as_slice(), &copy).unwrap();
        assert_eq!(hash(&copy).unwrap(), hash(&root).unwrap());
        assert!(restore(archive.as_slice(), &copy).is_err(), "the object exists");
        assert!(restore(&archive[..archive.len() - 1], &directory.path().join("c")).is_err());
    }

    #[test]
    fn filter_leaves_files_out() {
        let directory = tempfile::tempdir().unwrap();
        let root = example(directory.path());
        let mut filtered = Vec::new();
        let filter =
            |path: &Path, kind| Ok::<_, Error>(kind == Kind::File && !path.ends_with("file"));
        dump_filtered(&root, filter, &mut filtered).unwrap();
        for name in ["file", "directory/link"] {
            fs::remove_file(root.join(name)).unwrap();
        }
        fs::remove_dir_all(root.join("directory")).unwrap();
        assert_eq!(filtered, archive(&root, false));
    }

    #[test]
    fn names_that_differ_in_case() {
        let entry = |name| ["entry", "(", "name", name, "node", "(", "type", "directory", ")", ")"];
        let names = [entry("A"), entry("B"), entry("a")].concat();
        let input = texts(&[&["(", "type", "directory"], names.as_slice(), &[")"]].concat());
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a");
        let mut reader = BufReader::new(input.as_slice());
        Restorer { archive: Reader(&mut reader), case_hack: true }.restore(&path).unwrap();
        assert!(path.join("a~nix~case~hack~1").is_dir());
        assert_eq!(archive(&path, true), input);
    }

    #[test]
    fn hostile_archives() {
        let link = ["(", "type", "symlink", "target", "/", ")", ")"];
        let entry = |name| [&["entry", "(", "name", name, "node"], link.as_slice()].concat();
        let directory = |entries: &[Vec<&str>]| {
            texts(&[&["(", "type", "directory"], entries.concat().as_slice(), &[")"]].concat())
        };
        let long = "x".repeat(256);
        for entries in [
            &[entry("..")][..],
            &[entry(".")],
            &[entry("")],
            &[entry("a/b")],
            &[entry("a\0")],
            &[entry(&long)],
            &[entry("a"), entry("a")],
            &[entry("b"), entry("a")],
        ] {
            let target = tempfile::tempdir().unwrap();
            let result = restore(directory(entries).as_slice(), &target.path().join("a"));
            assert!(matches!(result, Err(Error::Archive(_))), "{result:?}");
        }
        let open = texts(&["(", "type", "directory", "("]);
        let target = tempfile::tempdir().unwrap();
        assert!(matches!(
            restore(open.as_slice(), &target.path().join("a")),
            Err(Error::Archive(_))
        ));
        // The length of the contents is far more than there is.
        let mut huge = texts(&["(", "type", "regular", "contents"]);
        huge.extend(u64::MAX.to_le_bytes());
        let target = tempfile::tempdir().unwrap();
        assert!(restore(huge.as_slice(), &target.path().join("a")).is_err());
    }

    proptest! {
        /// Whatever is read, nothing exists beside the target, and what is accepted is canonical.
        #[test]
        fn restore_is_total(edits: Vec<(prop::sample::Index, u8)>, tokens: Vec<prop::sample::Index>) {
            let directory = tempfile::tempdir().unwrap();
            let mut input = archive(&example(directory.path()), false);
            let vocabulary = ["(", ")", "type", "directory", "symlink", "target", "entry", "name", "node", "..", "a"];
            if edits.is_empty() {
                input = texts(&tokens.iter().map(|token| *token.get(&vocabulary)).collect::<Vec<_>>());
            }
            // Most of the archive is the contents of one file, so edits fall on both sides of it.
            for (at, byte) in edits {
                let at = at.index(2000);
                let at = if at < 1000 { at } else { input.len() - (at - 999) };
                let Some(old) = input.get_mut(at) else { continue };
                *old = byte;
            }
            let target = tempfile::tempdir().unwrap();
            let path = target.path().join("a");
            if restore(input.as_slice(), &path).is_ok() {
                prop_assert_eq!(archive(&path, false), input);
            }
            prop_assert!(fs::read_dir(target.path()).unwrap().count() <= 1);
        }
    }
}
