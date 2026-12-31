//! Derivations, their `.drv` format and the hash modulo that gives their outputs' paths.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env::consts;
use std::path::Path;

use bstr::{BString, ByteSlice as _};

use crate::{Algorithm, ContentAddress, Encoding, Error, Hash, Method, Result, StorePath};

/// A build recipe: a program with its arguments, environment, inputs and outputs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Derivation {
    /// The name, without `.drv`. It is part of the file's name and not of its contents.
    pub name: String,
    /// The outputs.
    pub outputs: Outputs,
    /// The derivations whose outputs are inputs, and the names of those outputs.
    pub input_derivations: BTreeMap<StorePath, BTreeSet<String>>,
    /// The other store paths that are inputs.
    pub input_sources: BTreeSet<StorePath>,
    /// The system that the program runs on, such as `x86_64-linux`.
    pub platform: BString,
    /// The program.
    pub builder: BString,
    /// The arguments of the program.
    pub arguments: Vec<BString>,
    /// The environment of the program.
    pub environment: BTreeMap<BString, BString>,
}

/// The outputs of a [`Derivation`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outputs {
    /// The paths follow from the derivation; see [`HashModulo::output_paths`].
    InputAddressed(BTreeMap<String, StorePath>),
    /// The one output, `out`, has contents that are known before the build.
    Fixed(ContentAddress),
}

impl Derivation {
    /// Parses the contents of the file `<hash>-<name>.drv`.
    ///
    /// # Errors
    ///
    /// If the contents are malformed, or have floating or deferred outputs.
    pub fn parse(name: &str, contents: &[u8]) -> Result<Self> {
        let mut parser = Parser { rest: contents };
        parser.derivation(name).map_err(|reason| Error::Derivation {
            name: name.to_owned(),
            reason: format!("{reason} at byte {}", contents.len() - parser.rest.len()),
        })
    }

    /// The contents of the `.drv` file.
    ///
    /// # Errors
    ///
    /// If the derivation cannot have its fixed output.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let paths = self.output_paths()?;
        let outputs = paths.iter().map(|(name, path)| (*name, path.to_string()));
        let inputs = self.input_derivations.iter().map(|(path, names)| (path.to_string(), names));
        Ok(self.print(outputs, inputs, &self.environment))
    }

    /// The path of the `.drv` file.
    ///
    /// # Errors
    ///
    /// If the name is not valid, or the derivation cannot have its fixed output.
    pub fn path(&self) -> Result<StorePath> {
        let hash = Hash::of(Algorithm::Sha256, self.to_bytes()?);
        StorePath::from_contents(
            &format!("{}.drv", self.name),
            &ContentAddress { method: Method::Text, hash },
            &self.references(),
        )
    }

    /// The store paths that the `.drv` file refers to: the inputs.
    #[must_use]
    pub fn references(&self) -> BTreeSet<StorePath> {
        self.input_derivations.keys().chain(&self.input_sources).cloned().collect()
    }

    /// The path of each output.
    ///
    /// # Errors
    ///
    /// If the derivation cannot have its fixed output.
    pub fn output_paths(&self) -> Result<BTreeMap<&str, StorePath>> {
        match &self.outputs {
            Outputs::InputAddressed(paths) => {
                Ok(paths.iter().map(|(name, path)| (name.as_str(), path.clone())).collect())
            }
            Outputs::Fixed(address) => {
                let path = StorePath::from_contents(&self.name, address, &BTreeSet::new())?;
                Ok(BTreeMap::from([("out", path)]))
            }
        }
    }

    /// Sets the outputs, and the environment variable of each output to its path.
    ///
    /// # Errors
    ///
    /// If the derivation cannot have the fixed output.
    pub fn set_outputs(&mut self, outputs: Outputs) -> Result<()> {
        self.outputs = outputs;
        let variables: Vec<_> = self
            .output_paths()?
            .into_iter()
            .map(|(name, path)| (name.into(), path.to_string().into()))
            .collect();
        self.environment.extend(variables);
        Ok(())
    }

    fn print<'a, 'b>(
        &self,
        outputs: impl Iterator<Item = (&'a str, String)>,
        inputs: impl Iterator<Item = (String, &'b BTreeSet<String>)>,
        environment: &BTreeMap<BString, BString>,
    ) -> Vec<u8> {
        let (method, hash) = match &self.outputs {
            Outputs::InputAddressed(_) => (String::new(), String::new()),
            Outputs::Fixed(address) => {
                (address.method_and_algorithm(), address.hash.encode(Encoding::Base16))
            }
        };
        let mut out = b"Derive(".to_vec();
        list(&mut out, b'[', outputs, |out, (name, path)| {
            list(out, b'(', [name, &path, &method, &hash], string);
        });
        out.push(b',');
        list(&mut out, b'[', inputs, |out, (path, names)| {
            out.push(b'(');
            string(out, path);
            out.push(b',');
            list(out, b'[', names, string);
            out.push(b')');
        });
        out.push(b',');
        list(&mut out, b'[', self.input_sources.iter().map(ToString::to_string), string);
        out.push(b',');
        string(&mut out, &self.platform);
        out.push(b',');
        string(&mut out, &self.builder);
        out.push(b',');
        list(&mut out, b'[', &self.arguments, string);
        out.push(b',');
        list(&mut out, b'[', environment, |out, (name, value)| {
            list(out, b'(', [name, value], string);
        });
        out.push(b')');
        out
    }
}

/// Prints `items`, separated by commas, between `open` and its closing bracket.
fn list<T>(
    out: &mut Vec<u8>,
    open: u8,
    items: impl IntoIterator<Item = T>,
    mut print: impl FnMut(&mut Vec<u8>, T),
) {
    out.push(open);
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        print(out, item);
    }
    out.push(if open == b'[' { b']' } else { b')' });
}

