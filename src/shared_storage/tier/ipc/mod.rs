//! Local, single-flight transport. A lost response invalidates the whole
//! connection, including its negotiated capabilities and any pending frame.

#[cfg(target_os = "linux")]
mod launch;
#[cfg(target_os = "linux")]
mod sealed;
#[cfg(target_os = "linux")]
pub(super) use launch::{check_existing, prepare};

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure};
use curl::easy::{Easy2, Handler, HttpVersion, List, WriteError};
use curl::multi::Multi;
use tempfile::TempDir;

use super::protocol::{self, FILE, Key, Operation, Reply, Session};
use super::{
    Blob, ContentHash, Fetch, LookupKey, Payload, PrefetchStop, Publication, Root, ServiceError,
    Tier,
};
use crate::CargoResult;
use crate::shared_storage::read_limited;
use crate::shared_storage::store::MAX_INDEX;

pub(super) const DEFAULT_TIMEOUT: Duration = Duration::from_millis(200);
const MAX_FAILURES: usize = 3;

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(io::Error::from(io::ErrorKind::TimedOut).into());
    }
    Ok(left)
}

/// One HTTP handle per worker. The Unix socket is the only possible route.
/// Leave connection reuse, partial reads and HTTP framing to libcurl.
struct Connection {
    http: Http,
    session: Session,
}

type Cancel<'a> = Option<&'a dyn Fn() -> Option<PrefetchStop>>;

fn check(cancel: Cancel<'_>) -> CargoResult<()> {
    if let Some(reason) = cancel.and_then(|stop| stop()) {
        return Err(reason.into());
    }
    Ok(())
}

#[derive(Default)]
struct Frame {
    limit: usize,
    bytes: Vec<u8>,
}

impl Handler for Frame {
    fn write(&mut self, chunk: &[u8]) -> Result<usize, WriteError> {
        if chunk.len() > self.limit - self.bytes.len() {
            return Ok(0);
        }
        self.bytes.extend_from_slice(chunk);
        Ok(chunk.len())
    }
}

struct Http {
    pool: Multi,
    easy: Option<Easy2<Frame>>,
}

