//! Sources in git repositories, which the program `git` reads.

use std::{
    collections::HashSet,
    ffi::OsStr,
    fs,
    io::{BufRead, BufReader, Seek, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{PermissionsExt, symlink},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
};

use store::{Algorithm, Encoding, Hash};

use crate::{
    Attribute, Error, Reference, Result, error::IoContext as _, reference::git_url, url::Url,
};

/// The hash of a commit that does not exist.
pub(crate) const NO_COMMIT: &str = "0000000000000000000000000000000000000000";

/// The command with which git gets an access token of GitHub.
const HELPER: &str = r#"!f() { [ "$1" != get ] || printf 'username=x-access-token\npassword=%s\n' "$NYX_TOKEN"; }; f"#;

/// Where the files of a source are.
pub(crate) enum Files {
    /// The tracked files of a working tree and the directories that have them.
    WorkingTree(PathBuf, HashSet<PathBuf>),
    /// All files in a directory.
    Directory,
}

/// A git repository.
#[derive(Debug)]
struct Repository(PathBuf);

impl Repository {
    fn command(&self) -> Command {
        let mut command = Command::new("git");
        // Hooks of git run other programs with these.
        for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_PREFIX"] {
            command.env_remove(name);
        }
        command.arg("--no-optional-locks").arg("-C").arg(&self.0);
        command
    }

    /// The output of a command.
    fn run(&self, arguments: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Result<Vec<u8>> {
        Self::output(self.command().args(arguments))
    }

    fn output(command: &mut Command) -> Result<Vec<u8>> {
        let output = command.output().at("git")?;
        if output.status.success() {
            return Ok(output.stdout);
        }
        Err(Error::Git(String::from_utf8_lossy(&output.stderr).trim().to_owned()))
    }

    /// The output of a command that prints one line.
    fn line(&self, arguments: &[&str]) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.run(arguments)?).trim().to_owned())
    }

    fn number(&self, arguments: &[&str]) -> Result<u64> {
        let line = self.line(arguments)?;
        line.parse().map_err(|_| Error::Git(format!("'{line}' is not a number")))
    }

    fn has_commit(&self, rev: &str) -> bool {
        self.run(["cat-file", "-e", &format!("{rev}^{{commit}}")]).is_ok()
    }

    /// Adds the name of the branch that is checked out, if there is one.
    fn set_branch(&self, locked: &mut Reference) {
        if let Ok(branch) = self.line(&["symbolic-ref", "--quiet", "HEAD"]) {
            locked.set("ref", branch.as_str().into());
        }
    }

    /// The files of a commit, or those of the working tree that git tracks.
    fn entries(&self, rev: Option<&str>, reference: &Reference) -> Result<Vec<Entry>> {
        // Both commands print `<mode> <object> <number>\t<path>` for each file.
        let format = "--format=%(objectmode) %(objectname) 0%x09%(path)";
        let list = match rev {
            Some(rev) => self.run(["ls-tree", "-r", "-z", "--full-tree", format, rev])?,
            None => self.run(["ls-files", "-z", "--stage"])?,
        };
        let entry = |entry: &[u8]| {
            let tab = entry.iter().position(|&byte| byte == b'\t')?;
            let mut fields = entry[..tab].split(|&byte| byte == b' ');
            let (mode, object) = (fields.next()?.to_vec(), fields.next()?.to_vec());
            Some(Entry { mode, object, path: OsStr::from_bytes(&entry[tab + 1..]).into() })
        };
        let mut entries: Vec<_> = list.split(|&byte| byte == 0).filter_map(entry).collect();
        if reference.flag("submodules") && entries.iter().any(Entry::is_submodule) {
            return Err(Error::Unsupported("a git repository with submodules".to_owned()));
        }
        if reference.flag("exportIgnore") {
            let ignored = self.ignored(rev, &entries)?;
            entries.retain(|entry| !entry.path.ancestors().any(|path| ignored.contains(path)));
        }
        Ok(entries)
    }

    /// The files and directories with the attribute `export-ignore`.
    fn ignored(&self, rev: Option<&str>, entries: &[Entry]) -> Result<HashSet<PathBuf>> {
        let paths = entries.iter().flat_map(|entry| entry.path.ancestors());
        let paths: HashSet<_> = paths.filter(|path| !path.as_os_str().is_empty()).collect();
        let paths: Vec<_> = paths.into_iter().map(|path| path.as_os_str().as_bytes()).collect();
        let mut input = tempfile::tempfile().at("a temporary file")?;
        input.write_all(&paths.join(&0)).at("a temporary file")?;
        input.rewind().at("a temporary file")?;
        let mut command = self.command();
        command.args(["check-attr", "--stdin", "-z"]);
        command.args(rev.map(|rev| format!("--source={rev}"))).arg("export-ignore");
        let output = Self::output(command.stdin(input))?;
        // The output is `<path>\0<attribute>\0<value>\0` for each path.
        let fields: Vec<_> = output.split(|&byte| byte == 0).collect();
        let ignored = fields.as_chunks::<3>().0.iter().filter(|fields| fields[2] == b"set");
        Ok(ignored.map(|fields| OsStr::from_bytes(fields[0]).into()).collect())
    }

    /// Writes the files of a commit to the empty `directory`.
    fn write(&self, entries: &[Entry], directory: &Path) -> Result<()> {
        let mut contents = self
            .command()
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .at("git")?;
        let (Some(mut names), Some(output)) = (contents.stdin.take(), contents.stdout.take())
        else {
            unreachable!("both are pipes");
        };

        thread::scope(|scope| {
            scope.spawn(|| {
                // If git ends early, reading its output fails.
                for entry in entries.iter().filter(|entry| !entry.is_submodule()) {
                    let _ = names.write_all(&[&entry.object[..], b"\n"].concat());
                }
                drop(names);
            });
            let mut output = BufReader::new(output);
            for entry in entries {
                let file = directory.join(&entry.path);
                let parent = file.parent().unwrap_or(directory);
                fs::create_dir_all(parent).at(parent)?;
                if entry.is_submodule() {
                    fs::create_dir(&file).at(&file)?;
                    continue;
                }
                let contents = read_object(&mut output).at("git")?;
                if entry.mode == b"120000" {
                    symlink(OsStr::from_bytes(&contents), &file).at(&file)?;
                    continue;
                }
                fs::write(&file, contents).at(&file)?;
                if entry.mode == b"100755" {
                    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).at(&file)?;
                }
            }
            Ok::<_, Error>(())
        })?;
        contents.wait().at("git")?;
        Ok(())
    }
}

