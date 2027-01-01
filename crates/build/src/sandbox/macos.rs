//! The sandbox of macOS: a profile, which a process applies to itself.
//!
//! The builder uses the file system of the machine, and the profile says which parts. It creates its
//! outputs in the store, so the store has to be at its usual place, and an output that is valid
//! cannot be built again.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString, c_char, c_int};
use std::fmt::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, chown};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use std::{fs, io, ptr};

use nix::sys::signal::{Signal, kill};
use nix::unistd::{Pid, getegid, geteuid};
use rustix::process::ioctl_tiocsctty;
use rustix::stdio::stdout;
use serde::{Deserialize, Serialize};
use store::{LocalStore, STORE_DIR, Store as _, StorePath};

use crate::error::IoContext as _;
use crate::sandbox::Access;
use crate::users::Ids;
use crate::{Error, Result};

/// What every program needs, as Nix has it, with the libraries and the shell of the system that Nix takes from the attribute
/// `__impureHostDeps`. Later rules take precedence over earlier ones.
const PROFILE: &str = r#"(version 1)
(deny default)
(allow process-fork sysctl-read ipc-posix* ipc-sysv* system-socket)
; The names of users. Other services would act outside of the sandbox, such as on the network.
(allow mach-lookup (global-name "com.apple.system.opendirectoryd.libinfo"))
(allow signal (target same-sandbox))
; The directory for temporary files that all users share, with its sockets.
(allow file* process-exec network-outbound network-inbound
    (literal "/tmp") (subpath "/private/tmp"))
(allow file-read* process-exec (subpath "/System/Library") (subpath "/usr/lib"))
(allow file-read* (subpath "/usr/share/zoneinfo") (subpath "/usr/share/locale")
    (subpath "/private/var/db/timezone"))
