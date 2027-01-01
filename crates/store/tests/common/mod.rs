//! Stores with random contents.

use std::collections::{BTreeMap, BTreeSet};

use rand::rngs::StdRng;
use rand::seq::IndexedRandom as _;
use rand::{Rng as _, RngExt as _};
use store::{
    Algorithm, Derivation, Hash, HashModulo, LocalStore, Outputs, PathInfo, Signatures, Store as _,
    StorePath, nar,
};

/// A few of `paths`.
pub(crate) fn some(random: &mut StdRng, paths: &[StorePath], most: usize) -> BTreeSet<StorePath> {
    let count = random.random_range(0..=most);
    paths.sample(random, count).cloned().collect()
}

/// Adds files, derivations and some of their outputs, which refer to each other, to `store`.
pub(crate) fn fill(store: &LocalStore, random: &mut StdRng, count: usize) -> Vec<StorePath> {
    let mut modulo = HashModulo::default();
    let mut paths = Vec::new();
    while paths.len() < count {
        let contents = random.next_u64().to_string();
        let references = some(random, &paths, 3);
        if random.random_bool(0.5) {
            paths.push(store.add_text("file", contents.as_bytes(), references).unwrap());
            continue;
        }
        let (derivations, sources): (Vec<_>, Vec<_>) =
            references.into_iter().partition(|path| path.derivation_name().is_some());
        let output = || BTreeSet::from(["out".to_owned()]);
        let mut derivation = Derivation {
            name: "output".to_owned(),
            outputs: Outputs::InputAddressed(BTreeMap::new()),
            input_derivations: derivations.into_iter().map(|path| (path, output())).collect(),
            input_sources: sources.into_iter().collect(),
            platform: "x86_64-linux".into(),
            builder: "/bin/sh".into(),
            arguments: vec![contents.as_str().into()],
            environment: BTreeMap::new(),
        };
        let names = ["out", "dev"];
        let outputs =
            modulo.output_paths(&derivation, names, |path| store.derivation(path)).unwrap();
        derivation.set_outputs(Outputs::InputAddressed(outputs)).unwrap();
        let deriver = store.add_derivation(&derivation).unwrap();
        paths.push(deriver.clone());
        for path in derivation.output_paths().unwrap().into_values() {
            if random.random_bool(0.6) {
                let archive = nar::of_file(contents.as_bytes());
                let mut references = some(random, &paths, 3);
                references.insert(path.clone());
                let info = PathInfo {
                    path: path.clone(),
                    nar_hash: Hash::of(Algorithm::Sha256, &archive),
                    nar_size: archive.len() as u64,
                    references,
                    deriver: random.random_bool(0.8).then(|| deriver.clone()),
                    signatures: Vec::new(),
                    content_address: None,
                    is_built_here: true,
                };
                store.add(&info, Signatures::Ignored, archive.as_slice()).unwrap();
                paths.push(path);
            }
        }
    }
    paths
}
