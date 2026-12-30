//! Sources in git repositories, which the program `git` reads.

use std::{
    collections::HashSet,
    ffi::OsStr,
    fs,
    io::{BufRead, BufReader, Write},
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
const NO_COMMIT: &str = "0000000000000000000000000000000000000000";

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
        let output = self.command().args(arguments).output().at("git")?;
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

    /// Writes the files of a commit to the empty `directory`.
    fn write(&self, rev: &str, directory: &Path) -> Result<()> {
        let list = self.run(["ls-tree", "-r", "-z", "--full-tree", rev])?;
        // Each entry is `<mode> <type> <hash>\t<path>`.
        let entries: Vec<_> = list
            .split(|&byte| byte == 0)
            .filter_map(|entry| {
                let tab = entry.iter().position(|&byte| byte == b'\t')?;
                let mut fields = entry[..tab].split(|&byte| byte == b' ');
                Some((fields.next()?, fields.nth(1)?, OsStr::from_bytes(&entry[tab + 1..])))
            })
            .collect();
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
        let is_file = |mode: &[u8]| mode != b"160000";
        thread::scope(|scope| {
            scope.spawn(|| {
                // If git ends early, reading its output fails.
                for (_, hash, _) in entries.iter().filter(|(mode, ..)| is_file(mode)) {
                    let _ = names.write_all(&[hash, &b"\n"[..]].concat());
                }
                drop(names);
            });
            let mut output = BufReader::new(output);
            for &(mode, _, path) in &entries {
                let file = directory.join(path);
                let parent = file.parent().unwrap_or(directory);
                fs::create_dir_all(parent).at(parent)?;
                if !is_file(mode) {
                    // A submodule.
                    fs::create_dir(&file).at(&file)?;
                    continue;
                }
                let contents = read_object(&mut output).at("git")?;
                if mode == b"120000" {
                    symlink(OsStr::from_bytes(&contents), &file).at(&file)?;
                    continue;
                }
                fs::write(&file, contents).at(&file)?;
                if mode == b"100755" {
                    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).at(&file)?;
                }
            }
            Ok::<_, Error>(())
        })?;
        contents.wait().at("git")?;
        Ok(())
    }

    /// The files of the working tree that git tracks, and the directories that have them.
    fn tracked(&self) -> Result<HashSet<PathBuf>> {
        let list = self.run(["ls-files", "-z"])?;
        let mut files = HashSet::new();
        for name in list.split(|&byte| byte == 0).filter(|name| !name.is_empty()) {
            let file = self.0.join(OsStr::from_bytes(name));
            for path in file.ancestors().take_while(|path| *path != self.0) {
                if !files.insert(path.to_owned()) {
                    break;
                }
            }
        }
        Ok(files)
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

/// Fetches a source. Returns what is known about it, and where its files are.
///
/// The files of a commit are written to the empty `directory`. Repositories of other machines are kept in `cache`.
pub(crate) fn fetch(
    reference: &Reference,
    cache: &Path,
    directory: &Path,
) -> Result<(Reference, Files)> {
    for name in ["exportIgnore", "lfs", "submodules", "verifyCommit"] {
        if reference.flag(name) {
            return Err(Error::Unsupported(format!("'{name}' of a git repository")));
        }
    }
    let url = git_url(reference.text("url").unwrap_or_default());
    let parsed = Url::parse(&url)?;
    let local = (parsed.scheme == "file").then(|| PathBuf::from(parsed.path.join("/")));
    let (branch, rev) = (reference.text("ref"), reference.text("rev"));
    if let (Some(path), None, None) = (&local, branch, rev) {
        let repository = Repository(path.clone());
        if repository.line(&["rev-parse", "--is-bare-repository"])? == "false" {
            return working_tree(reference, &repository);
        }
    }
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
        if !repository.0.exists() {
            fs::create_dir_all(&repository.0).at(&repository.0)?;
            repository.run(["init", "--quiet", "--bare"])?;
        }
        let needs_branch = branch.is_none() && rev.is_none();
        let branch = if needs_branch {
            default_branch(&repository, &url)?
        } else {
            branch.map(str::to_owned)
        };
        if needs_branch && let Some(branch) = &branch {
            locked.set("ref", branch.as_str().into());
        }
        fetch_commit(&repository, &url, branch.as_deref(), rev, is_shallow)?
    };
    if branch.is_none() && reference.text("rev").is_none() && local.is_some() {
        let head = repository.line(&["symbolic-ref", "HEAD"])?;
        locked.set("ref", head.as_str().into());
    }
    repository.write(&rev, directory)?;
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

/// The branch that a repository of another machine has checked out.
fn default_branch(repository: &Repository, url: &str) -> Result<Option<String>> {
    let head = repository.line(&["ls-remote", "--symref", "--", url, "HEAD"])?;
    let name = head.lines().find_map(|line| line.strip_prefix("ref: ")?.split('\t').next());
    Ok(name.map(str::to_owned))
}

/// Copies a commit and what it needs to `repository`, and returns its hash.
fn fetch_commit(
    repository: &Repository,
    url: &str,
    branch: Option<&str>,
    rev: Option<&str>,
    is_shallow: bool,
) -> Result<String> {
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
        arguments.extend(["--", url, name]);
        repository.run(arguments)
    };
    if let Some(rev) = rev {
        // Some servers give only the ends of branches and tags.
        if fetch(rev).is_err() {
            fetch(branch.unwrap_or("refs/*:refs/*"))?;
        }
        if !repository.has_commit(rev) {
            return Err(Error::Git(format!("'{url}' has no commit {rev}")));
        }
        return Ok(rev.to_ascii_lowercase());
    }
    fetch(branch.unwrap_or("HEAD"))?;
    repository.line(&["rev-parse", "FETCH_HEAD^{commit}"])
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
    Ok((locked, Files::WorkingTree(repository.0.clone(), repository.tracked()?)))
}
