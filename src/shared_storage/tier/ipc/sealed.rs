//! Linux-only v1 snapshot pack handoff. The existing connection negotiates
//! support. Each transaction has its own connected return address so that
//! late replies, including descriptors, cannot cross request boundaries.
//! Never install a provider inode in Cargo's store.
use std::fs::File;
use std::io::{self, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, RawFd};
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, ensure};
use serde::{Deserialize, Serialize};

use super::super::packs::{MAX_BYTES, MAX_MEMBERS, Member, Ranges};
use super::{Client, ContentHash, launch, remaining};
use crate::CargoResult;

#[derive(Serialize)]
struct Request<'a> {
    repository: &'a str,
    pack: ContentHash,
    size: u64,
    missing: &'a [Member],
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Status {
    Missing,
    Present,
    Stored,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Response {
    repository: String,
    pack: ContentHash,
    size: u64,
    status: Status,
}

enum Outcome {
    Fallback,
    Stored,
    Received(Ranges),
}

const SEALS: libc::c_int =
    libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;

fn check(file: &File, size: u64) -> CargoResult<()> {
    // SAFETY: fcntl operates on the borrowed descriptor and returns an integer.
    let seals = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GET_SEALS) };
    ensure!(
        seals >= 0 && seals & SEALS == SEALS,
        "unsealed storage pack"
    );
    // Check size after seals. No outstanding shared writable mapping is
    // compatible with F_SEAL_WRITE, unlike F_SEAL_FUTURE_WRITE.
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 0 && meta.len() == size && size <= MAX_BYTES,
        "invalid sealed storage pack"
    );
    Ok(())
}

fn upload(bytes: &[u8]) -> CargoResult<File> {
    // SAFETY: the name is NUL terminated. On success the kernel transfers
    // ownership of a fresh descriptor, which we immediately wrap in File.
    let mut file = unsafe {
        let fd = libc::memfd_create(
            c"cargo-snapshot".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        );
        if fd < 0 {
            return Err(io::Error::last_os_error().into());
        }
        File::from_raw_fd(fd)
    };
    file.write_all(bytes)?;
    // SAFETY: the descriptor is open, and F_ADD_SEALS takes an integer.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, SEALS) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    check(&file, bytes.len() as u64)?;
    Ok(file)
}

// Use a word-aligned buffer for cmsghdr and one descriptor. The receive
// length excludes trailing alignment padding, which could fit a second FD.
type Control = [usize; 4];

fn send(socket: &UnixDatagram, bytes: &[u8], file: &File) -> io::Result<()> {
    let mut data = libc::iovec {
        iov_base: bytes.as_ptr().cast_mut().cast(),
        iov_len: bytes.len(),
    };
    let mut control: Control = [0; 4];
    // SAFETY: the connected socket needs no destination address. sendmsg
    // reads only the live data, control buffer and descriptor below.
    let written = unsafe {
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &raw mut data;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = libc::CMSG_SPACE(size_of::<RawFd>() as _) as _;
        assert!(message.msg_controllen as usize <= size_of::<Control>());
        let header = libc::CMSG_FIRSTHDR(&message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as _) as _;
        libc::CMSG_DATA(header)
            .cast::<RawFd>()
            .write_unaligned(file.as_raw_fd());
        libc::sendmsg(socket.as_raw_fd(), &message, libc::MSG_NOSIGNAL)
    };
    if written < 0 {
        return Err(io::Error::last_os_error());
    }
    if written as usize != bytes.len() {
        return Err(io::ErrorKind::WriteZero.into());
    }
    Ok(())
}

fn receive(socket: &UnixDatagram, bytes: &mut [u8]) -> io::Result<(usize, Option<File>)> {
    let mut data = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    let mut control: Control = [0; 4];
    // SAFETY: the kernel writes at most the advertised capacity into the
    // live buffers. With CMSG_LEN rather than CMSG_SPACE there is room for
    // exactly one descriptor. Own it before rejecting truncated messages.
    unsafe {
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &raw mut data;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        let len = libc::CMSG_LEN(size_of::<RawFd>() as _) as usize;
        assert!(len <= size_of::<Control>());
        message.msg_controllen = len as _;
        let received = libc::recvmsg(socket.as_raw_fd(), &mut message, libc::MSG_CMSG_CLOEXEC);
        if received < 0 {
            return Err(io::Error::last_os_error());
        }
        let header = libc::CMSG_FIRSTHDR(&message);
        let file = if header.is_null() {
            None
        } else {
            if (*header).cmsg_level != libc::SOL_SOCKET
                || (*header).cmsg_type != libc::SCM_RIGHTS
                || (*header).cmsg_len as usize != len
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let fd = libc::CMSG_DATA(header).cast::<RawFd>().read_unaligned();
            Some(File::from_raw_fd(fd))
        };
        if message.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok((received as usize, file))
    }
}

