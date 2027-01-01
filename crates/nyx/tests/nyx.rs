//! Runs the program, on its own and beside the installed Nix.
//!
//! The tests that need the C++ Nix run on request, in its shell: `cargo test -p nyx -- --ignored`.

#![expect(clippy::unwrap_used, reason = "a failure of these tests is a panic")]

#[path = "../../../tests/cpp_nix.rs"]
mod cpp_nix;

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use cpp_nix::cpp_nix;
use table::Shown;
use tempfile::TempDir;

#[path = "options/table.rs"]
mod table;

/// The settings of a Nix that builds without root.
const CONFIGURATION: &str = "sandbox = false
build-users-group =
substituters =
flake-registry =
extra-experimental-features = nix-command flakes";

/// The names of this program that Nix has, too.
const NAMES: [&str; 5] = ["nix", "nix-store", "nix-env", "nix-collect-garbage", "nix-daemon"];

/// A directory with the flake of these tests.
struct Files {
    directory: TempDir,
    /// The process in whose namespaces programs run; see [`Files::with_store`].
    namespace: Option<(Process, u32)>,
}

impl Files {
    fn new() -> Self {
        let files = Self { directory: tempfile::tempdir().unwrap(), namespace: None };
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

    /// The same with a store in `/nix/store`, which the daemon of the installed Nix manages. Programs in it run, and
    /// builders see those of this machine, whose store is the lower layer. What is new is in this directory.
    fn with_store() -> Self {
        let mut files = Self::new();
        let directory = files.path("namespace");
        for name in ["upper", "work", "var"] {
            fs::create_dir_all(directory.join(name)).unwrap();
        }
        let script = "set -e; layers=userxattr,lowerdir=/nix/store,upperdir=$0/upper,workdir=$0/work\n\
                      mount -t overlay -o $layers overlay /nix/store\n\
                      mount --bind $0/var /nix/var; exec $1";
        let mut unshare = Command::new("unshare");
        unshare.args(["--map-auto", "--map-root-user", "--mount", "--pid", "--fork"]);
        unshare.args(["--kill-child", "--mount-proc", "sh", "-c", script]);
        unshare.arg(&directory).arg(cpp_nix("nix-daemon"));
        unshare.env("NIX_CONFIG", CONFIGURATION).env_remove("NIX_REMOTE");
        let process = Process(unshare.spawn().unwrap());
        let socket = directory.join("var/nix/daemon-socket/socket");
        wait_for(|| UnixStream::connect(&socket).is_ok());
        let id = process.0.id();
        let children = fs::read_to_string(format!("/proc/{id}/task/{id}/children")).unwrap();
        files.namespace = Some((process, children.trim().parse().unwrap()));
        files
    }

    /// A command that runs `program` in `directory`, and in the namespaces if there are some.
    fn command(&self, program: &str, directory: &Path) -> Command {
        let Some((_, id)) = &self.namespace else {
            let mut command = Command::new(program);
            command.current_dir(directory);
            return command;
        };
        let mut command = Command::new("nsenter");
        command.args(["--user", "--mount", "--pid", "--preserve-credentials", "--target"]);
        command.args([&id.to_string(), &format!("--wdns={}", directory.display())]);
        command.args(["--", program]);
        command
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.path().canonicalize().unwrap().join(name)
    }

    /// Runs `program` in the directory of the flake. The names of the programs of Nix are those of the C++ Nix.
    fn run(&self, program: &str, arguments: &[&str]) -> Output {
        let is_nix = NAMES.contains(&program);
        let program = if is_nix { cpp_nix(program) } else { program.to_owned() };
        let mut command = self.command(&program, &self.path("flake"));
        command.args(arguments);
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

    /// The calls whose standard output or status differs from that of Nix, or that fail unless they are of `failing`,
    /// which start with the program.
    fn differences(&self, store: &str, calls: &[(&str, &[&str])], failing: &[&str]) -> Vec<String> {
        let difference = |(program, arguments): &(&str, &[&str])| {
            let arguments = [&["--store", store], *arguments].concat();
            let theirs = self.run(program, &arguments);
            let ours = self.run(self.path("bin").join(program).to_str().unwrap(), &arguments);
            let is_same = ours.status == theirs.status && ours.stdout == theirs.stdout;
            let call = format!("{program} {}", arguments[2..].join(" "));
            let is_same = is_same && theirs.status.success() != failing.contains(&&*call);
            (!is_same).then(|| format!("{call}\nours: {ours:?}\ntheirs: {theirs:?}\n"))
        };
        calls.iter().filter_map(difference).collect()
    }

    /// Writes a program that runs the daemon of the installed Nix for a store in this directory.
    fn daemon(&self, store: &str) -> PathBuf {
        let path = self.path(&format!("{store}-daemon"));
        let text = format!(
            "#!/bin/sh\nexport NIX_CONFIG='{CONFIGURATION}' NIX_DAEMON_SOCKET_PATH={}\nexec {} --store {} \"$@\"\n",
            self.path(&format!("{store}-socket")).display(),
            cpp_nix("nix-daemon"),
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

    // Another input is for one evaluation only, unless the command is about the lock file.
    let other = files.path("replacement");
    fs::create_dir(&other).unwrap();
    let locked = || fs::read_to_string(files.path("flake/flake.lock")).unwrap();
    let replace = ["--override-input", "input", &format!("path:{}", other.display())];
    nyx(&[&["eval", ".#value.text"][..], &replace].concat());
    assert_eq!(locked(), lock);
    nyx(&[&["flake", "lock"][..], &replace].concat());
    assert!(locked().contains("replacement"), "{}", locked());
    fs::write(files.path("flake/flake.lock"), lock).unwrap();

    let source = nyx(&["path-info", ".#source"]);
    let derivation = nyx(&["path-info", "--derivation"]);
    let closure = nyx(&["path-info", "--recursive", derivation.trim()]);
    assert!(closure.contains(&source) && closure.ends_with(&derivation), "{closure}");
    let to = files.path("other");
    let to = to.to_str().unwrap();
    nyx(&["copy", "--to", to, derivation.trim()]);
    assert_eq!(files.nyx(&["--store", to, "path-info", "-r", derivation.trim()]), closure);
}

/// `sudo` may keep the variable of the user who has called it.
#[test]
fn a_home_directory_of_another_user_is_not_used() {
    let files = Files::new();
    let home = |home: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_nyx"));
        command.args(["--store", files.path("store").to_str().unwrap()]);
        command.args(["eval", "--impure", "--raw", "--expr", "toString ~/a"]);
        command.env("NIX_CONF_DIR", files.path("conf")).env("XDG_CACHE_HOME", files.path("cache"));
        let output = command.env("HOME", home).env_remove("NIX_REMOTE").output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let own = files.path("home");
    fs::create_dir(&own).unwrap();
    assert_eq!(home(own.to_str().unwrap()), own.join("a").to_str().unwrap());
    // This one belongs to root.
    assert_ne!(home("/etc"), "/etc/a");
}

#[test]
#[ignore = "runs nix"]
fn output_is_that_of_nix() {
    let files = Files::with_store();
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
        &["derivation", "show", "--recursive", ".#imported"],
        &["log", ".#default"],
        &["log", ".#failing"],
        &["flake", "check", "--no-build"],
        &["flake", "check"],
        &["flake", "show", "--json"],
        &["flake", "archive", "--json", "--no-write-lock-file"],
        &["flake", "metadata", "missing"],
        &["path-info", "--all"],
        &["store", "diff-closures", ".#default", ".#imported"],
        &["hash", "convert", "--hash-algo", "sha256", "--to", "base16", HASH],
        &[
            "hash",
            "convert",
            "--to",
            "nix32",
            "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=",
        ],
        &["config", "show", "max-jobs"],
        &["config", "show", "system"],
        &["config", "show", "system", "--system", "a-b"],
        &["config", "show", "extra-platforms", "--extra-platforms", "b a"],
        &[
            "eval",
            "--impure",
            "--raw",
            "--expr",
            "builtins.currentSystem",
            "--option",
            "system",
            "a-b",
        ],
    ];
    let failing = [
        "nix eval --json .#missing",
        "nix eval --json .#function",
        "nix build --no-link .#failing",
        "nix build --no-link .#value",
        "nix flake metadata missing",
    ];
    let calls: Vec<_> = commands.iter().map(|command| ("nix", *command)).collect();
    let differences = files.differences("daemon", &calls, &failing);
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    let link = |name: &str| fs::read_link(files.path(name)).unwrap();
    assert_eq!(link("result"), link("link"));
    assert_eq!(link("result-dev"), link("link-1-dev"));
}

/// A setting of Nix is one here, or the last paragraph about settings in the README names it.
#[test]
#[ignore = "runs nix"]
fn settings_are_those_of_nix() {
    let files = Files::new();
    let output = files.run("nix", &["config", "show", "--json"]);
    let theirs: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let theirs: BTreeSet<_> = theirs.as_object().unwrap().keys().map(String::as_str).collect();
    let ours = files.nyx(&["config", "show"]);
    let ours: BTreeSet<_> = ours.lines().map(|line| line.split_once(" = ").unwrap().0).collect();
    let text = include_str!("../../../README.md");
    let (_, text) = text.split_once("\n## Settings\n").unwrap();
    let (text, _) = text.split_once("\n\n## ").unwrap();
    let (_, text) = text.rsplit_once("\n\n").unwrap();
    let missing: BTreeSet<_> = text.split('`').skip(1).step_by(2).collect();
    assert_eq!(missing, theirs.difference(&ours).copied().collect());
    assert_eq!(ours.difference(&theirs).count(), 0, "{ours:?}");
}

/// The calls that NixOS, nix-darwin and other machines make.
#[test]
#[ignore = "runs nix"]
fn older_programs_are_those_of_nix() {
    let files = Files::with_store();
    let url = "daemon";
    files.nyx(&["--store", url, "build", ".#imported", "-o", "../result", ".#default^*"]);
    let output =
        |arguments: &[&str]| files.nyx(&[&["--store", url], arguments].concat()).trim().to_owned();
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
    let missing = "nix-store --check-validity /nix/store/00000000000000000000000000000000-missing";
    let failing = [missing];
    let differences = files.differences(url, &queries.chain(calls).collect::<Vec<_>>(), &failing);
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

/// Each program has a profile of its own, and both lead to the same generation after each call.
#[test]
#[ignore = "runs nix"]
fn profiles_are_switched_as_by_nix() {
    let files = Files::with_store();
    let path = |installable| {
        files.nyx(&["--store", "daemon", "build", "--no-link", "--print-out-paths", installable])
    };
    let [first, second] = [".#imported", ".#default"].map(|it| path(it).trim().to_owned());
    // The arguments, whether they succeed, and the current generation after it.
    let calls: [(&[&str], bool, u64); 13] = [
        (&["--set", &first], true, 1),
        (&["--rollback"], false, 1),
        (&["--set", &second], true, 2),
        (&["--set", &first], true, 3),
        (&["--switch-generation", "1"], true, 1),
        (&["--rollback"], false, 1),
        (&["--switch-generation", "9"], false, 1),
        (&["--switch-generation", "0"], false, 1),
        (&["--switch-generation", "3"], true, 3),
        (&["--switch-generation", "3"], true, 3),
        (&["--rollback"], true, 2),
        // The next number is that after the last one, whichever is current.
        (&["--set", &second], true, 4),
        (&["--rollback"], true, 3),
    ];
    let programs = [cpp_nix("nix-env"), files.path("bin/nix-env").to_str().unwrap().to_owned()];
    for (name, program) in ["theirs", "ours"].iter().zip(programs) {
        let profile = files.path(name);
        for (arguments, succeeds, current) in &calls {
            let start = ["--store", "daemon", "--profile", profile.to_str().unwrap()];
            let output = files.run(&program, &[&start, *arguments].concat());
            assert_eq!(output.status.success(), *succeeds, "{name}: {arguments:?}: {output:?}");
            let link = fs::read_link(&profile).unwrap();
            assert_eq!(link, Path::new(&format!("{name}-{current}-link")), "{name}: {arguments:?}");
        }
    }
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

/// The flake of the test of the options, where `RUN` is its directory and `SYSTEM` that of this machine.
const FLAKE: &str = r#"{
  inputs.input.url = "path:RUN/input";
  outputs = { self, input }: let
    make = name: text: derivation {
      inherit name;
      outputs = [ "out" ];
      system = "SYSTEM";
      builder = "/run/current-system/sw/bin/bash";
      args = [ "-c" text ];
    };
    drv = make "drv" "echo > $out";
    of-input = make "of-input-${input.n}" "echo > $out";
    impure = make "impure-${if builtins ? currentSystem then "yes" else "no"}" "echo > $out";
  in {
    inherit drv impure of-input;
    text = "text";
    set.a = 1;
    file = builtins.toFile "file" "text";
    unbuilt = make "unbuilt" "echo > $out";
    built = make "built" "echo > $out";
    cores = make "cores" "echo cores: $NIX_BUILD_CORES; exit 1";
    special = derivation {
      name = "special";
      system = "SYSTEM";
      builder = "/run/current-system/sw/bin/bash";
      args = [ "-c" "echo > $out" ];
      requiredSystemFeatures = [ "special" ];
    };
    foreign = derivation {
      name = "foreign";
      system = "a-b";
      builder = "/run/current-system/sw/bin/bash";
      args = [ "-c" "echo > $out" ];
    };
    failing = make "failing" "echo a line; echo another; exit 1";
    needing = make "needing" "echo ${drv} > $out";
    packages.SYSTEM = { default = drv; inherit of-input; };
    packages.x86_64-darwin.default = throw "this is for another machine";
    checks.SYSTEM.a = drv;
  };
}"#;

const INPUT: &str = r#"{ outputs = _: { n = "NUMBER"; drv = DERIVATION; }; }"#;
const IMPURE: &str = r#"{ inputs.input.url = "path:RUN/input"; outputs = _: { packages.SYSTEM.default = derivation { name = builtins.currentSystem; system = "a"; builder = "b"; }; }; }"#;

/// An expression for a derivation of this name.
fn derivation(name: &str) -> String {
    let builder = "outputs = [ \"out\" ]; builder = \"/run/current-system/sw/bin/bash\";";
    let script = "args = [ \"-c\" \"echo > $out\" ];";
    let system = format!("system = \"{}-linux\";", std::env::consts::ARCH);
    format!("derivation {{ name = \"{name}\"; {system} {builder} {script} }}")
}

/// Writes the files of the test of the options, which are used in `run`, to `template`.
fn write_examples(template: &Path, run: &Path) {
    let system = format!("{}-linux", std::env::consts::ARCH);
    let write = |name: &str, text: &str| {
        let path = template.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = text.replace("RUN", run.to_str().unwrap()).replace("SYSTEM", &system);
        fs::write(path, text).unwrap();
    };
    write("flake/flake.nix", FLAKE);
    for (directory, number) in [("input", "1"), ("other", "2")] {
        let text = INPUT.replace("DERIVATION", &derivation(&format!("drv-of-input-{number}")));
        write(&format!("{directory}/flake.nix"), &text.replace("NUMBER", number));
    }
    write("broken/flake.nix", "{ outputs = _: { n = throw \"a broken input\"; }; }");
    write("impure/flake.nix", IMPURE);
    write("flake/file.nix", &format!("{{ drv = {}; }}", derivation("of-file")));
    let function = derivation("f-${toString number}-${text}");
    let function = format!("{{ number ? 1, text ? \"b\" }}: {{ drv = {function}; }}");
    write("flake/function.nix", &function);
}

/// Whether each option does something, by the calls in the table.
#[test]
#[ignore = "runs nix"]
#[expect(clippy::too_many_lines, reason = "one set of files is for all calls")]
fn options() {
    let files = Files::with_store();
    let (template, run) = (files.path("template"), files.path("run"));
    write_examples(&template, &run);
    let call = |store: &str, arguments: &[String]| {
        let (program, arguments) = arguments.split_first().unwrap();
        let program = files.path("bin").join(program);
        let mut command = files.command(program.to_str().unwrap(), &run.join("flake"));
        if !arguments.iter().any(|argument| argument == "--store") {
            command.args(["--store", store]);
        }
        command.args(arguments);
        command.env("NIX_CONFIG", "substituters =").env("NIX_CONF_DIR", files.path("conf"));
        command.env("XDG_CACHE_HOME", files.path("cache")).env("HOME", files.path("home"));
        command.output().unwrap()
    };
    let start = || {
        if run.exists() {
            store::remove(&run).unwrap();
        }
        // The times of the files are in the result of some calls.
        assert!(Command::new("cp").arg("-a").args([&template, &run]).status().unwrap().success());
    };
    let text = |store: &str, arguments: &str| {
        let arguments: Vec<_> = shlex::split(arguments).unwrap();
        let output = call(store, &arguments);
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    start();
    let full = files.path("full");
    let source = text("daemon", "nix flake prefetch --json path:../other");
    let source: serde_json::Value = serde_json::from_str(&source).unwrap();
    let names = [
        ("FILE", text("daemon", "nix eval --raw .#file")),
        ("DRV", text("daemon", "nix eval --raw --apply '(it: it.drvPath)' .#unbuilt")),
        (
            "OTHER",
            text(full.to_str().unwrap(), "nix eval --raw --expr 'builtins.toFile \"other\" \"\"'"),
        ),
        ("FAILING", text("daemon", "nix eval --raw --apply '(it: it.drvPath)' .#failing")),
        ("EXPRESSION", format!("'{{ drv = {}; }}'", derivation("of-expression"))),
        ("HASH", HASH.to_owned()),
        ("SOURCE", source["storePath"].as_str().unwrap().to_owned()),
        ("RUN", run.to_str().unwrap().to_owned()),
        ("../full", full.to_str().unwrap().to_owned()),
    ];
    let replace =
        |text: &str| names.iter().fold(text.to_owned(), |it, (name, to)| it.replace(name, to));
    // Whether a call succeeds, what it prints, and the files that there are then with the lock file.
    let result = |arguments: &str| {
        start();
        let output = call("daemon", &shlex::split(&replace(arguments)).unwrap());
        let mut find = Command::new("find");
        find.arg(&run).args(["-name", "db", "-prune", "-o", "-printf", "%P %l\n"]);
        let files = String::from_utf8(find.output().unwrap().stdout).unwrap();
        let mut files: Vec<_> = files.lines().collect();
        files.sort_unstable();
        let lock = fs::read_to_string(run.join("flake/flake.lock")).unwrap_or_default();
        let [stdout, stderr] =
            [output.stdout, output.stderr].map(|it| String::from_utf8(it).unwrap());
        (output.status.success(), [stdout, stderr].join("\n"), [files.join("\n"), lock].join("\n"))
    };
    let (mut wrong, mut checked) = (Vec::new(), 0);
    for row in table::all().into_iter().chain(table::settings()) {
        let table::Row { command, option, shown, call } = row;
        let added = match shown {
            Shown::In(other) => {
                println!("{command} {option}: see the test `{other}`");
                continue;
            }
            Shown::Not(reason) => {
                println!("{command} {option}: {reason}");
                continue;
            }
            Shown::By(_, added, _)
            | Shown::Without(_, added, _)
            | Shown::Writes(_, added, _)
            | Shown::Omits(_, added, _)
            | Shown::Fails(_, added, _)
            | Shown::Works(_, added) => added,
        };
        // What follows `-c` is not for this program.
        let with = match call.split_once(" -c ") {
            Some((start, end)) => format!("{start} {added} -c {end}"),
            None => format!("{call} {added}"),
        };
        // The first one may build something, or write to a cache.
        let [_, without, with] = [&call, &call, &with].map(|call| result(call));
        let only = |one: &str, other: &str, text| {
            let text = replace(text);
            one.contains(&text) && !other.contains(&text)
        };
        let newly_fails = without.0 && !with.0;
        let is_shown = match shown {
            Shown::By(.., text) => only(&with.1, &without.1, text) && !newly_fails,
            Shown::Without(.., text) => only(&without.1, &with.1, text) && !newly_fails,
            Shown::Writes(.., text) => only(&with.2, &without.2, text) && !newly_fails,
            Shown::Omits(.., text) => only(&without.2, &with.2, text) && !newly_fails,
            Shown::Fails(.., text) => only(&with.1, &without.1, text) && newly_fails,
            _ => !without.0 && with.0,
        };
        checked += 1;
        if !is_shown {
            wrong.push(format!(
                "== {command} {option}: `{call}`\n{without:?}\nand `{added}`\n{with:?}"
            ));
        }
    }
    println!("{checked} options do something");
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// What the older programs change, and what they refuse instead of leaving it out.
#[test]
#[ignore = "runs nix"]
#[expect(clippy::too_many_lines, reason = "one store goes through all of it")]
fn older_programs_change_the_store() {
    let files = Files::new();
    let sandbox = files
        .run(
            "sh",
            &["-c", &format!("NIX_CONF_DIR=/etc/nix {} config show sandbox-paths", cpp_nix("nix"))],
        )
        .stdout;
    let sandbox = String::from_utf8(sandbox).unwrap();
    let shell = sandbox.split_whitespace().find(|path| path.starts_with("/bin/sh=")).unwrap();
    fs::create_dir(files.path("conf")).unwrap();
    fs::write(files.path("conf/nix.conf"), format!("sandbox-paths = {shell}\n")).unwrap();
    let store = files.path("store");
    let store = store.to_str().unwrap();
    let run = |program: &str, arguments: &[&str]| {
        let program = files.path("bin").join(program);
        let output =
            files.run(program.to_str().unwrap(), &[&["--store", store], arguments].concat());
        let text = [output.stdout, output.stderr].map(|it| String::from_utf8(it).unwrap());
        (output.status.code().unwrap(), text[0].trim().to_owned(), text[1].clone())
    };
    let add = |name: &str| {
        let text = format!("builtins.toFile \"{name}\" \"{}\"", files.path(name).display());
        run("nix", &["eval", "--raw", "--expr", &text]).1
    };
    let is_valid = |path: &str| run("nix-store", &["--check-validity", path]).0 == 0;
    let [profile, other] = ["profiles/a", "profiles/b"].map(|name| files.path(name));
    let [profile, other] = [&profile, &other].map(|path| path.to_str().unwrap());

    // The output `out` is not the first one.
    let text = "(derivation { name = \"m\"; system = builtins.currentSystem; builder = \"/bin/sh\"; \
                outputs = [ \"out\" \"bin\" ]; args = [ \"-c\" \"echo > $out; echo > $bin\" ]; }).drvPath";
    let derivation = run("nix", &["eval", "--impure", "--raw", "--expr", text]).1;
    let set = run("nix-env", &["-p", profile, "--set", &derivation]);
    assert_eq!(set.0, 0, "{set:?}");
    let first = fs::read_link(format!("{profile}-1-link")).unwrap();
    assert!(first.to_str().unwrap().ends_with("-m"), "{first:?}");

    // Another generation, which a dry run does not make.
    let kept = add("kept");
    assert_eq!(run("nix", &["build", "--dry-run", "--profile", profile, &kept]).0, 0);
    assert_eq!(run("nix-env", &["-p", profile, "--list-generations"]).1.lines().count(), 1);
    assert_eq!(run("nix-env", &["-p", profile, "--set", &kept]).0, 0);
    let relative = run("nix-env", &["-p", "../profiles/a", "--list-generations"]);
    assert_eq!((relative.0, relative.1.lines().count()), (0, 2));

    // These are about the whole store or the standard input.
    let unused = add("unused");
    for operation in ["--gc", "--load-db", "--import"] {
        assert_eq!(run("nix-store", &[operation, &kept]).0, 2, "{operation}");
    }
    assert!(is_valid(&unused));
    let roots = run("nix-store", &["--gc", "--print-roots"]).1;
    assert!(roots.contains(&format!("{profile}-2-link -> {kept}")), "{roots}");
    let live = run("nix-store", &["--gc", "--print-live"]).1;
    assert!(live.contains(&kept) && !live.contains(&unused), "{live}");
    assert_eq!(run("nix", &["store", "gc", "--max", "0"]).0, 0);
    assert!(is_valid(&unused));
    assert_eq!(run("nix-store", &["--delete", &kept]).0, 1, "a profile keeps it");
    assert_eq!(run("nix-store", &["--delete", &unused]).0, 0);
    assert!(!is_valid(&unused));
    let unused = add("unused");
    assert_eq!(run("nix-store", &["--gc"]).0, 0);
    assert!(is_valid(&kept) && !is_valid(&unused));

    // A profile that cannot be changed does not keep the others from it. The state of this user is there.
    let state = files.path("home/.local/state/nix/profiles");
    fs::create_dir_all(&state).unwrap();
    for name in ["old", "strange"] {
        let profile = state.join(name);
        for path in [&kept, first.to_str().unwrap()] {
            assert_eq!(run("nix-env", &["-p", profile.to_str().unwrap(), "--set", path]).0, 0);
        }
        let link = format!("{}-1-link", profile.display());
        assert!(
            Command::new("touch")
                .args(["-h", "-d", "3 days ago", &link])
                .status()
                .unwrap()
                .success()
        );
        let link = format!("{}-2-link", profile.display());
        assert!(
            Command::new("touch")
                .args(["-h", "-d", "2 days ago", &link])
                .status()
                .unwrap()
                .success()
        );
    }
    symlink(files.path("elsewhere"), state.join("strange.lock")).unwrap();
    assert_eq!(run("nix-collect-garbage", &["--delete-older-than", "0d"]).0, 2);
    let collected = run("nix-collect-garbage", &["--delete-older-than", "1d"]);
    assert_eq!(collected.0, 0, "{collected:?}");
    assert!(collected.2.contains("strange' stay"), "{collected:?}");
    assert!(!state.join("old-1-link").is_symlink() && state.join("strange-1-link").is_symlink());
    assert!(!files.path("elsewhere").exists());

    // An archive and a description of the store make paths valid again.
    let pipe = |from: &str, to: &str| {
        let text = format!(
            "{} --store {store} {from} | {} --store {other} {to}",
            cpp_nix("nix-store"),
            files.path("bin/nix-store").display()
        );
        let output = files.run("sh", &["-c", &text]);
        assert!(output.status.success(), "{output:?}");
    };
    let is_there = |path: &str| {
        files
            .run(
                files.path("bin/nix-store").to_str().unwrap(),
                &["--store", other, "--check-validity", path],
            )
            .status
            .success()
    };
    assert!(!is_there(&kept));
    pipe(&format!("--export {kept}"), "--import");
    assert!(is_there(&kept));
    let first = first.to_str().unwrap();
    let copy = files.run("cp", &["-a", &format!("{store}{first}"), &format!("{other}{first}")]);
    assert!(copy.status.success() && !is_there(first), "{copy:?}");
    pipe(&format!("--dump-db {first}"), "--load-db");
    assert!(is_there(first));
}

/// A source that changes is remembered for a time, but a lock file gets what is there now.
#[test]
fn a_lock_file_gets_the_present_source() {
    let files = Files::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let place = format!("file+http://{}/a", listener.local_addr().unwrap());
    thread::spawn(move || {
        for (number, stream) in listener.incoming().enumerate() {
            let mut stream = stream.unwrap();
            BufReader::new(&stream).lines().map_while(Result::ok).find(String::is_empty);
            let head = "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close";
            write!(stream, "{head}\r\n\r\n{number}").unwrap();
        }
    });
    fs::create_dir(files.path("top")).unwrap();
    let text = format!(
        "{{ inputs.a = {{ url = \"{place}\"; flake = false; }}; outputs = {{ self, a }}: {{ n = builtins.readFile a; }}; }}"
    );
    fs::write(files.path("top/flake.nix"), text).unwrap();
    let lock = files.path("top/flake.lock");
    let store = files.path("store");
    let nyx = |arguments: &[&str]| {
        files.nyx(
            &[&["--store", store.to_str().unwrap(), "--tarball-ttl", "1000"], arguments].concat(),
        )
    };
    let read = || nyx(&["eval", "--raw", "--no-write-lock-file", "../top#n"]);
    assert_eq!((read(), read()), ("0".to_owned(), "0".to_owned()));
    let refresh = ["eval", "--raw", "--no-write-lock-file", "--refresh", "../top#n"];
    assert_eq!((nyx(&refresh), read()), ("1".to_owned(), "1".to_owned()));
    nyx(&["flake", "lock", "../top"]);
    assert_eq!(read(), "2");
    nyx(&["flake", "lock", "../top", "--override-input", "a", &place]);
    assert_eq!(read(), "3");
    nyx(&["flake", "update", "--flake", "../top"]);
    assert_eq!(read(), "4");
    fs::remove_file(lock).unwrap();
    assert_eq!(read(), "4");
}

/// The store that gets paths looks into its own binary caches first.
#[test]
#[ignore = "runs nix"]
fn caches_of_the_other_store() {
    let files = Files::new();
    let (_process, url) = files.start_daemon("store");
    let path =
        files.nyx(&["--store", &url, "eval", "--raw", "--expr", "builtins.toFile \"a\" \"text\""]);
    let cache = files.path("binary-cache");
    let to = format!("file://{}", cache.display());
    let output = files.run("nix", &["copy", "--store", &url, "--to", &to, &path]);
    assert!(output.status.success(), "{output:?}");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let place = format!("http://{}", listener.local_addr().unwrap());
    let (sender, requests) = mpsc::channel();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut request = String::new();
            BufReader::new(&stream).read_line(&mut request).unwrap();
            let file = request.split(' ').nth(1).unwrap().trim_start_matches('/').to_owned();
            let contents = fs::read(cache.join(&file)).unwrap_or_default();
            let status = if contents.is_empty() { "404 Not Found" } else { "200 OK" };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                contents.len()
            );
            stream.write_all(&[head.as_bytes(), &contents].concat()).unwrap();
            sender.send(file).unwrap();
        }
    });
    let copy = |to: &str, options: &[&str]| {
        let to = files.path(to);
        let arguments = [
            &[
                "--store",
                &url,
                "--option",
                "substituters",
                &place,
                "copy",
                "--to",
                to.to_str().unwrap(),
                &path,
            ],
            options,
        ]
        .concat();
        let output = files.run(env!("CARGO_BIN_EXE_nyx"), &arguments);
        assert!(output.status.success(), "{output:?}");
        requests.try_iter().filter(|file| file.starts_with("nar/")).count()
    };
    assert_eq!(copy("first", &[]), 0);
    assert_eq!(copy("second", &["--substitute-on-destination"]), 1);

    // Without the network, no cache is asked. The sources of flakes are copied in the same way.
    let third = files.path("third");
    let third = third.to_str().unwrap();
    let get = |call: &[&str], options: &[&str]| {
        let settings = ["--store", third, "--option", "substituters", &place];
        let program = files.path("bin").join(call[0]);
        let arguments = [&call[1..], &[&path], &settings, options].concat();
        let output = files.run(program.to_str().unwrap(), &arguments);
        let messages = String::from_utf8(output.stderr).unwrap();
        (output.status.success(), requests.try_iter().count(), messages)
    };
    let profile = files.path("profile");
    let calls: [&[&str]; 3] = [
        &["nix", "build", "--no-link"],
        &["nix-store", "--realise"],
        &["nix-env", "--profile", profile.to_str().unwrap(), "--set"],
    ];
    for call in calls {
        for option in ["--offline", "--no-substitute"] {
            let (is_there, requests, messages) = get(call, &[option]);
            assert_eq!((is_there, requests), (false, 0), "{call:?} {option}: {messages}");
            assert!(messages.contains(&path), "{call:?} {option}: {messages}");
        }
        let (is_there, requests, messages) = get(call, &[]);
        assert!(is_there && requests > 0, "{call:?}: {messages}");
        for link in ["profile", "profile-1-link"] {
            fs::remove_file(files.path(link)).ok();
        }
        files.nyx(&["--store", third, "store", "delete", &path]);
    }

    // A daemon whose client says nothing about it.
    fs::create_dir(files.path("ssh")).unwrap();
    let ssh = files.path("ssh/ssh");
    let search = format!("{}:{}", files.path("ssh").display(), std::env::var("PATH").unwrap());
    for (option, expected) in [("--offline", false), ("", true)] {
        let daemon = files.path("bin/nix-daemon");
        let daemon = format!("{} --stdio --store {third} {option}", daemon.display());
        let script = format!("#!/bin/sh\nexec {daemon} --option substituters {place}\n");
        fs::write(&ssh, script).unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
        let mut client = files.command(env!("CARGO_BIN_EXE_nyx"), &files.path("flake"));
        client.args(["--store", "ssh-ng://there", "build", "--no-link", &path]);
        client.env("PATH", &search).env("NIX_CONF_DIR", files.path("conf"));
        let output = client.env_remove("NIX_CONFIG").output().unwrap();
        assert_eq!(output.status.success(), expected, "{output:?}");
        assert_eq!(requests.try_iter().count() > 0, expected, "{option}");
    }
}

/// The daemon of `localhost` is a command of this machine.
#[test]
fn the_daemon_of_localhost_starts_without_ssh() {
    let files = Files::new();
    let store = files.path("a store");
    let store = store.to_str().unwrap();
    let text = "builtins.toFile \"a\" \"\"";
    let path = files.nyx(&["--store", store, "eval", "--raw", "--expr", text]);
    fs::create_dir(files.path("ssh")).unwrap();
    fs::write(files.path("ssh/ssh"), "#!/bin/sh\necho 'this is ssh' >&2\nexit 1\n").unwrap();
    fs::set_permissions(files.path("ssh/ssh"), fs::Permissions::from_mode(0o755)).unwrap();
    let search = format!("{}:{}", files.path("ssh").display(), std::env::var("PATH").unwrap());
    let program = format!("{} --store '{store}'", files.path("bin/nix-daemon").display());
    for (host, uses_ssh) in [("localhost", false), ("me@localhost", true), ("localhost:22", true)] {
        let url = format!("ssh-ng://{host}?remote-program={}", program.replace(' ', "%20"));
        let mut client = files.command(env!("CARGO_BIN_EXE_nyx"), &files.path("flake"));
        client.args(["--store", &url, "path-info", &path]).env("PATH", &search);
        let output = client.output().unwrap();
        let messages = String::from_utf8_lossy(&output.stderr);
        assert_eq!(messages.contains("this is ssh"), uses_ssh, "{host}: {output:?}");
        assert_eq!(output.status.success(), !uses_ssh, "{host}: {output:?}");
    }
}

/// The settings that no output of a single call shows, by their effect on a store of nyx.
#[test]
#[ignore = "builds"]
fn settings_of_builds_and_collections() {
    let files = Files::new();
    let text = "let
      make = name: text: derivation {
        inherit name;
        system = builtins.currentSystem;
        builder = \"/bin/sh\";
        args = [ \"-c\" text ];
      };
      slow = make \"slow\" \"read -t 1 x <&2; echo > $out\";
    in {
      failing = make \"failing\" \"exit 1\";
      after-slow = make \"after-slow\" \"echo ${slow} > $out\";
      inherit slow;
      plain = make \"plain\" \"echo > $out\";
      reading = make \"reading\" \"read x < /other && echo $x > $out\";
    }";
    fs::write(files.path("builds.nix"), text).unwrap();
    let store = files.path("store");
    let run = |arguments: &[&str]| {
        let store = ["--store", store.to_str().unwrap()];
        let output = files.run(env!("CARGO_BIN_EXE_nyx"), &[&store, arguments].concat());
        let messages = String::from_utf8(output.stderr).unwrap();
        (output.status.success(), String::from_utf8(output.stdout).unwrap(), messages)
    };
    let get = |attribute: &str, function: &str| {
        let apply = format!("it: \"${{it.{function}}}\"");
        let result = run(&[
            "eval",
            "--impure",
            "--raw",
            "--file",
            "../builds.nix",
            attribute,
            "--apply",
            &apply,
        ]);
        assert!(result.0, "{result:?}");
        result.1
    };
    let is_valid = |path: &str| run(&["path-info", path]).0;
    let build = |attributes: &[&str], options: &[&str]| {
        run(&[&["build", "--impure", "--no-link", "--file", "../builds.nix"], attributes, options]
            .concat())
    };
    let link = |name: &str| files.path(name).to_str().unwrap().to_owned();
    let [plain, reading, slow, last] =
        ["plain", "reading", "slow", "after-slow"].map(|name| get(name, "outPath"));

    // Another build goes on after a failure.
    assert!(!build(&["failing", "after-slow"], &["-j", "2"]).0);
    assert!(!is_valid(&slow));
    assert!(!build(&["failing", "after-slow"], &["-j", "2", "--keep-going"]).0);
    assert!(is_valid(&last));

    let option = format!("/other={}", files.path("other").display());
    fs::write(files.path("other"), "text\n").unwrap();
    assert!(!build(&["reading"], &[]).0);
    let result = build(&["reading"], &["--extra-sandbox-paths", &option]);
    assert!(result.0 && is_valid(&reading), "{result:?}");

    // Nobody listens there.
    let place = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let cache = ["--substituters", &format!("http://{place}")];
    assert!(!build(&["plain"], &cache).0 && !is_valid(&plain));
    let result = build(&["plain"], &[&cache[..], &["--fallback"]].concat());
    assert!(result.0 && is_valid(&plain), "{result:?}");

    let derivation = get("plain", "drvPath");
    assert!(run(&["build", "--out-link", &link("output"), &plain]).0);
    let collect = |options: &[&str]| {
        assert!(run(&[&["store", "gc"], options].concat()).0);
        (is_valid(&derivation), is_valid(&plain))
    };
    assert_eq!(collect(&[]), (true, true));
    assert_eq!(collect(&["--no-keep-derivations"]), (false, true));
    assert_eq!(get("plain", "drvPath"), derivation);
    assert!(run(&["build", "--out-link", &link("derivation"), &derivation]).0);
    fs::remove_file(files.path("output")).unwrap();
    assert_eq!(collect(&["--keep-outputs"]), (true, true));
    assert_eq!(collect(&[]), (true, false));
}

/// The last line may have no end, also if the builder fails.
#[test]
#[ignore = "builds"]
fn each_line_of_a_builder_is_printed() {
    let files = Files::new();
    let store = files.path("store");
    for (end, status) in [("echo > $out", true), ("exit 1", false)] {
        let expression = format!(
            "derivation {{ name = \"test\"; system = builtins.currentSystem; builder = \"/bin/sh\";
             args = [ \"-c\" \"echo first; echo; echo -n second; read -t 1 x <&2; echo -n ' last'; {end}\" ]; }}"
        );
        let output = files.run(
            env!("CARGO_BIN_EXE_nyx"),
            &[
                "--store",
                store.to_str().unwrap(),
                "build",
                "--impure",
                "--no-link",
                "--print-build-logs",
                "--expr",
                &expression,
            ],
        );
        assert_eq!(output.status.success(), status, "{output:?}");
        let messages = String::from_utf8(output.stderr).unwrap();
        let lines: Vec<_> = messages.lines().filter_map(|it| it.strip_prefix("test> ")).collect();
        assert_eq!(lines, ["first", "", "second last"], "{messages}");
    }
}
