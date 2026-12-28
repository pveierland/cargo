//! Observe system calls through a seccomp user notification listener.
//!
//! The child installs a filter between fork and exec, and sends the listener
//! to a thread of this process. The kernel then suspends each selected call
//! until that thread has recorded it and let it continue. A tracer could do
//! the same, but would stop the child at every call and signal.

use std::collections::BTreeSet;
use std::ffi::{OsString, c_int, c_long, c_uint, c_ulong};
use std::fs;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{Receiver, channel};
use std::thread;

use super::{Access, Delegates, Observation, Scope, Unavailable};

/// `AUDIT_ARCH_X86_64` from `linux/audit.h`.
const NATIVE_ARCH: u32 = 0xc000_003e;

/// `SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV` from `linux/seccomp.h`. A kernel
/// that accepts it can also continue a suspended call and reports when no
/// process uses the filter anymore.
const WAIT_KILLABLE: c_ulong = 1 << 5;

/// `SECCOMP_IOCTL_NOTIF_RECV` and `SECCOMP_IOCTL_NOTIF_SEND` from
/// `linux/seccomp.h`.
const RECEIVE: libc::Ioctl = exchange::<libc::seccomp_notif>(0);
const SEND: libc::Ioctl = exchange::<libc::seccomp_notif_resp>(1);

/// Encode an operation that passes a `T` in both directions, like `_IOWR`.
const fn exchange<T>(number: libc::Ioctl) -> libc::Ioctl {
    const READ_WRITE: libc::Ioctl = 3 << 30;
    const SECCOMP: libc::Ioctl = b'!' as libc::Ioctl;
    READ_WRITE | (size_of::<T>() as libc::Ioctl) << 16 | SECCOMP << 8 | number
}

/// Calls with this bit use the x32 ABI, which has its own call numbers.
const X32_BIT: u32 = 0x4000_0000;

/// Room for one file descriptor in a control message.
type Control = [u64; 4];

/// Calls that can reveal the contents or existence of a file.
const INPUTS: [c_long; 20] = [
    libc::SYS_access,
    libc::SYS_creat,
    libc::SYS_execve,
    libc::SYS_execveat,
    libc::SYS_faccessat,
    libc::SYS_faccessat2,
    libc::SYS_getdents,
    libc::SYS_getdents64,
    libc::SYS_io_uring_setup,
    libc::SYS_lstat,
    libc::SYS_newfstatat,
    libc::SYS_open,
    libc::SYS_openat,
    libc::SYS_openat2,
    libc::SYS_readlink,
    libc::SYS_readlinkat,
    libc::SYS_socket,
    libc::SYS_stat,
    libc::SYS_statx,
    libc::SYS_uselib,
];

/// The part of [`INPUTS`] that can reveal whether a directory has a program. A
/// ring can make the same requests without another call.
const SEARCHES: [c_long; 12] = [
    libc::SYS_access,
    libc::SYS_execve,
    libc::SYS_execveat,
    libc::SYS_faccessat,
    libc::SYS_faccessat2,
    libc::SYS_getdents,
    libc::SYS_getdents64,
    libc::SYS_io_uring_setup,
    libc::SYS_lstat,
    libc::SYS_newfstatat,
    libc::SYS_stat,
    libc::SYS_statx,
];

/// `SYS_fchmodat2` from `asm/unistd_64.h`, which `libc` does not define.
const SYS_FCHMODAT2: c_long = 452;

/// Calls that change the file system or the meaning of later paths.
const CHANGES: [c_long; 41] = [
    libc::SYS_chmod,
    libc::SYS_chown,
    libc::SYS_chroot,
    libc::SYS_fchmod,
    libc::SYS_fchmodat,
    SYS_FCHMODAT2,
    libc::SYS_fchown,
    libc::SYS_fchownat,
    libc::SYS_fremovexattr,
    libc::SYS_fsetxattr,
    libc::SYS_futimesat,
    libc::SYS_lchown,
    libc::SYS_link,
    libc::SYS_linkat,
    libc::SYS_lremovexattr,
    libc::SYS_lsetxattr,
    libc::SYS_mkdir,
    libc::SYS_mkdirat,
    libc::SYS_mknod,
    libc::SYS_mknodat,
    libc::SYS_mount,
    libc::SYS_move_mount,
    libc::SYS_open_by_handle_at,
    libc::SYS_open_tree,
    libc::SYS_pivot_root,
    libc::SYS_removexattr,
    libc::SYS_rename,
    libc::SYS_renameat,
    libc::SYS_renameat2,
    libc::SYS_rmdir,
    libc::SYS_setns,
    libc::SYS_setxattr,
    libc::SYS_symlink,
    libc::SYS_symlinkat,
    libc::SYS_truncate,
    libc::SYS_umount2,
    libc::SYS_unlink,
    libc::SYS_unlinkat,
    libc::SYS_utime,
    libc::SYS_utimensat,
    libc::SYS_utimes,
];

