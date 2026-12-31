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
use std::path::Path;
use std::process::{Child, Command, ExitCode, ExitStatus};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use bstr::BString;
use rustix::fs::{Mode, OFlags};
use rustix::io::{FdFlags, fcntl_setfd};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit, setsid, umask};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::stdio::{dup2_stderr, dup2_stdin, dup2_stdout};
use rustix::termios::{OptionalActions, tcgetattr, tcsetattr};
use serde::{Deserialize, Serialize};

use crate::builtins;
use crate::error::IoContext as _;
use crate::{Error, Result};

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
pub(crate) use platform::Sandbox;

/// The argument with which the supervisor executes itself in the sandbox.
const INSIDE: &str = "inside";

/// A program with its arguments and its environment.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Program {
    /// The path, or the name of one of the [`builtins`].
    pub(crate) path: BString,
    pub(crate) arguments: Vec<BString>,
    pub(crate) environment: Vec<(BString, BString)>,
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
    /// The program did not start, for this reason.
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
    /// Runs `program` until its output ends, which goes to `log`, or until `stop` ends it.
    ///
    /// All processes in the sandbox have ended when this returns, also if it fails.
    pub(crate) fn run(
        &self,
        helper: &Path,
        program: Program,
        stop: &Stop,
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
            command.uid(user).gid(user);
        }
        let mut supervisor = command.spawn().at(helper)?;
        // The process that was started has the only copies of the terminal and the socket.
        drop(command);

        let mut request = serde_json::to_vec(&Request { program, confinement: self.confinement() })
            .map_err(io::Error::from)
            .at("request")?;
        request.push(b'\n');
        let mut copy = || -> Result<()> {
            socket.write_all(&request).at("socket")?;
            let mut buffer = [0; 1 << 14];
            // Reading the terminal fails once nobody has it open.
            while let Ok(length @ 1..) = output.read(&mut buffer) {
                log(&buffer[..length])?;
            }
            Ok(())
        };
        let copied = copy();
        let mut answer = Vec::new();
        let answered =
            socket.shutdown(Shutdown::Write).and_then(|()| socket.read_to_end(&mut answer));
        supervisor.wait().at(helper)?;
        copied?;
        answered.at("socket")?;
        match serde_json::from_slice(&answer) {
            Ok(Answer::Ended(status)) => Ok(ExitStatus::from_raw(status)),
            Ok(Answer::Failed(reason)) => Err(self.error(reason)),
            Err(_) => Err(self.error("the supervisor was killed".to_owned())),
        }
    }
}

/// Opens a terminal that passes on its output as it is, and returns its two sides.
fn open_terminal(user: Option<u32>) -> Result<(File, File)> {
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
    fchown(&terminal, user, None).at(name)?;
    Ok((output.into(), terminal.into()))
}

/// Runs the program `nyx-sandbox`, which [`Options::sandbox`](crate::Options::sandbox) names.
///
/// It is for this crate only, and reads what to do from its standard input.
pub fn sandbox_main() -> ExitCode {
    let result = if env::args_os().nth(1).is_some_and(|argument| argument == INSIDE) {
        run_inside()
    } else {
        supervise()
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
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
            platform::end(&confinement, &child).at("builder")?;
            Answer::Ended(child.wait().at("builder")?.into_raw())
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

/// Confines this process and executes the builder.
fn run_inside() -> Result<()> {
    let mut supervisor = take_stdin()?;
    let result = confine(&supervisor).and_then(|Request { program, confinement }| {
        if let Some(name) = program.path.strip_prefix(b"builtin:") {
            return Ok((name.to_vec(), program.environment));
        }
        // A path without a slash is a file in the current directory, and not one in `PATH`.
        let path = Path::new(".").join(OsStr::from_bytes(&program.path));
        let to_os = |text: &BString| OsStr::from_bytes(text).to_owned();
        let error = platform::command(&confinement, &path)
            .args(program.arguments.iter().map(to_os))
            .env_clear()
            .envs(program.environment.iter().map(|(name, value)| (to_os(name), to_os(value))))
            .exec();
        Err(error).at(OsStr::from_bytes(&program.path))
    });
    match result {
        Ok((builtin, environment)) => {
            drop(supervisor);
            builtins::run(&builtin, &environment.into_iter().collect())
        }
        Err(error) => {
            let _ = write!(supervisor, "{error}");
            Err(error)
        }
    }
}

/// Confines this process as the supervisor says, and returns what it has received.
fn confine(supervisor: &UnixStream) -> Result<Request> {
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
    Ok(request)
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