fn string(out: &mut Vec<u8>, text: impl AsRef<[u8]>) {
    out.push(b'"');
    for &byte in text.as_ref() {
        match byte {
            b'"' | b'\\' => out.extend([b'\\', byte]),
            b'\n' => out.extend(b"\\n"),
            b'\r' => out.extend(b"\\r"),
            b'\t' => out.extend(b"\\t"),
            _ => out.push(byte),
        }
    }
    out.push(b'"');
}

/// A reader of the `.drv` format. Its errors say what is wrong at the start of `rest`.
struct Parser<'a> {
    rest: &'a [u8],
}

type Parsed<T> = std::result::Result<T, String>;

impl Parser<'_> {
    fn derivation(&mut self, name: &str) -> Parsed<Derivation> {
        self.expect("Derive(")?;
        let mut outputs = Vec::new();
        self.list(|parser| {
            parser.expect("(")?;
            let output = parser.text()?;
            parser.expect(",")?;
            let path = parser.path()?;
            parser.expect(",")?;
            let algorithm = parser.text()?;
            parser.expect(",")?;
            let hash = parser.text()?;
            outputs.push((output, path, algorithm, hash));
            parser.expect(")")
        })?;
        self.expect(",")?;
        let mut input_derivations = BTreeMap::new();
        self.list(|parser| {
            parser.expect("(")?;
            let path = parser.path()?;
            parser.expect(",")?;
            let mut names = BTreeSet::new();
            parser.list(|parser| {
                names.insert(parser.text()?);
                Ok(())
            })?;
            input_derivations.insert(path, names);
            parser.expect(")")
        })?;
        self.expect(",")?;
        let mut input_sources = BTreeSet::new();
        self.list(|parser| {
            input_sources.insert(parser.path()?);
            Ok(())
        })?;
        self.expect(",")?;
        let platform = self.string()?;
        self.expect(",")?;
        let builder = self.string()?;
        self.expect(",")?;
        let mut arguments = Vec::new();
        self.list(|parser| {
            arguments.push(parser.string()?);
            Ok(())
        })?;
        self.expect(",")?;
        let mut environment = BTreeMap::new();
        self.list(|parser| {
            parser.expect("(")?;
            let name = parser.string()?;
            parser.expect(",")?;
            environment.insert(name, parser.string()?);
            parser.expect(")")
        })?;
        self.expect(")")?;
        if !self.rest.is_empty() {
            return Err("expected the end".to_owned());
        }
        let outputs = outputs_of(name, outputs)?;
        Ok(Derivation {
            name: name.to_owned(),
            outputs,
            input_derivations,
            input_sources,
            platform,
            builder,
            arguments,
            environment,
        })
    }

    fn expect(&mut self, token: &str) -> Parsed<()> {
        self.rest = self
            .rest
            .strip_prefix(token.as_bytes())
            .ok_or_else(|| format!("expected `{token}`"))?;
        Ok(())
    }

    fn list(&mut self, mut item: impl FnMut(&mut Self) -> Parsed<()>) -> Parsed<()> {
        self.expect("[")?;
        if self.expect("]").is_ok() {
            return Ok(());
        }
        loop {
            item(self)?;
            if self.expect("]").is_ok() {
                return Ok(());
            }
            self.expect(",")?;
        }
    }

    fn string(&mut self) -> Parsed<BString> {
        self.expect("\"")?;
        let mut text = Vec::new();
        loop {
            let end = self.rest.find_byteset(b"\"\\").ok_or("unterminated string")?;
            text.extend(&self.rest[..end]);
            let is_end = self.rest[end] == b'"';
            self.rest = &self.rest[end + 1..];
            if is_end {
                return Ok(text.into());
            }
            let (&escaped, rest) = self.rest.split_first().ok_or("unterminated string")?;
            self.rest = rest;
            text.push(match escaped {
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                other => other,
            });
        }
    }

    fn text(&mut self) -> Parsed<String> {
        String::from_utf8(self.string()?.into()).map_err(|_| "expected UTF-8 before".to_owned())
    }

    fn path(&mut self) -> Parsed<StorePath> {
        self.text()?.parse().map_err(|error: Error| error.to_string())
    }
}

