//! The daemon: a process for each client.

use std::io;
use std::os::fd::{AsFd as _, OwnedFd};
use std::{env, process, thread};

use anyhow::{Context as _, Result};
use daemon::{Server, Settings};
use rustix::event::{PollFd, PollFlags, poll};

use crate::mounts::make_writable;
use crate::stores::StoreOptions;

/// Serves the store to the client at the standard input until it closes the connection. This process
/// then ends, and with it the builders of the client.
pub(crate) fn serve(stores: &StoreOptions) -> Result<()> {
    let server = Server {
        root: stores.root()?.to_owned(),
        settings: Settings::load().context("cannot read the settings")?,
        sandbox: env::current_exe()?.with_file_name("nyx-sandbox"),
    };
    make_writable(&server.root)?;
    let input = io::stdin().as_fd().try_clone_to_owned()?;
    let output = io::stdout().as_fd().try_clone_to_owned()?;
    let connection = input.try_clone()?;
    thread::spawn(move || end_with(&connection));
    Ok(server.serve(input, output)?)
}

/// Ends this process when the other side closes the connection.
fn end_with(connection: &OwnedFd) {
    // Without requested events, this returns for the end of the connection only.
    let mut connections = [PollFd::new(connection, PollFlags::empty())];
    while poll(&mut connections, None).is_err() {}
    process::exit(0);
}
