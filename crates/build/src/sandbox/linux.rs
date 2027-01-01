//! The sandbox of Linux: namespaces and a file system that has only what the builder may use.
//!
//! The builder runs as an ordinary user in a user namespace, in which that user has the ids 1000 and
//! 100. If the process that builds is root, the supervisor runs as one of the users for builds from
//! the start; everything else is the same for root and for others.

use std::fs::{self, File, Permissions};
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _, chown, symlink};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::{env, io, thread};

use nix::sched::{CloneFlags, unshare};
use nix::sys::personality::{self, Persona};
use rustix::fs::{StatVfsMountFlags, statvfs};
use rustix::mount::{
    MountFlags, MountPropagationFlags, UnmountFlags, mount, mount_bind_recursive, mount_change,
    mount_remount, unmount,
};
use rustix::net::{
    AddressFamily, RecvFlags, SendFlags, SocketFlags, SocketType, recv, send, socket_with,
};
use rustix::process::{
    Pid, Signal, getegid, geteuid, kill_process, pivot_root, set_parent_process_death_signal,
};
use rustix::system::{setdomainname, sethostname};
use rustix::thread::{
    CapabilitySet, CapabilitySets, capabilities, configure_capability_in_ambient_set,
    set_capabilities,
};
use serde::{Deserialize, Serialize};
use store::{LocalStore, STORE_DIR, StorePath, nar};

use super::seccomp;
use crate::error::IoContext as _;
use crate::sandbox::Access;
use crate::users::Ids;
use crate::{Error, Result};

/// The build directory, as the builder sees it.
const BUILD_DIR: &str = "/build";

/// The personality of a system of 32 bits, as in `linux/personality.h`.
const PER_LINUX32: i32 = 8;

const DEVICES: [&str; 6] = ["full", "null", "random", "tty", "urandom", "zero"];

/// The files of the system through which programs use the network.
const NETWORK_FILES: [&str; 4] =
    ["/etc/hosts", "/etc/resolv.conf", "/etc/services", "/etc/ssl/certs/ca-certificates.crt"];

/// The directory of a build, which has all files that a builder creates.
///
/// It has the directories `root`, `store` and `build`. The first is the root of the sandbox, and the
/// others are mounted there. It is removed with this value.
#[derive(Debug)]
pub(crate) struct Sandbox {
    derivation: StorePath,
    directory: PathBuf,
    user: Option<Ids>,
    confinement: Confinement,
}

/// What the process in the sandbox has to know to confine itself.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Confinement {
    root: PathBuf,
    mounts: Vec<Mount>,
    has_network: bool,
    /// Whether the system appears as one of 32 bits.
    is_32_bit: bool,
}

/// A file or directory of the system that the builder sees.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Mount {
    source: PathBuf,
    /// The place in the sandbox, which exists.
    target: PathBuf,
    is_read_only: bool,
}

impl Sandbox {
    /// Creates a sandbox for the derivation at `path`, whose builder runs as `user` or as the
    /// user of this process.
    ///
    /// The caller has the outputs of the derivation locked.
    pub(crate) fn new(
        store: &LocalStore,
        path: &StorePath,
        user: Option<Ids>,
        access: &Access<'_>,
    ) -> Result<Self> {
        let Access { has_network, is_32_bit, .. } = *access;
        let mut directory = store.real_path(path).into_os_string();
        directory.push(".chroot");
        let directory = PathBuf::from(directory);
        store::remove(&directory)?;
        let root = directory.join("root");
        let mut sandbox = Self {
            derivation: path.clone(),
            directory,
            user,
            confinement: Confinement { root, mounts: Vec::new(), has_network, is_32_bit },
        };
        sandbox.create_directories()?;
        sandbox.create_files()?;
        for input in access.inputs {
            sandbox.show_input(store, input)?;
        }
        for (target, source) in access.paths {
            sandbox.show(source, target)?;
        }
        for device in DEVICES.map(|name| Path::new("/dev").join(name)) {
            sandbox.show(&device, &device)?;
        }
        if has_network {
            for file in NETWORK_FILES.map(Path::new) {
                if file.exists() {
                    sandbox.show(file, file)?;
                }
            }
        }
        Ok(sandbox)
    }

