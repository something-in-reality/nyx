//! Uses of the daemon of the installed Nix, which has a store of its own here.
//!
//! They run on request: `cargo test -p daemon -- --ignored --nocapture`.

#![expect(clippy::unwrap_used, reason = "a failure of these tests is a panic")]

#[path = "../../../tests/cpp_nix.rs"]
mod cpp_nix;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use cpp_nix::cpp_nix;
use daemon::Daemon;
use store::{
    Build as _, Derivation, DerivingPath, Event, GarbageOptions, HashModulo, LocalStore, Log,
    Manage as _, Outputs, PathInfo, Relation, Signatures, Store, StorePath, copy,
};

fn nix_daemon(root: &Path) -> Command {
    let mut command = Command::new(cpp_nix("nix-daemon"));
    command.arg("--store").arg(root);
    command.env("NIX_CONFIG", "sandbox = false\nbuild-users-group =\nsubstituters =");
    command.env("NIX_DAEMON_SOCKET_PATH", socket(root));
    command
}

fn socket(root: &Path) -> std::path::PathBuf {
    root.join("socket")
}

/// Ends the process when it is dropped.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        self.0.kill().unwrap();
        self.0.wait().unwrap();
    }
}

/// Adds a derivation with one output, which refers to its source, and returns both paths.
fn add_derivation(store: &dyn Store, script: &str) -> (StorePath, StorePath) {
    let text = store.add_text("text", b"contents", BTreeSet::new()).unwrap();
    let source = store.add_text("source", b"text", [text].into()).unwrap();
    let mut derivation = Derivation {
        name: "output".to_owned(),
        outputs: Outputs::InputAddressed(BTreeMap::new()),
        input_derivations: BTreeMap::new(),
        input_sources: [source.clone()].into(),
        platform: format!("{}-linux", std::env::consts::ARCH).into(),
        builder: "/bin/sh".into(),
        arguments: vec!["-c".into(), script.into()],
        environment: [("source".into(), source.to_string().into())].into(),
    };
    let paths = HashModulo::default()
        .output_paths(&derivation, ["out"], |path| store.derivation(path))
        .unwrap();
    derivation.set_outputs(Outputs::InputAddressed(paths.clone())).unwrap();
    (store.add_derivation(&derivation).unwrap(), paths["out"].clone())
}

fn output(derivation: &StorePath) -> BTreeSet<DerivingPath> {
    [DerivingPath::Output { derivation: derivation.clone(), output: "out".to_owned() }].into()
}

/// A log that keeps the events as text.
fn recorder() -> (Arc<Mutex<Vec<String>>>, Log) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let log = events.clone();
    let log = move |event: Event<'_>| {
        log.lock().unwrap().push(match event {
            Event::Output(path, output) => format!("{path}: {}", String::from_utf8_lossy(output)),
            event => format!("{event:?}"),
        });
    };
    (events, Box::new(log))
}

/// Builds in the store of a daemon what is described in another store, and copies it back.
fn build_elsewhere(root: &Path, remote: &Daemon, events: &Mutex<Vec<String>>) {
    let local = LocalStore::open(root.join("local")).unwrap();
    let (derivation, path) = add_derivation(&local, "echo log; echo -n end; echo $source > $out");
    let derivations = BTreeSet::from([derivation.clone()]);
    copy(&local, remote, &derivations, Signatures::Checked, &|_| {}).unwrap();
    assert_eq!(remote.closure(&derivations).unwrap(), local.closure(&derivations).unwrap());
    assert!(!remote.is_valid(&path).unwrap());
    assert_eq!(remote.info(&path).unwrap(), None);

    remote.realise(&output(&derivation)).unwrap();
    for line in ["log", "end"] {
        assert!(events.lock().unwrap().contains(&format!("{derivation}: {line}")));
    }
    let paths = BTreeSet::from([path.clone()]);
    // The output has no signature.
    assert!(copy(remote, &local, &paths, Signatures::Checked, &|_| {}).is_err());
    copy(remote, &local, &paths, Signatures::Ignored, &|_| {}).unwrap();
    let info = remote.info(&path).unwrap().unwrap();
    assert!(info.is_built_here && info.references.len() == 1);
    assert_eq!(local.info(&path).unwrap(), Some(PathInfo { is_built_here: false, ..info }));

    // An operation that fails leaves the connection usable.
    let (failing, _) = add_derivation(remote, "echo reason; exit 3");
    let error = remote.realise(&output(&failing)).unwrap_err().to_string();
    assert!(error.contains("exit code 3") && error.contains("reason"), "{error}");
    assert!(!error.contains('\x1b'), "{error:?}");
    assert!(remote.is_valid(&failing).unwrap());
}

