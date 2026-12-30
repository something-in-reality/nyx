//! Comparisons with the store that Nix keeps on this machine, which they only read.
//!
//! They need such a machine and take minutes, so they run on request:
//! `cargo test --release --test nix -- --ignored --nocapture`.

#![expect(clippy::unwrap_used, reason = "a failure of these tests is a panic")]

use std::collections::BTreeMap;
use std::fs;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use store::{Derivation, HashModulo, Outputs, STORE_DIR, StorePath};

/// Calls `check` with each item, on all cores, and panics if any check fails.
fn compare<T: Sync>(what: &str, items: &[T], check: impl Fn(&T) -> Result<(), String> + Sync) {
    let next = AtomicUsize::new(0);
    let failures = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..thread::available_parallelism().unwrap().get() {
            scope.spawn(|| {
                while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
                    if let Err(failure) = check(item) {
                        failures.lock().unwrap().push(failure);
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    println!("{what}: {} compared, {} differ", items.len(), failures.len());
    assert!(failures.is_empty(), "{:#?}", &failures[..failures.len().min(10)]);
}

#[test]
#[ignore = "reads /nix/store"]
fn derivations() {
    let derivations: Vec<StorePath> = fs::read_dir(STORE_DIR)
        .unwrap()
        .filter_map(|entry| StorePath::from_base_name(entry.unwrap().file_name().to_str()?).ok())
        .filter(|path| path.derivation_name().is_some())
        .collect();
    let parsed = Mutex::new(BTreeMap::new());
    compare("contents and paths of derivations", &derivations, |path| {
        let contents = fs::read(path.to_string()).map_err(|error| error.to_string())?;
        let derivation = Derivation::parse(path.derivation_name().unwrap(), &contents)
            .map_err(|error| format!("{path}: {error}"))?;
        if derivation.to_bytes().unwrap() != contents || derivation.path().unwrap() != *path {
            return Err(path.to_string());
        }
        parsed.lock().unwrap().insert(path.clone(), derivation);
        Ok(())
    });

    let parsed = parsed.into_inner().unwrap();
    let mut modulo = HashModulo::default();
    let mut outputs = 0;
    for (path, derivation) in &parsed {
        if let Outputs::InputAddressed(paths) = &derivation.outputs {
            let names = paths.keys().map(String::as_str);
            let computed =
                modulo.output_paths(derivation, names, |path| Ok(parsed[path].clone())).unwrap();
            assert_eq!(&computed, paths, "{path}");
            outputs += paths.len();
        }
    }
    println!("paths of outputs: {outputs} compared, 0 differ");
}
