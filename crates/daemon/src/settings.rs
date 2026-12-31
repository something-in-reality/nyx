//! The settings of Nix, as far as they are used here.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;
use std::{env, fs, io, thread};

/// The settings that have one value here, which may be written.
const FIXED: &[(&str, &str)] = &[
    ("allowed-users", "*"),
    ("auto-optimise-store", "false"),
    ("builders", ""),
    ("require-sigs", "true"),
    ("sandbox", "true"),
    ("sandbox-fallback", "false"),
    ("trusted-substituters", ""),
];

/// The settings about builds and collections, which a daemon does for its client. No other one is sent to it: it may be
/// on another machine, and the access tokens are among them.
const OF_DAEMONS: &[&str] = &[
    "connect-timeout",
    "cores",
    "extra-platforms",
    "fallback",
    "keep-derivations",
    "keep-going",
    "keep-outputs",
    "log-lines",
    "max-free",
    "max-jobs",
    "max-silent-time",
    "min-free",
    "sandbox-paths",
    "substitute",
    "substituters",
    "system",
    "system-features",
    "timeout",
    "trusted-public-keys",
];

/// The experimental features of Nix that are always on here.
const FEATURES: &[&str] = &["flakes", "nix-command"];

/// An error of the settings.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SettingsError {
    /// There is no such setting here.
    #[error("unknown setting '{0}'")]
    Unknown(String),
    /// The value cannot be that of the setting.
    #[error("'{value}' is not a value of the setting '{name}', which has to be {expected}")]
    Value {
        /// The setting.
        name: String,
        /// The value.
        value: String,
        /// What the value has to be.
        expected: String,
    },
    /// A line of a file is no setting.
    #[error("syntax error in the configuration line '{0}'")]
    Syntax(String),
    /// A file cannot be read.
    #[error("{}: {source}", path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// The cause.
        source: io::Error,
    },
}

type Result<T, E = SettingsError> = std::result::Result<T, E>;

/// The settings of a program that uses a store, and of the daemon that serves one.
///
/// They have the names and the meaning that the manual of Nix gives them.
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(clippy::struct_excessive_bools, reason = "each one is a setting")]
pub struct Settings {
    /// `max-jobs`
    pub max_jobs: usize,
    /// `cores`, where 0 stands for all.
    pub cores: usize,
    /// `keep-going`
    pub keep_going: bool,
    /// `log-lines`
    pub log_lines: usize,
    /// `timeout`, where 0 stands for no limit.
    pub timeout: Duration,
    /// `max-silent-time`, where 0 stands for no limit.
    pub max_silent_time: Duration,
    /// `system`: that of evaluations, for which this machine builds.
    pub system: String,
    /// `extra-platforms`: the other systems for which this machine builds.
    pub extra_platforms: BTreeSet<String>,
    /// `build-users-group`: its members are the users of builders if the process that builds is root.
    pub build_users_group: String,
    /// `system-features`
    pub system_features: BTreeSet<String>,
    /// `sandbox-paths`: what builders see, by its path in the sandbox.
    pub sandbox_paths: BTreeMap<PathBuf, PathBuf>,
    /// `substitute`
    pub substitute: bool,
    /// `substituters`
    pub substituters: Vec<String>,
    /// `trusted-public-keys`
    pub trusted_public_keys: Vec<String>,
    /// `fallback`
    pub fallback: bool,
    /// `connect-timeout`
    pub connect_timeout: Duration,
    /// `min-free`
    pub min_free: u64,
    /// `max-free`
    pub max_free: u64,
    /// `keep-derivations`
    pub keep_derivations: bool,
    /// `keep-outputs`
    pub keep_outputs: bool,
    /// `trusted-users`
    pub trusted_users: Vec<String>,
    /// `access-tokens`, by the host.
    pub access_tokens: BTreeMap<String, String>,
    /// `tarball-ttl`
    pub tarball_ttl: Duration,
    /// `warn-dirty`
    pub warn_dirty: bool,
    /// `use-xdg-base-directories`, on which nothing depends here.
    pub use_xdg_base_directories: bool,
}

