//! Simulations of the use of a store.

#![expect(clippy::unwrap_used, reason = "a failure of these tests is a panic")]

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use common::{fill, some};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use store::{
    Algorithm, BinaryCache, Compression, Derivation, Error, Event, GarbageOptions, HashModulo,
    LocalStore, Manage as _, Method, NarInfo, Outputs, PathInfo, Relation, Signatures, Store as _,
    StorePath, copy, nar, set_profile,
};

/// Checks that each valid path has its files and its references. This keeps no path from garbage collection, as it opens
/// the store again.
fn check(store: &LocalStore) {
    let root = store.directory().unwrap().ancestors().nth(2).unwrap();
    let store = LocalStore::open(root).unwrap();
    for path in store.paths().unwrap() {
        let PathInfo { nar_hash, nar_size, references, .. } = store.info(&path).unwrap().unwrap();
        assert_eq!(nar::hash(&store.real_path(&path)).unwrap(), (nar_hash, nar_size));
        assert!(references.iter().all(|path| store.is_valid(path).unwrap()));
    }
}

#[test]
fn garbage_is_what_no_root_needs() {
    // Each test has other seeds and contents: a collection finds the paths in the open files of all processes, and those
    // of another test look like its own.
    for seed in 1000..1012 {
        println!("seed {seed}");
        let mut random = StdRng::seed_from_u64(seed);
        let directory = tempfile::tempdir().unwrap();
        // The paths are kept until the store that added them is closed.
        let paths = fill(&LocalStore::open(directory.path()).unwrap(), &mut random, 40);
        let store = LocalStore::open(directory.path()).unwrap();
        let roots = some(&mut random, &paths, 4);
        for (i, path) in roots.iter().enumerate() {
            store.add_root(&directory.path().join(format!("root-{i}")), path).unwrap();
        }
        fs::create_dir_all(directory.path().join("nix/store/unknown/directory")).unwrap();
        fs::write(directory.path().join("nix/store/.links/unused"), "").unwrap();

        let options = GarbageOptions {
            keep_derivations: seed % 2 == 0,
            keep_outputs: seed % 3 == 0,
            max_freed: u64::MAX,
        };
        let expected = store.dead_paths(options).unwrap().paths;
        let limited = store.collect_garbage(GarbageOptions { max_freed: 1, ..options }).unwrap();
        assert!(limited.paths.len() <= 1);
        check(&store);
        let mut garbage = store.collect_garbage(options).unwrap().paths;
        garbage.extend(limited.paths);
        let mut garbage: BTreeSet<PathBuf> =
            garbage.iter().map(|path| path.to_string().into()).collect();
        garbage.insert("/nix/store/unknown".into());
        assert_eq!(garbage, expected);
        check(&store);
        assert!(roots.iter().all(|path| store.is_valid(path).unwrap()));
        let files = fs::read_dir(directory.path().join("nix/store")).unwrap().count();
        assert_eq!(files, store.paths().unwrap().len() + 1, "only `.links` is not valid");

        for i in 0..roots.len() {
            fs::remove_file(directory.path().join(format!("root-{i}"))).unwrap();
        }
        drop(store);
        let store = LocalStore::open(directory.path()).unwrap();
        store.collect_garbage(options).unwrap();
        assert!(store.paths().unwrap().is_empty());
    }
}