    fn create_directories(&mut self) -> Result<()> {
        let directory = self.directory.clone();
        // Nobody else can reach what the builder creates. It cannot change the directory itself, in which is the copy of
        // a fixed output.
        let mode = if self.user.is_some() { 0o710 } else { 0o700 };
        fs::DirBuilder::new().mode(mode).create(&directory).at(&directory)?;
        chown(&directory, None, self.user.map(|ids| ids.group)).at(&directory)?;
        for (name, mode) in [("store", 0o755), ("build", 0o700)] {
            let path = directory.join(name);
            fs::DirBuilder::new().mode(mode).create(&path).at(&path)?;
            chown(&path, self.user.map(|ids| ids.user), self.user.map(|ids| ids.group))
                .at(&path)?;
        }
        for name in ["build", "dev/pts", "dev/shm", "etc", &STORE_DIR[1..], "proc", "tmp"] {
            let path = self.confinement.root.join(name);
            fs::create_dir_all(&path).at(&path)?;
        }
        let temporary = self.confinement.root.join("tmp");
        fs::set_permissions(&temporary, Permissions::from_mode(0o1777)).at(&temporary)?;
        for (name, target) in [("store", STORE_DIR), ("build", BUILD_DIR)] {
            self.mount(directory.join(name), PathBuf::from(target), false);
        }
        Ok(())
    }

    fn create_files(&self) -> Result<()> {
        let root = &self.confinement.root;
        for (name, target) in [
            ("fd", "/proc/self/fd"),
            ("ptmx", "/dev/pts/ptmx"),
            ("stdin", "/proc/self/fd/0"),
            ("stdout", "/proc/self/fd/1"),
            ("stderr", "/proc/self/fd/2"),
        ] {
            let link = root.join("dev").join(name);
            symlink(target, &link).at(&link)?;
        }
        let users = "root:x:0:0:Nix build user:/build:/noshell\n\
                     nixbld:x:1000:100:Nix build user:/build:/noshell\n\
                     nobody:x:65534:65534:Nobody:/:/noshell\n";
        let mut files =
            vec![("passwd", users), ("group", "root:x:0:\nnixbld:!:100:\nnogroup:x:65534:\n")];
        files.push(if self.confinement.has_network {
            ("nsswitch.conf", "hosts: files dns\nservices: files\n")
        } else {
            ("hosts", "127.0.0.1 localhost\n::1 localhost\n")
        });
        for (name, contents) in files {
            let path = root.join("etc").join(name);
            fs::write(&path, contents).at(&path)?;
        }
        Ok(())
    }

    /// Lets the builder read a store path.
    fn show_input(&mut self, store: &LocalStore, input: &StorePath) -> Result<()> {
        let source = store.real_path(input);
        let place = self.output(input);
        let metadata = source.symlink_metadata().at(&source)?;
        if metadata.is_symlink() {
            // A link cannot be mounted.
            let target = fs::read_link(&source).at(&source)?;
            return symlink(target, &place).at(&place);
        }
        create_mount_point(&place, metadata.is_dir())?;
        self.mount(source, PathBuf::from(input.to_string()), true);
        Ok(())
    }

    /// Lets the builder use `source`, a file or directory of the system, at `target`.
    fn show(&mut self, source: &Path, target: &Path) -> Result<()> {
        let place = self.confinement.root.join(target.strip_prefix("/").unwrap_or(target));
        create_mount_point(&place, source.metadata().at(source)?.is_dir())?;
        self.mount(source.to_owned(), target.to_owned(), false);
        Ok(())
    }

    fn mount(&mut self, source: PathBuf, target: PathBuf, is_read_only: bool) {
        self.confinement.mounts.push(Mount { source, target, is_read_only });
    }

    /// The build directory, as the builder sees it.
    #[expect(clippy::unused_self, reason = "it depends on the build on other systems")]
    pub(crate) fn build_directory(&self) -> &Path {
        Path::new(BUILD_DIR)
    }

    /// Adds a file to the build directory.
    pub(crate) fn add_file(&self, name: &str, contents: &[u8]) -> Result<()> {
        let path = self.directory.join("build").join(name);
        fs::write(&path, contents).at(&path)?;
        chown(&path, self.user.map(|ids| ids.user), self.user.map(|ids| ids.group)).at(&path)
    }

    /// The place at which the builder creates the output `path`.
    pub(crate) fn output(&self, path: &StorePath) -> PathBuf {
        self.directory.join("store").join(path.base_name())
    }