impl Default for Settings {
    fn default() -> Self {
        let mut sandbox_paths = BTreeMap::new();
        if let Some(shell) = option_env!("NYX_SANDBOX_SHELL") {
            sandbox_paths.insert("/bin/sh".into(), shell.into());
        }
        Self {
            max_jobs: 1,
            cores: 0,
            keep_going: false,
            log_lines: 25,
            timeout: Duration::ZERO,
            max_silent_time: Duration::ZERO,
            system: store::system(),
            extra_platforms: store::extra_platforms(),
            build_users_group: "nixbld".to_owned(),
            system_features: store::system_features(),
            sandbox_paths,
            substitute: true,
            substituters: vec!["https://cache.nixos.org/".to_owned()],
            trusted_public_keys: vec![
                "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=".to_owned(),
            ],
            fallback: false,
            connect_timeout: Duration::from_secs(15),
            min_free: 0,
            max_free: u64::MAX,
            keep_derivations: true,
            keep_outputs: false,
            trusted_users: vec!["root".to_owned()],
            access_tokens: BTreeMap::new(),
            tarball_ttl: Duration::from_hours(1),
            warn_dirty: true,
            use_xdg_base_directories: false,
        }
    }
}

impl Settings {
    /// The settings of this machine and this process: those of the file `nix.conf` in `/etc/nix`, or
    /// in the directory that the variable `NIX_CONF_DIR` names, and then those of the variable
    /// `NIX_CONFIG`.
    ///
    /// # Errors
    ///
    /// If a file cannot be read, or a setting is unknown or has a wrong value.
    pub fn load() -> Result<Self> {
        let directory = env::var_os("NIX_CONF_DIR").map_or("/etc/nix".into(), PathBuf::from);
        let mut lines = Vec::new();
        include(&directory.join("nix.conf"), false, &mut lines)?;
        lines.extend(Self::of_environment()?);
        let mut settings = Self::default();
        for (name, value) in lines {
            settings.set(&name, &value)?;
        }
        Ok(settings)
    }