pub(super) fn attach(
    command: &mut Command,
    scope: Scope,
    delegates: &Delegates,
) -> Option<Receiver<Observation>> {
    let (sender, observation) = channel();
    let delegates = delegates.clone();
    let Ok((ours, theirs)) = UnixStream::pair() else {
        return Some(observation);
    };
    let supervisor = thread::Builder::new()
        .name("cargo-observe".into())
        .spawn(move || {
            let observation = match receive_listener(&ours) {
                Some(listener) => Supervisor::new(listener, delegates).run(),
                None => Observation::Unavailable(Unavailable::Unsupported),
            };
            let _ = sender.send(observation);
        });
    if supervisor.is_err() {
        return Some(observation);
    }
    let filter = filter(scope);
    // SAFETY: the closure runs between fork and exec, where another thread may
    // have held any lock. It only makes system calls and does not allocate.
    unsafe {
        command.pre_exec(move || {
            // The command must also run where observation is not possible. The
            // supervisor reports that when the socket closes without a message.
            let flags = libc::SECCOMP_FILTER_FLAG_NEW_LISTENER | WAIT_KILLABLE;
            if let Ok(listener) = install(&filter, flags) {
                send_listener(&theirs, listener);
                libc::close(listener);
            }
            Ok(())
        });
    }
    Some(observation)
}

/// Make tools with a synchronous fallback use observable system calls. This
/// separate, opt-in filter must also apply when recording is unavailable.
pub(crate) fn disable_io_uring(command: &mut Command) {
    let load = |offset| statement(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, offset);
    let filter = [
        load(std::mem::offset_of!(libc::seccomp_data, arch) as u32),
        jump(libc::BPF_JEQ, NATIVE_ARCH, 0, 3),
        load(std::mem::offset_of!(libc::seccomp_data, nr) as u32),
        jump(libc::BPF_JEQ, libc::SYS_io_uring_setup as u32, 0, 1),
        statement(
            libc::BPF_RET | libc::BPF_K,
            libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32,
        ),
        statement(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_ALLOW),
    ];
    // SAFETY: install uses only system calls and stack storage after fork.
    unsafe {
        command.pre_exec(move || install(&filter, 0).map(|_| ()));
    }
}

/// Suspend the observed calls and allow every other call of the native ABI.
/// Suspend all calls of another ABI, since their numbers mean something else.
fn filter(scope: Scope) -> Vec<libc::sock_filter> {
    const ARCH: u32 = std::mem::offset_of!(libc::seccomp_data, arch) as u32;
    const NUMBER: u32 = std::mem::offset_of!(libc::seccomp_data, nr) as u32;
    let load = |offset| statement(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, offset);
    let suspend = statement(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_USER_NOTIF);
    let mut filter = vec![
        load(ARCH),
        jump(libc::BPF_JEQ, NATIVE_ARCH, 1, 0),
        suspend,
        load(NUMBER),
        jump(libc::BPF_JGE, X32_BIT, 0, 1),
        suspend,
    ];
    let (reads, changes): (&[c_long], &[c_long]) = match scope {
        Scope::Inputs => (&INPUTS, &[]),
        Scope::Changes => (&INPUTS, &CHANGES),
        Scope::Searches => (&SEARCHES, &[]),
    };
    for number in reads.iter().chain(changes) {
        filter.extend([jump(libc::BPF_JEQ, *number as u32, 0, 1), suspend]);
    }
    filter.push(statement(
        libc::BPF_RET | libc::BPF_K,
        libc::SECCOMP_RET_ALLOW,
    ));
    filter
}