    /// Returns the place of the files of the output `path`, which nobody has open. The builder has ended.
    pub(crate) fn take_output(&mut self, path: &StorePath) -> Result<PathBuf> {
        let files = self.output(path);
        self.check_owner(path, &files)?;
        if !self.confinement.has_network {
            return Ok(files);
        }
        // The builder has shared the network with other processes, and may have given them open files.
        let copy = self.directory.join("copy");
        copy_files(&files, &copy)?;
        Ok(copy)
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

impl Drop for Sandbox {
    fn drop(&mut self) {
        // The garbage collector or the next build of the derivation removes what remains.
        let _ = store::remove(&self.directory);
    }
}

/// Copies an object to `copy`.
fn copy_files(files: &Path, copy: &Path) -> Result<()> {
    let (reader, writer) = io::pipe().at("pipe")?;
    let (dumped, restored) = thread::scope(|scope| {
        let dump = scope.spawn(|| nar::dump(files, writer));
        let restored = nar::restore(reader, copy);
        (dump.join().expect("writing an archive does not panic"), restored)
    });
    match dumped {
        // The other side has failed.
        Err(store::Error::Io { source, .. } | store::Error::Stream(source))
            if source.kind() == io::ErrorKind::BrokenPipe => {}
        dumped => dumped?,
    }
    Ok(restored?)
}

fn create_mount_point(path: &Path, is_directory: bool) -> Result<()> {
    let directory = if is_directory { Some(path) } else { path.parent() };
    if let Some(directory) = directory {
        fs::create_dir_all(directory).at(directory)?;
    }
    if !is_directory {
        File::create(path).at(path)?;
    }
    Ok(())
}

/// Moves this process, and with it those that it starts, into new namespaces.
pub(super) fn isolate(confinement: &Confinement) -> Result<()> {
    let (user, group) = (geteuid().as_raw(), getegid().as_raw());
    let mut namespaces = CloneFlags::CLONE_NEWUSER
        | CloneFlags::CLONE_NEWNS
        | CloneFlags::CLONE_NEWPID
        | CloneFlags::CLONE_NEWIPC
        | CloneFlags::CLONE_NEWUTS;
    if !confinement.has_network {
        namespaces |= CloneFlags::CLONE_NEWNET;
    }
    unshare(namespaces).at("new namespaces")?;
    for (file, contents) in [
        ("/proc/self/setgroups", "deny".to_owned()),
        ("/proc/self/uid_map", format!("1000 {user} 1")),
        ("/proc/self/gid_map", format!("100 {group} 1")),
    ] {
        fs::write(file, contents).at(file)?;
    }
    // Only these stay with the process that this one executes, as its user is not root.
    let inheritable = CapabilitySet::SYS_ADMIN | CapabilitySet::NET_ADMIN;
    let capabilities = capabilities(None).at("capabilities")?;
    set_capabilities(None, CapabilitySets { inheritable, ..capabilities }).at("capabilities")?;
    for capability in inheritable.iter() {
        configure_capability_in_ambient_set(capability, true).at("capabilities")?;
    }
    Ok(())
}

/// Leaves this process only what the builder may use. It is the first in its process namespace.
pub(super) fn confine(confinement: &Confinement) -> Result<()> {
    set_parent_process_death_signal(Some(Signal::KILL)).at("death signal")?;
    sethostname(b"localhost").at("host name")?;
    setdomainname(b"(none)").at("domain name")?;
    if !confinement.has_network {
        enable_loopback().at("loopback interface")?;
    }
    mount_all(confinement)?;
    env::set_current_dir(BUILD_DIR).at(BUILD_DIR)?;
    let mut persona = Persona::ADDR_NO_RANDOMIZE;
    if confinement.is_32_bit {
        persona |= Persona::from_bits_retain(PER_LINUX32);
    }
    personality::set(persona).at("personality")?;
    let none = CapabilitySet::empty();
    set_capabilities(None, CapabilitySets { effective: none, permitted: none, inheritable: none })
        .at("capabilities")?;
    seccomp::apply().map_err(io::Error::other).at("filter of system calls")
}

/// Ends the builder, and with it all processes in its namespace.
pub(super) fn end(_: &Confinement, builder: &Child) -> io::Result<()> {
    kill_process(Pid::from_child(builder), Signal::KILL).map_err(Into::into)
}

/// Kills all processes that this one may signal, apart from this one.
pub(super) fn kill_others() -> io::Result<()> {
    let all = nix::unistd::Pid::from_raw(-1);
    match nix::sys::signal::kill(all, nix::sys::signal::Signal::SIGKILL) {
        Ok(()) | Err(nix::Error::ESRCH) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Does nothing, as the shared memory of a builder ends with its namespace.
#[expect(clippy::unnecessary_wraps, reason = "it can fail on other systems")]
pub(super) const fn remove_shared_memory() -> io::Result<()> {
    Ok(())
}

/// Mounts the file systems of the sandbox and makes them the only ones.
fn mount_all(Confinement { root, mounts, .. }: &Confinement) -> Result<()> {
    let private = MountPropagationFlags::PRIVATE | MountPropagationFlags::REC;
    mount_change("/", private).at("/")?;
    mount_bind_recursive(root, root).at(root)?;
    let place = |target: &Path| root.join(target.strip_prefix("/").unwrap_or(target));
    for Mount { source, target, is_read_only } in mounts {
        let target = place(target);
        mount_bind_recursive(source, &target).at(source)?;
        if *is_read_only {
            let flags = MountFlags::BIND | MountFlags::RDONLY | flags(&target).at(&target)?;
            mount_remount(&target, flags, c"").at(&target)?;
        }
    }
    for (kind, target, options) in [
        ("proc", "/proc", c""),
        ("tmpfs", "/dev/shm", c"mode=1777,size=50%"),
        ("devpts", "/dev/pts", c"newinstance,mode=620,ptmxmode=666"),
    ] {
        mount("none", place(Path::new(target)), kind, MountFlags::empty(), options).at(target)?;
    }
    // The old root is mounted over the new one, and unmounting it uncovers the new one.
    env::set_current_dir(root).at(root)?;
    pivot_root(".", ".").at(root)?;
    unmount(".", UnmountFlags::DETACH).at("/")?;
    Ok(())
}

/// The flags of the mount at `path` that this process may not clear.
fn flags(path: &Path) -> io::Result<MountFlags> {
    let current = statvfs(path)?.f_flag;
    let flags = [
        (StatVfsMountFlags::NOSUID, MountFlags::NOSUID),
        (StatVfsMountFlags::NODEV, MountFlags::NODEV),
        (StatVfsMountFlags::NOEXEC, MountFlags::NOEXEC),
        (StatVfsMountFlags::NOATIME, MountFlags::NOATIME),
        (StatVfsMountFlags::NODIRATIME, MountFlags::NODIRATIME),
        (StatVfsMountFlags::RELATIME, MountFlags::RELATIME),
    ];
    Ok(flags
        .into_iter()
        .filter(|(flag, _)| current.contains(*flag))
        .map(|(_, flag)| flag)
        .collect())
}

/// Enables the only interface of a new network namespace, and with it the addresses of `localhost`.
fn enable_loopback() -> io::Result<()> {
    const LENGTH: u32 = 32;
    const FLAGS: u16 = 5; // NLM_F_REQUEST | NLM_F_ACK
    const INDEX: i32 = 1;
    // Without a number, the protocol is `NETLINK_ROUTE`.
    let socket = socket_with(AddressFamily::NETLINK, SocketType::RAW, SocketFlags::CLOEXEC, None)?;
    let up = libc::IFF_UP.cast_unsigned().to_ne_bytes();
    let request: [&[u8]; 8] = [
        // struct nlmsghdr
        &LENGTH.to_ne_bytes(),
        &libc::RTM_NEWLINK.to_ne_bytes(),
        &FLAGS.to_ne_bytes(),
        &[0; 8],
        // struct ifinfomsg
        &[0; 4],
        &INDEX.to_ne_bytes(),
        &up,
        &up,
    ];
    send(&socket, &request.concat(), SendFlags::empty())?;
    let mut answer = [0; 64];
    recv(&socket, &mut answer, RecvFlags::empty())?;
    // The header is followed by the negated number of the error.
    match i32::from_ne_bytes([answer[16], answer[17], answer[18], answer[19]]) {
        0 => Ok(()),
        error => Err(io::Error::from_raw_os_error(-error)),
    }
}