    /// The settings by their names, with their values as text. A token shows as `…`.
    #[must_use]
    pub fn values(&self) -> BTreeMap<&'static str, String> {
        let paths = self.sandbox_paths.iter();
        let paths = paths.map(|(inside, outside)| {
            if inside == outside {
                inside.display().to_string()
            } else {
                format!("{}={}", inside.display(), outside.display())
            }
        });
        let tokens = self.access_tokens.keys().map(|host| format!("{host}=…"));
        let join = |words: &BTreeSet<String>| {
            words.iter().map(String::as_str).collect::<Vec<_>>().join(" ")
        };
        let mut values = BTreeMap::from([
            ("access-tokens", tokens.collect::<Vec<_>>().join(" ")),
            ("build-users-group", self.build_users_group.clone()),
            ("connect-timeout", self.connect_timeout.as_secs().to_string()),
            ("cores", self.cores.to_string()),
            ("experimental-features", FEATURES.join(" ")),
            ("extra-platforms", join(&self.extra_platforms)),
            ("fallback", self.fallback.to_string()),
            ("keep-derivations", self.keep_derivations.to_string()),
            ("keep-going", self.keep_going.to_string()),
            ("keep-outputs", self.keep_outputs.to_string()),
            ("log-lines", self.log_lines.to_string()),
            ("max-free", self.max_free.to_string()),
            ("max-jobs", self.max_jobs.to_string()),
            ("max-silent-time", self.max_silent_time.as_secs().to_string()),
            ("min-free", self.min_free.to_string()),
            ("sandbox-paths", paths.collect::<Vec<_>>().join(" ")),
            ("substitute", self.substitute.to_string()),
            ("substituters", self.substituters.join(" ")),
            ("system", self.system.clone()),
            ("system-features", join(&self.system_features)),
            ("tarball-ttl", self.tarball_ttl.as_secs().to_string()),
            ("timeout", self.timeout.as_secs().to_string()),
            ("trusted-public-keys", self.trusted_public_keys.join(" ")),
            ("trusted-users", self.trusted_users.join(" ")),
            ("use-xdg-base-directories", self.use_xdg_base_directories.to_string()),
            ("warn-dirty", self.warn_dirty.to_string()),
        ]);
        values.extend(FIXED.iter().map(|(name, value)| (*name, (*value).to_owned())));
        values
    }

    /// The settings in the variable `NIX_CONFIG` and the files that it includes, in order.
    ///
    /// # Errors
    ///
    /// If a line is no setting, or a file cannot be read.
    pub fn of_environment() -> Result<Vec<(String, String)>> {
        let mut lines = Vec::new();
        if let Ok(text) = env::var("NIX_CONFIG") {
            read(&text, Path::new("/"), &mut lines)?;
        }
        Ok(lines)
    }

    /// Whether the setting `name` is for the daemon that builds for a client.
    pub(crate) fn is_of_daemon(name: &str) -> bool {
        OF_DAEMONS.contains(&name)
    }

    /// The setting that `name` stands for, and whether its value is added to the present one, which `extra-` before the
    /// setting means.
    #[must_use]
    pub fn resolve(name: &str) -> (&str, bool) {
        match name.strip_prefix("extra-") {
            Some(setting) if name != "extra-platforms" => (setting, true),
            _ => (name, false),
        }
    }

    /// Sets the setting `name`, or adds to it; see [`Settings::resolve`].
    ///
    /// # Errors
    ///
    /// If the setting is unknown, or cannot have this value.
    pub fn set(&mut self, name: &str, value: &str) -> Result<()> {
        let (setting, extra) = Self::resolve(name);
        let wrong = |expected: &str| SettingsError::Value {
            name: name.to_owned(),
            value: value.to_owned(),
            expected: expected.to_owned(),
        };
        let words = || value.split_whitespace().map(str::to_owned);
        let boolean = || parse_bool(value).ok_or_else(|| wrong("true or false"));
        let extend = |list: &mut Vec<String>| {
            if !extra {
                list.clear();
            }
            list.extend(words());
        };
        let extend_set = |set: &mut BTreeSet<String>| {
            if !extra {
                set.clear();
            }
            set.extend(words());
        };
        match setting {
            "max-jobs" if value == "auto" => self.max_jobs = processors(),
            "max-jobs" => self.max_jobs = number(value).ok_or_else(|| wrong("a number or auto"))?,
            "cores" => self.cores = number(value).ok_or_else(|| wrong("a number"))?,
            "build-users-group" if value.is_empty() => return Err(wrong("the name of a group")),
            "build-users-group" => value.clone_into(&mut self.build_users_group),
            "keep-going" => self.keep_going = boolean()?,
            "log-lines" => self.log_lines = number(value).ok_or_else(|| wrong("a number"))?,
            "system" => value.clone_into(&mut self.system),
            "extra-platforms" => extend_set(&mut self.extra_platforms),
            "system-features" => extend_set(&mut self.system_features),
            "sandbox-paths" => {
                if !extra {
                    self.sandbox_paths.clear();
                }
                for word in value.split_whitespace() {
                    let (inside, outside) = word.split_once('=').unwrap_or((word, word));
                    self.sandbox_paths.insert(inside.into(), outside.into());
                }
            }
            "substitute" => self.substitute = boolean()?,
            "substituters" => extend(&mut self.substituters),
            "trusted-public-keys" => extend(&mut self.trusted_public_keys),
            "fallback" => self.fallback = boolean()?,
            "connect-timeout" => {
                self.connect_timeout =
                    seconds(value).ok_or_else(|| wrong("a number of seconds"))?;
            }
            "max-silent-time" => {
                self.max_silent_time =
                    seconds(value).ok_or_else(|| wrong("a number of seconds"))?;
            }
            "timeout" => {
                self.timeout = seconds(value).ok_or_else(|| wrong("a number of seconds"))?;
            }
            "min-free" => self.min_free = size(value).ok_or_else(|| wrong("a number of bytes"))?,
            "max-free" => self.max_free = size(value).ok_or_else(|| wrong("a number of bytes"))?,
            "keep-derivations" => self.keep_derivations = boolean()?,
            "keep-outputs" => self.keep_outputs = boolean()?,
            "trusted-users" => extend(&mut self.trusted_users),
            "access-tokens" => {
                if !extra {
                    self.access_tokens.clear();
                }
                for word in value.split_whitespace() {
                    let (host, token) = word.split_once('=').ok_or_else(|| {
                        // The value is a secret.
                        SettingsError::Syntax("access-tokens = …".to_owned())
                    })?;
                    self.access_tokens.insert(host.to_owned(), token.to_owned());
                }
            }
            "tarball-ttl" => {
                self.tarball_ttl = seconds(value).ok_or_else(|| wrong("a number of seconds"))?;
            }
            "warn-dirty" => self.warn_dirty = boolean()?,
            "use-xdg-base-directories" => self.use_xdg_base_directories = boolean()?,
            "experimental-features" => {
                if !value.split_whitespace().all(|word| FEATURES.contains(&word)) {
                    return Err(wrong(&format!("some of '{}'", FEATURES.join(" "))));
                }
            }
            _ => {
                let Some((_, fixed)) = FIXED.iter().find(|(name, _)| *name == setting) else {
                    return Err(SettingsError::Unknown(name.to_owned()));
                };
                let is_same = value == *fixed
                    || parse_bool(value).is_some_and(|value| Some(value) == parse_bool(fixed));
                if !(is_same || extra && value.is_empty()) {
                    return Err(wrong(&format!("'{fixed}'")));
                }
            }
        }
        Ok(())
    }
}

