//! Opening the stores that URLs name.

use std::collections::HashMap;
use std::env;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex, PoisonError};

use anstream::eprintln;
use anyhow::{Context as _, Result, bail, ensure};
use build::{Builder, Options};
use clap::Args;
use daemon::Daemon;
use percent_encoding::percent_decode_str;
use store::{BinaryCache, Build, Event, LocalStore, Log, PublicKey, Store, StorePath};

/// The options that say which stores to use, and how to build in them.
#[derive(Args, Debug)]
pub(crate) struct StoreOptions {
    /// The store: `daemon`, `unix://<socket>[?root=<directory>]`, `ssh-ng://<host>`, or the directory of a local store
    #[arg(long, global = true, env = "NIX_REMOTE", default_value = "auto", value_name = "URL")]
    store: String,
    /// The store for the evaluation, which is on this machine. By default, it is that of `--store`
    #[arg(long, global = true, value_name = "URL")]
    eval_store: Option<String>,
    /// Print the output of builders
    #[arg(long, short = 'L', global = true)]
    print_build_logs: bool,
    /// The number of builders that run at a time in a local store
    #[arg(long, short = 'j', global = true, default_value_t = 1, value_name = "NUMBER")]
    max_jobs: usize,
    /// The number of cores that a builder in a local store uses. 0 stands for all
    #[arg(long, global = true, default_value_t = 0, value_name = "NUMBER")]
    cores: usize,
    /// The binary caches for a local store, separated by spaces
    #[arg(long, global = true, default_value = "https://cache.nixos.org", value_name = "URLS")]
    substituters: String,
    /// The keys whose signatures a local store accepts, separated by spaces
    #[arg(
        long,
        global = true,
        default_value = "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=",
        value_name = "KEYS"
    )]
    trusted_public_keys: String,
    /// Paths of this machine that builders in a local store see, separated by spaces, as in `/bin/sh=<path>`
    #[arg(
        long,
        global = true,
        default_value = "",
        hide_default_value = true,
        value_name = "PATHS"
    )]
    sandbox_paths: String,
}

/// A store, and what builds in it.
#[derive(Clone, Debug)]
pub(crate) struct Opened {
    pub(crate) store: Arc<dyn Store>,
    pub(crate) builder: Arc<dyn Build>,
}

impl StoreOptions {
    /// Opens the store for builds and that for the evaluation, which may be the same.
    pub(crate) fn open_both(&self) -> Result<(Opened, Opened)> {
        let store = self.open(&self.store)?;
        let evaluation = match &self.eval_store {
            Some(url) if normalize(url) != normalize(&self.store) => self.open(url)?,
            _ => store.clone(),
        };
        Ok((store, evaluation))
    }

    /// The directory of the local store that the options name, which is that of the system by default.
    pub(crate) fn root(&self) -> Result<&Path> {
        match normalize(&self.store) {
            "daemon" | "local" => Ok(Path::new("/")),
            url if url.contains("://") => bail!("'{url}' is not a local store"),
            directory => Ok(Path::new(directory)),
        }
    }

    /// What prints the events of a store.
    pub(crate) fn log(&self) -> Log {
        log(self.print_build_logs)
    }

    pub(crate) fn open(&self, url: &str) -> Result<Opened> {
        let log = self.log();
        let daemon = match normalize(url) {
            "daemon" => {
                let socket = env::var_os("NIX_DAEMON_SOCKET_PATH");
                Daemon::connect(socket.unwrap_or_else(|| daemon::SOCKET.into()), "/", log)
            }
            url if let Some(url) = url.strip_prefix("unix://") => {
                let (socket, root) = url.split_once("?root=").unwrap_or((url, "/"));
                Daemon::connect(socket, root, log)
            }
            url if let Some(host) = url.strip_prefix("ssh-ng://") => Daemon::spawn(ssh(host)?, log),
            url if url.contains("://") => bail!("the type of the store '{url}' is not supported"),
            directory => return self.open_local(directory, log),
        };
        let daemon = Arc::new(daemon.with_context(|| format!("cannot open the store '{url}'"))?);
        Ok(Opened { store: daemon.clone(), builder: daemon })
    }

