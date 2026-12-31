//! Bounded byte-budget buffer and full-duplex TLS 1.3 reader/writer multiplexer.
use crate::platform::MutexExt;
use crate::transport::PeerStream;
use anyhow::{Result, ensure};
use sfs_protocol::wire::StreamFile;
use std::io::{self, IoSlice, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

struct BufferState {
    capacity: usize,
    used: usize,
    waiters: usize,
}

pub struct Buffer {
    state: Mutex<BufferState>,
    available: Condvar,
}

impl Buffer {
    pub fn new(bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(BufferState {
                capacity: bytes.max(crate::flow::MIN_WINDOW),
                used: 0,
                waiters: 0,
            }),
            available: Condvar::new(),
        })
    }

    pub fn new_exact(bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(BufferState {
                capacity: bytes,
                used: 0,
                waiters: 0,
            }),
            available: Condvar::new(),
        })
    }

    pub fn resize(&self, bytes: usize) {
        let mut state = self.state.lock_ok();
        state.capacity = bytes;
        let wake = state.waiters > 0;
        drop(state);
        if wake {
            self.available.notify_all();
        }
    }

    pub fn used_bytes(&self) -> usize {
        self.state.lock_ok().used
    }

    pub fn capacity_bytes(&self) -> usize {
        self.state.lock_ok().capacity
    }

    pub fn reserve(self: &Arc<Self>, bytes: usize, stopped: &AtomicBool) -> Result<Space> {
        self.acquire(bytes, stopped, || false, false)
    }

    pub fn prefetch(self: &Arc<Self>, bytes: usize, stopped: &AtomicBool) -> Result<Space> {
        self.acquire(bytes, stopped, || false, true)
    }

    pub fn reserve_until(
        self: &Arc<Self>,
        bytes: usize,
        stopped: &AtomicBool,
        should_cancel: impl Fn() -> bool,
    ) -> Result<Space> {
        self.acquire(bytes, stopped, should_cancel, false)
    }

    pub fn prefetch_until(
        self: &Arc<Self>,
        bytes: usize,
        stopped: &AtomicBool,
        should_cancel: impl Fn() -> bool,
    ) -> Result<Space> {
        self.acquire(bytes, stopped, should_cancel, true)
    }

    fn acquire(
        self: &Arc<Self>,
        bytes: usize,
        stopped: &AtomicBool,
        should_cancel: impl Fn() -> bool,
        prefetch: bool,
    ) -> Result<Space> {
        let bytes = bytes.saturating_add(256);
        let mut state = self.state.lock_ok();
        loop {
            ensure!(!should_cancel(), "操作已取消");
            ensure!(!stopped.load(Ordering::Relaxed), "联机数据流已停止");
            let limit = if prefetch {
                (state.capacity / 4)
                    .max(crate::flow::MIN_WINDOW)
                    .min(state.capacity)
            } else {
                state.capacity
            };
            ensure!(bytes <= limit, "文件记录超过联机数据缓冲区大小");
            if bytes <= limit.saturating_sub(state.used) {
                state.used += bytes;
                return Ok(Space(self.clone(), bytes));
            }
            state.waiters += 1;
            state = self
                .available
                .wait_timeout(state, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner())
                .0;
            state.waiters -= 1;
        }
    }
}

pub struct Space(Arc<Buffer>, usize);

impl Space {
    pub fn bytes(&self) -> usize {
        self.1
    }
}

impl Drop for Space {
    fn drop(&mut self) {
        let mut state = self.0.state.lock_ok();
        state.used = state.used.saturating_sub(self.1);
        let wake = state.waiters > 0;
        drop(state);
        if wake {
            self.0.available.notify_all();
        }
    }
}

// A reader and writer drive the same authenticated TLS 1.3 session concurrently.
// Only rustls state is locked; neither direction holds that lock while blocked on socket I/O.
struct Reader<'a, 's> {
    stream: &'a Mutex<&'s mut PeerStream>,
    socket: &'a TcpStream,
}

struct Writer<'a, 's> {
    stream: &'a Mutex<&'s mut PeerStream>,
    socket: &'a TcpStream,
    encrypted: Vec<u8>,
}

#[cfg(unix)]
struct NonBlockingSock<'a>(&'a TcpStream);

