//! Compares the evaluator with the installed Nix.
//!
//! - `compare language <file>`: evaluates each case of the file with both and records the results of Nix in it.
//! - `compare nixpkgs <nixpkgs>`: the tests of `lib`, and the derivation paths of some packages and a NixOS system.
//! - `compare sample <nixpkgs> <count> [<seed>]`: the derivation paths of a random sample of the packages.
//!
//! Nix writes to a new store in the directory for temporary files. The program prints each difference, and fails
//! if there is one.

#[path = "../../../tests/cpp_nix.rs"]
mod cpp_nix;

use cpp_nix::cpp_nix;
use eval::{Arena, ErrorKind, Evaluator, Settings};
use rand::{SeedableRng as _, rngs::StdRng, seq::index};
use std::{
    fs,
    io::Write as _,
    path::Path,
    process::{Command, ExitCode, Stdio},
    time::{Duration, Instant},
};

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let differences = match arguments[..] {
        ["language", file] => language(Path::new(file)),
        ["nixpkgs", path] => nixpkgs(path),
        ["sample", nixpkgs, count] => sample(nixpkgs, count, rand::random()),
        ["sample", nixpkgs, count, seed] => {
            sample(nixpkgs, count, seed.parse().expect("a number as the seed"))
        }
        _ => panic!("see the documentation of the program for its arguments"),
    };
    println!("{differences} differences");
    if differences == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

/// Why an evaluation fails: the kind, if it is known, and the first line of the message.
#[derive(Debug)]
struct Failure(Option<ErrorKind>, String);

/// The value of an expression as JSON.
fn ours(expression: &str, directory: &Path) -> Result<String, Failure> {
    let arena = Arena::new();
    let system =
        format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS.replace("macos", "darwin"));
    let mut evaluator =
        Evaluator::new(&arena, Settings { system, ..Settings::default() }).expect("valid settings");
    let result = evaluator.expression(expression, directory);
    result.and_then(|thunk| evaluator.json(thunk)).map_err(|error| {
        let message = error.to_string();
        Failure(Some(error.kind()), message.lines().next().unwrap_or_default().to_owned())
    })
}

/// The same with Nix.
fn theirs(expression: &str, directory: &Path) -> Result<String, Failure> {
    let mut nix = Command::new(cpp_nix("nix-instantiate"))
        .args(["--eval", "--strict", "--json", "--read-write-mode", "-", "--store"])
        .arg(std::env::temp_dir().join(format!("compare-with-nix-{}", std::process::id())))
        .current_dir(directory)
        .env("NIX_PATH", "")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Nix is installed");
    nix.stdin
        .take()
        .expect("a pipe")
        .write_all(expression.as_bytes())
        .expect("Nix reads the expression");
    let output = nix.wait_with_output().expect("Nix runs");
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim_end().to_owned());
    }
    let errors = String::from_utf8_lossy(&output.stderr);
    let mut message = errors.lines().filter_map(|line| line.trim_start().strip_prefix("error: "));
    Err(Failure(None, message.next_back().unwrap_or_default().to_owned()))
}

/// A file has titles that start with `## `, and cases: an expression, then `=> ` and its value or `error`.
fn language(file: &Path) -> usize {
    let directory = file
        .parent()
        .expect("a file is in a directory")
        .canonicalize()
        .expect("the directory exists");
    let text = fs::read_to_string(file).expect("a readable file");
    let mut recorded = String::new();
    let mut expression = String::new();
    let (mut count, mut differences) = (0, 0);
    for line in text.lines() {
        if line.starts_with("## ") {
            recorded.push_str(line);
            recorded.push('\n');
        } else if line.starts_with("=> ") {
            let source = expression.trim_start_matches('\n').trim_end_matches('\n');
            let (ours, theirs) = (ours(source, &directory), theirs(source, &directory));
            if ours.as_ref().ok() != theirs.as_ref().ok() {
                differences += 1;
                println!("{source}\n  ours: {}\n  Nix:  {}", show(&ours), show(&theirs));
            }
            recorded.push_str(&expression);
            recorded.push_str("=> ");
            recorded.push_str(show(&theirs));
            recorded.push('\n');
            expression.clear();
            count += 1;
        } else {
            expression.push_str(line);
            expression.push('\n');
        }
    }
    fs::write(file, recorded).expect("a writable file");
    println!("{count} cases");
    differences
}

