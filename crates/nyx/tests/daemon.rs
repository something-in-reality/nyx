//! The daemon, beside that of the installed Nix, whose program is the client of both.
//!
//! These tests need the shell `comparisons` and user namespaces, so they run on request:
//! `cargo test --release --workspace --test daemon -- --ignored --nocapture`.

#![cfg(target_os = "linux")]
#![expect(clippy::unwrap_used, reason = "a failure of these tests is a panic")]

#[path = "../../../tests/cpp_nix.rs"]
mod cpp_nix;
#[path = "../../../tests/process.rs"]
mod process;

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use cpp_nix::cpp_nix;
use process::Process;
use rand::rngs::StdRng;
use rand::{RngExt as _, SeedableRng as _};
use rusqlite::{Connection, OpenFlags, types::Value};
use store::{LocalStore, Manage as _, Store as _, nar};
use tempfile::TempDir;

/// The derivations of these tests. `leaf` is long enough to be killed, and nothing is random.
const EXPRESSION: &str = r#"
let
  build = name: attributes: script: derivation ({
    inherit name;
    system = builtins.currentSystem;
    builder = "/bin/sh";
    args = [ "-c" script ];
  } // attributes);
  chain = number:
    if number == 0 then build "chain-0" { } "echo > $out"
    else build "chain-${toString number}" { before = chain (number - 1); }
      "echo $before > $out; for i in 1 2 3 4 5 6 7 8 9; do echo $i; done";
in
{
  chain = chain 12;
  outputs = build "outputs" { outputs = [ "out" "dev" ]; source = ./file; }
    "echo $dev > $out; echo $source > $dev";
  fixed = build "fixed" { outputHash = builtins.hashString "sha256" "fixed\n"; outputHashAlgo = "sha256"; }
    "echo fixed > $out";
  large = build "large" { } "i=0; while [ $i -lt 40000 ]; do echo $i $out; i=$((i+1)); done > $out";
  failing = build "failing" { } "echo reason; exit 3";
  variables = build "variables" {
    outputHash = builtins.hashString "sha256" "fixed\n";
    outputHashAlgo = "sha256";
    impureEnvVars = [ "SECRET" "http_proxy" ];
  } "echo secret-$SECRET proxy-$http_proxy; echo fixed > $out";
  brief = build "brief" { } "echo started; read -t 3 x <&2; echo > $out";
  slow = build "slow" { } "echo started; read -t 60 x <&2; echo > $out";
}
"#;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Nix,
    Nyx,
}

/// A directory with a store. It is removed with this value.
struct Root(TempDir);

