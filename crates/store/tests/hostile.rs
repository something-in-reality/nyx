//! Files that somebody changes while the store reads, changes or removes them.

#![expect(clippy::unwrap_used, reason = "a failure of these tests is a panic")]

use std::collections::BTreeSet;
use std::fs::{self, File, Permissions};
use std::io::{self, Write as _};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rustix::fs::{CWD, Mode, OFlags, RenameFlags, mkdirat, openat, renameat_with};
use store::{
    Algorithm, Derivation, Error, GarbageOptions, Hash, HashModulo, LocalStore, Manage as _,
    Outputs, PathInfo, Signatures, Store as _, StorePath, canonicalize, nar,
};
use tempfile::TempDir;

const SECRET: &[u8] = b"what only its owner may read";

/// A tree in which somebody replaces directories and files by links to those of `outside`, and back.
struct Hostile {
    directory: TempDir,
    outside: PathBuf,
}

impl Hostile {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let outside = directory.path().canonicalize().unwrap().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("file"), SECRET).unwrap();
        fs::set_permissions(outside.join("file"), Permissions::from_mode(0o600)).unwrap();
        Self { directory, outside }
    }

    /// Creates the tree `name`.
    fn tree(&self, name: &str) -> PathBuf {
        let tree = self.directory.path().join(name);
        fs::create_dir(&tree).unwrap();
        for index in 0..8 {
            let inner = tree.join(format!("directory-{index}"));
            fs::create_dir(&inner).unwrap();
            fs::write(inner.join("file"), "public").unwrap();
            fs::write(tree.join(format!("file-{index}")), "public").unwrap();
        }
        tree
    }

    /// Calls `operation` for trees while they change, for some time.
    fn attack(&self, mut operation: impl FnMut(&Path)) {
        let start = Instant::now();
        let mut count = 0;
        while start.elapsed() < Duration::from_secs(4) {
            count += 1;
            let tree = self.tree(&format!("tree-{count}"));
            let links = self.directory.path().join(format!("links-{count}"));
            fs::create_dir(&links).unwrap();
            for index in 0..8 {
                symlink(&self.outside, links.join(format!("directory-{index}"))).unwrap();
                symlink(self.outside.join("file"), links.join(format!("file-{index}"))).unwrap();
            }
            let is_done = AtomicBool::new(false);
            thread::scope(|scope| {
                scope.spawn(|| {
                    while !is_done.load(Ordering::Relaxed) {
                        for entry in fs::read_dir(&links).unwrap() {
                            let link = entry.unwrap().path();
                            let object = tree.join(link.file_name().unwrap());
                            let _ = renameat_with(CWD, &link, CWD, &object, RenameFlags::EXCHANGE);
                        }
                    }
                });
                // Also after a failure.
                let _end = End(&is_done);
                operation(&tree);
            });
        }
        println!("{count} trees");
    }
}

/// Sets the flag when it is dropped.
struct End<'a>(&'a AtomicBool);

impl Drop for End<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[test]
fn an_archive_has_only_what_is_in_the_tree() {
    let hostile = Hostile::new();
    hostile.attack(|tree| {
        for _ in 0..20 {
            let mut archive = Vec::new();
            // It fails if something changes at the wrong moment.
            let _ = nar::dump(tree, &mut archive);
            assert!(
                !archive.windows(SECRET.len()).any(|part| part == SECRET),
                "a link was followed"
            );
        }
    });
}

/// Changes the metadata of a tree, or removes it, while its one directory is a link outside every other moment.
fn keeps_what_is_outside(operation: impl Fn(&Path)) {
    let hostile = Hostile::new();
    let state = || {
        let metadata = hostile.outside.metadata().unwrap();
        (metadata.mode(), metadata.mtime())
    };
    let before = state();
    let (tree, link) = ["tree", "link"].map(|name| hostile.directory.path().join(name)).into();
    symlink(&hostile.outside, &link).unwrap();
    let is_done = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            while !is_done.load(Ordering::Relaxed) {
                let _ = renameat_with(CWD, &link, CWD, tree.join("inner"), RenameFlags::EXCHANGE);
            }
        });
        let _end = End(&is_done);
        let start = Instant::now();
        let mut inner_directory: Option<File> = None;
        while start.elapsed() < Duration::from_secs(4) {
            let _ = fs::set_permissions(&tree, Permissions::from_mode(0o755));
            if let Some(directory) = &inner_directory {
                directory.set_permissions(Permissions::from_mode(0o755)).unwrap();
            }
            for inner in [tree.join("inner"), link.clone()] {
                // One of them is the link.
                let _ = fs::create_dir_all(&tree);
                if inner.symlink_metadata().is_err() {
                    let _ = fs::create_dir(&inner);
                    let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW;
                    inner_directory =
                        openat(CWD, &inner, flags, Mode::empty()).ok().map(File::from);
                }
            }
            operation(&tree);
            assert_eq!(state(), before, "a link was followed");
            assert_eq!(fs::read(hostile.outside.join("file")).unwrap(), SECRET);
        }
    });
}