/// A file in a git repository.
struct Entry {
    mode: Vec<u8>,
    object: Vec<u8>,
    path: PathBuf,
}

impl Entry {
    fn is_submodule(&self) -> bool {
        self.mode == b"160000"
    }
}

/// Reads an object as `git cat-file --batch` prints it: `<hash> <type> <size>`, its contents and a line feed.
fn read_object(output: &mut impl BufRead) -> std::io::Result<Vec<u8>> {
    let mut header = String::new();
    output.read_line(&mut header)?;
    let size = header.trim_end().rsplit(' ').next().and_then(|size| size.parse::<usize>().ok());
    let size = size.ok_or_else(|| std::io::Error::other("an object is missing"))?;
    let mut contents = vec![0; size + 1];
    output.read_exact(&mut contents)?;
    contents.truncate(size);
    Ok(contents)
}

/// The directory of a repository on this machine.
fn local_repository(url: &str) -> Result<Option<PathBuf>> {
    let url = Url::parse(url)?;
    Ok((url.scheme == "file").then(|| PathBuf::from(url.path.join("/"))))
}

/// The working tree that a reference leads to, unless it names a branch, a tag or a commit.
pub(crate) fn working_directory(reference: &Reference) -> Result<Option<PathBuf>> {
    let url = git_url(reference.text("url").unwrap_or_default());
    let is_commit = reference.text("ref").is_some() || reference.text("rev").is_some();
    let Some(path) = local_repository(&url)?.filter(|_| !is_commit) else { return Ok(None) };
    let repository = Repository(path);
    let is_bare = repository.line(&["rev-parse", "--is-bare-repository"])? != "false";
    Ok((!is_bare).then_some(repository.0))
}

