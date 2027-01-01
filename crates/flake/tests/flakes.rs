//! Locks and evaluates flakes, whose lock files and hashes are those of Nix.

use eval::{Arena, Evaluator, Settings};
use flake::{Flakes, LocalFlake, LockFile, LockOptions, Reference};
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Duration;
use std::{
    cell::RefCell,
    collections::BTreeSet,
    error::Error,
    fs,
    path::Path,
    process::Command,
    rc::Rc,
    sync::{Arc, Mutex},
    thread,
};

use daemon::{Daemon, Server};
use store::{
    Build, DerivingPath, GarbageOptions, LocalStore, Manage as _, Missing, PathInfo, Signatures,
    Store, StorePath, WriteArchive,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Locks the flake at `reference` and returns the lock file and the attributes as JSON.
fn get(
    reference: &str,
    options: &LockOptions,
    attributes: &[&str],
) -> Result<(String, Vec<String>)> {
    let directory = tempfile::tempdir()?;
    let store = Arc::new(LocalStore::open(directory.path().join("store"))?);
    let cache = directory.path().join("cache");
    let flakes = Rc::new(Flakes::new(store.clone(), cache)?);
    let settings = Settings {
        is_pure: true,
        store: Some(store),
        sources: Some(flakes.clone()),
        ..Settings::default()
    };
    let arena = Arena::new();
    let mut evaluator = Evaluator::new(&arena, settings)?;
    let reference = Reference::parse(reference)?;
    let flake = flakes.get(&mut evaluator, &reference, options)?;
    let json = |name: &&str| {
        let value = evaluator.attribute(flake.outputs, &[name])?.expect("an attribute");
        evaluator.json(value)
    };
    let values = attributes.iter().map(json).collect::<std::result::Result<_, eval::Error>>()?;
    Ok((flake.lock.to_string(), values))
}

/// Commits `text` as the file `flake.nix` of the repository `directory`.
fn commit(directory: &Path, text: &str) -> Result<()> {
    fs::create_dir_all(directory)?;
    fs::write(directory.join("flake.nix"), text)?;
    for arguments in
        [&["init", "-q", "-b", "main"][..], &["add", "-A"], &["commit", "-q", "-m", "_"]]
    {
        let mut git = Command::new("git");
        git.arg("-C").arg(directory).args(arguments).env("GIT_CONFIG_GLOBAL", "/dev/null");
        for role in ["AUTHOR", "COMMITTER"] {
            git.env(format!("GIT_{role}_NAME"), "name");
            git.env(format!("GIT_{role}_EMAIL"), "name@example.org");
            git.env(format!("GIT_{role}_DATE"), "1700000000 +0000");
        }
        assert!(git.status()?.success());
    }
    Ok(())
}

#[test]
fn inputs_in_the_same_source_have_relative_paths() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/flake");
    let options = LockOptions { update_all: true, ..LockOptions::default() };
    let reference = format!("path:{}", directory.display());
    let (lock, values) = get(&reference, &options, &["value", "data", "names"]).unwrap();
    assert_eq!(lock, include_str!("flake/flake.lock"));
    assert_eq!(values[0], r#"[1,"data"]"#);
    assert_eq!(values[1], r#""data""#);
    assert_eq!(
        values[2],
        r#"["_type","data","inputs","lastModified","lastModifiedDate","names","narHash","outPath","outputs","sourceInfo","value"]"#
    );
}

#[test]
fn an_update_leaves_the_other_inputs() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let url = |name: &str| format!("git+file://{}", root.join(name).display());
    let input = |value: u32| format!("{{ outputs = _: {{ value = {value}; }}; }}\n");
    commit(&root.join("a"), &input(1)).unwrap();
    commit(&root.join("b"), &input(1)).unwrap();
    let flake = format!(
        r#"{{
          inputs.a.url = "{}";
          inputs.b.url = "{}";
          outputs = {{ self, a, b }}: {{
            values = [ a.value b.value ];
            source = [ a.rev a.narHash a.revCount a.lastModifiedDate ];
          }};
        }}"#,
        url("a"),
        url("b")
    );
    commit(&root.join("flake"), &flake).unwrap();
    let (lock, values) =
        get(&url("flake"), &LockOptions::default(), &["values", "source"]).unwrap();
    assert_eq!(values[0], "[1,1]");
    assert_eq!(
        values[1],
        r#"["116c847faa4736623510a4523e2eb71baf1d296e","sha256-e7JSLC7klcNsPp4iSXgHl3pRf7SoT7LyPEv9RiNgeek=",1,"20231114221320"]"#
    );
    fs::write(root.join("flake/flake.lock"), lock).unwrap();
    commit(&root.join("flake"), &flake).unwrap();

    commit(&root.join("a"), &input(2)).unwrap();
    commit(&root.join("b"), &input(2)).unwrap();
    assert_eq!(get(&url("flake"), &LockOptions::default(), &["values"]).unwrap().1, ["[1,1]"]);
    let updates = BTreeSet::from([vec!["b".to_owned()]]);
    let options = LockOptions { updates, ..LockOptions::default() };
    assert_eq!(get(&url("flake"), &options, &["values"]).unwrap().1, ["[1,2]"]);
}

