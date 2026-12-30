//! Copying paths from binary caches.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};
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
#[derive(Clone, Debug)]
pub struct BinaryCache {
    url: String,
    keys: Vec<PublicKey>,
    agent: ureq::Agent,
}

impl BinaryCache {
    /// The cache at `url`. Of its paths, only those with a signature by one of `keys` or a content
    /// address are copied.
    #[must_use]
    pub fn new(url: &str, keys: Vec<PublicKey>) -> Self {
        let roots = TlsConfig::builder().root_certs(RootCerts::PlatformVerifier).build();
        let configuration = ureq::Agent::config_builder()
            .user_agent("nix")
            .tls_config(roots)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_mins(1)))
            .timeout_recv_body(Some(Duration::from_hours(1)))
            .max_idle_connections_per_host(CONNECTIONS)
            .build();
        Self { url: url.trim_end_matches('/').to_owned(), keys, agent: configuration.new_agent() }
    }

    /// What the cache says about `path`, or `None` if it does not have it.
    ///
    /// # Errors
    ///
    /// If the request fails, or the answer is malformed or about another path.
    pub fn info(&self, path: &StorePath) -> Result<Option<NarInfo>> {
        let url = format!("{}/{}.narinfo", self.url, path.hash_part());
        let mut response = match self.agent.get(&url).call() {
            // Object storage forbids to read what does not exist.
            Err(ureq::Error::StatusCode(403 | 404)) => return Ok(None),
            result => result.map_err(|error| Error::Cache(url.clone(), error))?,
        };
        let text = response.body_mut().read_to_string();
        let info: NarInfo = text.map_err(|error| Error::Cache(url, error))?.parse()?;
        if info.info.path != *path {
            return Err(Error::NarInfo(format!("it is about {}, not {path}", info.info.path)));
        }
        Ok(Some(info))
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
        let mut wanted: BTreeSet<_> = paths.into_iter().collect();
        for path in &wanted {
            self.add_temp_root(path)?;
        }
        let mut valid = BTreeSet::new();
        let found = self.find_in(caches, &wanted, &mut valid)?;
        wanted.retain(|path| !valid.contains(path));

        // The paths whose closures the caches have, each after its references.
        let mut order = Vec::new();
        let mut complete = valid.clone();
        let mut remaining: Vec<_> = found.keys().collect();
        loop {
            let count = order.len();
            remaining.retain(|path| {
                let is_complete = has_references(&found[*path].1, &complete);
                if is_complete {
                    complete.insert((*path).clone());
                    order.push(*path);
                }
                !is_complete
            });
            if order.len() == count {
                break;
            }
        }
        let missing: BTreeSet<_> = wanted.difference(&complete).cloned().collect();
        let mut needed: BTreeSet<_> = wanted.difference(&missing).cloned().collect();
        for path in order.iter().rev() {
            if needed.contains(*path) {
                needed.extend(found[*path].1.info.references.iter().cloned());
            }
        }
        order.retain(|path| needed.contains(*path));

        self.copy(caches, &found, order, valid, log)?;
        Ok(missing)
    }

    /// Asks the caches about `paths` and their closures, and adds those that need no copy to
    /// `valid`. Returns the others that a cache has, with the index of the cache.
    fn find_in(
        &self,
        caches: &[BinaryCache],
        paths: &BTreeSet<StorePath>,
        valid: &mut BTreeSet<StorePath>,
    ) -> Result<BTreeMap<StorePath, (usize, NarInfo)>> {
        let mut found = BTreeMap::new();
        let mut asked = paths.clone();
        let mut next: Vec<_> = paths.iter().cloned().collect();
        while !next.is_empty() {
            let mut unknown = Vec::new();
            for path in next.drain(..) {
                self.add_temp_root(&path)?;
                if self.is_valid(&path)? {
                    valid.insert(path);
                } else {
                    unknown.push(path);
                }
            }
            let answers = parallel(&unknown, |path| -> Result<_> {
                for (i, cache) in caches.iter().enumerate() {
                    if let Some(info) = cache.info(path)?
                        && info.info.is_trusted(&cache.keys)
                    {
                        return Ok(Some((i, info)));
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
        Ok(found)
    }

    /// Adds the paths `order` of `found`, each once its references are in `valid`.
    fn copy(
        &self,
        caches: &[BinaryCache],
        found: &BTreeMap<StorePath, (usize, NarInfo)>,
        order: Vec<&StorePath>,
        valid: BTreeSet<StorePath>,
        log: &(dyn Fn(Event<'_>) + Sync),
    ) -> Result<()> {
        struct Progress<'a> {
            waiting: Vec<&'a StorePath>,
            valid: BTreeSet<StorePath>,
            failure: Option<Error>,
        }
        let progress = Mutex::new(Progress { waiting: order, valid, failure: None });
        let changed = Condvar::new();
        let work = || {
            let mut state = progress.lock().unwrap_or_else(PoisonError::into_inner);
            while state.failure.is_none() && !state.waiting.is_empty() {
                let is_ready = |path: &&StorePath| has_references(&found[*path].1, &state.valid);
                let Some(i) = state.waiting.iter().position(is_ready) else {
                    state = changed.wait(state).unwrap_or_else(PoisonError::into_inner);
                    continue;
                };
                let path = state.waiting.remove(i);
                drop(state);
                log(Event::Copying(path));
                let (cache, info) = &found[path];
                let result =
                    caches[*cache].archive(info).and_then(|archive| self.add(&info.info, archive));
                state = progress.lock().unwrap_or_else(PoisonError::into_inner);
                match result {
                    Ok(()) => _ = state.valid.insert(path.clone()),
                    Err(error) => state.failure = Some(error),
                }
                changed.notify_all();
            }
        };
        thread::scope(|scope| {
            for _ in 0..CONNECTIONS.min(found.len()) {
                scope.spawn(work);
            }
        });
        let progress = progress.into_inner().unwrap_or_else(PoisonError::into_inner);
        progress.failure.map_or(Ok(()), Err)
    }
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
