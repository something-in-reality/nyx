//! Simulations of the use of a store.

#![expect(clippy::unwrap_used, reason = "a failure of these tests is a panic")]

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use common::{fill, some};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use store::{
    Error, Event, GarbageOptions, LocalStore, Method, PathInfo, Signatures, Store as _, StorePath,
    copy, nar, set_profile,
};

/// Checks that each valid path has its files and its references.
fn check(store: &LocalStore) {
    for path in store.paths().unwrap() {
        let PathInfo { nar_hash, nar_size, references, .. } = store.info(&path).unwrap().unwrap();
        assert_eq!(nar::hash(&store.real_path(&path)).unwrap(), (nar_hash, nar_size));
        assert!(references.iter().all(|path| store.is_valid(path).unwrap()));
    }
}

#[test]
fn garbage_is_what_no_root_needs() {
    for seed in 0..12 {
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
        let expected = store.dead_paths(options).unwrap();
        let limited = store.collect_garbage(GarbageOptions { max_freed: 1, ..options }).unwrap();
        assert!(limited.paths.len() <= 1);
        check(&store);
        let mut garbage = store.collect_garbage(options).unwrap().paths;
        garbage.extend(limited.paths);
        garbage.sort();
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
    let seed = 1;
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
    let add = |info: &PathInfo, contents: &[u8]| store.add(info, nar::of_file(contents).as_slice());
    assert!(matches!(add(&info, b"CONTENTS"), Err(Error::Contents(_))));
    assert!(matches!(add(&info, b"longer contents"), Err(Error::Contents(_) | Error::Stream(_))));
    let other = store::Hash::of(store::Algorithm::Sha256, nar::of_file(b"CONTENTS"));
    let wrong = PathInfo { nar_hash: other, ..info.clone() };
    assert!(matches!(add(&wrong, b"CONTENTS"), Err(Error::Contents(_))));
    assert!(!store.is_valid(&path).unwrap());
    add(&info, b"contents").unwrap();
    check(&store);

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
    let mut random = StdRng::seed_from_u64(1);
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