#[test]
fn paths_in_use_stay_during_collection() {
    let seed = 2000;
    println!("seed {seed}");
    let directory = tempfile::tempdir().unwrap();
    let is_done = AtomicBool::new(false);
    thread::scope(|scope| {
        let users: Vec<_> = (0..4)
            .map(|user| {
                let directory = directory.path();
                scope.spawn(move || {
                    for round in 0..10 {
                        // Two users have the same paths, so they also add them at the same time.
                        let mut random = StdRng::seed_from_u64(seed + user / 2 + 10 * round);
                        let store = LocalStore::open(directory).unwrap();
                        let paths = fill(&store, &mut random, 20);
                        for path in &paths {
                            assert!(store.is_valid(path).unwrap(), "{path}");
                            assert!(store.real_path(path).exists(), "{path}");
                        }
                    }
                })
            })
            .collect();
        let collector = scope.spawn(|| {
            let store = LocalStore::open(directory.path()).unwrap();
            let mut count = 0;
            while !is_done.load(Ordering::Relaxed) {
                count += store.collect_garbage(GarbageOptions::default()).unwrap().paths.len();
            }
            count
        });
        let results: Vec<_> = users.into_iter().map(thread::ScopedJoinHandle::join).collect();
        is_done.store(true, Ordering::Relaxed);
        println!("{} paths collected meanwhile", collector.join().unwrap());
        assert!(results.iter().all(Result::is_ok));
    });
    let store = LocalStore::open(directory.path()).unwrap();
    check(&store);
    store.collect_garbage(GarbageOptions::default()).unwrap();
    assert!(store.paths().unwrap().is_empty());
}

/// A collection that runs while a path is copied keeps the references that were valid before.
#[test]
fn a_copy_keeps_its_closure_from_the_start() {
    let [from, to] = [(), ()].map(|()| tempfile::tempdir().unwrap());
    let source = LocalStore::open(from.path()).unwrap();
    let reference = source.add_text("reference", b"", BTreeSet::new()).unwrap();
    let path = source.add_text("path", b"", [reference].into()).unwrap();
    LocalStore::open(to.path()).unwrap().add_text("reference", b"", BTreeSet::new()).unwrap();

    let target = LocalStore::open(to.path()).unwrap();
    let collect = |_: Event<'_>| {
        let store = LocalStore::open(to.path()).unwrap();
        assert_eq!(store.collect_garbage(GarbageOptions::default()).unwrap().paths, []);
    };
    copy(&source, &target, &[path.clone()].into(), Signatures::Checked, &collect).unwrap();
    assert!(target.is_valid(&path).unwrap());
}

#[test]
fn a_store_knows_its_directory_by_one_path() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap().join("store");
    let link = directory.path().join("link");
    std::os::unix::fs::symlink("store", &link).unwrap();
    let path = LocalStore::open(&root).unwrap().add_text("a", b"", BTreeSet::new()).unwrap();
    for name in [&link, &link.join("../store")] {
        let store = LocalStore::open(name).unwrap();
        assert!(store.real_path(&path).starts_with(&root), "{}", name.display());
    }
}

#[test]
fn a_relative_root_becomes_absolute() {
    let directory = tempfile::tempdir_in(".").unwrap();
    let store =
        LocalStore::open(directory.path().strip_prefix(".").unwrap_or(directory.path())).unwrap();
    let path = store.add_text("text", b"", BTreeSet::new()).unwrap();
    assert!(store.real_path(&path).is_absolute());
}

#[test]
fn a_profile_has_a_generation_for_each_change() {
    let directory = tempfile::tempdir().unwrap();
    let store = LocalStore::open(directory.path()).unwrap();
    let paths = ["a", "b"].map(|name| store.add_text(name, b"", BTreeSet::new()).unwrap());
    let profile = directory.path().join("profiles/system");
    let links = [(0, 1), (0, 1), (1, 2), (0, 3)];
    for (path, number) in links {
        set_profile(&store, &profile, &paths[path]).unwrap();
        let generation = fs::read_link(&profile).unwrap();
        assert_eq!(generation.to_str().unwrap(), format!("system-{number}-link"));
        let target = fs::read_link(profile.with_file_name(generation)).unwrap();
        assert_eq!(target.to_str().unwrap(), paths[path].to_string());
    }
    let missing = "/nix/store/00000000000000000000000000000000-a".parse().unwrap();
    set_profile(&store, &profile, &missing).unwrap_err();
    assert_eq!(fs::read_link(&profile).unwrap().to_str().unwrap(), "system-3-link");
    // It has neither a fourth generation nor the file of the lock.
    assert_eq!(fs::read_dir(directory.path().join("profiles")).unwrap().count(), 4);
}

