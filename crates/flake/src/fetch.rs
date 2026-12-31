//! Fetching sources to the store.

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashSet},
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use store::{
    Algorithm, Build, ContentAddress, DerivingPath, Encoding, Hash, Method, PathInfo, Store,
    StorePath,
};
use tempfile::TempDir;

use crate::{
    Attribute, Error, Reference, Registry, Result,
    archive::unpack,
    error::IoContext as _,
    git::{self, Files, Network, Remote},
    http::Client,
    reference::git_url,
    url::Url,
};

/// Fetches sources to a store.
#[derive(Debug)]
pub(crate) struct Fetcher {
    store: Arc<dyn Store>,
    /// Where the files of the store are.
    directory: PathBuf,
    /// Where git repositories and unpacked archives are.
    cache: PathBuf,
    client: Client,
    /// What copies sources with a known hash from elsewhere.
    pub(crate) builder: Option<Arc<dyn Build>>,
    pub(crate) network: Network,
    /// How long a source without a commit or a hash stays the same for other processes.
    pub(crate) max_age: Duration,
    pub(crate) registry: RefCell<Registry>,
    /// The access tokens, by the host, or the host with an owner or a repository.
    pub(crate) tokens: BTreeMap<String, String>,
    /// What was fetched, so that a source stays the same.
    fetched: RefCell<BTreeMap<Reference, Source>>,
}

/// A source in a store.
#[derive(Clone, Debug)]
pub(crate) struct Source {
    pub(crate) path: StorePath,
    /// The reference that leads to this source only, with all that is known about it.
    pub(crate) locked: Reference,
}

impl Fetcher {
    pub(crate) fn new(store: Arc<dyn Store>, cache: PathBuf) -> Result<Self> {
        let directory = store.directory().ok_or(Error::RemoteStore)?.to_owned();
        Ok(Self {
            store,
            directory,
            cache,
            client: Client::new(),
            builder: None,
            network: Network::default(),
            max_age: Duration::ZERO,
            registry: RefCell::default(),
            tokens: BTreeMap::new(),
            fetched: RefCell::default(),
        })
    }

    /// Where the files of a source are.
    pub(crate) fn files(&self, source: &Source) -> PathBuf {
        self.directory.join(source.path.base_name())
    }

    /// Fetches a source, unless the reference is from a lock file and the store has it or can copy it.
    pub(crate) fn fetch(&self, reference: &Reference) -> Result<Source> {
        let name = reference.text("name").unwrap_or("source");
        let expected = reference.nar_hash()?;
        if let Some(hash) = expected
            && reference.flag("__final")
        {
            let path = fixed_path(name, Method::Nar, hash)?;
            if self.store.is_valid(&path)? || self.copy(&path) {
                return Ok(Source { path, locked: reference.clone() });
            }
        }
        if let Some(source) = self.fetched.borrow().get(reference) {
            return Ok(source.clone());
        }
        let is_remembered = is_remote(reference) && expected.is_none();
        if is_remembered && let Some(source) = self.recall(reference, name)? {
            self.fetched.borrow_mut().insert(reference.clone(), source.clone());
            return Ok(source);
        }
        let mut source = self.fetch_new(reference, name)?;
        let info = self.info(&source.path)?;
        if let Some(expected) = expected
            && expected != info.nar_hash
        {
            return Err(Error::Hash {
                reference: reference.to_string(),
                expected: expected.encode(Encoding::Sri),
                actual: info.nar_hash.encode(Encoding::Sri),
            });
        }
        source.locked.set("narHash", info.nar_hash.encode(Encoding::Sri).as_str().into());
        if is_remembered {
            self.remember(reference, &source.locked)?;
        }
        self.fetched.borrow_mut().insert(reference.clone(), source.clone());
        Ok(source)
    }

    /// Copies a store path from where the builder finds it, and returns whether this succeeded. If not, the source is
    /// fetched from its origin.
    fn copy(&self, path: &StorePath) -> bool {
        let paths = [DerivingPath::Constant(path.clone())].into();
        self.builder.as_ref().is_some_and(|builder| builder.realise(&paths).is_ok())
    }

    /// The file with what a reference has led to.
    fn memory(&self, reference: &Reference) -> Result<PathBuf> {
        let key = serde_json::to_string(reference).map_err(io::Error::from).at(&self.cache)?;
        let name = Hash::of(Algorithm::Sha256, key).encode(Encoding::Nix32);
        Ok(self.cache.join("sources").join(name))
    }

