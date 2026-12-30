//! Fetching sources to the store.

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashSet},
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
    rc::Rc,
};

use store::{ContentAddress, Encoding, Hash, Method, PathInfo, Store, StorePath};
use tempfile::TempDir;

use crate::{
    Attribute, Error, Reference, Result,
    archive::unpack,
    error::IoContext as _,
    git::{self, Files},
    http::Client,
    reference::is_rev,
};

/// Fetches sources to a store.
#[derive(Debug)]
pub(crate) struct Fetcher {
    store: Rc<Store>,
    /// Other stores that may have a source already.
    others: Vec<Rc<Store>>,
    /// Where git repositories and unpacked archives are.
    cache: PathBuf,
    client: Client,
    /// What was fetched, so that a source stays the same.
    fetched: RefCell<BTreeMap<Reference, Source>>,
}

/// A source in a store.
#[derive(Clone, Debug)]
pub(crate) struct Source {
    pub(crate) path: StorePath,
    /// Where its files are.
    pub(crate) files: PathBuf,
    /// The reference that leads to this source only, with all that is known about it.
    pub(crate) locked: Reference,
}

impl Fetcher {
    pub(crate) fn new(store: Rc<Store>, others: Vec<Rc<Store>>, cache: PathBuf) -> Self {
        Self { store, others, cache, client: Client::new(), fetched: RefCell::default() }
    }