fn statement(code: c_uint, operand: u32) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k: operand,
    }
}

fn jump(test: c_uint, operand: u32, matched: u8, otherwise: u8) -> libc::sock_filter {
    libc::sock_filter {
        code: (libc::BPF_JMP | test | libc::BPF_K) as u16,
        jt: matched,
        jf: otherwise,
        k: operand,
    }
}

/// Runs in the child after fork.
fn install(filter: &[libc::sock_filter], flags: c_ulong) -> io::Result<RawFd> {
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_ptr().cast_mut(),
    };
    // SAFETY: the program outlives both calls, which copy it.
    let listener = unsafe {
        // Without privileges, a filter requires that no later exec gains any.
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(io::Error::last_os_error());
        }
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            flags,
            &raw const program,
        )
    };
    if listener < 0 {
        return Err(io::Error::last_os_error());
    }
    // A listener descriptor, or zero if NEW_LISTENER was not requested.
    Ok(listener as RawFd)
}

/// Runs in the child after fork.
fn send_listener(socket: &UnixStream, listener: RawFd) {
    let mut byte = 0_u8;
    let mut control: Control = [0; 4];
    // SAFETY: all buffers outlive the call, and `control` is aligned and large
    // enough for one descriptor.
    unsafe {
        let mut data = one_byte(&mut byte);
        let message = message(&mut data, &mut control);
        let header = libc::CMSG_FIRSTHDR(&message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as c_uint) as _;
        libc::CMSG_DATA(header)
            .cast::<RawFd>()
            .write_unaligned(listener);
        libc::sendmsg(socket.as_raw_fd(), &message, libc::MSG_NOSIGNAL);
    }
}

/// Return `None` if the child could not install its filter.
fn receive_listener(socket: &UnixStream) -> Option<OwnedFd> {
    let mut byte = 0_u8;
    let mut control: Control = [0; 4];
    // SAFETY: as for `send_listener`. A descriptor in the control message is
    // new and has no other owner.
    unsafe {
        let mut data = one_byte(&mut byte);
        let mut message = message(&mut data, &mut control);
        retry(|| libc::recvmsg(socket.as_raw_fd(), &mut message, libc::MSG_CMSG_CLOEXEC) as c_int)
            .ok()
            .filter(|received| *received > 0)?;
        let header = libc::CMSG_FIRSTHDR(&message);
        if header.is_null() || (*header).cmsg_type != libc::SCM_RIGHTS {
            return None;
        }
        let listener = libc::CMSG_DATA(header).cast::<RawFd>().read_unaligned();
        Some(OwnedFd::from_raw_fd(listener))
    }
}

/// A stream socket needs at least one byte to carry a control message.
fn one_byte(byte: &mut u8) -> libc::iovec {
    libc::iovec {
        iov_base: (&raw mut *byte).cast(),
        iov_len: 1,
    }
}

fn message(data: &mut libc::iovec, control: &mut Control) -> libc::msghdr {
    // SAFETY: all fields are integers or pointers that may be null.
    let mut message: libc::msghdr = unsafe { zeroed() };
    message.msg_iov = data;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    // SAFETY: this only computes a length.
    message.msg_controllen = unsafe { libc::CMSG_SPACE(size_of::<RawFd>() as c_uint) } as _;
    message
}

