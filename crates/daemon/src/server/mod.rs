//! Serving a local store to a client.
//!
//! [Harmonia](https://github.com/nix-community/harmonia) reads the requests and calls [`Session`],
//! which runs each operation in a thread of its own.

mod events;
mod peer;
mod transfer;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt;
use std::future::{Future, ready};
use std::io::{self, Read as _, Write as _};
use std::num::NonZeroI64;
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use build::{Builder, Outcome};
use futures_util::{FutureExt as _, Stream, stream};
use harmonia_daemon::server;
use harmonia_protocol::daemon::wire::types2::{
    BuildMode, CollectGarbageResponse, GCAction, KeyedBuildResult, QueryMissingResult,
};
use harmonia_protocol::daemon::{
    AddToStoreItem, ClientOptions, DaemonError, DaemonPath, DaemonResult, DaemonStore,
    FutureResultExt as _, HandshakeDaemonStore, RemoteError, ResultLog, ResultLogExt as _,
    TrustLevel,
};
use harmonia_protocol::log::Verbosity;
use harmonia_protocol::store_path::{self as theirs, StorePathHash, StorePathSet};
use harmonia_protocol::types::DaemonErrorKind;
use harmonia_protocol::valid_path_info::{UnkeyedValidPathInfo, ValidPathInfo};
use harmonia_store_build_result::{
    BuildResult, BuildResultFailure, BuildResultInner, BuildResultSuccess, FailureStatus,
    SuccessStatus,
};
use harmonia_store_content_address::ContentAddressMethodAlgorithm;
use harmonia_store_derivation::derived_path::{
    DerivedPath, OutputName, OutputSpec, SingleDerivedPath,
};
use harmonia_store_derivation::realisation::UnkeyedRealisation;
use harmonia_utils_signature::Signature;
use rustix::io::ioctl_fionbio;
use store::{
    BinaryCache, Build as _, DerivingPath, Error, Event, GarbageOptions, LocalStore, Log,
    Manage as _, Method, Relation, Result, STORE_DIR, Store as _, StorePath,
};
use tokio::io::AsyncBufRead;
use tokio::net::unix::pipe;
use tokio::sync::oneshot;
use tokio::task::spawn_blocking;
use tokio::time::sleep;
use tokio::{runtime, select};

use crate::convert;
use crate::settings::Settings;
use events::Events;
use peer::Peer;
use transfer::{Parts, send_data, send_objects, written_by};

/// A local store that is served to one client, in the protocol of the Nix daemon.
///
/// Everybody may read, build, add roots, collect garbage, and add objects that have a content
/// address or a signature that the settings trust. Root, the user of this process and the
/// `trusted-users` of the settings may also add other objects and change the settings for the
/// connection.
#[derive(Clone, Debug)]
pub struct Server {
    /// The directory that the store is in, which is `/` for that of the system.
    pub root: PathBuf,
    /// The settings.
    pub settings: Settings,
    /// The program `nyx-sandbox`.
    pub sandbox: PathBuf,
}

impl Server {
    /// Answers the requests from `input` on `output`, which may be the same socket, until the
    /// client closes the connection. The store is opened once the client has been identified and
    /// has the right protocol.
    ///
    /// An operation goes on if the client ends the connection meanwhile.
    ///
    /// # Errors
    ///
    /// If the client has another protocol, the store cannot be opened, or the connection fails.
    pub fn serve(self, input: OwnedFd, output: OwnedFd) -> Result<()> {
        let trusted = self.settings.trusted_users.clone();
        self.serve_client(input, output, |input| peer::identify(input, &trusted))
    }

    fn serve_client(
        self,
        input: OwnedFd,
        output: OwnedFd,
        identify: impl FnOnce(BorrowedFd<'_>) -> io::Result<Peer>,
    ) -> Result<()> {
        let runtime = runtime::Builder::new_current_thread().enable_all().build();
        runtime.map_err(Error::Stream)?.block_on(async {
            for connection in [&input, &output] {
                ioctl_fionbio(connection, true).map_err(|error| Error::Stream(error.into()))?;
            }
            let peer = identify(input.as_fd()).map_err(Error::Stream)?;
            // These also read and write sockets.
            let reader = pipe::Receiver::from_owned_fd_unchecked(input).map_err(Error::Stream)?;
            let writer = pipe::Sender::from_owned_fd_unchecked(output).map_err(Error::Stream)?;
            let (greeted, greeting) = oneshot::channel();
            let client = Client { server: self, peer, greeted };
            let builder = server::Builder::new().set_store_dir(convert::store_dir()?);
            let mut serving = pin!(builder.serve_connection(reader, writer, client));
            let result = select! {
                result = &mut serving => result,
                _ = greeting => serving.await,
                () = sleep(GREETING) => return Err(refused("the client did not greet the daemon in time")),
            };
            match result {
                // The client has closed the connection.
                Err(error) if matches!(error.kind(), DaemonErrorKind::IO(_)) => Ok(()),
                result => result.map_err(|error| Error::Other(Box::new(error))),
            }
        })
    }
}

/// The settings that every client may change for itself.
const OF_EVERYBODY: [&str; 3] = ["connect-timeout", "max-silent-time", "timeout"];

/// The variables of the daemon that every client may let a builder see, in lower or upper case. Others may be secret.
const PUBLIC_VARIABLES: [&str; 7] = [
    "all_proxy",
    "ftp_proxy",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "socks_server",
    "nix_ssl_cert_file",
];

/// The time that a client has for the first messages of the protocol.
const GREETING: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });

