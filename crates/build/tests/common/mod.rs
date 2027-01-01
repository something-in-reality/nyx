//! What the tests share.

#[path = "../../../../tests/cpp_nix.rs"]
pub(crate) mod cpp_nix;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock};

use build::{Builder, Options};
use cpp_nix::cpp_nix;
use store::{
    BinaryCache, Build as _, Derivation, DerivingPath, Event, HashModulo, LocalStore, Outputs,
    Store as _, StorePath,
};
use tempfile::TempDir;

pub(crate) const SANDBOX: &str = "nyx-sandbox";

/// A directory that contains a store and the program for the sandbox. It is removed with this value.
#[derive(Debug)]
pub(crate) struct Root(TempDir);

impl Root {
    pub(crate) fn new() -> Self {
        // The users for builds have to reach the store and the program for the sandbox.
        let root = tempfile::tempdir_in("/tmp").unwrap();
        fs::set_permissions(root.path(), Permissions::from_mode(0o755)).unwrap();
        fs::copy(env!("CARGO_BIN_EXE_nyx-sandbox"), root.path().join(SANDBOX)).unwrap();
        Self(root)
    }

    pub(crate) fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        // The directories in a store are not writable.
        store::remove(&self.0.path().join("nix")).unwrap();
    }
}

/// The options that both this crate and Nix are run with.
pub(crate) fn options() -> Options {
    let mut options = Options::new(env!("CARGO_BIN_EXE_nyx-sandbox"));
    options.cores = 3;
    options.features = ["big-parallel".to_owned()].into();
    options.paths = [(PathBuf::from("/bin/sh"), shell().to_owned())].into();
    options
}

/// The shell of the sandbox of the installed Nix, which is linked statically.
pub(crate) fn shell() -> &'static Path {
    static SHELL: LazyLock<PathBuf> = LazyLock::new(|| {
        let output = Command::new(cpp_nix("nix"))
            .args([
                "--extra-experimental-features",
                "nix-command",
                "config",
                "show",
                "sandbox-paths",
            ])
            .output()
            .unwrap();
        let paths = String::from_utf8(output.stdout).unwrap();
        paths.split_whitespace().find_map(|path| path.strip_prefix("/bin/sh=")).unwrap().into()
    });
    &SHELL
}

/// The store at `root`, which trusts the cache of nixpkgs, and `options` with this cache.
pub(crate) fn with_cache(root: &Path, mut options: Options) -> (LocalStore, Options) {
    let key = "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=".parse().unwrap();
    options.caches.push(BinaryCache::new("https://cache.nixos.org"));
    (LocalStore::open(root).unwrap().with_keys([key]), options)
}

/// Adds a derivation with one output to `store`, and returns its path. `out` in the environment is
/// the path of the output.
pub(crate) fn add_derivation(
    store: &LocalStore,
    builder: &str,
    arguments: &[&str],
    environment: &[(&str, String)],
    inputs: BTreeSet<StorePath>,
) -> StorePath {
    let (derivations, sources): (Vec<_>, Vec<_>) =
        inputs.into_iter().partition(|path| path.derivation_name().is_some());
    let mut derivation = Derivation {
        name: "test".to_owned(),
        outputs: Outputs::InputAddressed(BTreeMap::new()),
        input_derivations: derivations.into_iter().map(|path| (path, all_outputs())).collect(),
        input_sources: sources.into_iter().collect(),
        platform: format!("{}-linux", std::env::consts::ARCH).into(),
        builder: builder.into(),
        arguments: arguments.iter().map(|argument| (*argument).into()).collect(),
        environment: environment
            .iter()
            .map(|(name, value)| ((*name).into(), value.as_str().into()))
            .collect(),
    };
    let outputs = HashModulo::default()
        .output_paths(&derivation, ["out"], |path| store.derivation(path))
        .unwrap();
    derivation.environment.insert("out".into(), outputs["out"].to_string().into());
    derivation.set_outputs(Outputs::InputAddressed(outputs)).unwrap();
    store.add_derivation(&derivation).unwrap()
}

/// The names of the outputs of what [`add_derivation`] adds.
pub(crate) fn all_outputs() -> BTreeSet<String> {
    BTreeSet::from(["out".to_owned()])
}

/// All outputs of the derivation at `path`.
pub(crate) fn outputs_of(store: &LocalStore, path: &StorePath) -> BTreeSet<DerivingPath> {
    let derivation = store.derivation(path).unwrap();
    let names = derivation.output_paths().unwrap().into_keys();
    let output =
        |name: &str| DerivingPath::Output { derivation: path.clone(), output: name.to_owned() };
    names.map(output).collect()
}

/// A builder that prints nothing.
pub(crate) fn silent_builder(store: &Arc<LocalStore>, options: Options) -> Builder {
    Builder::new(store.clone(), options, Box::new(|_| {}))
}

/// A command that builds derivations in the store at `root` one after the other, as `root` of a user
/// namespace if `is_root`. Its output has the logs, and a line that starts with [`RESULT`] for each
/// derivation. It uses the binary cache only if `TEST_CACHE` is set. `TEST_TOOLS` has more files for the sandbox, as
/// `<path there>=<path>`.
pub(crate) fn build_command(root: &Path, paths: &[StorePath], is_root: bool) -> Command {
    let this = std::env::current_exe().unwrap();
    let mut command = if is_root {
        let mut command = Command::new("unshare");
        // Its terminals are those that it may give to other users.
        let script = "mount -t devpts -o newinstance,ptmxmode=666 none /dev/pts
                      mount --bind /dev/pts/ptmx /dev/ptmx
                      exec \"$@\"";
        command
            .args(["--map-auto", "--map-root-user", "--mount", "sh", "-ec", script, "sh"])
            .arg(this);
        command
    } else {
        Command::new(this)
    };
    let paths: Vec<_> = paths.iter().map(ToString::to_string).collect();
    command
        .args(["--exact", "common::build", "--ignored", "--nocapture"])
        .env("TEST_ROOT", root)
        .env("TEST_PATHS", paths.join(" "))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// What the lines with the results of [`build_command`] start with.
pub(crate) const RESULT: &str = "result: ";

#[test]
#[ignore = "other tests run it in a process of its own"]
fn build() {
    let Some(root) = std::env::var_os("TEST_ROOT") else { return };
    let root = Path::new(&root);
    let (mut store, mut options) = (LocalStore::open(root).unwrap(), options());
    if std::env::var_os("TEST_CACHE").is_some() {
        (store, options) = with_cache(root, options);
    }
    options.sandbox = root.join(SANDBOX);
    for pair in std::env::var("TEST_TOOLS").unwrap_or_default().split_whitespace() {
        let (target, source) = pair.split_once('=').unwrap();
        options.paths.insert(target.into(), source.into());
    }
    let store = Arc::new(store);
    let log = |event: Event<'_>| {
        if let Event::Output(path, output) = event {
            println!("{path}: {}", String::from_utf8_lossy(output));
        }
    };
    let builder = Builder::new(store.clone(), options, Box::new(log));
    for path in std::env::var("TEST_PATHS").unwrap().split(' ') {
        let result = builder.realise(&outputs_of(&store, &path.parse().unwrap()));
        match result {
            Ok(()) => println!("\n{RESULT}built"),
            Err(error) => println!("\n{RESULT}{error}"),
        }
    }
}
