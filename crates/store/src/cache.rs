//! Copying paths from binary caches.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use liblzma::read::XzDecoder;
use liblzma::stream::{CONCATENATED, Stream};
use ureq::tls::{RootCerts, TlsConfig};

use crate::{
    Compression, Error, Event, LocalStore, NarInfo, PublicKey, Result, Store as _, StorePath,
};

/// The number of requests at a time.
const CONNECTIONS: usize = 16;

/// The most memory that decompressing an archive takes.
const XZ_MEMORY: u64 = 256 << 20;

/// A binary cache that is served over HTTP.
///
/// It is asked once about each path, by all clones together.
#[derive(Clone, Debug)]
pub struct BinaryCache {
    url: String,
    keys: Vec<PublicKey>,
    agent: ureq::Agent,
    is_optional: bool,
    /// Whether a request about a path has failed and was tolerated.
    has_failed: Arc<AtomicBool>,
    /// What the cache has said, by the hash part of the path.
    answers: Arc<Mutex<HashMap<String, Option<NarInfo>>>>,
}

impl BinaryCache {
    /// The cache at `url`. Of its paths, only those with a signature by one of `keys` or a content
    /// address are copied.
    #[must_use]
    pub fn new(url: &str, keys: Vec<PublicKey>) -> Self {
        Self {
            url: url.trim_end_matches('/').to_owned(),
            keys,
            agent: agent(Duration::from_secs(15)),
            is_optional: false,
            has_failed: Arc::default(),
            answers: Arc::default(),
        }
    }

    /// Lets a [`LocalStore`] go on without the cache once it does not answer, and without a path
    /// whose archive it does not send. Both are reported.
    #[must_use]
    pub const fn optional(mut self) -> Self {
        self.is_optional = true;
        self
    }

    /// Whether the store can go on without the cache after `error`.
    const fn tolerates(&self, error: &Error) -> bool {
        self.is_optional && matches!(error, Error::Cache(..) | Error::Stream(_))
    }

    /// What the cache said about each path.
    fn answers(&self) -> MutexGuard<'_, HashMap<String, Option<NarInfo>>> {
        self.answers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Limits the time to connect to the cache, which is 15 seconds otherwise.
    #[must_use]
    pub fn with_connect_timeout(mut self, limit: Duration) -> Self {
        self.agent = agent(limit);
        self
    }

    /// What the cache says about `path`, or `None` if it does not have it.
    ///
    /// # Errors
    ///
    /// If the request fails, or the answer is malformed or about another path.
    pub fn info(&self, path: &StorePath) -> Result<Option<NarInfo>> {
        if let Some(answer) = self.answers().get(path.hash_part()) {
            return Ok(answer.clone());
        }
        let url = format!("{}/{}.narinfo", self.url, path.hash_part());
        let text = retry(|| {
            let mut response = match self.agent.get(&url).call() {
                // Object storage forbids to read what does not exist.
                Err(ureq::Error::StatusCode(403 | 404)) => return Ok(None),
                result => result.map_err(|error| Error::Cache(url.clone(), error))?,
            };
            let text = response.body_mut().read_to_string();
            text.map(Some).map_err(|error| Error::Cache(url.clone(), error))
        })?;
        let info = text.map(|text| text.parse::<NarInfo>()).transpose()?;
        if let Some(NarInfo { info, .. }) = &info
            && info.path != *path
        {
            return Err(Error::NarInfo(format!("it is about {}, not {path}", info.path)));
        }
        self.answers().insert(path.hash_part().to_owned(), info.clone());
        Ok(info)
    }

    /// Those of `paths` that the cache has.
    ///
    /// # Errors
    ///
    /// If a request fails, or an answer is malformed.
    pub fn valid(&self, paths: &BTreeSet<StorePath>) -> Result<BTreeSet<StorePath>> {
        let paths: Vec<_> = paths.iter().collect();
        let answers = parallel(&paths, |path| self.info(path));
        let valid = paths
            .into_iter()
            .zip(answers)
            .filter_map(|(path, answer)| answer.map(|info| info.map(|_| path.clone())).transpose());
        valid.collect()
    }

    /// The archive of a path of the cache, decompressed.
    ///
    /// # Errors
    ///
    /// If the request fails.
    pub fn archive(&self, info: &NarInfo) -> Result<Box<dyn Read>> {
        let url = format!("{}/{}", self.url, info.url);
        let response = self.agent.get(&url).call().map_err(|error| Error::Cache(url, error))?;
        let body = response.into_body().into_reader();
        Ok(match info.compression {
            Compression::None => Box::new(body),
            Compression::Xz => {
                let stream = Stream::new_stream_decoder(XZ_MEMORY, CONCATENATED);
                Box::new(XzDecoder::new_stream(
                    body,
                    stream.map_err(|error| Error::Stream(error.into()))?,
                ))
            }
            Compression::Zstd => Box::new(zstd::Decoder::new(body).map_err(Error::Stream)?),
        })
    }
}

