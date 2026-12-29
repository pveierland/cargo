//! Observe what a child process asks the operating system for.
//!
//! This is evidence about cooperative programs and not a security boundary.
//! The kernel reports a request before it runs, so a program could change the
//! arguments in between. Reads that need no system call, such as environment
//! variables, never appear.

use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "linux.rs"]
mod imp;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) use imp::disable_io_uring;

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
#[path = "unsupported.rs"]
mod imp;

/// How long descendants may outlive the command before its observation is
/// considered incomplete.
const GRACE: Duration = Duration::from_secs(1);

/// A request made by an observed process. Paths are absolute, but can still
/// contain `..` and symbolic links.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Access {
    /// Open a file or a directory for reading.
    Open(PathBuf),
    /// Read the names in a directory.
    List(PathBuf),
    /// Open a file for writing. With [`Scope::Changes`], this also covers
    /// changing its attributes.
    Modify(PathBuf),
    /// Create, rename or remove a path or change the attributes of a symbolic
    /// link, without following it. Requires [`Scope::Changes`].
    Replace(PathBuf),
    /// Attempt to create a directory. Tracked drivers need the distinction
    /// between directory creation and other writes in [`Scope::Inputs`].
    /// A request alone does not prove that the directory was created.
    CreateDirectory(PathBuf),
    /// Query the existence, attributes or link target of a path.
    Inspect(PathBuf),
    /// Try to start a program. A search through `PATH` makes several attempts.
    Execute(PathBuf),
    /// A socket whose communication cannot be accounted for.
    Socket,
    /// A local stream tried to connect at an absent absolute path. The
    /// caller must check the absence again before using the observation.
    MissingSocket(PathBuf),
    /// A search by a delegate, or a request made by a tracked program
    /// and its descendants (including the initial exec).
    Delegated(Box<Access>),
}

impl Access {
    /// An absolute path can still be process relative through /proc/self
    /// or a magic link. Require ordinary directories up to the missing
    /// name. The common /var/run -> /run alias is also safe when /run
    /// itself is an ordinary directory.
    pub fn missing_socket(path: &Path) -> bool {
        if !path.is_absolute() || path.starts_with("/proc") || path.starts_with("/dev") {
            return false;
        }
        let mut current = PathBuf::new();
        for component in path.components() {
            if !matches!(component, Component::RootDir | Component::Normal(_)) {
                return false;
            }
            current.push(component);
            match current.symlink_metadata() {
                Ok(meta) if meta.is_dir() => {}
                Ok(meta) if meta.is_symlink() && current == Path::new("/var/run") => {
                    if !current
                        .read_link()
                        .is_ok_and(|p| p == Path::new("/run") || p == Path::new("../run"))
                        || !Path::new("/run")
                            .symlink_metadata()
                            .is_ok_and(|m| m.is_dir())
                    {
                        return false;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return path.components().all(|c| c != Component::ParentDir);
                }
                _ => return false,
            }
        }
        false
    }
}

/// The kinds of requests to record.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Scope {
    /// Everything that can reveal the contents or existence of a file.
    #[default]
    Inputs,
    /// Also requests that change the file system without opening a file.
    /// Distinguish failed Unix stream probes from other sockets.
    /// Moving to another root or mount ends the observation.
    Changes,
    /// Only requests that can be part of a search for a program. Opening a
    /// file is not recorded.
    Searches,
}

/// Why the accesses of a command are not known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unavailable {
    /// The command did not run, or ran without the recorder.
    NotRun,
    /// The operating system cannot observe processes, or refused to. Linux
    /// permits one observer for each process tree.
    Unsupported,
    /// A request could not be decoded.
    Undecodable,
    /// A ring can open files without making observable system calls.
    IoUring,
    /// A descendant was still running after the command exited.
    Outlived,
}

/// The requests of a command and its descendants, in the order received.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Observation {
    Complete(Vec<Access>),
    Unavailable(Unavailable),
}

/// Evidence about the origin of an observed read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReadOrigin {
    /// No origin was established for this access.
    #[default]
    Unknown,
    /// An open or inspection relative to the command's initial working
    /// directory without `..` components or a directory descriptor, or
    /// a listing that can only have come from such an open.
    InitialDirectory,
    /// An inspection of a link target. Unlike stat, this
    /// cannot read the permissions or timestamps of a directory.
    LinkTarget,
    /// A lookup made as part of a library search.
    LibrarySearch,
}

type Recording = (Observation, Vec<ReadOrigin>);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum OriginTracking {
    #[default]
    Full,
    LinkTargets,
}