    /// What a reference has led to, if this was not too long ago and the store still has it.
    fn recall(&self, reference: &Reference, name: &str) -> Result<Option<Source>> {
        let path = self.memory(reference)?;
        let age = path.metadata().and_then(|file| file.modified()).map(|time| time.elapsed());
        let is_new = match age {
            Err(_) => return Ok(None),
            // The clock may have been changed.
            Ok(age) => age.is_ok_and(|age| age < self.max_age),
        };
        // A commit stays the same.
        if !(is_new || self.network.is_offline || reference.text("rev").is_some()) {
            return Ok(None);
        }
        let Ok(locked) = serde_json::from_slice::<Reference>(&fs::read(&path).at(&path)?) else {
            return Ok(None);
        };
        let Some(hash) = locked.nar_hash()? else { return Ok(None) };
        let path = fixed_path(name, Method::Nar, hash)?;
        Ok(self.store.is_valid(&path)?.then_some(Source { path, locked }))
    }

    fn remember(&self, reference: &Reference, locked: &Reference) -> Result<()> {
        let path = self.memory(reference)?;
        let directory = path.parent().unwrap_or(&self.cache);
        fs::create_dir_all(directory).at(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory).at(directory)?;
        serde_json::to_writer(&mut file, locked).map_err(io::Error::from).at(file.path())?;
        file.persist(&path).map_err(|error| error.error).at(&path)?;
        Ok(())
    }

    /// Fetches a source again when it is needed next.
    pub(crate) fn forget(&self, reference: &Reference) {
        self.fetched.borrow_mut().remove(reference);
    }

    fn info(&self, path: &StorePath) -> Result<PathInfo> {
        Ok(self.store.info(path)?.ok_or_else(|| store::Error::NotValid(path.clone()))?)
    }

    /// The token for a repository: that for the repository, for its owner or for the host.
    fn token(&self, repository: &str) -> Option<&str> {
        let mut key = repository.trim_start_matches("https://");
        loop {
            if let Some(token) = self.tokens.get(key) {
                return Some(token);
            }
            key = key.rsplit_once('/')?.0;
        }
    }

    fn fetch_new(&self, reference: &Reference, name: &str) -> Result<Source> {
        match reference.kind() {
            "indirect" => {
                let resolved = self.registry.borrow().resolve(reference)?;
                self.fetch(&resolved)
            }
            "path" => self.fetch_path(reference, name),
            "git" => {
                let temporary = self.temporary()?;
                let (locked, files) = git::fetch(
                    reference,
                    &self.cache.join("git"),
                    temporary.path(),
                    &self.network,
                )?;
                match files {
                    Files::Directory => self.add(name, temporary.path(), None, locked),
                    Files::WorkingTree(root, files) => self.add(name, &root, Some(&files), locked),
                }
            }
            "github" => {
                let text = |name| reference.text(name).unwrap_or_default();
                let host = reference.text("host").unwrap_or("github.com");
                let repository = format!("https://{host}/{}/{}", text("owner"), text("repo"));
                let token = self.token(&repository);
                let rev = match reference.text("rev") {
                    Some(rev) => rev.to_ascii_lowercase(),
                    None => Remote { url: &repository, network: &self.network, token }
                        .find_commit(reference.text("ref"))?,
                };
                let mut locked = reference.clone();
                locked.0.remove("ref");
                locked.set("rev", rev.as_str().into());
                // The archives of private repositories have another address.
                let url = if token.is_some() && host == "github.com" {
                    let (owner, repo) = (text("owner"), text("repo"));
                    format!("https://api.github.com/repos/{owner}/{repo}/tarball/{rev}")
                } else {
                    format!("{repository}/archive/{rev}.tar.gz")
                };
                self.fetch_archive(&url, token, name, locked)
            }
            "tarball" => {
                let url = reference.text("url").unwrap_or_default();
                self.fetch_archive(url, None, name, reference.clone())
            }
            "file" => {
                let url = reference.text("url").unwrap_or_default();
                let path = self.add_file(url, name, Method::Nar)?;
                Ok(Source { path, locked: reference.clone() })
            }
            kind => Err(Error::Unsupported(format!("fetching a source of type '{kind}'"))),
        }
    }