/// Lets git track a file of a working tree, without its contents.
pub(crate) fn track(directory: &Path, file: &Path) -> Result<()> {
    let arguments = ["add", "--intent-to-add", "--force", "--"].map(OsStr::new);
    let repository = Repository(directory.to_owned());
    repository.run(arguments.into_iter().chain([file.as_os_str()])).map(drop)
}

/// Fetches a source. Returns what is known about it, and where its files are.
///
/// The files of a commit are written to the empty `directory`. Repositories of other machines are kept in `cache`, and
/// `network` says how to connect to them.
pub(crate) fn fetch(
    reference: &Reference,
    cache: &Path,
    directory: &Path,
    network: &Network,
) -> Result<(Reference, Files)> {
    for name in ["lfs", "verifyCommit"] {
        if reference.flag(name) {
            return Err(Error::Unsupported(format!("'{name}' of a git repository")));
        }
    }
    if let Some(directory) = working_directory(reference)? {
        return working_tree(reference, &Repository(directory));
    }
    let url = git_url(reference.text("url").unwrap_or_default());
    let local = local_repository(&url)?;
    let (branch, rev) = (reference.text("ref"), reference.text("rev"));
    let repository =
        Repository(local.clone().unwrap_or_else(|| {
            cache.join(Hash::of(Algorithm::Sha256, &url).encode(Encoding::Nix32))
        }));
    let is_shallow = reference.flag("shallow");
    let mut locked = reference.clone();
    let rev = if local.is_some() {
        let name = rev.or(branch).unwrap_or("HEAD");
        repository.line(&[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{name}^{{commit}}"),
        ])?
    } else {
        if !repository.0.join("HEAD").exists() {
            fs::create_dir_all(&repository.0).at(&repository.0)?;
            repository.run(["init", "--quiet", "--bare"])?;
        }
        let remote = Remote { url: &url, network, token: None };
        let needs_branch = branch.is_none() && rev.is_none();
        let branch =
            if needs_branch { remote.default_branch()? } else { branch.map(str::to_owned) };
        if needs_branch && let Some(branch) = &branch {
            locked.set("ref", branch.as_str().into());
        }
        remote.fetch(&repository, branch.as_deref(), rev, is_shallow)?
    };
    if branch.is_none() && local.is_some() {
        repository.set_branch(&mut locked);
    }
    repository.write(&repository.entries(Some(&rev), reference)?, directory)?;
    if !is_shallow {
        locked.set("revCount", Attribute::Int(repository.number(&["rev-list", "--count", &rev])?));
    }
    locked.set(
        "lastModified",
        Attribute::Int(repository.number(&["log", "-1", "--format=%ct", &rev])?),
    );
    locked.set("rev", rev.as_str().into());
    Ok((locked, Files::Directory))
}

/// How other machines are reached.
#[derive(Debug, Default)]
pub(crate) struct Network {
    /// The command with which `git` connects to them, in place of `ssh`.
    pub(crate) ssh: Option<String>,
    pub(crate) is_offline: bool,
}

impl Network {
    /// Fails if `url` may not be used.
    pub(crate) fn check(&self, url: &str) -> Result<()> {
        if self.is_offline { Err(Error::Offline(url.to_owned())) } else { Ok(()) }
    }
}

/// A repository of another machine.
pub(crate) struct Remote<'a> {
    pub(crate) url: &'a str,
    pub(crate) network: &'a Network,
    /// An access token of GitHub.
    pub(crate) token: Option<&'a str>,
}

