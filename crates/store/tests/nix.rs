//! Comparisons with the store that Nix keeps on this machine, which they only read.
//!
//! They need such a machine and take minutes, so they run on request:
//! `cargo test --release --test nix -- --ignored --nocapture`.

#![expect(clippy::unwrap_used, reason = "a failure of these tests is a panic")]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use serde_json::Value;
use store::{Derivation, Encoding, HashModulo, Outputs, STORE_DIR, Store, StorePath, nar};

/// Calls `check` with each item, on all cores, and panics if any check fails.
fn compare<T: Sync>(what: &str, items: &[T], check: impl Fn(&T) -> Result<(), String> + Sync) {
    let next = AtomicUsize::new(0);
    let failures = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..thread::available_parallelism().unwrap().get() {
            scope.spawn(|| {
                while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
                    if let Err(failure) = check(item) {
                        failures.lock().unwrap().push(failure);
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    println!("{what}: {} compared, {} differ", items.len(), failures.len());
    assert!(failures.is_empty(), "{:#?}", &failures[..failures.len().min(10)]);
}

/// The store of the system.
fn system() -> Store {
    Store::open_read_only("/").unwrap()
}

/// The path that the link at `link` leads to.
fn installed(link: &str) -> StorePath {
    StorePath::split(fs::canonicalize(link).unwrap().to_str().unwrap()).unwrap().0
}

/// The output of a program of Nix, without its messages.
fn nix(program: &str, arguments: &[&str]) -> String {
    let output = Command::new(program)
        .args(arguments)
        .env("NIX_CONFIG", "extra-experimental-features = nix-command")
        .output()
        .unwrap();
    let messages = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{program} {arguments:?}: {messages}");
    String::from_utf8(output.stdout).unwrap()
}

/// Has Nix check the hashes and the references of the store below `root`.
fn verify(root: &Path) {
    let root = root.to_str().unwrap();
    nix("nix-store", &["--store", root, "--verify", "--check-contents"]);
}

/// Copies `paths`, which refer to no other paths, to `store`.
fn copy(from: &Store, paths: &BTreeSet<StorePath>, to: &Store) {
    let mut remaining: Vec<_> = paths.iter().cloned().collect();
    while let Some(path) = remaining.pop() {
        let info = from.info(&path).unwrap().unwrap();
        let missing = |path: &&StorePath| **path != info.path && !to.is_valid(path).unwrap();
        let missing: Vec<_> = info.references.iter().filter(missing).cloned().collect();
        if missing.is_empty() {
            let mut archive = Vec::new();
            nar::dump(&from.real_path(&path), &mut archive).unwrap();
            to.add(&info, archive.as_slice()).unwrap();
        } else {
            remaining.push(path);
            remaining.extend(missing);
        }
    }
}

/// What `nix path-info` says about all paths of a store, without the times of registration.
fn path_infos(store: &str) -> BTreeMap<String, Value> {
    let output =
        nix("nix", &["path-info", "--store", store, "--all", "--json", "--json-format", "1"]);
    let mut infos: BTreeMap<String, Value> = serde_json::from_str(&output).unwrap();
    for info in infos.values_mut() {
        info.as_object_mut().unwrap().remove("registrationTime").unwrap();
    }
    infos
}

#[test]
#[ignore = "reads /nix/store"]
fn archives() {
    let store = system();
    let system = installed("/run/current-system");
    let closure = store.closure([system.clone()]).unwrap();
    let requisites = nix("nix-store", &["--query", "--requisites", &system.to_string()]);
    let requisites = requisites.lines().map(|line| line.parse().unwrap()).collect();
    assert_eq!(closure, requisites);

    let paths: Vec<_> = closure.into_iter().collect();
    compare("hashes and sizes of archives", &paths, |path| {
        let info = store.info(path).unwrap().unwrap();
        let actual = nar::hash(&store.real_path(path)).unwrap();
        if actual == (info.nar_hash, info.nar_size) { Ok(()) } else { Err(path.to_string()) }
    });
}

#[test]
#[ignore = "reads /nix/store"]
fn database() {
    let store = system();
    let expected: Vec<_> = path_infos("daemon").into_iter().collect();
    compare("entries of the database", &expected, |(path, expected)| {
        // Paths come and go while the test runs.
        let Some(info) = store.info(&path.parse().unwrap()).map_err(|error| error.to_string())?
        else {
            return Ok(());
        };
        let actual = serde_json::json!({
            "narHash": info.nar_hash.encode(Encoding::Sri),
            "narSize": info.nar_size,
            "references": info.references.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "deriver": info.deriver.map(|path| path.to_string()),
            "signatures": info.signatures.iter().map(ToString::to_string).collect::<BTreeSet<_>>(),
            "ca": info.content_address.map(|address| address.to_string()),
            "ultimate": info.is_built_here,
        });
        let is_addressed = info.content_address.is_none_or(|address| {
            StorePath::from_contents(info.path.name(), &address, &info.references).ok().as_ref()
                == Some(&info.path)
        });
        let expected = expected.as_object().unwrap();
        let differs =
            |(key, value): (&String, &Value)| expected.get(key).is_none_or(|other| other != value);
        if !is_addressed || actual.as_object().unwrap().iter().any(differs) {
            return Err(format!("{path}: {actual} {expected:?}"));
        }
        Ok(())
    });
}

#[test]
#[ignore = "reads /nix/store"]
fn derivations() {
    let derivations: Vec<StorePath> = fs::read_dir(STORE_DIR)
        .unwrap()
        .filter_map(|entry| StorePath::from_base_name(entry.unwrap().file_name().to_str()?).ok())
        .filter(|path| path.derivation_name().is_some())
        .collect();
    let parsed = Mutex::new(BTreeMap::new());
    compare("contents and paths of derivations", &derivations, |path| {
        let contents = fs::read(path.to_string()).map_err(|error| error.to_string())?;
        let derivation = Derivation::parse(path.derivation_name().unwrap(), &contents)
            .map_err(|error| format!("{path}: {error}"))?;
        if derivation.to_bytes().unwrap() != contents || derivation.path().unwrap() != *path {
            return Err(path.to_string());
        }
        parsed.lock().unwrap().insert(path.clone(), derivation);
        Ok(())
    });

    let parsed = parsed.into_inner().unwrap();
    let mut modulo = HashModulo::default();
    let mut outputs = 0;
    for (path, derivation) in &parsed {
        if let Outputs::InputAddressed(paths) = &derivation.outputs {
            let names = paths.keys().map(String::as_str);
            let computed =
                modulo.output_paths(derivation, names, |path| Ok(parsed[path].clone())).unwrap();
            assert_eq!(&computed, paths, "{path}");
            outputs += paths.len();
        }
    }
    println!("paths of outputs: {outputs} compared, 0 differ");
}

#[test]
#[ignore = "runs nix"]
fn copies() {
    let from = system();
    let mut paths = from.closure([installed("/run/current-system/sw/bin/bash")]).unwrap();
    let system = from.closure([installed("/run/current-system")]).unwrap();
    let deriver = system.iter().find_map(|path| {
        let deriver = from.info(path).unwrap().unwrap().deriver?;
        from.is_valid(&deriver).unwrap().then_some(deriver)
    });
    paths.extend(from.closure([deriver.unwrap()]).unwrap());
    let directory = tempfile::tempdir().unwrap();
    let to = Store::open(directory.path()).unwrap();
    copy(&from, &paths, &to);
    verify(directory.path());

    // Nix copies the paths again, and both stores are equal.
    let again = tempfile::tempdir().unwrap();
    let [ours, theirs] = [&directory, &again].map(|directory| directory.path().to_str().unwrap());
    nix("nix", &["copy", "--no-check-sigs", "--from", ours, "--to", theirs, "--all"]);
    let (ours, theirs) = (path_infos(ours), path_infos(theirs));
    assert_eq!(ours.len(), paths.len());
    assert_eq!(ours.keys().collect::<Vec<_>>(), theirs.keys().collect::<Vec<_>>());
    for (path, info) in &ours {
        for (key, value) in info.as_object().unwrap() {
            // What is copied was not built in the store.
            assert!(key == "ultimate" || theirs[path][key] == *value, "{path}: {key}");
        }
    }
    let nix_store = Store::open_read_only(again.path()).unwrap();
    let mut files = 0;
    for path in &paths {
        let mut pairs = vec![(nix_store.real_path(path), to.real_path(path))];
        while let Some((expected, actual)) = pairs.pop() {
            let metadata = expected.symlink_metadata().unwrap();
            let copy = actual.symlink_metadata().unwrap();
            let mode = |metadata: &fs::Metadata| {
                (metadata.mode(), metadata.mtime(), metadata.mtime_nsec())
            };
            assert_eq!(mode(&metadata), mode(&copy), "{}", actual.display());
            files += 1;
            if metadata.is_dir() {
                for entry in fs::read_dir(&expected).unwrap() {
                    let name = entry.unwrap().file_name();
                    pairs.push((expected.join(&name), actual.join(&name)));
                }
            }
        }
    }
    println!("copies: {} paths and {files} files compared, 0 differ", paths.len());
}
