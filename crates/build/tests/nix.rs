//! Comparisons with the installed Nix, whose builds and those of this crate go to stores of their
//! own in temporary directories.
//!
//! They need a cache and take minutes, so they run on request:
//! `cargo test -p build --test nix -- --ignored --nocapture`.

#![cfg(target_os = "linux")]
#![expect(clippy::unwrap_used, reason = "a failure of these tests is a panic")]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Instant;

use build::Builder;
use bzip2::read::BzDecoder;
use common::cpp_nix::cpp_nix;
use common::{
    RESULT, Root, add_derivation, build_command, cache, options, outputs_of, shell, silent_builder,
};
use liblzma::read::XzEncoder;
use rand::rngs::StdRng;
use rand::seq::IndexedRandom as _;
use rand::{RngExt as _, SeedableRng as _};
use store::{
    Algorithm, Build as _, ContentAddress, Derivation, Event, Hash, LocalStore, Method, Outputs,
    Store as _, StorePath, nar,
};

/// The derivations of `tests/derivations.nix` that cannot be built.
const FAILING: &[&str] = &[
    "checkedClosure",
    "checkedReferences",
    "checkedRequisites",
    "checkedSize",
    "closesOutput",
    "cycle",
    "dataAsBuilder",
    "disallowed",
    "disallowedRequisite",
    "fails",
    "fixedDirectory",
    "fixedMismatch",
    "fixedProgram",
    "fixedReference",
    "graphInDirectory",
    "graphOfOther",
    "itselfDisallowed",
    "itselfNotAllowed",
    "missingBuilder",
    "missingFeature",
    "noOutput",
    "notAllowed",
    "otherSystem",
    "outputNotAllowed",
    "pipe",
    "relativeBuilder",
    "requisiteNotAllowed",
    "unknownAllowed",
    "writableDirectory",
    "writableFile",
    "writableForGroup",
];

/// Runs a program of Nix on the store at `root`, and returns its output and messages.
fn nix(root: &Path, arguments: &[&str]) -> (String, String) {
    let output = Command::new(cpp_nix(arguments[0]))
        .args(&arguments[1..])
        .args(["--store", root.to_str().unwrap()])
        .args(["--option", "sandbox-paths", &format!("/bin/sh={}", shell().display())])
        .args(["--option", "system-features", "big-parallel", "--cores", "3", "--max-jobs", "1"])
        // That of the machine would make it collect what no link keeps here.
        .args(["--option", "min-free", "0"])
        .env("NIX_CONFIG", "extra-experimental-features = nix-command flakes")
        .output()
        .unwrap();
    (String::from_utf8(output.stdout).unwrap(), String::from_utf8_lossy(&output.stderr).into())
}

/// Adds the derivations in `file` to the store at `root`, and returns their paths by name.
fn instantiate(root: &Path, file: &str) -> BTreeMap<String, StorePath> {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join(file);
    let expression = format!(
        "builtins.mapAttrs (_: value: value.drvPath) (import {} {{ }})",
        file.to_str().unwrap()
    );
    let (paths, messages) =
        nix(root, &["nix", "eval", "--impure", "--json", "--expr", &expression]);
    let paths: BTreeMap<String, String> =
        serde_json::from_str(&paths).unwrap_or_else(|_| panic!("{messages}"));
    paths.into_iter().map(|(name, path)| (name, path.parse().unwrap())).collect()
}

/// What there is to compare after building a derivation: its log, and what the store knows about
/// each of its outputs.
fn result(root: &Path, path: &StorePath) -> Vec<String> {
    let store = LocalStore::open(root).unwrap();
    let mut results = vec![log(root, path)];
    for output in store.derivation(path).unwrap().output_paths().unwrap().into_values() {
        let info = store.info(&output).unwrap();
        // The text of small files shows what differs.
        let text = fs::read(store.real_path(&output)).unwrap_or_default();
        results.push(format!("{}\n{info:#?}", String::from_utf8_lossy(&text)));
    }
    results
}

fn log(root: &Path, path: &StorePath) -> String {
    let (directory, name) = path.base_name().split_at(2);
    let file = root.join("nix/var/log/nix/drvs").join(directory).join(format!("{name}.bz2"));
    let mut log = Vec::new();
    BzDecoder::new(File::open(file).unwrap()).read_to_end(&mut log).unwrap();
    String::from_utf8_lossy(&log).into()
}

/// The lines in which two texts differ.
fn difference(expected: &str, actual: &str) -> String {
    let (expected_lines, actual_lines): (Vec<_>, Vec<_>) =
        (expected.lines().collect(), actual.lines().collect());
    let only = |lines: &[&str], others: &[&str], sign| {
        lines
            .iter()
            .filter(|line| !others.contains(line))
            .fold(String::new(), |text, line| format!("{text}{sign} {line}\n"))
    };
    only(&expected_lines, &actual_lines, '-') + &only(&actual_lines, &expected_lines, '+')
}

