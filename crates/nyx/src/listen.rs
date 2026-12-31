//! Accepting the clients of the daemon.

use std::collections::HashMap;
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
use rustix::process::{WaitId, WaitIdOptions, WaitOptions, wait, waitid};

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
    let arguments = for_one_client(env::args_os().skip(1));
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
        persist(|| clients.add(user, || start(&program, &arguments, &client)));
        if user != 0 && clients.count(user) == max_connections {
            eprintln!(
                "warning: the user {user} has {max_connections} connections, and gets no more"
            );
        }
        reaper.thread().unpark();
    }
}

/// The arguments of a process for one client: those of this one, but for the number of clients.
fn for_one_client(arguments: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    let mut arguments = arguments.into_iter();
    let mut others = Vec::new();
    while let Some(argument) = arguments.next() {
        match argument.to_str() {
            Some("--max-connections") => drop(arguments.next()),
            Some(text) if text.starts_with("--max-connections=") => {}
            _ => others.push(argument),
        }
    }
    others.push("--stdio".into());
    others
}

/// The user of each client by the process that serves it.
#[derive(Debug, Default)]
struct Clients(Mutex<HashMap<u32, u32>>);

impl Clients {
    fn users(&self) -> MutexGuard<'_, HashMap<u32, u32>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn count(&self, user: u32) -> usize {
        self.users().values().filter(|other| **other == user).count()
    }

    /// Adds the process that `start` starts.
    fn add(&self, user: u32, start: impl FnOnce() -> io::Result<u32>) -> io::Result<()> {
        let mut users = self.users();
        users.insert(start()?, user);
        Ok(())
    }

    /// Waits for the processes that end.
    fn reap(&self) {
        loop {
            // This leaves the process, so that no other one gets its number before it is removed here.
            if waitid(WaitId::All, WaitIdOptions::EXITED | WaitIdOptions::NOWAIT).is_err() {
                // There is no process to wait for, until the next one starts.
                thread::park();
                continue;
            }
            let mut users = self.users();
            while let Ok(Some((process, _))) = wait(WaitOptions::NOHANG) {
                users.remove(&process.as_raw_nonzero().get().unsigned_abs());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_does_not_get_the_number_of_clients() {
        let arguments = |text: &str| for_one_client(text.split(' ').map(OsString::from));
        let expected = ["--store", "/a", "daemon", "--stdio"];
        assert_eq!(arguments("--store /a daemon --max-connections 5"), expected);
        assert_eq!(arguments("--store /a daemon --max-connections=5"), expected);
        assert_eq!(arguments("--store /a daemon"), expected);
    }
}
