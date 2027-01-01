//! Who is at the other end of a connection.

use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net;

use nix::unistd::{Group, Uid, User};
use rustix::io::Errno;
use rustix::net::getsockname;
use tokio::net::UnixStream;

/// The user of a client.
#[derive(Clone, Copy, Debug)]
pub(super) struct Peer {
    pub(super) user: u32,
    /// Whether the client may do everything.
    pub(super) is_trusted: bool,
}

/// Who the client is. It is trusted if it is root, the user of this process, or one of `trusted`,
/// which has the names of users, `@` with those of groups, and `*` for all.
///
/// The kernel tells the user of a socket. What has started this process with a pipe is its user.
///
/// This is called in an asynchronous runtime.
pub(super) fn identify(connection: BorrowedFd<'_>, trusted: &[String]) -> io::Result<Peer> {
    let own = Uid::effective();
    let uid = match getsockname(connection.as_fd()) {
        Err(Errno::NOTSOCK) => own,
        Err(error) => return Err(error.into()),
        Ok(_) => {
            let socket = net::UnixStream::from(connection.try_clone_to_owned()?);
            Uid::from_raw(UnixStream::from_std(socket)?.peer_cred()?.uid())
        }
    };
    let is_trusted = uid.is_root() || uid == own || is_listed(uid, trusted)?;
    Ok(Peer { user: uid.as_raw(), is_trusted })
}

/// Whether `trusted` has the user, one of its groups, or `*`.
fn is_listed(uid: Uid, trusted: &[String]) -> io::Result<bool> {
    let Some(user) = User::from_uid(uid)? else {
        return Ok(trusted.iter().any(|name| name == "*"));
    };
    for name in trusted {
        let is_member = match name.strip_prefix('@') {
            Some(name) => Group::from_name(name)?
                .is_some_and(|group| group.gid == user.gid || group.mem.contains(&user.name)),
            None => *name == user.name || name == "*",
        };
        if is_member {
            return Ok(true);
        }
    }
    Ok(false)
}
