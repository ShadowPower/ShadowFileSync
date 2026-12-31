//! mTLS 1.3 transport layer with Ed25519 certificate pinning, TLS 1.3 Session Resumption
//! for fast data-lane handshakes, TLS 1.3 SAS exporter, socket tuning, and Happy Eyeballs connect.
use anyhow::{Context, Result, bail, ensure};
use ring::signature::{ED25519, UnparsedPublicKey};
use rustls::client::Resumption;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::server::ServerSessionMemoryCache;
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, DistinguishedName, Error as TlsError,
    ServerConfig, ServerConnection, SignatureScheme, StreamOwned,
};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use sfs_protocol::identity::{
    LocalIdentity, SasCode, device_id_from_pubkey, verify_self_signed_ed25519_cert,
};
use sfs_protocol::wire::{Frame, HEADER_LEN, read_frame_after_header};
use socket2::{SockRef, TcpKeepalive};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const SAS_EXPORTER_LABEL: &[u8] = b"EXPORTER-ShadowFileSync-Pair-v2";
const CONTROL_BUF_BYTES: usize = 256 * 1024;
const DATA_BUF_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug)]
struct Ed25519PeerVerifier {
    expected_pubkey: Arc<OnceLock<[u8; 32]>>,
}

impl Ed25519PeerVerifier {
    fn verify_cert_common(
        &self,
        end_entity: &CertificateDer<'_>,
    ) -> std::result::Result<(), TlsError> {
        let pubkey = verify_self_signed_ed25519_cert(end_entity.as_ref())
            .map_err(|e| TlsError::General(format!("{e:#}")))?;
        if let Some(expected) = self.expected_pubkey.get()
            && &pubkey != expected
        {
            return Err(TlsError::General("对端设备公钥与已信任记录不匹配".into()));
        }
        Ok(())
    }

    fn verify_ed25519_sig(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        if dss.scheme != SignatureScheme::ED25519 {
            return Err(TlsError::General("仅支持 Ed25519 TLS 1.3 握手签名".into()));
        }
        let pubkey = verify_self_signed_ed25519_cert(cert.as_ref())
            .map_err(|e| TlsError::General(format!("{e:#}")))?;
        UnparsedPublicKey::new(&ED25519, &pubkey)
            .verify(message, dss.signature())
            .map_err(|_| TlsError::General("TLS 1.3 Ed25519 握手签名验证失败".into()))?;
        Ok(HandshakeSignatureValid::assertion())
    }
}

impl ServerCertVerifier for Ed25519PeerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, TlsError> {
        self.verify_cert_common(end_entity)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::General("禁止使用 TLS 1.2".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        self.verify_ed25519_sig(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

impl ClientCertVerifier for Ed25519PeerVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> std::result::Result<ClientCertVerified, TlsError> {
        self.verify_cert_common(end_entity)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::General("禁止使用 TLS 1.2".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        self.verify_ed25519_sig(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }
}

#[allow(deprecated)]
fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

pub fn build_server_config(identity: &LocalIdentity) -> Result<Arc<ServerConfig>> {
    let verifier = Arc::new(Ed25519PeerVerifier {
        expected_pubkey: Arc::new(OnceLock::new()),
    });
    let mut cfg = ServerConfig::builder_with_provider(ring_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("初始化 mTLS 1.3 服务端配置失败")?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![identity.cert_der()], identity.private_key_der())
        .context("加载服务端 Ed25519 证书失败")?;
    cfg.session_storage = ServerSessionMemoryCache::new(64);
    // Issue enough TLS 1.3 session tickets for up to 6 concurrent parallel data lanes!
    cfg.send_tls13_tickets = 6;
    Ok(Arc::new(cfg))
}

pub type PinnableClientConfig = (Arc<ClientConfig>, Arc<OnceLock<[u8; 32]>>);

pub fn build_pinnable_client_config(
    identity: &LocalIdentity,
    expected_pubkey: Option<[u8; 32]>,
) -> Result<PinnableClientConfig> {
    let pin = Arc::new(OnceLock::new());
    if let Some(pk) = expected_pubkey {
        let _ = pin.set(pk);
    }
    let verifier = Arc::new(Ed25519PeerVerifier {
        expected_pubkey: pin.clone(),
    });
    let mut cfg = ClientConfig::builder_with_provider(ring_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("初始化 mTLS 1.3 客户端配置失败")?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![identity.cert_der()], identity.private_key_der())
        .context("加载客户端 Ed25519 证书失败")?;
    cfg.resumption = Resumption::in_memory_sessions(32);
    Ok((Arc::new(cfg), pin))
}

pub fn build_client_config(
    identity: &LocalIdentity,
    expected_pubkey: Option<[u8; 32]>,
) -> Result<Arc<ClientConfig>> {
    Ok(build_pinnable_client_config(identity, expected_pubkey)?.0)
}

/// Unified read/write TLS stream for either client or server side.
pub enum PeerStream {
    Client(Box<StreamOwned<ClientConnection, TcpStream>>),
    Server(Box<StreamOwned<ServerConnection, TcpStream>>),
}

impl PeerStream {
    pub fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Client(s) => s.sock.set_read_timeout(dur),
            Self::Server(s) => s.sock.set_read_timeout(dur),
        }
    }

    pub fn set_write_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Client(s) => s.sock.set_write_timeout(dur),
            Self::Server(s) => s.sock.set_write_timeout(dur),
        }
    }

