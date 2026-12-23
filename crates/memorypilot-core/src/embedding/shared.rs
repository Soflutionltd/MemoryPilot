//! Optional shared encoder for ArcCode on macOS. One request per connection.
//! The worker has no database, project path, note IDs or query cache.
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub const WORKER: &str = "--arccode-encoder";
const IDLE: Duration = Duration::from_secs(60);
const TIMEOUT: Duration = Duration::from_secs(12);
const MAX_FRAME: usize = 1024 * 1024;
static CLIENT: OnceLock<Endpoint> = OnceLock::new();

struct Endpoint {
    executable: PathBuf,
    socket: PathBuf,
}

impl Endpoint {
    fn new() -> io::Result<Self> {
        let executable = std::env::current_exe()?.canonicalize()?;
        let binary = executable.metadata()?;
        // HOME is different for each project. Use a private, per-user
        // directory and keep updated copies of the app on distinct sockets.
        let uid = unsafe { libc::geteuid() };
        let dir = PathBuf::from(format!("/private/tmp/arccode-encoder-{uid}"));
        match DirBuilder::new().mode(0o700).create(&dir) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        let info = dir.symlink_metadata()?;
        if !info.is_dir() || info.uid() != uid || info.mode() & 0o077 != 0 {
            return Err(io::Error::other("Unsafe encoder directory"));
        }
        let socket = dir.join(format!("{:x}-{:x}.sock", binary.dev(), binary.ino()));
        Ok(Self { executable, socket })
    }

    fn authenticate(&self, stream: &UnixStream) -> io::Result<()> {
        let fd = stream.as_raw_fd();
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of_val(&pid) as libc::socklen_t;
        let (mut user, mut group) = (0, 0);
        // SAFETY: the live socket owns fd, and each writable buffer is
        // allocated for the type and size passed to the corresponding API.
        let trusted = unsafe {
            libc::getpeereid(fd, &mut user, &mut group) == 0
                && user == libc::geteuid()
                && libc::getsockopt(
                    fd,
                    libc::SOL_LOCAL,
                    libc::LOCAL_PEERPID,
                    (&mut pid as *mut libc::pid_t).cast(),
                    &mut len,
                ) == 0
                && pid > 0
        };
        let mut path = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        if !trusted
            || unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) } <= 0
            || path.split(|byte| *byte == 0).next() != Some(self.executable.as_os_str().as_bytes())
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Untrusted encoder peer",
            ));
        }
        // Darwin inherits O_NONBLOCK from the listener. Wait for the
        // authenticated client's frame even if it is still checking our PID.
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))
    }

    fn connect(&self) -> io::Result<UnixStream> {
        let start = Instant::now();
        let mut launched = false;
        loop {
            match UnixStream::connect(&self.socket) {
                Ok(stream) => {
                    self.authenticate(&stream)?;
                    return Ok(stream);
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) && start.elapsed() < Duration::from_secs(3) => {}
                Err(error) => return Err(error),
            }
            if !launched {
                let mut child = Command::new(&self.executable)
                    .arg(WORKER)
                    .env_clear()
                    .current_dir("/")
                    .process_group(0)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()?;
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                launched = true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn request(&self, frame: &[u8], count: usize) -> io::Result<Vec<Vec<f32>>> {
        let mut stream = self.connect()?;
        stream.write_all(&(frame.len() as u32).to_le_bytes())?;
        stream.write_all(frame)?;
        let mut status = [0u8];
        stream.read_exact(&mut status)?;
        if status[0] != 1 {
            return Err(io::Error::other("Shared embedding failed"));
        }
        let mut bytes = vec![0u8; super::vector_dim() * 4];
        let mut vectors = Vec::with_capacity(count);
        for _ in 0..count {
            stream.read_exact(&mut bytes)?;
            vectors.push(
                bytes
                    .chunks_exact(4)
                    .map(|p| f32::from_le_bytes([p[0], p[1], p[2], p[3]]))
                    .collect(),
            );
        }
        Ok(vectors)
    }
}

/// Call before opening the project database. Only the bundled adapter opts in.
pub fn enable() -> Result<(), String> {
    CLIENT
        .set(Endpoint::new().map_err(|error| error.to_string())?)
        .map_err(|_| "Shared encoder already configured".to_owned())
}

pub(super) fn embed(texts: Vec<String>) -> Result<Vec<Vec<f32>>, String> {
    let Some(client) = CLIENT.get() else {
        return super::embed_local(texts);
    };
    let frame = serde_json::to_vec(&texts).map_err(|error| error.to_string())?;
    if frame.len() > MAX_FRAME || texts.len() > 32 {
        return Err("Embedding batch too large".into());
    }
    // A worker can retire between connect and read. Only inference (pure,
    // with no stored state) can be replayed, never a project operation.
    let response = match client.request(&frame, texts.len()) {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
            ) =>
        {
            client.request(&frame, texts.len())
        }
        response => response,
    };
    response.map_err(|error| format!("Shared encoder: {error}"))
}

fn respond(mut stream: UnixStream) -> io::Result<()> {
    let mut size = [0u8; 4];
    stream.read_exact(&mut size)?;
    let len = u32::from_le_bytes(size) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(io::Error::other("Invalid batch size"));
    }
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes)?;
    let texts: Vec<String> = serde_json::from_slice(&bytes)?;
    let count = texts.len();
    if !(1..=32).contains(&count) {
        return Err(io::Error::other("Invalid batch count"));
    }
    let rows = match super::embed_local(texts) {
        Ok(rows)
            if rows.len() == count && rows.iter().all(|row| row.len() == super::vector_dim()) =>
        {
            rows
        }
        _ => return stream.write_all(&[0]),
    };
    // Preserve the original f32 bits, including between query and disk cache.
    let mut output = Vec::with_capacity(1 + count * super::vector_dim() * 4);
    output.push(1);
    output.extend(rows.into_iter().flatten().flat_map(f32::to_le_bytes));
    stream.write_all(&output)
}