/// Records the accesses of a command run by
/// [`ProcessBuilder::exec_with_streaming`].
///
/// An observation covers a single run. Attach a new recorder to each command.
///
/// [`ProcessBuilder::exec_with_streaming`]: crate::ProcessBuilder::exec_with_streaming
#[derive(Clone, Debug, Default)]
pub struct AccessRecorder {
    scope: Scope,
    delegates: Delegates,
    read_origins: Option<OriginTracking>,
    compact_links: bool,
    observation: Arc<Mutex<Option<Receiver<Recording>>>>,
}

/// Programs whose requests are recorded separately or omitted.
#[derive(Clone, Debug, Default)]
struct Delegates {
    programs: Vec<PathBuf>,
    /// Searches in these directories are recorded regardless.
    search: Vec<PathBuf>,
    /// Preserve every access and identify it as coming from the delegate.
    track: bool,
    /// A trusted launcher may set the cwd before starting the observed tool.
    setup: Option<PathBuf>,
}

impl AccessRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the given kinds of requests instead of [`Scope::Inputs`].
    pub fn scope(mut self, scope: Scope) -> Self {
        self.scope = scope;
        self
    }

    /// Collect additional evidence about the origin of reads.
    /// Only available for [`Scope::Changes`] without delegates.
    pub fn track_read_origins(mut self) -> Self {
        self.read_origins = Some(OriginTracking::Full);
        self
    }

    /// Identify only link-target inspections, including relative ones.
    /// Only available for [`Scope::Changes`] without delegates.
    pub fn track_link_targets(mut self) -> Self {
        self.read_origins = Some(OriginTracking::LinkTargets);
        self
    }

    /// Allow omission of repeated [`ReadOrigin::LinkTarget`] inspections
    /// with the exact same path bytes. The first one is always retained.
    /// Only applies when tracking origins in [`Scope::Changes`] without
    /// delegates. Leave disabled if the number of requests or the order
    /// of a repeated inspection relative to other events matters.
    pub fn compact_link_targets(mut self) -> Self {
        self.compact_links = true;
        self
    }

    /// Omit `program` and everything it does or starts. Use this for a tool
    /// whose inputs the caller accounts for in another way.
    pub fn delegate(mut self, program: PathBuf) -> Self {
        self.delegates.programs.push(program);
        self
    }

    /// Record the accesses of this program and its descendants separately
    /// from those of the main process. This applies to all delegates.
    pub fn track(mut self, program: PathBuf) -> Self {
        self.delegates.track = true;
        self.delegate(program)
    }

    /// Allow a trusted launcher to change directory during setup, until
    /// it tries to execute the next program. Only applies to tracked inputs.
    pub fn setup_wrapper(mut self, program: PathBuf) -> Self {
        self.delegates.setup = Some(program);
        self
    }

    /// Record how delegates search the given directories.
    pub fn search(mut self, directories: impl IntoIterator<Item = PathBuf>) -> Self {
        self.delegates.search.extend(directories);
        self
    }

    /// Prepare to observe the next process that `command` spawns.
    pub(crate) fn attach(&self, command: &mut Command) {
        let track = self
            .read_origins
            .filter(|_| self.scope == Scope::Changes && self.delegates.programs.is_empty());
        *self.observation.lock().unwrap() = imp::attach(
            command,
            self.scope,
            &self.delegates,
            track,
            self.compact_links,
        );
    }

    /// Return the observation once the command has exited.
    pub fn finish(&self) -> Observation {
        self.finish_with_read_origins().0
    }

    /// Return the observation and evidence requested by [`Self::track_read_origins`]
    /// or [`Self::track_link_targets`].
    /// Origins use the same indices as accesses. Missing entries mean
    /// [`ReadOrigin::Unknown`]. At the first attempt to change directory in
    /// the process tree, only reads known to have completed before the attempt
    /// can retain [`ReadOrigin::InitialDirectory`]. Later reads cannot acquire it.
    pub fn finish_with_read_origins(&self) -> (Observation, Vec<ReadOrigin>) {
        let Some(observation) = self.observation.lock().unwrap().take() else {
            return (Observation::Unavailable(Unavailable::NotRun), Vec::new());
        };
        observation.recv_timeout(GRACE).unwrap_or_else(|error| {
            let reason = match error {
                RecvTimeoutError::Timeout => Unavailable::Outlived,
                RecvTimeoutError::Disconnected => Unavailable::Unsupported,
            };
            (Observation::Unavailable(reason), Vec::new())
        })
    }
}