/// The outputs from the name, path, algorithm and hash of each.
fn outputs_of(name: &str, outputs: Vec<(String, StorePath, String, String)>) -> Parsed<Outputs> {
    if let [(output, path, algorithm, hash)] = outputs.as_slice()
        && !algorithm.is_empty()
    {
        let (method, algorithm) = if let Some(algorithm) = algorithm.strip_prefix("r:") {
            (Method::Nar, algorithm)
        } else if let Some(algorithm) = algorithm.strip_prefix("text:") {
            (Method::Text, algorithm)
        } else {
            (Method::Flat, algorithm.as_str())
        };
        let address = algorithm
            .parse()
            .and_then(|algorithm| Hash::parse(hash, Some(algorithm)))
            .map(|hash| ContentAddress { method, hash })
            .map_err(|error| error.to_string())?;
        let expected = StorePath::from_contents(name, &address, &BTreeSet::new())
            .map_err(|error| error.to_string())?;
        if output != "out" || *path != expected {
            return Err(format!("the fixed output is not `out` with the path {expected}"));
        }
        return Ok(Outputs::Fixed(address));
    }
    let mut paths = BTreeMap::new();
    for (output, path, algorithm, hash) in outputs {
        if !algorithm.is_empty() || !hash.is_empty() {
            return Err(format!("the output `{output}` is one of several and has a hash"));
        }
        paths.insert(output, path);
    }
    Ok(Outputs::InputAddressed(paths))
}

/// The hashes from which the paths of input-addressed outputs follow.
///
/// The hash modulo of a derivation covers its contents, with each input derivation replaced by its
/// own hash modulo. That of a fixed output covers only the content address, so a different way to
/// get the same contents leaves the paths of its dependents as they are.
#[derive(Clone, Debug, Default)]
pub struct HashModulo {
    known: HashMap<StorePath, Hash>,
}

