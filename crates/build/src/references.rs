//! Finding store paths in the contents of files.

use std::collections::{BTreeSet, HashMap};
use std::io;

use store::StorePath;

/// The number of base-32 digits that identify a store path.
const LENGTH: usize = 32;

/// Finds the hash parts of store paths in what is written to it.
#[derive(Debug)]
pub(crate) struct Scanner<'a> {
    candidates: HashMap<&'a [u8], &'a StorePath>,
    found: BTreeSet<StorePath>,
    /// The last bytes, in which a hash part may have started.
    tail: Vec<u8>,
}

impl<'a> Scanner<'a> {
    pub(crate) fn new(candidates: impl IntoIterator<Item = &'a StorePath>) -> Self {
        Self {
            candidates: candidates
                .into_iter()
                .map(|path| (path.hash_part().as_bytes(), path))
                .collect(),
            found: BTreeSet::new(),
            tail: Vec::new(),
        }
    }

    /// The candidates whose hash parts occurred.
    pub(crate) fn finish(self) -> BTreeSet<StorePath> {
        self.found
    }

    fn scan(&mut self, data: &[u8]) {
        let mut start = 0;
        while let Some(window) = data.get(start..start + LENGTH) {
            // No hash part contains the last byte that is not a digit.
            if let Some(last) = window.iter().rposition(|byte| !is_digit(*byte)) {
                start += last + 1;
                continue;
            }
            if let Some(path) = self.candidates.remove(window) {
                self.found.insert(path.clone());
            }
            start += 1;
        }
    }
}

/// Whether `byte` is a digit of the base-32 of Nix.
fn is_digit(byte: u8) -> bool {
    matches!(byte, b'0'..=b'9' | b'a'..=b'z') && !matches!(byte, b'e' | b'o' | b't' | b'u')
}

impl io::Write for Scanner<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        // The windows that start in the tail end in the first bytes of the data.
        let mut seam = std::mem::take(&mut self.tail);
        seam.extend(&data[..data.len().min(LENGTH - 1)]);
        self.scan(&seam);
        self.scan(data);
        let all = if data.len() < LENGTH { &seam } else { data };
        self.tail = all[all.len().saturating_sub(LENGTH - 1)..].to_vec();
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::io::Write as _;

    proptest! {
        /// Finds each candidate that occurs, wherever the data is split.
        #[test]
        fn finds_what_occurs(
            parts in prop::collection::vec("[0-9a-df-np-sv-z]{32}", 1..5),
            noise in prop::collection::vec("[0-9a-z/ -]{0,40}", 5),
            occurs in prop::collection::vec(any::<bool>(), 5),
            sizes in prop::collection::vec(1_usize..70, 1..9),
        ) {
            let paths: Vec<_> = parts
                .iter()
                .map(|part| StorePath::from_base_name(&format!("{part}-a")).unwrap())
                .collect();
            let mut data = String::new();
            for (i, part) in parts.iter().enumerate() {
                data += &noise[i];
                data += if occurs[i] { part } else { &part[1..] };
            }
            let mut scanner = Scanner::new(&paths);
            let mut rest = data.as_bytes();
            for size in sizes.iter().cycle() {
                let (chunk, others) = rest.split_at(rest.len().min(*size));
                scanner.write_all(chunk).unwrap();
                rest = others;
                if rest.is_empty() {
                    break;
                }
            }
            let expected = paths.iter().filter(|path| data.contains(path.hash_part()));
            prop_assert_eq!(scanner.finish(), expected.cloned().collect());
        }
    }
}