/// Builds all derivations of `tests/derivations.nix` with both, and returns the names of those with
/// different results.
fn compare_derivations(is_root: bool) -> BTreeSet<String> {
    let (theirs, ours) = (Root::new(), Root::new());
    let paths = instantiate(theirs.path(), "derivations.nix");
    assert_eq!(paths, instantiate(ours.path(), "derivations.nix"));
    // An error of Nix itself ends all builds of a process.
    let messages = paths
        .values()
        .map(|path| nix(theirs.path(), &["nix", "build", "--no-link", &format!("{path}^*")]).1);
    let messages: Vec<_> = messages.collect();

    let all: Vec<_> = paths.values().cloned().collect();
    let output = build_command(ours.path(), &all, is_root).env("TEST_CACHE", "1").output().unwrap();
    let output = String::from_utf8_lossy(&output.stdout).into_owned();
    let results: Vec<_> = output.lines().filter_map(|line| line.strip_prefix(RESULT)).collect();
    assert_eq!(results.len(), paths.len(), "{output}");

    let store = LocalStore::open(theirs.path()).unwrap();
    let mut different = BTreeSet::new();
    for (((name, path), actual), messages) in paths.iter().zip(results).zip(messages) {
        println!("{name}: {actual}");
        let outputs = store.derivation(path).unwrap();
        let mut outputs = outputs.output_paths().unwrap().into_values();
        let is_built = outputs.all(|path| store.is_valid(&path).unwrap());
        if is_built == FAILING.contains(&name.as_str()) || is_built != (actual == "built") {
            println!("built by Nix: {is_built}, {messages}");
            different.insert(name.clone());
        } else if is_built {
            for (expected, actual) in
                result(theirs.path(), path).iter().zip(&result(ours.path(), path))
            {
                if expected != actual {
                    println!("{}", difference(expected, actual));
                    different.insert(name.clone());
                }
            }
        }
    }
    println!("{} derivations compared, {} differ", paths.len(), different.len());
    different
}

#[test]
#[ignore = "runs nix"]
fn derivations() {
    assert_eq!(compare_derivations(false), BTreeSet::new());
}

#[test]
#[ignore = "runs nix and needs subordinate ids"]
fn derivations_as_root() {
    // These show the ids of users and the owners of files, and Nix does not run as root here.
    assert_eq!(compare_derivations(true), ["files", "process"].map(str::to_owned).into());
}

/// Builds packages again that the cache has, with inputs from the cache, and compares them.
#[test]
#[ignore = "builds packages for minutes"]
fn packages() {
    let root = Root::new();
    let selected = std::env::var("PACKAGES").ok();
    let is_selected =
        |name: &str| selected.as_ref().is_none_or(|s| s.split(' ').any(|s| s == name));
    let packages = instantiate(root.path(), "packages.nix");
    let packages: Vec<_> = packages.into_iter().filter(|(name, _)| is_selected(name)).collect();
    let next = AtomicUsize::new(0);
    let failures = AtomicUsize::new(0);
    let build = || {
        let store = Arc::new(LocalStore::open(root.path()).unwrap());
        let mut options = options();
        options.caches.push(cache());
        let refuse = |event: Event<'_>| assert!(!matches!(event, Event::Building(_)), "{event:?}");
        let copier = Builder::new(store.clone(), options.clone(), Box::new(refuse));
        let builder = silent_builder(&store, options);
        while let Some((name, path)) = packages.get(next.fetch_add(1, Ordering::Relaxed)) {
            copier.realise(&outputs_of(&store, path)).unwrap();
            let start = Instant::now();
            let result = builder.check(path);
            println!("{name}: {result:?}, {:?}", start.elapsed());
            if result.is_err() {
                failures.fetch_add(1, Ordering::Relaxed);
                println!("{}", log(root.path(), path));
            }
        }
    };
    thread::scope(|scope| {
        scope.spawn(build);
        scope.spawn(build);
    });
    println!("{} packages compared, {failures:?} differ", packages.len());
    assert_eq!(failures.into_inner(), 0);
}