fn exchange(
    transport: &mut Http,
    call: protocol::Call,
    limit: usize,
    deadline: Instant,
    cancel: Cancel<'_>,
) -> CargoResult<Vec<u8>> {
    let mut http = transport.easy.take().expect("idle storage connection");
    let left = remaining(deadline)?;
    // libcurl interprets zero milliseconds as no timeout.
    let timeout = left.max(Duration::from_millis(1));
    let mut headers = List::new();
    headers.append("Content-Type: application/proto")?;
    headers.append("Connect-Protocol-Version: 1")?;
    headers.append(&format!("Connect-Timeout-Ms: {}", timeout.as_millis()))?;
    headers.append("Expect:")?;
    http.http_headers(headers)?;
    http.url(&format!(
        "http://localhost/{}/{}",
        protocol::SERVICE,
        call.method
    ))?;
    http.timeout(timeout)?;
    http.post_fields_copy(&call.body)?;

    http.get_mut().limit = limit;
    let pool = &transport.pool;
    let handle = pool.add2(http)?;
    while pool.perform()? != 0 {
        check(cancel)?;
        let left = remaining(deadline)?;
        // The easy progress callback can sleep for a second on an idle
        // socket. Only speculative reads need periodic wakeups.
        let wait = if cancel.is_some() {
            left.min(Duration::from_millis(10))
        } else {
            left
        };
        pool.wait(&mut [], wait.max(Duration::from_millis(1)))?;
        check(cancel)?;
    }
    let mut outcome = None;
    pool.messages(|msg| outcome = msg.result_for2(&handle));
    if let Err(err) = outcome.ok_or_else(|| io::Error::other("missing storage response"))? {
        if err.is_operation_timedout() {
            return Err(io::Error::from(io::ErrorKind::TimedOut).into());
        }
        if err.is_partial_file() {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        if err.is_got_nothing() || err.is_recv_error() || err.is_send_error() {
            return Err(io::Error::from(io::ErrorKind::ConnectionReset).into());
        }
        if err.is_couldnt_connect() {
            return Err(io::Error::from(io::ErrorKind::ConnectionRefused).into());
        }
        return Err(err.into());
    }
    let mut http = pool.remove2(handle)?;
    remaining(deadline)?;
    // Connect errors may include private paths. Discard their bodies.
    match http.response_code()? {
        200 => {}
        408 | 504 => return Err(io::Error::from(io::ErrorKind::TimedOut).into()),
        429 | 502 | 503 => return Err(io::Error::from(io::ErrorKind::WouldBlock).into()),
        400..=499 => return Err(ServiceError::Rejected.into()),
        _ => return Err(io::Error::other("storage service unavailable").into()),
    }
    ensure!(
        http.content_type()?
            .is_some_and(|ty| ty.eq_ignore_ascii_case("application/proto")),
        "unsuccessful storage RPC"
    );
    let bytes = std::mem::take(&mut http.get_mut().bytes);
    transport.easy = Some(http);
    Ok(bytes)
}

impl Connection {
    #[cfg(target_os = "linux")]
    fn connect(endpoint: &Path, deadline: Instant) -> CargoResult<Self> {
        Self::connect_for(endpoint, deadline, None)
    }

    fn connect_for(endpoint: &Path, deadline: Instant, cancel: Cancel<'_>) -> CargoResult<Self> {
        let mut http = Easy2::new(Frame::default());
        http.proxy("")?;
        http.unix_socket_path(Some(endpoint))?;
        http.http_version(HttpVersion::V11)?;
        let mut http = Http {
            pool: Multi::new(),
            easy: Some(http),
        };
        let frame = exchange(
            &mut http,
            protocol::initialize(),
            protocol::MAX_FRAME,
            deadline,
            cancel,
        )?;
        let session = protocol::negotiated(&frame)?;
        Ok(Self { http, session })
    }

    fn request(
        &mut self,
        key: &Key,
        op: Operation<'_>,
        dir: &Path,
        deadline: Instant,
        cancel: Cancel<'_>,
    ) -> CargoResult<Reply> {
        let request = self.session.request(key, op, dir)?;
        let frame = exchange(
            &mut self.http,
            request,
            self.session.frame,
            deadline,
            cancel,
        )?;
        self.session.reply(key, op, &frame)
    }
}

pub(super) struct Client {
    endpoint: PathBuf,
    staging: PathBuf,
    command: Option<Command>,
    connection: Option<Connection>,
    repository: Option<String>,
    timeout: Duration,
    failures: usize,
    prefetch_timeouts: usize,
    #[cfg(target_os = "linux")]
    sealed_packs: bool,
}

impl Client {
    pub(super) fn new(
        endpoint: PathBuf,
        staging: PathBuf,
        command: Option<Command>,
        timeout: Duration,
    ) -> Self {
        Self {
            endpoint,
            staging,
            command,
            connection: None,
            repository: None,
            timeout,
            failures: 0,
            prefetch_timeouts: 0,
            #[cfg(target_os = "linux")]
            sealed_packs: false,
        }
    }

    fn connect(&mut self, deadline: Instant) -> CargoResult<&mut Connection> {
        self.connect_for(deadline, None)
    }

    /// The same worker serves single-key source lookups and publications.
    /// A short foreground budget must never consume publisher retries.
    fn failed(&mut self, error: &anyhow::Error) {
        match error.downcast_ref::<PrefetchStop>() {
            Some(PrefetchStop::Cancelled) => {}
            Some(PrefetchStop::Deadline) => self.prefetch_timeouts += 1,
            None => self.failures += 1,
        }
    }

    fn connect_for(
        &mut self,
        deadline: Instant,
        cancel: Cancel<'_>,
    ) -> CargoResult<&mut Connection> {
        check(cancel)?;
        ensure!(self.failures < MAX_FAILURES, ServiceError::Exhausted);
        ensure!(
            cancel.is_none() || self.prefetch_timeouts < MAX_FAILURES,
            ServiceError::Exhausted
        );
        if self.connection.is_none() {
            let conn = match self.command.take() {
                #[cfg(target_os = "linux")]
                Some(command) => {
                    launch::connect(&self.endpoint, command, deadline).inspect_err(|_| {
                        self.failures = MAX_FAILURES;
                        tracing::debug!("storage service startup unavailable");
                    })?
                }
                _ => Connection::connect_for(&self.endpoint, deadline, cancel)
                    .inspect_err(|error| self.failed(error))?,
            };
            if let Some(id) = &self.repository {
                if &conn.session.repository != id {
                    self.failures += 1;
                    bail!("storage repository changed");
                }
            } else {
                self.repository = Some(conn.session.repository.clone());
            }
            self.connection = Some(conn);
        }
        Ok(self.connection.as_mut().unwrap())
    }

    fn download(&mut self, blob: Blob, into: &mut File, cancel: Cancel<'_>) -> CargoResult<Fetch> {
        let deadline = Instant::now() + self.timeout;
        let Some(download) = self.get_item(blob.into(), deadline, cancel)? else {
            return Ok(Fetch::Missing);
        };
        stream_checked(
            blob,
            &download.dir.path().join(FILE),
            into,
            Some(download.size),
            &|| {
                if cancel.and_then(|stop| stop()).is_some() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                remaining(deadline).map(|_| ())
            },
        )?;
        Ok(Fetch::Verified(download.size))
    }

    fn index(&mut self, key: LookupKey, cancel: Cancel<'_>) -> CargoResult<Option<Root>> {
        let deadline = Instant::now() + self.timeout;
        let Some(download) = self.get_item(Key::Index(key.to_string()), deadline, cancel)? else {
            return Ok(None);
        };
        check(cancel)?;
        let bytes = read_limited(&download.dir.path().join(FILE), MAX_INDEX)?;
        ensure!(bytes.len() as u64 == download.size, "storage index changed");
        let Some(token) = download.token else {
            bail!("missing storage index token")
        };
        remaining(deadline)?;
        Ok(Some(Root { bytes, token }))
    }

    fn stage(&self) -> CargoResult<TempDir> {
        Ok(tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&self.staging)?)
    }

    fn stage_upload(
        &self,
        blob: Blob,
        source: Payload<'_>,
        deadline: Instant,
    ) -> CargoResult<(TempDir, Instant)> {
        let dir = self.stage()?;
        let path = dir.path().join(FILE);
        let mut file = File::create_new(&path)?;
        match source {
            Payload::Path(source) => stream(blob, source, &mut file, None, deadline)?,
            Payload::Stream(source, check) => stream_checked(blob, source, &mut file, None, check)?,
            #[cfg(target_os = "linux")]
            Payload::Bytes(bytes) => {
                ensure!(
                    bytes.len() as u64 <= blob.limit()
                        && ContentHash::of_bytes(bytes) == blob.hash(),
                    "invalid storage payload"
                );
                file.write_all(bytes)?;
            }
        }
        drop(file);
        // Cold local reads used to happen during verification, before
        // the service operation started. Keep them under the publication
        // budget without charging the request.
        let deadline = if let Payload::Stream(_, check) = source {
            check()?;
            Instant::now() + self.timeout
        } else {
            deadline
        };
        Ok((dir, deadline))
    }

    fn send(
        &mut self,
        key: &Key,
        op: Operation<'_>,
        dir: &TempDir,
        deadline: Instant,
        cancel: Cancel<'_>,
    ) -> CargoResult<Reply> {
        let connection = self.connect_for(deadline, cancel)?;
        check(cancel)?;
        let result = connection.request(key, op, dir.path(), deadline, cancel);
        if let Err(error) = &result {
            self.connection = None;
            self.failed(error);
        } else {
            // Count consecutive failures, including failed handshakes. A
            // successful handshake alone does not demonstrate recovery.
            self.failures = 0;
            if cancel.is_some() {
                self.prefetch_timeouts = 0;
            }
        }
        result
    }

    fn get_item(
        &mut self,
        key: Key,
        deadline: Instant,
        cancel: Cancel<'_>,
    ) -> CargoResult<Option<Download>> {
        let mut dir = self.stage()?;
        let reply = match self.send(&key, Operation::Get, &dir, deadline, cancel) {
            // An idle connection may have been closed by the peer. Reconnect
            // once using a fresh directory and the original deadline.
            Err(error)
                if error.downcast_ref::<io::Error>().is_some_and(|err| {
                    matches!(
                        err.kind(),
                        io::ErrorKind::BrokenPipe
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::UnexpectedEof
                    )
                }) =>
            {
                check(cancel)?;
                remaining(deadline)?;
                dir = self.stage()?;
                self.send(&key, Operation::Get, &dir, deadline, cancel)?
            }
            result => result?,
        };
        let path = dir.path().join(FILE);
        match reply {
            Reply::Missing => {
                ensure!(
                    fs::read_dir(dir.path())?.next().is_none(),
                    "unexpected data for missing item"
                );
                Ok(None)
            }
            Reply::Present { size, token } => {
                let meta = path.symlink_metadata()?;
                ensure!(
                    meta.is_file() && meta.len() == size && meta.nlink() == 1,
                    "invalid staged storage item"
                );
                ensure!(
                    fs::read_dir(dir.path())?.take(2).count() == 1,
                    "unexpected staging contents"
                );
                Ok(Some(Download { dir, size, token }))
            }
            _ => bail!("unexpected storage response"),
        }
    }
}