#[tokio::test]
#[ignore = "runs nix"]
async fn program_in_an_asynchronous_runtime() {
    let root = tempfile::tempdir().unwrap();
    let mut command = nix_daemon(&root.path().join("remote"));
    command.arg("--stdio");
    let (events, log) = recorder();
    let remote = Daemon::spawn(command, log).unwrap();
    assert_eq!(remote.directory(), None);
    build_elsewhere(root.path(), &remote, &events);
}

/// The end of the connection is not the end of an archive.
#[test]
#[ignore = "runs nix"]
fn connection_that_ends_within_an_archive() {
    let root = tempfile::tempdir().unwrap();
    let remote = root.path().join("remote");
    let all = remote_archive(&remote, None).unwrap();
    assert!(all.len() > 1 << 20);
    for sent in [all.len() / 2, all.len()] {
        let error = remote_archive(&remote, Some(sent)).unwrap_err();
        println!("{sent}: {error}");
    }
}

/// Returns the archive of a large file from a daemon that ends after it has sent `limit` bytes.
fn remote_archive(root: &Path, limit: Option<usize>) -> store::Result<Vec<u8>> {
    let daemon = nix_daemon(root);
    let nix_daemon = cpp_nix("nix-daemon");
    let mut command = Command::new("bash");
    command.envs(daemon.get_envs().filter_map(|(name, value)| Some((name, value?))));
    let send =
        limit.map_or("cat".to_owned(), |limit| format!("stdbuf --output=0 head --bytes {limit}"));
    command
        .args(["-c", &format!("exec {nix_daemon} --store \"$0\" --stdio > >({send}; kill $$)")])
        .arg(root);
    let remote = Daemon::spawn(command, Box::new(|_| {})).unwrap();
    let path = remote.add_text("large", &vec![0; 2 << 20], BTreeSet::new())?;
    let mut archive = Vec::new();
    remote.archive(&path, &mut archive)?;
    Ok(archive)
}

#[test]
#[ignore = "runs nix"]
fn socket_of_a_daemon() {
    let root = tempfile::tempdir().unwrap();
    let remote = root.path().join("remote");
    // Two processes of Nix that create a store at once can fail.
    LocalStore::open(&remote).unwrap();
    let _process = Process(nix_daemon(&remote).spawn().unwrap());
    while UnixStream::connect(socket(&remote)).is_err() {
        thread::sleep(Duration::from_millis(10));
    }
    let (events, log) = recorder();
    let daemon = Daemon::connect(socket(&remote), &remote, log).unwrap();
    build_elsewhere(root.path(), &daemon, &events);

    let (_, path) = add_derivation(&daemon, "echo log; echo -n end; echo $source > $out");
    let link = root.path().join("result");
    daemon.add_root(&link, &path).unwrap();
    assert_eq!(std::fs::read_link(link).unwrap().to_str().unwrap(), path.to_string());
    let store = LocalStore::open(&remote).unwrap();
    assert!(store.roots().unwrap().iter().any(|(root, _)| *root == path));

    let mut count = 0;
    for path in store.paths().unwrap() {
        for relation in [Relation::Reference, Relation::Deriver, Relation::Output] {
            for relation in [relation, relation.inverse()] {
                let related = daemon.related(&path, relation).unwrap();
                assert_eq!(related, store.related(&path, relation).unwrap(), "{path} {relation:?}");
                count += related.len();
            }
        }
    }
    println!("{count} related paths");
    assert!(count > 10);
}

/// An evaluation finds most of its derivations valid, and a build needs them later.
#[test]
#[ignore = "runs nix"]
fn paths_that_are_found_valid_stay_while_the_connection_is_open() {
    let root = tempfile::tempdir().unwrap();
    let connect = || {
        let mut command = nix_daemon(root.path());
        command.arg("--stdio");
        Daemon::spawn(command, Box::new(|_| {})).unwrap()
    };
    let (derivation, _) = add_derivation(&connect(), "echo > $out");
    let paths = BTreeSet::from([derivation.clone()]);

    let daemon = connect();
    assert!(daemon.is_valid(&derivation).unwrap());
    connect().collect_garbage(GarbageOptions::default()).unwrap();
    daemon.realise(&output(&derivation)).unwrap();

    drop(daemon);
    connect().collect_garbage(GarbageOptions::default()).unwrap();
    assert!(connect().valid(&paths).unwrap().is_empty());
}