/// Fills `directory` with files, links and directories that have few different names.
fn fill(random: &mut StdRng, directory: &Path, packages: &[StorePath], depth: usize) {
    const NAMES: &[&str] = &["a", "b", "c", "info", "dir", "log", "share"];
    fs::create_dir(directory).unwrap();
    for name in NAMES {
        let path = directory.join(name);
        match random.random_range(0..14) {
            0..3 if depth < 3 => fill(random, &path, packages, depth + 1),
            3 => fs::write(path, name).unwrap(),
            4 => symlink(NAMES.choose(random).unwrap(), path).unwrap(),
            5 if !packages.is_empty() => {
                let target = packages.choose(random).unwrap().to_string();
                let target = Path::new(&target).join(NAMES.choose(random).unwrap());
                symlink(target, path).unwrap();
            }
            _ => {}
        }
    }
    if depth == 0 && random.random_bool(0.4) {
        let support = directory.join("nix-support");
        fs::create_dir(&support).unwrap();
        let count = random.random_range(0..=packages.len().min(2));
        let propagated: Vec<_> = packages.sample(random, count).map(ToString::to_string).collect();
        fs::write(support.join("propagated-user-env-packages"), propagated.join(" ")).unwrap();
        fs::write(directory.join("propagated-build-inputs"), "").unwrap();
    }
}

#[test]
#[ignore = "runs nix"]
fn environments() {
    let seed = std::env::var("SEED").map_or_else(|_| rand::random(), |seed| seed.parse().unwrap());
    println!("SEED={seed}");
    let random = &mut StdRng::seed_from_u64(seed);
    let (theirs, ours) = (Root::new(), Root::new());
    let mut failures = 0;
    let mut different = 0;
    let count = 200;
    for case in 0..count {
        let stores = [&theirs, &ours].map(|root| Arc::new(LocalStore::open(root.path()).unwrap()));
        let mut packages = Vec::new();
        let mut list = Vec::new();
        for _ in 0..random.random_range(1..5) {
            let directory = tempfile::tempdir().unwrap();
            let source = directory.path().join("package");
            fill(random, &source, &packages, 0);
            for store in &stores {
                let all = |_: &Path| true;
                packages.push(store.add_files("package", &source, Method::Nar, &all).unwrap());
            }
            packages.dedup();
        }
        for package in &packages {
            let is_active = random.random_bool(0.9);
            let priority = random.random_range(4..8);
            list.push(format!("{is_active} {priority} 1 {package}"));
        }
        let inputs: BTreeSet<_> = packages.iter().cloned().collect();
        let environment = [("derivations", list.join(" ")), ("manifest", packages[0].to_string())];
        let [path, _] = stores.each_ref().map(|store| {
            add_derivation(store, "builtin:buildenv", &[], &environment, inputs.clone())
        });
        let (_, messages) = nix(theirs.path(), &["nix-store", "--realise", &path.to_string()]);
        let result = silent_builder(&stores[1], options()).realise(&outputs_of(&stores[1], &path));
        let output = stores[0].derivation(&path).unwrap().output_paths().unwrap()["out"].clone();
        let infos = stores.each_ref().map(|store| store.info(&output).unwrap());
        failures += usize::from(infos[0].is_none());
        if infos[0] != infos[1] {
            different += 1;
            println!(
                "case {case}: {list:#?}\nNix: {messages}\n{result:?} {}",
                log(ours.path(), &path)
            );
            for package in &packages {
                let root = ours.path().to_str().unwrap();
                let find = Command::new("find")
                    .args([&format!("{root}{package}"), "-printf", "%y %P -> %l\n"])
                    .output()
                    .unwrap();
                println!("{package} {}", String::from_utf8_lossy(&find.stdout));
            }
            for root in [&theirs, &ours] {
                let root = root.path().to_str().unwrap();
                let find = Command::new("find")
                    .args([&format!("{root}{output}"), "-printf", "%P -> %l\n"])
                    .output()
                    .unwrap();
                println!("{}", String::from_utf8_lossy(&find.stdout));
            }
            assert!(different < 3);
        }
    }
    println!("{count} environments compared, of which {failures} fail; {different} differ");
    assert_eq!(different, 0);
}

/// Answers requests for files with their contents, until the process ends. Returns the address.
fn serve(files: BTreeMap<&'static str, Vec<u8>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        for connection in listener.incoming() {
            let mut connection = connection.unwrap();
            let lines = BufReader::new(&connection).lines().map_while(Result::ok);
            let head: Vec<_> = lines.take_while(|line| !line.is_empty()).collect();
            let name = head[0].split(' ').nth(1).unwrap();
            let (status, body) =
                files.get(name).map_or(("404 Not Found", &[][..]), |file| ("200 OK", file));
            write!(
                connection,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            connection.write_all(body).unwrap();
        }
    });
    address
}

