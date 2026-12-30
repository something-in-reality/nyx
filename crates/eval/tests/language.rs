//! Evaluates the cases of `language.txt`, whose results are those of Nix. `examples/compare.rs` records them.

use eval::{Arena, Evaluator, Settings};
use std::path::Path;

#[test]
fn cases_have_the_results_of_nix() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut expression = String::new();
    let mut differences = Vec::new();
    for line in include_str!("language.txt").lines().filter(|line| !line.starts_with("## ")) {
        let Some(expected) = line.strip_prefix("=> ") else {
            expression.push_str(line);
            expression.push('\n');
            continue;
        };
        let arena = Arena::new();
        let settings = Settings { system: "x86_64-linux".into(), ..Settings::default() };
        let mut evaluator = Evaluator::new(&arena, settings).unwrap();
        let result =
            evaluator.expression(&expression, &directory).and_then(|thunk| evaluator.json(thunk));
        let result = result.unwrap_or_else(|_| "error".into());
        if result != expected {
            differences.push(format!("{}\n  is {result}\n  not {expected}", expression.trim()));
        }
        expression.clear();
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}