    /// Fetches a source, unless the reference is from a lock file and a store has it.
    pub(crate) fn fetch(&self, reference: &Reference) -> Result<Source> {
        let name = reference.text("name").unwrap_or("source");
        let expected = reference.nar_hash()?;
        if let Some(hash) = expected
            && reference.flag("__final")
        {
            let path = fixed_path(name, Method::Nar, hash)?;
            if let Some(files) = self.find(&path)? {
                return Ok(Source { path, files, locked: reference.clone() });
            }
        }
        if let Some(source) = self.fetched.borrow().get(reference) {
            return Ok(source.clone());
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
        self.fetched.borrow_mut().insert(reference.clone(), source.clone());
        Ok(source)
    }

    /// Where the files of a path are, if a store has it.
    pub(crate) fn find(&self, path: &StorePath) -> Result<Option<PathBuf>> {
        for store in [&self.store].into_iter().chain(&self.others) {
            if store.is_valid(path)? {
                return Ok(Some(store.real_path(path)));
            }
        }
        Ok(None)
    }

    fn info(&self, path: &StorePath) -> Result<PathInfo> {
        for store in [&self.store].into_iter().chain(&self.others) {
            if let Some(info) = store.info(path)? {
                return Ok(info);
            }
        }
        Err(store::Error::NotValid(path.clone()).into())
    }

    fn fetch_new(&self, reference: &Reference, name: &str) -> Result<Source> {
        match reference.kind() {
            "path" => self.fetch_path(reference, name),
            "git" => {
                let temporary = self.temporary()?;
                let (locked, files) =
                    git::fetch(reference, &self.cache.join("git"), temporary.path())?;
                match files {
                    Files::Directory => self.add(name, temporary.path(), None, locked),
                    Files::WorkingTree(root, files) => self.add(name, &root, Some(&files), locked),
                }
            }
            "github" => {
                let rev = self.github_rev(reference)?;
                let mut locked = reference.clone();
                locked.0.remove("ref");
                locked.set("rev", rev.as_str().into());
                let (host, owner, repo) = github_parts(reference);
                let url = format!("https://{host}/{owner}/{repo}/archive/{rev}.tar.gz");
                self.fetch_archive(&url, name, locked)
            }
            "tarball" => {
                let url = reference.text("url").unwrap_or_default();
                self.fetch_archive(url, name, reference.clone())
            }
            "file" => {
                let url = reference.text("url").unwrap_or_default();
                let path = self.add_file(url, name, Method::Nar)?;
                self.source(path, reference.clone())
            }
            kind => Err(Error::Unsupported(format!("fetching a source of type '{kind}'"))),
        }
    }

    /// The commit that the reference of a repository at GitHub leads to now.
    fn github_rev(&self, reference: &Reference) -> Result<String> {
        if let Some(rev) = reference.text("rev") {
            return Ok(rev.to_ascii_lowercase());
        }
        let (host, owner, repo) = github_parts(reference);
        let api = match host {
            "github.com" => "https://api.github.com".to_owned(),
            host => format!("https://{host}/api/v3"),
        };
        let name = reference.text("ref").unwrap_or("HEAD");
        let url = format!("{api}/repos/{owner}/{repo}/commits/{name}");
        let rev = self.client.text(&url, "application/vnd.github.sha")?;
        if is_rev(&rev) {
            return Ok(rev);
        }
        Err(Error::Archive { url, message: "the answer is not the hash of a commit".to_owned() })
    }

    fn fetch_archive(&self, url: &str, name: &str, mut locked: Reference) -> Result<Source> {
        let temporary = self.temporary()?;
        let (files, last_modified) = unpack(url, self.client.get(url)?, temporary.path())?;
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
            && self.find(&object)?.is_some()
        {
            locked.0.entry("lastModified".to_owned()).or_insert(Attribute::Int(0));
            return self.source(object, locked);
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
        let filter = |path: &Path, _| {
            Ok::<_, Error>(included.is_none_or(|included| included.contains(path)))
        };
        let path = self.store.add_files(name, path, Method::Nar, filter)?;
        self.source(path, locked)
    }

    fn source(&self, path: StorePath, locked: Reference) -> Result<Source> {
        let files = self.find(&path)?.ok_or_else(|| store::Error::NotValid(path.clone()))?;
        Ok(Source { path, files, locked })
    }

    fn cache(&self) -> Result<&Path> {
        fs::create_dir_all(&self.cache).at(&self.cache)?;
        Ok(&self.cache)
    }

    fn temporary(&self) -> Result<TempDir> {
        TempDir::new_in(self.cache()?).at(&self.cache)
    }

    /// Fetches a file, unless a store has it. Returns its store path and where it is.
    pub(crate) fn fetch_file(
        &self,
        url: &str,
        name: &str,
        expected: Option<Hash>,
    ) -> Result<(StorePath, PathBuf)> {
        if let Some(hash) = expected {
            let path = fixed_path(name, Method::Flat, hash)?;
            if let Some(files) = self.find(&path)? {
                return Ok((path, files));
            }
        }
        let path = self.add_file(url, name, Method::Flat)?;
        let info = self.info(&path)?;
        match (expected, info.content_address) {
            (Some(expected), Some(address)) if address.hash != expected => Err(Error::Hash {
                reference: url.to_owned(),
                expected: expected.encode(Encoding::Sri),
                actual: address.hash.encode(Encoding::Sri),
            }),
            _ => {
                let source = self.source(path, Reference::default())?;
                Ok((source.path, source.files))
            }
        }
    }

    fn add_file(&self, url: &str, name: &str, method: Method) -> Result<StorePath> {
        let mut file = tempfile::NamedTempFile::new_in(self.cache()?).at(&self.cache)?;
        io::copy(&mut self.client.get(url)?, &mut file).at(url)?;
        file.flush().at(file.path())?;
        self.store.add_files(name, file.path(), method, |_, _| Ok(true))
    }
}

/// The store path of files with a known hash.
fn fixed_path(name: &str, method: Method, hash: Hash) -> Result<StorePath> {
    let address = ContentAddress { method, hash };
    Ok(StorePath::from_contents(name, &address, &std::iter::empty().collect())?)
}

/// The host, the owner and the name of a repository at GitHub.
fn github_parts(reference: &Reference) -> (&str, &str, &str) {
    let text = |name| reference.text(name).unwrap_or_default();
    (reference.text("host").unwrap_or("github.com"), text("owner"), text("repo"))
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
