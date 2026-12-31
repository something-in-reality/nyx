//! Accepting the clients of the daemon.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, DirBuilder, Permissions};
use std::io::ErrorKind;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use std::{env, io, thread};

use anstream::eprintln;
use anyhow::{Context as _, Result, bail};
use listenfd::ListenFd;
use rustix::process::{WaitOptions, wait};

/// Starts this program for each client, with the connection as its input and output, and returns only if it cannot
/// listen. A user other than root has at most `max_connections` at a time.
///
/// The socket is the one that systemd passes, and otherwise that of the daemon for the store in `root`, which everybody
/// may use. Each of the processes goes on if this one ends, and this one does nothing else, so that a new version can
/// take its place at any time.
pub(crate) fn listen(root: &Path, max_connections: usize) -> Result<()> {
    let listener = match ListenFd::from_env().take_unix_listener(0)? {
        Some(listener) => listener,
        None => bind(root)?,
    };
    listener.set_nonblocking(false)?;
    let program = env::current_exe()?;
    let arguments: Vec<_> = env::args_os().skip(1).chain(["--stdio".into()]).collect();
    let clients = Arc::new(Clients::default());
    let reaper = {
        let clients = clients.clone();
        thread::spawn(move || clients.reap())
    };
    loop {
        let (client, _) = persist(|| listener.accept());
        // It is gone if there is no user.
        let Ok(user) = user_of(&client) else { continue };
        if user != 0 && clients.count(user) >= max_connections {
            continue;
        }
        let process = persist(|| start(&program, &arguments, &client));
        clients.add(process, user);
        if user != 0 && clients.count(user) == max_connections {
            eprintln!(
                "warning: the user {user} has {max_connections} connections, and gets no more"
            );
        }
        reaper.thread().unpark();
    }
}

/// The processes that serve clients.
#[derive(Debug, Default)]
struct Clients(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    /// The user of each client by the process that serves it.
    users: HashMap<u32, u32>,
    /// Processes that have ended before they were added.
    ended: HashSet<u32>,
}

impl Clients {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn count(&self, user: u32) -> usize {
        self.state().users.values().filter(|other| **other == user).count()
    }

    fn add(&self, process: u32, user: u32) {
        let mut state = self.state();
        if !state.ended.remove(&process) {
            state.users.insert(process, user);
        }
    }

    /// Waits for the processes that end.
    fn reap(&self) {
        loop {
            match wait(WaitOptions::empty()) {
                Ok(Some((process, _))) => {
                    let process = process.as_raw_nonzero().get().unsigned_abs();
                    let mut state = self.state();
                    if state.users.remove(&process).is_none() {
                        state.ended.insert(process);
                    }
                }
                Ok(None) => {}
                // There is no process to wait for, until the next one starts.
                Err(_) => thread::park(),
            }
        }
    }
}

/// The user at the other side.
#[cfg(target_os = "linux")]
fn user_of(client: &UnixStream) -> io::Result<u32> {
    Ok(rustix::net::sockopt::socket_peercred(client)?.uid.as_raw())
}

/// The user at the other side.
#[cfg(not(target_os = "linux"))]
fn user_of(client: &UnixStream) -> io::Result<u32> {
    Ok(nix::unistd::getpeereid(client)?.0.as_raw())
}

/// Repeats what fails because there are too many files or processes or too little memory, until others have ended.
fn persist<T>(mut operation: impl FnMut() -> io::Result<T>) -> T {
    loop {
        match operation() {
            Ok(result) => return result,
            Err(error) => {
                eprintln!("error: a client has to wait: {error}");
                thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

/// Binds the socket of the daemon, in place of one on which nobody listens.
fn bind(root: &Path) -> Result<UnixListener> {
    let variable = env::var_os("NIX_DAEMON_SOCKET_PATH").map(PathBuf::from);
    let path = variable.unwrap_or_else(|| root.join(daemon::SOCKET.trim_start_matches('/')));
    let cannot = || format!("cannot listen at '{}'", path.display());
    if let Some(directory) = path.parent() {
        DirBuilder::new().recursive(true).mode(0o755).create(directory).with_context(cannot)?;
    }
    if UnixStream::connect(&path).is_ok() {
        bail!("another daemon listens at '{}'", path.display());
    }
    match fs::remove_file(&path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error).with_context(cannot)?,
        _ => {}
    }
    let listener = UnixListener::bind(&path).with_context(cannot)?;
    fs::set_permissions(&path, Permissions::from_mode(0o666)).with_context(cannot)?;
    Ok(listener)
}

fn start(program: &Path, arguments: &[OsString], client: &UnixStream) -> io::Result<u32> {
    let [input, output] = [client.try_clone()?, client.try_clone()?].map(OwnedFd::from);
    // Signals for this process, such as those of a terminal, are not for the others.
    let mut command = Command::new(program);
    command.args(arguments).stdin(input).stdout(output).process_group(0).spawn().map(|it| it.id())
}