#[test]
fn the_flake_in_a_directory_is_locked_and_evaluated() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    commit(&root.join("a"), "{ outputs = _: { value.b = 1; }; }").unwrap();
    let url = format!("git+file://{}", root.join("a").display());
    let text = format!("{{ inputs.a.url = \"{url}\"; outputs = {{ a, ... }}: a; }}");
    commit(&root.join("flake"), &text).unwrap();
    let changes = Arc::new(Mutex::new(Vec::new()));
    let log = changes.clone();
    let flake = LocalFlake {
        store: Arc::new(LocalStore::open(root.join("store")).unwrap()),
        builder: None,
        directory: root.join("flake"),
        ssh: None,
        log: Box::new(move |event| log.lock().unwrap().push(event.to_string())),
    };
    let lock = || fs::read_to_string(root.join("flake/flake.lock")).unwrap();
    assert_eq!(flake.json("value.b").unwrap(), "1");
    let first = lock();
    assert_eq!(flake.json("value").unwrap(), r#"{"b":1}"#);
    assert!(changes.lock().unwrap()[0].starts_with("creating lock file"));
    commit(&root.join("a"), "{ outputs = _: { value.b = 2; }; }").unwrap();
    assert_eq!((flake.json("value.b").unwrap(), lock()), ("1".to_owned(), first));
    flake.update(Some("a")).unwrap();
    assert_eq!(flake.json("value.b").unwrap(), "2");
    assert_eq!(changes.lock().unwrap().len(), 2);
    assert!(matches!(flake.json("value.c"), Err(flake::Error::MissingOutput(_))));
    assert!(matches!(flake.update(Some("c")), Err(flake::Error::MissingInput(_))));
}

/// Copies from another store, as from a binary cache.
#[derive(Debug)]
struct Cache {
    from: Arc<LocalStore>,
    to: Arc<LocalStore>,
}

impl Build for Cache {
    fn store(&self) -> &dyn Store {
        &*self.to
    }

    fn realise(&self, paths: &BTreeSet<DerivingPath>) -> store::Result<()> {
        let path = |path: &DerivingPath| match path {
            DerivingPath::Constant(path) => path.clone(),
            DerivingPath::Output { .. } => unreachable!("a source is no output"),
        };
        let paths = paths.iter().map(path).collect();
        store::copy(&*self.from, &*self.to, &paths, Signatures::Ignored, &|_| {})
    }

    fn missing(&self, _: &BTreeSet<DerivingPath>) -> store::Result<Missing> {
        unreachable!("nobody asks what is missing")
    }
}

#[test]
fn a_locked_source_is_copied_before_it_is_fetched() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    commit(&root.join("a"), "{ outputs = _: { value = 1; }; }").unwrap();
    let url = format!("git+file://{}", root.join("a").display());
    let text = format!("{{ inputs.a.url = \"{url}\"; outputs = {{ a, ... }}: a; }}");
    commit(&root.join("flake"), &text).unwrap();
    let store = |name: &str| Arc::new(LocalStore::open(root.join(name)).unwrap());
    let flake = |store: &Arc<LocalStore>, cache: Option<&Arc<LocalStore>>| LocalFlake {
        store: store.clone(),
        builder: cache.map(|from| {
            Arc::new(Cache { from: from.clone(), to: store.clone() }) as Arc<dyn Build>
        }),
        directory: root.join("flake"),
        ssh: None,
        log: Box::new(|_| {}),
    };
    let (full, empty) = (store("full"), store("empty"));
    // What the cache lacks comes from its origin.
    assert_eq!(flake(&full, Some(&empty)).json("value").unwrap(), "1");

    fs::remove_dir_all(root.join("a")).unwrap();
    assert!(flake(&store("other"), None).json("value").is_err());
    assert_eq!(flake(&store("new"), Some(&full)).json("value").unwrap(), "1");
}

/// A store in which another process collects garbage after each operation.
#[derive(Debug)]
struct Collected {
    store: Box<dyn Store>,
    other: Arc<LocalStore>,
}

impl Collected {
    fn then_collect<T>(&self, result: store::Result<T>) -> store::Result<T> {
        self.other.collect_garbage(GarbageOptions::default())?;
        result
    }
}