#[test]
fn changing_metadata_follows_no_link() {
    // It closes each directory before it reads the entries, so only the object itself can be replaced.
    keeps_what_is_outside(|tree| {
        let _ = canonicalize(&tree.join("inner"));
    });
}

#[test]
fn removing_follows_no_link() {
    keeps_what_is_outside(|tree| {
        let _ = store::remove(tree);
    });
}

/// Creates directories that are nested so often that their path is longer than the system allows.
fn nest(directory: &Path, depth: usize) {
    let flags = OFlags::DIRECTORY | OFlags::RDONLY;
    let mut current = openat(CWD, directory, flags, Mode::empty()).unwrap();
    for _ in 0..depth {
        mkdirat(&current, "nested", Mode::from_raw_mode(0o755)).unwrap();
        current = openat(&current, "nested", flags, Mode::empty()).unwrap();
    }
    let file =
        openat(&current, "file", OFlags::CREATE | OFlags::WRONLY, Mode::from_raw_mode(0o644));
    File::from(file.unwrap()).write_all(b"deep").unwrap();
}

#[test]
fn a_deep_tree_does_not_end_a_collection() {
    let directory = tempfile::tempdir().unwrap();
    let store = LocalStore::open(directory.path()).unwrap();
    let unused = store.add_text("unused", b"", BTreeSet::new()).unwrap();
    drop(store);
    let store = LocalStore::open(directory.path()).unwrap();
    for (name, depth) in [("deep", 3_000), ("deeper", 60_000)] {
        let tree = directory.path().join("nix/store").join(name);
        fs::create_dir(&tree).unwrap();
        nest(&tree, depth);
    }
    let garbage = store.collect_garbage(GarbageOptions::default()).unwrap();
    assert_eq!(garbage.paths, [unused]);
    let left = fs::read_dir(directory.path().join("nix/store")).unwrap();
    let left: Vec<_> = left.map(|entry| entry.unwrap().file_name()).collect();
    assert_eq!(left, [".links"]);
}

fn info(path: StorePath, archive: &[u8]) -> PathInfo {
    PathInfo {
        path,
        nar_hash: Hash::of(Algorithm::Sha256, archive),
        nar_size: archive.len() as u64,
        references: BTreeSet::new(),
        deriver: None,
        signatures: Vec::new(),
        content_address: None,
        is_built_here: false,
    }
}

/// Nobody can use contents before their hash is known.
#[test]
fn contents_appear_once_they_are_complete() {
    let directory = tempfile::tempdir().unwrap();
    let store = LocalStore::open(directory.path()).unwrap();
    let archive = nar::of_file(&vec![b'a'; 1 << 18]);
    let path: StorePath = "/nix/store/00000000000000000000000000000000-object".parse().unwrap();
    let mut false_info = info(path.clone(), &archive);
    false_info.nar_hash = Hash::of(Algorithm::Sha256, b"");
    let (reader, mut writer) = io::pipe().unwrap();
    thread::scope(|scope| {
        let adding = scope.spawn(|| store.add(&false_info, Signatures::Ignored, reader));
        writer.write_all(&archive[..archive.len() - 8]).unwrap();
        thread::sleep(Duration::from_millis(300));
        assert!(!store.real_path(&path).exists(), "the contents are there before their hash");
        writer.write_all(&archive[archive.len() - 8..]).unwrap();
        drop(writer);
        assert!(matches!(adding.join().unwrap(), Err(Error::Contents(_))));
    });
    assert!(!store.is_valid(&path).unwrap());
}

fn derivation(name: &str, argument: &str, input: Option<StorePath>) -> Derivation {
    Derivation {
        name: name.to_owned(),
        outputs: Outputs::InputAddressed([].into()),
        input_derivations: input
            .into_iter()
            .map(|path| (path, ["out".to_owned()].into()))
            .collect(),
        input_sources: BTreeSet::new(),
        platform: "x86_64-linux".into(),
        builder: "/bin/sh".into(),
        arguments: vec![argument.into()],
        environment: [].into(),
    }
}

/// The path of an output follows from the inputs that are valid, and not from files that somebody has put there.
#[test]
fn false_derivations_have_no_effect() {
    let directory = tempfile::tempdir().unwrap();
    let store = LocalStore::open(directory.path()).unwrap();
    let complete = |mut it: Derivation, inputs: &[(&StorePath, &Derivation)]| {
        let read = |path: &StorePath| {
            Ok(inputs.iter().find(|(input, _)| *input == path).unwrap().1.clone())
        };
        let paths = HashModulo::default().output_paths(&it, ["out"], read).unwrap();
        it.set_outputs(Outputs::InputAddressed(paths)).unwrap();
        it
    };
    let real = complete(derivation("input", "real", None), &[]);
    let forged = complete(derivation("input", "forged", None), &[]);
    let input = real.path().unwrap();
    // It has the output that would be right if its input were `forged`.
    let user = complete(derivation("user", "", Some(input.clone())), &[(&input, &forged)]);

    fs::write(store.real_path(&input), forged.to_bytes().unwrap()).unwrap();
    assert!(store.add_derivation(&user).is_err());
    assert_eq!(store.add_derivation(&real).unwrap(), input);
    assert!(store.add_derivation(&user).is_err(), "a derivation has a false output");
}