struct Download {
    dir: TempDir,
    size: u64,
    token: Option<String>,
}

/// These files were just written. In particular, copy_file_range can force
/// synchronous writeback per object on ZFS. Keep the provider's writable
/// inode separate from the store, including on a shared mount.
fn stream(
    blob: Blob,
    source: &Path,
    into: &mut File,
    expected: Option<u64>,
    deadline: Instant,
) -> CargoResult<()> {
    stream_checked(blob, source, into, expected, &|| {
        remaining(deadline).map(|_| ())
    })
}

pub(super) fn stream_checked(
    blob: Blob,
    source: &Path,
    into: &mut impl Write,
    expected: Option<u64>,
    check: &dyn Fn() -> io::Result<()>,
) -> CargoResult<()> {
    let mut source = super::regular_file(source, blob.limit())?;
    let size = source.metadata()?.len();
    ensure!(
        size <= blob.limit() && expected.is_none_or(|n| n == size),
        "storage item changed"
    );
    let mut buffer = vec![0; size.clamp(1, 128 * 1024) as usize];
    let mut hash = blake3::Hasher::new();
    let mut left = size;
    while left != 0 {
        check()?;
        let len = left.min(buffer.len() as u64) as usize;
        source.read_exact(&mut buffer[..len])?;
        hash.update(&buffer[..len]);
        into.write_all(&buffer[..len])?;
        left -= len as u64;
    }
    ensure!(
        source.read(&mut [0])? == 0 && ContentHash::from_blake3(hash.finalize()) == blob.hash(),
        "invalid storage object {}",
        blob.hash()
    );
    check()?;
    Ok(())
}