#[test]
#[ignore = "runs nix"]
fn downloads() {
    let directory = tempfile::tempdir().unwrap();
    let tree = directory.path().join("tree");
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("file"), "contents").unwrap();
    symlink("file", tree.join("link")).unwrap();
    let program = directory.path().join("program");
    fs::write(&program, "contents").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let archive = |path: &Path| {
        let mut archive = Vec::new();
        nar::dump(path, &mut archive).unwrap();
        archive
    };
    let hash = |contents: &[u8]| Hash::of(Algorithm::Sha256, contents);
    let (tree, program) = (archive(&tree), archive(&program));
    let mut compressed = Vec::new();
    XzEncoder::new(tree.as_slice(), 6).read_to_end(&mut compressed).unwrap();
    let base = serve(BTreeMap::from([
        ("/file", b"contents".to_vec()),
        ("/tree.nar", tree.clone()),
        ("/tree.nar.xz", compressed),
    ]));

    let cases = [
        ("file", "/file", "", Method::Flat, hash(b"contents"), true),
        ("program", "/file", "executable", Method::Nar, hash(&program), true),
        ("tree", "/tree.nar", "unpack", Method::Nar, hash(&tree), true),
        ("compressed", "/tree.nar.xz", "unpack", Method::Nar, hash(&tree), true),
        ("archive", "/tree.nar", "", Method::Flat, hash(&tree), true),
        ("mismatch", "/file", "", Method::Flat, hash(b"other"), false),
        ("missing", "/missing", "", Method::Flat, hash(b"missing"), false),
        ("malformed", "/file", "unpack", Method::Nar, hash(b"malformed"), false),
    ];
    let (theirs, ours) = (Root::new(), Root::new());
    for (name, file, attribute, method, hash, is_built) in cases {
        let address = ContentAddress { method, hash };
        let mut derivation = Derivation {
            name: name.to_owned(),
            outputs: Outputs::Fixed(address),
            input_derivations: BTreeMap::new(),
            input_sources: BTreeSet::new(),
            platform: "builtin".into(),
            builder: "builtin:fetchurl".into(),
            arguments: Vec::new(),
            environment: BTreeMap::from([("url".into(), format!("{base}{file}").into())]),
        };
        let output = derivation.output_paths().unwrap()["out"].clone();
        derivation.environment.insert("out".into(), output.to_string().into());
        if !attribute.is_empty() {
            derivation.environment.insert(attribute.into(), "1".into());
        }
        let [(their_store, path), (our_store, _)] = [&theirs, &ours].map(|root| {
            let store = Arc::new(LocalStore::open(root.path()).unwrap());
            let path = store.add_derivation(&derivation).unwrap();
            (store, path)
        });
        let (_, messages) = nix(theirs.path(), &["nix-store", "--realise", &path.to_string()]);
        let result = silent_builder(&our_store, options()).realise(&outputs_of(&our_store, &path));
        println!("{name}: {result:?} {}", log(ours.path(), &path));
        let expected = their_store.info(&output).unwrap();
        assert_eq!(expected.is_some(), is_built, "{messages}");
        assert_eq!(our_store.info(&output).unwrap(), expected);
    }
}

/// A builtin builder writes its output to the right place, and only there, whatever the derivation says.
#[test]
#[ignore = "runs builders"]
fn the_place_of_a_fixed_output() {
    let base = serve(BTreeMap::from([("/file", b"contents".to_vec())]));
    let root = Root::new();
    let store = Arc::new(LocalStore::open(root.path()).unwrap());
    // Both are writable for the user of this process.
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    let existing = directory.path().join("existing");
    fs::write(&existing, "before").unwrap();
    let valid = store.add_text("valid", b"before", BTreeSet::new()).unwrap();
    let real = store.real_path(&valid);
    let places = [
        directory.path().join("new"),
        existing.clone(),
        PathBuf::from(valid.to_string()),
        real.clone(),
        PathBuf::from("/tmp/nyx-test-elsewhere"),
        PathBuf::from("/nix/store/nyx-test-elsewhere"),
    ];
    for (number, out) in places.iter().enumerate() {
        let hash = Hash::of(Algorithm::Sha256, b"contents");
        let derivation = Derivation {
            name: format!("file-{number}"),
            outputs: Outputs::Fixed(ContentAddress { method: Method::Flat, hash }),
            input_derivations: BTreeMap::new(),
            input_sources: BTreeSet::from([valid.clone()]),
            platform: "builtin".into(),
            builder: "builtin:fetchurl".into(),
            arguments: Vec::new(),
            environment: BTreeMap::from([
                ("url".into(), format!("{base}/file").into()),
                ("out".into(), out.to_str().unwrap().into()),
            ]),
        };
        let path = store.add_derivation(&derivation).unwrap();
        silent_builder(&store, options()).realise(&outputs_of(&store, &path)).unwrap();
        let output = derivation.output_paths().unwrap()["out"].clone();
        assert_eq!(fs::read(store.real_path(&output)).unwrap(), b"contents");
        assert!(!directory.path().join("new").exists());
        assert_eq!(fs::read(&existing).unwrap(), b"before");
        assert_eq!(fs::read(&real).unwrap(), b"before");
        assert!(!Path::new("/tmp/nyx-test-elsewhere").exists());
        assert!(!Path::new("/nix/store/nyx-test-elsewhere").exists());
    }
}