/// A client whose identity is known.
#[derive(Debug)]
struct Client {
    server: Server,
    peer: Peer,
    /// Learns that the client has the right protocol.
    greeted: oneshot::Sender<()>,
}

impl HandshakeDaemonStore for Client {
    type Store = Session;

    fn handshake(self) -> impl ResultLog<Output = DaemonResult<Session>> + Send {
        let Self { server, peer, greeted } = self;
        // The other side is gone only if the connection is, too.
        let _ = greeted.send(());
        let session = spawn_blocking(move || Session::open(server, peer));
        async { session.await.map_err(answer)?.map_err(answer) }.empty_logs()
    }
}

/// A connection with an open store.
#[derive(Clone, Debug)]
struct Session(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    server: Server,
    peer: Peer,
    /// What the operations use, which the client can change.
    tools: Mutex<Tools>,
    events: Arc<Events>,
}

/// Opens the store below `root`, and returns it with what builds in it. Both have these settings, and report to `log`, or
/// to `collection_log` about the collections that the store starts by itself.
/// `sandbox` is the program `nyx-sandbox`. Of the environment of this process, builders with a fixed output can see the
/// variables for proxies and certificates.
///
/// # Errors
///
/// If a key in the settings is malformed, or the store cannot be opened.
pub fn open_store(
    root: &Path,
    settings: &Settings,
    sandbox: &Path,
    log: impl Fn(Event<'_>) + Send + Sync + 'static,
    collection_log: Log,
) -> Result<(Arc<LocalStore>, Arc<Builder>)> {
    let keys = settings.trusted_public_keys.iter().map(|key| key.parse());
    let keys = keys.collect::<Result<Vec<_>>>()?;
    let garbage = GarbageOptions {
        keep_derivations: settings.keep_derivations,
        keep_outputs: settings.keep_outputs,
        max_freed: u64::MAX,
    };
    let store = LocalStore::open(root)?.with_keys(keys.clone()).with_free_space(
        settings.min_free..settings.max_free,
        garbage,
        collection_log,
    );
    let store = Arc::new(store);
    let mut options = build::Options::new(sandbox);
    if settings.substitute {
        let cache = |url: &String| {
            let cache = BinaryCache::new(url, keys.clone());
            let cache = cache.with_connect_timeout(settings.connect_timeout);
            if settings.fallback { cache.optional() } else { cache }
        };
        options.caches = settings.substituters.iter().map(cache).collect();
    }
    options.jobs = settings.max_jobs;
    options.keep_going = settings.keep_going;
    options.log_lines = settings.log_lines;
    let limit = |time: Duration| (!time.is_zero()).then_some(time);
    options.timeout = limit(settings.timeout);
    options.max_silent_time = limit(settings.max_silent_time);
    options.users.clone_from(&settings.build_users_group);
    if settings.cores > 0 {
        options.cores = settings.cores;
    }
    options.systems.clone_from(&settings.extra_platforms);
    options.systems.insert(settings.system.clone());
    options.features.clone_from(&settings.system_features);
    options.paths.clone_from(&settings.sandbox_paths);
    options.environment.retain(|name, _| {
        let name = name.to_str().map(str::to_ascii_lowercase);
        name.is_some_and(|name| PUBLIC_VARIABLES.contains(&&*name))
    });
    let builder = Arc::new(Builder::new(store.clone(), options, Box::new(log)));
    Ok((store, builder))
}

/// Writes to the log of the daemon what the store does for a client.
fn record(peer: Peer, what: impl fmt::Display) {
    // Nobody may read it any more.
    let _ = writeln!(io::stderr(), "{what} (for the user {})", peer.user);
}

/// A store and its builder with the settings of a client.
#[derive(Clone, Debug)]
struct Tools {
    settings: Settings,
    store: Arc<LocalStore>,
    builder: Arc<Builder>,
}

impl Tools {
    fn new(server: &Server, settings: Settings, peer: Peer, events: &Arc<Events>) -> Result<Self> {
        let log = {
            let events = events.clone();
            move |event: Event<'_>| events.report(event)
        };
        let collection_log = {
            let events = events.clone();
            move |event: Event<'_>| {
                record(peer, event);
                events.report(event);
            }
        };
        let (store, builder) =
            open_store(&server.root, &settings, &server.sandbox, log, Box::new(collection_log))?;
        Ok(Self { settings, store, builder })
    }

    /// Makes what the client asks for valid, and returns what has become of it.
    fn build(&self, paths: &[DerivedPath], mode: BuildMode) -> Result<Vec<KeyedBuildResult>> {
        let mut requests = Vec::new();
        for path in paths {
            requests.push((path, self.outputs(path)?));
        }
        match mode {
            BuildMode::Normal => {}
            BuildMode::Repair => return Err(refused("nyx does not repair paths")),
            BuildMode::Check => return Ok(self.check(&requests)),
        }
        let all = requests.iter().flat_map(|(_, outputs)| outputs.values().map(|(path, _)| path));
        let outcomes = self
            .builder
            .realise_each(&all.cloned().collect())
            .map_err(|error| Error::Other(Box::new(error)))?;
        // What was stopped has no result, as in Nix: the error is that of what failed.
        let result = |(path, outputs): (&DerivedPath, Outputs)| {
            // All outputs of a derivation have the same outcome, unless some are copied.
            let mut outcome = &Outcome::Valid;
            for (path, _) in outputs.values() {
                match &outcomes[path] {
                    Outcome::Valid => {}
                    other => outcome = other,
                }
            }
            Some(KeyedBuildResult { path: path.clone(), result: result_of(outcome, outputs)? })
        };
        Ok(requests.into_iter().filter_map(result).collect())
    }

    fn check(&self, requests: &[(&DerivedPath, Outputs)]) -> Vec<KeyedBuildResult> {
        let mut results = Vec::new();
        for (path, outputs) in requests {
            let start = SystemTime::now();
            let derivation = outputs.values().find_map(|(path, _)| match path {
                DerivingPath::Output { derivation, .. } => Some(derivation),
                DerivingPath::Constant(_) => None,
            });
            let outcome = match derivation.map(|path| self.builder.check(path)) {
                None => Outcome::Valid,
                Some(Ok(())) => Outcome::Built(start..SystemTime::now()),
                Some(Err(error)) => Outcome::Failed(Arc::new(error)),
            };
            if let Some(result) = result_of(&outcome, outputs.clone()) {
                results.push(KeyedBuildResult { path: (*path).clone(), result });
            }
        }
        results
    }

    /// The paths that a request stands for.
    fn outputs(&self, path: &DerivedPath) -> Result<Outputs> {
        let (path, outputs) = match path {
            DerivedPath::Opaque(path) => {
                let path = convert::path_from(path)?;
                return Ok([(String::new(), (DerivingPath::Constant(path), None))].into());
            }
            DerivedPath::Built { drv_path, outputs } => match &**drv_path {
                SingleDerivedPath::Opaque(path) => (convert::path_from(path)?, outputs),
                SingleDerivedPath::Built { .. } => {
                    return Err(refused("nyx does not build derivations that builds return"));
                }
            },
        };
        if !self.store.is_valid(&path)? {
            return Err(Error::NotValid(path));
        }
        let derivation = self.store.derivation(&path)?;
        let mut paths = derivation.output_paths()?;
        let mut selected = Outputs::new();
        match outputs {
            OutputSpec::All => {
                for (name, output) in paths {
                    let request =
                        DerivingPath::Output { derivation: path.clone(), output: name.to_owned() };
                    selected.insert(name.to_owned(), (request, Some(output)));
                }
            }
            OutputSpec::Named(names) => {
                for name in names {
                    let name = name.to_string();
                    let output = paths.remove(&*name);
                    let request =
                        DerivingPath::Output { derivation: path.clone(), output: name.clone() };
                    selected.insert(name, (request, output));
                }
            }
        }
        Ok(selected)
    }

    /// The outputs of all derivations among `paths`, and the other paths.
    fn all_outputs(&self, paths: &[DerivedPath]) -> Result<BTreeSet<DerivingPath>> {
        let mut all = BTreeSet::new();
        for path in paths {
            all.extend(self.outputs(path)?.into_values().map(|(path, _)| path));
        }
        Ok(all)
    }
}