#[cfg(unix)]
impl Read for NonBlockingSock<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use std::os::unix::io::AsRawFd;
        loop {
            // SAFETY: Valid fd and writable `buf` slice of `buf.len()` bytes.
            let n = unsafe {
                libc::recv(
                    self.0.as_raw_fd(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if n >= 0 {
                return Ok(n as usize);
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }
}

impl Read for Reader<'_, '_> {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        loop {
            #[cfg(unix)]
            {
                // Fast path: attempt plaintext read + non-blocking read_tls under ONE mutex lock,
                // avoiding `socket.peek` syscalls and 2 extra mutex round-trips whenever data is ready!
                let mut stream = self.stream.lock_ok();
                loop {
                    let ready = match &mut **stream {
                        PeerStream::Client(s) => s.conn.reader().read(dst),
                        PeerStream::Server(s) => s.conn.reader().read(dst),
                    };
                    match ready {
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                        result => return result,
                    }
                    let mut nb = NonBlockingSock(self.socket);
                    let read_res = match &mut **stream {
                        PeerStream::Client(s) => s.conn.read_tls(&mut nb),
                        PeerStream::Server(s) => s.conn.read_tls(&mut nb),
                    };
                    match read_res {
                        Ok(0) => {
                            let final_ready = match &mut **stream {
                                PeerStream::Client(s) => s.conn.reader().read(dst),
                                PeerStream::Server(s) => s.conn.reader().read(dst),
                            };
                            return match final_ready {
                                Ok(n) => Ok(n),
                                Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(0),
                                Err(e) => Err(e),
                            };
                        }
                        Ok(_) => {
                            let res = match &mut **stream {
                                PeerStream::Client(s) => s.conn.process_new_packets(),
                                PeerStream::Server(s) => s.conn.process_new_packets(),
                            };
                            res.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => return Err(e),
                    }
                }
                drop(stream);
                loop {
                    match self.socket.peek(&mut [0]) {
                        Ok(0) => return Ok(0),
                        Ok(_) => break,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                }
            }
            #[cfg(not(unix))]
            {
                let ready = match &mut **self.stream.lock_ok() {
                    PeerStream::Client(s) => s.conn.reader().read(dst),
                    PeerStream::Server(s) => s.conn.reader().read(dst),
                };
                match ready {
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                    result => return result,
                }
                loop {
                    match self.socket.peek(&mut [0]) {
                        Ok(0) => return Ok(0),
                        Ok(_) => break,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                }
                let mut stream = self.stream.lock_ok();
                let read_res = match &mut **stream {
                    PeerStream::Client(s) => s.conn.read_tls(&mut self.socket),
                    PeerStream::Server(s) => s.conn.read_tls(&mut self.socket),
                };
                match read_res {
                    Ok(0) => return Ok(0),
                    Ok(_) => (),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
                let result = match &mut **stream {
                    PeerStream::Client(s) => s.conn.process_new_packets(),
                    PeerStream::Server(s) => s.conn.process_new_packets(),
                };
                result.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                let after = match &mut **stream {
                    PeerStream::Client(s) => s.conn.reader().read(dst),
                    PeerStream::Server(s) => s.conn.reader().read(dst),
                };
                match after {
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                    result => return result,
                }
            }
        }
    }
}

const WRITER_BATCH_BYTES: usize = 256 * 1024;

impl Writer<'_, '_> {
    fn drain_tls(&mut self) -> io::Result<()> {
        self.encrypted.clear();
        {
            let mut stream = self.stream.lock_ok();
            match &mut **stream {
                PeerStream::Client(s) => {
                    while s.conn.wants_write() {
                        s.conn.write_tls(&mut self.encrypted)?;
                    }
                }
                PeerStream::Server(s) => {
                    while s.conn.wants_write() {
                        s.conn.write_tls(&mut self.encrypted)?;
                    }
                }
            }
        }
        if !self.encrypted.is_empty() {
            self.socket.write_all(&self.encrypted)?;
        }
        Ok(())
    }
}

impl Write for Writer<'_, '_> {
    fn write(&mut self, src: &[u8]) -> io::Result<usize> {
        let chunk = &src[..src.len().min(WRITER_BATCH_BYTES)];
        self.encrypted.clear();
        let n = {
            let mut stream = self.stream.lock_ok();
            match &mut **stream {
                PeerStream::Client(s) => {
                    let n = s.conn.writer().write(chunk)?;
                    while s.conn.wants_write() {
                        s.conn.write_tls(&mut self.encrypted)?;
                    }
                    n
                }
                PeerStream::Server(s) => {
                    let n = s.conn.writer().write(chunk)?;
                    while s.conn.wants_write() {
                        s.conn.write_tls(&mut self.encrypted)?;
                    }
                    n
                }
            }
        };
        if !self.encrypted.is_empty() {
            self.socket.write_all(&self.encrypted)?;
        }
        Ok(n)
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        self.encrypted.clear();
        let total = {
            let mut stream = self.stream.lock_ok();
            let mut written = 0usize;
            for slice in bufs {
                if slice.is_empty() {
                    continue;
                }
                let budget = WRITER_BATCH_BYTES.saturating_sub(written);
                if budget == 0 {
                    break;
                }
                let part = &slice[..slice.len().min(budget)];
                let n = match &mut **stream {
                    PeerStream::Client(s) => s.conn.writer().write(part)?,
                    PeerStream::Server(s) => s.conn.writer().write(part)?,
                };
                written += n;
                if n < part.len() {
                    break;
                }
            }
            match &mut **stream {
                PeerStream::Client(s) => {
                    while s.conn.wants_write() {
                        s.conn.write_tls(&mut self.encrypted)?;
                    }
                }
                PeerStream::Server(s) => {
                    while s.conn.wants_write() {
                        s.conn.write_tls(&mut self.encrypted)?;
                    }
                }
            }
            written
        };
        if !self.encrypted.is_empty() {
            self.socket.write_all(&self.encrypted)?;
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.drain_tls()?;
        self.socket.flush()
    }
}

struct StopGuard<'a> {
    stopped: &'a AtomicBool,
    socket: Option<&'a TcpStream>,
    armed: bool,
}

impl Drop for StopGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.stopped.store(true, Ordering::Release);
            if let Some(socket) = self.socket {
                let _ = socket.shutdown(Shutdown::Both);
            }
        }
    }
}

pub fn duplex(
    stream: &mut PeerStream,
    read: impl FnOnce(&mut dyn Read, &AtomicBool) -> Result<()> + Send,
    write: impl FnOnce(&mut dyn Write, &AtomicBool) -> Result<()>,
) -> Result<()> {
    let socket = stream.try_clone_socket()?;
    let shared = Mutex::new(stream);
    let stopped = AtomicBool::new(false);
    let stop = || {
        let first = !stopped.swap(true, Ordering::AcqRel);
        let _ = socket.shutdown(Shutdown::Both);
        first
    };
    std::thread::scope(|scope| {
        let reader = std::thread::Builder::new()
            .name("peer-rx".into())
            .spawn_scoped(scope, || {
                let mut guard = StopGuard {
                    stopped: &stopped,
                    socket: Some(&socket),
                    armed: true,
                };
                // Do NOT wrap `Reader` in a local `BufReader`: pooled data lanes are reused
                // across sequential requests, so any bytes pre-read past the end-of-stream
                // frame would be discarded on drop and desync the next request!
                // `rustls` already decrypts whole TLS records into its own persistent buffer.
                let mut reader = Reader {
                    stream: &shared,
                    socket: &socket,
                };
                let result = read(&mut reader, &stopped);
                guard.armed = false;
                if result.is_err() {
                    stop();
                }
                result
            })?;
        let mut write_guard = StopGuard {
            stopped: &stopped,
            socket: Some(&socket),
            armed: true,
        };
        let written = write(
            &mut Writer {
                stream: &shared,
                socket: &socket,
                encrypted: Vec::with_capacity(WRITER_BATCH_BYTES + 4096),
            },
            &stopped,
        );
        write_guard.armed = false;
        let write_failed_first = written.is_err() && stop();
        let received = reader
            .join()
            .map_err(|_| anyhow::anyhow!("联机读取线程中断"))?;
        if write_failed_first {
            written.and(received)
        } else {
            received.and(written)
        }
    })
}

pub type Ready = (Space, StreamFile);

pub fn pipe<T: Send>(
    produce: impl FnOnce(crossbeam_channel::Sender<T>, &AtomicBool) -> Result<()> + Send,
    consume: impl FnOnce(crossbeam_channel::Receiver<T>) -> Result<()>,
) -> Result<()> {
    let (tx, rx) = crossbeam_channel::unbounded();
    let stopped = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let thread = std::thread::Builder::new()
            .name("peer-prefetch".into())
            .spawn_scoped(scope, || produce(tx, &stopped))?;
        let result = {
            let _stop = StopGuard {
                stopped: &stopped,
                socket: None,
                armed: true,
            };
            consume(rx)
        };
        let source = thread
            .join()
            .map_err(|_| anyhow::anyhow!("联机预读线程中断"))?;
        result.and(source)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{build_server_config, handshake_client, handshake_server};
    use sfs_protocol::identity::LocalIdentity;
    use std::net::TcpListener;

    fn tls_pair() -> (PeerStream, PeerStream) {
        let id_s = LocalIdentity::generate_ephemeral().unwrap();
        let id_c = LocalIdentity::generate_ephemeral().unwrap();
        let cfg = build_server_config(&id_s).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let id_s2 = id_s.clone();
        let srv = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            handshake_server(sock, &id_s2, cfg, true, Duration::from_secs(5))
                .unwrap()
                .stream
        });
        let sock = TcpStream::connect(addr).unwrap();
        let cli = handshake_client(sock, &id_c, Some(id_s.pubkey), true, Duration::from_secs(5))
            .unwrap()
            .stream;
        (cli, srv.join().unwrap())
    }

    #[test]
    fn duplex_chunks_large_writes_and_preserves_first_error() {
        let (mut cli, mut srv) = tls_pair();
        let payload = vec![0x5Au8; 256 * 1024 + 37];
        std::thread::scope(|scope| {
            let server = scope.spawn(|| {
                duplex(
                    &mut srv,
                    |input, _| {
                        let mut got = vec![0u8; payload.len()];
                        input.read_exact(&mut got)?;
                        ensure!(got == payload);
                        Ok(())
                    },
                    |output, _| {
                        output.write_all(&payload)?;
                        output.flush()?;
                        Ok(())
                    },
                )
            });
            duplex(
                &mut cli,
                |input, _| {
                    let mut got = vec![0u8; payload.len()];
                    input.read_exact(&mut got)?;
                    ensure!(got == payload);
                    Ok(())
                },
                |output, _| {
                    output.write_all(&payload)?;
                    output.flush()?;
                    Ok(())
                },
            )
            .unwrap();
            server.join().unwrap().unwrap();
        });
    }
}
