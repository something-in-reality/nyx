//! Stores that a Nix daemon manages, on this machine or on another one.
//!
//! [`Daemon`] implements [`Store`] and [`Build`] with the versions 1.37 and later of the protocol. The
//! protocol itself is from [Harmonia](https://github.com/nix-community/harmonia), whose client is
//! asynchronous. [`Daemon`] is synchronous, and its methods may be called from an asynchronous
//! runtime, of which they block one thread.
//!
//! With the feature `server`, `Server` is the other side of the protocol: it serves a
//! [`LocalStore`](store::LocalStore) to one client. [`Settings`] are those of `nix.conf`, for programs
//! and for the daemon.

mod convert;
#[cfg(feature = "server")]
mod server;
mod settings;

#[cfg(feature = "server")]
pub use server::Server;
pub use settings::{Settings, SettingsError};

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::io::Write;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::net::UnixStream;
use std::panic::resume_unwind;
use std::path::{self, Path, PathBuf};
use std::pin::pin;
use std::process::{Child, Command};
use std::sync::{Mutex, PoisonError};
use std::thread;

use anstream::adapter::strip_str;
use futures_util::{StreamExt as _, stream};
use harmonia_protocol::daemon::wire::SizedStream;
use harmonia_protocol::daemon::wire::types2::BuildMode;
use harmonia_protocol::daemon::{AddToStoreItem, ProtocolVersion, ResultLog};
use harmonia_protocol::log::{ActivityType, Field, LogMessage, ResultType};
use harmonia_store_remote::{
    DaemonClient, DaemonError, DaemonErrorKind, DaemonResult, DaemonStore as _,
};
use store::{
    Build, DerivingPath, Event, Log, PathInfo, STORE_DIR, Signatures, Store, StorePath,
    WriteArchive, replace_link, with_archives,
};
use tokio::io::{AsyncReadExt as _, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf, pipe};
use tokio::runtime::{self, Runtime};

/// The socket of the daemon that manages the store of the system.
pub const SOCKET: &str = "/nix/var/nix/daemon-socket/socket";

const BUFFER: usize = 1 << 16;

type Client = DaemonClient<OwnedReadHalf, OwnedWriteHalf>;

/// An error of the connection to a daemon.
#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("{0}")]
    Remote(String),
    #[error("cannot talk to the Nix daemon: {0}")]
    Connection(#[source] DaemonError),
    #[error("the Nix daemon has the protocol {0}, and 1.37 is needed, which Nix has since 2.20")]
    Version(ProtocolVersion),
    #[error("the connection to the Nix daemon is closed because of an earlier error")]
    Closed,
    #[error("cannot start {program}: {source}")]
    Start { program: String, source: std::io::Error },
}

impl From<Error> for store::Error {
    fn from(error: Error) -> Self {
        Self::Other(Box::new(error))
    }
}

/// The store of a Nix daemon.
///
/// It is one connection, on which one operation runs at a time. The daemon keeps the paths that an
/// operation has added or built from garbage collection while the connection is open.
///
/// The daemon uses its own settings, such as the number of builders that run at a time.
pub struct Daemon {
    /// The connection, unless an error has left it in the middle of an operation.
    client: Mutex<Option<Client>>,
    runtime: Option<Runtime>,
    /// Where the files of the store are, if they are on this machine.
    directory: Option<PathBuf>,
    /// The program at the other end of the connection.
    child: Option<Child>,
    log: Log,
}

impl fmt::Debug for Daemon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Daemon")
            .field("directory", &self.directory)
            .field("child", &self.child)
            .finish_non_exhaustive()
    }
}

impl Daemon {
    /// Connects to the daemon of this machine that listens at `socket`, such as [`SOCKET`]. Its store
    /// is in `<root>/nix/store`, where `root` is usually `/`. What happens during a build is reported
    /// to `log`.
    ///
    /// # Errors
    ///
    /// If the daemon does not answer, or has another protocol.
    pub fn connect(
        socket: impl AsRef<Path>,
        root: impl AsRef<Path>,
        log: Log,
    ) -> store::Result<Self> {
        let socket = socket.as_ref();
        let stream = UnixStream::connect(socket)
            .map_err(|source| store::Error::Io { path: socket.to_owned(), source })?;
        let directory = root.as_ref().join(STORE_DIR.trim_start_matches('/'));
        Self::new(stream, Some(directory), None, log)
    }

