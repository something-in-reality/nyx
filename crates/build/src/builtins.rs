//! The builders that are part of Nix. They run in the sandbox like any other.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, Permissions};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::time::Duration;

use bstr::{BString, ByteSlice as _};
use liblzma::read::XzDecoder;
use store::nar;

use crate::error::IoContext as _;
use crate::{Error, Result};

/// The names of the builders, as in `builtin:fetchurl`.
pub(crate) const NAMES: [&str; 2] = ["buildenv", "fetchurl"];

/// Runs the builder `name`.
pub(crate) fn run(name: &[u8], environment: &BTreeMap<BString, BString>) -> Result<()> {
    let environment = Environment(environment);
    match name {
        b"buildenv" => build_environment(environment),
        b"fetchurl" => fetch(environment),
        _ => Err(Error::Sandbox(format!("there is no builtin builder `{}`", name.as_bstr()))),
    }
}

#[derive(Clone, Copy)]
struct Environment<'a>(&'a BTreeMap<BString, BString>);

impl<'a> Environment<'a> {
    fn get(self, name: &str) -> Option<&'a str> {
        self.0.get(name.as_bytes().as_bstr())?.to_str().ok()
    }

    fn require(self, name: &str) -> Result<&'a str> {
        self.get(name).ok_or_else(|| Error::Sandbox(format!("the attribute `{name}` is missing")))
    }

    fn path(self, name: &str) -> Result<&'a Path> {
        self.require(name).map(Path::new)
    }
}

/// Downloads `url` to `out`, as a file or, with `unpack`, as an archive that is unpacked.
fn fetch(environment: Environment<'_>) -> Result<()> {
    let url = environment.require("url")?;
    let out = environment.path("out")?;
    let failed = |error: ureq::Error| Error::Sandbox(format!("cannot download {url}: {error}"));
    let is_exempt = environment.get("no_proxy").is_some_and(|hosts| is_exempt(url, hosts));
    let scheme = url.split(':').next().unwrap_or_default();
    let proxy = [format!("{scheme}_proxy"), "all_proxy".to_owned()]
        .iter()
        .filter_map(|name| environment.get(name))
        .find(|proxy| !proxy.is_empty() && !is_exempt);
    let agent = ureq::Agent::config_builder()
        .user_agent("nix")
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_mins(5)))
        .proxy(proxy.map(ureq::Proxy::new).transpose().map_err(failed)?)
        .build()
        .new_agent();
    println!("downloading {url}");
    let mut body = agent.get(url).call().map_err(failed)?.into_body().into_reader();
    if environment.get("unpack") == Some("1") {
        let is_compressed = Path::new(url).extension().is_some_and(|extension| extension == "xz");
        let archive: Box<dyn Read> =
            if is_compressed { Box::new(XzDecoder::new(body)) } else { Box::new(body) };
        nar::restore(archive, out)?;
    } else {
        io::copy(&mut body, &mut File::create(out).at(out)?).at(out)?;
    }
    if environment.get("executable") == Some("1") {
        fs::set_permissions(out, Permissions::from_mode(0o755)).at(out)?;
    }
    Ok(())
}

/// Whether the host of `url` is in the list `hosts`, or below a domain in it.
fn is_exempt(url: &str, hosts: &str) -> bool {
    let host = url.split('/').nth(2).unwrap_or_default();
    let host = host.rsplit('@').next().unwrap_or_default();
    let host = host.split(':').next().unwrap_or_default();
    hosts.split(',').map(|exempt| exempt.trim().trim_start_matches('.')).any(|exempt| {
        exempt == "*"
            || host == exempt
            || (!exempt.is_empty()
                && host.strip_suffix(exempt).is_some_and(|rest| rest.ends_with('.')))
    })
}

/// Creates a tree of links to the files of several packages, with the attributes `derivations` and
/// `manifest`.
///
/// Each package in `derivations` is `true`, or `false` if it is left out, followed by its priority,
/// the number of its outputs and their paths.
fn build_environment(environment: Environment<'_>) -> Result<()> {
    let malformed = || Error::Sandbox("the attribute `derivations` is malformed".to_owned());
    let out = environment.path("out")?;
    let mut packages = BTreeSet::new();
    let mut words = environment.require("derivations")?.split_ascii_whitespace();
    while let Some(active) = words.next() {
        let mut number = || words.next()?.parse::<i64>().ok();
        let (priority, count) = number().zip(number()).ok_or_else(malformed)?;
        for _ in 0..count {
            let path = PathBuf::from(words.next().ok_or_else(malformed)?);
            if active != "false" {
                packages.insert((priority, path));
            }
        }
    }
    fs::create_dir_all(out).at(out)?;
    let mut tree = Tree { links: HashMap::new() };
    let mut done = BTreeSet::new();
    // Propagated packages come after all others, and each has a priority of its own.
    let mut priorities = 1000..;
    while !packages.is_empty() {
        let mut propagated = BTreeSet::new();
        for (priority, package) in std::mem::take(&mut packages) {
            if !done.insert(package.clone()) {
                continue;
            }
            tree.add(&package, out, priority)?;
            let list = package.join("nix-support/propagated-user-env-packages");
            match fs::read_to_string(&list) {
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                text => {
                    let text = text.at(&list)?;
                    propagated.extend(text.split_ascii_whitespace().map(PathBuf::from));
                }
            }
        }
        packages.extend(priorities.by_ref().zip(propagated));
    }
    let manifest = out.join("manifest.nix");
    symlink(environment.require("manifest")?, &manifest).at(&manifest)
}

/// A tree of links that grows by packages in the order of their priorities.
struct Tree {
    /// The links, each with the priority of its package.
    links: HashMap<PathBuf, i64>,
}

impl Tree {
    /// Links to the entries of the directory `source` in the directory `target`.
    fn add(&mut self, source: &Path, target: &Path, priority: i64) -> Result<()> {
        let mut entries = fs::read_dir(source)
            .at(source)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<io::Result<Vec<_>>>()
            .at(source)?;
        entries.sort();
        for source in entries {
            let is_directory = match source.metadata() {
                // A link that leads nowhere.
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                metadata => metadata.at(&source)?.is_dir(),
            };
            if ["propagated-build-inputs", "nix-support", "perllocal.pod", "info/dir", "log"]
                .iter()
                .any(|name| source.ends_with(name))
            {
                continue;
            }
            let Some(name) = source.file_name() else { continue };
            let target = target.join(name);
            let Ok(existing) = target.symlink_metadata() else {
                symlink(&source, &target).at(&target)?;
                self.links.insert(target, priority);
                continue;
            };
            match (is_directory, target.is_dir()) {
                (true, true) => {
                    if existing.is_symlink() {
                        self.expand(&target)?;
                    }
                    self.add(&source, &target, priority)?;
                }
                (false, _) if self.links.get(&target).is_some_and(|other| *other < priority) => {}
                _ => {
                    return Err(Error::Sandbox(format!(
                        "{} and {} are at the same place",
                        fs::read_link(&target).unwrap_or(target).display(),
                        source.display(),
                    )));
                }
            }
        }
        Ok(())
    }

    /// Replaces a link to a directory with a directory of links to its entries.
    fn expand(&mut self, link: &Path) -> Result<()> {
        let source = fs::canonicalize(link).at(link)?;
        let priority = self.links.remove(link).unwrap_or_default();
        fs::remove_file(link).at(link)?;
        fs::create_dir(link).at(link)?;
        self.add(&source, link, priority)
    }
}