impl Root {
    fn new() -> Self {
        let root = Self(tempfile::tempdir_in("/tmp").unwrap());
        fs::create_dir(root.path("settings")).unwrap();
        let mut nyx = Command::new(env!("CARGO_BIN_EXE_nyx"));
        let sandbox = text(&run(nyx.args(["config", "show", "sandbox-paths"])));
        let shell = sandbox.split_whitespace().find(|path| path.starts_with("/bin/sh=")).unwrap();
        let settings = format!(
            "experimental-features = nix-command flakes\nsubstituters =\nsandbox-paths = {shell}\n\
             max-jobs = 2\n"
        );
        fs::write(root.path("settings/nix.conf"), settings).unwrap();
        // A collection finds the paths that any process has open, so the paths of each test have other names.
        let test = thread::current().name().unwrap().to_owned();
        let name = format!("name = \"${{name}}-{test}\";");
        fs::write(root.path("default.nix"), EXPRESSION.replace("inherit name;", &name)).unwrap();
        fs::write(root.path("file"), &test).unwrap();
        root
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn store(&self) -> LocalStore {
        LocalStore::open(self.path("store")).unwrap()
    }

    /// A command that uses the store of `daemon`.
    fn client(&self, daemon: &Daemon, program: &str, arguments: &[&str]) -> Command {
        let mut command = Command::new(cpp_nix(program));
        command.args(arguments).current_dir(self.0.path());
        command.env("NIX_REMOTE", &daemon.url).env("NIX_CONF_DIR", self.path("settings"));
        command.env("HOME", self.path("home")).env_remove("NIX_CONFIG");
        command
    }

    /// The output of a client, which succeeds.
    fn ask(&self, daemon: &Daemon, program: &str, arguments: &[&str]) -> String {
        let output = self.client(daemon, program, arguments).output().unwrap();
        if !output.status.success() {
            let log = fs::read_to_string(&daemon.log).unwrap_or_default();
            let log: Vec<_> = log.lines().filter(|line| line.contains("error")).collect();
            panic!("{arguments:?}: {}; {}: {log:#?}", errors(&output), daemon.log.display());
        }
        text(&output)
    }

    /// Serves the store, in a mount namespace in which `script` has changed the root `$1`.
    fn serve(&self, kind: Kind, script: Option<&str>) -> Daemon {
        self.serve_at(&self.path(&format!("{kind:?}-{}", rand::random::<u32>())), kind, script)
    }

    fn serve_at(&self, socket: &Path, kind: Kind, script: Option<&str>) -> Daemon {
        let store = self.path("store");
        if kind == Kind::Nyx {
            // The client opens the directory before the daemon has created it.
            drop(self.store());
        }
        fs::create_dir_all(&store).unwrap();
        let mut arguments: Vec<String> = Vec::new();
        if let Some(script) = script {
            arguments.extend(
                ["unshare", "--map-current-user", "--keep-caps", "--mount"].map(Into::into),
            );
            arguments.extend(
                ["sh", "-ec", &format!("{script}; shift; exec \"$@\""), "sh"].map(Into::into),
            );
            arguments.push(store.to_str().unwrap().into());
        }
        let (name, value) = ("NIX_CONF_DIR", self.path("settings"));
        let url = format!("unix://{}?root={}", socket.display(), store.display());
        let nix_daemon = cpp_nix("nix-daemon");
        let program: &[&str] = match kind {
            Kind::Nix => &[&nix_daemon, "--store", store.to_str().unwrap()],
            Kind::Nyx => &[env!("CARGO_BIN_EXE_nyx"), "--store", store.to_str().unwrap(), "daemon"],
        };
        arguments.extend(program.iter().map(ToString::to_string));
        let mut command = Command::new(&arguments[0]);
        command.args(&arguments[1..]).env(name, value).env("NIX_DAEMON_SOCKET_PATH", socket);
        command.env("SECRET", "seen").env("http_proxy", "there");
        let log = socket.with_extension("log");
        let output = fs::File::create(&log).unwrap();
        command.env_remove("NIX_CONFIG").stdout(Stdio::null()).stderr(output);
        let process = Process(command.spawn().unwrap());
        let end = Instant::now() + Duration::from_secs(10);
        while UnixStream::connect(socket).is_err() {
            assert!(Instant::now() < end, "{kind:?} does not answer");
            thread::sleep(Duration::from_millis(10));
        }
        Daemon { url, log, process }
    }

    /// Checks that no process has the store open, and that all valid paths have the contents and
    /// the references that are registered.
    fn check(&self) {
        let end = Instant::now() + Duration::from_secs(5);
        let text = format!("--store\0{}\0daemon\0--stdio", self.path("store").display());
        while !processes(&text).is_empty() {
            assert!(Instant::now() < end, "processes remain");
            thread::sleep(Duration::from_millis(10));
        }
        let store = self.store();
        for path in store.paths().unwrap() {
            let info = store.info(&path).unwrap().unwrap();
            let contents = nar::hash(&store.real_path(&path)).unwrap();
            assert_eq!(contents, (info.nar_hash, info.nar_size), "{path}");
            assert!(info.references.iter().all(|path| store.is_valid(path).unwrap()), "{path}");
        }
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        // The directories in a store are not writable.
        for name in ["store", "other"] {
            let _ = store::remove(&self.path(name));
        }
    }
}

struct Daemon {
    url: String,
    /// What the daemon prints.
    log: PathBuf,
    process: Process,
}

/// The processes whose arguments contain `text`.
fn processes(text: &str) -> Vec<u32> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc").unwrap() {
        let path = entry.unwrap().path();
        let Some(id) = path.file_name().and_then(|name| name.to_str()?.parse().ok()) else {
            continue;
        };
        let arguments = fs::read(path.join("cmdline")).unwrap_or_default();
        let arguments = String::from_utf8_lossy(&arguments);
        if arguments.contains(text) {
            found.push(id);
        }
    }
    found
}

/// Runs a program that succeeds. It has no store unless `command` names one, so that no test uses that of the system.
fn run(command: &mut Command) -> Output {
    if !command.get_envs().any(|(name, _)| name == "NIX_REMOTE") {
        command.env("NIX_REMOTE", "unix:///nonexistent");
    }
    let output = command.output().unwrap();
    assert!(output.status.success(), "{command:?}: {}", errors(&output));
    output
}