    fn open_local(&self, directory: &str, log: Log) -> Result<Opened> {
        let keys = self.trusted_public_keys.split_whitespace();
        let keys = keys.map(str::parse).collect::<store::Result<Vec<PublicKey>>>()?;
        let root = if directory == "local" { "/" } else { directory };
        let store = Arc::new(LocalStore::open(root)?.with_keys(keys.clone()));
        let mut options = Options::new(env::current_exe()?.with_file_name("nyx-sandbox"));
        options.jobs = self.max_jobs;
        if self.cores > 0 {
            options.cores = self.cores;
        }
        let paths = self.sandbox_paths.split_whitespace();
        let paths = paths.map(|path| path.split_once('=').unwrap_or((path, path)));
        options.paths = paths.map(|(inside, outside)| (inside.into(), outside.into())).collect();
        let caches = self.substituters.split_whitespace();
        options.caches = caches.map(|url| BinaryCache::new(url, keys.clone())).collect();
        let builder = Arc::new(Builder::new(store.clone(), options, log));
        Ok(Opened { store, builder })
    }
}

fn normalize(url: &str) -> &str {
    if matches!(url, "" | "auto") { "daemon" } else { url }
}

/// The command that starts the daemon of another machine, which `[<user>@]<host>[:<port>][?<parameters>]` names.
fn ssh(url: &str) -> Result<Command> {
    let (host, parameters) = url.split_once('?').unwrap_or((url, ""));
    ensure!(!host.is_empty() && !host.contains('/'), "'ssh-ng://{url}' names no host");
    let mut command = Command::new("ssh");
    let options = env::var("NIX_SSHOPTS").unwrap_or_default();
    command.args(shlex::split(&options).context("NIX_SSHOPTS is malformed")?);
    let mut program = "nix-daemon".to_owned();
    for parameter in parameters.split('&').filter(|parameter| !parameter.is_empty()) {
        let (name, value) = parameter.split_once('=').unwrap_or((parameter, ""));
        let value = percent_decode_str(value).decode_utf8()?.into_owned();
        match name {
            "remote-program" => program = value,
            "ssh-key" => {
                command.args(["-i", &value]);
            }
            _ => bail!("the parameter '{name}' of a store is not supported"),
        }
    }
    let host = match host.rsplit_once(':') {
        Some((host, port)) if !port.ends_with(']') => {
            command.args(["-p", port]);
            host
        }
        _ => host,
    };
    command.arg("--").arg(host.replace(['[', ']'], "")).args([&program, "--stdio"]);
    Ok(command)
}

/// Prints what happens to the standard error stream.
fn log(prints_output: bool) -> Log {
    // The last line of each builder, as far as it is there.
    let lines = Mutex::new(HashMap::<StorePath, Vec<u8>>::new());
    Box::new(move |event| match event {
        Event::Copying(path) => eprintln!("copying path '{path}'..."),
        Event::Building(path) => eprintln!("building '{path}'..."),
        Event::Message(message) => eprintln!("{message}"),
        Event::Output(path, output) if prints_output => {
            let mut lines = lines.lock().unwrap_or_else(PoisonError::into_inner);
            let line = lines.entry(path.clone()).or_default();
            line.extend(output);
            if let Some(end) = line.iter().rposition(|&byte| byte == b'\n') {
                let name = path.derivation_name().unwrap_or_default();
                for line in String::from_utf8_lossy(&line[..end]).split('\n') {
                    eprintln!("{name}> {line}");
                }
                line.drain(..=end);
            }
        }
        Event::Output(..) | Event::Done(_) => {}
    })
}

/// The store path that `path` is in, after the symbolic links that lead there from outside.
pub(crate) fn follow(path: &Path) -> Option<StorePath> {
    let mut path = path.to_owned();
    loop {
        if let Some((path, _)) = path.to_str().and_then(|path| StorePath::split(path).ok()) {
            return Some(path);
        }
        let target = path.read_link().ok()?;
        path = path.parent()?.join(target);
    }
}
