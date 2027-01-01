//! Builds that are killed, that several processes do at once, and that cannot write.
//!
//! They need user namespaces and the shell of the installed Nix, so they run on request:
//! `cargo test -p build --test faults -- --ignored --nocapture`.

#![cfg(target_os = "linux")]
#![expect(clippy::unwrap_used, reason = "a failure of these tests is a panic")]

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead as _, BufReader, Read as _};
use std::path::Path;
use std::process::Command;
use std::slice;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use build::{Builder, Error, Options, Outcome};
use common::{RESULT, Root, add_derivation, build_command, options, outputs_of, silent_builder};
use rand::rngs::StdRng;
use rand::{RngExt as _, SeedableRng as _};
use rustix::process::{Pid, Signal, kill_process};
use store::{
    Algorithm, Build as _, ContentAddress, Event, Hash, LocalStore, Manage as _, Method, Outputs,
    Store as _, StorePath, nar,
};

/// Adds a derivation whose builder is a script of the shell.
fn add_script(store: &LocalStore, script: &str, inputs: BTreeSet<StorePath>) -> StorePath {
    add_derivation(store, "/bin/sh", &["-c", script], &[], inputs)
}

/// The processes whose arguments contain `text`, apart from this one.
fn processes(text: &str) -> Vec<Pid> {
    let mut processes = Vec::new();
    for entry in fs::read_dir("/proc").unwrap() {
        let entry = entry.unwrap();
        let Some(id) = entry.file_name().to_str().and_then(|name| name.parse().ok()) else {
            continue;
        };
        let arguments = fs::read(entry.path().join("cmdline")).unwrap_or_default();
        if String::from_utf8_lossy(&arguments).contains(text) {
            processes.push(Pid::from_raw(id).unwrap());
        }
    }
    processes
}

/// Checks that all valid paths have the contents and references that are registered, and that no
/// process with `root` in its arguments runs.
fn check(root: &Path) {
    let end = Instant::now() + Duration::from_secs(5);
    // The directory of the store is not among the arguments of builders, but `root` is that of the
    // program for the sandbox.
    while !processes(root.to_str().unwrap()).is_empty() {
        assert!(Instant::now() < end, "processes remain");
        thread::sleep(Duration::from_millis(10));
    }
    let store = LocalStore::open(root).unwrap();
    for path in store.paths().unwrap() {
        let info = store.info(&path).unwrap().unwrap();
        assert_eq!(nar::hash(&store.real_path(&path)).unwrap(), (info.nar_hash, info.nar_size));
        for reference in info.references {
            assert!(store.is_valid(&reference).unwrap());
        }
    }
}

fn outputs(store: &LocalStore, path: &StorePath) -> Vec<StorePath> {
    store.derivation(path).unwrap().output_paths().unwrap().into_values().collect()
}

/// Which of the processes of a build is killed.
#[derive(Clone, Copy, Debug)]
enum Victim {
    Main(Signal),
    Supervisor,
    Builder,
}