fn text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn errors(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The rows of the database without the times and the numbers of paths, and the names of the roots.
fn state(store: &Path) -> Vec<String> {
    let state = store.join("nix/var/nix");
    let database =
        Connection::open_with_flags(state.join("db/db.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY);
    let database = database.unwrap();
    let mut rows = Vec::new();
    for query in [
        "SELECT path, hash, deriver, narSize, ultimate, sigs, ca FROM ValidPaths ORDER BY path",
        "SELECT a.path, b.path FROM Refs JOIN ValidPaths a ON a.id = referrer
         JOIN ValidPaths b ON b.id = reference ORDER BY a.path, b.path",
        "SELECT v.path, o.id, o.path FROM DerivationOutputs o JOIN ValidPaths v ON v.id = o.drv
         ORDER BY v.path, o.id",
    ] {
        let mut query = database.prepare(query).unwrap();
        let count = query.column_count();
        let row = query.query_map([], |row| {
            (0..count).map(|i| row.get::<_, Value>(i)).collect::<Result<Vec<_>, _>>()
        });
        rows.extend(row.unwrap().map(|row| format!("{:?}", row.unwrap())));
    }
    for entry in fs::read_dir(state.join("gcroots/auto")).unwrap() {
        // Their names follow from the targets.
        let target = fs::read_link(entry.unwrap().path()).unwrap();
        rows.push(target.strip_prefix(store.parent().unwrap()).unwrap().display().to_string());
    }
    rows.sort_unstable();
    rows
}

#[test]
#[ignore = "runs nix"]
fn operations_have_the_results_of_nix() {
    let key =
        run(Command::new(cpp_nix("nix")).args(["key", "generate-secret", "--key-name", "test-1"]));
    let commands: &[&[&str]] = &[
        &["nix-store", "--add", "file"],
        &["nix", "store", "add", "--mode", "flat", "--hash-algo", "sha512", "file"],
        &["nix-store", "--add-fixed", "sha1", "file"],
        &["nix", "build", "--dry-run", "-f", ".", "chain", "outputs^*"],
        &["nix", "build", "--no-link", "-f", ".", "chain", "outputs^*", "fixed"],
        &["nix", "build", "-o", "kept", "-f", ".", "large"],
        &["nix", "build", "-f", ".", "failing"],
        &["nix", "build", "--no-link", "--max-silent-time", "1", "-f", ".", "slow"],
        &["nix", "build", "--no-link", "--timeout", "1", "-f", ".", "slow"],
        &["nix", "build", "--rebuild", "--no-link", "-f", ".", "fixed"],
        &["nix", "path-info", "--json", "--json-format", "1", "-f", ".", "chain"],
        &["nix-store", "--query", "--referrers", "SOURCE"],
        &["nix-store", "--query", "--valid-derivers", "KEPT"],
        &["nix-store", "--query", "--roots", "KEPT"],
        &["nix", "store", "ls", "-lR", "KEPT"],
        &["nix-store", "--export", "SOURCE"],
        &["nix", "copy", "--no-check-sigs", "--to", "OTHER", "KEPT"],
        &["nix", "copy", "--no-check-sigs", "--from", "OTHER", "--all"],
        &["nix", "store", "sign", "-k", "key", "KEPT"],
        &["nix", "store", "delete", "KEPT"],
        &["nix-store", "--gc", "--print-live"],
        &["nix-store", "--gc", "--print-dead"],
        &["nix", "build", "--no-link", "-f", ".", "missing"],
        &["nix", "store", "delete", "SOURCE"],
        &["nix-store", "--gc"],
    ];
    let roots = [Root::new(), Root::new()];
    let daemons =
        [(&roots[0], Kind::Nix), (&roots[1], Kind::Nyx)].map(|(root, kind)| root.serve(kind, None));
    for root in &roots {
        fs::write(root.path("key"), &key.stdout).unwrap();
    }
    for (root, daemon) in roots.iter().zip(&daemons) {
        root.ask(daemon, "nix", &["store", "info"]);
    }
    let mut compared = 0;
    for command in commands {
        if command.contains(&"--print-dead") {
            // What a process leaves that is killed.
            let left = ["00000000000000000000000000000000-a", "tmp-1-2", "unknown"];
            for (root, name) in roots.iter().flat_map(|root| left.map(|name| (root, name))) {
                fs::create_dir_all(root.path("store/nix/store").join(name).join("a")).unwrap();
            }
        }
        let mut results = Vec::new();
        for (root, daemon) in roots.iter().zip(&daemons) {
            let kept = fs::read_link(root.path("kept"));
            let kept = kept.map_or_default(|path| path.to_str().unwrap().to_owned());
            let source = root.store().paths().unwrap();
            let source = source.iter().find(|path| path.name() == "file").map(ToString::to_string);
            let other = root.path("other").to_str().unwrap().to_owned();
            let arguments: Vec<_> = command[1..]
                .iter()
                .map(|argument| match *argument {
                    "KEPT" => &kept,
                    "OTHER" => &other,
                    "SOURCE" => source.as_deref().unwrap(),
                    argument => argument,
                })
                .collect();
            let output = root.client(daemon, command[0], &arguments).output().unwrap();
            let directory = root.0.path().to_str().unwrap();
            let shown = String::from_utf8_lossy(&output.stdout).replace(directory, "ROOT");
            // Nix leaves the locks of failed builds behind, and counts bytes and not blocks.
            let mut lines: Vec<_> = shown.lines().map(str::to_owned).collect();
            let others = ["temp", ".lock", " freed"];
            lines.retain(|line| !others.iter().any(|other| line.contains(other)));
            for line in &mut lines {
                if let Some((start, end)) = line.split_once("\"registrationTime\":") {
                    *line = [start, end.trim_start_matches(char::is_numeric)].concat();
                }
            }
            lines.sort_unstable();
            results.push((
                output.status.code(),
                lines,
                state(&root.path("store")),
                errors(&output),
            ));
        }
        let [theirs, ours] = &results[..] else { unreachable!() };
        println!("{command:?}: {:?} {}", ours.0, ours.3.lines().last().unwrap_or_default());
        assert_eq!(theirs.0, ours.0, "{command:?}: {} {}", theirs.3, ours.3);
        assert_eq!(theirs.1, ours.1, "{command:?}");
        compared += ours.2.len();
        assert_eq!(theirs.2, ours.2, "{command:?}");
    }
    roots.iter().for_each(Root::check);
    println!("{} operations and {compared} rows compared, 0 differ", commands.len());
}

/// Both daemons serve one store to several clients, and nyx collects garbage meanwhile.
///
/// The collector of Nix 2.35 looks for links before it reads what processes use. It deletes the
/// path of a process that makes a link and ends in between.
#[test]
#[ignore = "runs nix"]
fn both_daemons_at_once() {
    let root = Root::new();
    let daemons = [Kind::Nix, Kind::Nyx].map(|kind| root.serve(kind, None));
    let is_done = AtomicBool::new(false);
    let count = thread::scope(|scope| {
        let clients: Vec<_> = (0..6)
            .map(|number| {
                let (root, daemon) = (&root, &daemons[number % 2]);
                scope.spawn(move || {
                    for round in 0..8 {
                        let link = format!("link-{number}");
                        let attribute =
                            ["chain", "outputs", "large", "fixed"][(number + round) % 4];
                        root.ask(daemon, "nix", &["build", "-o", &link, "-f", ".", attribute]);
                        let path = fs::read_link(root.path(&link)).unwrap();
                        let path = path.to_str().unwrap();
                        root.ask(daemon, "nix", &["path-info", "-r", path]);
                        assert!(root.path("store").join(&path[1..]).exists(), "{path}");
                        fs::write(root.path(&format!("text-{number}")), format!("{round}"))
                            .unwrap();
                        root.ask(daemon, "nix-store", &["--add", &format!("text-{number}")]);
                    }
                })
            })
            .collect();
        let collector = scope.spawn(|| {
            let mut count = 0_usize;
            while !is_done.load(Ordering::Relaxed) {
                let deleted = root.ask(&daemons[1], "nix-store", &["--gc"]);
                // "<count> store paths deleted, …"
                let words = deleted.lines().last().and_then(|line| line.split_once(' '));
                count += words.unwrap().0.parse::<usize>().unwrap();
            }
            count
        });
        let results: Vec<_> = clients.into_iter().map(thread::ScopedJoinHandle::join).collect();
        is_done.store(true, Ordering::Relaxed);
        let count = collector.join().unwrap();
        assert!(results.iter().all(Result::is_ok));
        count
    });
    println!("{count} paths deleted meanwhile");
    root.check();
}

/// A client gets what a builder prints whose outputs are only compared.
#[test]
#[ignore = "runs nix"]
fn output_of_another_build() {
    let [theirs, ours] = [Kind::Nix, Kind::Nyx].map(|kind| {
        let root = Root::new();
        let daemon = root.serve(kind, None);
        root.ask(&daemon, "nix", &["build", "--no-link", "-f", ".", "chain"]);
        let arguments = ["build", "--no-link", "--rebuild", "-L", "-f", ".", "chain"];
        let output = root.client(&daemon, "nix", &arguments).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let messages = String::from_utf8(output.stderr).unwrap();
        messages.lines().filter(|line| line.contains("> ")).map(str::to_owned).collect::<Vec<_>>()
    });
    assert_eq!(theirs.len(), 9);
    assert_eq!(ours, theirs);
}

/// The client or the daemon is killed at a random time in each operation. Then nothing of the
/// operation runs, the store is right, and the operation succeeds.
#[test]
#[ignore = "runs nix"]
fn killed_at_random_times() {
    let seed = std::env::var("SEED").map_or_else(|_| rand::random(), |seed| seed.parse().unwrap());
    println!("SEED={seed}");
    let mut random = StdRng::seed_from_u64(seed);
    let root = Root::new();
    let daemon = root.serve(Kind::Nyx, None);
    root.ask(&daemon, "nix", &["build", "-o", "kept", "-f", ".", "large", "chain"]);
    let kept = fs::read_link(root.path("kept")).unwrap();
    let kept = kept.to_str().unwrap().to_owned();
    let other = root.path("other").to_str().unwrap().to_owned();
    root.ask(&daemon, "nix", &["copy", "--no-check-sigs", "--to", &other, "--all"]);
    fs::write(root.path("big"), vec![1; 60 << 20]).unwrap();
    let operations: &[&[&str]] = &[
        &["nix-store", "--add", "big"],
        &["nix", "build", "--no-link", "-f", ".", "chain", "large", "outputs"],
        &["nix", "copy", "--no-check-sigs", "--from", &other, "--all"],
        &["nix-store", "--gc"],
        &["nix-store", "--export", &kept],
        &["nix", "path-info", "--all", "--json", "--json-format", "1"],
    ];
    let mut kills = [0; 2];
    for round in 0..operations.len() * 30 {
        let operation = operations[round % operations.len()];
        let start = Instant::now();
        root.ask(&daemon, "nix-store", &["--gc"]);
        root.ask(&daemon, operation[0], &operation[1..]);
        let time = start.elapsed();
        root.ask(&daemon, "nix-store", &["--gc"]);

        let mut client = root.client(&daemon, operation[0], &operation[1..]);
        client.stdout(Stdio::null()).stderr(Stdio::null());
        let mut client = client.spawn().unwrap();
        thread::sleep(time.mul_f64(random.random_range(0.0..0.8)));
        if random.random() {
            client.kill().unwrap();
            kills[0] += 1;
        } else {
            for id in
                processes(&format!("--store\0{}\0daemon\0--stdio", root.path("store").display()))
            {
                let kill = Command::new("kill").args(["-9", &id.to_string()]).output();
                kills[1] += usize::from(kill.unwrap().status.success());
            }
        }
        client.wait().unwrap();
        root.check();
    }
    println!("{} clients and {} daemons killed", kills[0], kills[1]);
}

/// A builder ends with the client that has asked for it.
#[test]
#[ignore = "runs nix"]
fn builder_of_a_client_that_ends() {
    let root = Root::new();
    let daemon = root.serve(Kind::Nyx, None);
    let mut client = root.client(&daemon, "nix", &["build", "-L", "--no-link", "-f", ".", "slow"]);
    let mut client = client.spawn().unwrap();
    let marker = "read -t 60 x <&2";
    let end = Instant::now() + Duration::from_secs(10);
    while processes(marker).is_empty() {
        assert!(Instant::now() < end, "the builder does not start");
        thread::sleep(Duration::from_millis(10));
    }
    client.kill().unwrap();
    client.wait().unwrap();
    let start = Instant::now();
    while !processes(marker).is_empty() {
        assert!(start.elapsed() < Duration::from_secs(5), "the builder still runs");
        thread::sleep(Duration::from_millis(1));
    }
    println!("the builder has ended after {:?}", start.elapsed());
    root.check();
}

/// The process that accepts the clients can be replaced while they are served, and does not end when there are too many
/// files.
#[test]
#[ignore = "runs nix"]
fn listener() {
    let root = Root::new();
    let first = root.serve(Kind::Nyx, None);
    let socket = first.log.with_extension("");
    let mut client = root.client(&first, "nix", &["build", "--no-link", "-f", ".", "brief"]);
    let mut client = client.spawn().unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    while processes("read -t 3 x <&2").is_empty() {
        assert!(Instant::now() < end, "the builder does not start");
        thread::sleep(Duration::from_millis(10));
    }
    drop(first);
    assert!(UnixStream::connect(&socket).is_err());
    let second = root.serve_at(&socket, Kind::Nyx, None);
    let info = |daemon| root.client(daemon, "nix", &["path-info", "--all"]).output().unwrap();
    assert!(info(&second).status.success());
    assert!(client.try_wait().unwrap().is_none(), "the first client still builds");
    assert!(client.wait().unwrap().success());

    // Another one does not take the socket away.
    let mut third = Command::new(env!("CARGO_BIN_EXE_nyx"));
    third.arg("--store").arg(root.path("store")).arg("daemon");
    let third = third.env("NIX_DAEMON_SOCKET_PATH", &socket).output().unwrap();
    assert!(errors(&third).contains("another daemon listens"), "{third:?}");

    let id = second.process.0.id();
    let limit = |files: &str| {
        run(Command::new("prlimit").args(["--pid", &id.to_string(), &format!("--nofile={files}")]))
    };
    limit("3:4096");
    let waiting = thread::scope(|scope| {
        let waiting = scope.spawn(|| info(&second));
        while !fs::read_to_string(&second.log).unwrap().contains("a client has to wait") {
            assert!(!waiting.is_finished());
            thread::sleep(Duration::from_millis(10));
        }
        limit("1024:4096");
        waiting.join().unwrap()
    });
    assert!(waiting.status.success(), "{}", errors(&waiting));
    let has_zombie = || {
        let children = fs::read_to_string(format!("/proc/{id}/task/{id}/children")).unwrap();
        let state = |child| fs::read_to_string(format!("/proc/{child}/stat")).unwrap_or_default();
        children.split_whitespace().any(|child| state(child).contains(") Z "))
    };
    let end = Instant::now() + Duration::from_secs(5);
    while has_zombie() {
        assert!(Instant::now() < end, "a process that has ended stays");
        thread::sleep(Duration::from_millis(10));
    }
    root.check();
}

/// The daemon does not give its variables to those who build, apart from what a download needs.
#[test]
#[ignore = "runs nix"]
fn variables_of_the_daemon() {
    let root = Root::new();
    let daemon = root.serve(Kind::Nyx, None);
    let arguments = ["build", "-L", "--no-link", "-f", ".", "variables"];
    let output = run(&mut root.client(&daemon, "nix", &arguments));
    assert!(errors(&output).contains("secret- proxy-there"), "{}", errors(&output));
}

/// A user cannot use up the processes of the machine.
#[test]
#[ignore = "runs nix"]
fn connections_of_a_user() {
    let root = Root::new();
    drop(root.store());
    let socket = root.path("socket");
    let mut listener = Command::new(env!("CARGO_BIN_EXE_nyx"));
    listener.arg("--store").arg(root.path("store")).args(["daemon", "--max-connections", "5"]);
    listener.env("NIX_DAEMON_SOCKET_PATH", &socket).env("NIX_CONF_DIR", root.path("settings"));
    let _listener = Process(listener.stderr(Stdio::null()).spawn().unwrap());
    let is_served = || {
        // It either answers, or closes the connection.
        let mut client = UnixStream::connect(&socket).ok()?;
        client
            .write_all(&[0x6e69_7863_u64.to_le_bytes(), 0x125_u64.to_le_bytes()].concat())
            .ok()?;
        client.read_exact(&mut [0; 16]).ok().map(|()| client)
    };
    let end = Instant::now() + Duration::from_secs(20);
    let mut clients = Vec::new();
    while clients.len() < 5 {
        assert!(Instant::now() < end);
        clients.extend(is_served());
        thread::sleep(Duration::from_millis(20));
    }
    assert!((0..20).all(|_| is_served().is_none()), "a user has more connections");
    clients.pop();
    while clients.len() < 5 {
        assert!(Instant::now() < end, "a connection that has ended still counts");
        clients.extend(is_served());
    }
}

/// What a client says does not remove the limit of the daemon, and that of the client counts for it.
#[test]
#[ignore = "runs nix"]
fn limits_of_the_daemon_and_the_client() {
    let nyx = env!("CARGO_BIN_EXE_nyx");
    let build = |root: &Root, daemon: &Daemon, program: &str, options: &[&str]| {
        let arguments = [&["build", "--no-link", "-f", ".", "slow"], options].concat();
        let mut client = root.client(daemon, program, &arguments);
        // It may be on another machine.
        let output = client.env("NIX_CONF_DIR", root.path("others")).output().unwrap();
        assert!(!output.status.success());
        errors(&output)
    };
    let root = Root::new();
    let settings = root.path("settings/nix.conf");
    let text = fs::read_to_string(&settings).unwrap();
    fs::create_dir(root.path("others")).unwrap();
    fs::write(root.path("others/nix.conf"), &text).unwrap();
    let daemon = root.serve(Kind::Nyx, None);
    let limit = ["--max-silent-time", "2"];
    assert!(build(&root, &daemon, nyx, &limit).contains("timed out after 2 seconds of silence"));
    drop(daemon);
    fs::write(&settings, format!("{text}max-silent-time = 1\n")).unwrap();
    let daemon = root.serve(Kind::Nyx, None);
    for program in [nyx, "nix"] {
        let errors = build(&root, &daemon, program, &["--option", "cores", "2"]);
        assert!(errors.contains("timed out after 1 seconds of silence"), "{program}: {errors}");
    }
    root.check();
}

/// What a client of nyx sends to a daemon with these options.
fn sent(root: &Root, options: &[&str]) -> Vec<u8> {
    drop(root.store());
    let sent = root.path("sent");
    fs::create_dir_all(root.path("bin")).unwrap();
    let ssh = format!(
        "#!/bin/sh\ncat | tee {} | {} --store {} daemon --stdio | cat\n",
        sent.display(),
        env!("CARGO_BIN_EXE_nyx"),
        root.path("store").display(),
    );
    fs::write(root.path("bin/ssh"), ssh).unwrap();
    fs::set_permissions(root.path("bin/ssh"), fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", root.path("bin").display(), std::env::var("PATH").unwrap());
    let mut client = Command::new(env!("CARGO_BIN_EXE_nyx"));
    client.args(["--store", "ssh-ng://there"]).args(options).args(["path-info", "--all"]);
    client.env("NIX_CONFIG", "access-tokens = github.com=secret-2").env("PATH", path);
    let output = client.env("NIX_CONF_DIR", root.path("settings")).output().unwrap();
    assert!(output.status.success(), "{}", errors(&output));
    fs::read(sent).unwrap()
}

/// The protocol has one value for each name.
#[test]
fn a_setting_that_is_given_twice_is_sent_with_all_of_it() {
    let root = Root::new();
    let options =
        ["--option", "extra-substituters", "http://a", "--option", "substituters", "http://b"];
    let more = [
        "--option",
        "extra-substituters",
        "http://c http://d",
        "--option",
        "extra-substituters",
        "http://e",
    ];
    let sent = sent(&root, &[options, more].concat());
    let count =
        |text: &str| sent.windows(text.len()).filter(|part| *part == text.as_bytes()).count();
    assert_eq!((count("substituters"), count("extra-")), (1, 0));
    // The one that is not extra clears those before it.
    assert_eq!(count("http://b http://c http://d http://e"), 1);
    assert_eq!(count("http://a"), 0);

    // It takes the place of what the daemon has.
    let sent = self::sent(&root, &["--extra-system-features", "special"]);
    let mut features = store::system_features();
    features.insert("special".to_owned());
    let features = features.into_iter().collect::<Vec<_>>().join(" ");
    assert!(sent.windows(features.len()).any(|part| part == features.as_bytes()));

    // The name of this one starts with `extra-`.
    let sent = self::sent(&root, &["--extra-platforms", "a-b"]);
    let is_sent = |text: &[u8]| sent.windows(text.len()).any(|part| part == text);
    assert!(is_sent(b"extra-platforms") && is_sent(b"a-b"));
}

/// A daemon may be on another machine, and gets what is about builds only.
#[test]
fn access_tokens_stay_here() {
    let root = Root::new();
    let token = ["--option", "access-tokens", "github.com=secret-1"];
    let sent = sent(&root, &[&token[..], &["--option", "cores", "3"]].concat());
    let is_sent = |text: &[u8]| sent.windows(text.len()).any(|part| part == text);
    assert!(is_sent(b"cores") && !is_sent(b"secret") && !is_sent(b"access-tokens"));
}

/// Any user can register one. It ends no collection, and every command names it.
#[test]
#[ignore = "runs nix"]
fn root_that_cannot_be_read() {
    let root = Root::new();
    let daemon = root.serve(Kind::Nyx, None);
    root.ask(&daemon, "nix", &["build", "-o", "kept", "-f", ".", "large"]);
    let link = root.path("store/nix/var/nix").join("x".repeat(300));
    root.store().add_indirect_root(&link).unwrap();
    for arguments in [&["--gc", "--print-live"][..], &["--gc", "--print-dead"], &["--gc"]] {
        let output = root.client(&daemon, "nix-store", arguments).output().unwrap();
        let errors = errors(&output);
        assert!(output.status.success(), "{arguments:?}: {errors}");
        assert!(errors.contains("keeps nothing"), "{arguments:?}: {errors}");
    }
    root.ask(&daemon, "nix", &["path-info", "-f", ".", "large"]);
    root.check();
}

/// A number of a client that overflows ends its connection, and no other one.
#[test]
#[ignore = "runs nix"]
fn overflow() {
    let root = Root::new();
    let daemon = root.serve(Kind::Nyx, None);
    let mut other = root.client(&daemon, "nix", &["build", "--no-link", "-f", ".", "brief"]);
    let mut other = other.spawn().unwrap();
    let text = |text: &str| {
        let mut bytes = (text.len() as u64).to_le_bytes().to_vec();
        bytes.extend(text.bytes());
        bytes.resize(bytes.len().next_multiple_of(8), 0);
        bytes
    };
    let numbers = |numbers: &[u64]| -> Vec<u8> {
        numbers.iter().flat_map(|number| number.to_le_bytes()).collect()
    };
    let path = "/nix/store/00000000000000000000000000000000-a";
    let object = [
        [
            numbers(&[1]),
            text(path),
            text(""),
            text(&"0".repeat(64)),
            numbers(&[0, 0, 200, 0, 0, 0]),
        ]
        .concat(),
        ["nix-archive-1", "(", "type", "directory", "entry", "(", "name"].map(text).concat(),
        // The size of the name.
        numbers(&[u64::MAX, 0]),
    ]
    .concat();
    let mut client = UnixStream::connect(daemon.log.with_extension("")).unwrap();
    client
        .write_all(
            &[
                numbers(&[0x6e69_7863, 0x126, 0, 0, 0, 44, 0, 1, object.len() as u64]),
                object,
                numbers(&[0]),
            ]
            .concat(),
        )
        .unwrap();
    let mut answers = Vec::new();
    client.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    client.read_to_end(&mut answers).unwrap();
    let log = fs::read_to_string(&daemon.log).unwrap();
    assert!(log.contains("with overflow"), "{log}");
    assert!(other.wait().unwrap().success());
    root.ask(&daemon, "nix", &["path-info", "--all"]);
    assert!(!root.path("store").join(&path[1..]).exists());
    root.check();
}

/// Its processes would pass their clients on to it, without an end.
#[test]
fn only_root_listens_for_the_store_of_the_system() {
    let root = Root::new();
    let socket = root.path("socket");
    let mut listener = Command::new(env!("CARGO_BIN_EXE_nyx"));
    listener.args(["daemon"]).env_remove("NIX_REMOTE").env("NIX_DAEMON_SOCKET_PATH", &socket);
    let mut listener = Process(listener.stderr(Stdio::piped()).spawn().unwrap());
    let end = Instant::now() + Duration::from_secs(10);
    while listener.0.try_wait().unwrap().is_none() {
        assert!(!socket.exists() && Instant::now() < end, "it listens");
        thread::sleep(Duration::from_millis(10));
    }
    let mut text = String::new();
    listener.0.stderr.take().unwrap().read_to_string(&mut text).unwrap();
    assert!(text.contains("belongs to root"), "{text}");
}

/// systemd passes the socket.
#[test]
#[ignore = "runs nix"]
fn socket_of_systemd() {
    let root = Root::new();
    drop(root.store());
    let socket = root.path("socket");
    let mut activate = Command::new("systemd-socket-activate");
    activate.arg("-E").arg("NIX_CONF_DIR").arg("-l").arg(&socket);
    activate.arg(env!("CARGO_BIN_EXE_nyx")).arg("--store").arg(root.path("store")).arg("daemon");
    activate.env("NIX_CONF_DIR", root.path("settings")).stderr(Stdio::null());
    let process = Process(activate.spawn().unwrap());
    while !socket.exists() {
        thread::sleep(Duration::from_millis(10));
    }
    let url = format!("unix://{}?root={}", socket.display(), root.path("store").display());
    let daemon = Daemon { url, log: root.path("log"), process };
    for _ in 0..3 {
        let output = root.client(&daemon, "nix", &["path-info", "--all"]).output().unwrap();
        assert!(output.status.success(), "{}", errors(&output));
    }
    root.check();
}

/// Operations fail without a trace on a full disk, and succeed once there is space.
#[test]
#[ignore = "runs nix"]
fn full_disk() {
    let root = Root::new();
    let full = "mkdir $1/new; mount -t tmpfs -o size=20m none $1/new; cp -a $1/nix/. $1/new; \
                mount --move $1/new $1/nix";
    let daemon = root.serve(Kind::Nyx, Some(full));
    let paths = || {
        let paths = root.ask(&daemon, "nix", &["path-info", "--all"]);
        paths.lines().map(str::to_owned).collect::<BTreeSet<_>>()
    };
    fs::write(root.path("big"), vec![1; 20 << 20]).unwrap();
    fs::write(root.path("half"), vec![1; 7 << 20]).unwrap();
    fs::write(root.path("other half"), vec![2; 7 << 20]).unwrap();
    let half = root.ask(&daemon, "nix-store", &["--add", "half"]);
    let before = paths();
    for operation in [
        &["nix-store", "--add", "big"][..],
        &["nix", "store", "add", "--name", "half-2", "other half"],
        &["nix", "build", "--no-link", "-f", ".", "large", "--option", "min-free", "0"],
    ] {
        let output = root.client(&daemon, operation[0], &operation[1..]).output().unwrap();
        println!("{operation:?}: {}", errors(&output).lines().last().unwrap_or_default());
        if operation[1] != "build" {
            assert!(!output.status.success());
            assert_eq!(paths(), before);
        }
    }
    root.ask(&daemon, "nix", &["store", "delete", half.trim()]);
    root.ask(&daemon, "nix", &["store", "add", "--name", "half-2", "other half"]);
    root.ask(&daemon, "nix-store", &["--gc"]);
    assert!(paths().is_empty());
}

/// A build collects garbage if there is little space, and says so.
#[test]
#[ignore = "runs nix"]
fn little_space() {
    let root = Root::new();
    let small = "mkdir $1/new; mount -t tmpfs -o size=50m none $1/new; cp -a $1/nix/. $1/new; \
                 mount --move $1/new $1/nix";
    let daemon = root.serve(Kind::Nyx, Some(small));
    fs::write(root.path("big"), vec![1; 20 << 20]).unwrap();
    let garbage = root.ask(&daemon, "nix-store", &["--add", "big"]);
    let is_valid = || {
        let path = garbage.trim();
        root.client(&daemon, "nix-store", &["--check-validity", path])
            .output()
            .unwrap()
            .status
            .success()
    };
    root.ask(&daemon, "nix", &["build", "--no-link", "-f", ".", "fixed"]);
    assert!(is_valid());
    let options = ["--option", "min-free", "30M", "--option", "max-free", "35M"];
    let build = [&["build", "--no-link", "-f", ".", "outputs"][..], &options].concat();
    let output = root.client(&daemon, "nix", &build).output().unwrap();
    assert!(output.status.success());
    println!("{}", errors(&output));
    assert!(!is_valid());
    let message = errors(&output);
    assert!(
        message.contains("collecting garbage before") && message.contains("freed"),
        "{message}"
    );
    root.ask(&daemon, "nix", &["store", "gc"]);
    // The daemon has its own log of both collections.
    let log = fs::read_to_string(&daemon.log).unwrap();
    let count = |text| log.lines().filter(|line| line.contains(text)).count();
    assert_eq!((count("collecting garbage"), count(" freed (for the user ")), (2, 2), "{log}");
}

/// A client that sends nothing keeps nobody else waiting, and what is no client is refused.
#[test]
#[ignore = "runs nix"]
fn other_connections() {
    let root = Root::new();
    let listener = UnixListener::bind(root.path("socket")).unwrap();
    let ours = UnixStream::connect(root.path("socket")).unwrap();
    let theirs = OwnedFd::from(listener.accept().unwrap().0);
    let mut command = Command::new(env!("CARGO_BIN_EXE_nyx"));
    command.arg("--store").arg(root.path("store")).args(["daemon", "--stdio"]);
    command.env("NIX_CONF_DIR", root.path("settings")).env_remove("NIX_CONFIG");
    command.stdin(theirs.try_clone().unwrap()).stdout(theirs).stderr(Stdio::piped());
    let mut daemon = command.spawn().unwrap();
    drop(command);
    thread::sleep(Duration::from_millis(200));
    // The store is opened for a client that speaks the protocol.
    assert!(!root.path("store").exists());
    drop(ours);
    assert!(daemon.wait().unwrap().success());
}