impl Remote<'_> {
    /// The output of a command that connects to the machine.
    fn output(&self, command: &mut Command) -> Result<Vec<u8>> {
        self.network.check(self.url)?;
        command.envs(self.network.ssh.as_ref().map(|ssh| ("GIT_SSH_COMMAND", ssh)));
        if let Some(token) = self.token {
            // git asks the helper if this machine wants to know who it is, but not for another one to which this one
            // leads. Other processes can read the arguments of a command, but not its environment.
            let Url { scheme, authority, .. } = Url::parse(self.url)?;
            let key = format!("credential.{scheme}://{}.helper", authority.unwrap_or_default());
            command.envs([
                ("GIT_CONFIG_COUNT", "2"),
                // This removes those that the user has.
                ("GIT_CONFIG_KEY_0", &key),
                ("GIT_CONFIG_VALUE_0", ""),
                ("GIT_CONFIG_KEY_1", &key),
                ("GIT_CONFIG_VALUE_1", HELPER),
                ("NYX_TOKEN", token),
            ]);
        }
        Repository::output(command)
    }

    /// The branches and tags with the given names, each with its object.
    fn list(&self, names: &[&str]) -> Result<Vec<(String, String)>> {
        let mut git = Command::new("git");
        git.args(["ls-remote", "--symref", "--", self.url]).args(names);
        let output = self.output(&mut git)?;
        let lines = String::from_utf8_lossy(&output);
        let lines = lines.lines().filter_map(|line| line.split_once('\t'));
        Ok(lines.map(|(object, name)| (name.to_owned(), object.to_owned())).collect())
    }

    /// The branch that is checked out.
    fn default_branch(&self) -> Result<Option<String>> {
        let list = self.list(&["HEAD"])?;
        Ok(list.iter().find_map(|(_, object)| Some(object.strip_prefix("ref: ")?.to_owned())))
    }

    /// The hash of the commit of a branch or tag.
    pub(crate) fn find_commit(&self, name: Option<&str>) -> Result<String> {
        let name = name.unwrap_or("HEAD");
        // `^{}` is the commit of a tag with a message.
        let names = [
            name.to_owned(),
            format!("refs/heads/{name}"),
            format!("refs/tags/{name}^{{}}"),
            format!("refs/tags/{name}"),
        ];
        let list = self.list(&names.each_ref().map(String::as_str))?;
        let mut commits = names.iter().filter_map(|name| {
            list.iter().find(|(found, object)| found == name && !object.starts_with("ref: "))
        });
        let commit = commits.next().map(|(_, object)| object.clone());
        commit.ok_or_else(|| Error::Git(format!("'{}' has no branch or tag '{name}'", self.url)))
    }

    /// Copies a commit and what it needs to `repository`, and returns its hash.
    fn fetch(
        &self,
        repository: &Repository,
        branch: Option<&str>,
        rev: Option<&str>,
        is_shallow: bool,
    ) -> Result<String> {
        // A name is that of a branch if it does not say otherwise.
        let branch = branch.map(|name| {
            if name == "HEAD" || name.starts_with("refs/") {
                name.to_owned()
            } else {
                format!("refs/heads/{name}")
            }
        });
        let is_complete = |rev: &str| {
            repository.has_commit(rev) && (is_shallow || !repository.0.join("shallow").exists())
        };
        if let Some(rev) = rev
            && is_complete(rev)
        {
            return Ok(rev.to_ascii_lowercase());
        }
        let fetch = |name: &str| {
            let mut arguments = vec!["fetch", "--quiet", "--no-tags", "--force"];
            if is_shallow {
                arguments.push("--depth=1");
            } else if repository.0.join("shallow").exists() {
                arguments.push("--unshallow");
            }
            arguments.extend(["--", self.url, name]);
            self.output(repository.command().args(arguments))
        };
        if let Some(rev) = rev {
            // Some servers give only the ends of branches and tags.
            if fetch(rev).is_err() {
                fetch(branch.as_deref().unwrap_or("refs/*:refs/*"))?;
            }
            if !repository.has_commit(rev) {
                return Err(Error::Git(format!("'{}' has no commit {rev}", self.url)));
            }
            return Ok(rev.to_ascii_lowercase());
        }
        fetch(branch.as_deref().unwrap_or("HEAD"))?;
        repository.line(&["rev-parse", "FETCH_HEAD^{commit}"])
    }
}