#[test]
#[ignore = "runs nix"]
fn paths_that_are_added_again_or_copied_stay() {
    let root = tempfile::tempdir().unwrap();
    let connect = || {
        let mut command = nix_daemon(root.path());
        command.arg("--stdio");
        Daemon::spawn(command, Box::new(|_| {})).unwrap()
    };
    let collect = || connect().collect_garbage(GarbageOptions::default()).unwrap();
    add_derivation(&connect(), "");

    let daemon = connect();
    let (derivation, _) = add_derivation(&daemon, "");
    assert_eq!(collect().paths, [] as [StorePath; 0]);

    drop(daemon);
    let target = tempfile::tempdir().unwrap();
    let target = LocalStore::open(target.path()).unwrap();
    copy(&connect(), &target, &[derivation].into(), Signatures::Ignored, &|_| {
        assert_eq!(collect().paths, [] as [StorePath; 0]);
    })
    .unwrap();
    assert_eq!(target.paths().unwrap().len(), 3, "the derivation, its source and a text");
    assert_eq!(collect().paths.len(), 3);
}

/// Passes a connection on to the store in `root`. Each request waits for `delay`. Returns the socket, and the number of
/// requests so far.
fn slow_connection(root: &Path, delay: Duration) -> (std::path::PathBuf, Arc<AtomicUsize>) {
    let socket = root.join("slow");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut command = nix_daemon(root);
    command.arg("--stdio").stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut daemon = command.spawn().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&requests);
    thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        let (mut input, mut output) = (daemon.stdin.take().unwrap(), daemon.stdout.take().unwrap());
        // Whether the daemon has sent something since the last request.
        let has_answered = Arc::new(AtomicBool::new(true));
        let mut answers = client.try_clone().unwrap();
        let answered = Arc::clone(&has_answered);
        thread::spawn(move || {
            let mut buffer = [0; 1 << 12];
            while let Ok(length @ 1..) = output.read(&mut buffer) {
                answered.store(true, Ordering::SeqCst);
                if answers.write_all(&buffer[..length]).is_err() {
                    break;
                }
            }
        });
        let mut buffer = [0; 1 << 12];
        while let Ok(length @ 1..) = client.read(&mut buffer) {
            if has_answered.swap(false, Ordering::SeqCst) {
                count.fetch_add(1, Ordering::SeqCst);
                thread::sleep(delay);
            }
            if input.write_all(&buffer[..length]).is_err() {
                break;
            }
        }
        drop(input);
        daemon.wait().unwrap();
    });
    (socket, requests)
}

/// The number of requests does not depend on how many paths are valid at the other end.
#[test]
#[ignore = "runs nix"]
fn a_copy_over_a_slow_connection() {
    let source = tempfile::tempdir().unwrap();
    let source = LocalStore::open(source.path()).unwrap();
    let root = tempfile::tempdir().unwrap();
    let target = LocalStore::open(root.path()).unwrap();
    let mut references = BTreeSet::new();
    for number in 0..1500 {
        let name = format!("text-{number}");
        let path = source.add_text(&name, b"", BTreeSet::new()).unwrap();
        assert_eq!(target.add_text(&name, b"", BTreeSet::new()).unwrap(), path);
        references.insert(path);
    }
    let path = source.add_text("all", b"", references).unwrap();

    let (socket, requests) = slow_connection(root.path(), Duration::from_millis(20));
    let daemon = Daemon::connect(&socket, root.path(), Box::new(|_| {})).unwrap();
    let before = requests.load(Ordering::SeqCst);
    let start = Instant::now();
    copy(&source, &daemon, &[path.clone()].into(), Signatures::Ignored, &|_| {}).unwrap();
    let count = requests.load(Ordering::SeqCst) - before;
    println!("{count} requests in {:?}", start.elapsed());
    assert!(target.is_valid(&path).unwrap());
    assert!(count < 10, "{count} requests");
}

#[test]
fn programs_that_are_no_daemon() {
    for program in ["true", "yes", "/nonexistent"] {
        let result = Daemon::spawn(Command::new(program), Box::new(|_| {}));
        println!("{}", result.unwrap_err());
    }
}