impl Store for Collected {
    fn directory(&self) -> Option<&Path> {
        self.store.directory()
    }

    fn valid(&self, paths: &BTreeSet<StorePath>) -> store::Result<BTreeSet<StorePath>> {
        self.then_collect(self.store.valid(paths))
    }

    fn info(&self, path: &StorePath) -> store::Result<Option<PathInfo>> {
        self.then_collect(self.store.info(path))
    }

    fn archive(
        &self,
        path: &StorePath,
        writer: &mut (dyn std::io::Write + Send),
    ) -> store::Result<()> {
        self.then_collect(self.store.archive(path, writer))
    }

    fn add_all(
        &self,
        objects: &[PathInfo],
        signatures: Signatures,
        write: &mut WriteArchive<'_>,
    ) -> store::Result<()> {
        self.then_collect(self.store.add_all(objects, signatures, write))
    }

    fn add_root(&self, link: &Path, path: &StorePath) -> store::Result<()> {
        self.then_collect(self.store.add_root(link, path))
    }
}

/// Evaluates in a store that `open` opens, while another process collects garbage.
fn evaluate_while_collecting(open: impl Fn(&Path) -> Result<Box<dyn Store>>) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let text = r#"{ outputs = _: let
        make = name: args: derivation { inherit name args; system = "none"; builder = "/bin/sh"; };
        inner = make "inner" [ (builtins.toFile "text" "garbage") ];
    in { path = (make "outer" [ inner ]).drvPath; }; }"#;
    commit(&root.join("flake"), text)?;
    let other = Arc::new(LocalStore::open(root.join("store"))?);
    let evaluate = || -> Result<_> {
        let store = Collected { store: open(&root.join("store"))?, other: other.clone() };
        let store = Arc::new(store);
        let flake = LocalFlake {
            store: store.clone(),
            builder: None,
            directory: root.join("flake"),
            ssh: None,
            log: Box::new(|_| {}),
        };
        let json = flake.json("path")?;
        Ok((store, json.trim_matches('"').parse::<StorePath>()?))
    };
    // A daemon ends after its client.
    let wait_for_roots = |count: usize| -> Result<()> {
        while other.roots()?.len() != count {
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    };
    let (store, path) = evaluate()?;
    other.collect_garbage(GarbageOptions::default())?;
    assert_eq!(other.paths()?.len(), 4, "a source, a text and two derivations");

    // All but the source are valid before the next evaluation, and only this one needs them after it.
    let link = root.join("link");
    LocalStore::open(root.join("store"))?.add_root(&link, &path)?;
    drop(store);
    wait_for_roots(1)?;
    let (store, same) = evaluate()?;
    assert_eq!(same, path);
    fs::remove_file(&link)?;
    other.collect_garbage(GarbageOptions::default())?;
    assert_eq!(other.paths()?.len(), 4);

    drop(store);
    wait_for_roots(0)?;
    other.collect_garbage(GarbageOptions::default())?;
    assert_eq!(other.paths()?, BTreeSet::new());
    Ok(())
}

#[test]
fn what_an_evaluation_uses_stays_in_a_local_store() {
    evaluate_while_collecting(|root| Ok(Box::new(LocalStore::open(root)?))).unwrap();
}

#[test]
fn what_an_evaluation_uses_stays_in_the_store_of_a_daemon() {
    evaluate_while_collecting(|root| {
        let socket = tempfile::tempdir()?;
        let listener = UnixListener::bind(socket.path().join("socket"))?;
        let server = Server {
            root: root.to_owned(),
            settings: daemon::Settings::default(),
            sandbox: "/nonexistent".into(),
        };
        thread::spawn(move || {
            let (connection, _) = listener.accept().unwrap();
            server.serve(connection.try_clone().unwrap().into(), connection.into())
        });
        let daemon = Daemon::connect(socket.path().join("socket"), root, Box::new(|_| {}));
        Ok(Box::new(daemon?))
    })
    .unwrap();
}

#[test]
fn a_directory_in_a_repository_is_a_flake() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    commit(&root, "{ outputs = _: { }; }").unwrap();
    fs::create_dir_all(root.join("a b/inner")).unwrap();
    let resolve = |text: &str| Reference::resolve(text, &root.join("a b"));
    assert_eq!(resolve("./inner").unwrap().to_string(), format!("git+file://{}", root.display()));
    fs::write(root.join("a b/flake.nix"), "{ outputs = _: { }; }").unwrap();
    let flake = resolve("./inner").unwrap();
    assert_eq!(flake.to_string(), format!("git+file://{}?dir=a%20b", root.display()));
    assert!(resolve("/").is_err());

    assert_eq!(flake.write_lock(&LockFile::default()).unwrap(), root.join("a b/flake.lock"));
    let git = Command::new("git").arg("-C").arg(&root).args(["ls-files", "a b"]).output().unwrap();
    assert_eq!(git.stdout, b"a b/flake.lock\n");
    let commit = Reference::parse(&format!("git+file://{}?ref=main", root.display())).unwrap();
    assert!(commit.write_lock(&LockFile::default()).is_err());
}

