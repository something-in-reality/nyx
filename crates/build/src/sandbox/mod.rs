//! Running a program in a sandbox.
//!
//! The process that builds has threads, so it executes the program `nyx-sandbox` to set up the
//! sandbox. That process is the supervisor. It enters the namespaces and executes itself again; this
//! second process confines itself and then executes the builder. The builder lives until its output
//! ends or the process that builds ends, whichever is first: both close the socket on which the
//! supervisor waits.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod seccomp;

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::net::Shutdown;
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::fchown;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use bstr::BString;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{Mode, OFlags};
use rustix::io::{Errno, FdFlags, fcntl_setfd, ioctl_fionbio};
use rustix::process::{Resource, Rlimit, geteuid, getrlimit, getuid, setrlimit, setsid, umask};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::stdio::{dup2_stderr, dup2_stdin, dup2_stdout};
use rustix::termios::{OptionalActions, tcgetattr, tcsetattr};
use serde::{Deserialize, Serialize};
use store::StorePath;

use crate::builtins;
use crate::error::IoContext as _;
use crate::users::Ids;
use crate::{Error, Result};

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
pub(crate) use platform::Sandbox;

/// The argument with which the supervisor executes itself in the sandbox.
const INSIDE: &str = "inside";

/// The argument with which the program ends all other processes of its user, whose number is the next one.
const END: &str = "end";

/// A program with its arguments and its environment.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Program {
    /// The path, or the name of one of the [`builtins`].
    pub(crate) path: BString,
    pub(crate) arguments: Vec<BString>,
    pub(crate) environment: Vec<(BString, BString)>,
}

/// What the builder of a derivation sees and may do.
#[derive(Debug)]
pub(crate) struct Access<'a> {
    pub(crate) inputs: &'a BTreeSet<StorePath>,
    /// Files of this machine, by their path in the sandbox.
    pub(crate) paths: &'a BTreeMap<PathBuf, PathBuf>,
    pub(crate) has_network: bool,
    /// Whether it may use `localhost`. On Linux, every builder has one of its own.
    #[cfg_attr(not(target_os = "macos"), expect(dead_code, reason = "only macOS shares it"))]
    pub(crate) has_local_network: bool,
    /// Whether its programs are for processors with 32 bits, which only Linux runs.
    #[cfg_attr(target_os = "macos", expect(dead_code, reason = "macOS has no such programs"))]
    pub(crate) is_32_bit: bool,
}

/// How long a program may run.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    pub(crate) total: Option<Duration>,
    /// The time without output.
    pub(crate) silence: Option<Duration>,
}

/// What [`wait_for`] has waited for.
enum Ready {
    Output,
    /// The supervisor has answered or ended.
    Answer,
    TimedOut,
}

/// What the supervisor receives: a line of JSON.
#[derive(Serialize, Deserialize)]
struct Request {
    program: Program,
    confinement: platform::Confinement,
}

/// What the supervisor answers once the processes in the sandbox have ended.
#[derive(Serialize, Deserialize)]
enum Answer {
    /// The status that `wait` returned for the program.
    Ended(i32),
    /// The sandbox cannot be set up, for this reason.
    Failed(String),
}

/// Ends programs that run in sandboxes, and those that start later.
#[derive(Debug, Default)]
pub(crate) struct Stop(Mutex<Stopped>);

#[derive(Debug, Default)]
struct Stopped {
    is_stopped: bool,
    /// The sockets of the supervisors that run.
    sockets: Vec<Weak<UnixStream>>,
}

impl Stop {
    fn state(&self) -> MutexGuard<'_, Stopped> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn stop(&self) {
        let mut state = self.state();
        state.is_stopped = true;
        for socket in state.sockets.drain(..).filter_map(|socket| socket.upgrade()) {
            // The supervisor may have ended.
            let _ = socket.shutdown(Shutdown::Write);
        }
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.state().is_stopped
    }

    fn add(&self, socket: &Arc<UnixStream>) {
        let mut state = self.state();
        if state.is_stopped {
            let _ = socket.shutdown(Shutdown::Write);
        }
        state.sockets.retain(|socket| socket.strong_count() > 0);
        state.sockets.push(Arc::downgrade(socket));
    }
}

