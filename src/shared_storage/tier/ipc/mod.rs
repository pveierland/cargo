//! Local, single-flight transport. A lost response invalidates the whole
//! connection, including its negotiated capabilities and any pending frame.

#[cfg(target_os = "linux")]
mod launch;
#[cfg(target_os = "linux")]
pub(super) use launch::{check_existing, prepare};

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure};
use curl::easy::{Easy, HttpVersion, List};
use tempfile::TempDir;

use super::protocol::{self, FILE, Key, Operation, Reply, Session};
use super::{Blob, ContentHash, Fetch, LookupKey, Payload, Publication, Root, ServiceError, Tier};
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
    http: Easy,
    session: Session,
}

fn exchange(
    http: &mut Easy,
    call: protocol::Call,
    limit: usize,
    deadline: Instant,
) -> CargoResult<Vec<u8>> {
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

    let mut bytes = Vec::new();
    {
        let mut transfer = http.transfer();
        transfer.write_function(|chunk| {
            if chunk.len() > limit - bytes.len() {
                return Ok(0);
            }
            bytes.extend_from_slice(chunk);
            Ok(chunk.len())
        })?;
        if let Err(err) = transfer.perform() {
            if err.is_operation_timedout() {
                return Err(io::Error::from(io::ErrorKind::TimedOut).into());
            }
            if err.is_got_nothing() || err.is_recv_error() || err.is_send_error() {
                return Err(io::Error::from(io::ErrorKind::ConnectionReset).into());
            }
            if err.is_couldnt_connect() {
                return Err(io::Error::from(io::ErrorKind::ConnectionRefused).into());
            }
            return Err(err.into());
        }
    }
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
    Ok(bytes)
}

impl Connection {
    fn connect(endpoint: &Path, deadline: Instant) -> CargoResult<Self> {
        let mut http = Easy::new();
        http.proxy("")?;
        http.unix_socket_path(Some(endpoint))?;
        http.http_version(HttpVersion::V11)?;
        let frame = exchange(
            &mut http,
            protocol::initialize(),
            protocol::MAX_FRAME,
            deadline,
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
    ) -> CargoResult<Reply> {
        let request = self.session.request(key, op, dir)?;
        let frame = exchange(&mut self.http, request, self.session.frame, deadline)?;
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
        }
    }

    fn connect(&mut self, deadline: Instant) -> CargoResult<&mut Connection> {
        ensure!(self.failures < MAX_FAILURES, ServiceError::Exhausted);
        if self.connection.is_none() {
            self.failures += 1;
            let conn = match self.command.take() {
                #[cfg(target_os = "linux")]
                Some(command) => {
                    launch::connect(&self.endpoint, command, deadline).inspect_err(|_| {
                        self.failures = MAX_FAILURES;
                        tracing::debug!("storage service startup unavailable");
                    })?
                }
                _ => Connection::connect(&self.endpoint, deadline)?,
            };
            if let Some(id) = &self.repository {
                ensure!(&conn.session.repository == id, "storage repository changed");
            } else {
                self.repository = Some(conn.session.repository.clone());
            }
            self.connection = Some(conn);
            self.failures -= 1;
        }
        Ok(self.connection.as_mut().unwrap())
    }

    fn stage(&self) -> CargoResult<TempDir> {
        Ok(tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&self.staging)?)
    }

    fn send(
        &mut self,
        key: &Key,
        op: Operation<'_>,
        dir: &TempDir,
        deadline: Instant,
    ) -> CargoResult<Reply> {
        let connection = self.connect(deadline)?;
        let result = connection.request(key, op, dir.path(), deadline);
        if result.is_err() {
            self.connection = None;
            self.failures += 1;
        } else {
            // Count consecutive failures, including failed handshakes. A
            // successful handshake alone does not demonstrate recovery.
            self.failures = 0;
        }
        result
    }

    fn get_item(&mut self, key: Key, deadline: Instant) -> CargoResult<Option<Download>> {
        let mut dir = self.stage()?;
        let reply = match self.send(&key, Operation::Get, &dir, deadline) {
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
                remaining(deadline)?;
                dir = self.stage()?;
                self.send(&key, Operation::Get, &dir, deadline)?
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
                    meta.is_file() && meta.len() == size,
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
        remaining(deadline)?;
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
    remaining(deadline)?;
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
    fn fork(&self) -> Option<Box<dyn Tier>> {
        let mut client = Self::new(
            self.endpoint.clone(),
            self.staging.clone(),
            None,
            self.timeout,
        );
        client.repository = Some(self.repository.clone()?);
        Some(Box::new(client))
    }

    fn repository(&mut self) -> CargoResult<Option<ContentHash>> {
        let session = &self.connect(Instant::now() + self.timeout)?.session;
        Ok(session
            .writable()
            .then(|| ContentHash::of_bytes(session.repository.as_bytes())))
    }

    fn get(&mut self, blob: Blob, into: &mut File) -> CargoResult<Fetch> {
        let deadline = Instant::now() + self.timeout;
        let Some(download) = self.get_item(blob.into(), deadline)? else {
            return Ok(Fetch::Missing);
        };
        stream(
            blob,
            &download.dir.path().join(FILE),
            into,
            Some(download.size),
            deadline,
        )?;
        Ok(Fetch::Present)
    }

    #[cfg(target_os = "linux")]
    fn get_bytes(
        &mut self,
        blob: Blob,
        limit: u64,
        _staging: &Path,
    ) -> CargoResult<Option<Vec<u8>>> {
        let deadline = Instant::now() + self.timeout;
        let Some(download) = self.get_item(blob.into(), deadline)? else {
            return Ok(None);
        };
        ensure!(download.size <= limit, "oversized storage item");
        let bytes = read_limited(&download.dir.path().join(FILE), download.size)?;
        ensure!(bytes.len() as u64 == download.size, "storage item changed");
        remaining(deadline)?;
        Ok(Some(bytes))
    }

    fn put(&mut self, blob: Blob, source: Payload<'_>) -> CargoResult<()> {
        let deadline = Instant::now() + self.timeout;
        let dir = self.stage()?;
        let path = dir.path().join(FILE);
        let mut file = File::create_new(&path)?;
        match source {
            Payload::Path(source) => stream(blob, source, &mut file, None, deadline)?,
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
        let reply = self.send(&blob.into(), Operation::Put, &dir, deadline)?;
        ensure!(reply == Reply::Stored, "immutable storage write failed");
        Ok(())
    }

    fn read(&mut self, key: LookupKey) -> CargoResult<Option<Root>> {
        let deadline = Instant::now() + self.timeout;
        let Some(download) = self.get_item(Key::Index(key.to_string()), deadline)? else {
            return Ok(None);
        };
        let bytes = read_limited(&download.dir.path().join(FILE), MAX_INDEX)?;
        ensure!(bytes.len() as u64 == download.size, "storage index changed");
        let Some(token) = download.token else {
            bail!("missing storage index token")
        };
        remaining(deadline)?;
        Ok(Some(Root { bytes, token }))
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
mod tests {
    use super::*;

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