    /// Starts a program that speaks the protocol on its standard input and output for the store of
    /// another machine, such as `ssh <host> nix-daemon --stdio`.
    ///
    /// # Errors
    ///
    /// If the program does not start, does not answer, or has another protocol.
    pub fn spawn(mut command: Command, log: Log) -> store::Result<Self> {
        let (ours, theirs) = UnixStream::pair().map_err(store::Error::Stream)?;
        let theirs = OwnedFd::from(theirs);
        let child = command
            .stdin(theirs.try_clone().map_err(store::Error::Stream)?)
            .stdout(theirs)
            .spawn()
            .map_err(|source| Error::Start {
                program: command.get_program().display().to_string(),
                source,
            })?;
        // The program has the only copies of its end.
        drop(command);
        Self::new(ours, None, Some(child), log)
    }

    fn new(
        stream: UnixStream,
        directory: Option<PathBuf>,
        child: Option<Child>,
        log: Log,
    ) -> store::Result<Self> {
        let runtime = runtime::Builder::new_current_thread().enable_io().build();
        let runtime = runtime.map_err(store::Error::Stream)?;
        let daemon =
            Self { client: Mutex::default(), runtime: Some(runtime), directory, child, log };
        let client = daemon.block_on(async || {
            stream.set_nonblocking(true).map_err(store::Error::Stream)?;
            let stream = tokio::net::UnixStream::from_std(stream).map_err(store::Error::Stream)?;
            let (reader, writer) = stream.into_split();
            let handshake = DaemonClient::builder().connect(reader, writer);
            Ok(daemon.follow(handshake).await.map_err(convert_error)?)
        })?;
        *daemon.client.lock().unwrap_or_else(PoisonError::into_inner) = Some(client);
        Ok(daemon)
    }

    /// Runs `function` on a thread of its own, since a thread of an asynchronous runtime cannot wait
    /// for another one.
    fn block_on<T: Send>(
        &self,
        function: impl AsyncFnOnce() -> store::Result<T> + Send,
    ) -> store::Result<T> {
        let runtime = self.runtime.as_ref().ok_or(Error::Closed)?;
        thread::scope(|scope| {
            let thread = scope.spawn(|| runtime.block_on(function()));
            thread.join().unwrap_or_else(|panic| resume_unwind(panic))
        })
    }

    /// Runs an operation of the protocol. The connection is closed if it fails with something else
    /// than an answer of the daemon.
    fn call<T: Send>(
        &self,
        operation: impl AsyncFnOnce(&mut Client) -> DaemonResult<T> + Send,
    ) -> store::Result<T> {
        let mut client = self.client.lock().unwrap_or_else(PoisonError::into_inner);
        let mut connection = client.take().ok_or(Error::Closed)?;
        let result = self.block_on(async || Ok(operation(&mut connection).await))?;
        if result.as_ref().map_or_else(is_remote, |_| true) {
            *client = Some(connection);
        }
        Ok(result.map_err(convert_error)?)
    }