#[test]
fn what_is_added_is_checked() {
    let directory = tempfile::tempdir().unwrap();
    let store = LocalStore::open(directory.path()).unwrap();
    let path = store.add_text("a", b"contents", BTreeSet::new()).unwrap();
    let info = store.info(&path).unwrap().unwrap();
    assert_eq!(store.find(path.hash_part()).unwrap(), Some(path.clone()));
    assert_eq!(store.find(&"0".repeat(32)).unwrap(), None);
    drop(store);

    let directory = tempfile::tempdir().unwrap();
    let store = LocalStore::open(directory.path()).unwrap();
    let add = |info: &PathInfo, contents: &[u8]| {
        store.add(info, Signatures::Checked, nar::of_file(contents).as_slice())
    };
    assert!(matches!(add(&info, b"CONTENTS"), Err(Error::Contents(_))));
    assert!(matches!(add(&info, b"longer contents"), Err(Error::Contents(_) | Error::Stream(_))));
    let other = store::Hash::of(Algorithm::Sha256, nar::of_file(b"CONTENTS"));
    let wrong = PathInfo { nar_hash: other, ..info.clone() };
    assert!(matches!(add(&wrong, b"CONTENTS"), Err(Error::Contents(_))));
    assert!(!store.is_valid(&path).unwrap());
    add(&info, b"contents").unwrap();
    check(&store);
    // Also a path that is valid.
    for path in [&path, &"/nix/store/00000000000000000000000000000000-a".parse().unwrap()] {
        let unsigned = PathInfo { path: path.clone(), content_address: None, ..info.clone() };
        assert!(matches!(add(&unsigned, b"contents"), Err(Error::Untrusted(_))));
    }

    let unknown = PathInfo::from_contents(
        "b",
        info.content_address.unwrap(),
        BTreeSet::from(["/nix/store/00000000000000000000000000000000-c".parse().unwrap()]),
        (info.nar_hash, info.nar_size),
    )
    .unwrap();
    assert!(matches!(add(&unknown, b"contents"), Err(Error::NotValid(_))));
    assert!(!store.is_valid(&unknown.path).unwrap());
}

#[test]
fn files_are_added_with_a_filter() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source");
    fs::create_dir_all(source.join("kept")).unwrap();
    fs::write(source.join("kept/file"), vec![0; 1 << 20]).unwrap();
    fs::write(source.join("left out"), "").unwrap();
    let store = LocalStore::open(directory.path()).unwrap();
    let filter = |path: &Path| !path.ends_with("left out");
    let path = store.add_files("source", &source, Method::Nar, &filter).unwrap();
    assert_eq!(store.add_files("source", &source, Method::Nar, &filter).unwrap(), path);
    let files = fs::read_dir(store.real_path(&path)).unwrap();
    let names: Vec<_> = files.map(|entry| entry.unwrap().file_name()).collect();
    assert_eq!(names, ["kept"]);
    check(&store);

    let file = store.add_files("file", &source.join("kept/file"), Method::Flat, &filter).unwrap();
    assert!(store.info(&file).unwrap().unwrap().is_trusted(&[]));
    assert!(store.add_files("directory", &source, Method::Flat, &filter).is_err());
}

