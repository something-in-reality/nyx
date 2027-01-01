//! The settings of Nix, as far as they are used here.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;
use std::{env, fs, io, thread};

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
        let mut settings = self.clone();
        let (of_daemon, others) = settings.fields();
        texts(of_daemon.into_iter().chain(others))
    }

    /// The [values](Settings::values) of the settings about builds and collections, which a daemon does for its client.
    /// No other one is sent to it: it may be on another machine, and the access tokens are among them.
    pub(crate) fn values_of_daemon(&self) -> BTreeMap<&'static str, String> {
        texts(self.clone().fields().0)
    }

    /// Every setting by its name: first those about builds and collections, then the others.
    fn fields(
        &mut self,
    ) -> (impl IntoIterator<Item = Named<'_>>, impl IntoIterator<Item = Named<'_>>) {
        let of_daemon = [
            ("connect-timeout", Field::Seconds(&mut self.connect_timeout)),
            ("cores", Field::Number(&mut self.cores)),
            ("extra-platforms", Field::Set(&mut self.extra_platforms)),
            ("fallback", Field::Flag(&mut self.fallback)),
            ("keep-derivations", Field::Flag(&mut self.keep_derivations)),
            ("keep-going", Field::Flag(&mut self.keep_going)),
            ("keep-outputs", Field::Flag(&mut self.keep_outputs)),
            ("log-lines", Field::Number(&mut self.log_lines)),
            ("max-free", Field::Bytes(&mut self.max_free)),
            ("max-jobs", Field::Jobs(&mut self.max_jobs)),
            ("max-silent-time", Field::Seconds(&mut self.max_silent_time)),
            ("min-free", Field::Bytes(&mut self.min_free)),
            ("sandbox-paths", Field::Paths(&mut self.sandbox_paths)),
            ("substitute", Field::Flag(&mut self.substitute)),
            ("substituters", Field::List(&mut self.substituters)),
            ("system", Field::Text(&mut self.system)),
            ("system-features", Field::Set(&mut self.system_features)),
            ("timeout", Field::Seconds(&mut self.timeout)),
            ("trusted-public-keys", Field::List(&mut self.trusted_public_keys)),
        ];
        let others = [
            ("access-tokens", Field::Tokens(&mut self.access_tokens)),
            ("allowed-users", Field::Fixed("*")),
            ("auto-optimise-store", Field::Fixed("false")),
            ("build-users-group", Field::Group(&mut self.build_users_group)),
            ("builders", Field::Fixed("")),
            ("experimental-features", Field::Features),
            ("require-sigs", Field::Fixed("true")),
            ("sandbox", Field::Fixed("true")),
            ("sandbox-fallback", Field::Fixed("false")),
            ("tarball-ttl", Field::Seconds(&mut self.tarball_ttl)),
            ("trusted-substituters", Field::Fixed("")),
            ("trusted-users", Field::List(&mut self.trusted_users)),
            ("use-xdg-base-directories", Field::Flag(&mut self.use_xdg_base_directories)),
            ("warn-dirty", Field::Flag(&mut self.warn_dirty)),
        ];
        (of_daemon, others)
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
        let (of_daemon, others) = self.fields();
        let field = of_daemon.into_iter().chain(others).find(|(name, _)| *name == setting);
        let (_, field) = field.ok_or_else(|| SettingsError::Unknown(name.to_owned()))?;
        field.set(value, extra, wrong)
    }
}

/// A setting with its name.
type Named<'a> = (&'static str, Field<'a>);

