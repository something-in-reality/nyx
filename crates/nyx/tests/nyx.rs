//! Runs the program, on its own and beside the installed Nix.
//!
//! The tests that need Nix run on request: `cargo test -p nyx -- --ignored`.

#![expect(clippy::unwrap_used, reason = "a failure of these tests is a panic")]

use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use tempfile::TempDir;

/// The settings of a Nix that builds without root.
const CONFIGURATION: &str = "sandbox = false
build-users-group =
substituters =
flake-registry =
extra-experimental-features = nix-command flakes";

/// The names of this program that Nix has, too.
const NAMES: [&str; 5] = ["nix", "nix-store", "nix-env", "nix-collect-garbage", "nix-daemon"];

/// A directory with the flake of these tests.
struct Files(TempDir);

impl Files {
    fn new() -> Self {
        let files = Self(tempfile::tempdir().unwrap());
        let flake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/flake");
        fs::create_dir_all(files.path("flake/input")).unwrap();
        for file in ["flake.nix", "input/file"] {
            fs::copy(flake.join(file), files.path("flake").join(file)).unwrap();
        }
        fs::write(
            files.path("expression.nix"),
            "{ a, b ? { c = a; outPath = a; } }: { inherit b; }",
        )
        .unwrap();
        fs::create_dir(files.path("bin")).unwrap();
        for name in NAMES {
            symlink(env!("CARGO_BIN_EXE_nyx"), files.path("bin").join(name)).unwrap();
        }
        files
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().canonicalize().unwrap().join(name)
    }

    /// Runs `program` in the directory of the flake.
    fn run(&self, program: &str, arguments: &[&str]) -> Output {
        let mut command = Command::new(program);
        command.args(arguments).current_dir(self.path("flake"));
        let is_nix = NAMES.contains(&program);
        let configuration = if is_nix { CONFIGURATION } else { "substituters =" };
        command.env("NIX_CONFIG", configuration).env("NIX_CONF_DIR", self.path("conf"));
        command.env("XDG_CACHE_HOME", self.path("cache")).env("HOME", self.path("home"));
        // A call without `--store` does not use that of the system.
        command.env("NIX_REMOTE", "unix:///nonexistent").output().unwrap()
    }

    /// The output of this program, which succeeds.
    fn nyx(&self, arguments: &[&str]) -> String {
        let output = self.run(env!("CARGO_BIN_EXE_nyx"), arguments);
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    /// The calls whose standard output or status differs from that of Nix.
    fn differences(&self, store: &str, calls: &[(&str, &[&str])]) -> Vec<String> {
        let difference = |(program, arguments): &(&str, &[&str])| {
            let arguments = [&["--store", store], *arguments].concat();
            let theirs = self.run(program, &arguments);
            let ours = self.run(self.path("bin").join(program).to_str().unwrap(), &arguments);
            let is_same = ours.status == theirs.status && ours.stdout == theirs.stdout;
            let call = format!("{program} {}", arguments[2..].join(" "));
            (!is_same).then(|| format!("{call}\nours: {ours:?}\ntheirs: {theirs:?}\n"))
        };
        calls.iter().filter_map(difference).collect()
    }

    /// Writes a program that runs the daemon of the installed Nix for a store in this directory.
    fn daemon(&self, store: &str) -> PathBuf {
        let path = self.path(&format!("{store}-daemon"));
        let text = format!(
            "#!/bin/sh\nexport NIX_CONFIG='{CONFIGURATION}' NIX_DAEMON_SOCKET_PATH={}\nexec nix-daemon --store {} \"$@\"\n",
            self.path(&format!("{store}-socket")).display(),
            self.path(store).display(),
        );
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// Starts the daemon for a store, and returns the URL of the store.
    fn start_daemon(&self, store: &str) -> (Process, String) {
        let process = Process(Command::new("sh").arg(self.daemon(store)).spawn().unwrap());
        let socket = self.path(&format!("{store}-socket"));
        wait_for(|| UnixStream::connect(&socket).is_ok());
        (process, format!("unix://{}?root={}", socket.display(), self.path(store).display()))
    }
}

/// Ends the process when it is dropped.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        self.0.kill().unwrap();
        self.0.wait().unwrap();
    }
}

