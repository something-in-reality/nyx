//! What the garbage collector keeps: links, running processes and the paths that a process uses.

use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use std::{process, thread};

use bstr::ByteSlice as _;

use crate::error::IoContext as _;
use crate::lock::{self, LockFile};
use crate::{Algorithm, Encoding, Error, Hash, Result, STORE_DIR, StorePath};

/// The paths that this process keeps while it uses them.
///
/// They are in a file that the garbage collector reads. While the collector runs, it learns of new
/// ones from its socket.
#[derive(Debug)]
pub(crate) struct TempRoots {
    known: HashSet<StorePath>,
    file: LockFile,
    gc_lock: File,
    socket: PathBuf,
}

impl TempRoots {
    pub(crate) fn new(state: &Path) -> Result<Self> {
        /// Tells the files of several stores in one process apart.
        static COUNT: AtomicU64 = AtomicU64::new(0);

        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let path = state.join("temproots").join(format!("{}-{count}", process::id()));
        // A file with this name is of a process that has ended.
        match fs::remove_file(&path) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error).at(&path),
            _ => {}
        }
        Ok(Self {
            known: HashSet::new(),
            file: LockFile::acquire(path)?,
            gc_lock: lock::open(&state.join("gc.lock"))?,
            socket: socket(state),
        })
    }

    /// The file in which the paths are.
    pub(crate) fn path(&self) -> &Path {
        &self.file.path
    }

    /// Keeps `path` until `self` is dropped, whether it is valid or not.
    pub(crate) fn add(&mut self, path: &StorePath) -> Result<()> {
        if self.known.contains(path) {
            return Ok(());
        }
        // A collection that starts from here on reads the file.
        self.file.file.write_all(format!("{path}\0").as_bytes()).at(&self.file.path)?;
        while self.gc_lock.try_lock_shared().is_err() {
            if request(&self.socket, path).is_ok() {
                self.known.insert(path.clone());
                return Ok(());
            }
            // The collector has not opened its socket yet, or has ended.
            thread::sleep(Duration::from_millis(10));
        }
        self.known.insert(path.clone());
        self.gc_lock.unlock().at(&self.file.path)
    }
}

fn socket(state: &Path) -> PathBuf {
    state.join("gc-socket/socket")
}

/// Asks the running garbage collector to keep `path`.
fn request(socket: &Path, path: &StorePath) -> io::Result<()> {
    let mut stream = UnixStream::connect(socket)?;
    stream.write_all(format!("{path}\n").as_bytes())?;
    stream.read_exact(&mut [0])
}

/// The socket on which the garbage collector learns of paths that processes start to use.
#[derive(Debug)]
pub(crate) struct Requests {
    path: PathBuf,
    listener: UnixListener,
    clients: Vec<(UnixStream, Vec<u8>)>,
}

impl Requests {
    /// The caller holds the lock of the garbage collector.
    pub(crate) fn listen(state: &Path) -> Result<Self> {
        let path = socket(state);
        match fs::remove_file(&path) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error).at(&path),
            _ => {}
        }
        let listener = UnixListener::bind(&path).at(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).at(&path)?;
        listener.set_nonblocking(true).at(&path)?;
        Ok(Self { path, listener, clients: Vec::new() })
    }

    /// Calls `keep` for each requested path and then confirms it, without waiting for requests.
    pub(crate) fn serve(&mut self, mut keep: impl FnMut(StorePath) -> Result<()>) -> Result<()> {
        while let Ok((stream, _)) = self.listener.accept() {
            if stream.set_nonblocking(true).is_ok() {
                self.clients.push((stream, Vec::new()));
            }
        }
        let mut failure = Ok(());
        // A client that ends, or sends more than a path without a line break, is dropped.
        self.clients.retain_mut(|(stream, received)| {
            let mut buffer = [0; 4096];
            loop {
                match stream.read(&mut buffer) {
                    Ok(0) => return false,
                    Ok(length) => received.extend(&buffer[..length]),
                    Err(error) => return error.kind() == ErrorKind::WouldBlock,
                }
                while let Some(end) = received.find_byte(b'\n') {
                    let line: Vec<u8> = received.drain(..=end).collect();
                    if let Ok(path) = line.trim_ascii().to_str_lossy().parse()
                        && let Err(error) = keep(path)
                    {
                        failure = Err(error);
                        return false;
                    }
                    if stream.write_all(b"1").is_err() {
                        return false;
                    }
                }
                if received.len() > buffer.len() {
                    return false;
                }
            }
        });
        failure
    }
}

