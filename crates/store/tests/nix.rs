//! Comparisons with the store that Nix keeps on this machine, which they only read. What they write
//! goes to stores in temporary directories.
//!
//! They need such a machine and take minutes, so they run on request:
//! `cargo test --release --test nix -- --ignored --nocapture`.

#![expect(clippy::unwrap_used, reason = "a failure of these tests is a panic")]

mod common;
#[path = "../../../tests/cpp_nix.rs"]
mod cpp_nix;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use common::{fill, some};
use cpp_nix::cpp_nix;
use rand::rngs::StdRng;
use rand::{RngExt as _, SeedableRng as _};
use serde_json::Value;
use store::{
    BinaryCache, Derivation, Encoding, GarbageOptions, HashModulo, LocalStore, Manage as _,
    NarInfo, Outputs, PublicKey, STORE_DIR, SecretKey, Signatures, Store as _, StorePath, copy,
    export, import, nar,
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
    let output = Command::new(cpp_nix(program))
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
        let theirs =
            Command::new(cpp_nix("nix-store")).arg("--export").arg(path.to_string()).output();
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
        let cached = BinaryCache::new(&url);
        // The paths of the system may have a content address or another signature, so one without
        // either shows that the key is needed.
        assert_eq!(
            to.substitute(std::slice::from_ref(&cached), [shell.clone()], &|_| {}).unwrap(),
            [shell.clone()].into()
        );
        let to = to.with_keys([public.clone()]);
        let mut asked = paths.clone();
        asked.insert("/nix/store/00000000000000000000000000000000-a".parse().unwrap());
        assert_eq!(cached.valid(&asked).unwrap(), paths.iter().cloned().collect());
        assert!(
            to.substitute(std::slice::from_ref(&cached), [shell.clone()], &|_| {})
                .unwrap()
                .is_empty()
        );
        assert_eq!(to.paths().unwrap(), paths);
        verify(&store);

        // A closure that is not complete in the cache is not copied.
        let missing = paths.iter().find(|path| **path != shell).unwrap();
        fs::remove_file(cache.join(format!("{}.narinfo", missing.hash_part()))).unwrap();
        // The other one remembers what it was told.
        let cached = BinaryCache::new(&url);
        let to = LocalStore::open(directory.path().join(format!("partial-{compression}"))).unwrap();
        let to = to.with_keys([public.clone()]);
        assert_eq!(
            to.substitute(&[cached], [shell.clone()], &|_| {}).unwrap(),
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
    let cache = BinaryCache::new("https://cache.nixos.org");
    let shell = installed("/run/current-system/sw/bin/bash");
    let paths = closure(&system(), shell.clone());
    let directory = tempfile::tempdir().unwrap();
    let to = LocalStore::open(directory.path()).unwrap().with_keys([key]);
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
        // What a process leaves that is killed.
        let names = [
            "00000000000000000000000000000000-a",
            "11111111111111111111111111111111-a.lock",
            "22222222222222222222222222222222-a.tmp-1-2",
            "tmp-1-2",
            "unknown",
        ];
        for name in names {
            fs::create_dir_all(directory.path().join("nix/store").join(name).join("a")).unwrap();
        }
        let options = GarbageOptions {
            keep_derivations: seed % 2 == 0,
            keep_outputs: seed % 4 < 2,
            ..GarbageOptions::default()
        };
        let dead = store.dead_paths(options).unwrap().paths;
        // Nix 2.35 removes what has no name of a store path here.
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
        let expected: BTreeSet<PathBuf> = output.lines().map(PathBuf::from).collect();
        assert_eq!(dead, expected);
        assert!(names.iter().all(|name| expected.contains(&Path::new(STORE_DIR).join(name))));
        fs::create_dir_all(directory.path().join("nix/store/unknown/a")).unwrap();
        let live = store.paths().unwrap();
        let live = live.iter().filter(|path| !expected.contains(Path::new(&path.to_string())));
        let live: BTreeSet<_> = live.cloned().collect();
        store.collect_garbage(options).unwrap();
        assert_eq!(store.paths().unwrap(), live);
        let files = fs::read_dir(directory.path().join("nix/store")).unwrap().count();
        assert_eq!(files, live.len() + 1, "only `.links` is not valid");
        verify(directory.path());
        count += paths.len();
    }
    println!("garbage: {count} paths compared, 0 differ");
}

/// Starts a Nix that adds what is written to its input to the store below `root`.
fn start_import(root: &Path) -> Child {
    let mut command = Command::new(cpp_nix("nix-store"));
    command.arg("--store").arg(root).arg("--import");
    command.stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap()
}

/// The objects of `paths` as [`export`] writes them, each after those that it refers to.
fn exported(store: &LocalStore, paths: &BTreeSet<StorePath>) -> Vec<(StorePath, Vec<u8>)> {
    let mut objects = Vec::new();
    for info in store.closure(paths).unwrap() {
        let mut object = Vec::new();
        export(store, &[info.path.clone()].into(), &mut object).unwrap();
        // The end of the stream.
        object.truncate(object.len() - 8);
        objects.push((info.path, object));
    }
    objects
}