/// The value of a setting, by what it can be.
enum Field<'a> {
    Flag(&'a mut bool),
    Number(&'a mut usize),
    /// A number, or `auto` for that of the processors.
    Jobs(&'a mut usize),
    Bytes(&'a mut u64),
    Seconds(&'a mut Duration),
    Text(&'a mut String),
    Group(&'a mut String),
    List(&'a mut Vec<String>),
    Set(&'a mut BTreeSet<String>),
    Paths(&'a mut BTreeMap<PathBuf, PathBuf>),
    /// Secrets, by the host.
    Tokens(&'a mut BTreeMap<String, String>),
    /// Some of [`FEATURES`], which are all on.
    Features,
    /// The one value that the setting has here.
    Fixed(&'static str),
}

impl Field<'_> {
    /// Changes the value to `value`, or adds this if it is `extra`. `wrong` is the error for what the value has to be.
    fn set(self, value: &str, extra: bool, wrong: impl Fn(&str) -> SettingsError) -> Result<()> {
        let words = value.split_whitespace();
        match self {
            Self::Flag(field) => {
                *field = parse_bool(value).ok_or_else(|| wrong("true or false"))?;
            }
            Self::Number(field) => *field = number(value).ok_or_else(|| wrong("a number"))?,
            Self::Jobs(field) if value == "auto" => *field = processors(),
            Self::Jobs(field) => *field = number(value).ok_or_else(|| wrong("a number or auto"))?,
            Self::Bytes(field) => *field = size(value).ok_or_else(|| wrong("a number of bytes"))?,
            Self::Seconds(field) => {
                let seconds = number(value).ok_or_else(|| wrong("a number of seconds"))?;
                *field = Duration::from_secs(seconds);
            }
            Self::Group(_) if value.is_empty() => return Err(wrong("the name of a group")),
            Self::Text(field) | Self::Group(field) => value.clone_into(field),
            Self::List(field) => {
                field.retain(|_| extra);
                field.extend(words.map(str::to_owned));
            }
            Self::Set(field) => {
                field.retain(|_| extra);
                field.extend(words.map(str::to_owned));
            }
            Self::Paths(field) => {
                field.retain(|_, _| extra);
                let paths = words.map(|word| word.split_once('=').unwrap_or((word, word)));
                field.extend(paths.map(|(inside, outside)| (inside.into(), outside.into())));
            }
            Self::Tokens(field) => {
                field.retain(|_, _| extra);
                for word in words {
                    // The value is a secret.
                    let syntax = || SettingsError::Syntax("access-tokens = …".to_owned());
                    let (host, token) = word.split_once('=').ok_or_else(syntax)?;
                    field.insert(host.to_owned(), token.to_owned());
                }
            }
            Self::Features => {
                if !words.into_iter().all(|word| FEATURES.contains(&word)) {
                    return Err(wrong(&format!("some of '{}'", FEATURES.join(" "))));
                }
            }
            Self::Fixed(fixed) => {
                let is_same = value == fixed
                    || parse_bool(value).is_some_and(|value| Some(value) == parse_bool(fixed));
                if !(is_same || extra && value.is_empty()) {
                    return Err(wrong(&format!("'{fixed}'")));
                }
            }
        }
        Ok(())
    }

    /// The value as it is written. A token is `…`.
    fn text(self) -> String {
        match self {
            Self::Flag(field) => field.to_string(),
            Self::Number(field) | Self::Jobs(field) => field.to_string(),
            Self::Bytes(field) => field.to_string(),
            Self::Seconds(field) => field.as_secs().to_string(),
            Self::Text(field) | Self::Group(field) => field.clone(),
            Self::List(field) => field.join(" "),
            Self::Set(field) => join(field.iter().cloned()),
            Self::Paths(field) => join(field.iter().map(|(inside, outside)| {
                let [inside, outside] = [inside, outside].map(|path| path.display().to_string());
                if inside == outside { inside } else { format!("{inside}={outside}") }
            })),
            Self::Tokens(field) => join(field.keys().map(|host| format!("{host}=…"))),
            Self::Features => FEATURES.join(" "),
            Self::Fixed(fixed) => fixed.to_owned(),
        }
    }
}

fn join(words: impl Iterator<Item = String>) -> String {
    words.collect::<Vec<_>>().join(" ")
}

fn texts<'a>(fields: impl IntoIterator<Item = Named<'a>>) -> BTreeMap<&'static str, String> {
    fields.into_iter().map(|(name, field)| (name, field.text())).collect()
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
        assert!(!settings.values_of_daemon().contains_key("access-tokens"));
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