/// The outputs of a derivation by their names, with their store paths. A path that is not an output
/// has no name.
type Outputs = BTreeMap<String, (DerivingPath, Option<StorePath>)>;

fn result_of(outcome: &Outcome, outputs: Outputs) -> Option<BuildResult> {
    let (mut start_time, mut stop_time, mut times_built) = (0, 0, 0);
    let failure = |status, error: &build::Error| {
        BuildResultInner::Failure(BuildResultFailure {
            status,
            error_msg: error.to_string().into_bytes(),
            is_non_deterministic: matches!(error, build::Error::NotReproducible(_)),
        })
    };
    let status = match outcome {
        Outcome::Valid => Ok(SuccessStatus::AlreadyValid),
        Outcome::Copied => Ok(SuccessStatus::Substituted),
        Outcome::Built(time) => {
            (start_time, stop_time) = (seconds(time.start), seconds(time.end));
            times_built = 1;
            Ok(SuccessStatus::Built)
        }
        Outcome::Failed(error) => Err(failure(
            match &**error {
                build::Error::NotReproducible(_) => FailureStatus::NotDeterministic,
                build::Error::Dependencies { .. } => FailureStatus::DependencyFailed,
                build::Error::TimedOut { .. } => FailureStatus::TimedOut,
                _ => FailureStatus::PermanentFailure,
            },
            error,
        )),
        Outcome::Stopped => return None,
    };
    let inner = match status {
        Ok(status) => {
            let output = |(name, (_, path)): (String, (DerivingPath, Option<StorePath>))| {
                let out_path = convert::path(&path?).ok()?;
                let output = UnkeyedRealisation { out_path, signatures: BTreeSet::new() };
                Some((name.parse::<OutputName>().ok()?, output))
            };
            let built_outputs = outputs.into_iter().filter_map(output).collect();
            BuildResultInner::Success(BuildResultSuccess { status, built_outputs })
        }
        Err(failure) => failure,
    };
    let (cpu_user, cpu_system) = (None, None);
    Some(BuildResult { inner, times_built, start_time, stop_time, cpu_user, cpu_system })
}