impl HashModulo {
    /// The path of each output of `derivation`, which is input-addressed and has the outputs
    /// `names`.
    ///
    /// The outputs and their environment variables that `derivation` has already make no
    /// difference. `read` gives the derivation at a path, and is called once for each path.
    ///
    /// # Errors
    ///
    /// If `read` fails, an input derivation depends on itself, or a name is not valid.
    pub fn output_paths<'a>(
        &mut self,
        derivation: &Derivation,
        names: impl IntoIterator<Item = &'a str>,
        read: impl FnMut(&StorePath) -> Result<Derivation>,
    ) -> Result<BTreeMap<String, StorePath>> {
        self.resolve(derivation, read)?;
        let names: BTreeSet<&str> = names.into_iter().collect();
        let mut environment = derivation.environment.clone();
        environment.extend(names.iter().map(|name| ((*name).into(), BString::default())));
        let outputs = names.iter().map(|name| (*name, String::new()));
        let hash = self.hash(derivation, outputs, &environment);
        names
            .iter()
            .map(|output| {
                let path = StorePath::from_derivation(&derivation.name, output, &hash)?;
                Ok(((*output).to_owned(), path))
            })
            .collect()
    }

    /// Records a complete derivation, so that it is not read, and returns its path.
    ///
    /// # Errors
    ///
    /// If `read` fails, an input derivation depends on itself, or a name is not valid.
    pub fn insert(
        &mut self,
        derivation: &Derivation,
        read: impl FnMut(&StorePath) -> Result<Derivation>,
    ) -> Result<StorePath> {
        let path = derivation.path()?;
        if !self.known.contains_key(&path) {
            if let Outputs::InputAddressed(_) = derivation.outputs {
                self.resolve(derivation, read)?;
            }
            self.known.insert(path.clone(), self.complete(derivation)?);
        }
        Ok(path)
    }

    /// Makes the hashes of all input derivations known.
    fn resolve(
        &mut self,
        derivation: &Derivation,
        mut read: impl FnMut(&StorePath) -> Result<Derivation>,
    ) -> Result<()> {
        let mut entered = BTreeSet::new();
        // Each entry is complete once the hashes of its inputs, which follow it, are known.
        let mut stack: Vec<(StorePath, Option<Derivation>)> =
            derivation.input_derivations.keys().map(|path| (path.clone(), None)).collect();
        while let Some((path, input)) = stack.pop() {
            if self.known.contains_key(&path) {
                continue;
            }
            if let Some(input) = input {
                self.known.insert(path, self.complete(&input)?);
                continue;
            }
            if !entered.insert(path.clone()) {
                return Err(Error::Derivation {
                    name: path.name().to_owned(),
                    reason: "it depends on itself".to_owned(),
                });
            }
            let input = read(&path)?;
            let inputs: Vec<_> = match input.outputs {
                Outputs::Fixed(_) => Vec::new(),
                Outputs::InputAddressed(_) => input.input_derivations.keys().cloned().collect(),
            };
            stack.push((path, Some(input)));
            stack.extend(inputs.into_iter().map(|path| (path, None)));
        }
        Ok(())
    }

    /// The hash of a derivation with its output paths, as its dependents use it.
    fn complete(&self, derivation: &Derivation) -> Result<Hash> {
        let paths = derivation.output_paths()?;
        Ok(match &derivation.outputs {
            Outputs::Fixed(address) => {
                Hash::of(Algorithm::Sha256, format!("{}:{}", address.output(), paths["out"]))
            }
            Outputs::InputAddressed(_) => {
                let outputs = paths.iter().map(|(name, path)| (*name, path.to_string()));
                self.hash(derivation, outputs, &derivation.environment)
            }
        })
    }

    /// Hashes `derivation`, whose inputs are known, with other outputs and environment.
    fn hash<'a>(
        &self,
        derivation: &Derivation,
        outputs: impl Iterator<Item = (&'a str, String)>,
        environment: &BTreeMap<BString, BString>,
    ) -> Hash {
        let mut inputs = BTreeMap::<String, BTreeSet<String>>::new();
        for (path, names) in &derivation.input_derivations {
            let hash = self.known[path].encode(Encoding::Base16);
            inputs.entry(hash).or_default().extend(names.iter().cloned());
        }
        let inputs = inputs.iter().map(|(hash, names)| (hash.clone(), names));
        Hash::of(Algorithm::Sha256, derivation.print(outputs, inputs, environment))
    }
}