#[test]
#[ignore = "runs builders"]
fn killed() {
    let root = Root::new();
    let store = LocalStore::open(root.path()).unwrap();
    // It shows the processes of the builder. Reading from the terminal never ends.
    let marker = format!("marker-{}", std::process::id());
    let script = format!(
        "echo {marker} > $out; (read x <&2) & (read x <&2) & echo ready; read -t 1 x <&2; echo b >> $out"
    );
    let path = add_script(&store, &script, BTreeSet::new());
    let output = store.real_path(&outputs(&store, &path)[0]);
    for victim in [
        Victim::Main(Signal::KILL),
        Victim::Main(Signal::TERM),
        Victim::Supervisor,
        Victim::Builder,
    ] {
        let mut process =
            build_command(root.path(), slice::from_ref(&path), false).spawn().unwrap();
        let mut lines = BufReader::new(process.stdout.take().unwrap()).lines().map(Result::unwrap);
        assert!(lines.any(|line| line.contains("ready")));
        let id = Pid::from_child(&process);
        let program = root.path().join("nyx-sandbox");
        match victim {
            Victim::Main(signal) => kill_process(id, signal).unwrap(),
            Victim::Supervisor => {
                let supervisor = processes(program.to_str().unwrap())[0];
                kill_process(supervisor, Signal::KILL).unwrap();
            }
            Victim::Builder => {
                // The first process, which has the lowest number, ends the others.
                let processes = processes(&marker);
                let first = processes.iter().min_by_key(|id| id.as_raw_nonzero()).unwrap();
                kill_process(*first, Signal::KILL).unwrap();
            }
        }
        let status = process.wait().unwrap();
        let result = lines.find_map(|line| line.strip_prefix(RESULT).map(str::to_owned));
        println!("{victim:?}: {status}, {result:?}");
        assert_ne!(result.as_deref(), Some("built"));
        let end = Instant::now() + Duration::from_secs(5);
        while !processes(&marker).is_empty() {
            assert!(Instant::now() < end, "the builder still runs");
            thread::sleep(Duration::from_millis(10));
        }
        check(root.path());
        assert!(!output.exists());
    }
    let result = build_command(root.path(), slice::from_ref(&path), false).output().unwrap();
    assert!(String::from_utf8(result.stdout).unwrap().contains("result: built"));
    check(root.path());
    assert_eq!(fs::read_to_string(output).unwrap(), format!("{marker}\nb\n"));
}

/// Derivations of which each needs the one before.
fn chain(store: &LocalStore, length: usize, script: &str) -> Vec<StorePath> {
    let mut paths: Vec<StorePath> = Vec::new();
    for number in 0..length {
        let inputs = paths.last().cloned().into_iter().collect();
        paths.push(add_script(store, &format!("{script} # {number}"), inputs));
    }
    paths
}

#[test]
#[ignore = "runs builders"]
fn killed_at_random_times() {
    let seed = std::env::var("SEED").map_or_else(|_| rand::random(), |seed| seed.parse().unwrap());
    println!("SEED={seed}");
    let mut random = StdRng::seed_from_u64(seed);
    let (mut kills, mut stores) = (0, 0);
    while kills < 600 {
        kills += kill_until_built(&mut random);
        stores += 1;
    }
    println!("{kills} processes killed, {stores} stores built");
}

/// Builds derivations with processes that are killed until one completes, and returns the number of
/// those that were killed.
///
/// Every fourth process on average is killed only after it has completed a build, so this ends at
/// any speed of the machine.
fn kill_until_built(random: &mut StdRng) -> usize {
    let root = Root::new();
    let store = LocalStore::open(root.path()).unwrap();
    let script = format!("for i in {}; do echo $i $out; done > $out", "x ".repeat(3000));
    let paths = chain(&store, 150, &script);
    let last = &paths[paths.len() - 1..];
    let built = || store.paths().unwrap().len();
    // How long the last process of which this is known took to complete a build.
    let mut time = Duration::from_millis(100);
    let mut kills = 0;
    loop {
        let before = built();
        let start = Instant::now();
        let mut process = build_command(root.path(), last, false).spawn().unwrap();
        if random.random_bool(0.25) {
            while built() == before && process.try_wait().unwrap().is_none() {
                thread::sleep(Duration::from_millis(1));
            }
            time = start.elapsed();
        }
        thread::sleep(time.mul_f64(random.random_range(0.0..1.5)));
        if let Some(status) = process.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        process.kill().unwrap();
        process.wait().unwrap();
        kills += 1;
        check(root.path());
    }
    for path in &paths {
        assert!(outputs(&store, path).iter().all(|output| store.is_valid(output).unwrap()));
    }
    kills
}

#[test]
#[ignore = "runs builders"]
fn several_processes() {
    let root = Root::new();
    let store = LocalStore::open(root.path()).unwrap();
    let paths = chain(&store, 20, "echo started; echo > $out");
    let processes: Vec<_> = (0..5)
        .map(|_| build_command(root.path(), &paths[paths.len() - 1..], false).spawn().unwrap())
        .collect();
    let mut builds = 0;
    for process in processes {
        let output = String::from_utf8(process.wait_with_output().unwrap().stdout).unwrap();
        assert!(output.contains("result: built"), "{output}");
        builds += output.matches("started").count();
    }
    assert_eq!(builds, paths.len());
    check(root.path());
}