impl Sandbox {
    /// Checks that all files of the output `path`, which are at `files`, belong to the user of the builder. Another one
    /// would be a hard link to a file that the builder may not be able to read.
    fn check_owner(&self, path: &StorePath, files: &Path) -> Result<()> {
        if let Some(user) = self.user()
            && let Some(file) = store::find_foreign(files, user.user)?
        {
            return Err(Error::InvalidOutput {
                output: path.clone(),
                reason: format!("{} belongs to another user", file.display()),
            });
        }
        Ok(())
    }

    /// Runs `program` until its output ends, which goes to `log`, or until `stop` or one of `limits`
    /// ends it.
    ///
    /// All processes in the sandbox have ended when this returns, also if it fails.
    pub(crate) fn run(
        &self,
        helper: &Path,
        program: Program,
        stop: &Stop,
        limits: Limits,
        mut log: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<ExitStatus> {
        let (mut output, terminal) = open_terminal(self.user())?;
        let (socket, theirs) = UnixStream::pair().at("socket")?;
        let socket = Arc::new(socket);
        stop.add(&socket);
        let mut socket = &*socket;
        let mut command = Command::new(helper);
        command
            .env_clear()
            .stdin(OwnedFd::from(theirs))
            .stdout(terminal.try_clone().at("terminal")?)
            .stderr(terminal);
        if let Some(user) = self.user() {
            user.apply(&mut command);
        }
        let mut supervisor = command.spawn().at(helper)?;
        // The process that was started has the only copies of the terminal and the socket.
        drop(command);

        let mut request = serde_json::to_vec(&Request { program, confinement: self.confinement() })
            .map_err(io::Error::from)
            .at("request")?;
        request.push(b'\n');
        let mut buffer = [0; 1 << 14];
        let mut copy = || -> Result<()> {
            socket.write_all(&request).at("socket")?;
            // There is no limit that is later than what the clock can show.
            let end = |start: Instant, limit: Option<Duration>| start.checked_add(limit?);
            let end_of_all = end(Instant::now(), limits.total);
            loop {
                let end_of_silence = end(Instant::now(), limits.silence);
                // There may always be output.
                let is_over = || end_of_all.is_some_and(|end| end <= Instant::now());
                let first = end_of_all.into_iter().chain(end_of_silence).min();
                let ready =
                    if is_over() { Ready::TimedOut } else { wait_for(&output, socket, first)? };
                match ready {
                    // It fails once nobody has the terminal open.
                    Ready::Output => match output.read(&mut buffer) {
                        Ok(length @ 1..) => log(&buffer[..length])?,
                        _ => return Ok(()),
                    },
                    // Before the output has ended, it does so only if it has failed or was killed.
                    Ready::Answer => return Ok(()),
                    Ready::TimedOut => {
                        let is_silence = !is_over();
                        let limit = if is_silence { limits.silence } else { limits.total };
                        return Err(Error::TimedOut {
                            derivation: self.derivation().clone(),
                            limit: limit.unwrap_or_default(),
                            is_silence,
                        });
                    }
                }
            }
        };
        let copied = copy();
        let mut answer = Vec::new();
        // The supervisor may have ended, which is an error on macOS. Its answer is still there.
        let _ = socket.shutdown(Shutdown::Write);
        let answered = socket.read_to_end(&mut answer);
        supervisor.wait().at(helper)?;
        if let Some(user) = self.user() {
            end_processes(helper, user)?;
        }
        // What the builder had written when it was ended.
        ioctl_fionbio(&output, true).at("terminal")?;
        while let Ok(length @ 1..) = output.read(&mut buffer) {
            log(&buffer[..length])?;
        }
        copied?;
        answered.at("socket")?;
        match serde_json::from_slice(&answer) {
            Ok(Answer::Ended(status)) => Ok(ExitStatus::from_raw(status)),
            Ok(Answer::Failed(reason)) => Err(self.error(reason)),
            Err(_) => Err(self.error("the supervisor was killed".to_owned())),
        }
    }
}

/// Waits until `output` or `socket` can be read or has ended, but not longer than until `end`.
fn wait_for(output: &File, socket: &UnixStream, end: Option<Instant>) -> Result<Ready> {
    loop {
        let mut files = [PollFd::new(output, PollFlags::IN), PollFd::new(socket, PollFlags::IN)];
        let rest = end.map(|end| end.saturating_duration_since(Instant::now()));
        // Without a limit if it is longer than the system can wait.
        let rest = rest.and_then(|rest| Timespec::try_from(rest).ok());
        match poll(&mut files, rest.as_ref()) {
            Err(Errno::INTR) => {}
            Err(error) => return Err(io::Error::from(error)).at("terminal"),
            Ok(0) => return Ok(Ready::TimedOut),
            Ok(_) if files[1].revents().is_empty() => return Ok(Ready::Output),
            Ok(_) => return Ok(Ready::Answer),
        }
    }
}

/// Ends all processes of `user`, who is one for builders. The caller has the lock of the user.
///
/// A process can end all processes of a user at once only if it is one of them, so `helper` does it.
pub(crate) fn end_processes(helper: &Path, ids: Ids) -> Result<()> {
    let mut command = Command::new(helper);
    command.arg(END).arg(ids.user.to_string());
    command.env_clear().stdin(Stdio::null()).stdout(Stdio::null());
    ids.apply(&mut command);
    let status = command.status().at(helper)?;
    if status.success() {
        Ok(())
    } else {
        Err(Error::Sandbox(format!("cannot end the processes of the user {}", ids.user)))
    }
}

/// Opens a terminal that passes on its output as it is, and returns its two sides.
fn open_terminal(user: Option<Ids>) -> Result<(File, File)> {
    let output = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).at("/dev/ptmx")?;
    fcntl_setfd(&output, FdFlags::CLOEXEC).at("/dev/ptmx")?;
    grantpt(&output).at("/dev/ptmx")?;
    unlockpt(&output).at("/dev/ptmx")?;
    let name = ptsname(&output, Vec::new()).at("/dev/ptmx")?;
    let name = Path::new(OsStr::from_bytes(name.to_bytes()));
    let terminal =
        rustix::fs::open(name, OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC, Mode::empty())
            .at(name)?;
    let mut attributes = tcgetattr(&terminal).at(name)?;
    attributes.make_raw();
    tcsetattr(&terminal, OptionalActions::Now, &attributes).at(name)?;
    fchown(&terminal, user.map(|ids| ids.user), None).at(name)?;
    Ok((output.into(), terminal.into()))
}