    pub fn try_clone_socket(&self) -> std::io::Result<TcpStream> {
        match self {
            Self::Client(s) => s.sock.try_clone(),
            Self::Server(s) => s.sock.try_clone(),
        }
    }

    /// Return true only if the pooled TLS session is still open and has no
    /// unexpected application data pending.
    pub fn is_idle_alive(&mut self) -> bool {
        fn check_conn<D: rustls::SideData>(
            conn: &mut rustls::ConnectionCommon<D>,
            sock: &mut TcpStream,
        ) -> bool {
            if sock.set_nonblocking(true).is_err() {
                return false;
            }
            let alive = match conn.process_new_packets() {
                Ok(state) if state.peer_has_closed() || state.plaintext_bytes_to_read() > 0 => {
                    false
                }
                Err(_) => false,
                Ok(_) => loop {
                    match conn.read_tls(sock) {
                        Ok(0) => break false,
                        Ok(_) => match conn.process_new_packets() {
                            Ok(state)
                                if state.peer_has_closed()
                                    || state.plaintext_bytes_to_read() > 0 =>
                            {
                                break false;
                            }
                            Ok(_) => continue,
                            Err(_) => break false,
                        },
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break true,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break false,
                    }
                },
            };
            if sock.set_nonblocking(false).is_err() {
                return false;
            }
            alive
        }
        match self {
            Self::Client(s) => check_conn(&mut s.conn, &mut s.sock),
            Self::Server(s) => check_conn(&mut s.conn, &mut s.sock),
        }
    }

    pub fn shutdown(&mut self) {
        let short = Some(Duration::from_millis(100));
        match self {
            Self::Client(s) => {
                let _ = s.sock.set_write_timeout(short);
                s.conn.send_close_notify();
                let _ = s.flush();
                let _ = s.sock.shutdown(std::net::Shutdown::Both);
            }
            Self::Server(s) => {
                let _ = s.sock.set_write_timeout(short);
                s.conn.send_close_notify();
                let _ = s.flush();
                let _ = s.sock.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    /// Read a length-capped frame enforcing a strict total wall-clock deadline across every
    /// underlying TCP syscall inside `rustls` (immune to byte-by-byte slowloris attacks).
    pub fn read_frame_capped_deadline(
        &mut self,
        max_wire_len: usize,
        max_uncompressed_len: usize,
        timeout: Duration,
    ) -> Result<Frame> {
        let deadline = std::time::Instant::now() + timeout;
        let res = match self {
            Self::Client(s) => {
                let mut dsock = DeadlineTcpStream {
                    sock: &mut s.sock,
                    deadline,
                };
                let mut tls = rustls::Stream::new(&mut s.conn, &mut dsock);
                crate::protocol::read_frame_capped(&mut tls, max_wire_len, max_uncompressed_len)
            }
            Self::Server(s) => {
                let mut dsock = DeadlineTcpStream {
                    sock: &mut s.sock,
                    deadline,
                };
                let mut tls = rustls::Stream::new(&mut s.conn, &mut dsock);
                crate::protocol::read_frame_capped(&mut tls, max_wire_len, max_uncompressed_len)
            }
        };
        let _ = self.set_read_timeout(Some(Duration::from_secs(60)));
        let _ = self.set_write_timeout(Some(Duration::from_secs(60)));
        res
    }

    /// Flush any pending error reply and drain incoming bytes for up to `timeout` (wall-clock)
    /// so closing a 0-RTT pipelined socket with unread data does not emit a TCP RST that wipes
    /// out the unread error frame on the peer.
    pub fn drain_after_error(&mut self, timeout: Duration) {
        let _ = self.flush();
        let deadline = std::time::Instant::now() + timeout;
        let mut buf = [0u8; 16 * 1024];
        let mut drain_inner = |r: &mut dyn Read| {
            let mut total = 0usize;
            while total < 8 * 1024 * 1024 {
                match r.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => total += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        };
        match self {
            Self::Client(s) => {
                let mut dsock = DeadlineTcpStream {
                    sock: &mut s.sock,
                    deadline,
                };
                let mut tls = rustls::Stream::new(&mut s.conn, &mut dsock);
                drain_inner(&mut tls);
            }
            Self::Server(s) => {
                let mut dsock = DeadlineTcpStream {
                    sock: &mut s.sock,
                    deadline,
                };
                let mut tls = rustls::Stream::new(&mut s.conn, &mut dsock);
                drain_inner(&mut tls);
            }
        }
    }
}

/// Wraps a raw `TcpStream` so every individual `read`/`write` syscall driven by `rustls`
/// clamps `SO_RCVTIMEO`/`SO_SNDTIMEO` to the remaining total wall-clock budget.
struct DeadlineTcpStream<'a> {
    sock: &'a mut TcpStream,
    deadline: std::time::Instant,
}

impl DeadlineTcpStream<'_> {
    fn remaining(&self) -> std::io::Result<Duration> {
        self.deadline
            .checked_duration_since(std::time::Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::TimedOut))
    }
}

impl Read for DeadlineTcpStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let rem = self.remaining()?;
        self.sock.set_read_timeout(Some(rem))?;
        self.sock.read(buf)
    }
}