struct SocketGuard<'a>(&'a Path);
impl Drop for SocketGuard<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0);
    }
}

/// Run before opening any database. Concurrent starts elect just one owner.
/// The socket must be unlinked before releasing the file lock.
pub fn serve() -> io::Result<()> {
    let endpoint = Endpoint::new()?;
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(endpoint.socket.with_extension("lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
        Err(std::fs::TryLockError::Error(error)) => return Err(error),
    }
    match fs::remove_file(&endpoint.socket) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let listener = UnixListener::bind(&endpoint.socket)?;
    let _guard = SocketGuard(&endpoint.socket);
    listener.set_nonblocking(true)?;
    let mut poll = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let mut last = Instant::now();
    loop {
        let remaining = IDLE.saturating_sub(last.elapsed());
        if remaining.is_zero() {
            return Ok(());
        }
        // SAFETY: poll references one descriptor owned by the listener.
        if unsafe { libc::poll(&mut poll, 1, remaining.as_millis() as i32) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        match listener.accept() {
            Ok((stream, _)) => {
                if endpoint.authenticate(&stream).is_ok() {
                    let _ = respond(stream);
                    last = Instant::now();
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_connections_receive_only_their_own_vectors() {
        let mut endpoint = Endpoint::new().unwrap();
        endpoint
            .socket
            .set_extension(format!("{}.test", std::process::id()));
        let listener = UnixListener::bind(&endpoint.socket).unwrap();
        let _guard = SocketGuard(&endpoint.socket);
        let batches = [
            vec!["task: search result | query: harbour".to_owned()],
            vec![
                "title: none | text: café".to_owned(),
                "title: none | text: 東京".to_owned(),
            ],
        ];
        let expected = batches
            .clone()
            .map(|batch| super::super::embed_local(batch).unwrap());
        std::thread::scope(|scope| {
            let server = scope.spawn(|| {
                for _ in 0..batches.len() {
                    let (stream, _) = listener.accept().unwrap();
                    stream.set_nonblocking(true).unwrap();
                    endpoint.authenticate(&stream).unwrap();
                    let flags = unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_GETFL) };
                    assert!(flags >= 0);
                    assert_eq!(flags & libc::O_NONBLOCK, 0);
                    respond(stream).unwrap();
                }
            });
            let requests = batches.each_ref().map(|batch| {
                let endpoint = &endpoint;
                scope.spawn(move || {
                    endpoint
                        .request(&serde_json::to_vec(batch).unwrap(), batch.len())
                        .unwrap()
                })
            });
            for (request, expected) in requests.into_iter().zip(expected) {
                assert_eq!(request.join().unwrap(), expected);
            }
            server.join().unwrap();
        });
    }

    #[test]
    fn malformed_or_oversized_batches_do_not_start_inference() {
        for size in [0, (MAX_FRAME + 1) as u32, 2] {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.write_all(&size.to_le_bytes()).unwrap();
            if size == 2 {
                client.write_all(b"[]").unwrap();
            }
            assert!(respond(server).is_err());
        }
    }
}