impl From<Blob> for Key {
    fn from(blob: Blob) -> Self {
        match blob {
            Blob::Object(hash) => Self::Object(hash.to_string()),
            Blob::Manifest(hash) => Self::Manifest(hash.to_string()),
        }
    }
}

impl Tier for Client {
    fn prefers_local_sources(&self) -> bool {
        true
    }

    fn supports_optimistic_create(&self) -> bool {
        true
    }

    fn fork(&self) -> Option<super::OpenTier> {
        let repository = self.repository.clone()?;
        let endpoint = self.endpoint.clone();
        let staging = self.staging.clone();
        let timeout = self.timeout;
        #[cfg(target_os = "linux")]
        let sealed_packs = self.sealed_packs;
        Some(Box::new(move || {
            let mut client = Self::new(endpoint, staging, None, timeout);
            client.repository = Some(repository);
            #[cfg(target_os = "linux")]
            {
                client.sealed_packs = sealed_packs;
            }
            Box::new(client)
        }))
    }

    fn repository(&mut self) -> CargoResult<Option<ContentHash>> {
        let session = &self.connect(Instant::now() + self.timeout)?.session;
        Ok(session
            .writable()
            .then(|| ContentHash::of_bytes(session.repository.as_bytes())))
    }

    fn get(&mut self, blob: Blob, into: &mut File) -> CargoResult<Fetch> {
        self.download(blob, into, None)
    }