impl Session {
    fn open(server: Server, peer: Peer) -> Result<Self> {
        let events = Arc::default();
        let tools = Tools::new(&server, server.settings.clone(), peer, &events)?;
        Ok(Self(Arc::new(Inner { server, peer, tools: Mutex::new(tools), events })))
    }

    fn tools(&self) -> MutexGuard<'_, Tools> {
        self.0.tools.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs an operation in a thread of its own, and passes on its events.
    fn run<T, O>(&self, operation: O) -> impl ResultLog<Output = DaemonResult<T>> + Send + use<T, O>
    where
        T: Send + 'static,
        O: FnOnce(&Self, &Tools) -> Result<T> + Send + 'static,
    {
        self.run_with(ready(()), operation)
    }

    /// Runs an operation that receives what `sending` sends.
    ///
    /// The result is there when the operation has ended, also if the client has sent something
    /// broken: the operations of a client do not run at the same time.
    fn run_with<S, T, O>(
        &self,
        sending: S,
        operation: O,
    ) -> impl ResultLog<Output = DaemonResult<T>> + Send + use<S, T, O>
    where
        S: Future<Output = ()> + Send,
        T: Send + 'static,
        O: FnOnce(&Self, &Tools) -> Result<T> + Send + 'static,
    {
        let mut sending = Box::pin(sending.fuse());
        let (running, mut messages) = self.0.events.begin();
        let session = self.clone();
        let result = spawn_blocking(move || {
            let _running = running;
            let tools = session.tools().clone();
            operation(&session, &tools)
        });
        async { result.await.map_err(answer)?.map_err(answer) }
            // The messages end with the operation.
            .with_logs(stream::poll_fn(move |context| {
                let _ = sending.as_mut().poll(context);
                messages.poll_recv(context)
            }))
    }

    /// Changes the settings as the client asks, as far as it may.
    fn configure(&self, options: &ClientOptions) -> Result<()> {
        let mut settings = self.0.server.settings.clone();
        let mut warnings = Vec::new();
        for (name, value) in &options.other_settings {
            let value = String::from_utf8_lossy(value);
            let mut changed = settings.clone();
            match changed.set(name, &value) {
                Ok(()) if changed == settings => {}
                Ok(()) if self.0.peer.is_trusted || OF_EVERYBODY.contains(&&**name) => {
                    settings = changed;
                }
                Ok(()) => warnings.push(format!(
                    "ignoring the client-specified setting '{name}', because it is a restricted \
                     setting and you are not a trusted user"
                )),
                // Other settings of a client do not matter here.
                Err(crate::SettingsError::Unknown(_)) => {}
                Err(error) => warnings.push(error.to_string()),
            }
        }
        if options.keep_failed {
            warnings.push("nyx does not keep the directories of failed builds".to_owned());
        }
        settings.keep_going = options.keep_going;
        // A client that has no limit sends 0.
        if let Ok(time @ 1..) = u64::try_from(options.max_silent_time) {
            settings.max_silent_time = Duration::from_secs(time);
        }
        settings.fallback = options.try_fallback;
        settings.max_jobs = usize::try_from(options.max_build_jobs).unwrap_or(usize::MAX);
        settings.cores = usize::try_from(options.build_cores).unwrap_or_default();
        settings.substitute = options.use_substitutes;
        for warning in warnings {
            self.0.events.report(Event::Message(&format!("warning: {warning}")));
        }
        if settings != self.tools().settings {
            *self.tools() = Tools::new(&self.0.server, settings, self.0.peer, &self.0.events)?;
        }
        Ok(())
    }

    fn check_trusted(&self, operation: &str) -> Result<()> {
        if self.0.peer.is_trusted {
            return Ok(());
        }
        Err(refused(&format!("you are not a trusted user, and may not {operation}")))
    }

    /// Adds the objects that arrive in `parts`.
    fn add_objects(&self, tools: &Tools, mut parts: Parts, mode: AddMode) -> Result<()> {
        if mode.repair {
            return Err(refused("nyx does not repair paths"));
        }
        while let Some(object) = parts.next_object().map_err(Error::Stream)? {
            let ValidPathInfo { path, info } = object;
            let mut info = convert::info_from(convert::path_from(&path)?, info)?;
            info.is_built_here &= mode.keeps_origin && self.0.peer.is_trusted;
            let is_vouched_for = mode.is_vouched_for && self.0.peer.is_trusted;
            // Also for a valid path, which a collection may remove at any time.
            if !is_vouched_for && !tools.store.trusts(&info) {
                return Err(Error::Untrusted(info.path));
            }
            tools.store.add(&info, &mut parts)?;
        }
        Ok(())
    }
}

