//! Independent small-file records. Buffer space follows the data through
//! read-ahead, transmission and replay (or through publication on receive).
use super::transport::PeerStream;
use crate::safety::MutexExt;
use anyhow::{Result, ensure};
use std::io::{self, Read, Write};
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

    #[cfg(test)]
    pub fn used_bytes(&self) -> usize {
        self.state.lock_ok().used
    }

    pub fn reserve(self: &Arc<Self>, bytes: usize, stopped: &AtomicBool) -> Result<Space> {
        self.acquire(bytes, stopped, false)
    }

    /// Only a fraction of the budget is useful before the first socket
    /// write. Keep the rest available for the bandwidth-delay product
    /// and unacknowledged writes on a slow destination.
    pub fn prefetch(self: &Arc<Self>, bytes: usize, stopped: &AtomicBool) -> Result<Space> {
        self.acquire(bytes, stopped, true)
    }

    fn acquire(
        self: &Arc<Self>,
        bytes: usize,
        stopped: &AtomicBool,
        prefetch: bool,
    ) -> Result<Space> {
        // Charge queue metadata too, particularly for empty files.
        let bytes = bytes.saturating_add(256);
        let mut state = self.state.lock_ok();
        loop {
            ensure!(!stopped.load(Ordering::Relaxed), "联机数据流已停止");
            let limit = if prefetch {
                (state.capacity / 8)
                    .max(super::flow::MIN_MIB as usize * 1024 * 1024)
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
impl Drop for Space {
    fn drop(&mut self) {
        let mut state = self.0.state.lock_ok();
        state.used -= self.1;
        let wake = state.waiters > 0;
        drop(state);
        if wake {
            self.0.available.notify_all();
        }
    }
}

// A reader and writer can drive the same authenticated TLS session.
// Only rustls state is locked. Neither direction holds that lock while
// waiting for socket space or for the other end to send data.
struct Reader<'a, 's> {
    stream: &'a Mutex<&'s mut PeerStream>,
    socket: &'a TcpStream,
}
struct Writer<'a, 's> {
    stream: &'a Mutex<&'s mut PeerStream>,
    socket: &'a TcpStream,
    encrypted: Vec<u8>,
}

impl Read for Reader<'_, '_> {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        loop {
            let ready = match &mut **self.stream.lock_ok() {
                PeerStream::Client(s) => s.conn.reader().read(dst),
                PeerStream::Server(s) => s.conn.reader().read(dst),
            };
            match ready {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                result => return result,
            }
            // Only this thread consumes the socket. Avoid reading beyond
            // rustls's buffer, since the lane is reused for other requests.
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
        }
    }
}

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
        // Bound per-call ciphertext storage and lock hold duration on large records.
        let chunk = &src[..src.len().min(64 * 1024)];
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

pub(super) fn duplex(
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
            .name("peer-receive".into())
            .spawn_scoped(scope, || {
                let mut guard = StopGuard {
                    stopped: &stopped,
                    socket: Some(&socket),
                    armed: true,
                };
                let result = read(
                    &mut Reader {
                        stream: &shared,
                        socket: &socket,
                    },
                    &stopped,
                );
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
                encrypted: Vec::new(),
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

pub type Pending = (Space, Arc<super::protocol::Frame>);
pub type Ready = (Space, super::protocol::StreamFile);

/// The channel only carries objects that already own space. A byte limit
/// works for both zero-length entries and multi-megabyte files.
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

/// Buffer TLS writes by bytes. A credit read must first expose the data
/// that caused the sender to request that credit.
pub struct BufferedOutput<'a>(io::BufWriter<&'a mut PeerStream>);
impl<'a> BufferedOutput<'a> {
    pub fn new(stream: &'a mut PeerStream) -> Self {
        Self(io::BufWriter::with_capacity(16 * 1024, stream))
    }
}
impl Read for BufferedOutput<'_> {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        self.0.flush()?;
        self.0.get_mut().read(dst)
    }
}
impl Write for BufferedOutput<'_> {
    fn write(&mut self, src: &[u8]) -> io::Result<usize> {
        self.0.write(src)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer::identity::LocalIdentity;
    use crate::peer::transport::{build_server_config, handshake_client, handshake_server};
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
    fn buffer_enforces_limit_wakes_waiters_and_releases_all_space() {
        let buf = Buffer::new(1024);
        let stopped = AtomicBool::new(false);
        assert!(buf.reserve(1024, &stopped).is_err()); // +256 metadata exceeds 1024
        let held = buf.reserve(512, &stopped).unwrap();
        assert_eq!(buf.used_bytes(), 768);
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| buf.reserve(512, &stopped));
            std::thread::sleep(Duration::from_millis(20));
            drop(held);
            let next = waiter.join().unwrap().unwrap();
            assert_eq!(buf.used_bytes(), 768);
            drop(next);
        });
        assert_eq!(buf.used_bytes(), 0);
        assert_eq!(buf.state.lock_ok().waiters, 0);

        let held = buf.reserve(512, &stopped).unwrap();
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| buf.reserve(512, &stopped));
            std::thread::sleep(Duration::from_millis(20));
            stopped.store(true, Ordering::Relaxed);
            assert!(waiter.join().unwrap().is_err());
        });
        drop(held);
        assert_eq!(buf.used_bytes(), 0);
        assert_eq!(buf.state.lock_ok().waiters, 0);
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

        // When write fails first, duplex must return the writer's error rather
        // than the reader's synthetic EOF from shutting down the socket.
        let (mut cli2, _srv2) = tls_pair();
        let err = duplex(
            &mut cli2,
            |input, _| {
                let mut byte = [0u8; 1];
                input.read_exact(&mut byte)?;
                Ok(())
            },
            |_, _| anyhow::bail!("writer-root-cause"),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("writer-root-cause"), "{err:#}");
    }
}
