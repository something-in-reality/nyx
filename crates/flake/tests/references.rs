//! Evaluates the cases of `references.txt`, whose results are those of Nix.

use eval::{Arena, Evaluator, Settings};
use flake::Flakes;
use std::{path::Path, rc::Rc, sync::Arc};
use store::LocalStore;

#[test]
fn references_have_the_results_of_nix() {
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(LocalStore::open(directory.path().join("store")).unwrap());
    let flakes = Rc::new(Flakes::new(store, directory.path().join("cache")).unwrap());
    let mut expression = String::new();
    let mut differences = Vec::new();
    for line in include_str!("references.txt").lines().filter(|line| !line.starts_with("## ")) {
        let Some(expected) = line.strip_prefix("=> ") else {
            expression.push_str(line);
            continue;
        };
        let arena = Arena::new();
        let settings = Settings { sources: Some(flakes.clone()), ..Settings::default() };
        let mut evaluator = Evaluator::new(&arena, settings).unwrap();
        let result = evaluator
            .expression(&expression, Path::new("/"))
            .and_then(|thunk| evaluator.json(thunk));
        let is_same = result.as_ref().map_or("error", String::as_str) == expected;
        if !is_same {
            let result = result.unwrap_or_else(|error| format!("error: {error}"));
            differences.push(format!("{expression}\n  is {result}\n  not {expected}"));
        }
        expression.clear();
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}