/// The system of this machine, such as `x86_64-linux`.
#[must_use]
pub fn system() -> String {
    format!("{}-{}", consts::ARCH, consts::OS.replace("macos", "darwin"))
}

/// The other systems whose programs every machine of this system can run.
#[must_use]
pub fn extra_platforms() -> BTreeSet<String> {
    if system() == "x86_64-linux" { ["i686-linux".to_owned()].into() } else { BTreeSet::new() }
}

/// The features that this machine has for the attribute `requiredSystemFeatures` of derivations, unless its settings name
/// others.
#[must_use]
pub fn system_features() -> BTreeSet<String> {
    let mut features = vec!["benchmark", "big-parallel", "nixos-test"];
    if Path::new("/dev/kvm").exists() {
        features.push("kvm");
    }
    if has_apple_virtualization() {
        features.push("apple-virt");
    }
    features.into_iter().map(ToOwned::to_owned).collect()
}

/// Whether this is a Mac that can run virtual machines.
fn has_apple_virtualization() -> bool {
    #[cfg(target_os = "macos")]
    {
        use sysctl::Sysctl as _;
        let support = sysctl::Ctl::new("kern.hv_support").and_then(|it| it.value_string());
        support.is_ok_and(|support| support == "1")
    }
    #[cfg(not(target_os = "macos"))]
    false
}

/// The text that stands for the path of the derivation's own output `output` until the build.
#[must_use]
pub fn placeholder(output: &str) -> String {
    let hash = Hash::of(Algorithm::Sha256, format!("nix-output:{output}"));
    format!("/{}", hash.encode(Encoding::Nix32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// A derivation as Nix 2.35 writes it.
    fn example() -> Derivation {
        let source = StorePath::from_contents(
            "a.patch",
            &ContentAddress { method: Method::Text, hash: Hash::of(Algorithm::Sha256, "") },
            &BTreeSet::new(),
        );
        Derivation {
            name: "a".to_owned(),
            outputs: Outputs::InputAddressed(BTreeMap::new()),
            input_derivations: BTreeMap::new(),
            input_sources: BTreeSet::from([source.unwrap()]),
            platform: "x86_64-linux".into(),
            builder: "/bin/sh".into(),
            arguments: vec!["-c".into(), "echo \"\\\n\r\t\0é\"".into()],
            environment: BTreeMap::from([("x".into(), b"\xff".into())]),
        }
    }

    #[test]
    fn cycles_are_errors() {
        let mut a = example();
        let own = a.input_sources.first().unwrap().clone();
        a.input_derivations.insert(own, BTreeSet::from(["out".to_owned()]));
        let result = HashModulo::default().output_paths(&a, ["out"], |_| Ok(a.clone()));
        assert!(matches!(result, Err(Error::Derivation { .. })));
    }

    proptest! {
        #[test]
        fn parse_reverses_print(
            arguments: Vec<Vec<u8>>,
            environment: BTreeMap<Vec<u8>, Vec<u8>>,
            fixed: bool,
        ) {
            let mut derivation = example();
            derivation.arguments = arguments.into_iter().map(Into::into).collect();
            derivation.environment =
                environment.into_iter().map(|(name, value)| (name.into(), value.into())).collect();
            let outputs = if fixed {
                let hash = Hash::of(Algorithm::Sha1, "");
                Outputs::Fixed(ContentAddress { method: Method::Nar, hash })
            } else {
                let mut modulo = HashModulo::default();
                Outputs::InputAddressed(
                    modulo.output_paths(&derivation, ["out", "dev"], |_| unreachable!()).unwrap(),
                )
            };
            derivation.set_outputs(outputs).unwrap();
            let contents = derivation.to_bytes().unwrap();
            prop_assert_eq!(Derivation::parse("a", &contents).unwrap(), derivation);
        }

        #[test]
        fn parse_is_total(at: prop::sample::Index, replacement: Vec<u8>) {
            let mut contents = example().to_bytes().unwrap();
            let at = at.index(contents.len());
            contents.splice(at..=at, replacement);
            let _ = Derivation::parse("a", &contents);
        }
    }
}
