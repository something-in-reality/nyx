//! Making paths valid whose files somebody else has put into the store.

use std::collections::{BTreeMap, BTreeSet};
use std::io::BufRead;

use crate::store::sorted;
use crate::{Algorithm, Error, Hash, LocalStore, PathInfo, Result, StorePath};

impl LocalStore {
    /// Makes the paths valid that `registration` describes, as `nix-store --load-db` does. Their files are in the
    /// store.
    ///
    /// The text is that of `closureInfo` in Nixpkgs. It has for each path, in lines of their own: the path, its hash,
    /// its size, the derivation that it comes from or an empty line, the number of its references,
    /// and the references.
    ///
    /// # Errors
    ///
    /// If the text is malformed, a reference is neither valid nor described, or the database cannot be written.
    pub fn load(&self, registration: impl BufRead) -> Result<()> {
        let mut lines = registration.lines();
        let mut infos = BTreeMap::new();
        while let Some(path) = lines.next() {
            let mut line = || {
                let malformed = || Error::Registration("it ends within a path".to_owned());
                lines.next().ok_or_else(malformed)?.map_err(Error::Stream)
            };
            let number = |text: String| {
                text.parse().map_err(|_| Error::Registration(format!("'{text}' is no number")))
            };
            let path: StorePath = path.map_err(Error::Stream)?.parse()?;
            let nar_hash = Hash::parse(&line()?, Some(Algorithm::Sha256))?;
            let nar_size = number(line()?)?;
            let deriver = Some(line()?).filter(|line| !line.is_empty());
            let deriver = deriver.map(|path| path.parse()).transpose()?;
            let references = (0..number(line()?)?).map(|_| line()?.parse());
            let references = references.collect::<Result<BTreeSet<_>>>()?;
            let info = PathInfo {
                path: path.clone(),
                nar_hash,
                nar_size,
                references,
                deriver,
                signatures: Vec::new(),
                is_built_here: false,
                content_address: None,
            };
            infos.insert(path, info);
        }
        let paths = infos.keys().cloned().collect();
        for info in
            sorted(&paths, |path| Ok(infos.get(path).cloned()), |path| infos.contains_key(path))?
        {
            self.register(&info)?;
        }
        Ok(())
    }
}
