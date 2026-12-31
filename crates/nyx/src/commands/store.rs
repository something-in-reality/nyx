//! The store and what is in it.

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use ::store::{
    Algorithm, DerivingPath, Encoding, GarbageOptions, STORE_DIR, Signatures, Store, StorePath,
    copy,
};
use anstream::eprintln;
use anstyle::AnsiColor;
use anyhow::{Context as _, Result};
use clap::{ArgAction, Args, Subcommand};
use serde_json::{Map, Value as Json, json};

use super::{Installables, Target, build, print};
use crate::options::Options;

#[derive(Debug, Args)]
#[expect(clippy::struct_excessive_bools, reason = "each one is an option")]
pub(super) struct PathInfo {
    #[command(flatten)]
    installables: Installables,
    /// Print all valid paths
    #[arg(long)]
    all: bool,
    /// Print the closures of the paths
    #[arg(long, short)]
    recursive: bool,
    /// Print derivations instead of their outputs
    #[arg(long)]
    derivation: bool,
    /// Print the size of each path
    #[arg(long, short)]
    size: bool,
    /// Print the size of the closure of each path
    #[arg(long, short = 'S')]
    closure_size: bool,
    /// Print sizes with units
    #[arg(long, short = 'h')]
    human_readable: bool,
    /// Print help
    #[arg(long, action = ArgAction::Help)]
    help: Option<bool>,
    /// Print signatures
    #[arg(long)]
    sigs: bool,
    /// Print all as JSON
    #[arg(long)]
    json: bool,
    /// The version of the JSON format
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=2), value_name = "VERSION")]
    json_format: Option<u8>,
}

#[derive(Debug, Args)]
pub(super) struct Copy {
    #[command(flatten)]
    installables: Installables,
    /// The store from which paths are copied. By default, it is that of `--store`
    #[arg(long, value_name = "URL", required_unless_present = "to")]
    from: Option<String>,
    /// The store to which paths are copied. By default, it is that of `--store`
    #[arg(long, value_name = "URL")]
    to: Option<String>,
    /// Copy derivations instead of their outputs
    #[arg(long)]
    derivation: bool,
    /// Copy paths without a signature that the store trusts
    #[arg(long)]
    no_check_sigs: bool,
    /// Let the other store copy from its own binary caches what they have
    #[arg(long, short)]
    substitute_on_destination: bool,
}

#[derive(Debug, Subcommand)]
pub(super) enum Derivation {
    /// Print derivations as JSON
    Show {
        #[command(flatten)]
        installables: Installables,
        /// Print the derivations that these need, too
        #[arg(long, short)]
        recursive: bool,
    },
}

#[derive(Debug, Args)]
pub(super) struct Log {
    #[command(flatten)]
    installables: Installables,
}

#[derive(Debug, Subcommand)]
pub(super) enum StoreCommand {
    /// Delete paths that nothing needs
    Delete {
        #[command(flatten)]
        installables: Installables,
    },
    /// Delete all paths that nothing needs
    Gc {
        /// Stop once this number of bytes is free
        #[arg(long, value_name = "BYTES")]
        max: Option<u64>,
    },
    /// Say whether the store answers
    #[command(alias = "ping")]
    Info,
    /// Print the packages whose versions or sizes differ between two closures
    DiffClosures { before: String, after: String },
}

#[derive(Debug, Subcommand)]
pub(super) enum Hash {
    /// Print hashes in another encoding
    Convert {
        /// The algorithm, if a hash does not say it
        #[arg(long, value_name = "ALGORITHM")]
        hash_algo: Option<String>,
        /// `base16`, `nix32`, `base64` or `sri`
        #[arg(long, default_value = "sri", value_name = "ENCODING")]
        to: String,
        #[arg(required = true)]
        hashes: Vec<String>,
    },
}

impl PathInfo {
    pub(super) fn run(&self, options: &Options) -> Result<()> {
        let (settings, _) = options.settings()?;
        let (opened, evaluation) = options.open_both()?;
        let store = &*opened.store;
        let mut paths = BTreeSet::new();
        if self.all {
            paths = opened.store.paths()?;
        } else {
            let targets = self.installables.resolve(&settings, &evaluation, store)?;
            for target in &targets {
                if self.derivation {
                    paths.insert(target.derivation(store)?);
                } else {
                    paths.extend(target.paths().into_iter().map(|(_, path)| path.clone()));
                }
            }
        }
        let (valid, mut infos) = if self.recursive {
            (store.closure(&paths)?, Vec::new())
        } else {
            let valid = store.valid(&paths)?;
            let others = paths.difference(&valid).map(|path| (path.clone(), None)).collect();
            (store.sort(&valid)?, others)
        };
        infos.extend(valid.into_iter().map(|info| (info.path.clone(), Some(info))));
        if self.json { self.print_json(store, &infos) } else { self.print_table(store, infos) }
    }