fn live(cancel: Option<&AtomicBool>) -> io::Result<()> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(())
}

impl Request<'_> {
    fn exchange(
        &self,
        endpoint: &Path,
        limit: usize,
        upload: Option<&File>,
        deadline: Instant,
        cancel: Option<&AtomicBool>,
    ) -> CargoResult<Outcome> {
        let body = serde_json::to_vec(self)?;
        if body.len() > limit {
            return Ok(Outcome::Fallback);
        }
        let mut address = endpoint.as_os_str().to_owned();
        address.push(".packs");
        let address = Path::new(&address);
        launch::check_existing(address)?;
        let socket =
            UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(rand::random::<[u8; 24]>())?)?;
        socket.connect(address)?;
        live(cancel)?;
        socket.set_write_timeout(Some(remaining(deadline)?))?;
        if let Some(file) = upload {
            send(&socket, &body, file)?;
        } else {
            ensure!(socket.send(&body)? == body.len(), "short storage request");
        }
        let mut frame = vec![0; limit];
        let (length, file) = loop {
            live(cancel)?;
            let left = remaining(deadline)?;
            let interval = if cancel.is_some() {
                left.min(Duration::from_millis(10))
            } else {
                left
            };
            socket.set_read_timeout(Some(interval))?;
            match receive(&socket, &mut frame) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                other => break other?,
            }
        };
        remaining(deadline)?;
        live(cancel)?;
        let reply: Response = serde_json::from_slice(&frame[..length])?;
        ensure!(
            reply.repository == self.repository && reply.pack == self.pack,
            "sealed pack repository or digest mismatch"
        );
        if upload.is_none() && reply.status == Status::Missing && reply.size == 0 && file.is_none()
        {
            // A missing side-channel copy may still exist in v1 staging.
            return Ok(Outcome::Fallback);
        }
        if self.missing.is_empty() {
            ensure!(
                reply.status == Status::Stored && reply.size == self.size && file.is_none(),
                "invalid sealed storage acknowledgement"
            );
            return Ok(Outcome::Stored);
        }
        let size = self.missing.iter().map(|m| m.size).sum::<u64>();
        ensure!(
            reply.status == Status::Present && size <= self.size && reply.size == size,
            "invalid sealed storage response"
        );
        let file = file.context("missing sealed storage descriptor")?;
        check(&file, size)?;
        let mut bytes = vec![0; size as usize];
        // A provider can seek its copy of the open file description.
        // Positional reads are independent of that shared offset.
        file.read_exact_at(&mut bytes, 0)?;
        remaining(deadline)?;
        Ok(Outcome::Received(Ranges {
            bytes,
            received: size,
        }))
    }
}

impl Client {
    pub(in crate::shared_storage::tier) fn with_sealed_packs(mut self, enabled: bool) -> Self {
        self.sealed_packs = enabled;
        self
    }

    pub(super) fn read_selected(
        &mut self,
        hash: ContentHash,
        size: u64,
        members: &[Member],
        cancelled: &AtomicBool,
    ) -> CargoResult<Option<Ranges>> {
        if !self.sealed_packs {
            return Ok(None);
        }
        ensure!(
            !members.is_empty() && members.len() <= MAX_MEMBERS && size <= MAX_BYTES,
            "invalid pack selection"
        );
        let deadline = Instant::now() + self.timeout;
        match self.pack_request(hash, size, members, None, deadline, Some(cancelled))? {
            Outcome::Received(data) => Ok(Some(data)),
            Outcome::Fallback => Ok(None),
            Outcome::Stored => anyhow::bail!("unexpected sealed storage acknowledgement"),
        }
    }

    pub(super) fn acknowledge_pack(&mut self, hash: ContentHash, size: u64) -> CargoResult<bool> {
        if !self.sealed_packs || size > MAX_BYTES {
            return Ok(false);
        }
        let deadline = Instant::now() + self.timeout;
        Ok(matches!(
            self.pack_request(hash, size, &[], None, deadline, None)?,
            Outcome::Stored
        ))
    }

    pub(super) fn write_pack(
        &mut self,
        hash: ContentHash,
        bytes: &[u8],
        deadline: Instant,
    ) -> CargoResult<bool> {
        if !self.sealed_packs || bytes.len() as u64 > MAX_BYTES {
            return Ok(false);
        }
        let session = &self.connect(deadline)?.session;
        if !session.sealed_packs {
            return Ok(false);
        }
        ensure!(
            session.writable() && ContentHash::of_bytes(bytes) == hash,
            "invalid sealed pack upload"
        );
        let file = upload(bytes)?;
        Ok(matches!(
            self.pack_request(hash, bytes.len() as u64, &[], Some(&file), deadline, None)?,
            Outcome::Stored
        ))
    }