/// Builds in a mount namespace in which `script` has changed the store at `$1`. Returns the output,
/// after which come the names in the store.
fn build_after(script: &str, root: &Path, paths: &[StorePath]) -> String {
    let command = build_command(root, paths, false);
    let mut changed = Command::new("unshare");
    changed
        .args(["--map-current-user", "--keep-caps", "--mount", "sh", "-c"])
        .arg(format!("set -e; {script}; root=$1; shift; \"$@\"; ls $root/nix/store"))
        .args(["sh".as_ref(), root.as_os_str(), command.get_program()])
        .args(command.get_args());
    for (name, value) in command.get_envs() {
        changed.env(name, value.unwrap());
    }
    let output = changed.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// Adds a derivation like that at `path`, whose output is fixed.
fn fix_output(store: &LocalStore, path: &StorePath, contents: &str) -> StorePath {
    let mut derivation = store.derivation(path).unwrap();
    let hash = Hash::of(Algorithm::Sha256, contents.as_bytes());
    derivation.outputs = Outputs::Fixed(ContentAddress { method: Method::Flat, hash });
    let output = derivation.output_paths().unwrap()["out"].to_string();
    derivation.environment.insert("out".into(), output.into());
    store.add_derivation(&derivation).unwrap()
}

#[test]
#[ignore = "runs builders"]
fn store_that_cannot_be_written() {
    let root = Root::new();
    let store = LocalStore::open(root.path()).unwrap();
    let small = add_script(&store, "echo > $out", BTreeSet::new());
    let filling = "while echo 123456789012345678901234567890; do :; done";
    let filling = add_script(&store, &format!("{filling} > $out; exit 1"), BTreeSet::new());
    // The builder has enough space, and the copy that is registered does not.
    let script =
        format!("for i in {}; do echo {}; done > $out", "x ".repeat(3000), "x".repeat(999));
    let copied = add_script(&store, &script, BTreeSet::new());
    let copied = fix_output(&store, &copied, "x\n");
    let read_only = "mount --bind $1/nix/store $1/nix/store; mount -o remount,bind,ro $1/nix/store";
    let full = "mkdir $1/new; mount -t tmpfs -o size=12m none $1/new; cp -a $1/nix/. $1/new; \
                mount --move $1/new $1/nix";
    let output = build_after(read_only, root.path(), slice::from_ref(&small));
    println!("{output}");
    assert!(!output.contains("result: built"));
    let output = build_after(full, root.path(), &[filling, copied, small]);
    println!("{output}");
    let results = output.lines().filter_map(|line| line.strip_prefix(RESULT));
    assert_eq!(results.map(|result| result == "built").collect::<Vec<_>>(), [false, false, true]);
    assert_eq!(output.lines().filter(|line| line.ends_with("-test")).count(), 1);
}

#[test]
#[ignore = "runs builders"]
fn second_build() {
    let root = Root::new();
    let store = Arc::new(LocalStore::open(root.path()).unwrap());
    let equal = add_script(&store, "echo > $out", BTreeSet::new());
    let different = add_script(&store, "read x < /proc/uptime; echo $x > $out", BTreeSet::new());
    for path in [&equal, &different] {
        let builder = silent_builder(&store, options());
        assert!(builder.check(path).is_err());
        builder.realise(&outputs_of(&store, path)).unwrap();
    }
    let builder = silent_builder(&store, options());
    builder.check(&equal).unwrap();
    let error = builder.check(&different).unwrap_err();
    let Error::NotReproducible(paths) = error else { panic!("{error}") };
    assert_eq!(Vec::from_iter(paths), outputs(&store, &different));
    check(root.path());
}

/// What needs a failed build fails, and other builds end or go on.
#[test]
#[ignore = "runs builders"]
fn failures() {
    for keep_going in [false, true] {
        let root = Root::new();
        let store = Arc::new(LocalStore::open(root.path()).unwrap());
        let slow = if keep_going { "echo > $out" } else { "read -t 60 x <&2; echo > $out" };
        let slow = add_script(&store, slow, BTreeSet::new());
        let failing = add_script(&store, "read -t 1 x <&2; echo reason; exit 3", BTreeSet::new());
        let needing = add_script(&store, "echo > $out", [failing.clone(), slow.clone()].into());
        let options = Options { jobs: 2, keep_going, ..options() };
        let builder = silent_builder(&store, options);
        let paths = [&slow, &needing].map(|path| outputs_of(&store, path).pop_first().unwrap());
        let start = Instant::now();
        let outcomes = builder.realise_each(&paths.iter().cloned().collect()).unwrap();
        assert!(start.elapsed() < Duration::from_secs(30));
        let [slow, needing] = paths.map(|path| outcomes[&path].clone());
        println!("{slow:?}, {needing:?}");
        assert_eq!(matches!(slow, Outcome::Built(_)), keep_going);
        assert_eq!(matches!(slow, Outcome::Stopped), !keep_going);
        let Outcome::Failed(error) = needing else { panic!("{needing:?}") };
        assert!(matches!(&*error, Error::Dependencies { count: 1, .. }), "{error}");

        let error = builder.realise(&outputs_of(&store, &failing)).unwrap_err().to_string();
        assert!(error.contains("exit code 3") && error.contains("> reason"), "{error}");
        check(root.path());
    }
}

/// A builder ends after the time that it has, whether or not it writes, and no earlier.
#[test]
#[ignore = "runs builders"]
fn limits() {
    let seconds = |seconds| Some(Duration::from_secs(seconds));
    let steps = "for i in 1 2 3 4 5; do echo; read -t 1 x <&2; done; echo > $out";
    for (script, timeout, max_silent_time, reason) in [
        ("read -t 60 x <&2", None, seconds(2), "timed out after 2 seconds of silence"),
        ("read -t 60 x <&2", seconds(1), seconds(20), "timed out after 1 seconds"),
        ("while :; do echo a; done", seconds(2), seconds(1), "timed out after 2 seconds"),
        (steps, seconds(60), seconds(3), ""),
        ("echo > $out", seconds(u64::MAX), seconds(u64::MAX), ""),
        ("echo > $out", seconds(u64::MAX / 4), seconds(1 << 40), ""),
    ] {
        let root = Root::new();
        let store = Arc::new(LocalStore::open(root.path()).unwrap());
        let path = add_script(&store, script, BTreeSet::new());
        let options = Options { timeout, max_silent_time, ..options() };
        let start = Instant::now();
        let result = silent_builder(&store, options).realise(&outputs_of(&store, &path));
        println!("{script}: {result:?} after {:?}", start.elapsed());
        assert!(start.elapsed() < Duration::from_secs(20));
        assert!(script != steps || start.elapsed() > Duration::from_secs(4), "it did not wait");
        match result {
            Ok(()) => assert_eq!(reason, "", "it has no end"),
            Err(error) => assert!(!reason.is_empty() && error.to_string().ends_with(reason)),
        }
        check(root.path());
    }
}

/// What a builder has written before it is ended is in its output, also if nobody has read it by then.
#[test]
#[ignore = "runs builders"]
fn output_of_a_builder_that_is_ended() {
    for timeout in [Some(Duration::from_secs(2)), None] {
        let root = Root::new();
        let store = Arc::new(LocalStore::open(root.path()).unwrap());
        let script = "echo first; read -t 1 x <&2; echo second; echo -n last; read -t 60 x <&2";
        let path = add_script(&store, script, BTreeSet::new());
        let mut paths = outputs_of(&store, &path);
        if timeout.is_none() {
            let failing = add_script(&store, "read -t 2 x <&2; exit 1", BTreeSet::new());
            paths.extend(outputs_of(&store, &failing));
        }
        let lines = Arc::new(Mutex::new(Vec::new()));
        let log = {
            let lines = lines.clone();
            move |event: Event<'_>| {
                let Event::Output(_, line) = event else { return };
                lines.lock().unwrap().push(String::from_utf8(line.to_owned()).unwrap());
                if line == b"first" {
                    // The builder is ended meanwhile.
                    thread::sleep(Duration::from_secs(4));
                }
            }
        };
        let options = Options { jobs: 2, timeout, ..options() };
        Builder::new(store.clone(), options, Box::new(log)).realise(&paths).unwrap_err();
        let expected = ["first", "second", "last"];
        assert_eq!(*lines.lock().unwrap(), expected, "{timeout:?}");
        let mut log = String::new();
        build::open_log(&*store, &path).unwrap().read_to_string(&mut log).unwrap();
        assert_eq!(log, expected.join("\n"));
        check(root.path());
    }
}