/// Nix adds paths during a collection, which removes everything else.
#[test]
#[ignore = "runs nix"]
fn garbage_while_nix_adds() {
    let mut count = 0;
    for seed in 0..20 {
        println!("seed {seed}");
        let mut random = StdRng::seed_from_u64(1000 + seed);
        let [from, to] = [(), ()].map(|()| tempfile::tempdir().unwrap());
        let source = LocalStore::open(from.path()).unwrap();
        let paths: BTreeSet<_> = fill(&source, &mut random, 200).into_iter().collect();
        let objects = exported(&source, &paths);
        // Nobody uses these paths after the store that added them is closed.
        let garbage = fill(&LocalStore::open(to.path()).unwrap(), &mut random, 200);
        let garbage: BTreeSet<_> = garbage.into_iter().collect();

        let store = LocalStore::open(to.path()).unwrap();
        let mut nix = start_import(to.path());
        let mut input = nix.stdin.take().unwrap();
        // The process runs until the collection has ended, as the last object is held back.
        let (last, first) = objects.split_last().unwrap();
        let start = random.random_range(0..first.len());
        thread::scope(|scope| {
            let writer = scope.spawn(|| {
                for (_, object) in first {
                    input.write_all(object).unwrap();
                }
                input
            });
            while !store.is_valid(&first[start].0).unwrap() {
                assert!(nix.try_wait().unwrap().is_none());
                thread::sleep(Duration::from_millis(1));
            }
            let removed = store.collect_garbage(GarbageOptions::default()).unwrap().paths;
            assert_eq!(BTreeSet::from_iter(removed), garbage);
            let mut input = writer.join().unwrap();
            input.write_all(&last.1).unwrap();
            input.write_all(&[0; 8]).unwrap();
        });
        assert!(nix.wait().unwrap().success());
        assert_eq!(store.paths().unwrap(), paths);
        verify(to.path());
        count += paths.len();
    }
    println!("garbage while nix adds: {count} paths added, 0 removed");
}

/// Nix writes a path to its file of temporary roots after a collection has confirmed it, so the next
/// collection, which is one of Nix here, removes the path while Nix uses it.
#[test]
#[ignore = "runs nix"]
fn nix_loses_a_path_between_two_collections() {
    let [from, to] = [(), ()].map(|()| tempfile::tempdir().unwrap());
    let source = LocalStore::open(from.path()).unwrap();
    let reference = source.add_text("reference", b"", BTreeSet::new()).unwrap();
    let path = source.add_text("path", b"", [reference.clone()].into()).unwrap();
    let objects = exported(&source, &[path].into());
    let store = LocalStore::open(to.path()).unwrap();
    let signal = |process: &Child, name: &str| {
        let status = Command::new("kill").args([name, &process.id().to_string()]).status();
        assert!(status.unwrap().success());
    };

    // This test is the first collection.
    let lock = File::create(store.state_dir().join("gc.lock")).unwrap();
    lock.lock().unwrap();
    let socket = store.state_dir().join("gc-socket/socket");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut import = start_import(to.path());
    let mut input = import.stdin.take().unwrap();
    input.write_all(&objects[0].1).unwrap();
    let mut client = listener.accept().unwrap().0;
    let mut request = String::new();
    BufReader::new(&client).read_line(&mut request).unwrap();
    assert_eq!(request.trim(), reference.to_string());
    // Nix stops where it waits for the confirmation.
    signal(&import, "-STOP");
    client.write_all(b"1").unwrap();
    drop((client, listener));
    fs::remove_file(&socket).unwrap();
    lock.unlock().unwrap();

    // The second one waits after it has read the roots, until the pipe is closed.
    let pipe = to.path().join("pipe");
    assert!(Command::new("mkfifo").arg(&pipe).status().unwrap().success());
    let mut collection = Command::new(cpp_nix("nix-store"));
    collection.arg("--store").arg(to.path()).arg("--gc").env("_NIX_TEST_GC_SYNC_2", &pipe);
    let mut collection = collection.stdout(Stdio::null()).spawn().unwrap();
    let pipe = File::options().write(true).open(&pipe).unwrap();
    signal(&import, "-CONT");
    // This one does not keep what it finds.
    let store = LocalStore::open_read_only(to.path()).unwrap();
    while !store.is_valid(&reference).unwrap() {
        assert!(import.try_wait().unwrap().is_none());
        thread::sleep(Duration::from_millis(1));
    }
    drop(pipe);
    assert!(collection.wait().unwrap().success());
    assert!(!store.is_valid(&reference).unwrap());

    input.write_all(&objects[1].1).unwrap();
    assert!(!import.wait().unwrap().success());
}