/// Adds the settings in the file at `path`.
fn include(path: &Path, is_required: bool, lines: &mut Vec<(String, String)>) -> Result<()> {
    match fs::read_to_string(path) {
        Ok(text) => read(&text, path.parent().unwrap_or(path), lines),
        Err(error) if !is_required && error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(SettingsError::Io { path: path.to_owned(), source }),
    }
}

/// Adds the settings in the text of a file in `directory`.
fn read(text: &str, directory: &Path, lines: &mut Vec<(String, String)>) -> Result<()> {
    for line in text.lines() {
        if let Some((kind @ ("include" | "!include"), path)) =
            line.trim().split_once(char::is_whitespace)
        {
            include(&directory.join(path.trim()), kind == "include", lines)?;
        } else if let Some((name, value)) = parse_line(line)? {
            lines.push((name.to_owned(), value.to_owned()));
        }
    }
    Ok(())
}

/// The name and the value of the setting in a line, or `None` if there is nothing but a comment.
fn parse_line(line: &str) -> Result<Option<(&str, &str)>> {
    let line = line.split('#').next().unwrap_or_default().trim();
    if line.is_empty() {
        return Ok(None);
    }
    let (name, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let value = rest.trim_start().strip_prefix('=');
    let value = value.filter(|value| value.is_empty() || value.starts_with(char::is_whitespace));
    let value = value.ok_or_else(|| SettingsError::Syntax(line.to_owned()))?;
    Ok(Some((name, value.trim())))
}

fn processors() -> usize {
    thread::available_parallelism().map_or(1, Into::into)
}

fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "true" | "yes" | "1" => Some(true),
        "false" | "no" | "0" => Some(false),
        _ => None,
    }
}

fn number<T: FromStr>(value: &str) -> Option<T> {
    value.parse().ok()
}

fn seconds(value: &str) -> Option<Duration> {
    number(value).map(Duration::from_secs)
}