impl Write for DeadlineTcpStream<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let rem = self.remaining()?;
        self.sock.set_write_timeout(Some(rem))?;
        self.sock.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let rem = self.remaining()?;
        self.sock.set_write_timeout(Some(rem))?;
        self.sock.flush()
    }
}

impl Read for PeerStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Client(s) => s.read(buf),
            Self::Server(s) => s.read(buf),
        }
    }
}

impl Write for PeerStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Client(s) => s.write(buf),
            Self::Server(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Client(s) => s.flush(),
            Self::Server(s) => s.flush(),
        }
    }
}

/// Non-desynchronizing pollable frame read on a `PeerStream`.
pub fn read_frame_poll(
    stream: &mut PeerStream,
    idle_timeout: Duration,
    frame_timeout: Duration,
) -> Result<Option<Frame>> {
    let _ = stream.set_read_timeout(Some(idle_timeout));
    let mut first = [0u8; 1];
    loop {
        match stream.read(&mut first) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "联机对端已关闭连接",
                )
                .into());
            }
            Ok(1) => break,
            Ok(_) => unreachable!(),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        }
    }
    let _ = stream.set_read_timeout(Some(frame_timeout));
    let mut hdr = [0u8; HEADER_LEN];
    hdr[0] = first[0];
    let res = (|| -> Result<Frame> {
        stream.read_exact(&mut hdr[1..])?;
        read_frame_after_header(stream, hdr)
    })();
    let _ = stream.set_read_timeout(Some(idle_timeout));
    res.map(Some)
}

pub struct HandshakedPeer {
    pub stream: PeerStream,
    pub peer_pubkey: [u8; 32],
    pub peer_device_id: String,
    pub sas: SasCode,
    pub remote_addr: SocketAddr,
}

fn sorted_pubkey_context(a: &[u8; 32], b: &[u8; 32]) -> [u8; 64] {
    let mut ctx = [0u8; 64];
    if a <= b {
        ctx[..32].copy_from_slice(a);
        ctx[32..].copy_from_slice(b);
    } else {
        ctx[..32].copy_from_slice(b);
        ctx[32..].copy_from_slice(a);
    }
    ctx
}

