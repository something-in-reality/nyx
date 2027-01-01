//! The daemon: a process for each client.

use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::{process, thread};

use anyhow::{Context as _, Result};
use daemon::Server;
use rustix::process::geteuid;

use crate::options::StoreOptions;
use crate::stores::{sandbox, socket};

/// Serves the store to the client at the standard input until it closes the connection. This process
/// then ends, and with it the builders of the client.
///
/// The store of the system belongs to root. For another user, this process passes everything on to the daemon.
pub(crate) fn serve(options: &StoreOptions) -> Result<()> {
    let root = options.root()?;
    if belongs_to_another(root) {
        return relay();
    }
    let configuration = options.configuration().context("cannot read the settings")?;
    let settings = configuration.settings;
    let server = Server { root: root.to_owned(), settings, sandbox: sandbox()? };
    let input = io::stdin().as_fd().try_clone_to_owned()?;
    let output = io::stdout().as_fd().try_clone_to_owned()?;
    let connection = input.try_clone()?;
    thread::spawn(move || end_with(&connection));
    Ok(server.serve(input, output)?)
}

/// Whether the store in `root` is that of the system, and this user is not root.
pub(crate) fn belongs_to_another(root: &Path) -> bool {
    root == Path::new("/") && !geteuid().is_root()
}

/// Connects the standard input and output to the daemon of this machine.
fn relay() -> Result<()> {
    let socket = socket();
    let daemon = UnixStream::connect(&socket);
    let daemon = daemon.with_context(|| format!("cannot connect to '{}'", socket.display()))?;
    let input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let output = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    let writer = daemon.try_clone()?;
    thread::spawn(move || {
        // The daemon ends the connection once it has the end of the input, or an incomplete request.
        let _ = pass_on(input, &writer);
        let _ = writer.shutdown(Shutdown::Write);
    });
    Ok(pass_on(daemon, output)?)
}

/// Writes what `reader` has to `writer` until its end.
///
/// `io::copy` calls `splice`, which keeps a pipe locked while it waits for a socket, so that a client that is blocked
/// in `read` does not get what is in the pipe already.
fn pass_on(mut reader: impl Read, mut writer: impl Write) -> io::Result<()> {
    let mut buffer = vec![0; 1 << 16];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(length) => writer.write_all(&buffer[..length])?,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Ends this process when the other side closes the connection.
fn end_with(connection: &OwnedFd) {
    match wait_for_end(connection) {
        Ok(()) => process::exit(0),
        Err(error) => eprintln!("error: cannot wait for the end of the connection: {error}"),
    }
}

/// Waits until the other side has closed the connection, and not only its direction to this process.
#[cfg(target_os = "linux")]
fn wait_for_end(connection: &OwnedFd) -> io::Result<()> {
    use rustix::event::{PollFd, PollFlags, poll};
    use rustix::io::retry_on_intr;

    // Without requested events, this returns for the end of the connection only.
    let mut connections = [PollFd::new(connection, PollFlags::empty())];
    retry_on_intr(|| poll(&mut connections, None))?;
    Ok(())
}

/// Waits until the other side has closed the connection, and not only its direction to this process.
///
/// `poll` of macOS reports nothing without requested events.
#[cfg(target_os = "macos")]
fn wait_for_end(connection: &OwnedFd) -> io::Result<()> {
    use std::os::fd::AsRawFd as _;

    use nix::errno::Errno;
    use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue};

    let queue = Kqueue::new()?;
    let file = connection.as_raw_fd().cast_unsigned() as usize;
    // An event each time that it can be written to again, and one for its end.
    let flags = EvFlags::EV_ADD | EvFlags::EV_CLEAR;
    let change = KEvent::new(file, EventFilter::EVFILT_WRITE, flags, FilterFlag::empty(), 0, 0);
    let mut events = [change];
    queue.kevent(&[change], &mut [], None)?;
    loop {
        match queue.kevent(&[], &mut events, None) {
            Ok(_) if events[0].flags().contains(EvFlags::EV_EOF) => return Ok(()),
            Ok(_) | Err(Errno::EINTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}