/// How objects are added.
#[derive(Clone, Copy, Debug)]
struct AddMode {
    repair: bool,
    /// The client says that they need no signature.
    is_vouched_for: bool,
    /// They may be registered as built here.
    keeps_origin: bool,
}

/// The time as the protocol has it.
fn seconds(time: SystemTime) -> i64 {
    let time = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    i64::try_from(time.as_secs()).unwrap_or_default()
}

/// The error as the client prints it.
fn answer(error: impl fmt::Display) -> DaemonError {
    DaemonError::from(RemoteError {
        level: Verbosity::Error,
        msg: error.to_string().into_bytes().into(),
        exit_status: 1,
        traces: Vec::new(),
    })
}

fn refused(reason: &str) -> Error {
    Error::Other(reason.into())
}

fn paths(paths: &StorePathSet) -> Result<BTreeSet<StorePath>> {
    paths.iter().map(convert::path_from).collect()
}

fn paths_from<'a>(paths: impl IntoIterator<Item = &'a StorePath>) -> Result<StorePathSet> {
    paths.into_iter().map(convert::path).collect()
}

fn path_of(path: &DaemonPath) -> PathBuf {
    OsStr::from_bytes(path).into()
}

/// The operations that nothing uses fail as not implemented.
impl DaemonStore for Session {
    fn trust_level(&self) -> Option<TrustLevel> {
        Some(if self.0.peer.is_trusted { TrustLevel::Trusted } else { TrustLevel::NotTrusted })
    }