fn wait_for(condition: impl Fn() -> bool) {
    for _ in 0..1000 {
        if condition() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("the server does not answer");
}

#[test]
fn flakes_are_locked_and_evaluated() {
    let files = Files::new();
    let store = files.path("store");
    let nyx = |arguments: &[&str]| {
        files.nyx(&[&["--store", store.to_str().unwrap()], arguments].concat())
    };
    nyx(&["flake", "update"]);
    let lock = fs::read_to_string(files.path("flake/flake.lock")).unwrap();
    assert!(lock.contains(r#""path": "./input""#), "{lock}");
    assert_eq!(nyx(&["eval", "--raw", ".#value.text"]), "text");
    assert_eq!(nyx(&["eval", "--json", ".#value.\"a.b\""]), "[1,null]\n");
    let apply = ["eval", "--json", "--apply", "text: text + \"!\"", ".#value.text"];
    assert_eq!(nyx(&apply), "\"text!\"\n");

    let source = nyx(&["path-info", ".#source"]);
    let derivation = nyx(&["path-info", "--derivation"]);
    let closure = nyx(&["path-info", "--recursive", derivation.trim()]);
    assert!(closure.contains(&source) && closure.ends_with(&derivation), "{closure}");
    let to = files.path("other");
    let to = to.to_str().unwrap();
    nyx(&["copy", "--to", to, derivation.trim()]);
    assert_eq!(files.nyx(&["--store", to, "path-info", "-r", derivation.trim()]), closure);
}

#[test]
#[ignore = "runs nix"]
fn output_is_that_of_nix() {
    let files = Files::new();
    let (_process, url) = files.start_daemon("store");
    let commands: &[&[&str]] = &[
        &["eval", "--json", ".#value"],
        &["eval", "--json", "."],
        &["eval", "--json", ".#function"],
        &["eval", "--raw", ".#value.text"],
        &["eval", "--json", ".#missing"],
        &["path-info", "--json", "--json-format", "1", "."],
        &["path-info", ".#file"],
        &["build", "--no-link", "--print-out-paths"],
        &["build", "--print-out-paths", "-o", "../result", ".#selected"],
        &["build", "--json", "-o", "../link", ".^*", ".#selected^dev", ".#source"],
        &["build", "--no-link", "--print-out-paths", ".#imported", "../result"],
        &["build", "--no-link", ".#failing"],
        &["path-info", "--size", "--closure-size", "--sigs", ".^dev"],
        &["path-info", "-Sh", ".#imported"],
        &["path-info", "--derivation", ".#selected"],
        &["build", "--no-link", ".#value"],
        &["build", "--dry-run", "--json", ".#failing"],
        &["eval", ".#value"],
        &["eval", ".#packages", "--apply", "packages: { inherit packages; f = x: x; g = map; }"],
        &["eval", "--impure", "--expr", "{ a = ./flake.nix; b = builtins.currentSystem; }"],
        &["eval", "--expr", "{ a, b ? 1 }: a + b", "--arg", "a", "1", "--argstr", "c", "d"],
        &["eval", "--file", "../expression.nix", "--argstr", "a", "x", "b.c"],
        &["eval", "--raw", "--file", "../expression.nix", "--argstr", "a", "x", "b"],
        &["develop", ".#shell", "--command", "sh", "-c", "echo \"$variable\" \"$function\"", "-c"],
        &["run", ".#program", "--", "-a", "b"],
        &["run", ".#app", "a"],
        &["shell", ".#program", "-c", "program", "-c", "d"],
        &["fmt", "--", "file"],
        &["derivation", "show", ".#selected"],
        &["derivation", "show", "--recursive", ".#shell"],
        &["log", ".#default"],
        &["log", ".#failing"],
        &["flake", "check", "--no-build"],
        &["flake", "check"],
        &["flake", "show", "--json"],
        &["flake", "archive", "--json", "--no-write-lock-file"],
        &["flake", "metadata", "missing"],
        &["path-info", "--all"],
        &["store", "diff-closures", ".#default", ".#imported"],
        &["store", "delete", ".#program"],
        &["hash", "convert", "--hash-algo", "sha256", "--to", "base16", HASH],
        &[
            "hash",
            "convert",
            "--to",
            "nix32",
            "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=",
        ],
        &["config", "show", "max-jobs"],
    ];
    let calls: Vec<_> = commands.iter().map(|command| ("nix", *command)).collect();
    let differences = files.differences(&url, &calls);
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    let link = |name: &str| fs::read_link(files.path(name)).unwrap();
    assert_eq!(link("result"), link("link"));
    assert_eq!(link("result-dev"), link("link-1-dev"));
}

/// The calls that NixOS, nix-darwin and other machines make.
#[test]
#[ignore = "runs nix"]
fn older_programs_are_those_of_nix() {
    let files = Files::new();
    let (_process, url) = files.start_daemon("store");
    files.nyx(&["--store", &url, "build", ".#imported", "-o", "../result", ".#default^*"]);
    let output =
        |arguments: &[&str]| files.nyx(&[&["--store", &url], arguments].concat()).trim().to_owned();
    let path = output(&["path-info", ".#imported"]);
    let derivation = output(&["path-info", "--derivation", ".#imported"]);
    let default = output(&["path-info", ".#default^dev"]);
    let queries =
        ["--references", "--requisites", "-R", "--referrers", "--deriver", "--hash", "--roots"];
    let paths = [&*path, &default, &derivation];
    let queries = queries.iter().flat_map(|query| paths.map(|path| ["--query", query, path]));
    let queries: Vec<_> = queries.collect();
    let queries = queries.iter().map(|query| ("nix-store", &query[..]));
    let profile = files.path("profile");
    let profile = profile.to_str().unwrap();
    let calls = [
        ("nix-store", &["-qR", "../result", &default][..]),
        ("nix-store", &["-q", "--outputs", &derivation]),
        ("nix-store", &["-r", &derivation]),
        ("nix-store", &["--realise", &default, &path]),
        ("nix-store", &["--check-validity", &path]),
        ("nix-store", &["--check-validity", "/nix/store/00000000000000000000000000000000-missing"]),
        ("nix-store", &["--export", &default, &path]),
        ("nix-store", &["--gc", "--print-dead"]),
        ("nix-env", &["--profile", profile, "--set", &path]),
        ("nix-env", &["-p", profile, "--list-generations"]),
        ("nix-env", &["--profile", profile, "--set", &path]),
        ("nix-env", &["--profile", profile, "--set", &default]),
        ("nix-env", &["-p", profile, "--list-generations"]),
    ];
    let differences = files.differences(&url, &queries.chain(calls).collect::<Vec<_>>());
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

/// A user's `nix-daemon --stdio` passes on what the daemon answers, also while the daemon waits for more.
#[test]
fn answers_arrive_at_once() {
    let files = Files::new();
    let socket = files.path("socket");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut relay = Command::new(files.path("bin/nix-daemon"));
    relay.arg("--stdio").env("NIX_DAEMON_SOCKET_PATH", &socket).env_remove("NIX_REMOTE");
    let mut relay = relay.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut output = relay.stdout.take().unwrap();
    let mut input = relay.stdin.take().unwrap();
    let _relay = Process(relay);
    let (sender, answers) = mpsc::channel();
    // The client is blocked in `read` when the answer arrives.
    thread::spawn(move || {
        let mut answer = [0; 6];
        while output.read_exact(&mut answer).is_ok() {
            sender.send(answer).unwrap();
        }
    });
    let mut daemon = listener.accept().unwrap().0;
    for _ in 0..3 {
        input.write_all(b"asked").unwrap();
        let mut question = [0; 5];
        daemon.read_exact(&mut question).unwrap();
        assert_eq!(&question, b"asked");
        thread::sleep(Duration::from_millis(100));
        daemon.write_all(b"answer").unwrap();
        assert_eq!(&answers.recv_timeout(Duration::from_secs(5)).unwrap(), b"answer");
    }
}

/// Builds on a machine that SSH leads to what is evaluated here.
#[test]
#[ignore = "runs nix and sshd"]
fn builds_on_another_machine() {
    let files = Files::new();
    let (_process, here) = files.start_daemon("here");
    for key in ["host", "user"] {
        let mut keygen = Command::new("ssh-keygen");
        keygen.args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(files.path(key));
        assert!(keygen.status().unwrap().success());
    }
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let configuration = format!(
        "ListenAddress 127.0.0.1:{port}\nHostKey {}\nAuthorizedKeysFile {}\nPidFile none\nStrictModes no\nUsePAM no\n",
        files.path("host").display(),
        files.path("user.pub").display(),
    );
    fs::write(files.path("sshd"), configuration).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let mut sshd = std::env::split_paths(&path).map(|directory| directory.join("sshd"));
    let sshd = sshd.find(|path| path.exists()).unwrap();
    let mut sshd = Command::new(sshd);
    let _sshd = Process(sshd.args(["-D", "-e", "-f"]).arg(files.path("sshd")).spawn().unwrap());
    wait_for(|| TcpStream::connect(("127.0.0.1", port)).is_ok());

    let client = files.path("ssh");
    let options = "UserKnownHostsFile /dev/null\nStrictHostKeyChecking no\nLogLevel ERROR\nIdentitiesOnly yes\n";
    fs::write(&client, options).unwrap();
    let there = format!(
        "ssh-ng://127.0.0.1:{port}?ssh-key={}&remote-program={}",
        files.path("user").display(),
        files.daemon("there").display(),
    );
    let nyx = |store: &str, arguments: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_nyx"));
        command.args(arguments).current_dir(files.path("flake"));
        command.env("NIX_CONF_DIR", files.path("conf")).env("NIX_CONFIG", "substituters =");
        command.env("NIX_SSHOPTS", format!("-F '{}'", client.display()));
        command.env("XDG_CACHE_HOME", files.path("cache")).env("NIX_REMOTE", store);
        let output = command.output().unwrap();
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let evaluate = ["build", "--no-link", "--print-out-paths", "--eval-store", &here];
    let path = nyx(&there, &[&evaluate[..], &[".#imported"]].concat());
    // The evaluation writes the derivations, and then they are built.
    let derivation = nyx(&here, &["eval", "--raw", ".#packages", "--apply", SELECT]);
    let outputs = nyx(&there, &[&evaluate[..], &[&format!("{derivation}^*")]].concat());
    assert_eq!(outputs.lines().count(), 2);

    let info =
        |store: &str| nyx(store, &["path-info", "--json", "--json-format", "1", path.trim()]);
    assert_eq!(info(&here), format!("{{\"{}\":null}}\n", path.trim()));
    nyx(&here, &["copy", "--no-check-sigs", "--from", &there, path.trim()]);
    assert_eq!(info(&here), info(&there).replace("\"ultimate\":true", "\"ultimate\":false"));
}

const HASH: &str = "47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";

/// The derivation of the default package for this machine.
#[cfg(target_arch = "aarch64")]
const SELECT: &str =
    "packages: builtins.unsafeDiscardStringContext packages.aarch64-linux.default.drvPath";
#[cfg(target_arch = "x86_64")]
const SELECT: &str =
    "packages: builtins.unsafeDiscardStringContext packages.x86_64-linux.default.drvPath";