/// Only the sandbox of macOS has rules that a derivation could add to.
#[test]
#[ignore = "runs builders"]
fn rules_for_the_sandbox() {
    let root = Root::new();
    let store = Arc::new(LocalStore::open(root.path()).unwrap());
    let environment = [("__sandboxProfile", "(allow default)".to_owned())];
    let arguments = ["-c", "echo > $out"];
    let path = add_derivation(&store, "/bin/sh", &arguments, &environment, BTreeSet::new());
    silent_builder(&store, options()).realise(&outputs_of(&store, &path)).unwrap();
    check(root.path());
}

/// A builder that does not exist is one that fails, as in Nix.
#[test]
#[ignore = "runs builders"]
fn missing_builder() {
    let root = Root::new();
    let store = Arc::new(LocalStore::open(root.path()).unwrap());
    let derivation = add_derivation(&store, "missing", &[], &[], BTreeSet::new());
    let builder = silent_builder(&store, options());
    let error = builder.realise(&outputs_of(&store, &derivation)).unwrap_err().to_string();
    assert!(error.contains("builder failed with exit code 1"), "{error}");
    assert!(error.contains("> error: missing: No such file or directory"), "{error}");
    check(root.path());
}

/// Nothing of a build runs on as its user, which the next build gets, even if the supervisor alone is killed and the
/// builder has seen to it that it does not end then.
#[test]
#[ignore = "runs builders and needs subordinate ids"]
fn builder_that_outlives_its_supervisor() {
    let root = Root::new();
    let store = LocalStore::open(root.path()).unwrap();
    // The loader runs the program with libraries that are elsewhere in the sandbox.
    let program = "/run/current-system/sw/bin/setpriv";
    let libraries = Command::new("ldd").arg(program).output().unwrap().stdout;
    let libraries = String::from_utf8(libraries).unwrap();
    let mut tools = format!("/tools/setpriv={program}");
    for path in libraries.split_whitespace().filter(|word| word.starts_with("/nix/store")) {
        let name = Path::new(path).file_name().unwrap().to_str().unwrap();
        let place = if name.starts_with("ld-linux") { "loader" } else { name };
        tools.extend([" /tools/", place, "=", path]);
    }
    let marker = format!("hostile-{}", rand::random::<u32>());
    let script = format!(
        "exec /tools/loader --library-path /tools /tools/setpriv --pdeathsig clear \
         /bin/sh -c 'while :; do :; done' {marker}"
    );
    let path = add_script(&store, &script, BTreeSet::new());
    let mut command = build_command(root.path(), &[path], true);
    let building = command.env("TEST_TOOLS", tools).spawn().unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    let find = || {
        let mut found = processes(&marker);
        // The script itself has the marker in its arguments, too.
        found.retain(|id| {
            let path = format!("/proc/{}/comm", id.as_raw_nonzero());
            fs::read_to_string(path).is_ok_and(|name| name.trim() == "sh")
        });
        found
    };
    while find().is_empty() {
        assert!(Instant::now() < end, "the builder does not start");
        thread::sleep(Duration::from_millis(10));
    }
    let sandbox = root.path().join(common::SANDBOX);
    for id in processes(sandbox.to_str().unwrap()) {
        let path = format!("/proc/{}/cmdline", id.as_raw_nonzero());
        let arguments = fs::read(path).unwrap();
        if arguments.split(|byte| *byte == 0).filter(|it| !it.is_empty()).count() == 1 {
            kill_process(id, Signal::KILL).unwrap();
        }
    }
    let output = building.wait_with_output().unwrap();
    let output = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(output.contains("the supervisor was killed"), "{output}");
    let left = find();
    for id in &left {
        let _ = kill_process(*id, Signal::KILL);
    }
    assert!(left.is_empty(), "the builder runs on");
}
