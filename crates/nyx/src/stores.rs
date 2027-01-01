//! Opening the stores that URLs name.

use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, PoisonError};

use anstream::eprintln;
use anyhow::{Context as _, Result, bail, ensure};
use daemon::{Daemon, open_store};
use percent_encoding::percent_decode_str;
use store::{Build, Event, GarbageOptions, Log, Manage, StorePath};

use crate::mounts::make_writable;
use crate::options::{Configuration, Options, StoreOptions};

/// A store, and what builds in it.
#[derive(Clone, Debug)]
pub(crate) struct Opened {
    pub(crate) store: Arc<dyn Manage>,
    pub(crate) builder: Arc<dyn Build>,
    /// What a collection of garbage keeps, unless a daemon has settings of its own.
    pub(crate) garbage: GarbageOptions,
}

impl Options {
    /// Opens the store for builds and that for the evaluation, which may be the same.
    pub(crate) fn open_both(&self) -> Result<(Opened, Opened)> {
        let store = self.common.open(&self.common.store)?;
        let evaluation = match &self.eval_store {
            Some(url) if normalize(url) != normalize(&self.common.store) => {
                self.common.open(url)?
            }
            _ => store.clone(),
        };
        Ok((store, evaluation))
    }
}

impl StoreOptions {
    /// The directory with the local store that the options name, which is that of the system by default. This process
    /// can write to the store afterwards, as far as its user may.
    pub(crate) fn root(&self) -> Result<&Path> {
        local(&self.store)
    }

    /// What prints the events of a store.
    pub(crate) fn log(&self) -> Log {
        log(self.prints_build_logs())
    }

    pub(crate) fn open(&self, url: &str) -> Result<Opened> {
        let Configuration { settings, given, .. } = self.configuration()?;
        let garbage = GarbageOptions {
            keep_derivations: settings.keep_derivations,
            keep_outputs: settings.keep_outputs,
            ..GarbageOptions::default()
        };
        let daemon = match normalize(url) {
            "daemon" => Daemon::connect(socket(), "/", self.log()),
            url if let Some(url) = url.strip_prefix("unix://") => {
                let (socket, root) = with_root(url)?;
                Daemon::connect(socket, root.unwrap_or("/"), self.log())
            }
            url if let Some(host) = url.strip_prefix("ssh-ng://") => {
                Daemon::spawn(ssh(host)?, self.log())
            }
            url => {
                let root = local(url)?;
                let log = Arc::new(self.log());
                let log = move |event: Event<'_>| log(event);
                let (store, builder) =
                    open_store(root, &settings, &sandbox()?, log.clone(), Box::new(log))?;
                return Ok(Opened { store, builder, garbage });
            }
        };
        let daemon = Arc::new(daemon.with_context(|| format!("cannot open the store '{url}'"))?);
        daemon.configure(&settings, &given)?;
        Ok(Opened { store: daemon.clone(), builder: daemon, garbage })
    }
}

/// The program `nyx-sandbox`, which is installed beside this one.
pub(crate) fn sandbox() -> Result<PathBuf> {
    Ok(env::current_exe()?.with_file_name("nyx-sandbox"))
}

/// The directory with the local store that `url` names; see [`StoreOptions::root`].
fn local(url: &str) -> Result<&Path> {
    let root = match normalize(url) {
        "daemon" => "/",
        url if url.contains("://") => bail!("the type of the store '{url}' is not supported"),
        // Another word is more likely a mistake than a directory.
        url if url.contains('/') && !url.contains('?') => url,
        url => match with_root(url)? {
            ("local", root) => root.unwrap_or("/"),
            _ => bail!("'{url}' is not a store; the directory of one is written with a '/'"),
        },
    };
    let root = Path::new(root);
    make_writable(root)?;
    Ok(root)
}

/// Splits `<store>[?root=<directory>]`.
fn with_root(url: &str) -> Result<(&str, Option<&str>)> {
    let Some((store, parameters)) = url.split_once('?') else { return Ok((url, None)) };
    let root = parameters.strip_prefix("root=").filter(|root| !root.contains('&'));
    let root = root.with_context(|| {
        format!("the parameters '{parameters}' of a store are not supported, only 'root'")
    })?;
    Ok((store, Some(root)))
}

/// The store that `url` stands for. That of the system is the daemon's, if there is one.
fn normalize(url: &str) -> &str {
    match url {
        "" | "auto" if socket().exists() => "daemon",
        "" | "auto" => "local",
        url => url,
    }
}

/// The socket of the daemon of this machine.
pub(crate) fn socket() -> PathBuf {
    env::var_os("NIX_DAEMON_SOCKET_PATH").map_or_else(|| daemon::SOCKET.into(), PathBuf::from)
}

/// The command that starts the daemon of another machine, which `[<user>@]<host>[:<port>][?<parameters>]` names.
///
/// As with Nix, that of `localhost` starts without `ssh`, so that `remote-program` can be any command.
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
    if host == "localhost" {
        let words =
            shlex::split(&program).context("the parameter 'remote-program' is malformed")?;
        let (program, arguments) = words.split_first().context("'remote-program' is empty")?;
        let mut command = Command::new(program);
        command.args(arguments).arg("--stdio");
        return Ok(command);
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
        // The builder has not ended its last line.
        Event::Done(path) => {
            let line = lines.lock().unwrap_or_else(PoisonError::into_inner).remove(path);
            if let Some(line) = line.filter(|line| !line.is_empty()) {
                let name = path.derivation_name().unwrap_or_default();
                eprintln!("{name}> {}", String::from_utf8_lossy(&line));
            }
        }
        Event::Output(..) => {}
    })
}

/// The store path that a path or link leads to.
pub(crate) fn store_path(path: &Path) -> Result<StorePath> {
    let path = std::path::absolute(path)?;
    follow(&path).with_context(|| format!("path '{}' is not in the Nix store", path.display()))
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A mistake is no directory for a new store.
    #[test]
    fn a_store_has_a_known_form() {
        let directory = |url| local(url).map(|it| it.to_str().unwrap().to_owned());
        assert_eq!(directory("/a/b").unwrap(), "/a/b");
        assert_eq!(directory("./a").unwrap(), "./a");
        assert_eq!(directory("local?root=/a").unwrap(), "/a");
        assert_eq!(directory("local").unwrap(), "/");
        for url in
            ["deamon", "a", "local?state=/a", "/a?root=/b", "https://a", "local?root=/a&state=/b"]
        {
            assert!(directory(url).is_err(), "{url}");
        }
        assert_eq!(with_root("/socket?root=/a").unwrap(), ("/socket", Some("/a")));
        assert!(with_root("/socket?store=/a").is_err());
    }
}