pub fn tune_socket(stream: &TcpStream, data_lane: bool) {
    let _ = stream.set_nodelay(true);
    let sock = SockRef::from(stream);
    let buf_size = if data_lane {
        DATA_BUF_BYTES
    } else {
        CONTROL_BUF_BYTES
    };
    // Setting SO_RCVBUF/SO_SNDBUF disables Linux/Android TCP autotuning.
    if !cfg!(any(target_os = "linux", target_os = "android")) {
        let _ = sock.set_send_buffer_size(buf_size);
        let _ = sock.set_recv_buffer_size(buf_size);
    }
    #[allow(unused_mut)]
    let mut ka = TcpKeepalive::new()
        .with_time(Duration::from_secs(10))
        .with_interval(Duration::from_secs(5));
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    {
        ka = ka.with_retries(3);
    }
    let _ = sock.set_tcp_keepalive(&ka);
    // On Linux/Android, SO_KEEPALIVE does NOT fire while unacked data sits in the send queue;
    // TCP_USER_TIMEOUT guarantees half-open sockets fail within ~25s even mid-transfer.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::unix::io::AsRawFd;
        let timeout_ms: libc::c_uint = 25_000;
        // SAFETY: Valid TCP socket fd and properly sized c_uint option value.
        unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_USER_TIMEOUT,
                (&timeout_ms as *const libc::c_uint).cast(),
                std::mem::size_of::<libc::c_uint>() as libc::socklen_t,
            );
        }
    }
}

/// Client-side mTLS 1.3 handshake using an optional reusable `ClientConfig` (enabling session resumption).
pub fn handshake_client_with_config(
    mut sock: TcpStream,
    identity: &LocalIdentity,
    cfg: Arc<ClientConfig>,
    data_lane: bool,
    timeout: Duration,
) -> Result<HandshakedPeer> {
    tune_socket(&sock, data_lane);
    let deadline = std::time::Instant::now() + timeout;
    let remote_addr = sock.peer_addr()?;
    let server_name = ServerName::try_from("sfs-peer.local".to_owned())
        .map_err(|_| anyhow::anyhow!("无效 SNI"))?;
    let mut conn = ClientConnection::new(cfg, server_name)?;
    while conn.is_handshaking() {
        let mut dsock = DeadlineTcpStream {
            sock: &mut sock,
            deadline,
        };
        conn.complete_io(&mut dsock)
            .context("与远程设备建立 mTLS 1.3 握手失败")?;
    }
    let _ = sock.set_read_timeout(Some(timeout));
    let _ = sock.set_write_timeout(Some(timeout));
    let cert = conn
        .peer_certificates()
        .and_then(|c| c.first())
        .context("远程设备未提供身份证书")?;
    let peer_pubkey = verify_self_signed_ed25519_cert(cert.as_ref())?;
    let peer_device_id = device_id_from_pubkey(&peer_pubkey);
    let ctx = sorted_pubkey_context(&identity.pubkey, &peer_pubkey);
    let mut exported = [0u8; 32];
    conn.export_keying_material(&mut exported, SAS_EXPORTER_LABEL, Some(&ctx))
        .map_err(|e| anyhow::anyhow!("导出核对码失败：{e}"))?;
    let sas = SasCode::from_exporter_bytes(&exported);
    Ok(HandshakedPeer {
        stream: PeerStream::Client(Box::new(StreamOwned::new(conn, sock))),
        peer_pubkey,
        peer_device_id,
        sas,
        remote_addr,
    })
}

pub fn handshake_client(
    sock: TcpStream,
    identity: &LocalIdentity,
    expected_pubkey: Option<[u8; 32]>,
    data_lane: bool,
    timeout: Duration,
) -> Result<HandshakedPeer> {
    let cfg = build_client_config(identity, expected_pubkey)?;
    handshake_client_with_config(sock, identity, cfg, data_lane, timeout)
}

pub fn handshake_server(
    mut sock: TcpStream,
    identity: &LocalIdentity,
    server_cfg: Arc<ServerConfig>,
    data_lane: bool,
    timeout: Duration,
) -> Result<HandshakedPeer> {
    tune_socket(&sock, data_lane);
    let deadline = std::time::Instant::now() + timeout;
    let remote_addr = sock.peer_addr()?;
    let mut conn = ServerConnection::new(server_cfg)?;
    while conn.is_handshaking() {
        let mut dsock = DeadlineTcpStream {
            sock: &mut sock,
            deadline,
        };
        conn.complete_io(&mut dsock)
            .context("接收远程设备 mTLS 1.3 握手失败")?;
    }
    // Restore normal timeout after handshake so post-handshake writes do not inherit tiny remaining budget.
    let _ = sock.set_read_timeout(Some(timeout));
    let _ = sock.set_write_timeout(Some(timeout));
    let cert = conn
        .peer_certificates()
        .and_then(|c| c.first())
        .context("客户端未提供身份证书")?;
    let peer_pubkey = verify_self_signed_ed25519_cert(cert.as_ref())?;
    let peer_device_id = device_id_from_pubkey(&peer_pubkey);
    let ctx = sorted_pubkey_context(&identity.pubkey, &peer_pubkey);
    let mut exported = [0u8; 32];
    conn.export_keying_material(&mut exported, SAS_EXPORTER_LABEL, Some(&ctx))
        .map_err(|e| anyhow::anyhow!("导出核对码失败：{e}"))?;
    let sas = SasCode::from_exporter_bytes(&exported);
    Ok(HandshakedPeer {
        stream: PeerStream::Server(Box::new(StreamOwned::new(conn, sock))),
        peer_pubkey,
        peer_device_id,
        sas,
        remote_addr,
    })
}