    fn prefetch_blob(
        &mut self,
        blob: Blob,
        into: &mut File,
        stop: &dyn Fn() -> Option<PrefetchStop>,
    ) -> CargoResult<Fetch> {
        self.download(blob, into, Some(stop))
    }

    #[cfg(target_os = "linux")]
    fn get_bytes(
        &mut self,
        blob: Blob,
        limit: u64,
        _staging: &Path,
    ) -> CargoResult<Option<Vec<u8>>> {
        let deadline = Instant::now() + self.timeout;
        let Some(download) = self.get_item(blob.into(), deadline, None)? else {
            return Ok(None);
        };
        ensure!(download.size <= limit, "oversized storage item");
        let bytes = read_limited(&download.dir.path().join(FILE), download.size)?;
        ensure!(bytes.len() as u64 == download.size, "storage item changed");
        remaining(deadline)?;
        Ok(Some(bytes))
    }

    #[cfg(target_os = "linux")]
    fn selected_pack(
        &mut self,
        hash: ContentHash,
        size: u64,
        members: &[super::packs::Member],
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> CargoResult<Option<super::packs::Ranges>> {
        self.read_selected(hash, size, members, cancelled)
    }

    #[cfg(target_os = "linux")]
    fn get_ranges(
        &mut self,
        blob: Blob,
        size: u64,
        ranges: &[std::ops::Range<usize>],
        _staging: &Path,
    ) -> CargoResult<Option<super::packs::Ranges>> {
        // A v1 service stages the whole pack. Only copy the requested
        // ranges into Cargo, and account for the full provider transfer.
        let deadline = Instant::now() + self.timeout;
        let Some(download) = self.get_item(blob.into(), deadline, None)? else {
            return Ok(None);
        };
        ensure!(download.size == size, "invalid virtual snapshot pack size");
        let file = super::regular_file(&download.dir.path().join(FILE), size)?;
        let data = super::packs::read_ranges(&file, size, ranges, size)?;
        remaining(deadline)?;
        Ok(Some(data))
    }

    #[cfg(target_os = "linux")]
    fn pack_stored(&mut self, hash: ContentHash, size: u64) -> CargoResult<bool> {
        self.acknowledge_pack(hash, size)
    }

    fn verifies_object_on_put(&self) -> bool {
        // stream checks the regular file, length, EOF and digest while
        // copying to a private directory, before send can expose it.
        true
    }

    fn put(&mut self, blob: Blob, source: Payload<'_>) -> CargoResult<()> {
        let deadline = Instant::now() + self.timeout;
        #[cfg(target_os = "linux")]
        if let (Blob::Object(hash), Payload::Bytes(bytes)) = (blob, &source)
            && self.write_pack(hash, bytes, deadline)?
        {
            return Ok(());
        }
        let (dir, deadline) = self.stage_upload(blob, source, deadline)?;
        let reply = self.send(&blob.into(), Operation::Put, &dir, deadline, None)?;
        ensure!(reply == Reply::Stored, "immutable storage write failed");
        Ok(())
    }

    fn read(&mut self, key: LookupKey) -> CargoResult<Option<Root>> {
        self.index(key, None)
    }

    fn prefetch_index(
        &mut self,
        key: LookupKey,
        stop: &dyn Fn() -> Option<PrefetchStop>,
    ) -> CargoResult<Option<Root>> {
        self.index(key, Some(stop))
    }

    fn replace(
        &mut self,
        key: LookupKey,
        expected: Option<&str>,
        bytes: &[u8],
    ) -> CargoResult<Publication> {
        let deadline = Instant::now() + self.timeout;
        let dir = self.stage()?;
        File::create_new(dir.path().join(FILE))?.write_all(bytes)?;
        let result = self.send(
            &Key::Index(key.to_string()),
            Operation::PutIf(expected),
            &dir,
            deadline,
            None,
        );
        match result {
            Ok(Reply::Stored) => Ok(Publication::Committed),
            Ok(Reply::Conflict) => Ok(Publication::Conflict),
            Ok(_) => bail!("unexpected conditional storage response"),
            // A transport error is not an index conflict. The publisher
            // restarts the intent and rereads the root after a lost reply.
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    use prost::Message as _;
    use std::io::{BufRead as _, BufReader};
    use std::os::unix::net::{UnixListener, UnixStream};

    fn receive(
        listener: &UnixListener,
        timeout: Duration,
        method: &str,
    ) -> CargoResult<UnixStream> {
        let deadline = Instant::now() + timeout;
        let peer = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    remaining(deadline)?;
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(err) => return Err(err.into()),
            }
        };
        // Some platforms inherit the listener's nonblocking flag.
        peer.set_nonblocking(false)?;
        peer.set_read_timeout(Some(timeout))?;
        let mut reader = BufReader::new(&peer);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        assert!(line.contains(&format!("/{method} HTTP/1.1")));
        let mut len = None;
        loop {
            line.clear();
            ensure!(reader.read_line(&mut line)? > 0, "truncated request");
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = Some(value.trim().parse::<usize>()?);
            }
        }
        reader.read_exact(&mut vec![0; len.unwrap()])?;
        Ok(peer)
    }

