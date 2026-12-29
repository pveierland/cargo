//! Observe system calls through a seccomp user notification listener.
//!
//! The child installs a filter between fork and exec, and sends the listener
//! to a thread of this process. The kernel then suspends each selected call
//! until that thread has decoded it and let it continue. A tracer could do
//! the same, but would stop the child at every call and signal.

use std::collections::{BTreeMap, VecDeque};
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

use super::{
    Access, Delegates, Observation, OriginTracking, ReadOrigin, Recording, Scope, Unavailable,
};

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
/// `SECCOMP_IOCTL_NOTIF_ID_VALID` is write-only, unlike RECEIVE and SEND.
const ID_VALID: libc::Ioctl = exchange::<u64>(2) & !(2 << 30);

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
    read_origins: Option<OriginTracking>,
    compact_links: bool,
) -> Option<Receiver<Recording>> {
    let (sender, observation) = channel();
    let filter = filter(
        scope,
        delegates.track,
        read_origins == Some(OriginTracking::Full),
    );
    let origins = read_origins.map(|mode| ReadOrigins::new(command, mode, compact_links));
    let delegates = delegates.clone();
    let Ok((ours, theirs)) = UnixStream::pair() else {
        return Some(observation);
    };
    let supervisor = thread::Builder::new()
        .name("cargo-observe".into())
        .spawn(move || {
            let observation = match receive_listener(&ours) {
                Some(listener) => Supervisor::new(listener, delegates, scope).run(origins),
                None => (
                    Observation::Unavailable(Unavailable::Unsupported),
                    Vec::new(),
                ),
            };
            let _ = sender.send(observation);
        });
    if supervisor.is_err() {
        return Some(observation);
    }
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

// A second task can share or copy the descriptor table. Other processes
// can supply descriptors via a socket, a pidfd or an inherited ring.
const AMBIGUOUS_FDS: &[c_long] = &[
    libc::SYS_clone,
    libc::SYS_clone3,
    libc::SYS_fork,
    libc::SYS_vfork,
    libc::SYS_recvmsg,
    libc::SYS_recvmmsg,
    libc::SYS_pidfd_getfd,
    // An inherited ring can be registered after exec and its numeric fd
    // closed before the first directory open. The later descriptor scan
    // cannot rule out submissions through the registered ring.
    libc::SYS_io_uring_enter,
];

/// Suspend the observed calls and allow every other call of the native ABI.
/// Suspend all calls of another ABI, since their numbers mean something else.
fn filter(scope: Scope, track: bool, read_origins: bool) -> Vec<libc::sock_filter> {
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
    // A tracked driver or a build script can probe for a local name
    // service. Decode the connection so absence can be validated.
    let network: &[c_long] = if track || scope == Scope::Changes {
        &[
            libc::SYS_connect,
            libc::SYS_bind,
            libc::SYS_accept,
            libc::SYS_accept4,
        ]
    } else {
        &[]
    };
    // A reused codegen unit can be linked from the incremental
    // directory into rustc's transient object files.
    // A later relative open only exposes the resolved cwd. A chdir can
    // lose a symlink used to reach it. The decoder rejects both forms
    // for tracked drivers and their descendants.
    let tracked: &[c_long] = if track && scope == Scope::Inputs {
        &[
            libc::SYS_link,
            libc::SYS_linkat,
            // Also record creation of private compiler scratch directories.
            libc::SYS_mkdir,
            libc::SYS_mkdirat,
            libc::SYS_chdir,
            libc::SYS_fchdir,
        ]
    } else if read_origins {
        &[libc::SYS_chdir, libc::SYS_fchdir]
    } else {
        &[]
    };
    for number in reads.iter().chain(changes).chain(network).chain(tracked) {
        filter.extend([jump(libc::BPF_JEQ, *number as u32, 0, 1), suspend]);
    }
    if read_origins {
        for number in AMBIGUOUS_FDS {
            filter.extend([jump(libc::BPF_JEQ, *number as u32, 0, 1), suspend]);
        }
    }
    if !network.is_empty() {
        // Even an unconnected stream can query network interfaces via
        // SIOC* ioctls. Filter the request group in the kernel so normal
        // terminal and file ioctls don't all become notifications.
        let request = std::mem::offset_of!(libc::seccomp_data, args) as u32 + 8;
        filter.extend([
            jump(libc::BPF_JEQ, libc::SYS_ioctl as u32, 0, 5),
            load(request),
            statement(libc::BPF_ALU | libc::BPF_AND | libc::BPF_K, 0xff00),
            jump(libc::BPF_JEQ, 0x8900, 1, 0),
            jump(libc::BPF_JEQ, 0x8b00, 0, 1),
            suspend,
        ]);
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

/// Only promote a listing when every possible O_DIRECTORY descriptor
/// comes from the same confirmed relative name. A duplicate is harmless.
#[derive(Default)]
enum Listing {
    #[default]
    Unseen,
    Relative(PathBuf),
    Ambiguous,
}

impl Listing {
    /// Only the first O_DIRECTORY open can qualify. Forget any earlier
    /// candidate even if this request is subsequently cancelled.
    fn opening(&mut self, request: &libc::seccomp_notif, relative: bool) -> bool {
        let flags = match c_long::from(request.data.nr) {
            libc::SYS_open => request.data.args[1],
            libc::SYS_openat => request.data.args[2],
            // The flags live in task memory rather than the request.
            libc::SYS_openat2 => {
                *self = Self::Ambiguous;
                return false;
            }
            _ => return false,
        };
        if flags as c_int & libc::O_DIRECTORY == 0 {
            return false;
        }
        let unseen = matches!(self, Self::Unseen);
        *self = Self::Ambiguous;
        unseen && relative && no_directory_descriptors(request.pid)
    }

    fn matches(&self, task: u32, fd: c_int, path: &Path) -> bool {
        // A different resolved name could come from a symlink. A plain
        // open without O_DIRECTORY can also supply a listing descriptor.
        // The kernel retains O_DIRECTORY in f_flags and F_SETFL cannot
        // change it. Never infer provenance from the descriptor number.
        matches!(self, Self::Relative(first) if first == path)
            && fs::read_to_string(format!("/proc/{task}/fdinfo/{fd}")).is_ok_and(|info| {
                info.lines()
                    .find_map(|line| line.strip_prefix("flags:"))
                    .and_then(|s| u32::from_str_radix(s.trim(), 8).ok())
                    .is_some_and(|flags| flags & libc::O_DIRECTORY as u32 != 0)
            })
    }
}

// Called once, while the only task is stopped before its first directory
// open. An inherited directory, or any uncertainty, rules out promotion.
fn no_directory_descriptors(task: u32) -> bool {
    use std::os::unix::fs::FileTypeExt;

    fs::read_dir(format!("/proc/{task}/fd")).is_ok_and(|mut entries| {
        entries.all(|entry| {
            entry.and_then(|e| fs::metadata(e.path())).is_ok_and(|m| {
                let kind = m.file_type();
                kind.is_file() || kind.is_fifo() || kind.is_char_device()
            })
        })
    })
}

/// Native tools repeatedly inspect the same path components for symlinks.
/// Keep indices into the append-only recording. A collision simply forgets
/// the previous entry, so memory stays bounded even for unique names.
#[derive(Default)]
struct RecentLinks {
    slots: Option<Box<[usize; Self::SLOTS]>>,
    misses: usize,
}

impl RecentLinks {
    const SLOTS: usize = 1024;

    fn repeated(&mut self, accesses: &[Access], path: &Path) -> bool {
        use std::hash::BuildHasher;

        // Avoid allocating for small scripts and stop hashing after a
        // sustained run of misses covering half the table.
        if accesses.len() < 128 || self.misses >= Self::SLOTS / 2 {
            return false;
        }
        let slots = self
            .slots
            .get_or_insert_with(|| Box::new([usize::MAX; Self::SLOTS]));
        let hash = rustc_hash::FxBuildHasher.hash_one(path.as_os_str());
        let index = hash as usize % slots.len();
        if let Some(Access::Inspect(previous)) = accesses.get(slots[index])
            && previous.as_os_str() == path.as_os_str()
        {
            self.misses = 0;
            return true;
        }
        slots[index] = accesses.len();
        self.misses += 1;
        false
    }
}

#[derive(Default)]
struct ReadOrigins {
    mode: OriginTracking,
    recent_links: Option<RecentLinks>,
    libraries: Vec<PathBuf>,
    /// Only extend through the last known origin.
    values: Vec<ReadOrigin>,
    /// Index of the last potentially outstanding relative read per thread.
    pending: BTreeMap<u32, usize>,
    changed_directory: bool,
    listing: Listing,
}

impl ReadOrigins {
    fn new(command: &Command, mode: OriginTracking, compact_links: bool) -> Self {
        let recent_links = compact_links.then(RecentLinks::default);
        if mode == OriginTracking::LinkTargets {
            return Self {
                mode,
                recent_links,
                ..Self::default()
            };
        }
        let libraries = command
            .get_envs()
            .find(|(key, _)| *key == "LD_LIBRARY_PATH")
            .and_then(|(_, value)| value)
            .into_iter()
            .flat_map(std::env::split_paths)
            .filter(|dir| dir.is_absolute())
            .collect();
        Self {
            recent_links,
            libraries,
            ..Self::default()
        }
    }

    /// glibc checks each search directory with a trailing slash after
    /// failing to open a library in it. A stat from the application or
    /// libc itself can have the same spelling and a different meaning.
    fn loader_probe(&self, request: &libc::seccomp_notif, path: &Path) -> bool {
        let call = &request.data;
        c_long::from(call.nr) == libc::SYS_newfstatat
            && call.args[0] as c_int == libc::AT_FDCWD
            && call.args[3] == 0
            && path.as_os_str().as_encoded_bytes().ends_with(b"/")
            && self.libraries.iter().any(|dir| dir == path)
            && path.is_dir()
            && from_loader(request.pid, call.instruction_pointer)
    }

    const MAX_PENDING: usize = 64;

    fn set(&mut self, index: usize, origin: ReadOrigin) {
        debug_assert!(self.values.len() <= index);
        self.values.resize(index, ReadOrigin::Unknown);
        self.values.push(origin);
    }

    fn relative_read(&mut self, task: u32, index: usize) {
        // Threads can exit without another notification. Bound retained
        // task IDs and leave additional reads unclassified if full.
        if !self.changed_directory && self.pending.len() < Self::MAX_PENDING {
            self.pending.insert(task, index);
            self.set(index, ReadOrigin::InitialDirectory);
        }
    }

    fn request(&mut self, task: u32, changes_directory: bool) {
        if self.changed_directory {
            return;
        }
        // CONTINUE releases a thread but does not wait for its path walk.
        // Its next notification proves that the preceding call is over,
        // even if this new request is itself a chdir or gets cancelled.
        self.pending.remove(&task);
        if changes_directory {
            self.changed_directory = true;
            for (_, index) in std::mem::take(&mut self.pending) {
                self.values[index] = ReadOrigin::Unknown;
            }
        }
    }
}

/// Only recognize our own glibc interpreter. Other interpreters can be
/// part of libc itself. A missing mapping, a different image or a static
/// observer leaves the directory inspection unclassified.
#[cfg(target_env = "gnu")]
fn from_loader(task: u32, instruction: u64) -> bool {
    use std::sync::OnceLock;

    // File identity is independent of address randomization and path aliases.
    fn image(task: u32, address: u64) -> Option<(String, u64)> {
        let maps = fs::read_to_string(format!("/proc/{task}/maps")).ok()?;
        for line in maps.lines() {
            let mut fields = line.split_ascii_whitespace();
            let (lo, hi) = fields.next()?.split_once('-')?;
            let range = u64::from_str_radix(lo, 16).ok()?..u64::from_str_radix(hi, 16).ok()?;
            if range.contains(&address) {
                let device = fields.nth(2)?;
                let inode = fields.next()?.parse().ok()?;
                return (inode != 0).then(|| (device.to_owned(), inode));
            }
        }
        None
    }

    static LOADER: OnceLock<Option<(String, u64)>> = OnceLock::new();
    let loader = LOADER.get_or_init(|| {
        // SAFETY: getauxval with AT_BASE only returns the interpreter's
        // load address. No pointer from the auxiliary vector is dereferenced.
        let base = unsafe { libc::getauxval(libc::AT_BASE) };
        (base != 0).then(|| image(std::process::id(), base))?
    });
    loader
        .as_ref()
        .is_some_and(|id| image(task, instruction).as_ref() == Some(id))
}

#[cfg(not(target_env = "gnu"))]
fn from_loader(_task: u32, _instruction: u64) -> bool {
    false
}

/// The caller must remain suspended while we read its paths and mappings.
/// The origin is provisional until the kernel accepts the reply.
#[derive(Default)]
struct Decoded {
    accesses: Vec<Access>,
    origin: ReadOrigin,
    /// A directory open that could establish the origin of a later listing.
    opening: bool,
}

struct Supervisor {
    listener: OwnedFd,
    delegates: Delegates,
    scope: Scope,
    /// Pin the command we launched. Another task can also become our
    /// direct child after reparenting in a container or a subreaper.
    command: Option<(libc::pid_t, Identity)>,
    /// The trusted setup executable has started but has not run its tool.
    in_setup: bool,
    /// A driver can leave surviving children after its identity expires.
    /// Only skip ancestry checks before the very first registration.
    had_delegate: bool,
    /// Processes that run a delegate.
    delegated: BTreeMap<libc::pid_t, Identity>,
    /// Recently observed paths to a delegate, most recent first.
    lineages: VecDeque<Lineage>,
    /// The first undecodable request ends recording. The supervisor still
    /// has to let every later call continue.
    accesses: Result<Vec<Access>, Unavailable>,
    read_origins: Option<ReadOrigins>,
}

impl Supervisor {
    fn new(listener: OwnedFd, delegates: Delegates, scope: Scope) -> Self {
        Self {
            listener,
            delegates,
            scope,
            command: None,
            in_setup: false,
            had_delegate: false,
            delegated: BTreeMap::new(),
            lineages: VecDeque::new(),
            accesses: Ok(Vec::new()),
            read_origins: None,
        }
    }

    /// Serve requests until no process uses the filter.
    fn run(mut self, origins: Option<ReadOrigins>) -> Recording {
        self.read_origins = origins;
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
            let decoded = self.prepare(&request);
            if self.respond(&request, decoded).is_err() {
                // Closing the listener releases any caller still blocked on
                // the failed reply. Do not wait for another notification.
                return (
                    Observation::Unavailable(Unavailable::Undecodable),
                    Vec::new(),
                );
            }
        }
        match self.accesses {
            Ok(accesses) => (
                Observation::Complete(accesses),
                self.read_origins.map(|o| o.values).unwrap_or_default(),
            ),
            Err(reason) => (Observation::Unavailable(reason), Vec::new()),
        }
    }

    fn prepare(&mut self, request: &libc::seccomp_notif) -> Option<Decoded> {
        if self.accesses.is_err() {
            return None;
        }
        if let Some(origins) = &mut self.read_origins
            && origins.mode == OriginTracking::Full
        {
            let nr = c_long::from(request.data.nr);
            if request.data.arch == NATIVE_ARCH && AMBIGUOUS_FDS.contains(&nr) {
                origins.listing = Listing::Ambiguous;
                return Some(Decoded::default());
            }
            let changes_directory = request.data.arch == NATIVE_ARCH
                && matches!(
                    c_long::from(request.data.nr),
                    libc::SYS_chdir | libc::SYS_fchdir
                );
            origins.request(request.pid, changes_directory);
            if changes_directory {
                origins.listing = Listing::Ambiguous;
                return Some(Decoded::default());
            }
        }
        let task = request.pid as libc::pid_t;
        let mut relative = false;
        let decoded = match self.is_delegated(task) {
            // A setup wrapper can enter the compiler's cwd. Once the
            // compiler starts even an untracked macro can lose the
            // symlink used to reach a subsequent relative input.
            Some(false)
                if self.in_setup
                    && request.data.arch == NATIVE_ARCH
                    && matches!(
                        c_long::from(request.data.nr),
                        libc::SYS_chdir | libc::SYS_fchdir
                    ) =>
            {
                Some(Vec::new())
            }
            Some(true) if self.delegates.track => self
                .decode_streams(request, &mut relative)
                .map(|events| events.into_iter().map(delegated).collect()),
            Some(true) => self.decode_search(request),
            None if self.delegates.track => None,
            _ if self.scope == Scope::Changes => self.decode_streams(request, &mut relative),
            _ => self.decode(request, &mut relative),
        };
        let mut result = Decoded::default();
        if let Some(origins) = &self.read_origins
            && (!relative || origins.mode == OriginTracking::LinkTargets)
            && matches!(
                c_long::from(request.data.nr),
                libc::SYS_readlink | libc::SYS_readlinkat
            )
            && matches!(decoded.as_deref(), Some([Access::Inspect(_)]))
        {
            result.origin = ReadOrigin::LinkTarget;
        } else if let Some(origins) = &mut self.read_origins
            && origins.mode == OriginTracking::Full
        {
            result.opening = origins.listing.opening(request, relative);
            result.origin = match decoded.as_deref() {
                Some([Access::Open(path) | Access::Inspect(path)])
                    if relative
                        && path.is_absolute()
                        && !path
                            .components()
                            .any(|c| c == std::path::Component::ParentDir) =>
                {
                    ReadOrigin::InitialDirectory
                }
                Some([Access::List(path)])
                    if origins.listing.matches(
                        request.pid,
                        request.data.args[0] as c_int,
                        path,
                    ) =>
                {
                    ReadOrigin::InitialDirectory
                }
                Some([Access::Inspect(path)])
                    if !relative && origins.loader_probe(request, path) =>
                {
                    ReadOrigin::LibrarySearch
                }
                _ => ReadOrigin::Unknown,
            };
        }
        result.accesses = decoded?;
        Some(result)
    }

    fn respond(
        &mut self,
        request: &libc::seccomp_notif,
        decoded: Option<Decoded>,
    ) -> io::Result<()> {
        let mut response = libc::seccomp_notif_resp {
            id: request.id,
            val: 0,
            error: 0,
            flags: libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32,
        };
        // SEND checks the same pending ID as ID_VALID before waking the
        // caller. On cancellation discard even a decoding error, since the
        // argument memory may already belong to another task.
        // SAFETY: `response` matches the type encoded in the operation.
        match retry(|| unsafe { libc::ioctl(self.listener.as_raw_fd(), SEND, &mut response) }) {
            Ok(_) => self.record(request, decoded),
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    fn record(&mut self, request: &libc::seccomp_notif, decoded: Option<Decoded>) {
        match (decoded, &mut self.accesses) {
            (Some(decoded), Ok(accesses)) => {
                if let Some(origins) = &mut self.read_origins {
                    let index = accesses.len();
                    match (decoded.origin, decoded.accesses.as_slice()) {
                        (ReadOrigin::Unknown, _) => {}
                        // Only after SEND succeeds. LinkTarget is final,
                        // unlike a pending relative read, and never opens
                        // a directory for a subsequent listing.
                        (ReadOrigin::LinkTarget, [Access::Inspect(path)])
                            if origins
                                .recent_links
                                .as_mut()
                                .is_some_and(|links| links.repeated(accesses, path)) =>
                        {
                            return;
                        }
                        (
                            ReadOrigin::InitialDirectory,
                            [Access::Open(path) | Access::Inspect(path)],
                        ) => {
                            origins.relative_read(request.pid, index);
                            if decoded.opening
                                && origins.values.get(index) == Some(&ReadOrigin::InitialDirectory)
                            {
                                origins.listing = Listing::Relative(path.clone());
                            }
                        }
                        (origin, _) => origins.set(index, origin),
                    }
                }
                accesses.extend(decoded.accesses);
            }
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

    /// A local stream cannot exchange data before connecting or accepting.
    /// Keep all non-filesystem sockets opaque. A filesystem endpoint is
    /// only useful to the caller when the socket is demonstrably absent.
    fn decode_streams(
        &mut self,
        request: &libc::seccomp_notif,
        relative: &mut bool,
    ) -> Option<Vec<Access>> {
        let task = request.pid as libc::pid_t;
        let call = &request.data;
        if call.arch != NATIVE_ARCH {
            return None;
        }
        match c_long::from(call.nr) {
            libc::SYS_socket
                if call.args[0] as c_int == libc::AF_UNIX
                    && call.args[1] as c_int & !(libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC)
                        == libc::SOCK_STREAM =>
            {
                Some(Vec::new())
            }
            libc::SYS_connect => {
                let mut buffer = [0; size_of::<libc::sockaddr_un>()];
                let Some(address) = buffer.get_mut(..usize::try_from(call.args[2]).ok()?) else {
                    return Some(vec![Access::Socket]);
                };
                if read_memory(task, call.args[1], address) != Some(address.len()) {
                    return Some(vec![Access::Socket]);
                }
                Some(vec![socket_access(address)])
            }
            _ => self.decode(request, relative),
        }
    }

    /// Return the part of a delegate's request that searches a directory.
    fn decode_search(&mut self, request: &libc::seccomp_notif) -> Option<Vec<Access>> {
        let call = &request.data;
        if self.delegates.search.is_empty() || !SEARCHES.contains(&c_long::from(call.nr)) {
            return Some(Vec::new());
        }
        let mut accesses = self.decode(request, &mut false)?;
        let is_searched = |path: &Path| self.delegates.search.iter().any(|dir| dir == path);
        accesses.retain(|access| match access {
            Access::Execute(path) | Access::Inspect(path) => path.parent().is_some_and(is_searched),
            Access::List(path) => is_searched(path),
            _ => false,
        });
        Some(accesses.into_iter().map(delegated).collect())
    }

    /// Return `None` for a request that cannot be decoded.
    fn decode(
        &mut self,
        request: &libc::seccomp_notif,
        relative: &mut bool,
    ) -> Option<Vec<Access>> {
        let task = request.pid as libc::pid_t;
        let call = &request.data;
        if call.arch != NATIVE_ARCH {
            return None;
        }
        let resolve_direct = |path: usize| resolve(task, PathArgument::Direct(call.args[path]));
        let direct = |path: usize| Some(resolve_direct(path)?.path);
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
            libc::SYS_open => open(resolve_direct(0)?.read_path(relative), call.args[1]),
            libc::SYS_uselib => Access::Open(resolve_direct(0)?.read_path(relative)),
            libc::SYS_openat => open(at(0)?.read_path(relative), call.args[2]),
            libc::SYS_openat2 => {
                // The flags are the first member of `struct open_how`.
                let mut flags = [0; size_of::<u64>()];
                read_memory(task, call.args[2], &mut flags).filter(|read| *read == flags.len())?;
                open(at(0)?.read_path(relative), u64::from_ne_bytes(flags))
            }
            libc::SYS_access | libc::SYS_lstat | libc::SYS_readlink | libc::SYS_stat => {
                Access::Inspect(resolve_direct(0)?.read_path(relative))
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
                resolved => Access::Inspect(resolved.read_path(relative)),
            },
            libc::SYS_execve => return self.execute(request, direct(0)?),
            libc::SYS_execveat => return self.execute(request, at(0)?.path),
            libc::SYS_getdents | libc::SYS_getdents64 => Access::List(descriptor()?),
            libc::SYS_socket
            | libc::SYS_ioctl
            | libc::SYS_connect
            | libc::SYS_bind
            | libc::SYS_accept
            | libc::SYS_accept4 => Access::Socket,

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
            libc::SYS_mkdir if self.scope == Scope::Inputs => Access::CreateDirectory(direct(0)?),
            libc::SYS_mkdirat if self.scope == Scope::Inputs => {
                Access::CreateDirectory(at(0)?.path)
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

    /// A false result means the caller was killed. Other errors are not
    /// evidence that a call was cancelled.
    fn valid(&self, id: u64) -> Option<bool> {
        // SAFETY: the argument is a readable notification ID.
        let result = retry(|| unsafe { libc::ioctl(self.listener.as_raw_fd(), ID_VALID, &id) });
        match result {
            Ok(_) => Some(true),
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => Some(false),
            Err(_) => None,
        }
    }

    fn execute(&mut self, request: &libc::seccomp_notif, program: PathBuf) -> Option<Vec<Access>> {
        self.in_setup = false;
        if self.delegates.track && self.command.is_none() {
            let status = Status::read(request.pid as libc::pid_t)?;
            if status.parent != std::process::id() as libc::pid_t {
                return None;
            }
            let handle = Identity::open(status.process)?;
            if !self.valid(request.id)? {
                return Some(Vec::new());
            }
            self.command = Some((status.process, handle));
            self.in_setup = self.delegates.setup.as_ref() == Some(&program);
        }
        if self.delegates.programs.contains(&program) {
            let process = Status::read(request.pid as libc::pid_t)?.process;
            let handle = Identity::open(process)?;
            // A task can die and its PID can be reused between reading
            // status and acquiring the handle. Never install that handle.
            if !self.valid(request.id)? {
                return Some(Vec::new());
            }
            self.register(process, handle)?;
            if self.delegates.track {
                return Some(vec![delegated(Access::Execute(program))]);
            }
            return Some(Vec::new());
        }
        // A search for the delegate can fail in other directories first.
        // A driver can also try a different compiler with the same name.
        // Preserve both probes for callers validating the entire search.
        // PATH may also contain a file or an inaccessible directory.
        // The caller validating tracked inputs must prove absence itself,
        // including rejecting dangling symlinks and inaccessible paths.
        if (self.delegates.programs.iter())
            .any(|delegate| delegate.file_name() == program.file_name())
            && !program.exists()
        {
            return Some(if self.delegates.track {
                vec![delegated(Access::Execute(program))]
            } else {
                Vec::new()
            });
        }
        Some(vec![Access::Execute(program)])
    }

    fn register(&mut self, process: libc::pid_t, handle: Identity) -> Option<()> {
        // Keep one identity per live delegate. A driver can start many
        // other drivers concurrently and they can outlive it. Reclaim
        // exited roots, but never treat I/O errors as evidence of death.
        let mut stale = Vec::new();
        for (&pid, identity) in &self.delegated {
            if !identity.alive()? {
                stale.push(pid);
            }
        }
        for pid in stale {
            self.delegated.remove(&pid);
        }
        self.had_delegate = true;
        self.delegated.entry(process).or_insert(handle);
        Some(())
    }

    fn is_delegated(&mut self, task: libc::pid_t) -> Option<bool> {
        if !self.had_delegate {
            return Some(false);
        }
        if let Some(index) = self.lineages.iter().position(|line| line.task == task) {
            let line = self.lineages.remove(index).unwrap();
            if line.covers(task) {
                self.lineages.push_front(line);
                return Some(true);
            }
        }
        // A dead root or reparenting may invalidate the walk. Start again
        // from the request, never from a potentially recycled parent PID.
        for _ in 0..2 {
            if let Some(result) = self.walk(task) {
                return Some(result);
            }
        }
        None
    }

    fn walk(&mut self, task: libc::pid_t) -> Option<bool> {
        let supervisor = std::process::id() as libc::pid_t;
        let mut current = task;
        let mut handles = Vec::new();
        let mut child = None;
        loop {
            let handle = if child.is_none() {
                Identity::task(current)?
            } else {
                Identity::open(current)?
            };
            if let Some(child) = child
                && Status::read(child)?.parent != current
            {
                return None;
            }
            handles.push(handle);
            let status = Status::read(current)?;
            if let Some(root) = self.delegated.get(&status.process) {
                if !root.alive()? {
                    self.delegated.remove(&status.process);
                    return None;
                }
                let lineage = Lineage { task, handles };
                if !lineage.covers(task) {
                    return None;
                }
                const MAX_CACHED_HANDLES: usize = 8;
                if matches!(root, Identity::Pid(_))
                    && lineage.handles.len() <= MAX_CACHED_HANDLES
                    && lineage
                        .handles
                        .iter()
                        .all(|h| matches!(h, Identity::Pid(_)))
                {
                    // Reuse short, recently active chains across thread
                    // switches. Longer chains and wider thread pools still
                    // require walks to keep the descriptor budget bounded.
                    self.lineages.push_front(lineage);
                    let mut count = self
                        .lineages
                        .iter()
                        .map(|line| line.handles.len())
                        .sum::<usize>();
                    while count > MAX_CACHED_HANDLES {
                        count -= self.lineages.pop_back().unwrap().handles.len();
                    }
                }
                return Some(true);
            }
            if status.parent == supervisor {
                if self.delegates.track {
                    let (process, original) = self.command.as_ref()?;
                    if status.process != *process || !original.alive()? {
                        return None;
                    }
                }
                return handles
                    .iter()
                    .all(|h| h.alive() == Some(true))
                    .then_some(false);
            }
            if status.parent <= 1 {
                return None;
            }
            child = Some(current);
            current = status.parent;
        }
    }
}

/// A child can be reparented if its parent exits. Checking the leaf alone
/// would miss this, so retain and recheck the whole chain to the delegate.
/// Never cache a negative result: an ancestor may execute a delegate later.
struct Lineage {
    task: libc::pid_t,
    handles: Vec<Identity>,
}

impl Lineage {
    fn covers(&self, task: libc::pid_t) -> bool {
        self.task == task && self.handles.iter().all(|h| h.alive() == Some(true))
    }
}

/// Both kinds of handle stay bound to the original process across PID reuse.
/// A procfs handle also works for nonleader threads and without pidfd_open.
enum Identity {
    Pid(OwnedFd),
    Proc(fs::File),
}

impl Identity {
    fn task(tid: libc::pid_t) -> Option<Self> {
        // PIDFD_THREAD from linux/pidfd.h. On older kernels a process
        // handle still works for a leader and procfs covers other tasks.
        Self::pidfd(tid, libc::O_EXCL).or_else(|| Self::open(tid))
    }

    fn open(process: libc::pid_t) -> Option<Self> {
        Self::pidfd(process, 0).or_else(|| Self::proc(process))
    }

    fn pidfd(pid: libc::pid_t, flags: c_int) -> Option<Self> {
        // SAFETY: pidfd_open takes a PID and flags.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, flags) };
        // SAFETY: on success the kernel returned a fresh descriptor.
        (fd >= 0).then(|| Self::Pid(unsafe { OwnedFd::from_raw_fd(fd as RawFd) }))
    }

    fn proc(process: libc::pid_t) -> Option<Self> {
        fs::File::open(format!("/proc/{process}/status"))
            .ok()
            .map(Self::Proc)
    }

    fn alive(&self) -> Option<bool> {
        match self {
            Self::Pid(handle) => {
                let mut event = libc::pollfd {
                    fd: handle.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: event is writable and contains the borrowed descriptor.
                let count = retry(|| unsafe { libc::poll(&mut event, 1, 0) }).ok()?;
                if count == 0 {
                    Some(true)
                } else if event.revents & (libc::POLLIN | libc::POLLHUP) != 0 {
                    Some(false)
                } else {
                    None
                }
            }
            Self::Proc(file) => {
                use std::os::unix::fs::FileExt as _;
                match file.read_at(&mut [0], 0) {
                    Ok(1) => Some(true),
                    Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Some(false),
                    _ => None,
                }
            }
        }
    }
}

fn socket_access(bytes: &[u8]) -> Access {
    match unix_endpoint(bytes) {
        Some(path) if Access::missing_socket(&path) => Access::MissingSocket(path),
        _ => Access::Socket,
    }
}

fn unix_endpoint(bytes: &[u8]) -> Option<PathBuf> {
    let (family, name) = bytes.split_first_chunk::<2>()?;
    if libc::sa_family_t::from_ne_bytes(*family) as c_int != libc::AF_UNIX {
        return None;
    }
    let end = name.iter().position(|&b| b == 0)?;
    let path = PathBuf::from(OsString::from_vec(name[..end].to_vec()));
    path.is_absolute().then_some(path)
}

fn delegated(access: Access) -> Access {
    match access {
        Access::Delegated(_) => access,
        _ => Access::Delegated(Box::new(access)),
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
    RelativeToCwd,
    /// The descriptor itself, selected by an empty path.
    Descriptor,
}

struct Resolved {
    path: PathBuf,
    target: Target,
}

impl Resolved {
    fn read_path(self, relative: &mut bool) -> PathBuf {
        *relative = matches!(self.target, Target::RelativeToCwd);
        self.path
    }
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
    } else if path.is_absolute() {
        Resolved {
            path,
            target: Target::Path,
        }
    } else {
        Resolved {
            path: base()?.join(path),
            target: if directory == libc::AT_FDCWD {
                Target::RelativeToCwd
            } else {
                Target::Path
            },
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
        // Most paths fit in the first short read. Avoid copying the
        // remainder of an unrelated page from every suspended command.
        let mut page = [0_u8; 256];
        let length = (PAGE - usize::try_from(address).ok()? % PAGE)
            .min(page.len())
            .min(libc::PATH_MAX as usize - bytes.len());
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
    use crate::ReadOrigin::{InitialDirectory, Unknown};
    use crate::accesses::AccessRecorder;
    use crate::{ProcessBuilder, paths};
    use std::collections::BTreeSet;

    fn run(script: &str, recorder: &AccessRecorder) -> Observation {
        run_recorded(script, recorder);
        recorder.finish()
    }

    fn run_recorded(script: &str, recorder: &AccessRecorder) {
        let mut command = ProcessBuilder::new("/bin/sh");
        command.arg("-c").arg(script).cwd("/");
        command.record_accesses(recorder);
        let (_, result) =
            command.exec_with_streaming(&mut |_| Ok(()), &mut |_| Ok(()), true, false);
        result.unwrap();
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
    fn directory_listing_requires_a_matching_directory_open() {
        use std::os::unix::fs::OpenOptionsExt;
        let cwd = std::env::current_dir().unwrap();
        let plain = fs::File::open(&cwd).unwrap();
        let directory = fs::File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(&cwd)
            .unwrap();
        let task = std::process::id();
        let mut listing = Listing::Relative(cwd.clone());
        assert!(!listing.matches(task, plain.as_raw_fd(), &cwd));
        assert!(listing.matches(task, directory.as_raw_fd(), &cwd));
        assert!(!listing.matches(task, directory.as_raw_fd(), &cwd.join("alias")));
        // A second open can select the same directory through another name.
        // SAFETY: all members are integers.
        let mut request: libc::seccomp_notif = unsafe { zeroed() };
        request.data.nr = libc::SYS_openat as c_int;
        request.data.args[2] = libc::O_DIRECTORY as u64;
        assert!(!listing.opening(&request, true));
        assert!(!listing.matches(task, directory.as_raw_fd(), &cwd));
    }

    #[test]
    fn an_inherited_directory_precludes_a_listing_origin() {
        use std::process::Stdio;
        let mut child = Command::new("/bin/sh")
            .args(["-c", "read line"])
            .stdin(Stdio::piped())
            .stdout(fs::File::open(".").unwrap())
            .spawn()
            .unwrap();
        assert!(!no_directory_descriptors(child.id()));
        child.wait().unwrap();
    }

    #[test]
    fn descriptor_transfers_and_cwd_changes_end_listing_evidence() {
        for &call in AMBIGUOUS_FDS
            .iter()
            .chain(&[libc::SYS_chdir, libc::SYS_fchdir])
        {
            let listener = UnixStream::pair().unwrap().0.into();
            let mut supervisor = Supervisor::new(listener, Delegates::default(), Scope::Changes);
            supervisor.read_origins = Some(ReadOrigins {
                listing: Listing::Relative("/src".into()),
                ..ReadOrigins::default()
            });
            // SAFETY: all members are integers.
            let mut request: libc::seccomp_notif = unsafe { zeroed() };
            request.data.arch = NATIVE_ARCH;
            request.data.nr = call as c_int;
            let decoded = supervisor.prepare(&request).unwrap();
            assert!(decoded.accesses.is_empty());
            assert!(matches!(
                supervisor.read_origins.unwrap().listing,
                Listing::Ambiguous
            ));
            assert_eq!(supervisor.accesses, Ok(Vec::new()));
        }
    }

    #[test]
    fn relative_reads_keep_the_original_access_order() {
        let recorder = AccessRecorder::new()
            .scope(Scope::Changes)
            .track_read_origins();
        run_recorded(
            ": <dev/null; : </dev/null; : <dev/../dev/null; : >dev/null; test ! -e dev/null/missing",
            &recorder,
        );
        let (observation, origins) = recorder.finish_with_read_origins();
        let Observation::Complete(accesses) = observation else {
            panic!("{observation:?}");
        };
        let evidence = |wanted: Access| {
            accesses
                .iter()
                .enumerate()
                .filter(|(_, access)| **access == wanted)
                .map(|(i, _)| origins.get(i).copied().unwrap_or_default())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            evidence(Access::Open("/dev/null".into())),
            [InitialDirectory, Unknown]
        );
        assert_eq!(evidence(Access::Open("/dev/../dev/null".into())), [Unknown]);
        assert_eq!(evidence(Access::Modify("/dev/null".into())), [Unknown]);
        assert_eq!(
            evidence(Access::Inspect("/dev/null/missing".into())),
            [InitialDirectory]
        );
    }

    #[test]
    fn compact_link_targets_requires_an_exact_match_and_gives_up_on_misses() {
        let mut links = RecentLinks::default();
        let mut accesses = vec![Access::Inspect("/a/b".into()); 128];
        assert!(!links.repeated(&accesses[..127], Path::new("/a/b")));
        assert!(links.slots.is_none());
        // Force a collision with a path that compares equal as a Path.
        links.slots = Some(Box::new([0; RecentLinks::SLOTS]));
        assert!(!links.repeated(&accesses, Path::new("/a//b")));
        accesses.push(Access::Inspect("/a//b".into()));
        assert!(links.repeated(&accesses, Path::new("/a//b")));
        for i in 0..RecentLinks::SLOTS / 2 {
            let path = PathBuf::from(format!("/unique/{i}"));
            assert!(!links.repeated(&accesses, &path));
            accesses.push(Access::Inspect(path));
        }
        let Some(Access::Inspect(last)) = accesses.last() else {
            unreachable!()
        };
        assert!(!links.repeated(&accesses, last));
    }

    #[test]
    fn compact_link_targets_keeps_raw_spellings_and_other_origins() {
        use ReadOrigin::LinkTarget;

        for compact in [false, true] {
            let listener = UnixStream::pair().unwrap().0.into();
            let mut supervisor = Supervisor::new(listener, Delegates::default(), Scope::Changes);
            supervisor.read_origins = Some(ReadOrigins::new(
                &Command::new("script"),
                OriginTracking::Full,
                compact,
            ));
            // SAFETY: all members are integers.
            let mut request: libc::seccomp_notif = unsafe { zeroed() };
            // Start past the small script threshold.
            supervisor.accesses = Ok(vec![Access::Inspect("/other".into()); 128]);
            for (task, name, origin) in [
                (1, "/a/b", LinkTarget),
                (1, "/a/b", LinkTarget),
                (1, "/a/b", Unknown),
                (2, "/a/b", InitialDirectory),
                (1, "/a/b", LinkTarget),
                (1, "/a//b", LinkTarget),
                (1, "/a/b/", LinkTarget),
            ] {
                request.pid = task;
                supervisor
                    .read_origins
                    .as_mut()
                    .unwrap()
                    .request(task, false);
                supervisor.record(
                    &request,
                    Some(Decoded {
                        accesses: vec![Access::Inspect(name.into())],
                        origin,
                        opening: false,
                    }),
                );
            }
            // Only the relative read on task 2 is still pending.
            let mut origins = supervisor.read_origins.unwrap();
            origins.request(1, true);
            let accesses = supervisor.accesses.unwrap();
            let actual: Vec<_> = accesses[128..]
                .iter()
                .zip(&origins.values[128..])
                .map(|(access, origin)| {
                    let Access::Inspect(path) = access else {
                        unreachable!()
                    };
                    (path.as_os_str().to_str().unwrap(), *origin)
                })
                .collect();
            let mut expected = vec![("/a/b", LinkTarget), ("/a/b", Unknown), ("/a/b", Unknown)];
            if !compact {
                expected.insert(1, ("/a/b", LinkTarget));
                expected.push(("/a/b", LinkTarget));
            }
            expected.extend([("/a//b", LinkTarget), ("/a/b/", LinkTarget)]);
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn link_target_tracking_distinguishes_stats() {
        use ReadOrigin::LinkTarget;
        const CHILD: &str = "CARGO_UTIL_TEST_LINK_TARGETS";
        if let Some(link) = std::env::var_os(CHILD) {
            let mut buffer = [0_u8; 16];
            // SAFETY: the path is terminated and the buffer is writable.
            let len = unsafe {
                libc::readlinkat(
                    libc::AT_FDCWD,
                    c"link".as_ptr(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                )
            };
            assert_eq!(len, 1);
            assert!(fs::symlink_metadata("link").unwrap().is_symlink());
            assert_eq!(fs::read_link(link).unwrap(), Path::new("."));
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(".", &link).unwrap();
        let changes = AccessRecorder::new().scope(Scope::Changes);
        let links = changes.clone().track_link_targets();
        for (recorder, expected) in [
            (links.clone(), [LinkTarget, Unknown, LinkTarget]),
            (
                changes.track_read_origins(),
                [InitialDirectory, InitialDirectory, LinkTarget],
            ),
            (AccessRecorder::new().track_link_targets(), [Unknown; 3]),
            (links.delegate("/unused".into()), [Unknown; 3]),
        ] {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .arg("--exact")
                .arg("accesses::imp::tests::link_target_tracking_distinguishes_stats")
                .current_dir(&root)
                .env(CHILD, &link);
            recorder.attach(&mut command);
            let output = command.output().unwrap();
            drop(command);
            assert!(output.status.success(), "{output:?}");
            let (observation, origins) = recorder.finish_with_read_origins();
            let Observation::Complete(accesses) = observation else {
                panic!("{observation:?}");
            };
            let probes = accesses
                .iter()
                .enumerate()
                .filter(|(_, access)| matches!(access, Access::Inspect(path) if path == &link))
                .map(|(i, _)| origins.get(i).copied().unwrap_or_default())
                .collect::<Vec<_>>();
            assert_eq!(probes, expected);
        }
    }

    #[test]
    fn read_origins_require_opt_in_and_changes_without_delegates() {
        let changes = AccessRecorder::new().scope(Scope::Changes);
        for recorder in [
            changes.clone(),
            AccessRecorder::new().track_read_origins(),
            changes.track_read_origins().delegate("/unused".into()),
        ] {
            run_recorded(": <dev/null", &recorder);
            let (observation, origins) = recorder.finish_with_read_origins();
            assert!(
                matches!(observation, Observation::Complete(ref accesses)
                if accesses.contains(&Access::Open("/dev/null".into()))),
                "{observation:?}"
            );
            assert!(origins.is_empty());
        }
    }

    #[test]
    fn relative_reads_before_a_child_changes_directory() {
        let recorder = AccessRecorder::new()
            .scope(Scope::Changes)
            .track_read_origins();
        // The absolute lookup confirms completion of the first relative one.
        run_recorded(
            ": <dev/null; : </dev/null; (cd /dev); : <dev/null",
            &recorder,
        );
        let (observation, origins) = recorder.finish_with_read_origins();
        let Observation::Complete(accesses) = observation else {
            panic!("{observation:?}");
        };
        let opened = Access::Open("/dev/null".into());
        let reads = accesses
            .iter()
            .enumerate()
            .filter(|(_, access)| **access == opened)
            .map(|(i, _)| origins.get(i).copied().unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(reads, [InitialDirectory, Unknown, Unknown]);
    }

    #[test]
    fn relative_reads_are_revoked_by_fchdir() {
        const CHILD: &str = "CARGO_UTIL_TEST_RELATIVE_FCHDIR";
        if std::env::var_os(CHILD).is_some() {
            assert_eq!(fs::read_to_string("input").unwrap(), "first");
            let dir = fs::File::open("other").unwrap();
            // SAFETY: the directory descriptor stays open for the call.
            assert_eq!(unsafe { libc::fchdir(dir.as_raw_fd()) }, 0);
            assert_eq!(fs::read_to_string("input").unwrap(), "second");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join("other")).unwrap();
        fs::write(root.join("input"), "first").unwrap();
        fs::write(root.join("other/input"), "second").unwrap();
        let recorder = AccessRecorder::new()
            .scope(Scope::Changes)
            .track_read_origins();
        let mut command = ProcessBuilder::new(std::env::current_exe().unwrap());
        command
            .arg("--exact")
            .arg("accesses::imp::tests::relative_reads_are_revoked_by_fchdir")
            .cwd(&root)
            .env(CHILD, "1")
            .record_accesses(&recorder);
        command
            .exec_with_streaming(&mut |_| Ok(()), &mut |_| Ok(()), true, false)
            .1
            .unwrap();
        let (observation, origins) = recorder.finish_with_read_origins();
        let Observation::Complete(accesses) = observation else {
            panic!("{observation:?}");
        };
        let origin = |name: &str| {
            let opened = Access::Open(root.join(name));
            let index = accesses.iter().position(|a| a == &opened).unwrap();
            origins.get(index).copied().unwrap_or_default()
        };
        assert_eq!(origin("input"), InitialDirectory);
        assert_eq!(origin("other"), InitialDirectory);
        assert_eq!(origin("other/input"), Unknown);
    }

    #[test]
    fn relative_reads_only_lose_unconfirmed_origins_on_a_cwd_change_attempt() {
        for call in [libc::SYS_chdir, libc::SYS_fchdir] {
            let listener = UnixStream::pair().unwrap().0.into();
            let mut supervisor = Supervisor::new(listener, Delegates::default(), Scope::Changes);
            let mut origins = ReadOrigins::default();
            origins.relative_read(1, 0);
            origins.relative_read(2, 1);
            origins.request(2, false);
            origins.relative_read(2, 2);
            origins.relative_read(3, 3);
            supervisor.read_origins = Some(origins);
            // SAFETY: all members are integers.
            let mut request: libc::seccomp_notif = unsafe { zeroed() };
            request.pid = 1;
            request.data.arch = NATIVE_ARCH;
            request.data.nr = call as c_int;
            let decoded = supervisor.prepare(&request).unwrap();
            assert!(decoded.accesses.is_empty());
            let mut origins = supervisor.read_origins.unwrap();
            // Thread 1 has completed its read, as has thread 2's first
            // request. The latest calls from threads 2 and 3 may still run.
            origins.request(2, false);
            origins.relative_read(2, 4);
            assert_eq!(
                origins.values,
                [InitialDirectory, InitialDirectory, Unknown, Unknown]
            );
            assert_eq!(supervisor.accesses, Ok(Vec::new()));
        }
    }

    #[test]
    fn relative_reads_leave_overflow_unclassified() {
        let mut origins = ReadOrigins::default();
        let limit = ReadOrigins::MAX_PENDING;
        for i in 0..=limit {
            origins.relative_read(i as u32 + 1, i);
        }
        assert_eq!(origins.pending.len(), limit);
        origins.request(1, false);
        origins.relative_read(1, limit + 1);
        assert_eq!(&origins.values[limit..], &[Unknown, InitialDirectory]);
        origins.request(2, true);
        assert_eq!(origins.values[0], InitialDirectory);
        assert_eq!(origins.values[1], InitialDirectory);
        assert!(origins.values[2..].iter().all(|origin| *origin == Unknown));
    }

    #[test]
    fn relative_reads_exclude_descriptors_even_for_the_current_directory() {
        let cwd = fs::File::open(".").unwrap();
        let task = std::process::id() as libc::pid_t;
        let path = c"input".as_ptr() as u64;
        let mut relative = false;
        let resolved = |directory| resolve(task, PathArgument::At { directory, path }).unwrap();
        let direct = resolved(libc::AT_FDCWD).read_path(&mut relative);
        assert!(relative);
        let via_fd = resolved(cwd.as_raw_fd()).read_path(&mut relative);
        assert!(!relative);
        assert_eq!(direct, via_fd);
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
    fn cached_lineage_expires_with_any_ancestor() {
        let task = std::process::id() as libc::pid_t;
        let Some(leaf) = Identity::open(task) else {
            // Kernels or sandboxes without pidfds use uncached observation.
            return;
        };
        let mut child = Command::new(program("cat"))
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let parent = Identity::open(child.id() as libc::pid_t).unwrap();
        let lineage = Lineage {
            task,
            handles: vec![leaf, parent],
        };
        assert!(lineage.covers(task));
        assert!(!lineage.covers(task + 1));
        assert!(child.wait().unwrap().success());
        assert!(!lineage.covers(task));
    }

    #[test]
    fn live_delegates_are_not_limited_by_the_lineage_cache() {
        let mut supervisor = Supervisor::new(
            UnixStream::pair().unwrap().0.into(),
            Delegates::default(),
            Scope::Inputs,
        );
        let mut children = Vec::new();
        for _ in 0..10 {
            let child = Command::new(program("cat"))
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let pid = child.id() as libc::pid_t;
            supervisor
                .register(pid, Identity::open(pid).unwrap())
                .unwrap();
            assert_eq!(supervisor.is_delegated(pid), Some(true));
            children.push(child);
        }
        assert_eq!(supervisor.delegated.len(), children.len());
        assert!(
            supervisor
                .lineages
                .iter()
                .map(|line| line.handles.len())
                .sum::<usize>()
                <= 8
        );
        for mut child in children {
            assert_eq!(
                supervisor.is_delegated(child.id() as libc::pid_t),
                Some(true)
            );
            assert!(child.wait().unwrap().success());
        }
    }

    #[test]
    fn recognizes_individual_threads_of_a_delegate() {
        let mut supervisor = Supervisor::new(
            UnixStream::pair().unwrap().0.into(),
            Delegates::default(),
            Scope::Inputs,
        );
        let pid = std::process::id() as libc::pid_t;
        supervisor
            .register(pid, Identity::open(pid).unwrap())
            .unwrap();
        let (send, receive) = channel();
        let worker = thread::spawn(move || {
            // SAFETY: gettid takes no arguments.
            send.send(unsafe { libc::gettid() }).unwrap();
            thread::park();
        });
        let tid = receive.recv().unwrap();
        let pinned = Identity::pidfd(tid, libc::O_EXCL).is_some();
        for task in [tid, pid, tid] {
            assert_eq!(supervisor.is_delegated(task), Some(true));
        }
        if pinned {
            assert_eq!(supervisor.lineages.len(), 2);
        }
        worker.thread().unpark();
        worker.join().unwrap();
        // pthread_join can wake before exit_notify marks a thread pidfd
        // readable. Wait for the pinned identity, never the numeric TID.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while supervisor.lineages.iter().any(|line| line.covers(tid)) {
            assert!(
                std::time::Instant::now() < deadline,
                "thread pidfd still live"
            );
            thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn procfs_root_and_recycled_pid() {
        let mut supervisor = Supervisor::new(
            UnixStream::pair().unwrap().0.into(),
            Delegates::default(),
            Scope::Inputs,
        );
        let mut child = Command::new(program("cat"))
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let task = child.id() as libc::pid_t;
        let root = Identity::proc(task).unwrap();
        assert_eq!(root.alive(), Some(true));
        supervisor.register(task, root).unwrap();
        assert_eq!(supervisor.is_delegated(task), Some(true));
        assert!(supervisor.lineages.is_empty());
        assert!(child.wait().unwrap().success());
        let expired = supervisor.delegated.remove(&task).unwrap();
        assert_eq!(expired.alive(), Some(false));

        // Model PID reuse deterministically: the new live task now has
        // the numeric PID of an exited delegate but a different identity.
        let mut replacement = Command::new(program("cat"))
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let new = replacement.id() as libc::pid_t;
        supervisor.delegated.insert(new, expired);
        assert_eq!(supervisor.is_delegated(new), Some(false));
        assert!(!supervisor.delegated.contains_key(&new));
        assert!(replacement.wait().unwrap().success());
    }

    #[test]
    fn delegated_walk_rechecks_an_exited_parent() {
        use std::io::{BufRead as _, BufReader, Read as _};
        use std::process::Stdio;
        let mut supervisor = Supervisor::new(
            UnixStream::pair().unwrap().0.into(),
            Delegates::default(),
            Scope::Inputs,
        );
        let mut parent = Command::new("/bin/sh")
            .arg("-c")
            .arg("exec 3<&0; cat <&3 & echo $!; wait")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = parent.stdin.take().unwrap();
        let mut output = BufReader::new(parent.stdout.take().unwrap());
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        let child: libc::pid_t = line.trim().parse().unwrap();
        let pid = parent.id() as libc::pid_t;
        supervisor
            .register(pid, Identity::open(pid).unwrap())
            .unwrap();
        assert_eq!(supervisor.is_delegated(child), Some(true));
        assert_eq!(supervisor.is_delegated(pid), Some(true));
        assert_eq!(supervisor.is_delegated(child), Some(true));
        parent.kill().unwrap();
        parent.wait().unwrap();
        // Model a concurrent walk reclaiming this last expired root.
        supervisor.delegated.remove(&pid);
        assert_eq!(supervisor.is_delegated(child), None);
        assert_eq!(supervisor.is_delegated(child), None);
        drop(input);
        assert_eq!(output.read_to_end(&mut Vec::new()).unwrap(), 0);
    }

    #[test]
    fn read_paths_across_short_reads_and_page_boundaries() {
        let task = std::process::id() as libc::pid_t;
        let mut memory = vec![b'x'; 3 * 4096];
        let base = memory.as_ptr() as usize;
        let offset = 4096 - base % 4096 - 1;
        for length in [0, 1, 255, 256, 257, 511, 4095] {
            memory[offset + length] = 0;
            let path = read_path(task, (base + offset) as u64).unwrap();
            assert_eq!(path.as_os_str().as_encoded_bytes(), vec![b'x'; length]);
            memory[offset + length] = b'x';
        }
        assert!(read_path(task, (base + offset) as u64).is_none());
    }

    #[test]
    fn only_the_setup_wrapper_can_change_the_compiler_cwd() {
        let tracked = || AccessRecorder::new().track(program("cat"));
        let setup = || tracked().setup_wrapper("/bin/sh".into());
        accesses("cd /", &setup());
        for (script, recorder) in [
            ("cd /", tracked()),
            ("cd /; exec /bin/sh -c 'cd /'", setup()),
            ("cd /", tracked().setup_wrapper("/other/wrapper".into())),
        ] {
            assert_eq!(
                run(script, &recorder),
                Observation::Unavailable(Unavailable::Undecodable),
            );
        }
    }

    #[test]
    fn records_failed_search_by_a_tracked_program_with_the_same_name() {
        let dir = tempfile::tempdir().unwrap();
        let driver = program("env");
        let missing = dir.path().join("other").join(driver.file_name().unwrap());
        let script = format!("{} {} || true", driver.display(), missing.display());
        let events = accesses(&script, &AccessRecorder::new().track(driver));
        assert!(
            events.contains(&delegated(Access::Execute(missing))),
            "{events:?}"
        );
    }

    #[test]
    fn failed_driver_probes_are_not_unrelated_executions() {
        let dir = tempfile::tempdir().unwrap();
        let env = program("env");
        let driver = dir.path().join("driver");
        let file = dir.path().join("file");
        fs::write(&file, "").unwrap();
        let dangling = dir.path().join("bin/driver");
        fs::create_dir(dangling.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("missing", &dangling).unwrap();
        for candidate in [file.join("driver"), dangling] {
            let script = format!("{} {} || true", env.display(), candidate.display());
            let trusted = accesses(&script, &AccessRecorder::new().delegate(driver.clone()));
            let tracked = accesses(&script, &AccessRecorder::new().track(driver.clone()));
            let probe = Access::Execute(candidate);
            assert!(!trusted.contains(&probe));
            assert!(tracked.contains(&delegated(probe)));
        }
    }

    #[test]
    fn reparented_direct_children_have_unknown_lineage() {
        let mut supervisor = Supervisor::new(
            UnixStream::pair().unwrap().0.into(),
            Delegates {
                track: true,
                ..Delegates::default()
            },
            Scope::Inputs,
        );
        let child = || {
            Command::new(program("cat"))
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        };
        let mut command = child();
        let mut other = child();
        let pid = command.id() as libc::pid_t;
        supervisor.command = Some((pid, Identity::open(pid).unwrap()));
        assert_eq!(supervisor.walk(pid), Some(false));
        // An orphan adopted by this process would have the same ppid.
        assert_eq!(supervisor.walk(other.id() as libc::pid_t), None);
        assert!(command.wait().unwrap().success());
        assert!(other.wait().unwrap().success());
    }

    #[test]
    fn tracked_inputs_distinguish_compiler_and_driver_directories() {
        let dir = tempfile::tempdir().unwrap();
        let compiler = dir.path().join("compiler");
        let driver = dir.path().join("driver");
        let mkdir = program("mkdir");
        let env = program("env");
        let script = format!(
            "{} {}; {} {} {}",
            mkdir.display(),
            compiler.display(),
            env.display(),
            mkdir.display(),
            driver.display()
        );
        let events = accesses(&script, &AccessRecorder::new().track(env));
        assert!(
            events.contains(&Access::CreateDirectory(compiler)),
            "{events:?}"
        );
        assert!(
            events.contains(&delegated(Access::CreateDirectory(driver))),
            "{events:?}"
        );
    }

    #[test]
    fn tracks_the_driver_and_its_descendants() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("input");
        fs::write(&file, "data").unwrap();
        let shell = dir.path().join("driver");
        std::os::unix::fs::symlink(program("sh"), &shell).unwrap();
        let cat = program("cat");
        let script = format!(
            "{} -c '{} {}; true'; read x < {}; true",
            shell.display(),
            cat.display(),
            file.display(),
            file.display(),
        );
        let recorder = AccessRecorder::new().track(shell.clone());
        let events = accesses(&script, &recorder);
        for event in [
            Access::Execute(shell),
            Access::Execute(cat),
            Access::Open(file.clone()),
        ] {
            assert!(events.contains(&delegated(event)), "{events:?}");
        }
        assert!(events.contains(&Access::Open(file)), "{events:?}");
    }

    #[test]
    fn only_absent_named_streams_are_probes() {
        use std::os::unix::net::UnixListener;
        let address = |name: &[u8]| {
            let family = (libc::AF_UNIX as libc::sa_family_t).to_ne_bytes();
            [family.as_slice(), name, &[0]].concat()
        };
        let dir = tempfile::tempdir().unwrap();
        let endpoint = dir.path().join("socket");
        let bytes = address(endpoint.as_os_str().as_encoded_bytes());
        assert_eq!(
            socket_access(&bytes),
            Access::MissingSocket(endpoint.clone())
        );
        // Use the actual endpoint when the platform's sockaddr can hold it.
        if bytes.len() <= size_of::<libc::sockaddr_un>() {
            let _service = UnixListener::bind(&endpoint).unwrap();
            assert_eq!(socket_access(&bytes), Access::Socket);
        }
        let mut internet = bytes.clone();
        internet[..2].copy_from_slice(&(libc::AF_INET as libc::sa_family_t).to_ne_bytes());
        for opaque in [
            vec![],
            address(b"relative"),
            address(b"\0abstract"),
            internet,
            bytes[..bytes.len() - 1].to_vec(),
        ] {
            assert_eq!(socket_access(&opaque), Access::Socket);
        }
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
    fn cancelled_notification_does_not_record_reused_task_memory() {
        // Leave execve alone so spawn can return a Child before the first
        // openat made by the dynamic loader or the shell.
        let filter = [
            statement(
                libc::BPF_LD | libc::BPF_W | libc::BPF_ABS,
                std::mem::offset_of!(libc::seccomp_data, nr) as u32,
            ),
            jump(libc::BPF_JEQ, libc::SYS_openat as u32, 0, 1),
            statement(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_USER_NOTIF),
            statement(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_ALLOW),
        ];
        let (ours, theirs) = UnixStream::pair().unwrap();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exec 3</dev/null"]);
        // SAFETY: the closure only uses system calls and stack storage.
        unsafe {
            command.pre_exec(move || {
                let flags = libc::SECCOMP_FILTER_FLAG_NEW_LISTENER | WAIT_KILLABLE;
                if let Ok(listener) = install(&filter, flags) {
                    send_listener(&theirs, listener);
                    libc::close(listener);
                }
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        drop(command);
        let Some(listener) = receive_listener(&ours) else {
            // No listener support in this sandbox.
            assert!(child.wait().unwrap().success());
            return;
        };
        let mut supervisor = Supervisor::new(listener, Delegates::default(), Scope::Inputs);
        // SAFETY: RECEIVE requires a zero-initialized notification buffer.
        let mut request: libc::seccomp_notif = unsafe { zeroed() };
        // SAFETY: request has the buffer type expected by RECEIVE.
        retry(|| unsafe { libc::ioctl(supervisor.listener.as_raw_fd(), RECEIVE, &mut request) })
            .unwrap();
        let decoded = supervisor.prepare(&request);
        assert!(decoded.is_some());
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(supervisor.valid(request.id), Some(false));
        supervisor.respond(&request, decoded).unwrap();
        assert_eq!(supervisor.accesses, Ok(Vec::new()));

        // Cancellation before decoding also invalidates a failed read.
        request.data.args[1] = 1;
        let decoded = supervisor.prepare(&request);
        assert!(decoded.is_none());
        supervisor.respond(&request, decoded).unwrap();
        assert_eq!(supervisor.accesses, Ok(Vec::new()));

        // Model the same numeric task now exposing a valid, different
        // argument. The old notification ID must still be discarded.
        request.pid = std::process::id();
        request.data.args[1] = c"/dev/null".as_ptr() as u64;
        request.data.args[2] = 0;
        let decoded = supervisor.prepare(&request);
        assert!(decoded.is_some());
        supervisor.respond(&request, decoded).unwrap();

        // An origin for a cancelled access must not consume the next
        // access index or leave a pending read for a subsequent chdir.
        supervisor.scope = Scope::Changes;
        supervisor.read_origins = Some(ReadOrigins::default());
        request.data.args[0] = libc::AT_FDCWD as u64;
        request.data.args[1] = c"input".as_ptr() as u64;
        let decoded = supervisor.prepare(&request).unwrap();
        assert_eq!(decoded.origin, InitialDirectory);
        supervisor.respond(&request, Some(decoded)).unwrap();
        let origins = supervisor.read_origins.take().unwrap();
        assert!(origins.values.is_empty());
        assert!(origins.pending.is_empty());

        supervisor.scope = Scope::Inputs;
        request.data.nr = libc::SYS_execve as c_int;
        request.data.args[0] = c"/bin/sh".as_ptr() as u64;
        supervisor.delegates.programs.push("/bin/sh".into());
        let decoded = supervisor.prepare(&request);
        supervisor.respond(&request, decoded).unwrap();
        assert!(!supervisor.had_delegate);
        assert!(supervisor.delegated.is_empty());
        assert_eq!(supervisor.accesses, Ok(Vec::new()));
    }

    #[test]
    fn interrupted_ioctl_is_retried() {
        let mut calls = 0;
        let result = retry(|| {
            calls += 1;
            if calls == 1 {
                // SAFETY: errno is writable thread-local storage on Linux.
                unsafe { *libc::__errno_location() = libc::EINTR };
                -1
            } else {
                0
            }
        });
        assert_eq!(result.unwrap(), 0);
        assert_eq!(calls, 2);
    }

    #[test]
    fn a_ring_ends_observation() {
        let listener = UnixStream::pair().unwrap().0.into();
        let mut supervisor = Supervisor::new(listener, Delegates::default(), Scope::Inputs);
        // SAFETY: all members are integers.
        let mut request: libc::seccomp_notif = unsafe { zeroed() };
        request.data.arch = NATIVE_ARCH;
        request.data.nr = libc::SYS_io_uring_setup as c_int;
        let decoded = supervisor.prepare(&request);
        supervisor.record(&request, decoded);
        assert_eq!(supervisor.accesses, Err(Unavailable::IoUring));
        // Even after recording has stopped we must attempt every reply.
        // A socket cannot accept SEND, and this is not a cancellation.
        let decoded = supervisor.prepare(&request);
        assert!(supervisor.respond(&request, decoded).is_err());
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