/// Runs the program `nyx-sandbox`, which [`Options::sandbox`](crate::Options::sandbox) names.
///
/// It is for this crate only, and reads what to do from its standard input.
pub fn sandbox_main() -> ExitCode {
    let arguments: Vec<_> = env::args_os().skip(1).collect();
    let run = || match arguments.first().map(|it| it.as_bytes()) {
        Some(it) if it == INSIDE.as_bytes() => run_inside(),
        Some(it) if it == END.as_bytes() => {
            let user = arguments.get(1).and_then(|user| user.to_str()?.parse().ok());
            end_other_processes(user.unwrap_or_default()).at("processes")
        }
        _ => supervise(),
    };
    match take_group().and_then(|()| run()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Makes the real group of this process the one with which it accesses files.
///
/// [`Command`] sets the group and then removes all others. On macOS, a process without others has the group 0 for its
/// access to files, and keeps its own only as the real one.
fn take_group() -> Result<()> {
    nix::unistd::setgid(nix::unistd::getgid()).map_err(io::Error::from).at("group")
}

/// Ends all processes of `user` apart from this one, which has to be one of them, and removes the memory that they have
/// shared.
fn end_other_processes(user: u32) -> io::Result<()> {
    if user == 0 || getuid().as_raw() != user || geteuid().as_raw() != user {
        return Err(io::Error::other("this is not a process of the user of a builder"));
    }
    platform::kill_others(user)?;
    platform::remove_shared_memory()
}

/// Starts the program in a sandbox, ends it when the socket is closed, and answers.
fn supervise() -> Result<()> {
    close_files()?;
    setsid().at("session")?;
    let mut socket = take_stdin()?;
    let mut request = Vec::new();
    BufReader::new(&socket).read_until(b'\n', &mut request).at("socket")?;
    let answer = match start(&request) {
        Ok((mut child, confinement)) => {
            socket.read_to_end(&mut Vec::new()).at("socket")?;
            Answer::Ended(platform::end(&confinement, &mut child).at("builder")?.into_raw())
        }
        Err(error) => Answer::Failed(error.to_string()),
    };
    serde_json::to_writer(&socket, &answer).map_err(io::Error::from).at("socket")
}

/// Executes this program again in new namespaces, and returns once that has executed the builder.
fn start(request: &[u8]) -> Result<(Child, platform::Confinement)> {
    let confinement = parse(request)?.confinement;
    platform::isolate(&confinement)?;
    let (mut socket, theirs) = UnixStream::pair().at("socket")?;
    let this = env::current_exe().at("nyx-sandbox")?;
    let mut command = Command::new(&this);
    command.arg(INSIDE).stdin(OwnedFd::from(theirs));
    let mut child = command.spawn().at(&this)?;
    drop(command);
    // The output ends with the last process in the sandbox.
    let null = File::create("/dev/null").at("/dev/null")?;
    dup2_stdout(&null).at("/dev/null")?;
    dup2_stderr(&null).at("/dev/null")?;

    socket.write_all(request).at("socket")?;
    // The other side is closed when the builder is executed.
    let mut failure = String::new();
    socket.read_to_string(&mut failure).at("socket")?;
    if failure.is_empty() {
        return Ok((child, confinement));
    }
    child.wait().at(&this)?;
    Err(Error::Sandbox(failure))
}

/// Confines this process and executes the builder. If there is no such program, this process is a builder that fails.
fn run_inside() -> Result<()> {
    let mut supervisor = take_stdin()?;
    let program = confine(&supervisor).inspect_err(|error| {
        let _ = write!(supervisor, "{error}");
    })?;
    if let Some(name) = program.path.strip_prefix(b"builtin:") {
        drop(supervisor);
        return builtins::run(name, &program.environment.into_iter().collect());
    }
    // A path without a slash is a file in the current directory, and not one in `PATH`.
    let path = Path::new(".").join(OsStr::from_bytes(&program.path));
    let to_os = |text: &BString| OsStr::from_bytes(text).to_owned();
    let error = Command::new(&path)
        .arg0(path.file_name().unwrap_or_default())
        .args(program.arguments.iter().map(to_os))
        .env_clear()
        .envs(program.environment.iter().map(|(name, value)| (to_os(name), to_os(value))))
        .exec();
    Err(error).at(OsStr::from_bytes(&program.path))
}

/// Confines this process as the supervisor says, and returns the program to run.
fn confine(supervisor: &UnixStream) -> Result<Program> {
    let mut request = Vec::new();
    BufReader::new(supervisor).read_until(b'\n', &mut request).at("socket")?;
    let request = parse(&request)?;
    setsid().at("session")?;
    umask(Mode::from_raw_mode(0o022));
    setrlimit(Resource::Core, Rlimit { current: Some(0), ..getrlimit(Resource::Core) })
        .at("limit of core dumps")?;
    let files = getrlimit(Resource::Nofile).maximum;
    setrlimit(Resource::Nofile, Rlimit { current: files, maximum: files })
        .at("limit of open files")?;
    platform::confine(&request.confinement)?;
    // Here, this is a file of the sandbox.
    dup2_stdin(File::open("/dev/null").at("/dev/null")?).at("/dev/null")?;
    Ok(request.program)
}

fn parse(request: &[u8]) -> Result<Request> {
    serde_json::from_slice(request).map_err(io::Error::from).at("request")
}

/// Takes the socket that is the standard input, and replaces it with an empty file.
fn take_stdin() -> Result<UnixStream> {
    let socket = io::stdin().as_fd().try_clone_to_owned().at("standard input")?;
    dup2_stdin(File::open("/dev/null").at("/dev/null")?).at("/dev/null")?;
    Ok(socket.into())
}

/// Closes all files but the standard streams, which the process that builds may have inherited.
fn close_files() -> Result<()> {
    let directory = "/dev/fd";
    let files: Vec<_> = fs::read_dir(directory)
        .at(directory)?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .filter(|file| *file > 2)
        .collect();
    for file in files {
        // The one through which the directory was read is closed already.
        let _ = nix::unistd::close(file);
    }
    Ok(())
}