    fn fetch_archive(
        &self,
        url: &str,
        token: Option<&str>,
        name: &str,
        mut locked: Reference,
    ) -> Result<Source> {
        let temporary = self.temporary()?;
        let (files, last_modified) =
            unpack(url, self.client.get(url, token, &self.network)?, temporary.path())?;
        if !locked.0.contains_key("lastModified") {
            locked.set("lastModified", Attribute::Int(last_modified));
        }
        self.add(name, &files, None, locked)
    }

    fn fetch_path(&self, reference: &Reference, name: &str) -> Result<Source> {
        let path = Path::new(reference.text("path").unwrap_or_default());
        if !path.is_absolute() {
            return Err(Error::Reference(reference.to_string()));
        }
        let mut locked = reference.clone();
        if let Some(text) = path.to_str()
            && let Ok((object, "")) = StorePath::split(text)
            && self.store.is_valid(&object)?
        {
            locked.0.entry("lastModified".to_owned()).or_insert(Attribute::Int(0));
            return Ok(Source { path: object, locked });
        }
        // A symbolic link at the end is the source itself.
        let files = match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => parent.canonicalize().at(path)?.join(name),
            _ => path.to_owned(),
        };
        if !locked.0.contains_key("lastModified") {
            locked.set("lastModified", Attribute::Int(last_modified(&files)?));
        }
        self.add(name, &files, None, locked)
    }

    /// Adds the files at `path` to the store, or only the `included` ones.
    fn add(
        &self,
        name: &str,
        path: &Path,
        included: Option<&HashSet<PathBuf>>,
        locked: Reference,
    ) -> Result<Source> {
        let filter = |path: &Path| included.is_none_or(|included| included.contains(path));
        let path = self.store.add_files(name, path, Method::Nar, &filter)?;
        Ok(Source { path, locked })
    }

    fn cache(&self) -> Result<&Path> {
        fs::create_dir_all(&self.cache).at(&self.cache)?;
        Ok(&self.cache)
    }

    fn temporary(&self) -> Result<TempDir> {
        TempDir::new_in(self.cache()?).at(&self.cache)
    }

    /// Fetches a file, unless the store has it, and returns its store path.
    pub(crate) fn fetch_file(
        &self,
        url: &str,
        name: &str,
        expected: Option<Hash>,
    ) -> Result<StorePath> {
        if let Some(hash) = expected {
            let path = fixed_path(name, Method::Flat, hash)?;
            if self.store.is_valid(&path)? {
                return Ok(path);
            }
        }
        let path = self.add_file(url, name, Method::Flat)?;
        match (expected, self.info(&path)?.content_address) {
            (Some(expected), Some(address)) if address.hash != expected => Err(Error::Hash {
                reference: url.to_owned(),
                expected: expected.encode(Encoding::Sri),
                actual: address.hash.encode(Encoding::Sri),
            }),
            _ => Ok(path),
        }
    }

    fn add_file(&self, url: &str, name: &str, method: Method) -> Result<StorePath> {
        let mut file = tempfile::NamedTempFile::new_in(self.cache()?).at(&self.cache)?;
        io::copy(&mut self.client.get(url, None, &self.network)?, &mut file).at(url)?;
        file.flush().at(file.path())?;
        Ok(self.store.add_files(name, file.path(), method, &|_| true)?)
    }
}

/// Whether a source is on another machine. A name in the registry is looked up first.
fn is_remote(reference: &Reference) -> bool {
    match reference.kind() {
        "github" => true,
        "git" | "tarball" | "file" => {
            let url = git_url(reference.text("url").unwrap_or_default());
            Url::parse(&url).is_ok_and(|url| url.scheme != "file")
        }
        _ => false,
    }
}

/// The store path of files with a known hash.
fn fixed_path(name: &str, method: Method, hash: Hash) -> Result<StorePath> {
    let address = ContentAddress { method, hash };
    Ok(StorePath::from_contents(name, &address, &std::iter::empty().collect())?)
}

/// The time of the latest change of a file or of anything in a directory, in seconds.
fn last_modified(path: &Path) -> Result<u64> {
    use std::os::unix::fs::MetadataExt as _;
    let metadata = path.symlink_metadata().at(path)?;
    let mut latest = u64::try_from(metadata.mtime()).unwrap_or_default();
    if metadata.is_dir() {
        for entry in fs::read_dir(path).at(path)? {
            latest = latest.max(last_modified(&entry.at(path)?.path())?);
        }
    }
    Ok(latest)
}