    fn print_table(
        &self,
        store: &dyn Store,
        infos: Vec<(StorePath, Option<::store::PathInfo>)>,
    ) -> Result<()> {
        let size = |size: u64| {
            if self.human_readable { with_unit(size) } else { format!("{size:>11}") }
        };
        let has_columns = self.size || self.closure_size || self.sigs;
        let widths = infos.iter().map(|(path, _)| path.to_string().len());
        let width = if has_columns { widths.max().unwrap_or_default() } else { 0 };
        for (path, info) in infos {
            let info = info.with_context(|| format!("path '{path}' is not valid"))?;
            let mut columns = vec![format!("{:<width$}", path.to_string())];
            if self.size {
                columns.push(size(info.nar_size));
            }
            if self.closure_size {
                columns.push(size(closure_size(store, &path)?));
            }
            if self.sigs {
                let mut signatures = Vec::new();
                if info.is_built_here {
                    signatures.push("ultimate".to_owned());
                }
                signatures.extend(info.content_address.map(|address| format!("ca:{address}")));
                signatures.extend(info.signatures.iter().map(ToString::to_string));
                columns.push(signatures.join(" "));
            }
            print(&columns.join("\t"))?;
        }
        Ok(())
    }

    fn print_json(
        &self,
        store: &dyn Store,
        infos: &[(StorePath, Option<::store::PathInfo>)],
    ) -> Result<()> {
        if self.json_format.is_none() {
            eprintln!(
                "warning: '--json' without '--json-format' is deprecated; it is that of '--json-format 1'"
            );
        }
        let version = self.json_format.unwrap_or(1);
        // The second version has no directory in its paths.
        let name = |path: &StorePath| {
            if version == 1 { path.to_string() } else { path.base_name().to_owned() }
        };
        let mut objects = Map::new();
        for (path, info) in infos {
            let mut object = Json::Null;
            if let Some(info) = info {
                object = json!({
                    "ca": info.content_address.map(|address| address.to_string()),
                    "deriver": info.deriver.as_ref().map(name),
                    "narHash": info.nar_hash.encode(Encoding::Sri),
                    "narSize": info.nar_size,
                    "references": info.references.iter().map(name).collect::<Vec<_>>(),
                    "signatures": info.signatures.iter().map(ToString::to_string).collect::<Vec<_>>(),
                    "storeDir": STORE_DIR,
                    "ultimate": info.is_built_here,
                    "version": version,
                });
                if self.closure_size {
                    object["closureSize"] = closure_size(store, path)?.into();
                }
            }
            objects.insert(name(path), object);
        }
        let mut json = Json::from(objects);
        if version == 2 {
            json = json!({ "info": json, "storeDir": STORE_DIR, "version": version });
        }
        print(&json.to_string())
    }
}

impl Copy {
    pub(super) fn run(&self, options: &Options) -> Result<()> {
        let (settings, _) = options.settings()?;
        let (opened, evaluation) = options.open_both()?;
        let open = |url: &Option<String>| match url {
            Some(url) => options.open(url),
            None => Ok(opened.clone()),
        };
        let (from, to) = (open(&self.from)?, open(&self.to)?);
        let targets = self.installables.resolve(&settings, &evaluation, &*from.store)?;
        let paths = if self.derivation {
            let derivations = targets.iter().map(|target| target.derivation(&*from.store));
            let derivations = derivations.collect::<Result<_>>()?;
            let evaluated = evaluation.store.valid(&derivations)?;
            copy(&*evaluation.store, &*from.store, &evaluated, Signatures::Checked, &|_| {})?;
            derivations
        } else {
            build(&targets, &evaluation, &from)?;
            targets.iter().flat_map(Target::paths).map(|(_, path)| path.clone()).collect()
        };
        if self.substitute_on_destination {
            let closure = from.store.closure(&paths)?;
            let closure = closure.into_iter().map(|info| DerivingPath::Constant(info.path));
            let copies = to.builder.missing(&closure.collect())?.copies;
            to.builder.realise(&copies.into_iter().map(DerivingPath::Constant).collect())?;
        }
        let signatures = if self.no_check_sigs { Signatures::Ignored } else { Signatures::Checked };
        copy(&*from.store, &*to.store, &paths, signatures, &options.log())?;
        Ok(())
    }
}

