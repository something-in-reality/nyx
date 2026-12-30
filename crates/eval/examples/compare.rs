//! Compares the evaluator with the installed Nix.
//!
//! - `compare language <file>`: evaluates each case of the file with both and records the results of Nix in it.
//! - `compare packages <nixpkgs> <attribute>…`: the derivation paths of packages.
//! - `compare sample <nixpkgs> <count> [<seed>]`: those of a random sample of the attributes of nixpkgs.
//!
//! Nix writes to a store of its own in the directory for temporary files. A comparison that fails is printed, and the program then fails.

use eval::{Arena, Evaluator, Settings};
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
        ["packages", nixpkgs, ref names @ ..] => packages(nixpkgs, names),
        ["sample", nixpkgs, count] => sample(nixpkgs, count, rand::random()),
        ["sample", nixpkgs, count, seed] => {
            sample(nixpkgs, count, seed.parse().expect("a number as the seed"))
        }
        _ => panic!("see the documentation of the program for its arguments"),
    };
    println!("{differences} differences");
    if differences == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

/// The value of an expression as JSON, or none if the evaluation fails. The error goes to the standard error if the
/// environment has `VERBOSE`.
fn ours(expression: &str, directory: &Path) -> Option<String> {
    let arena = Arena::new();
    let system =
        format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS.replace("macos", "darwin"));
    let mut evaluator = Evaluator::new(&arena, Settings { system, search_path: Vec::new() });
    let result =
        evaluator.expression(expression, directory).and_then(|thunk| evaluator.json(thunk));
    if let Err(error) = &result
        && std::env::var_os("VERBOSE").is_some()
    {
        eprintln!("{}", evaluator.report(error));
    }
    result.ok()
}

/// The same with Nix.
fn theirs(expression: &str, directory: &Path) -> Option<String> {
    let mut nix = Command::new("nix-instantiate")
        .args(["--eval", "--strict", "--json", "--read-write-mode", "-", "--store"])
        .arg(std::env::temp_dir().join("compare-with-nix"))
        .current_dir(directory)
        .env("NIX_PATH", "")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("Nix is installed");
    nix.stdin
        .take()
        .expect("a pipe")
        .write_all(expression.as_bytes())
        .expect("Nix reads the expression");
    let output = nix.wait_with_output().expect("Nix runs");
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim_end().to_owned())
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
            if ours != theirs {
                differences += 1;
                println!(
                    "{source}\n  ours: {}\n  Nix:  {}",
                    show(ours.as_ref()),
                    show(theirs.as_ref())
                );
            }
            recorded.push_str(&expression);
            recorded.push_str("=> ");
            recorded.push_str(show(theirs.as_ref()));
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

fn show(result: Option<&String>) -> &str {
    result.map_or("error", String::as_str)
}

fn packages(nixpkgs: &str, names: &[&str]) -> usize {
    let mut differences = 0;
    let (mut equal, mut failed) = (0, 0);
    let mut times = [Duration::ZERO; 2];
    for name in names {
        let expression = format!("(import {nixpkgs} {{ }}).{name}.drvPath");
        let mut run = |index: usize, evaluate: fn(&str, &Path) -> Option<String>| {
            let start = Instant::now();
            let result = evaluate(&expression, Path::new("/"));
            times[index] += start.elapsed();
            result
        };
        match (run(0, ours), run(1, theirs)) {
            (None, None) => failed += 1,
            (ours, theirs) if ours == theirs => equal += 1,
            (ours, theirs) => {
                differences += 1;
                println!(
                    "{name}\n  ours: {}\n  Nix:  {}",
                    show(ours.as_ref()),
                    show(theirs.as_ref())
                );
            }
        }
    }
    println!(
        "{equal} equal paths, {failed} fail with both; {:.1?} against {:.1?} of Nix",
        times[0], times[1]
    );
    differences
}

fn sample(nixpkgs: &str, count: &str, seed: u64) -> usize {
    println!("seed {seed}");
    let names = ours(&format!("builtins.attrNames (import {nixpkgs} {{ }})"), Path::new("/"))
        .expect("the names");
    let names: Vec<String> = serde_json::from_str(&names).expect("a list of names");
    let count = count.parse().expect("a number of packages");
    let chosen = index::sample(&mut StdRng::seed_from_u64(seed), names.len(), count);
    let chosen: Vec<_> = chosen.into_iter().map(|index| format!("\"{}\"", names[index])).collect();
    packages(nixpkgs, &chosen.iter().map(String::as_str).collect::<Vec<_>>())
}