    fn respond(mut peer: UnixStream, bytes: &[u8]) -> CargoResult<()> {
        write!(
            peer,
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/proto\r\nContent-Length: {}\r\n\r\n",
            bytes.len()
        )?;
        peer.write_all(bytes)?;
        Ok(())
    }

    pub(in super::super) fn interrupt_get(
        retire: impl FnOnce() + Send,
        read: impl FnOnce(&mut dyn Tier) -> CargoResult<()>,
    ) -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let endpoint = tmp.path().join("socket");
        let staging = tmp.path().join("staging");
        fs::create_dir(&staging)?;
        let listener = UnixListener::bind(&endpoint)?;
        listener.set_nonblocking(true)?;
        let timeout = Duration::from_secs(10);
        let mut client = Client::new(endpoint, staging.clone(), None, timeout);
        std::thread::scope(|scope| -> CargoResult<()> {
            let server = scope.spawn(|| -> CargoResult<()> {
                let caps = receive(&listener, timeout, "GetCapabilities")?;
                respond(caps, &protocol::capabilities().encode_to_vec())?;
                let mut peer = receive(&listener, timeout, "Get")?;
                retire();
                assert_eq!(peer.read(&mut [0])?, 0);
                Ok(())
            });
            let error = read(&mut client).unwrap_err();
            server.join().unwrap()?;
            assert_eq!(
                error.downcast_ref(),
                Some(&PrefetchStop::Cancelled),
                "{error}"
            );
            assert_eq!(client.failures, 0);
            assert_eq!(client.prefetch_timeouts, 0);
            assert!(client.connection.is_none());
            assert_eq!(fs::read_dir(staging)?.count(), 0);
            Ok(())
        })
    }

    #[test]
    fn cancelled_prefetch_disconnects_without_spending_retries() -> CargoResult<()> {
        interrupt_prefetches(PrefetchStop::Cancelled)
    }

    #[test]
    fn stalled_prefetches_exhaust_only_the_read_budget() -> CargoResult<()> {
        interrupt_prefetches(PrefetchStop::Deadline)
    }

    fn interrupt_prefetches(index_stop: PrefetchStop) -> CargoResult<()> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let tmp = tempfile::tempdir()?;
        let endpoint = tmp.path().join("socket");
        let staging = tmp.path().join("staging");
        fs::create_dir(&staging)?;
        let listener = UnixListener::bind(&endpoint)?;
        listener.set_nonblocking(true)?;
        let timeout = Duration::from_secs(10);
        let mut client = Client::new(endpoint, staging.clone(), None, timeout);
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        let cancelled = AtomicBool::new(false);
        std::thread::scope(|scope| -> CargoResult<()> {
            let server = scope.spawn(|| -> CargoResult<()> {
                for i in 0..=MAX_FAILURES + 1 {
                    let caps = receive(&listener, timeout, "GetCapabilities")?;
                    let mut peer = if i == 0 {
                        caps
                    } else {
                        respond(caps, &protocol::capabilities().encode_to_vec())?;
                        receive(&listener, timeout, "Get")?
                    };
                    if i > MAX_FAILURES {
                        return respond(peer, &[8, 1]); // STATUS_MISSING
                    }
                    // Do not send a response. Cancellation must close the
                    // connection rather than waiting for the request deadline.
                    cancelled.store(true, Ordering::Release);
                    assert_eq!(peer.read(&mut [0])?, 0);
                }
                unreachable!()
            });
            let mut deadlines = 0;
            for i in 0..=MAX_FAILURES {
                // Simulate a foreground deadline only once the peer has
                // received a complete request. Interleave a retired blob
                // consumer, which neither spends nor resets the budget.
                let reason = if i == 1 {
                    PrefetchStop::Cancelled
                } else {
                    index_stop
                };
                let stop = || cancelled.load(Ordering::Acquire).then_some(reason);
                deadlines += usize::from(reason == PrefetchStop::Deadline);

                cancelled.store(false, Ordering::Release);
                let error = if i == 1 {
                    let mut dest = tempfile::tempfile()?;
                    let error = client
                        .prefetch_blob(
                            Blob::Object(ContentHash::of_bytes(b"data")),
                            &mut dest,
                            &stop,
                        )
                        .unwrap_err();
                    assert_eq!(dest.metadata()?.len(), 0);
                    error
                } else {
                    client.prefetch_index(key, &stop).err().unwrap()
                };
                assert_eq!(error.downcast_ref(), Some(&reason), "{error}");
                assert_eq!(client.failures, 0);
                assert_eq!(client.prefetch_timeouts, deadlines);
                assert!(client.connection.is_none());
                assert_eq!(fs::read_dir(&staging)?.count(), 0);
            }
            if index_stop == PrefetchStop::Deadline {
                assert_eq!(deadlines, MAX_FAILURES);
                let next = LookupKey::from_hash(ContentHash::of_bytes(b"next key"));
                let error = client.prefetch_index(next, &|| None).err().unwrap();
                assert!(matches!(
                    error.downcast_ref(),
                    Some(ServiceError::Exhausted)
                ));
            }
            // Publishing still uses ordinary reads on this client.
            assert!(cancelled.load(Ordering::Acquire));
            assert!(client.read(key)?.is_none());
            server.join().unwrap()
        })
    }

    #[test]
    fn truncated_get_and_fork_both_recheck_the_original_repository() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let endpoint = tmp.path().join("socket");
        let staging = tmp.path().join("staging");
        fs::create_dir(&staging)?;
        let listener = UnixListener::bind(&endpoint)?;
        listener.set_nonblocking(true)?;
        let timeout = Duration::from_secs(5);
        let mut client = Client::new(endpoint, staging.clone(), None, timeout);

        // Keep the response framing independent of the real provider.
        // A partial result must invalidate the connection and its session.
        let respond = |method: &str, bytes: &[u8], omitted: usize| -> CargoResult<()> {
            let mut peer = receive(&listener, timeout, method)?;
            write!(
                peer,
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/proto\r\nContent-Length: {}\r\n\r\n",
                bytes.len() + omitted
            )?;
            peer.write_all(bytes)?;
            Ok(())
        };
        std::thread::scope(|scope| -> CargoResult<()> {
            let server = scope.spawn(|| -> CargoResult<()> {
                let mut caps = protocol::capabilities();
                respond("GetCapabilities", &caps.encode_to_vec(), 0)?;
                respond("Get", &[8], 1)?;
                caps.repository = "replacement".into();
                respond("GetCapabilities", &caps.encode_to_vec(), 0)?;
                respond("GetCapabilities", &caps.encode_to_vec(), 0)
            });
            let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
            let error = client.read(key).err().unwrap();
            assert_eq!(error.to_string(), "storage repository changed");
            let open = client.fork().unwrap();
            let mut fork = open();
            let error = fork.repository().unwrap_err();
            assert_eq!(error.to_string(), "storage repository changed");
            server.join().unwrap()
        })?;
        assert_eq!(fs::read_dir(staging)?.count(), 0);
        Ok(())
    }

    #[test]
    fn staging_a_local_object_preserves_the_request_budget() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let timeout = Duration::from_secs(1);
        let client = Client::new(
            tmp.path().join("socket"),
            tmp.path().to_owned(),
            None,
            timeout,
        );
        let path = tmp.path().join("object");
        fs::write(&path, b"contents")?;
        let blob = Blob::Object(ContentHash::of_bytes(b"contents"));
        let start = Instant::now();
        let source = Payload::Stream(&path, &|| Ok(()));
        let (dir, deadline) = client.stage_upload(blob, source, start)?;
        assert!(deadline >= start + timeout);
        assert_eq!(fs::read(dir.path().join(FILE))?, b"contents");
        // An ordinary path still has to finish within the initial deadline.
        assert!(
            client
                .stage_upload(blob, Payload::Path(&path), start)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn invalid_local_objects_never_reach_the_service() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let staging = tmp.path().join("staging");
        fs::create_dir(&staging)?;
        let mut client = Client::new(
            tmp.path().join("missing-socket"),
            staging.clone(),
            None,
            Duration::from_secs(5),
        );
        let path = tmp.path().join("object");
        let hash = ContentHash::of_bytes(b"expected");
        for bytes in [b"modified".as_slice(), b"short", b"expected!"] {
            fs::write(&path, bytes)?;
            assert!(client.put_object(hash, &path).is_err());
        }
        fs::write(&path, b"expected")?;
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&path, &link)?;
        assert!(client.put_object(hash, &link).is_err());
        assert!(client.put_object(hash, tmp.path()).is_err());
        assert_eq!(client.failures, 0, "attempted a connection");
        assert_eq!(fs::read_dir(staging)?.count(), 0);
        Ok(())
    }

    #[test]
    fn staging_stream_checks_size_digest_deadline_and_file_type() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join(FILE);
        let bytes = vec![7u8; (128 << 10) + 3];
        fs::write(&path, &bytes)?;
        let blob = Blob::Object(ContentHash::of_bytes(&bytes));
        let size = bytes.len() as u64;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut out = tempfile::NamedTempFile::new_in(tmp.path())?;
        stream(blob, &path, out.as_file_mut(), Some(size), deadline)?;
        assert_eq!(fs::read(out.path())?, bytes);
        assert!(stream(blob, &path, out.as_file_mut(), Some(size + 1), deadline).is_err());
        assert!(stream(blob, &path, out.as_file_mut(), None, Instant::now()).is_err());
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&path, &link)?;
        assert!(stream(blob, &link, out.as_file_mut(), Some(size), deadline).is_err());
        fs::write(&path, vec![0; bytes.len()])?;
        assert!(stream(blob, &path, out.as_file_mut(), None, deadline).is_err());
        Ok(())
    }
}