    fn pack_request(
        &mut self,
        pack: ContentHash,
        size: u64,
        missing: &[Member],
        upload: Option<&File>,
        deadline: Instant,
        cancel: Option<&AtomicBool>,
    ) -> CargoResult<Outcome> {
        let endpoint = self.endpoint.clone();
        for attempt in 0..2 {
            live(cancel)?;
            let session = &self.connect(deadline)?.session;
            if !session.sealed_packs {
                return Ok(Outcome::Fallback);
            }
            ensure!(
                !missing.is_empty() || session.writable(),
                "read-only storage service"
            );
            let request = Request {
                repository: &session.repository,
                pack,
                size,
                missing,
            };
            match request.exchange(&endpoint, session.frame, upload, deadline, cancel) {
                Ok(data) => {
                    self.failures = 0;
                    return Ok(data);
                }
                Err(error) => {
                    self.connection = None;
                    self.failures += 1;
                    // A lost immutable put is idempotent. Renegotiate and
                    // recheck the original repository before one retry.
                    if attempt == 1 || !super::super::retryable(&error) {
                        return Err(error);
                    }
                    remaining(deadline)?;
                }
            }
        }
        unreachable!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn handoff_is_immutable_independent_of_offset_and_close_on_exec() -> CargoResult<()> {
        let (sender, receiver) = UnixDatagram::pair()?;
        let mut provider = upload(b"data")?;
        send(&sender, b"ok", &provider)?;
        let mut frame = [0; 2];
        let (length, file) = receive(&receiver, &mut frame)?;
        assert_eq!(length, 2);
        assert_eq!(&frame, b"ok");
        let file = file.unwrap();
        check(&file, 4)?;
        assert!(check(&file, 5).is_err());
        assert!(check(&tempfile::tempfile()?, 0).is_err());
        // SAFETY: F_GETFD reads flags from a live descriptor.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0);
        assert!(provider.write_all(b"!").is_err());
        assert!(provider.write_at(b"bad", 0).is_err());
        assert!(provider.set_len(0).is_err());
        let mut bytes = [0; 4];
        file.read_exact_at(&mut bytes, 0)?;
        assert_eq!(&bytes, b"data");
        send(&sender, b"oversized", &provider)?;
        assert!(receive(&receiver, &mut frame).is_err());
        Ok(())
    }

    #[test]
    fn named_selection_checks_seals_reply_identity_and_cancellation() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700))?;
        let pack = ContentHash::of_bytes(b"abcd");
        let selected = [Member {
            hash: ContentHash::of_bytes(b"bc"),
            offset: 1,
            size: 2,
        }];
        let request = Request {
            repository: "one",
            pack,
            size: 4,
            missing: &selected,
        };
        let cancelled = AtomicBool::new(false);
        for (i, fault) in [
            "valid",
            "unsealed",
            "wrong repository",
            "wrong length",
            "cancel",
        ]
        .into_iter()
        .enumerate()
        {
            let endpoint = tmp.path().join(format!("ipc{i}"));
            let peer = UnixDatagram::bind(tmp.path().join(format!("ipc{i}.packs")))?;
            peer.set_read_timeout(Some(Duration::from_secs(2)))?;
            std::thread::scope(|scope| -> CargoResult<()> {
                let server = scope.spawn(|| -> CargoResult<()> {
                    let mut data = [0; 1024];
                    let (length, address) = peer.recv_from(&mut data)?;
                    assert_eq!(&data[..length], &serde_json::to_vec(&request)?);
                    if fault == "cancel" {
                        cancelled.store(true, Ordering::Relaxed);
                        return Ok(());
                    }
                    let response = serde_json::json!({
                        "repository": if fault == "wrong repository" { "two" } else { "one" },
                        "pack": pack, "status": "present", "size": if fault == "wrong length" { 3 } else { 2 }
                    });
                    let response = serde_json::to_vec(&response)?;
                    let file = if fault == "unsealed" {
                        let mut file = tempfile::tempfile()?;
                        file.write_all(b"bc")?;
                        file
                    } else {
                        upload(b"bc")?
                    };
                    peer.connect_addr(&address)?;
                    send(&peer, &response, &file)?;
                    Ok(())
                });
                let result = request.exchange(
                    &endpoint,
                    1024,
                    None,
                    Instant::now() + Duration::from_secs(2),
                    Some(&cancelled),
                );
                server.join().unwrap()?;
                match fault {
                    "valid" => {
                        let Outcome::Received(data) = result? else {
                            panic!("missing payload")
                        };
                        assert_eq!(data.bytes, b"bc");
                    }
                    "cancel" => assert_eq!(
                        result.err().unwrap().downcast::<io::Error>()?.kind(),
                        io::ErrorKind::Interrupted
                    ),
                    _ => assert!(result.is_err()),
                }
                Ok(())
            })?;
        }
        Ok(())
    }
}