#[test]
fn copies_have_their_closure_and_their_signatures() {
    let directory = tempfile::tempdir().unwrap();
    let [from, to] =
        ["from", "to"].map(|name| LocalStore::open(directory.path().join(name)).unwrap());
    let mut random = StdRng::seed_from_u64(3000);
    let paths = fill(&from, &mut random, 40);
    for path in &paths {
        let paths = BTreeSet::from([path.clone()]);
        let closure = from.closure(&paths).unwrap();
        for (i, info) in closure.iter().enumerate() {
            let earlier = &closure[..=i];
            let is_earlier = |path: &StorePath| earlier.iter().any(|info| info.path == *path);
            assert!(info.references.iter().all(is_earlier));
        }
        let is_trusted =
            closure.iter().all(|info| info.is_trusted(&[]) || to.is_valid(&info.path).unwrap());
        assert_eq!(copy(&from, &to, &paths, Signatures::Checked, &|_| {}).is_ok(), is_trusted);
        copy(&from, &to, &paths, Signatures::Ignored, &|_| {}).unwrap();
        for info in closure {
            let expected = PathInfo { is_built_here: false, ..info };
            assert_eq!(to.info(&expected.path).unwrap(), Some(expected));
        }
    }
    check(&to);
}

/// Serves the files in `directory` over HTTP until `fails` says that a request does.
fn serve(directory: &Path, fails: impl Fn(&str) -> bool + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let directory = directory.to_owned();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let name = line.split(' ').nth(1).unwrap().trim_start_matches('/').to_owned();
            let (status, contents) = match fs::read(directory.join(&name)) {
                _ if fails(&name) => ("503 Service Unavailable", Vec::new()),
                Ok(contents) => ("200 OK", contents),
                Err(_) => ("404 Not Found", Vec::new()),
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                contents.len()
            );
            // The client may leave.
            let _ = stream.write_all(&[head.as_bytes(), &contents].concat());
        }
    });
    url
}

/// Writes the closure of `path` as a binary cache without compression.
fn write_cache(store: &LocalStore, path: &StorePath, directory: &Path) {
    for info in store.closure(&[path.clone()].into()).unwrap() {
        let mut archive = Vec::new();
        store.archive(&info.path, &mut archive).unwrap();
        let hash = info.path.hash_part().to_owned();
        let url = format!("{hash}.nar");
        fs::write(directory.join(&url), archive).unwrap();
        let compression = Compression::None;
        let info = NarInfo { info, url, compression, file_hash: None, file_size: None };
        fs::write(directory.join(format!("{hash}.narinfo")), info.to_string()).unwrap();
    }
}

#[test]
fn a_cache_that_fails() {
    let directory = tempfile::tempdir().unwrap();
    let from = LocalStore::open(directory.path().join("from")).unwrap();
    let reference = from.add_text("reference", b"", BTreeSet::new()).unwrap();
    let path = from.add_text("path", b"", [reference.clone()].into()).unwrap();
    let other = from.add_text("other", b"", BTreeSet::new()).unwrap();
    let files = directory.path().join("files");
    fs::create_dir(&files).unwrap();
    write_cache(&from, &path, &files);
    write_cache(&from, &other, &files);
    let wanted = BTreeSet::from([path.clone(), other.clone()]);
    let substitute = |name: &str, cache: BinaryCache| {
        let to = LocalStore::open(directory.path().join(name)).unwrap();
        let messages = Mutex::new(Vec::new());
        let log = |event: Event<'_>| {
            if let Event::Message(message) = event {
                messages.lock().unwrap().push(message.to_owned());
            }
        };
        let missing = to.substitute(&[cache], wanted.clone(), &log);
        check(&to);
        (missing, messages.into_inner().unwrap())
    };

    // One failure is followed by another attempt.
    let failures = AtomicUsize::new(0);
    let url = serve(&files, move |_| failures.fetch_add(1, Ordering::Relaxed).is_multiple_of(3));
    let (missing, messages) = substitute("again", BinaryCache::new(&url));
    assert!(missing.unwrap().is_empty() && messages.is_empty());

    let url = serve(&files, |_| true);
    substitute("down", BinaryCache::new(&url)).0.unwrap_err();
    let (missing, messages) = substitute("down", BinaryCache::new(&url).optional());
    assert_eq!(missing.unwrap(), wanted);
    assert!(messages.len() == 1 && messages[0].contains("503"), "{messages:?}");

    // Without one archive, what needs it is missing, and nothing else.
    let archive = format!("{}.nar", reference.hash_part());
    let url = serve(&files, move |name| name == archive);
    let (missing, messages) = substitute("partial", BinaryCache::new(&url).optional());
    assert_eq!(missing.unwrap(), BTreeSet::from([path]));
    assert!(messages.len() == 1 && messages[0].contains(&*reference.to_string()), "{messages:?}");
}

