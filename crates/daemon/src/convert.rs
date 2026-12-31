//! Conversions between the types of the crate `store` and those of Harmonia.
//!
//! What has the same text in both is converted as text.

use std::fmt::Display;
use std::str::FromStr;
use std::sync::Arc;

use harmonia_protocol::NarHash;
use harmonia_protocol::store_path as theirs;
use harmonia_protocol::valid_path_info::{UnkeyedValidPathInfo, ValidPathInfo};
#[cfg(feature = "server")]
use harmonia_store_derivation::derived_path::OutputName;
use harmonia_store_derivation::derived_path::{DerivedPath, OutputSpec, SingleDerivedPath};
use store::{Algorithm, DerivingPath, Error, Hash, PathInfo, Result, STORE_DIR, StorePath};

fn text<T: FromStr>(value: impl Display) -> Result<T>
where
    T::Err: std::error::Error + Send + Sync + 'static,
{
    value.to_string().parse().map_err(|error| Error::Other(Box::new(error)))
}

pub(crate) fn store_dir() -> Result<theirs::StoreDir> {
    theirs::StoreDir::new(STORE_DIR).map_err(|error| Error::Other(Box::new(error)))
}

pub(crate) fn path(path: &StorePath) -> Result<theirs::StorePath> {
    text(path.base_name())
}

pub(crate) fn path_from(path: &theirs::StorePath) -> Result<StorePath> {
    StorePath::from_base_name(&path.to_base_path())
}

#[cfg(feature = "server")]
pub(crate) fn output_name(name: &str) -> Result<OutputName> {
    text(name)
}

pub(crate) fn info(info: &PathInfo) -> Result<ValidPathInfo> {
    Ok(ValidPathInfo {
        path: path(&info.path)?,
        info: UnkeyedValidPathInfo {
            deriver: info.deriver.as_ref().map(path).transpose()?,
            nar_hash: NarHash::new(info.nar_hash.as_bytes()),
            references: info.references.iter().map(path).collect::<Result<_>>()?,
            registration_time: None,
            nar_size: info.nar_size,
            ultimate: info.is_built_here,
            signatures: info.signatures.iter().map(text).collect::<Result<_>>()?,
            ca: info.content_address.map(text).transpose()?,
            store_dir: store_dir()?,
        },
    })
}

pub(crate) fn info_from(path: StorePath, info: UnkeyedValidPathInfo) -> Result<PathInfo> {
    let nar_hash = Hash::from_bytes(Algorithm::Sha256, info.nar_hash.digest_bytes());
    Ok(PathInfo {
        path,
        nar_hash: nar_hash.expect("the size of the algorithm"),
        nar_size: info.nar_size,
        references: info.references.iter().map(path_from).collect::<Result<_>>()?,
        deriver: info.deriver.as_ref().map(path_from).transpose()?,
        signatures: info.signatures.into_iter().map(text).collect::<Result<_>>()?,
        content_address: info.ca.map(text).transpose()?,
        is_built_here: info.ultimate,
    })
}

pub(crate) fn deriving_path(deriving_path: &DerivingPath) -> Result<DerivedPath> {
    Ok(match deriving_path {
        DerivingPath::Constant(constant) => DerivedPath::Opaque(path(constant)?),
        DerivingPath::Output { derivation, output } => DerivedPath::Built {
            drv_path: Arc::new(SingleDerivedPath::Opaque(path(derivation)?)),
            outputs: OutputSpec::Named([text(output)?].into()),
        },
    })
}