impl Drop for Requests {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// The store paths that something outside the store uses, each with what uses it.
///
/// They include paths that are not valid.
pub(crate) fn find(state: &Path) -> Result<BTreeSet<(StorePath, PathBuf)>> {
    let mut roots = BTreeSet::new();
    // A process makes a link before it ends, so one that has ended by now has made it.
    find_temporary(&state.join("temproots"), &mut roots)?;
    for directory in ["gcroots", "profiles"] {
        find_links(&state.join(directory), &mut roots)?;
    }
    find_in_processes(&mut roots)?;
    Ok(roots)
}

/// Finds the links in `directory` to store paths, directly or through one other link.
fn find_links(directory: &Path, roots: &mut BTreeSet<(StorePath, PathBuf)>) -> Result<()> {
    let mut directories = vec![directory.to_owned()];
    while let Some(directory) = directories.pop() {
        let entries = match fs::read_dir(&directory) {
            Err(error) if is_missing(&error) => continue,
            entries => entries.at(&directory)?,
        };
        for entry in entries {
            let entry = entry.at(&directory)?;
            let path = entry.path();
            let kind = entry.file_type().at(&path)?;
            if kind.is_dir() {
                directories.push(path);
            } else if kind.is_symlink() {
                let Some(target) = read_link(&path)? else { continue };
                if let Some(root) = in_store(&target) {
                    roots.insert((root, path));
                } else if let Some(indirect) = read_link(&target)?
                    && let Some(root) = in_store(&indirect)
                {
                    roots.insert((root, target));
                }
            } else if let Some(root) = in_store(&Path::new(STORE_DIR).join(entry.file_name())) {
                roots.insert((root, path));
            }
        }
    }
    Ok(())
}

/// The absolute target of the link at `path`, or `None` if there is no link.
fn read_link(path: &Path) -> Result<Option<PathBuf>> {
    match fs::read_link(path) {
        Ok(target) => Ok(Some(path.parent().unwrap_or(path).join(target))),
        Err(error) if is_missing(&error) || error.kind() == ErrorKind::InvalidInput => Ok(None),
        Err(error) => Err(error).at(path),
    }
}

/// Whether an error says that a file does not exist.
fn is_missing(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

fn in_store(path: &Path) -> Option<StorePath> {
    StorePath::split(path.to_str()?).ok().map(|(path, _)| path)
}

/// Finds the paths that running processes have registered.
fn find_temporary(directory: &Path, roots: &mut BTreeSet<(StorePath, PathBuf)>) -> Result<()> {
    for entry in fs::read_dir(directory).at(directory)? {
        let path = entry.at(directory)?.path();
        let mut file = lock::open(&path)?;
        if file.try_lock().is_ok() {
            // The process has ended.
            drop(LockFile { path, file });
            continue;
        }
        let mut contents = Vec::new();
        file.read_to_end(&mut contents).at(&path)?;
        for text in contents.split(|byte| *byte == 0) {
            if let Ok(root) = text.to_str_lossy().parse() {
                roots.insert((root, path.clone()));
            }
        }
    }
    Ok(())
}

/// Finds the paths that running processes execute, have open or have in their environment.
#[cfg(target_os = "linux")]
fn find_in_processes(roots: &mut BTreeSet<(StorePath, PathBuf)>) -> Result<()> {
    let proc = Path::new("/proc");
    for name in ["modprobe", "fbsplash", "poweroff_cmd"] {
        let path = proc.join("sys/kernel").join(name);
        find_in_text(&fs::read(&path).unwrap_or_default(), &path, roots);
    }
    for entry in fs::read_dir(proc).at(proc)? {
        let process = entry.at(proc)?.path();
        if !process.file_name().is_some_and(|name| name.as_bytes()[0].is_ascii_digit()) {
            continue;
        }
        // A process that ends meanwhile uses nothing.
        for name in ["maps", "environ"] {
            let path = process.join(name);
            find_in_text(&fs::read(&path).unwrap_or_default(), &path, roots);
        }
        let open_files = fs::read_dir(process.join("fd")).into_iter().flatten().flatten();
        let links = open_files.map(|entry| entry.path());
        for path in links.chain(["exe", "cwd", "root"].map(|name| process.join(name))) {
            if let Ok(target) = fs::read_link(&path) {
                find_in_text(target.as_os_str().as_bytes(), &path, roots);
            }
        }
    }
    Ok(())
}

/// Finds the paths that running processes execute or have open.
#[cfg(not(target_os = "linux"))]
fn find_in_processes(roots: &mut BTreeSet<(StorePath, PathBuf)>) -> Result<()> {
    let program = Path::new("/usr/sbin/lsof");
    let output =
        process::Command::new(program).args(["-n", "-w", "-F", "n"]).output().at(program)?;
    find_in_text(&output.stdout, program, roots);
    Ok(())
}

/// Finds the paths that occur in `text`, which `source` contains.
fn find_in_text(text: &[u8], source: &Path, roots: &mut BTreeSet<(StorePath, PathBuf)>) {
    for start in text.find_iter(STORE_DIR) {
        let path = &text[start..];
        let is_part = |byte: u8| byte.is_ascii_alphanumeric() || b"/+-._?=".contains(&byte);
        let end = path.iter().position(|byte| !is_part(*byte)).unwrap_or(path.len());
        if let Ok((root, _)) = StorePath::split(&path[..end].to_str_lossy()) {
            roots.insert((root, source.to_owned()));
        }
    }
}

/// Makes `link` a link to `path`, and lets the garbage collector find it.
pub(crate) fn add(state: &Path, link: &Path, path: &StorePath) -> Result<()> {
    let link = std::path::absolute(link).at(link)?;
    replace_link(Path::new(&path.to_string()), &link)?;
    if link.starts_with(state.join("gcroots")) { Ok(()) } else { add_indirect(state, &link) }
}

/// Lets the garbage collector find `link`.
pub(crate) fn add_indirect(state: &Path, link: &Path) -> Result<()> {
    let name = Hash::of(Algorithm::Sha1, link.as_os_str().as_bytes()).encode(Encoding::Nix32);
    replace_link(link, &state.join("gcroots/auto").join(name))
}

/// Makes `link` a link to `target`, in place of another link if there is one.
///
/// # Errors
///
/// If something other than a link is at `link`, or writing fails.
pub fn replace_link(target: &Path, link: &Path) -> Result<()> {
    if link.symlink_metadata().is_ok_and(|metadata| !metadata.is_symlink()) {
        return Err(Error::Io { path: link.to_owned(), source: ErrorKind::AlreadyExists.into() });
    }
    let mut new = link.as_os_str().to_owned();
    new.push(format!(".{}", process::id()));
    let new = PathBuf::from(new);
    symlink(target, &new).at(&new)?;
    fs::rename(&new, link).at(link)
}

/// Removes the links in `gcroots/auto` whose target does not exist.
pub(crate) fn remove_stale(state: &Path) -> Result<()> {
    let directory = state.join("gcroots/auto");
    for entry in fs::read_dir(&directory).at(&directory)? {
        let link = entry.at(&directory)?.path();
        if let Some(target) = read_link(&link)?
            && target.symlink_metadata().is_err_and(|error| is_missing(&error))
        {
            fs::remove_file(&link).at(&link)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A process makes a link to what it uses and ends, while the roots are searched.
    #[test]
    fn a_path_is_found_while_a_link_takes_the_place_of_a_process() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path();
        for name in ["gc-socket", "temproots", "profiles", "gcroots/auto"] {
            fs::create_dir_all(state.join(name)).unwrap();
        }
        let path: StorePath = "/nix/store/00000000000000000000000000000000-a".parse().unwrap();
        // They make the search for links take longer.
        for number in 0..2000 {
            symlink("/nonexistent", state.join(format!("gcroots/auto/{number}"))).unwrap();
        }
        let link = state.join("gcroots/link");
        for _ in 0..200 {
            let mut roots = TempRoots::new(state).unwrap();
            roots.add(&path).unwrap();
            thread::scope(|scope| {
                let process = scope.spawn(|| {
                    thread::sleep(Duration::from_micros(rand::random_range(0..3000)));
                    replace_link(Path::new(&path.to_string()), &link).unwrap();
                    drop(roots);
                });
                assert!(find(state).unwrap().iter().any(|(root, _)| *root == path));
                process.join().unwrap();
            });
            fs::remove_file(&link).unwrap();
        }
    }

    /// A collection may end as soon as it has confirmed a path, and the next one reads the files.
    #[test]
    fn a_path_is_in_the_file_before_a_collection_confirms_it() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path();
        for name in ["gc-socket", "temproots"] {
            fs::create_dir(state.join(name)).unwrap();
        }
        let path: StorePath = "/nix/store/00000000000000000000000000000000-a".parse().unwrap();
        let gc_lock = lock::open(&state.join("gc.lock")).unwrap();
        gc_lock.lock().unwrap();
        let mut requests = Requests::listen(state).unwrap();
        thread::scope(|scope| {
            let process = scope.spawn(|| {
                let mut roots = TempRoots::new(state).unwrap();
                roots.add(&path).unwrap();
                roots
            });
            let mut in_files = None;
            while in_files.is_none() {
                let keep = |requested| {
                    assert_eq!(requested, path);
                    let mut roots = BTreeSet::new();
                    find_temporary(&state.join("temproots"), &mut roots)?;
                    in_files = Some(roots.into_iter().any(|(root, _)| root == path));
                    Ok(())
                };
                requests.serve(keep).unwrap();
                thread::yield_now();
            }
            process.join().unwrap();
            assert_eq!(in_files, Some(true));
        });
    }
}