/// A number of bytes, which may have one of the units K, M, G and T.
fn size(value: &str) -> Option<u64> {
    let shift = match value.bytes().last()?.to_ascii_uppercase() {
        b'K' => 10,
        b'M' => 20,
        b'G' => 30,
        b'T' => 40,
        _ => return number(value),
    };
    number::<u64>(&value[..value.len() - 1])?.checked_mul(1 << shift)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(settings: &mut Settings, name: &str, value: &str) -> String {
        settings.set(name, value).unwrap_err().to_string()
    }

    #[test]
    fn a_file_with_included_files() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nix.conf");
        fs::write(directory.path().join("tokens"), "access-tokens = github.com=a b=c\n").unwrap();
        let text = "# a comment\nmax-jobs = 3 # another\n\n!include tokens\n!include missing\n\
                    substituters = a b\nextra-substituters = c\nbuilders = \nsandbox = 1\n\
                    extra-sandbox-paths = /a=/b /c\nmin-free = 2G\nmax-free=5\n";
        fs::write(&path, text.replace("max-free=5\n", "")).unwrap();
        let mut settings = Settings::default();
        let mut lines = Vec::new();
        // As in `NIX_CONFIG`.
        read(&format!("include {}", path.display()), Path::new("/"), &mut lines).unwrap();
        for (name, value) in &lines {
            settings.set(name, value).unwrap();
        }
        assert_eq!(settings.max_jobs, 3);
        assert_eq!(settings.substituters, ["a", "b", "c"]);
        assert_eq!(settings.access_tokens["github.com"], "a");
        assert_eq!(settings.sandbox_paths[Path::new("/a")], Path::new("/b"));
        assert_eq!(settings.sandbox_paths[Path::new("/c")], Path::new("/c"));
        assert_eq!(settings.min_free, 2 << 30);

        let syntax = read("max-free=5", Path::new("/"), &mut lines);
        assert!(matches!(syntax, Err(SettingsError::Syntax(_))));
        include(&directory.path().join("missing"), true, &mut lines).unwrap_err();
    }

    #[test]
    fn daemons_have_settings_of_this_name() {
        let settings = Settings::default().values();
        assert!(OF_DAEMONS.iter().all(|name| settings.contains_key(name)));
    }

    #[test]
    fn features_are_added_to_those_of_the_machine() {
        let mut settings = Settings::default();
        settings.set("extra-system-features", "special").unwrap();
        let features = &settings.system_features;
        assert!(features.contains("special") && features.is_superset(&store::system_features()));
        settings.set("system-features", "special").unwrap();
        assert_eq!(settings.system_features, ["special".to_owned()].into());
    }

    /// Every setting that is shown can be set to its value.
    #[test]
    fn values_can_be_set() {
        let mut settings = Settings { keep_outputs: true, ..Settings::default() };
        settings.set("sandbox-paths", "/a=/b /c").unwrap();
        settings.set("system-features", "kvm").unwrap();
        settings.set("system", "a-b").unwrap();
        settings.set("extra-platforms", "c-d").unwrap();
        settings.set("extra-extra-platforms", "e-f").unwrap();
        assert_eq!(settings.values()["extra-platforms"], "c-d e-f");
        settings.set("build-users-group", "builders").unwrap();
        let mut others = Settings { cores: 7, ..Settings::default() };
        for (name, value) in settings.values() {
            others.set(name, &value).unwrap_or_else(|error| panic!("{error}"));
        }
        assert_eq!(others, settings);
        settings.set("access-tokens", "github.com=secret").unwrap();
        assert!(!format!("{:?}", settings.values()).contains("secret"));
    }

    #[test]
    fn a_setting_with_one_value_names_it() {
        let settings = &mut Settings::default();
        assert_eq!(
            error(settings, "sandbox", "relaxed"),
            "'relaxed' is not a value of the setting 'sandbox', which has to be 'true'"
        );
        assert_eq!(
            error(settings, "builders", "ssh://a"),
            "'ssh://a' is not a value of the setting 'builders', which has to be ''"
        );
        assert_eq!(
            error(settings, "cores", "a"),
            "'a' is not a value of the setting 'cores', which has to be a number"
        );
        assert_eq!(error(settings, "colour", "a"), "unknown setting 'colour'");
        assert!(!error(settings, "access-tokens", "secret").contains("secret"));
        settings.set("experimental-features", "nix-command flakes").unwrap();
        settings.set("experimental-features", "ca-derivations").unwrap_err();
    }
}