fn retry(mut call: impl FnMut() -> c_int) -> io::Result<c_int> {
    loop {
        let result = call();
        if result >= 0 {
            return Ok(result);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// How the path of a system call is passed.
enum PathArgument {
    /// Relative to the working directory.
    Direct(u64),
    /// Relative to a directory descriptor, which may also be the file itself.
    At { directory: c_int, path: u64 },
}

struct Supervisor {
    listener: OwnedFd,
    delegates: Delegates,
    /// Processes that run a delegate.
    delegated: BTreeSet<libc::pid_t>,
    /// The first undecodable request ends recording. The supervisor still
    /// has to let every later call continue.
    accesses: Result<Vec<Access>, Unavailable>,
}

impl Supervisor {
    fn new(listener: OwnedFd, delegates: Delegates) -> Self {
        Self {
            listener,
            delegates,
            delegated: BTreeSet::new(),
            accesses: Ok(Vec::new()),
        }
    }

    /// Serve requests until no process uses the filter.
    fn run(mut self) -> Observation {
        let listener = self.listener.as_raw_fd();
        loop {
            let mut poll = libc::pollfd {
                fd: listener,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `poll` is a valid array of one entry.
            if retry(|| unsafe { libc::poll(&mut poll, 1, -1) }).is_err() {
                self.accesses = Err(Unavailable::Undecodable);
                break;
            }
            if poll.revents & libc::POLLIN == 0 {
                break;
            }
            // SAFETY: the kernel requires a zeroed buffer of this type.
            let mut request: libc::seccomp_notif = unsafe { zeroed() };
            // SAFETY: `request` matches the type encoded in the operation.
            if unsafe { libc::ioctl(listener, RECEIVE, &mut request) } != 0 {
                // The caller was killed before the request could be received.
                continue;
            }
            self.record(&request);
            let mut response = libc::seccomp_notif_resp {
                id: request.id,
                val: 0,
                error: 0,
                flags: libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32,
            };
            // SAFETY: `response` matches the type encoded in the operation. A
            // failure means that the caller no longer waits for an answer.
            unsafe { libc::ioctl(listener, SEND, &mut response) };
        }
        match self.accesses {
            Ok(accesses) => Observation::Complete(accesses),
            Err(reason) => Observation::Unavailable(reason),
        }
    }

    fn record(&mut self, request: &libc::seccomp_notif) {
        if self.accesses.is_err() {
            return;
        }
        let task = request.pid as libc::pid_t;
        let decoded = if self.is_delegated(task) {
            self.decode_search(task, &request.data)
        } else {
            self.decode(task, &request.data)
        };
        match (decoded, &mut self.accesses) {
            (Some(decoded), Ok(accesses)) => accesses.extend(decoded),
            (_, Err(_)) => {}
            (None, accesses) => {
                let call = &request.data;
                *accesses = Err(
                    if call.arch == NATIVE_ARCH && c_long::from(call.nr) == libc::SYS_io_uring_setup
                    {
                        Unavailable::IoUring
                    } else {
                        Unavailable::Undecodable
                    },
                );
            }
        }
    }

    /// Return the part of a delegate's request that searches a directory.
    fn decode_search(
        &mut self,
        task: libc::pid_t,
        call: &libc::seccomp_data,
    ) -> Option<Vec<Access>> {
        if self.delegates.search.is_empty() || !SEARCHES.contains(&c_long::from(call.nr)) {
            return Some(Vec::new());
        }
        let mut accesses = self.decode(task, call)?;
        let is_searched = |path: &Path| self.delegates.search.iter().any(|dir| dir == path);
        accesses.retain(|access| match access {
            Access::Execute(path) | Access::Inspect(path) => path.parent().is_some_and(is_searched),
            Access::List(path) => is_searched(path),
            _ => false,
        });
        let delegated = |access| Access::Delegated(Box::new(access));
        Some(accesses.into_iter().map(delegated).collect())
    }

    /// Return `None` for a request that cannot be decoded.
    fn decode(&mut self, task: libc::pid_t, call: &libc::seccomp_data) -> Option<Vec<Access>> {
        if call.arch != NATIVE_ARCH {
            return None;
        }
        let direct = |path: usize| Some(resolve(task, PathArgument::Direct(call.args[path]))?.path);
        let at = |directory: usize| {
            let argument = PathArgument::At {
                directory: call.args[directory] as c_int,
                path: call.args[directory + 1],
            };
            resolve(task, argument)
        };
        let descriptor = || {
            let argument = PathArgument::At {
                directory: call.args[0] as c_int,
                path: 0,
            };
            Some(resolve(task, argument)?.path)
        };
        let access = match c_long::from(call.nr) {
            libc::SYS_open => open(direct(0)?, call.args[1]),
            libc::SYS_uselib => Access::Open(direct(0)?),
            libc::SYS_openat => open(at(0)?.path, call.args[2]),
            libc::SYS_openat2 => {
                // The flags are the first member of `struct open_how`.
                let mut flags = [0; size_of::<u64>()];
                read_memory(task, call.args[2], &mut flags).filter(|read| *read == flags.len())?;
                open(at(0)?.path, u64::from_ne_bytes(flags))
            }
            libc::SYS_access | libc::SYS_lstat | libc::SYS_readlink | libc::SYS_stat => {
                Access::Inspect(direct(0)?)
            }
            libc::SYS_faccessat
            | libc::SYS_faccessat2
            | libc::SYS_newfstatat
            | libc::SYS_readlinkat
            | libc::SYS_statx => match at(0)? {
                // The process already holds this file.
                Resolved {
                    target: Target::Descriptor,
                    ..
                } => return Some(Vec::new()),
                resolved => Access::Inspect(resolved.path),
            },
            libc::SYS_execve => return self.execute(task, direct(0)?),
            libc::SYS_execveat => return self.execute(task, at(0)?.path),
            libc::SYS_getdents | libc::SYS_getdents64 => Access::List(descriptor()?),
            libc::SYS_socket => Access::Socket,

            libc::SYS_chmod
            | libc::SYS_chown
            | libc::SYS_creat
            | libc::SYS_removexattr
            | libc::SYS_setxattr
            | libc::SYS_truncate
            | libc::SYS_utime
            | libc::SYS_utimes => Access::Modify(direct(0)?),
            libc::SYS_fchmodat | libc::SYS_futimesat => Access::Modify(at(0)?.path),
            SYS_FCHMODAT2 | libc::SYS_utimensat => attributes(at(0)?.path, call.args[3]),
            libc::SYS_fchownat => attributes(at(0)?.path, call.args[4]),
            libc::SYS_fchmod | libc::SYS_fchown | libc::SYS_fremovexattr | libc::SYS_fsetxattr => {
                Access::Modify(descriptor()?)
            }
            libc::SYS_lchown
            | libc::SYS_lremovexattr
            | libc::SYS_lsetxattr
            | libc::SYS_mkdir
            | libc::SYS_mknod
            | libc::SYS_rmdir
            | libc::SYS_unlink => Access::Replace(direct(0)?),
            libc::SYS_mkdirat | libc::SYS_mknodat | libc::SYS_unlinkat => {
                Access::Replace(at(0)?.path)
            }
            // The target is only text.
            libc::SYS_symlink => Access::Replace(direct(1)?),
            libc::SYS_symlinkat => Access::Replace(at(1)?.path),
            // Another name also changes the attributes of the original.
            libc::SYS_link | libc::SYS_rename => {
                return Some(vec![
                    Access::Replace(direct(0)?),
                    Access::Replace(direct(1)?),
                ]);
            }
            libc::SYS_linkat | libc::SYS_renameat | libc::SYS_renameat2 => {
                return Some(vec![
                    Access::Replace(at(0)?.path),
                    Access::Replace(at(2)?.path),
                ]);
            }
            // A ring can open files without another system call. The other
            // calls change what a path means.
            _ => return None,
        };
        Some(vec![access])
    }

    fn execute(&mut self, task: libc::pid_t, program: PathBuf) -> Option<Vec<Access>> {
        if self.delegates.programs.contains(&program) {
            self.delegated.insert(Status::read(task)?.process);
            return Some(Vec::new());
        }
        // A search for the delegate can fail in other directories first.
        let searching = !program.exists()
            && (self.delegates.programs.iter())
                .any(|delegate| delegate.file_name() == program.file_name());
        Some(if searching {
            Vec::new()
        } else {
            vec![Access::Execute(program)]
        })
    }

    fn is_delegated(&self, task: libc::pid_t) -> bool {
        if self.delegated.is_empty() {
            return false;
        }
        let supervisor = std::process::id() as libc::pid_t;
        let mut current = Status::read(task);
        while let Some(status) = current {
            if self.delegated.contains(&status.process) {
                return true;
            }
            if status.parent == supervisor || status.parent <= 1 {
                break;
            }
            current = Status::read(status.parent);
        }
        false
    }
}

/// The identity of a task according to `/proc/<task>/status`.
struct Status {
    process: libc::pid_t,
    parent: libc::pid_t,
}

impl Status {
    fn read(task: libc::pid_t) -> Option<Self> {
        let status = fs::read_to_string(format!("/proc/{task}/status")).ok()?;
        let field = |name| {
            status
                .lines()
                .find_map(|line| line.strip_prefix(name)?.trim().parse().ok())
        };
        Some(Self {
            process: field("Tgid:")?,
            parent: field("PPid:")?,
        })
    }
}

/// Classify a call that opens `path`.
fn open(path: PathBuf, flags: u64) -> Access {
    let flags = flags as c_int;
    let creates = flags & (libc::O_CREAT | libc::O_TRUNC) != 0;
    if creates || flags & libc::O_ACCMODE != libc::O_RDONLY {
        Access::Modify(path)
    } else {
        Access::Open(path)
    }
}

/// Classify a call that changes the attributes of `path`.
fn attributes(path: PathBuf, flags: u64) -> Access {
    if flags as c_int & libc::AT_SYMLINK_NOFOLLOW != 0 {
        Access::Replace(path)
    } else {
        Access::Modify(path)
    }
}

enum Target {
    Path,
    /// The descriptor itself, selected by an empty path.
    Descriptor,
}

struct Resolved {
    path: PathBuf,
    target: Target,
}

/// Make a path absolute without following symbolic links.
fn resolve(task: libc::pid_t, argument: PathArgument) -> Option<Resolved> {
    let (directory, address) = match argument {
        PathArgument::Direct(path) => (libc::AT_FDCWD, path),
        PathArgument::At { directory, path } => (directory, path),
    };
    let base = || {
        fs::read_link(if directory == libc::AT_FDCWD {
            format!("/proc/{task}/cwd")
        } else {
            format!("/proc/{task}/fd/{directory}")
        })
        .ok()
    };
    // A null path also selects the descriptor itself.
    let path = if address == 0 {
        PathBuf::new()
    } else {
        read_path(task, address)?
    };
    Some(if path.as_os_str().is_empty() {
        Resolved {
            path: base()?,
            target: Target::Descriptor,
        }
    } else {
        Resolved {
            path: if path.is_absolute() {
                path
            } else {
                base()?.join(path)
            },
            target: Target::Path,
        }
    })
}

/// Copy a path out of a suspended process.
fn read_path(task: libc::pid_t, address: u64) -> Option<PathBuf> {
    const PAGE: usize = 4096;
    let mut bytes = Vec::new();
    let mut address = address;
    while bytes.len() < libc::PATH_MAX as usize {
        // The next page may not be mapped. Never ask for more than this one.
        let mut page = [0_u8; PAGE];
        let length = PAGE - usize::try_from(address).ok()? % PAGE;
        let read = read_memory(task, address, &mut page[..length])?;
        if let Some(end) = page[..read].iter().position(|byte| *byte == 0) {
            bytes.extend_from_slice(&page[..end]);
            return Some(PathBuf::from(OsString::from_vec(bytes)));
        }
        bytes.extend_from_slice(&page[..read]);
        address += read as u64;
    }
    None
}

/// Copy at least one byte out of a suspended process and return the length.
fn read_memory(task: libc::pid_t, address: u64, buffer: &mut [u8]) -> Option<usize> {
    let local = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast(),
        iov_len: buffer.len(),
    };
    let remote = libc::iovec {
        iov_base: usize::try_from(address).ok()? as *mut _,
        iov_len: buffer.len(),
    };
    // SAFETY: `local` describes writable memory. The kernel validates the
    // address in the other process.
    let read = unsafe { libc::process_vm_readv(task, &local, 1, &remote, 1, 0) };
    usize::try_from(read).ok().filter(|read| *read != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accesses::AccessRecorder;
    use crate::{ProcessBuilder, paths};

    fn run(script: &str, recorder: &AccessRecorder) -> Observation {
        let mut command = ProcessBuilder::new("/bin/sh");
        command.arg("-c").arg(script).cwd("/");
        command.record_accesses(recorder);
        let (_, result) =
            command.exec_with_streaming(&mut |_| Ok(()), &mut |_| Ok(()), true, false);
        result.unwrap();
        recorder.finish()
    }

    fn accesses(script: &str, recorder: &AccessRecorder) -> Vec<Access> {
        match run(script, recorder) {
            Observation::Complete(accesses) => accesses,
            Observation::Unavailable(reason) => panic!("{reason:?}"),
        }
    }

    fn program(name: &str) -> PathBuf {
        paths::resolve_executable(Path::new(name)).unwrap()
    }

    #[test]
    fn files_and_programs() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("present");
        let missing = dir.path().join("missing");
        fs::write(&file, "").unwrap();
        let cat = program("cat");
        let script = format!(
            "test -e {}; cd {}; read x < present; {} present; echo *",
            missing.display(),
            dir.path().display(),
            cat.display()
        );
        let accesses = accesses(&script, &AccessRecorder::new());
        assert!(accesses.contains(&Access::Inspect(missing)), "{accesses:?}");
        assert!(accesses.contains(&Access::Execute(cat)), "{accesses:?}");
        let listed = Access::List(dir.path().canonicalize().unwrap());
        assert!(accesses.contains(&listed), "{accesses:?}");
        // Both the shell and its child resolve the name in the new directory.
        let opened = accesses
            .iter()
            .filter(|access| **access == Access::Open(file.clone()))
            .count();
        assert_eq!(opened, 2, "{accesses:?}");
    }

    #[test]
    fn changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        fs::write(path("input"), "").unwrap();
        let script = format!(
            "cd {}; read x < input; echo x > created; {} dir; {} created moved; {} moved; {} -s input link",
            dir.path().display(),
            program("mkdir").display(),
            program("mv").display(),
            program("rm").display(),
            program("ln").display(),
        );
        let modified = |scope| -> BTreeSet<PathBuf> {
            fs::remove_file(path("link")).ok();
            fs::remove_dir(path("dir")).ok();
            let recorder = AccessRecorder::new().scope(scope);
            accesses(&script, &recorder)
                .into_iter()
                .filter_map(|access| match access {
                    Access::Modify(path) | Access::Replace(path)
                        if path.starts_with(dir.path()) =>
                    {
                        Some(path)
                    }
                    _ => None,
                })
                .collect()
        };
        assert_eq!(modified(Scope::Inputs), BTreeSet::from([path("created")]));
        assert_eq!(
            modified(Scope::Changes),
            BTreeSet::from(["created", "dir", "link", "moved"].map(path))
        );
    }

    #[test]
    fn delegates_hide_their_descendants() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("input");
        fs::write(&file, "").unwrap();
        let env = program("env");
        let script = format!(
            "{} {} {}",
            env.display(),
            program("cat").display(),
            file.display()
        );
        let read = Access::Open(file);
        assert!(accesses(&script, &AccessRecorder::new()).contains(&read));
        let recorder = AccessRecorder::new().delegate(env);
        // Keep the shell from replacing itself with the delegate.
        let accesses = accesses(&format!("{script}; true"), &recorder);
        assert!(!accesses.contains(&read), "{accesses:?}");
        assert!(
            accesses
                .iter()
                .all(|a| !matches!(a, Access::Execute(p) if p.ends_with("cat")))
        );
    }

    #[test]
    fn searches_of_delegates() {
        let dir = tempfile::tempdir().unwrap();
        let [first, second, other] = ["first", "second", "other"].map(|name| {
            let dir = dir.path().join(name);
            fs::create_dir(&dir).unwrap();
            dir
        });
        fs::write(other.join("input"), "").unwrap();
        // The recorder must not mistake the outer shell for the delegate.
        let shell = dir.path().join("delegate");
        std::os::unix::fs::symlink(program("sh"), &shell).unwrap();
        let script = format!(
            "{} -c 'PATH={}:{}; missing; test -e {input}; read x <{input}' 2>/dev/null; true",
            shell.display(),
            first.display(),
            second.display(),
            input = other.join("input").display(),
        );
        let recorder =
            (AccessRecorder::new().delegate(shell)).search([first.clone(), second.clone()]);
        let accesses = accesses(&script, &recorder);
        let mentions = |path: &Path| {
            accesses.iter().any(|access| match access {
                Access::Delegated(access) => match &**access {
                    Access::Execute(p) | Access::Inspect(p) => p == path,
                    _ => false,
                },
                _ => false,
            })
        };
        assert!(mentions(&first.join("missing")), "{accesses:?}");
        assert!(mentions(&second.join("missing")), "{accesses:?}");
        assert!(!format!("{accesses:?}").contains("input"), "{accesses:?}");
    }

    #[test]
    fn scope_of_searches() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("input");
        fs::write(&file, "").unwrap();
        let script = format!(
            "test -e {path}; cat <{path}; {} {}",
            program("ls").display(),
            dir.path().display(),
            path = file.display(),
        );
        let recorder = AccessRecorder::new().scope(Scope::Searches);
        let accesses = accesses(&script, &recorder);
        assert!(
            accesses.contains(&Access::Inspect(file.clone())),
            "{accesses:?}"
        );
        assert!(
            accesses.contains(&Access::List(dir.path().to_owned())),
            "{accesses:?}"
        );
        assert!(!accesses.contains(&Access::Open(file)), "{accesses:?}");
    }

    #[test]
    fn descendant_outlives_the_command() {
        let script = format!(
            "{} 3 </dev/null >/dev/null 2>&1 &",
            program("sleep").display()
        );
        assert_eq!(
            run(&script, &AccessRecorder::new()),
            Observation::Unavailable(Unavailable::Outlived)
        );
    }

    #[test]
    fn command_that_never_ran() {
        assert_eq!(
            AccessRecorder::new().finish(),
            Observation::Unavailable(Unavailable::NotRun)
        );
    }

    #[test]
    fn a_ring_ends_observation() {
        let listener = UnixStream::pair().unwrap().0.into();
        let mut supervisor = Supervisor::new(listener, Delegates::default());
        // SAFETY: all members are integers.
        let mut request: libc::seccomp_notif = unsafe { zeroed() };
        request.data.arch = NATIVE_ARCH;
        request.data.nr = libc::SYS_io_uring_setup as c_int;
        supervisor.record(&request);
        assert_eq!(supervisor.accesses, Err(Unavailable::IoUring));
    }

    #[test]
    fn synchronous_fallback_is_observed() {
        const CHILD: &str = "CARGO_UTIL_TEST_DISABLE_IO_URING";
        if std::env::var_os(CHILD).is_some() {
            // SAFETY: no ring is requested. The kernel rejects a null
            // parameter block even if the filter is missing.
            let result =
                unsafe { libc::syscall(libc::SYS_io_uring_setup, 0_u32, std::ptr::null::<u8>()) };
            assert_eq!(result, -1);
            assert_eq!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::ENOSYS)
            );
            fs::File::open("/dev/null").unwrap();
            return;
        }
        let recorder = AccessRecorder::new();
        let mut command = ProcessBuilder::new(std::env::current_exe().unwrap());
        command
            .arg("--exact")
            .arg("accesses::imp::tests::synchronous_fallback_is_observed")
            .env(CHILD, "1")
            .disable_io_uring()
            .record_accesses(&recorder);
        let output = command
            .exec_with_streaming(&mut |_| Ok(()), &mut |_| Ok(()), true, false)
            .1
            .unwrap();
        assert!(
            String::from_utf8(output.stdout)
                .unwrap()
                .contains("1 passed")
        );
        assert!(matches!(
            recorder.finish(),
            Observation::Complete(files) if files.contains(&Access::Open("/dev/null".into()))
        ));
    }

    /// Only one listener can exist in a process tree. The inner command has
    /// to run regardless.
    #[test]
    fn nested_observation() {
        const NESTED: &str = "CARGO_UTIL_NESTED_OBSERVATION";
        if std::env::var_os(NESTED).is_some() {
            assert_eq!(
                run("true", &AccessRecorder::new()),
                Observation::Unavailable(Unavailable::Unsupported)
            );
            return;
        }
        let recorder = AccessRecorder::new();
        let mut command = ProcessBuilder::new(std::env::current_exe().unwrap());
        command
            .arg("--exact")
            .arg("accesses::imp::tests::nested_observation")
            .env(NESTED, "1")
            .record_accesses(&recorder);
        let output = command
            .exec_with_streaming(&mut |_| Ok(()), &mut |_| Ok(()), true, false)
            .1
            .unwrap();
        let output = String::from_utf8(output.stdout).unwrap();
        assert!(output.contains("1 passed"), "{output}");
        assert!(matches!(recorder.finish(), Observation::Complete(_)));
    }
}