/// Rank candidate LAN addresses: private IPv4 > CGNAT/VPN IPv4 > IPv6 > others.
pub fn addr_priority(addr: SocketAddr) -> u8 {
    match addr.ip() {
        IpAddr::V4(v4) => {
            if v4.is_loopback() {
                5
            } else if v4.is_private() {
                let octets = v4.octets();
                if octets[0] == 172 && (17..=22).contains(&octets[1]) {
                    2
                } else {
                    0
                }
            } else if v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1]) {
                1
            } else {
                3
            }
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() {
                6
            } else {
                4
            }
        }
    }
}

/// Connect to the fastest reachable address among candidates using parallel racing.
pub fn connect_fastest(
    addrs: &[SocketAddr],
    timeout: Duration,
) -> Result<(TcpStream, SocketAddr, Duration)> {
    ensure!(!addrs.is_empty(), "缺少目标设备网络地址");
    let mut ranked: Vec<SocketAddr> = addrs.to_vec();
    ranked.sort_by_key(|a| (addr_priority(*a), *a));
    ranked.dedup();
    ranked.truncate(8);

    if ranked.len() == 1 {
        let addr = ranked[0];
        let start = Instant::now();
        let stream = TcpStream::connect_timeout(&addr, timeout)
            .with_context(|| format!("无法连接设备 {addr}"))?;
        return Ok((stream, addr, start.elapsed()));
    }

    let (tx, rx) = crossbeam_channel::bounded(ranked.len());
    for (idx, addr) in ranked.iter().copied().enumerate() {
        let tx = tx.clone();
        let stagger = Duration::from_millis((addr_priority(addr) as u64) * 15);
        std::thread::Builder::new()
            .name(format!("peer-dial-{idx}"))
            .spawn(move || {
                if !stagger.is_zero() {
                    std::thread::sleep(stagger);
                }
                let start = Instant::now();
                let res =
                    TcpStream::connect_timeout(&addr, timeout).map(|s| (s, addr, start.elapsed()));
                let _ = tx.send(res);
            })
            .ok();
    }
    drop(tx);

    let deadline = Instant::now() + timeout + Duration::from_millis(200);
    let mut last_err = None;
    while let Ok(res) = rx.recv_deadline(deadline) {
        match res {
            Ok(win) => return Ok(win),
            Err(e) => last_err = Some(e),
        }
    }
    match last_err {
        Some(e) => Err(e).context("无法连接到远程设备的任何候选地址"),
        None => bail!("连接远程设备超时"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn mtls_handshake_produces_matching_sas_and_enforces_pinning() {
        let id_server = LocalIdentity::generate_ephemeral().unwrap();
        let id_client = LocalIdentity::generate_ephemeral().unwrap();
        let server_cfg = build_server_config(&id_server).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let id_s_clone = id_server.clone();
        let handle = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            handshake_server(sock, &id_s_clone, server_cfg, false, Duration::from_secs(5)).unwrap()
        });

        let sock = TcpStream::connect(addr).unwrap();
        let mut client = handshake_client(
            sock,
            &id_client,
            Some(id_server.pubkey),
            false,
            Duration::from_secs(5),
        )
        .unwrap();
        let mut server = handle.join().unwrap();

        assert_eq!(client.sas, server.sas);
        assert_eq!(client.peer_device_id, id_server.device_id);
        assert_eq!(server.peer_device_id, id_client.device_id);

        client.stream.write_all(b"ping-mtls").unwrap();
        client.stream.flush().unwrap();
        let mut buf = [0u8; 9];
        server.stream.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping-mtls");
    }
}