/// The files of a working tree. It has a commit if no file differs from it.
fn working_tree(reference: &Reference, repository: &Repository) -> Result<(Reference, Files)> {
    let mut locked = reference.clone();
    let head = repository.line(&["rev-parse", "--verify", "--quiet", "HEAD"]);
    let head = head.unwrap_or_else(|_| NO_COMMIT.to_owned());
    let changes = ["status", "--porcelain", "--untracked-files=no", "--ignore-submodules=dirty"];
    if head == NO_COMMIT {
        locked.set("lastModified", Attribute::Int(0));
    } else {
        let time = repository.number(&["log", "-1", "--format=%ct", "HEAD"])?;
        locked.set("lastModified", Attribute::Int(time));
        if repository.run(changes)?.is_empty() {
            locked.set("rev", head.as_str().into());
            repository.set_branch(&mut locked);
            if !reference.flag("shallow") {
                let count = repository.number(&["rev-list", "--count", "HEAD"])?;
                locked.set("revCount", Attribute::Int(count));
            }
        } else {
            let short = repository.line(&["rev-parse", "--short", "HEAD"])?;
            locked.set("dirtyRev", Attribute::String(format!("{head}-dirty")));
            locked.set("dirtyShortRev", Attribute::String(format!("{short}-dirty")));
        }
    }
    let mut files = HashSet::new();
    for entry in repository.entries(None, reference)? {
        for path in entry.path.ancestors() {
            if !files.insert(repository.0.join(path)) {
                break;
            }
        }
    }
    Ok((locked, Files::WorkingTree(repository.0.clone(), files)))
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    use super::*;

    /// Answers one request with `status` and `body`, and returns its lines.
    fn answer(listener: &TcpListener, status: &str, body: &str) -> String {
        // A request that does not come is a failure, and not a test without an end.
        let end = Instant::now() + Duration::from_secs(10);
        listener.set_nonblocking(true).unwrap();
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) => assert!(Instant::now() < end, "{error}"),
            }
            thread::sleep(Duration::from_millis(10));
        };
        stream.set_nonblocking(false).unwrap();
        let lines = BufReader::new(stream.try_clone().unwrap()).lines();
        let lines: Vec<_> = lines.map(Result::unwrap).take_while(|line| !line.is_empty()).collect();
        let length = body.len();
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
        )
        .unwrap();
        lines.join("\n")
    }

    /// The requests that git sends for a repository with a token, to a machine and to another one to which this one may
    /// lead, for these answers.
    fn requests(first: &[&str], second: &[(&str, &str)]) -> [Vec<String>; 2] {
        let machines = [(), ()].map(|()| TcpListener::bind("127.0.0.1:0").unwrap());
        let [here, there] = machines.each_ref().map(|it| it.local_addr().unwrap());
        let place = format!("http://{there}/a/b/info/refs?service=git-upload-pack");
        thread::scope(|scope| {
            let server = scope.spawn(|| {
                let first = first.iter().map(|status| status.replace("PLACE", &place));
                let first = first.map(|status| answer(&machines[0], &status, "")).collect();
                let second = second.iter().map(|(status, body)| answer(&machines[1], status, body));
                [first, second.collect()]
            });
            let url = format!("http://{here}/a/b");
            let remote = Remote { url: &url, network: &Network::default(), token: Some("secret") };
            remote.find_commit(None).unwrap_err();
            server.join().unwrap()
        })
    }

    #[test]
    fn a_token_is_for_one_machine() {
        let who = "401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"a\"";
        let [first, _] = requests(&[who, "404 Not Found"], &[]);
        assert!(first[1].contains("Authorization: Basic"), "{first:?}");

        let kind = "200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement";
        let service = concat!(
            "001e# service=git-upload-pack\n0000",
            "000eversion 2\n000cls-refs\n0012fetch=shallow\n0000"
        );
        // git sends its next request to the other one by itself.
        let second = [(kind, service), ("404 Not Found", "")];
        let [_, second] = requests(&["302 Found\r\nLocation: PLACE"], &second);
        assert!(second[1].starts_with("POST"), "{second:?}");
        assert!(!second.concat().contains("Authorization"), "{second:?}");
    }

    #[test]
    fn git_is_offline() {
        let network = Network { is_offline: true, ..Network::default() };
        let remote = Remote { url: "https://example.org/a", network: &network, token: None };
        assert!(matches!(remote.find_commit(None), Err(Error::Offline(_))));
    }
}
