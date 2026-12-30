//! Evaluates an expression and prints it as JSON, or the path of its derivation.
//!
//! `eval [--drv] (--expr <expression> | <file>) [<attribute path>] [<directory>]`
//!
//! With a directory, the derivations that the evaluation made are written there.

use eval::{Arena, Evaluator, Object, Settings};
use std::{path::Path, process::ExitCode};

fn main() -> ExitCode {
    let mut arguments: Vec<String> = std::env::args().skip(1).collect();
    let mut flag = |name: &str| {
        let position = arguments.iter().position(|argument| argument == name);
        position.map(|position| arguments.remove(position)).is_some()
    };
    let (derivation, is_text) = (flag("--drv"), flag("--expr"));
    let directory = std::env::current_dir().expect("a working directory");
    let arena = Arena::new();
    let system =
        format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS.replace("macos", "darwin"));
    let mut evaluator = Evaluator::new(&arena, Settings { system, search_path: Vec::new() });
    let source = arguments.first().expect("an expression or a file");
    let loaded = if is_text {
        evaluator.expression(source, &directory)
    } else {
        evaluator.file(&directory.join(Path::new(source)))
    };
    let path: Vec<_> = arguments
        .get(1)
        .iter()
        .flat_map(|path| path.split('.'))
        .filter(|name| !name.is_empty())
        .collect();
    let result = loaded.and_then(|thunk| evaluator.attribute(thunk, &path)).and_then(|thunk| {
        if derivation {
            evaluator.derivation_path(thunk).map(|path| path.to_string())
        } else {
            evaluator.json(thunk)
        }
    });
    match result {
        Ok(text) => {
            println!("{text}");
            for (path, object) in evaluator.objects() {
                if let (Some(directory), Object::Derivation(derivation)) =
                    (arguments.get(2), object)
                {
                    let contents =
                        derivation.to_bytes().expect("the evaluator made a valid derivation");
                    std::fs::write(Path::new(directory).join(path.base_name()), contents)
                        .expect("a writable directory");
                }
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{}", evaluator.report(&error));
            ExitCode::FAILURE
        }
    }
}