#[test]
fn certain_paths_are_deleted() {
    let directory = tempfile::tempdir().unwrap();
    let store = LocalStore::open(directory.path()).unwrap();
    let reference = store.add_text("reference", b"deleted", BTreeSet::new()).unwrap();
    let path = store.add_text("path", b"deleted", [reference.clone()].into()).unwrap();
    let kept = store.add_text("kept", b"deleted", BTreeSet::new()).unwrap();
    store.add_root(&directory.path().join("root"), &kept).unwrap();
    let delete = |paths: &[&StorePath]| store.delete(&paths.iter().copied().cloned().collect());
    for refused in [&reference, &kept] {
        assert!(matches!(delete(&[refused]), Err(Error::InUse(path)) if path == *refused));
    }
    let other = LocalStore::open(directory.path()).unwrap();
    other.add_temp_root(&path).unwrap();
    assert!(matches!(delete(&[&path]), Err(Error::InUse(_))));
    drop(other);
    // A process that another test starts has the file with the temporary roots open until it runs its program.
    let mut garbage = delete(&[&reference, &path]);
    for _ in 0..100 {
        if garbage.is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
        garbage = delete(&[&reference, &path]);
    }
    let garbage = garbage.unwrap();
    assert_eq!(garbage.paths, [path, reference]);
    assert_eq!(store.paths().unwrap(), [kept].into());
    check(&store);
}

#[test]
fn contents_give_the_paths_of_files() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source");
    fs::write(&source, "contents").unwrap();
    let [files, contents] = ["files", "contents"].map(|name| directory.path().join(name));
    let [files, contents] = [files, contents].map(|root| LocalStore::open(root).unwrap());
    let mut archive = Vec::new();
    nar::dump(&source, &mut archive).unwrap();
    for (method, bytes) in [(Method::Nar, &*archive), (Method::Flat, b"contents")] {
        let path = files.add_files("source", &source, method, &|_| true).unwrap();
        let method = (method, Algorithm::Sha256);
        let info = contents.add_contents("source", method, BTreeSet::new(), bytes).unwrap();
        assert_eq!(info.path, path);
        assert_eq!(contents.info(&path).unwrap(), files.info(&path).unwrap());
    }
    let text = files.add_text("text", b"contents", BTreeSet::new()).unwrap();
    let method = (Method::Text, Algorithm::Sha256);
    let info = contents.add_contents("text", method, BTreeSet::new(), &b"contents"[..]).unwrap();
    assert_eq!(info.path, text);
    let broken =
        contents.add_contents("a", (Method::Nar, Algorithm::Sha1), BTreeSet::new(), &b"x"[..]);
    broken.unwrap_err();
    check(&contents);
    let names = fs::read_dir(directory.path().join("contents/nix/store")).unwrap();
    assert_eq!(names.count(), 4, "three paths and `.links`");
}