fn agent(connect_timeout: Duration) -> ureq::Agent {
    let roots = TlsConfig::builder().root_certs(RootCerts::PlatformVerifier).build();
    let configuration = ureq::Agent::config_builder()
        .user_agent("nyx")
        .tls_config(roots)
        .timeout_connect(Some(connect_timeout))
        .timeout_recv_response(Some(Duration::from_mins(1)))
        .timeout_recv_body(Some(Duration::from_hours(1)))
        .max_idle_connections_per_host(CONNECTIONS)
        .build();
    configuration.new_agent()
}

/// What binary caches have of some paths and their closures; see [`LocalStore::find_substitutes`].
#[derive(Clone, Debug, Default)]
pub struct Substitutes {
    /// The paths that can be copied, each after those that it refers to, with the index of its cache.
    copies: Vec<(usize, NarInfo)>,
    /// The paths that were asked for, and are neither valid nor in a cache with their closures.
    pub missing: BTreeSet<StorePath>,
}

impl Substitutes {
    /// The paths that can be copied, each after those that it refers to.
    pub fn copies(&self) -> impl Iterator<Item = &NarInfo> {
        self.copies.iter().map(|(_, info)| info)
    }
}

impl LocalStore {
    /// Makes `paths` valid with their closures, as far as `caches` have them.
    ///
    /// Each path comes from the first cache that has it with a trusted signature, and `log` is
    /// called with it, from several threads. Returns those of
    /// `paths` that are not valid, because no cache has them or a path that they need.
    ///
    /// # Errors
    ///
    /// If a cache does not answer, an archive is not what its signature says, or writing fails.
    /// The paths that were copied before stay valid.
    pub fn substitute(
        &self,
        caches: &[BinaryCache],
        paths: impl IntoIterator<Item = StorePath>,
        log: &(dyn Fn(Event<'_>) + Sync),
    ) -> Result<BTreeSet<StorePath>> {
        let paths: BTreeSet<_> = paths.into_iter().collect();
        let substitutes = self.find_substitutes(caches, &paths, log)?;
        self.copy(caches, &substitutes, log)?;
        let valid = self.valid(&paths)?;
        Ok(paths.difference(&valid).cloned().collect())
    }

    /// Asks `caches` for those of `paths` that are not valid, with their closures. All of these paths
    /// stay valid, or do so once they are, as after [`LocalStore::add_temp_root`].
    ///
    /// # Errors
    ///
    /// If a cache does not answer.
    pub fn find_substitutes(
        &self,
        caches: &[BinaryCache],
        paths: &BTreeSet<StorePath>,
        log: &(dyn Fn(Event<'_>) + Sync),
    ) -> Result<Substitutes> {
        // What the caches have, and the paths of the closures that are complete.
        let mut found = BTreeMap::new();
        let mut complete = BTreeSet::new();
        let mut asked = paths.clone();
        let mut next: Vec<_> = paths.iter().cloned().collect();
        while !next.is_empty() {
            let mut unknown = Vec::new();
            for path in next.drain(..) {
                self.add_temp_root(&path)?;
                if self.is_valid(&path)? {
                    complete.insert(path);
                } else {
                    unknown.push(path);
                }
            }
            let answers = parallel(&unknown, |path| -> Result<_> {
                for (i, cache) in caches.iter().enumerate() {
                    if cache.has_failed.load(Ordering::Relaxed) {
                        continue;
                    }
                    match cache.info(path) {
                        Ok(Some(info)) if info.info.is_trusted(&cache.keys) => {
                            return Ok(Some((i, info)));
                        }
                        Ok(_) => {}
                        Err(error) if cache.tolerates(&error) => {
                            if !cache.has_failed.swap(true, Ordering::Relaxed) {
                                log(Event::Message(&format!("{error}; going on without it")));
                            }
                        }
                        Err(error) => return Err(error),
                    }
                }
                Ok(None)
            });
            for (path, answer) in unknown.into_iter().zip(answers) {
                if let Some((i, info)) = answer? {
                    let references = info.info.references.iter();
                    next.extend(references.filter(|path| asked.insert((*path).clone())).cloned());
                    found.insert(path, (i, info));
                }
            }
        }

        // The paths whose closures the caches have, each after its references.
        let mut order = Vec::new();
        let mut remaining: Vec<_> = found.keys().collect();
        loop {
            let count = order.len();
            remaining.retain(|path| {
                let is_complete = has_references(&found[*path].1, &complete);
                if is_complete {
                    complete.insert((*path).clone());
                    order.push((*path).clone());
                }
                !is_complete
            });
            if order.len() == count {
                break;
            }
        }
        let missing: BTreeSet<_> = paths.difference(&complete).cloned().collect();
        let mut needed: BTreeSet<_> = paths.difference(&missing).cloned().collect();
        for path in order.iter().rev() {
            if needed.contains(path) {
                needed.extend(found[path].1.info.references.iter().cloned());
            }
        }
        order.retain(|path| needed.contains(path));
        let copies = order.iter().filter_map(|path| found.remove(path)).collect();
        Ok(Substitutes { copies, missing })
    }

    /// Copies what `caches` were found to have.
    ///
    /// If a cache is [optional](BinaryCache::optional) and fails, what needs its path is not copied.
    ///
    /// # Errors
    ///
    /// As those of [`LocalStore::substitute`].
    pub fn copy(
        &self,
        caches: &[BinaryCache],
        substitutes: &Substitutes,
        log: &(dyn Fn(Event<'_>) + Sync),
    ) -> Result<()> {
        struct Progress<'a> {
            waiting: Vec<&'a (usize, NarInfo)>,
            /// The paths that are not copied yet, or will not be.
            absent: BTreeSet<&'a StorePath>,
            failure: Option<Error>,
        }
        let progress = Mutex::new(Progress {
            waiting: substitutes.copies.iter().collect(),
            absent: substitutes.copies().map(|info| &info.info.path).collect(),
            failure: None,
        });
        let changed = Condvar::new();
        let work = || {
            let mut state = progress.lock().unwrap_or_else(PoisonError::into_inner);
            while state.failure.is_none() && !state.waiting.is_empty() {
                let is_ready = |copy: &&(usize, NarInfo)| {
                    let info = &copy.1.info;
                    info.references.iter().all(|it| *it == info.path || !state.absent.contains(it))
                };
                let Some(i) = state.waiting.iter().position(is_ready) else {
                    state = changed.wait(state).unwrap_or_else(PoisonError::into_inner);
                    continue;
                };
                let (cache, info) = state.waiting.remove(i);
                drop(state);
                let path = &info.info.path;
                log(Event::Copying(path));
                let cache = &caches[*cache];
                let result = retry(|| self.add(&info.info, cache.archive(info)?));
                log(Event::Done(path));
                state = progress.lock().unwrap_or_else(PoisonError::into_inner);
                match result {
                    Ok(()) => _ = state.absent.remove(path),
                    Err(error) if cache.tolerates(&error) => {
                        log(Event::Message(&format!("{error}; going on without {path}")));
                        cache.answers().insert(path.hash_part().to_owned(), None);
                        // What refers to the path, and what refers to that, comes after it.
                        let mut failed = BTreeSet::from([path]);
                        state.waiting.retain(|(_, info)| {
                            let fails = info.info.references.iter().any(|it| failed.contains(it));
                            if fails {
                                failed.insert(&info.info.path);
                            }
                            !fails
                        });
                    }
                    Err(error) => _ = state.failure.get_or_insert(error),
                }
                changed.notify_all();
            }
        };
        thread::scope(|scope| {
            for _ in 0..CONNECTIONS.min(substitutes.copies.len()) {
                scope.spawn(work);
            }
        });
        let progress = progress.into_inner().unwrap_or_else(PoisonError::into_inner);
        progress.failure.map_or(Ok(()), Err)
    }
}

/// Calls `request` again if the connection failed, or the server says that it cannot answer now.
fn retry<T>(request: impl Fn() -> Result<T>) -> Result<T> {
    let mut delay = Duration::from_millis(250);
    loop {
        match request() {
            Err(error @ (Error::Cache(..) | Error::Stream(_)))
                if delay < Duration::from_secs(1) && !is_answer(&error) =>
            {
                thread::sleep(delay);
                delay *= 2;
            }
            result => return result,
        }
    }
}

/// Whether an error is the answer of a server that would be the same again.
const fn is_answer(error: &Error) -> bool {
    matches!(error, Error::Cache(_, ureq::Error::StatusCode(400..=428 | 430..=499)))
}

/// Whether all references of a path, apart from itself, are in `paths`.
fn has_references(info: &NarInfo, paths: &BTreeSet<StorePath>) -> bool {
    let info = &info.info;
    info.references.iter().all(|path| *path == info.path || paths.contains(path))
}

/// Calls `function` with each item, several at a time, and returns the results in order.
fn parallel<T: Sync, R: Send>(items: &[T], function: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let work = || {
        let mut results = Vec::new();
        while let i = next.fetch_add(1, Ordering::Relaxed)
            && let Some(item) = items.get(i)
        {
            results.push((i, function(item)));
        }
        results
    };
    let mut results: Vec<_> = thread::scope(|scope| {
        let workers: Vec<_> =
            (0..CONNECTIONS.min(items.len())).map(|_| scope.spawn(work)).collect();
        workers.into_iter().flat_map(|worker| worker.join().expect("a worker panicked")).collect()
    });
    results.sort_unstable_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, result)| result).collect()
}
