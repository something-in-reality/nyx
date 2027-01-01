//! Evaluations that read the outputs of derivations.

#![expect(clippy::unwrap_used, reason = "a failure of these tests is a panic")]

use eval::{Arena, ErrorKind, Evaluator, Settings};
use std::{
    collections::BTreeSet,
    path::Path,
    sync::{Arc, Mutex},
};
use store::{
    Algorithm, Build, DerivingPath, Error, Hash, LocalStore, Manage as _, Missing, PathInfo,
    Result, Signatures, Store, StorePath, nar,
};

/// A builder whose outputs are files with the expression `[ (import <output of the first input>) ]`, or `1`.
#[derive(Debug)]
struct FakeBuilder {
    store: Arc<LocalStore>,
    builds: Mutex<Vec<String>>,
}

impl Build for FakeBuilder {
    fn store(&self) -> &dyn Store {
        &*self.store
    }

    fn missing(&self, _paths: &BTreeSet<DerivingPath>) -> Result<Missing> {
        Ok(Missing::default())
    }

    fn realise(&self, paths: &BTreeSet<DerivingPath>) -> Result<()> {
        for path in paths {
            let DerivingPath::Output { derivation: path, .. } = path else { continue };
            let derivation = self.store.derivation(path)?;
            if self.store.is_valid(&derivation.output_paths()?["out"])? {
                continue;
            }
            let inputs = derivation.input_derivations.keys().cloned();
            let output = |derivation| DerivingPath::Output { derivation, output: "out".into() };
            self.realise(&inputs.map(output).collect())?;
            self.builds.lock().unwrap().push(derivation.name.clone());
            let mut contents = "1".to_owned();
            let mut references = BTreeSet::new();
            for input in derivation.input_derivations.keys() {
                let input = self.store.derivation(input)?.output_paths()?["out"].clone();
                contents = format!("[ (import {input}) ]");
                references.insert(input);
            }
            let archive = nar::of_file(contents.as_bytes());
            let info = PathInfo {
                path: derivation.output_paths()?["out"].clone(),
                nar_hash: Hash::of(Algorithm::Sha256, &archive),
                nar_size: archive.len() as u64,
                references,
                deriver: Some(path.clone()),
                signatures: Vec::new(),
                content_address: None,
                is_built_here: true,
            };
            self.store.add_all(&[info], Signatures::Ignored, &mut |_, writer| {
                writer.write_all(&archive).map_err(Error::Stream)
            })?;
        }
        Ok(())
    }
}

const EXPRESSION: &str = r#"
  let
    build = name: input: derivation { inherit name input; system = "x"; builder = "b"; };
    first = build "first" ./.;
    second = build "second" (import first + 1);
  in
  [ (import "${build "third" first}") (import second) (builtins.readFile second) "${second}" ]
"#;

#[test]
fn outputs_are_built_when_they_are_read() {
    let directory = tempfile::tempdir().unwrap();
    let sources = directory.path().join("sources");
    std::fs::create_dir(&sources).unwrap();
    for is_pure in [false, true] {
        let root = directory.path().join(format!("store-{is_pure}"));
        let store = Arc::new(LocalStore::open(root).unwrap());
        let builder = Arc::new(FakeBuilder { store: store.clone(), builds: Mutex::default() });
        let settings = Settings {
            store: Some(store.clone()),
            builder: Some(builder.clone()),
            is_pure,
            ..Settings::default()
        };
        let arena = Arena::new();
        let mut evaluator = Evaluator::new(&arena, settings).unwrap();
        // A pure evaluation cannot read `sources`.
        let expression = if is_pure { &EXPRESSION.replace("./.", "\"\"") } else { EXPRESSION };
        let value = evaluator.expression(expression, &sources).unwrap();
        let json = evaluator.json(value).unwrap();
        assert!(json.starts_with(r#"[[1],1,"1","/nix/store/"#), "{json}");
        assert_eq!(*builder.builds.lock().unwrap(), ["first", "third", "second"]);
    }
}

#[test]
fn without_a_builder_outputs_cannot_be_read() {
    let arena = Arena::new();
    let mut evaluator = Evaluator::new(&arena, Settings::default()).unwrap();
    let expression = EXPRESSION.replace("./.", "\"\"");
    let value = evaluator.expression(&expression, Path::new("/")).unwrap();
    assert_eq!(evaluator.json(value).unwrap_err().kind(), ErrorKind::Unsupported);
}

#[test]
fn the_builder_builds_in_the_store_of_the_evaluation() {
    let directory = tempfile::tempdir().unwrap();
    let open = |name| Arc::new(LocalStore::open(directory.path().join(name)).unwrap());
    let builder = Arc::new(FakeBuilder { store: open("a"), builds: Mutex::default() });
    let new = |store| {
        let builder = Some(builder.clone() as Arc<dyn Build>);
        Evaluator::new(&Arena::new(), Settings { store, builder, ..Settings::default() }).is_ok()
    };
    assert!(new(Some(builder.store.clone())));
    assert!(!new(Some(open("b"))));
    assert!(!new(None));
}

#[test]
fn what_the_store_lacks_is_written() {
    let directory = tempfile::tempdir().unwrap();
    // What an open store has found stays in it, so each step opens it again.
    let open = || LocalStore::open(directory.path()).unwrap();
    // Each of the first three refers to the next one, and the third one to a file.
    let expression = r#"
      let
        build = name: input: derivation { inherit name input; system = "x"; builder = "b"; };
        third = build "third" (builtins.toFile "file" "");
        second = build "second" third;
        paths = [ (build "first" [ second third ]) second third (build "other" "") ];
      in
      map (it: it.drvPath) paths
    "#;
    let evaluate = || {
        let arena = Arena::new();
        let settings = Settings { store: Some(Arc::new(open())), ..Settings::default() };
        let mut evaluator = Evaluator::new(&arena, settings).unwrap();
        let value = evaluator.expression(expression, Path::new("/")).unwrap();
        let paths: Vec<String> = serde_json::from_str(&evaluator.json(value).unwrap()).unwrap();
        evaluator.write().unwrap();
        paths.iter().map(|path| path.parse().unwrap()).collect::<Vec<StorePath>>()
    };
    let paths = evaluate();
    let all = open().paths().unwrap();
    assert_eq!(all.len(), 5);
    for deleted in [&paths[..1], &paths[..2], &paths[..3], &paths[..], &paths[3..]] {
        open().delete(&deleted.iter().cloned().collect()).unwrap();
        assert_eq!(open().paths().unwrap().len(), 5 - deleted.len());
        evaluate();
        assert_eq!(open().paths().unwrap(), all);
    }
}