/// The result of `lock` is the flake with its lock file, and its sources are not fetched again.
#[test]
fn a_new_lock_file_belongs_to_the_source() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    commit(&root.join("a"), "{ outputs = _: { value = 1; }; }").unwrap();
    let text = format!(
        "{{ inputs.a.url = \"git+file://{0}/a\"; inputs.b.follows = \"a\"; outputs = {{ self, a, b }}: {{ }}; }}",
        root.display()
    );
    fs::create_dir(root.join("flake")).unwrap();
    fs::write(root.join("flake/flake.nix"), text).unwrap();
    let store = Arc::new(LocalStore::open(root.join("store")).unwrap());
    let reference = Reference::parse(&format!("path:{}/flake", root.display())).unwrap();
    let lock = || {
        // Another process, which remembers nothing.
        let flakes = Rc::new(Flakes::new(store.clone(), root.join("cache")).unwrap());
        let settings = Settings {
            store: Some(store.clone()),
            sources: Some(flakes.clone()),
            ..Settings::default()
        };
        let arena = Arena::new();
        let mut evaluator = Evaluator::new(&arena, settings).unwrap();
        let changes = RefCell::new(Vec::new());
        let log = |change: &str| changes.borrow_mut().push(change.to_owned());
        let options = LockOptions::default();
        let flake = flakes.lock(&mut evaluator, &reference, &options, &log).unwrap();
        (flake.path.clone(), flakes.sources(&flake).unwrap(), changes.into_inner())
    };
    let (path, sources, changes) = lock();
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert!(store.real_path(&path).join("flake.lock").exists());
    assert_eq!(sources.path, Some(path));
    assert_eq!(sources.inputs.keys().collect::<Vec<_>>(), ["a"]);

    // The store has the sources, so neither the repository nor its copy is needed.
    fs::rename(root.join("a"), root.join("moved")).unwrap();
    fs::rename(root.join("cache"), root.join("moved-cache")).unwrap();
    let (_, again, changes) = lock();
    assert_eq!((again, changes), (sources, Vec::new()));
}

/// Serves an archive with the file `flake.nix`, whose output is the number of the request.
#[expect(clippy::unwrap_used, reason = "a failure is a panic")]
fn serve_archives() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/a.tar", listener.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let requests = count.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let lines = BufReader::new(stream.try_clone().unwrap()).lines();
            lines.map_while(std::result::Result::ok).take_while(|line| !line.is_empty()).count();
            let text = format!("{{ outputs = _: {{ n = {}; }}; }}", requests.fetch_add(1, Relaxed));
            let mut archive = tar::Builder::new(Vec::new());
            let mut header = tar::Header::new_gnu();
            header.set_size(text.len() as u64);
            header.set_mode(0o644);
            archive.append_data(&mut header, "a/flake.nix", text.as_bytes()).unwrap();
            let archive = archive.into_inner().unwrap();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                archive.len()
            );
            stream.write_all(&[head.as_bytes(), &archive].concat()).unwrap();
        }
    });
    (url, count)
}

/// A source without a hash stays the same for the given time, and without the network for ever.
#[test]
fn sources_are_remembered() -> Result<()> {
    let (url, count) = serve_archives();
    let directory = tempfile::tempdir()?;
    let store = Arc::new(LocalStore::open(directory.path().join("store"))?);
    let reference = Reference::parse(&format!("tarball+{url}"))?;
    // Each of them is a process of its own.
    let fetch = |change: fn(Flakes) -> Flakes| {
        change(Flakes::new(store.clone(), directory.path().join("cache"))?).fetch(&reference)
    };
    let day = |flakes: Flakes| flakes.with_max_age(Duration::from_hours(24));
    assert!(matches!(fetch(Flakes::offline), Err(flake::Error::Offline(_))));
    let first = fetch(day)?;
    assert_eq!(fetch(day)?, first);
    assert_eq!(count.load(Relaxed), 1);
    let second = fetch(|flakes| flakes)?;
    assert_ne!(second, first);
    assert_eq!(count.load(Relaxed), 2);
    // The later one counts, also for those that take an old one.
    assert_eq!(fetch(day)?, second);
    assert_eq!(fetch(Flakes::offline)?, second);
    assert_eq!(count.load(Relaxed), 2);
    Ok(())
}
