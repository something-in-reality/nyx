//! Comparisons with the store that Nix keeps on this machine, which they only read.
//!
//! They need such a machine and take minutes, so they run on request:
//! `cargo test --release --test nix -- --ignored --nocapture`.

#![expect(clippy::unwrap_used, reason = "a failure of these tests is a panic")]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use common::{fill, some};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use serde_json::Value;
use store::{
    BinaryCache, Derivation, Encoding, GarbageOptions, HashModulo, LocalStore, NarInfo, Outputs,
    PublicKey, STORE_DIR, SecretKey, Signatures, Store as _, StorePath, copy, export, import, nar,
};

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
fn system() -> LocalStore {
    LocalStore::open_read_only("/").unwrap()
}

/// The path that the link at `link` leads to.
fn installed(link: &str) -> StorePath {
    StorePath::split(fs::canonicalize(link).unwrap().to_str().unwrap()).unwrap().0
}

/// The closure of `path`.
fn closure(store: &LocalStore, path: StorePath) -> BTreeSet<StorePath> {
    let closure = store.closure(&BTreeSet::from([path])).unwrap();
    closure.into_iter().map(|info| info.path).collect()
}

/// The derivation of a path that the system needs.
fn derivation(store: &LocalStore) -> StorePath {
    let system = BTreeSet::from([installed("/run/current-system")]);
    let deriver = store.closure(&system).unwrap().into_iter().find_map(|info| {
        let deriver = info.deriver?;
        store.is_valid(&deriver).unwrap().then_some(deriver)
    });
    deriver.unwrap()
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
    let paths = closure(&store, system.clone());
    let requisites = nix("nix-store", &["--query", "--requisites", &system.to_string()]);
    let requisites = requisites.lines().map(|line| line.parse().unwrap()).collect();
    assert_eq!(paths, requisites);

    let paths: Vec<_> = paths.into_iter().collect();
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
fn exports() {
    let from = system();
    let root = installed("/run/current-system/sw/bin/bash");
    let paths = closure(&from, root);
    let ours = |paths: &BTreeSet<StorePath>| {
        let mut stream = Vec::new();
        export(&from, paths, &mut stream).unwrap();
        stream
    };
    for path in &paths {
        let theirs = Command::new("nix-store").arg("--export").arg(path.to_string()).output();
        assert!(theirs.unwrap().stdout == ours(&[path.clone()].into()), "{path}");
    }

    let ours = ours(&paths);
    let directory = tempfile::tempdir().unwrap();
    let to = LocalStore::open(directory.path()).unwrap();
    let imported = import(&to, &mut ours.as_slice()).unwrap();
    assert_eq!(imported.iter().cloned().collect::<BTreeSet<_>>(), paths);
    verify(directory.path());
    assert!(import(&to, &mut &ours[..ours.len() - 8]).is_err());
}

#[test]
#[ignore = "runs nix"]
fn copies() {
    let from = system();
    let roots = [installed("/run/current-system/sw/bin/bash"), derivation(&from)];
    let paths: BTreeSet<_> = roots.iter().flat_map(|root| closure(&from, root.clone())).collect();
    let directory = tempfile::tempdir().unwrap();
    let to = LocalStore::open(directory.path()).unwrap();
    copy(&from, &to, &roots.into(), Signatures::Ignored, &|_| {}).unwrap();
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
    let nix_store = LocalStore::open_read_only(again.path()).unwrap();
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

/// Serves the files in `directory` over HTTP until the process ends, and returns the address.
fn serve(directory: PathBuf) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        for stream in listener.incoming() {
            let (mut stream, directory) = (stream.unwrap(), directory.clone());
            thread::spawn(move || {
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                let request = lines.next().unwrap().unwrap();
                while !lines.next().unwrap().unwrap().is_empty() {}
                let file = request.split(' ').nth(1).unwrap().trim_start_matches('/');
                let (status, body) = match fs::read(directory.join(file)) {
                    Ok(body) => ("200 OK", body),
                    Err(_) => ("404 Not Found", Vec::new()),
                };
                let length = body.len();
                let head = format!(
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {length}\r\n\r\n"
                );
                stream.write_all(head.as_bytes()).unwrap();
                // The client may not want the whole body.
                let _ = stream.write_all(&body);
            });
        }
    });
    address
}