impl Derivation {
    pub(super) fn run(&self, options: &Options) -> Result<()> {
        let Self::Show { installables, recursive } = self;
        let (settings, _) = options.settings()?;
        let (opened, evaluation) = options.open_both()?;
        let targets = installables.resolve(&settings, &evaluation, &*opened.store)?;
        let mut next = Vec::new();
        for target in &targets {
            next.push(target.derivation(&*opened.store)?);
        }
        let mut derivations = Map::new();
        while let Some(path) = next.pop() {
            if derivations.contains_key(path.base_name()) {
                continue;
            }
            let store = if evaluation.store.is_valid(&path)? { &evaluation } else { &opened };
            let derivation = store.store.derivation(&path)?;
            if *recursive {
                next.extend(derivation.input_derivations.keys().cloned());
            }
            derivations.insert(path.base_name().to_owned(), show(&derivation)?);
        }
        print(&json!({ "derivations": derivations, "version": 4 }).to_string())
    }
}

/// A derivation in the fourth version of the JSON format of Nix.
fn show(derivation: &::store::Derivation) -> Result<Json> {
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let mut outputs = Map::new();
    for (name, path) in derivation.output_paths()? {
        let output = match &derivation.outputs {
            ::store::Outputs::InputAddressed(_) => json!({ "path": path.base_name() }),
            ::store::Outputs::Fixed(address) => json!({
                "hash": address.hash.encode(Encoding::Sri),
                "method": match address.method {
                    ::store::Method::Nar => "nar",
                    ::store::Method::Flat => "flat",
                    ::store::Method::Text => "text",
                },
            }),
        };
        outputs.insert(name.to_owned(), output);
    }
    let inputs = derivation.input_derivations.iter().map(|(path, names)| {
        (path.base_name().to_owned(), json!({ "dynamicOutputs": {}, "outputs": names }))
    });
    let sources = derivation.input_sources.iter().map(StorePath::base_name);
    let mut environment: Map<_, _> = derivation
        .environment
        .iter()
        .map(|(name, value)| (text(name), Json::from(text(value))))
        .collect();
    let attributes = environment.remove("__json");
    let mut shown = json!({
        "args": derivation.arguments.iter().map(|it| text(it)).collect::<Vec<_>>(),
        "builder": text(&derivation.builder),
        "env": environment,
        "inputs": {
            "drvs": inputs.collect::<Map<_, _>>(),
            "srcs": sources.collect::<Vec<_>>(),
        },
        "name": derivation.name,
        "outputs": outputs,
        "system": text(&derivation.platform),
        "version": 4,
    });
    if let Some(Json::String(attributes)) = attributes {
        shown["structuredAttrs"] = serde_json::from_str(&attributes)?;
    }
    Ok(shown)
}

impl Log {
    pub(super) fn run(&self, options: &Options) -> Result<()> {
        let (settings, _) = options.settings()?;
        let (opened, evaluation) = options.open_both()?;
        let targets = self.installables.resolve(&settings, &evaluation, &*opened.store)?;
        for target in &targets {
            let path = target.derivation(&*opened.store)?;
            let log = ::build::open_log(&*opened.store, &path);
            let mut log = log.with_context(|| format!("there is no log of '{path}'"))?;
            io::copy(&mut log, &mut io::stdout().lock())?;
        }
        Ok(())
    }
}

impl StoreCommand {
    pub(super) fn run(&self, options: &Options) -> Result<()> {
        let (settings, _) = options.settings()?;
        let (opened, evaluation) = options.open_both()?;
        let garbage = match self {
            Self::Info => {
                eprintln!("Store URL: {}", options.store);
                return Ok(());
            }
            Self::DiffClosures { before, after } => {
                let closure = |text: &String| {
                    let installables = Installables::of(text);
                    let targets = installables.resolve(&settings, &evaluation, &*opened.store)?;
                    let paths = targets.iter().flat_map(Target::paths);
                    let paths = paths.map(|(_, path)| path.clone()).collect();
                    Ok(Closure::new(opened.store.closure(&paths)?))
                };
                let (before, after): (Result<Closure>, _) = (closure(before), closure(after));
                return before?.print_changes(&after?);
            }
            Self::Gc { max } => {
                let max_freed = max.unwrap_or(u64::MAX);
                opened.store.collect_garbage(GarbageOptions { max_freed, ..opened.garbage })?
            }
            Self::Delete { installables } => {
                let targets = installables.resolve(&settings, &evaluation, &*opened.store)?;
                let paths = targets.iter().flat_map(Target::paths);
                opened.store.delete(&paths.map(|(_, path)| path.clone()).collect())?
            }
        };
        print_garbage(&garbage)
    }
}

/// Prints what a collection could not read or remove.
pub(crate) fn print_failures(failures: &[String]) {
    for failure in failures {
        eprintln!("warning: {failure}");
    }
}

pub(crate) fn print_garbage(garbage: &::store::Garbage) -> Result<()> {
    print_failures(&garbage.failures);
    let freed = with_unit(garbage.freed);
    print(&format!("{} store paths deleted, {} freed", garbage.paths.len(), freed.trim()))
}