    /// Waits for the result of an operation, and reports what happens until then.
    async fn follow<T>(
        &self,
        operation: impl ResultLog<Output = DaemonResult<T>>,
    ) -> DaemonResult<T> {
        let mut operation = pin!(operation);
        // The derivations that are being built, by the number of the activity.
        let mut builds = HashMap::new();
        while let Some(message) = operation.next().await {
            match message {
                LogMessage::Message(message) => {
                    (self.log)(Event::Message(&plain(&String::from_utf8_lossy(&message.text))));
                }
                LogMessage::StartActivity(activity) => {
                    let Some(Field::String(path)) = activity.fields.first() else { continue };
                    let path = String::from_utf8_lossy(path);
                    let Ok(path) = path.parse::<StorePath>() else { continue };
                    match activity.activity_type {
                        ActivityType::CopyPath => (self.log)(Event::Copying(&path)),
                        ActivityType::Build => {
                            (self.log)(Event::Building(&path));
                            builds.insert(activity.id, path);
                        }
                        _ => {}
                    }
                }
                LogMessage::Result(result) if result.result_type == ResultType::BuildLogLine => {
                    if let Some(path) = builds.get(&result.id)
                        && let Some(Field::String(line)) = result.fields.first()
                    {
                        (self.log)(Event::Output(path, &[line, &b"\n"[..]].concat()));
                    }
                }
                LogMessage::Result(_) | LogMessage::StopActivity(_) => {}
            }
        }
        operation.await
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // The threads of an asynchronous runtime may not wait for the end of another one.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
        if let Some(child) = &mut self.child {
            // All operations have ended, so nothing is lost. It may have ended itself.
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn is_remote(error: &DaemonError) -> bool {
    matches!(error.kind(), DaemonErrorKind::Remote(_))
}

/// The text without the colours that the daemon gives it.
fn plain(text: &str) -> String {
    strip_str(text).to_string()
}

fn convert_error(error: DaemonError) -> Error {
    match error.kind() {
        DaemonErrorKind::UnsupportedVersion(version) => Error::Version(*version),
        DaemonErrorKind::Remote(remote) => Error::Remote(plain(&remote.to_string())),
        _ => Error::Connection(error),
    }
}

impl Store for Daemon {
    fn directory(&self) -> Option<&Path> {
        self.directory.as_deref()
    }

    fn valid(&self, paths: &BTreeSet<StorePath>) -> store::Result<BTreeSet<StorePath>> {
        let paths = paths.iter().map(convert::path).collect::<store::Result<_>>()?;
        let valid =
            self.call(async |client| self.follow(client.query_valid_paths(&paths, false)).await)?;
        valid.iter().map(convert::path_from).collect()
    }

    fn info(&self, path: &StorePath) -> store::Result<Option<PathInfo>> {
        let query = convert::path(path)?;
        let info = self.call(async |client| self.follow(client.query_path_info(&query)).await)?;
        info.map(|info| convert::info_from(path.clone(), info)).transpose()
    }

    fn archive(&self, path: &StorePath, writer: &mut (dyn Write + Send)) -> store::Result<()> {
        let path = convert::path(path)?;
        self.call(async |client| {
            let mut archive = pin!(self.follow(client.nar_from_path(&path)).await?);
            let mut buffer = vec![0; BUFFER];
            loop {
                match archive.read(&mut buffer).await? {
                    0 => return Ok(()),
                    length => writer.write_all(&buffer[..length])?,
                }
            }
        })
    }

    fn add_all(
        &self,
        objects: &[PathInfo],
        signatures: Signatures,
        write: &mut WriteArchive<'_>,
    ) -> store::Result<()> {
        let valid = self.valid(&objects.iter().map(|info| info.path.clone()).collect())?;
        let new: Vec<_> =
            objects.iter().filter(|info| !valid.contains(&info.path)).cloned().collect();
        if new.is_empty() {
            return Ok(());
        }
        let infos = new.iter().map(convert::info).collect::<store::Result<Vec<_>>>()?;
        let result = with_archives(&new, write, |archives| {
            self.call(async |client| {
                let items = infos.into_iter().zip(archives).map(|(info, archive)| {
                    let reader = pipe::Receiver::from_owned_fd(OwnedFd::from(archive))?;
                    let reader = BufReader::with_capacity(BUFFER, reader);
                    Ok(AddToStoreItem { info, reader })
                });
                let stream = SizedStream { count: new.len(), stream: stream::iter(items) };
                let is_vouched_for = signatures == Signatures::Ignored;
                self.follow(client.add_multiple_to_store(false, is_vouched_for, stream)).await
            })
        });
        if result.is_err() {
            // The daemon still expects the rest of the archives.
            *self.client.lock().unwrap_or_else(PoisonError::into_inner) = None;
        }
        result
    }

    fn add_root(&self, link: &Path, path: &StorePath) -> store::Result<()> {
        if self.directory.is_none() {
            return Err(store::Error::Io {
                path: link.to_owned(),
                source: std::io::ErrorKind::Unsupported.into(),
            });
        }
        let link = path::absolute(link)
            .map_err(|source| store::Error::Io { path: link.to_owned(), source })?;
        let root = convert::path(path)?;
        self.call(async |client| self.follow(client.add_temp_root(&root)).await)?;
        if !self.is_valid(path)? {
            return Err(store::Error::NotValid(path.clone()));
        }
        replace_link(Path::new(&path.to_string()), &link)?;
        let link = link.as_os_str().as_bytes().to_vec().into();
        self.call(async |client| self.follow(client.add_indirect_root(&link)).await)
    }
}

impl Build for Daemon {
    fn store(&self) -> &dyn Store {
        self
    }

    fn realise(&self, paths: &BTreeSet<DerivingPath>) -> store::Result<()> {
        let paths: Vec<_> =
            paths.iter().map(convert::deriving_path).collect::<store::Result<_>>()?;
        self.call(async |client| self.follow(client.build_paths(&paths, BuildMode::Normal)).await)
    }
}