/// A loss of power can leave a derivation whose file is empty, as it is valid before it is on the disk.
#[test]
fn a_damaged_derivation_says_what_to_do() {
    let directory = tempfile::tempdir().unwrap();
    let store = LocalStore::open(directory.path()).unwrap();
    let mut derivation = Derivation::parse(
        "damaged",
        br#"Derive([],[],[],"x86_64-linux","/bin/sh",["-c","echo a"],[])"#,
    )
    .unwrap();
    let paths = HashModulo::default().output_paths(&derivation, ["out"], |_| unreachable!());
    derivation.set_outputs(Outputs::InputAddressed(paths.unwrap())).unwrap();
    let path = store.add_derivation(&derivation).unwrap();
    let file = store.real_path(&path);
    let contents = fs::read_to_string(&file).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    // The last one is a derivation, but another one.
    for damaged in
        ["", &"\0".repeat(contents.len()), &contents[..100], &contents.replace("echo a", "echo b")]
    {
        fs::write(&file, damaged).unwrap();
        let error = store.derivation(&path).unwrap_err().to_string();
        assert!(
            error.contains(&path.to_string()) && error.contains("nix-store --delete"),
            "{error}"
        );
    }
    drop(store);
    let store = LocalStore::open(directory.path()).unwrap();
    store.delete(&[path.clone()].into()).unwrap();
    assert_eq!(store.add_derivation(&derivation).unwrap(), path);
    assert_eq!(store.derivation(&path).unwrap(), derivation);
}

/// A user who may not write to the store reads its database, whether or not another process has it
/// open.
#[test]
fn a_store_that_nobody_has_open_can_be_read() {
    let directory = tempfile::tempdir().unwrap();
    let path = {
        let store = LocalStore::open(directory.path()).unwrap();
        store.add_text("a", b"", BTreeSet::new()).unwrap()
    };
    let database = directory.path().join("nix/var/nix/db");
    let set_mode = |mode| fs::set_permissions(&database, fs::Permissions::from_mode(mode)).unwrap();
    let log = || fs::metadata(database.join("db.sqlite-wal")).map(|log| log.len());
    set_mode(0o555);
    let paths = LocalStore::open_read_only(directory.path()).and_then(|store| store.paths());
    set_mode(0o755);
    assert_eq!(paths.unwrap(), [path].into());
    assert_eq!(log().unwrap(), 0, "the log of the database takes no space");
}

#[test]
fn registrations_make_files_valid() {
    let directory = tempfile::tempdir().unwrap();
    let from = LocalStore::open(directory.path().join("from")).unwrap();
    fill(&from, &mut StdRng::seed_from_u64(4000), 40);
    let to = LocalStore::open(directory.path().join("to")).unwrap();
    let paths = from.paths().unwrap();
    let mut registration = String::new();
    for path in &paths {
        fs::copy(from.real_path(path), to.real_path(path)).unwrap();
        let info = from.info(path).unwrap().unwrap();
        let deriver = info.deriver.map_or_default(|path| path.to_string());
        let count = info.references.len().to_string();
        let (hash, size) = (info.nar_hash.to_string(), info.nar_size.to_string());
        let lines = [path.to_string(), hash, size, deriver, count];
        registration.extend(lines.iter().map(|line| format!("{line}\n")));
        registration.extend(info.references.iter().map(|path| format!("{path}\n")));
    }
    // One that ends too early changes nothing.
    let last = registration.trim_end().rfind('\n').unwrap();
    assert!(matches!(to.load(&registration.as_bytes()[..=last]), Err(Error::Registration(_))));
    assert_eq!(to.paths().unwrap(), BTreeSet::new());
    // Nor is a path valid without its files.
    let empty = LocalStore::open(directory.path().join("empty")).unwrap();
    empty.load(registration.as_bytes()).unwrap_err();
    assert_eq!(empty.paths().unwrap(), BTreeSet::new());
    to.load(registration.as_bytes()).unwrap();
    assert_eq!(to.paths().unwrap(), paths);
    check(&to);
    for path in &paths {
        let (loaded, info) = (to.info(path).unwrap().unwrap(), from.info(path).unwrap().unwrap());
        assert_eq!((loaded.references, loaded.deriver), (info.references, info.deriver));
        let related = |store: &LocalStore| store.related(path, Relation::Derivation).unwrap();
        assert_eq!(related(&to), related(&from));
    }
}