impl Hash {
    pub(super) fn run(&self) -> Result<()> {
        let Self::Convert { hash_algo, to, hashes } = self;
        let algorithm = hash_algo.as_deref().map(str::parse::<Algorithm>).transpose()?;
        let encoding = match &**to {
            "base16" => Encoding::Base16,
            "nix32" | "base32" => Encoding::Nix32,
            "base64" => Encoding::Base64,
            "sri" => Encoding::Sri,
            _ => anyhow::bail!("'{to}' is not an encoding of hashes"),
        };
        for hash in hashes {
            print(&::store::Hash::parse(hash, algorithm)?.encode(encoding))?;
        }
        Ok(())
    }
}

/// The packages of a closure.
#[derive(Default)]
struct Closure(BTreeMap<String, Package>);

#[derive(Clone, Default)]
struct Package {
    versions: BTreeSet<String>,
    /// The size of the outputs of all versions.
    size: u64,
}

impl Closure {
    fn new(infos: Vec<::store::PathInfo>) -> Self {
        let mut packages = Self::default();
        for info in infos {
            let (name, version) = split_name(info.path.name());
            let package = packages.0.entry(name.to_owned()).or_default();
            package.versions.insert(if version.is_empty() { "ε" } else { version }.to_owned());
            package.size += info.nar_size;
        }
        packages
    }

    fn print_changes(&self, after: &Self) -> Result<()> {
        let names: BTreeSet<_> = self.0.keys().chain(after.0.keys()).collect();
        for name in names {
            let [before, after] =
                [self, after].map(|closure| closure.0.get(name).cloned().unwrap_or_default());
            let versions = |package: &Package, other: &Package| {
                let versions: Vec<_> =
                    package.versions.difference(&other.versions).map(String::as_str).collect();
                if versions.is_empty() { "∅".to_owned() } else { versions.join(", ") }
            };
            let mut changes = Vec::new();
            if before.versions != after.versions {
                changes.push(format!(
                    "{} → {}",
                    versions(&before, &after),
                    versions(&after, &before)
                ));
            }
            let size = after.size.abs_diff(before.size);
            if size >= 8 << 10 {
                let (sign, color) = if after.size < before.size {
                    ("-", AnsiColor::Green)
                } else {
                    ("", AnsiColor::Red)
                };
                let style = color.on_default().bold();
                changes.push(format!("{style}{sign}{}{style:#}", with_unit(size).trim()));
            }
            if !changes.is_empty() {
                print(&format!("{name}: {}", changes.join(", ")))?;
            }
        }
        Ok(())
    }
}

/// The name of a package and its version, without that of the output. A version starts with a digit.
fn split_name(name: &str) -> (&str, &str) {
    let is_output = |name: &str| {
        matches!(name, "lib32" | "lib64")
            || !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_lowercase())
    };
    let name = match name.rsplit_once('-') {
        Some((package, output)) if is_output(output) => package,
        _ => name,
    };
    let starts = name.match_indices('-').map(|(index, _)| index);
    let is_version =
        |index: &usize| name[index + 1..].starts_with(|it: char| !it.is_ascii_alphabetic());
    match starts.into_iter().find(is_version) {
        Some(index) => (&name[..index], &name[index + 1..]),
        None => (name, ""),
    }
}

/// The sum of the sizes of a path and all that it refers to.
fn closure_size(store: &dyn Store, path: &StorePath) -> Result<u64> {
    let closure = store.closure(&[path.clone()].into())?;
    Ok(closure.iter().map(|info| info.nar_size).sum())
}

/// The size with a unit so that the number is less than 1024.
pub(crate) fn with_unit(size: u64) -> String {
    #[expect(clippy::cast_precision_loss, reason = "one decimal place is printed")]
    let mut number = size as f64 / 1024.0;
    let mut units = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"].into_iter();
    let mut unit = units.next().unwrap_or_default();
    while number >= 1024.0
        && let Some(next) = units.next()
    {
        number /= 1024.0;
        unit = next;
    }
    format!("{number:>6.1} {unit}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_have_versions_and_outputs() {
        for (name, expected) in [
            ("hello-2.12.3", ("hello", "2.12.3")),
            ("glibc-2.44-57-bin", ("glibc", "2.44-57")),
            ("xgcc-16.2.0-lib64", ("xgcc", "16.2.0")),
            ("nixos-system-vm-27.05", ("nixos-system-vm", "27.05")),
            ("source", ("source", "")),
            ("unit-dbus-broker.service", ("unit-dbus-broker.service", "")),
        ] {
            assert_eq!(split_name(name), expected, "{name}");
        }
    }

    #[test]
    fn sizes_have_units() {
        assert_eq!(with_unit(0), "   0.0 KiB");
        assert_eq!(with_unit(1023 * 1024 + 1023), "1024.0 KiB");
        assert_eq!(with_unit(49_894_824), "  47.6 MiB");
    }
}