fn show(result: &Result<String, Failure>) -> &str {
    result.as_ref().map_or("error", String::as_str)
}

/// Compares the values of named expressions, and the time that they take.
fn compare(expressions: impl IntoIterator<Item = (String, String)>) -> usize {
    let mut differences = 0;
    let (mut equal, mut failed, mut unsupported) = (0, 0, 0);
    let mut times = [Duration::ZERO; 2];
    for (name, expression) in expressions {
        let mut run = |index: usize, evaluate: fn(&str, &Path) -> Result<String, Failure>| {
            let start = Instant::now();
            let result = evaluate(&expression, Path::new("/"));
            times[index] += start.elapsed();
            result
        };
        match (run(0, ours), run(1, theirs)) {
            (Ok(ours), Ok(theirs)) if ours == theirs => equal += 1,
            (Err(Failure(Some(ErrorKind::Unsupported), message)), _) => {
                unsupported += 1;
                println!("{name}\n  not supported: {message}");
            }
            (Err(ours), Err(theirs)) if is_same_failure(&ours, &theirs.1) => failed += 1,
            (ours, theirs) => {
                differences += 1;
                let show = |result: Result<String, Failure>| {
                    result.unwrap_or_else(|Failure(_, message)| format!("error: {message}"))
                };
                println!("{name}\n  ours: {}\n  Nix:  {}", show(ours), show(theirs));
            }
        }
    }
    println!(
        "{equal} equal values, {failed} equal errors, {unsupported} not supported; {:.1?} against {:.1?} of Nix",
        times[0], times[1]
    );
    differences
}

/// Whether Nix gives its `message` for the same reason.
fn is_same_failure(Failure(kind, ours): &Failure, message: &str) -> bool {
    match kind {
        Some(ErrorKind::Assertion) => message.starts_with("assertion '"),
        // The names of the types differ.
        _ if ours.starts_with("expected a set") => message.starts_with("expected a set"),
        _ => ours == message,
    }
}

fn package(nixpkgs: &str, name: &str) -> (String, String) {
    (name.to_owned(), format!("(import {nixpkgs} {{ }}).{name}.drvPath"))
}

fn nixpkgs(path: &str) -> usize {
    let system = format!(
        r#"(import {path}/nixos/lib/eval-config.nix {{
          system = builtins.currentSystem;
          modules = [
            {{
              boot.loader.grub.device = "nodev";
              fileSystems."/" = {{ device = "/dev/vda1"; fsType = "ext4"; }};
              system.stateVersion = "26.11";
            }}
          ];
        }}).config.system.build.toplevel.drvPath"#
    );
    let lib = format!("import {path}/lib/tests/misc.nix");
    let packages = ["stdenv", "hello", "python3", "firefox"].map(|name| package(path, name));
    compare([("lib".to_owned(), lib), ("NixOS".to_owned(), system)].into_iter().chain(packages))
}

fn sample(nixpkgs: &str, count: &str, seed: u64) -> usize {
    println!("seed {seed}");
    let names = ours(&format!("builtins.attrNames (import {nixpkgs} {{ }})"), Path::new("/"))
        .expect("the names");
    let names: Vec<String> = serde_json::from_str(&names).expect("a list of names");
    let count = count.parse().expect("a number of packages");
    let chosen = index::sample(&mut StdRng::seed_from_u64(seed), names.len(), count);
    compare(chosen.into_iter().map(|index| package(nixpkgs, &format!("\"{}\"", names[index]))))
}