    fn set_options<'a>(
        &'a mut self,
        options: &'a ClientOptions,
    ) -> impl ResultLog<Output = DaemonResult<()>> + Send + 'a {
        let options = options.clone();
        self.run(move |session, _| session.configure(&options))
    }

    fn is_valid_path<'a>(
        &'a mut self,
        path: &'a theirs::StorePath,
    ) -> impl ResultLog<Output = DaemonResult<bool>> + Send + 'a {
        let path = convert::path_from(path);
        self.run(|_, tools| tools.store.is_valid(&path?))
    }

    /// The paths stay valid until the client closes the connection, as it may be about to add paths
    /// that refer to them.
    fn query_valid_paths<'a>(
        &'a mut self,
        asked: &'a StorePathSet,
        substitute: bool,
    ) -> impl ResultLog<Output = DaemonResult<StorePathSet>> + Send + 'a {
        let asked = paths(asked);
        self.run(move |_, tools| {
            let asked = asked?;
            if substitute {
                tools.builder.copy(&asked)?;
            }
            paths_from(&tools.store.valid(&asked)?)
        })
    }

    fn query_path_info<'a>(
        &'a mut self,
        path: &'a theirs::StorePath,
    ) -> impl ResultLog<Output = DaemonResult<Option<UnkeyedValidPathInfo>>> + Send + 'a {
        let path = convert::path_from(path);
        self.run(|_, tools| {
            let Some(info) = tools.store.info(&path?)? else { return Ok(None) };
            let mut converted = convert::info(&info)?.info;
            converted.registration_time = tools
                .store
                .registration_time(&info.path)?
                .and_then(|time| NonZeroI64::new(seconds(time)));
            Ok(Some(converted))
        })
    }

    fn nar_from_path<'s>(
        &'s mut self,
        path: &'s theirs::StorePath,
    ) -> impl ResultLog<Output = DaemonResult<impl AsyncBufRead + Send + use<>>> + Send + 's {
        let path = convert::path_from(path);
        let archive = self.run(|_, tools| {
            let path = path?;
            if tools.store.is_valid(&path)? {
                Ok((tools.store.clone(), path))
            } else {
                Err(Error::NotValid(path))
            }
        });
        archive.map_ok(|(store, path)| written_by(move |writer| store.archive(&path, writer)))
    }

    fn build_paths<'a>(
        &'a mut self,
        paths: &'a [DerivedPath],
        mode: BuildMode,
    ) -> impl ResultLog<Output = DaemonResult<()>> + Send + 'a {
        let paths = paths.to_vec();
        self.run(move |session, tools| {
            let mut failures = Vec::new();
            for KeyedBuildResult { path, result } in tools.build(&paths, mode)? {
                if let BuildResultInner::Failure(failure) = result.inner {
                    let message = String::from_utf8_lossy(&failure.error_msg).into_owned();
                    failures.push((format!("'{STORE_DIR}/{path}'"), message));
                }
            }
            match &*failures {
                [] => Ok(()),
                [(_, message)] => Err(refused(message)),
                failures => {
                    for (_, message) in failures {
                        session.0.events.report(Event::Message(&format!("error: {message}")));
                    }
                    let paths: Vec<_> = failures.iter().map(|(path, _)| path.as_str()).collect();
                    Err(refused(&format!("build of {} failed", paths.join(", "))))
                }
            }
        })
    }

    fn build_paths_with_results<'a>(
        &'a mut self,
        paths: &'a [DerivedPath],
        mode: BuildMode,
    ) -> impl ResultLog<Output = DaemonResult<Vec<KeyedBuildResult>>> + Send + 'a {
        let paths = paths.to_vec();
        self.run(move |_, tools| tools.build(&paths, mode))
    }

    fn query_missing<'a>(
        &'a mut self,
        paths: &'a [DerivedPath],
    ) -> impl ResultLog<Output = DaemonResult<QueryMissingResult>> + Send + 'a {
        let paths = paths.to_vec();
        self.run(move |_, tools| {
            let missing = tools.builder.missing(&tools.all_outputs(&paths)?)?;
            Ok(QueryMissingResult {
                will_build: paths_from(&missing.builds)?,
                will_substitute: paths_from(&missing.copies)?,
                unknown: paths_from(&missing.unknown)?,
                download_size: missing.download_size,
                nar_size: missing.nar_size,
            })
        })
    }

    fn add_to_store_nar<'s, 'r, 'i, R>(
        &'s mut self,
        info: &'i ValidPathInfo,
        source: R,
        repair: bool,
        is_vouched_for: bool,
    ) -> Pin<Box<dyn ResultLog<Output = DaemonResult<()>> + Send + 'r>>
    where
        R: AsyncBufRead + Send + Unpin + 'r,
        's: 'r,
        'i: 'r,
    {
        let (sender, parts) = Parts::new();
        let mode = AddMode { repair, is_vouched_for, keeps_origin: true };
        let item = AddToStoreItem { info: info.clone(), reader: source };
        let sending = send_objects(stream::once(ready(Ok(item))), sender);
        self.run_with(sending, move |session, tools| session.add_objects(tools, parts, mode))
            .boxed_result()
    }

    fn add_multiple_to_store<'s, 'i, 'r, S, R>(
        &'s mut self,
        repair: bool,
        is_vouched_for: bool,
        items: S,
    ) -> Pin<Box<dyn ResultLog<Output = DaemonResult<()>> + Send + 'r>>
    where
        S: Stream<Item = Result<AddToStoreItem<R>, DaemonError>> + Send + 'i,
        R: AsyncBufRead + Send + Unpin + 'i,
        's: 'r,
        'i: 'r,
    {
        let (sender, parts) = Parts::new();
        let mode = AddMode { repair, is_vouched_for, keeps_origin: false };
        let sending = send_objects(items, sender);
        self.run_with(sending, move |session, tools| session.add_objects(tools, parts, mode))
            .boxed_result()
    }

    fn add_ca_to_store<'a, 'r, R>(
        &'a mut self,
        name: &'a str,
        method: ContentAddressMethodAlgorithm,
        references: &'a StorePathSet,
        _repair: bool,
        source: R,
    ) -> Pin<Box<dyn ResultLog<Output = DaemonResult<ValidPathInfo>> + Send + 'r>>
    where
        R: AsyncBufRead + Send + Unpin + 'r,
        'a: 'r,
    {
        let (sender, mut parts) = Parts::new();
        let name = name.to_owned();
        let references = paths(references);
        let result = self.run_with(send_data(source, sender), move |_, tools| {
            let (method, algorithm) = match method {
                ContentAddressMethodAlgorithm::Text => (Method::Text, "sha256".to_owned()),
                ContentAddressMethodAlgorithm::Flat(it) => (Method::Flat, it.to_string()),
                ContentAddressMethodAlgorithm::NixArchive(it) => (Method::Nar, it.to_string()),
            };
            let method = (method, algorithm.parse()?);
            let info = tools.store.add_contents(&name, method, references?, parts.by_ref())?;
            convert::info(&info)
        });
        result.boxed_result()
    }

    fn query_all_valid_paths(
        &mut self,
    ) -> impl ResultLog<Output = DaemonResult<StorePathSet>> + Send + '_ {
        self.run(|_, tools| paths_from(&tools.store.paths()?))
    }

    fn query_referrers<'a>(
        &'a mut self,
        path: &'a theirs::StorePath,
    ) -> impl ResultLog<Output = DaemonResult<StorePathSet>> + Send + 'a {
        let path = convert::path_from(path);
        self.run(|_, tools| paths_from(&tools.store.related(&path?, Relation::Referrer)?))
    }

    fn query_valid_derivers<'a>(
        &'a mut self,
        path: &'a theirs::StorePath,
    ) -> impl ResultLog<Output = DaemonResult<StorePathSet>> + Send + 'a {
        let path = convert::path_from(path);
        self.run(|_, tools| paths_from(&tools.store.related(&path?, Relation::Derivation)?))
    }

    fn query_path_from_hash_part<'a>(
        &'a mut self,
        hash: &'a StorePathHash,
    ) -> impl ResultLog<Output = DaemonResult<Option<theirs::StorePath>>> + Send + 'a {
        let hash = hash.to_string();
        self.run(move |_, tools| tools.store.find(&hash)?.as_ref().map(convert::path).transpose())
    }

    fn query_substitutable_paths<'a>(
        &'a mut self,
        asked: &'a StorePathSet,
    ) -> impl ResultLog<Output = DaemonResult<StorePathSet>> + Send + 'a {
        let asked = paths(asked);
        self.run(|_, tools| paths_from(&tools.builder.substitutable(&asked?)?))
    }

    fn query_derivation_output_map<'a>(
        &'a mut self,
        path: &'a theirs::StorePath,
    ) -> impl ResultLog<Output = DaemonResult<BTreeMap<OutputName, Option<theirs::StorePath>>>> + Send + 'a
    {
        let path = convert::path_from(path);
        self.run(|_, tools| {
            let path = path?;
            if !tools.store.is_valid(&path)? {
                return Err(Error::NotValid(path));
            }
            let derivation = tools.store.derivation(&path)?;
            let output = |(name, path): (&str, StorePath)| {
                Ok((convert::output_name(name)?, Some(convert::path(&path)?)))
            };
            derivation.output_paths()?.into_iter().map(output).collect()
        })
    }

    fn ensure_path<'a>(
        &'a mut self,
        path: &'a theirs::StorePath,
    ) -> impl ResultLog<Output = DaemonResult<()>> + Send + 'a {
        let path = convert::path_from(path);
        self.run(|_, tools| {
            let path = path?;
            tools.builder.copy(&[path.clone()].into())?;
            if tools.store.is_valid(&path)? { Ok(()) } else { Err(Error::NotValid(path)) }
        })
    }

    fn add_temp_root<'a>(
        &'a mut self,
        path: &'a theirs::StorePath,
    ) -> impl ResultLog<Output = DaemonResult<()>> + Send + 'a {
        let path = convert::path_from(path);
        self.run(|_, tools| tools.store.add_temp_root(&path?))
    }

    fn add_indirect_root<'a>(
        &'a mut self,
        path: &'a DaemonPath,
    ) -> impl ResultLog<Output = DaemonResult<()>> + Send + 'a {
        let path = path_of(path);
        self.run(move |_, tools| {
            if !path.is_absolute() {
                return Err(refused("the path of a root is absolute"));
            }
            tools.store.add_indirect_root(&path)
        })
    }

    fn add_perm_root<'a>(
        &'a mut self,
        path: &'a theirs::StorePath,
        link: &'a DaemonPath,
    ) -> impl ResultLog<Output = DaemonResult<DaemonPath>> + Send + 'a {
        let path = convert::path_from(path);
        let link = link.clone();
        self.run(move |session, tools| {
            session.check_trusted("let the daemon create a link")?;
            tools.store.add_root(&path_of(&link), &path?)?;
            Ok(link)
        })
    }

    /// What a process uses is shown to trusted users only, since it may be of another user.
    fn find_roots(
        &mut self,
    ) -> impl ResultLog<Output = DaemonResult<BTreeMap<DaemonPath, theirs::StorePath>>> + Send + '_
    {
        self.run(|session, tools| {
            let state = tools.store.state_dir();
            let root = |(path, source): (StorePath, PathBuf)| {
                let is_public = session.0.peer.is_trusted
                    || !source.starts_with("/proc") && !source.starts_with(state.join("temproots"));
                let source = if is_public { &source } else { Path::new("{censored}") };
                let source = source.as_os_str().as_bytes().to_vec();
                Ok((source.into(), convert::path(&path)?))
            };
            tools.store.roots()?.into_iter().map(root).collect()
        })
    }

    fn collect_garbage<'a>(
        &'a mut self,
        action: GCAction,
        asked: &'a StorePathSet,
        ignore_liveness: bool,
        max_freed: u64,
    ) -> impl ResultLog<Output = DaemonResult<CollectGarbageResponse>> + Send + 'a {
        let asked = paths(asked);
        self.run(move |session, tools| {
            let asked = asked?;
            if ignore_liveness {
                return Err(refused("you are not allowed to ignore liveness"));
            }
            let options = GarbageOptions {
                keep_derivations: tools.settings.keep_derivations,
                keep_outputs: tools.settings.keep_outputs,
                max_freed,
            };
            let files = |paths: Vec<StorePath>| -> BTreeSet<PathBuf> {
                paths.iter().map(|path| path.to_string().into()).collect()
            };
            let (paths, failures, freed) = match action {
                GCAction::ReturnLive => {
                    let paths = files(tools.store.paths()?.into_iter().collect());
                    let dead = tools.store.dead_paths(options)?;
                    (&paths - &dead.paths, dead.failures, 0)
                }
                GCAction::ReturnDead => {
                    let dead = tools.store.dead_paths(options)?;
                    (dead.paths, dead.failures, 0)
                }
                GCAction::DeleteDead if !asked.is_empty() => {
                    return Err(refused("nyx deletes either all garbage or certain paths"));
                }
                GCAction::DeleteDead | GCAction::DeleteSpecific => {
                    let peer = session.0.peer;
                    let garbage = if action == GCAction::DeleteDead {
                        record(peer, "collecting garbage");
                        tools.store.collect_garbage(options)?
                    } else {
                        record(peer, format_args!("deleting {} paths", asked.len()));
                        tools.store.delete(&asked)?
                    };
                    record(peer, &garbage);
                    (files(garbage.paths), garbage.failures, garbage.freed)
                }
            };
            for failure in failures {
                session.0.events.report(Event::Message(&format!("warning: {failure}")));
            }
            let mut response = CollectGarbageResponse::default();
            response.bytes_freed = freed;
            response.paths_deleted =
                paths.iter().map(|path| path.as_os_str().as_bytes().to_vec().into()).collect();
            Ok(response)
        })
    }

    fn add_signatures<'a>(
        &'a mut self,
        path: &'a theirs::StorePath,
        signatures: &'a [Signature],
    ) -> impl ResultLog<Output = DaemonResult<()>> + Send + 'a {
        let path = convert::path_from(path);
        let signatures: Vec<_> = signatures.iter().map(ToString::to_string).collect();
        self.run(move |_, tools| {
            let signatures = signatures.iter().map(|signature| signature.parse());
            tools.store.add_signatures(&path?, &signatures.collect::<Result<Vec<_>>>()?)
        })
    }

    fn shutdown(&mut self) -> impl Future<Output = DaemonResult<()>> + Send + '_ {
        ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::thread;

    use store::{Hash, PathInfo, Signatures, nar};
    use tempfile::TempDir;

    use super::*;
    use crate::Daemon;

    /// A connection of a user who is not trusted to the daemon for `store`.
    fn connect(store: &TempDir) -> Daemon {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let settings = Settings { substitute: false, ..Settings::default() };
        let root = store.path().to_owned();
        let server = Server { root, settings, sandbox: PathBuf::new() };
        thread::spawn(|| {
            let input = OwnedFd::from(theirs.try_clone().unwrap());
            server.serve_client(input, theirs.into(), |_| Ok(Peer { user: 1, is_trusted: false }))
        });
        Daemon::new(ours, None, None, Box::new(|_| {})).unwrap()
    }

    /// An object without a content address or a signature, and its archive.
    fn unsigned(contents: &[u8]) -> (PathInfo, Vec<u8>) {
        let archive = nar::of_file(contents);
        let info = PathInfo {
            path: "/nix/store/00000000000000000000000000000000-object".parse().unwrap(),
            nar_hash: Hash::of(store::Algorithm::Sha256, &archive),
            nar_size: archive.len() as u64,
            references: BTreeSet::new(),
            deriver: None,
            signatures: Vec::new(),
            content_address: None,
            is_built_here: false,
        };
        (info, archive)
    }

    fn signature(key_name: &str) -> Signature {
        let sig = format!("{}==", "A".repeat(86)).parse().unwrap();
        Signature { key_name: key_name.to_owned(), sig }
    }

    /// A client that sends nothing, or not all of the greeting.
    #[test]
    fn a_silent_client_does_not_stay() {
        for greeting in [&b""[..], b"cxin\0\0\0\0"] {
            let directory = tempfile::tempdir().unwrap();
            let (mut ours, theirs) = UnixStream::pair().unwrap();
            ours.write_all(greeting).unwrap();
            let server = Server {
                root: directory.path().to_owned(),
                settings: Settings::default(),
                sandbox: PathBuf::new(),
            };
            let (sender, ended) = std::sync::mpsc::channel();
            thread::spawn(move || {
                let input = OwnedFd::from(theirs.try_clone().unwrap());
                sender
                    .send(server.serve_client(input, theirs.into(), |_| {
                        Ok(Peer { user: 1, is_trusted: false })
                    }))
                    .unwrap();
            });
            assert!(ended.recv_timeout(Duration::from_secs(5)).expect("it ends").is_err());
        }
    }

    /// The daemon could find the path valid when it looks for the signature, and not when it adds it.
    #[test]
    fn a_valid_path_needs_a_signature_too() {
        let directory = tempfile::tempdir().unwrap();
        let (info, archive) = unsigned(b"right");
        let store = LocalStore::open(directory.path()).unwrap();
        store.add(&info, &*archive).unwrap();
        let client = connect(&directory);
        let (forged, archive) = unsigned(b"wrong");
        let forged = convert::info(&forged).unwrap();
        let error = client
            .call(async |client| client.add_to_store_nar(&forged, &*archive, false, false).await);
        let error = error.unwrap_err().to_string();
        assert!(error.contains("lacks a signature"), "{error}");
    }

    #[test]
    fn every_signature_can_be_read() {
        let directory = tempfile::tempdir().unwrap();
        let (info, archive) = unsigned(b"contents");
        let store = LocalStore::open(directory.path()).unwrap();
        store.add(&info, &*archive).unwrap();
        let client = connect(&directory);
        let path = convert::path(&info.path).unwrap();
        for name in ["a b", "a\tb", "a\nb", "a\u{a0}b"] {
            let signature = signature(name);
            let result = client.call(async |client| {
                client.add_signatures(&path, std::slice::from_ref(&signature)).await
            });
            assert!(result.is_err(), "{name:?}");
        }
        let signature = signature("a-1");
        client.call(async |client| client.add_signatures(&path, &[signature]).await).unwrap();
        let info = client.info(&info.path).unwrap().unwrap();
        assert_eq!(info.signatures.len(), 1);
        assert!(client.add_all(&[info], Signatures::Checked, &mut |_, _| Ok(())).is_ok());
    }
}