(allow file* (literal "/dev/null") (literal "/dev/zero") (literal "/dev/random")
    (literal "/dev/urandom") (literal "/dev/tty") (literal "/dev/ptmx")
    (literal "/dev/stdin") (literal "/dev/stdout") (literal "/dev/stderr") (subpath "/dev/fd")
    (literal "/dev/dtracehelper") (regex #"^/dev/pty[a-z]+") (regex #"^/dev/ttys[0-9]+"))
; `/bin/sh` executes the shell that the link in this directory names.
(allow file-read* process-exec (literal "/bin/sh") (literal "/bin/bash")
    (subpath "/private/var/select"))
; Programs that run on another processor.
(allow file-read* (subpath "/Library/Apple/usr/libexec/oah")
    (subpath "/Library/Apple/System/Library/LaunchDaemons/com.apple.oahd.plist"))
(allow file-read-metadata (literal "/dev") (literal "/etc") (literal "/var")
    (literal "/private/var/tmp") (literal "/System") (literal "/usr") (literal "/usr/share")
    (literal "/private/var/db"))
"#;

/// The rules for a builder with a fixed output, as Nix has them. They allow no sockets of this machine but that for names.
const NETWORK: &str = r#"(allow network* (local ip) (remote ip))
(allow network-outbound (remote unix-socket (path-literal "/private/var/run/mDNSResponder")))
(allow mach-lookup (global-name "com.apple.SystemConfiguration.DNSConfiguration")
    (global-name "com.apple.trustd") (global-name "com.apple.trustd.agent"))
(allow file-read-metadata (literal "/etc/resolv.conf") (literal "/etc/hosts")
    (literal "/private/var/run"))
(allow file-read* (literal "/private/var/run/resolv.conf") (literal "/private/etc/resolv.conf")
    (literal "/private/etc/hosts") (literal "/private/etc/services")
    (literal "/private/etc/protocols") (subpath "/private/etc/ssl"))
"#;

/// The rules for a builder that may use `localhost`, which belongs to the machine, as Nix has them.
///
/// The filters of a rule are alternatives. That for a local address also applies to a connection to another machine, so
/// it is only for incoming ones.
const LOCAL_NETWORK: &str = r#"(allow network* (remote ip "localhost:*"))
(allow network-inbound (local ip "*:*"))
(allow network-outbound (remote unix-socket (path-literal "/private/var/run/mDNSResponder")))
(allow file-read-metadata (literal "/etc/resolv.conf") (literal "/private/etc/resolv.conf")
    (literal "/etc/hosts") (literal "/private/var/run"))
(allow file-read* (literal "/private/var/run/resolv.conf") (literal "/private/etc/hosts"))
"#;

/// The directory of a build, which is removed with this value.
#[derive(Debug)]
pub(crate) struct Sandbox {
    derivation: StorePath,
    directory: PathBuf,
    /// Where the builder creates its outputs, apart from those that were taken.
    outputs: BTreeMap<StorePath, PathBuf>,
    user: Option<Ids>,
    confinement: Confinement,
}

/// What the process in the sandbox has to know to confine itself.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Confinement {
    profile: String,
    build_directory: PathBuf,
    /// The user, if it runs nothing but this builder.
    own_user: Option<u32>,
}

impl Sandbox {
    /// Creates a sandbox for the derivation at `path`, whose builder runs as `user` or as the user
    /// of this process.
    ///
    /// The caller has the outputs of the derivation locked.
    pub(crate) fn new(
        store: &LocalStore,
        path: &StorePath,
        user: Option<Ids>,
        access: &Access<'_>,
    ) -> Result<Self> {
        let unsupported = |requirement: &str| Error::Unsupported {
            derivation: path.clone(),
            requirement: requirement.to_owned(),
        };
        // The path is short, since that of a socket has at most 104 bytes.
        let directory = store.state_dir().join("builds").join(path.hash_part());
        store::remove(&directory)?;
        let build_directory = directory.join("build");
        let mut outputs = BTreeMap::new();
        for output in store.derivation(path)?.output_paths()?.into_values() {
            let place = store.real_path(&output);
            if place != Path::new(&output.to_string()) {
                return Err(unsupported("a store at another place than `/nix/store`"));
            }
            if store.is_valid(&output)? {
                return Err(unsupported("a second build of a valid output"));
            }
            store::remove(&place)?;
            outputs.insert(output, place);
        }

        let mut profile = PROFILE.to_owned();
        profile.push_str(&rules_for_inputs(access.inputs, user.is_some()));
        let mut allow = |operations: &str, path: &Path| {
            let _ = writeln!(profile, "(allow {operations} (subpath {}))", quote(path));
        };
        for path in access.paths.values() {
            allow("file* process-exec", path);
        }
        for path in outputs.values() {
            allow("file* process-exec", path);
        }
        // The network is that of the sockets in this directory.
        allow("file* process-exec network-outbound network-inbound", &build_directory);
        if access.has_network {
            profile.push_str(NETWORK);
        } else if access.has_local_network {
            profile.push_str(LOCAL_NETWORK);
        }
        // Programs look at all directories above one that they use.
        let mut directories = BTreeSet::from([Path::new(STORE_DIR)]);
        for path in access.paths.values().chain([&build_directory]) {
            directories.extend(path.ancestors().skip(1));
        }
        directories.extend(Path::new(STORE_DIR).ancestors());
        for path in directories {
            let _ = writeln!(profile, "(allow file-read* (literal {}))", quote(path));
        }
        profile.push_str("(deny file-write-setugid)\n");

        let own_user = user.map(|ids| ids.user);
        let confinement = Confinement { profile, build_directory, own_user };
        let sandbox = Self { derivation: path.clone(), directory, outputs, user, confinement };
        // All builders pass through this one.
        let builds = store.state_dir().join("builds");
        fs::create_dir_all(&builds).at(&builds)?;
        // The builder cannot change the directory itself, in which are the copies of its outputs.
        let mode = if user.is_some() { 0o710 } else { 0o700 };
        let (directory, build_directory) = (&sandbox.directory, sandbox.build_directory());
        fs::DirBuilder::new().mode(mode).create(directory).at(directory)?;
        chown(directory, None, user.map(|ids| ids.group)).at(directory)?;
        fs::DirBuilder::new().mode(0o700).create(build_directory).at(build_directory)?;
        chown(build_directory, user.map(|ids| ids.user), user.map(|ids| ids.group))
            .at(build_directory)?;
        Ok(sandbox)
    }

    /// The build directory, as the builder sees it.
    pub(crate) fn build_directory(&self) -> &Path {
        &self.confinement.build_directory
    }

    /// Adds a file to the build directory.
    pub(crate) fn add_file(&self, name: &str, contents: &[u8]) -> Result<()> {
        let path = self.build_directory().join(name);
        fs::write(&path, contents).at(&path)?;
        chown(&path, self.user.map(|ids| ids.user), self.user.map(|ids| ids.group)).at(&path)
    }

    /// The place at which the builder creates the output `path`.
    pub(crate) fn output(&self, path: &StorePath) -> PathBuf {
        self.outputs[path].clone()
    }

    /// Moves the output `path` out of the store, and returns the place of its files, which nobody has open. After that,
    /// what is at `path` is not of this build. The builder has ended.
    pub(crate) fn take_output(&mut self, path: &StorePath) -> Result<PathBuf> {
        let output = &self.outputs[path];
        let place = self.directory.join(path.base_name());
        clone(output, &place).at(output)?;
        // Nobody can add a file to the copy.
        self.check_owner(path, &place)?;
        store::remove(output)?;
        self.outputs.remove(path);
        Ok(place)
    }

    pub(super) fn user(&self) -> Option<Ids> {
        self.user
    }

    pub(super) fn confinement(&self) -> Confinement {
        self.confinement.clone()
    }

    pub(super) fn derivation(&self) -> &StorePath {
        &self.derivation
    }

    pub(super) fn error(&self, reason: String) -> Error {
        Error::Start { derivation: self.derivation.clone(), reason }
    }
}

/// A string of a profile.
fn quote(path: &Path) -> String {
    format!("\"{}\"", path.to_string_lossy().replace('\\', r"\\").replace('"', r#"\""#))
}

/// The rules for the store paths that a builder reads. If it `has_own_user`, the files belong to another one, and only
/// their modes keep it from writing to them: with a rule against it, the system calls that ask whether a file is writable
/// would return another error than elsewhere.
///
/// The system compiles all paths for an operation to a table of at most 64 KiB, unless each group of them has a prefix
/// of its own. So they are grouped by the first character of their hashes, as in Nix, which is enough for 10,000 paths.
fn rules_for_inputs(inputs: &BTreeSet<StorePath>, has_own_user: bool) -> String {
    let mut groups = BTreeMap::<_, String>::new();
    for input in inputs {
        let group = groups.entry(&input.hash_part()[..1]).or_default();
        let _ = writeln!(group, "(subpath {})", quote(Path::new(&input.to_string())));
    }
    let operations = if has_own_user {
        "file-read* file-write* process-exec"
    } else {
        "file-read* process-exec"
    };
    let mut rules = String::new();
    for (start, paths) in groups {
        let prefix = quote(&Path::new(STORE_DIR).join(start));
        let _ = writeln!(
            rules,
            "(allow {operations}\n(require-all (prefix {prefix}) (require-any\n{paths})))"
        );
    }
    rules
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        // The next build of the derivation removes what remains.
        for path in self.outputs.values().chain([&self.directory]) {
            let _ = store::remove(path);
        }
    }
}

/// Prepares the process that starts the one in the sandbox.
#[expect(clippy::unnecessary_wraps, reason = "it can fail on other systems")]
pub(super) const fn isolate(_: &Confinement) -> Result<()> {
    Ok(())
}

/// Prepares the process that executes the builder, which leads a session.
pub(super) fn confine(confinement: &Confinement) -> Result<()> {
    // The terminal is closed for all processes when this one ends.
    ioctl_tiocsctty(stdout()).at("terminal")?;
    let directory = &confinement.build_directory;
    std::env::set_current_dir(directory).map_err(|error| refused(directory, &error))?;
    apply(&confinement.profile).at("profile")
}

/// The error for a directory that this process cannot enter, with what decides on it.
fn refused(directory: &Path, error: &io::Error) -> Error {
    let mut text = format!(
        "cannot enter {} as the user {} with the group {}: {error}",
        directory.display(),
        geteuid(),
        getegid()
    );
    for path in directory.ancestors() {
        if let Ok(it) = path.symlink_metadata() {
            let (mode, user, group) = (it.mode() & 0o7777, it.uid(), it.gid());
            let _ = write!(text, "\n{mode:04o} {user}:{group} {}", path.display());
        }
    }
    Error::Sandbox(text)
}

/// Copies the object at `path` to `copy` with its owners, modes and flags, but without access control lists and hard links.
/// Both share their blocks on the disk until one changes, so this takes little time.
#[expect(unsafe_code, reason = "the crates that have the system call take regular files only")]
fn clone(path: &Path, copy: &Path) -> io::Result<()> {
    // `CLONE_NOFOLLOW` of `sys/clonefile.h`.
    const FLAGS: u32 = 1;
    let (path, copy) =
        (CString::new(path.as_os_str().as_bytes())?, CString::new(copy.as_os_str().as_bytes())?);
    // SAFETY: both are strings that end with a zero, and live until the call returns.
    let status = unsafe { libc::clonefile(path.as_ptr(), copy.as_ptr(), FLAGS) };
    if status == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Applies `profile` to this process and those that it starts, for good.
#[expect(unsafe_code, reason = "no crate has this function of the system library")]
fn apply(profile: &str) -> io::Result<()> {
    unsafe extern "C" {
        /// Returns 0, or makes `error` a string that says what is wrong. `parameters` are the names and the values of the
        /// variables of the profile, and end with a null pointer.
        fn sandbox_init_with_parameters(
            profile: *const c_char,
            flags: u64,
            parameters: *const *const c_char,
            error: *mut *mut c_char,
        ) -> c_int;
    }
    let profile = CString::new(profile)?;
    let parameters = [ptr::null()];
    let mut error = ptr::null_mut();
    // SAFETY: the profile is a string that ends with a zero, the list of parameters is empty, and all live until the call
    // returns.
    let status = unsafe {
        sandbox_init_with_parameters(profile.as_ptr(), 0, parameters.as_ptr(), &raw mut error)
    };
    if status == 0 {
        return Ok(());
    }
    if error.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: it is a string that ends with a zero, which nobody changes or frees.
    let error = unsafe { CStr::from_ptr(error) };
    Err(io::Error::other(error.to_string_lossy()))
}

/// Ends the builder and the processes that it has started.
pub(super) fn end(confinement: &Confinement, builder: &mut Child) -> io::Result<ExitStatus> {
    if let Some(user) = confinement.own_user {
        builder.kill()?;
        // Until this has waited for it, it is a process of the user that nothing can end.
        let status = builder.wait()?;
        super::end_other_processes(user)?;
        return Ok(status);
    }
    // The processes of its session that are in its group.
    match kill(Pid::from_raw(-builder.id().cast_signed()), Signal::SIGKILL) {
        // There are none.
        Ok(()) | Err(nix::Error::ESRCH | nix::Error::EPERM) => builder.wait(),
        Err(error) => Err(error.into()),
    }
}

/// Kills all processes of `user` apart from this one, until there are none.
pub(super) fn kill_others(user: u32) -> io::Result<()> {
    const LIMIT: Duration = Duration::from_secs(10);
    let start = Instant::now();
    loop {
        let mut others = processes(user)?;
        others.retain(|process| *process != Pid::this());
        if others.is_empty() {
            return Ok(());
        }
        if start.elapsed() > LIMIT {
            return Err(io::ErrorKind::TimedOut.into());
        }
        for process in others {
            match kill(process, Signal::SIGKILL) {
                // It has ended, and its number may be that of another user's process.
                Ok(()) | Err(nix::Error::ESRCH | nix::Error::EPERM) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}

/// The processes that `user` has started, with those that have ended and that nobody has waited for.
#[expect(unsafe_code, reason = "the crates with this function need a C compiler to build")]
fn processes(user: u32) -> io::Result<Vec<Pid>> {
    // `PROC_RUID_ONLY` of `sys/proc_info.h`. A program with another effective user keeps the real one.
    const OF_REAL_USER: u32 = 5;
    // SAFETY: without a buffer, the function returns the size that it needs.
    let size = unsafe { libc::proc_listpids(OF_REAL_USER, user, ptr::null_mut(), 0) };
    let mut processes = vec![0_i32; usize::try_from(size).unwrap_or_default() / size_of::<i32>()];
    // SAFETY: the buffer has this size, and every number is a valid `i32`.
    let size =
        unsafe { libc::proc_listpids(OF_REAL_USER, user, processes.as_mut_ptr().cast(), size) };
    // This process is one of them.
    if size <= 0 {
        return Err(io::Error::last_os_error());
    }
    processes.truncate(usize::try_from(size).unwrap_or_default() / size_of::<i32>());
    Ok(processes.into_iter().map(Pid::from_raw).collect())
}

/// Removes the shared memory, the semaphores and the message queues of System V that the user of this process has made,
/// which stay when its processes end.
pub(super) fn remove_shared_memory() -> io::Result<()> {
    let list = Command::new("/usr/bin/ipcs").output()?.stdout;
    let mut command = Command::new("/usr/bin/ipcrm");
    for line in String::from_utf8_lossy(&list).lines() {
        // Such as `m  65536 0x00000000 --rw------- _nixbld1   nixbld`.
        let mut words = line.split_ascii_whitespace();
        if let (Some(kind @ ("m" | "q" | "s")), Some(id)) = (words.next(), words.next()) {
            command.args([format!("-{kind}"), id.to_owned()]);
        }
    }
    if command.get_args().len() > 0 {
        // It also fails because of those of other users, which it cannot remove.
        command.stdout(Stdio::null()).stderr(Stdio::null()).status()?;
    }
    Ok(())
}