#[test]
#[ignore = "runs nix"]
fn binary_cache() {
    let from = system();
    let shell = installed("/run/current-system/sw/bin/bash");
    let paths = closure(&from, shell.clone());
    let directory = tempfile::tempdir().unwrap();
    let [secret, public] = ["secret", "public"].map(|name| directory.path().join(name));
    let files = [&secret, &public].map(|path| path.to_str().unwrap());
    nix("nix-store", &["--generate-binary-cache-key", "test-1", files[0], files[1]]);
    let public: PublicKey = fs::read_to_string(&public).unwrap().parse().unwrap();
    let key: SecretKey = fs::read_to_string(&secret).unwrap().parse().unwrap();
    assert_eq!(key.public(), public);

    for compression in ["none", "xz", "zstd"] {
        let cache = directory.path().join(compression);
        let to =
            format!("file://{}?compression={compression}&secret-key={}", cache.display(), files[0]);
        nix("nix", &["copy", "--to", &to, &shell.to_string()]);
        for path in &paths {
            let text =
                fs::read_to_string(cache.join(format!("{}.narinfo", path.hash_part()))).unwrap();
            let narinfo: NarInfo = text.parse().unwrap();
            assert_eq!(narinfo.to_string(), text);
            let mut info = from.info(path).unwrap().unwrap();
            info.sign(&key);
            assert!(
                info.signatures.iter().all(|signature| narinfo.info.signatures.contains(signature))
            );
        }

        let url = serve(cache.clone());
        let store = directory.path().join(format!("store-{compression}"));
        let to = LocalStore::open(&store).unwrap();
        // The paths of the system may have a content address or another signature, so one without
        // either shows that the key is needed.
        let untrusted = BinaryCache::new(&url, Vec::new());
        assert_eq!(
            to.substitute(&[untrusted], [shell.clone()], &|_| {}).unwrap(),
            [shell.clone()].into()
        );
        let trusted = BinaryCache::new(&url, vec![public.clone()]);
        let mut asked = paths.clone();
        asked.insert("/nix/store/00000000000000000000000000000000-a".parse().unwrap());
        assert_eq!(trusted.valid(&asked).unwrap(), paths.iter().cloned().collect());
        assert!(
            to.substitute(std::slice::from_ref(&trusted), [shell.clone()], &|_| {})
                .unwrap()
                .is_empty()
        );
        assert_eq!(to.paths().unwrap(), paths);
        verify(&store);

        // A closure that is not complete in the cache is not copied.
        let missing = paths.iter().find(|path| **path != shell).unwrap();
        fs::remove_file(cache.join(format!("{}.narinfo", missing.hash_part()))).unwrap();
        let to = LocalStore::open(directory.path().join(format!("partial-{compression}"))).unwrap();
        assert_eq!(
            to.substitute(&[trusted], [shell.clone()], &|_| {}).unwrap(),
            [shell.clone()].into()
        );
        assert!(to.paths().unwrap().is_empty());
    }
    println!("binary caches: {} paths compared three times, 0 differ", paths.len());
}

#[test]
#[ignore = "reads cache.nixos.org"]
fn public_cache() {
    let key = "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=".parse().unwrap();
    let cache = BinaryCache::new("https://cache.nixos.org", vec![key]);
    let shell = installed("/run/current-system/sw/bin/bash");
    let paths = closure(&system(), shell.clone());
    let directory = tempfile::tempdir().unwrap();
    let to = LocalStore::open(directory.path()).unwrap();
    assert!(to.substitute(&[cache], [shell], &|_| {}).unwrap().is_empty());
    assert_eq!(to.paths().unwrap(), paths);
    verify(directory.path());
    println!("cache.nixos.org: {} paths copied", paths.len());
}

#[test]
#[ignore = "runs nix"]
fn garbage() {
    let mut count = 0;
    for seed in 0..40 {
        println!("seed {seed}");
        let mut random = StdRng::seed_from_u64(seed);
        let directory = tempfile::tempdir().unwrap();
        let paths = fill(&LocalStore::open(directory.path()).unwrap(), &mut random, 40);
        let store = LocalStore::open(directory.path()).unwrap();
        for (i, path) in some(&mut random, &paths, 3).iter().enumerate() {
            store.add_root(&directory.path().join(format!("root-{i}")), path).unwrap();
        }
        drop(store);
        let store = LocalStore::open(directory.path()).unwrap();
        for path in some(&mut random, &paths, 2) {
            store.add_temp_root(&path).unwrap();
        }
        let options = GarbageOptions {
            keep_derivations: seed % 2 == 0,
            keep_outputs: seed % 4 < 2,
            ..GarbageOptions::default()
        };
        let output = nix(
            "nix-store",
            &[
                "--store",
                directory.path().to_str().unwrap(),
                "--option",
                "keep-derivations",
                if options.keep_derivations { "true" } else { "false" },
                "--option",
                "keep-outputs",
                if options.keep_outputs { "true" } else { "false" },
                "--gc",
                "--print-dead",
            ],
        );
        let expected: BTreeSet<StorePath> =
            output.lines().map(|line| line.parse().unwrap()).collect();
        assert_eq!(BTreeSet::from_iter(store.dead_paths(options).unwrap()), expected);
        assert_eq!(BTreeSet::from_iter(store.collect_garbage(options).unwrap().paths), expected);
        verify(directory.path());
        count += paths.len();
    }
    println!("garbage: {count} paths compared, 0 differ");
}

/// Nix adds paths during collections, each time to an empty store: `nix copy` keeps the paths that
/// it adds, and not those that are valid when it starts.
#[test]
#[ignore = "runs nix"]
fn garbage_while_nix_adds() {
    // No process has files of derivations open, which would keep them.
    let derivation = derivation(&system());
    let paths = closure(&system(), derivation.clone());
    let directory = tempfile::tempdir().unwrap();
    let store = LocalStore::open(directory.path()).unwrap();
    let copy = || {
        let to = directory.path().to_str().unwrap();
        nix("nix", &["copy", "--no-check-sigs", "--to", to, &derivation.to_string()]);
    };
    thread::scope(|scope| {
        let copies = scope.spawn(|| {
            for _ in 0..20 {
                while !store.paths().unwrap().is_empty() {
                    thread::sleep(Duration::from_millis(10));
                }
                copy();
            }
        });
        let (mut collections, mut count) = (0, 0);
        while !copies.is_finished() {
            count += store.collect_garbage(GarbageOptions::default()).unwrap().paths.len();
            collections += 1;
            // Nix writes a path to its file shortly after a collector has confirmed it.
            thread::sleep(Duration::from_millis(100));
        }
        println!("garbage while nix adds: {count} paths in {collections} collections");
        assert!(count >= 19 * paths.len());
    });
    verify(directory.path());
}
