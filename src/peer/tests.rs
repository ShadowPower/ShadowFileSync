//! End-to-end integration, security, and performance stress tests for ShadowFileSync Peer sync.
#![allow(deprecated, clippy::field_reassign_with_default)]
use super::client::{BatchLanes, PeerSession};
use super::fs_ops::SecurityPolicy;
use super::identity::{AccessScope, LocalIdentity, PeerStore};
use super::server::{IncomingPairPrompt, PeerServerHandle, UserPairReply};
use super::{format_peer_uri, register_session, unregister_session};
use crate::engine::{self, Progress};
use crate::model::{Compare, Deletion, Job, Mode, Pair};
use std::fs;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

// Optional high-bandwidth loopback fixture. Each direction schedules bytes
// by arrival time, so a continuous stream pays propagation delay only once.
struct DelayedLink {
    addr: std::net::SocketAddr,
    running: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl DelayedLink {
    fn new(server: std::net::SocketAddr, rtt_ms: u64) -> Self {
        use std::net::{TcpListener, TcpStream};
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let active = running.clone();
        let delay = Duration::from_micros(rtt_ms * 500);
        // Serialize TLS bytes from all sockets onto one optional full-duplex
        // link. A per-socket limit would reward opening extra connections.
        let mbps = std::env::var("SFS_BENCH_MBPS")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        let clocks = [(); 2].map(|_| Arc::new(Mutex::new(Instant::now())));
        let thread = std::thread::spawn(move || {
            let mut workers = Vec::new();
            while let Ok((a, _)) = listener.accept() {
                if !active.load(Relaxed) {
                    break;
                }
                let b = TcpStream::connect(server).unwrap();
                a.set_nodelay(true).unwrap();
                b.set_nodelay(true).unwrap();
                for ((mut src, mut dst), clock) in
                    [(a.try_clone().unwrap(), b.try_clone().unwrap()), (b, a)]
                        .into_iter()
                        .zip(clocks.clone())
                {
                    use std::io::{Read, Write};
                    let (tx, rx) = crossbeam_channel::bounded::<(Instant, Vec<u8>)>(128);
                    workers.push(std::thread::spawn(move || {
                        let mut buf = vec![0; 64 * 1024];
                        while let Ok(n) = src.read(&mut buf) {
                            if n == 0 {
                                break;
                            }
                            let mut at = Instant::now() + delay;
                            if mbps > 0 {
                                let mut next = clock.lock().unwrap();
                                at = at.max(*next)
                                    + Duration::from_secs_f64(
                                        8.0 * n as f64 / (f64::from(mbps) * 1_000_000.0),
                                    );
                                *next = at;
                            }
                            if tx.send((at, buf[..n].to_vec())).is_err() {
                                break;
                            }
                        }
                    }));
                    workers.push(std::thread::spawn(move || {
                        for (at, bytes) in rx {
                            if let Some(wait) = at.checked_duration_since(Instant::now()) {
                                std::thread::sleep(wait);
                            }
                            if dst.write_all(&bytes).is_err() {
                                break;
                            }
                        }
                        let _ = dst.shutdown(std::net::Shutdown::Write);
                    }));
                }
            }
            for worker in workers {
                let _ = worker.join();
            }
        });
        Self {
            addr,
            running,
            thread: Some(thread),
        }
    }
}
impl Drop for DelayedLink {
    fn drop(&mut self) {
        self.running.store(false, Relaxed);
        let _ = std::net::TcpStream::connect(self.addr);
        let _ = self.thread.take().unwrap().join();
    }
}

struct TestPeerEnv {
    _link: Option<DelayedLink>,
    _tmp: tempfile::TempDir,
    server_data: std::path::PathBuf,
    client_data: std::path::PathBuf,
    server: PeerServerHandle,
    session: Arc<PeerSession>,
    server_id: LocalIdentity,
    _client_id: LocalIdentity,
}

impl TestPeerEnv {
    fn new(access_scope: AccessScope, read_only: bool) -> Self {
        Self::with_rtt(access_scope, read_only, 0)
    }
    fn with_rtt(access_scope: AccessScope, read_only: bool, rtt_ms: u64) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let server_data = tmp.path().join("server_data");
        let client_data = tmp.path().join("client_data");
        fs::create_dir_all(&server_data).unwrap();
        fs::create_dir_all(&client_data).unwrap();

        let server_id = LocalIdentity::load_or_create(&server_data).unwrap();
        let client_id = LocalIdentity::load_or_create(&client_data).unwrap();

        let mut store = PeerStore::default();
        store.device_name = "TestServer".into();
        store.access_scope = access_scope;
        store.read_only = read_only;
        store.auto_accept_trusted = true;
        store.trust_peer(
            client_id.device_id.clone(),
            &client_id.pubkey,
            "TestClient".into(),
            super::identity::PeerOs::current(),
            None,
        );
        store.save(&server_data).unwrap();

        let (pair_tx, _pair_rx) = crossbeam_channel::bounded::<IncomingPairPrompt>(4);
        let server = PeerServerHandle::start(
            0,
            server_id.clone(),
            Arc::new(RwLock::new(store)),
            server_data.clone(),
            super::desktop_host(),
            pair_tx,
            Arc::new(|_| {}),
        )
        .unwrap();

        let addr = std::net::SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            server.listen_addr.port(),
        );
        let link = (rtt_ms > 0).then(|| DelayedLink::new(addr, rtt_ms));
        let session = PeerSession::connect(
            &[link.as_ref().map_or(addr, |link| link.addr)],
            client_id.clone(),
            "TestClient".into(),
            Some(server_id.pubkey),
            |_| panic!("trusted client should auto-authorize without prompt"),
        )
        .unwrap();
        register_session(session.clone());

        Self {
            _link: link,
            _tmp: tmp,
            server_data,
            client_data,
            server,
            session,
            server_id,
            _client_id: client_id,
        }
    }
}

impl Drop for TestPeerEnv {
    fn drop(&mut self) {
        self.session.disconnect();
        unregister_session(&self.server_id.device_id);
        self.server.stop_all();
    }
}

#[test]
fn pairing_sas_confirm_reject_and_trusted_auto_reconnect() {
    let tmp = tempfile::tempdir().unwrap();
    let sdata = tmp.path().join("s");
    let cdata = tmp.path().join("c");
    fs::create_dir_all(&sdata).unwrap();
    fs::create_dir_all(&cdata).unwrap();

    let sid = LocalIdentity::load_or_create(&sdata).unwrap();
    let cid = LocalIdentity::load_or_create(&cdata).unwrap();
    let mut store = PeerStore::default();
    store.device_name = "PeerB".into();
    store.auto_accept_trusted = true;

    let (pair_tx, pair_rx) = crossbeam_channel::bounded::<IncomingPairPrompt>(4);
    let mut server = PeerServerHandle::start(
        0,
        sid.clone(),
        Arc::new(RwLock::new(store)),
        sdata.clone(),
        super::desktop_host(),
        pair_tx,
        Arc::new(|_| {}),
    )
    .unwrap();
    let addr = std::net::SocketAddr::new(
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        server.listen_addr.port(),
    );

    // 1. First attempt: reject pairing
    let reject_thread = std::thread::spawn({
        let rx = pair_rx.clone();
        move || {
            let prompt = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let sas = prompt.sas.clone();
            prompt
                .respond
                .send(UserPairReply {
                    accepted: false,
                    remember_trust: false,
                    read_only: false,
                    access_scope: AccessScope::FullAccess,
                })
                .unwrap();
            sas
        }
    });
    let client_sas_1 = Arc::new(Mutex::new(None));
    let cs1 = client_sas_1.clone();
    let res1 = PeerSession::connect(&[addr], cid.clone(), "PeerA".into(), None, move |st| {
        *cs1.lock().unwrap() = Some(st.sas);
    });
    assert!(res1.is_err());
    let server_sas_1 = reject_thread.join().unwrap();
    assert_eq!(client_sas_1.lock().unwrap().clone().unwrap(), server_sas_1);

    // 2. Second attempt: accept and remember trust
    let accept_thread = std::thread::spawn({
        let rx = pair_rx.clone();
        move || {
            let prompt = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let sas = prompt.sas.clone();
            prompt
                .respond
                .send(UserPairReply {
                    accepted: true,
                    remember_trust: true,
                    read_only: false,
                    access_scope: AccessScope::FullAccess,
                })
                .unwrap();
            sas
        }
    });
    let client_sas_2 = Arc::new(Mutex::new(None));
    let cs2 = client_sas_2.clone();
    let sess = PeerSession::connect(&[addr], cid.clone(), "PeerA".into(), None, move |st| {
        *cs2.lock().unwrap() = Some(st.sas);
    })
    .unwrap();
    let server_sas_2 = accept_thread.join().unwrap();
    assert_eq!(client_sas_2.lock().unwrap().clone().unwrap(), server_sas_2);
    assert!(sess.ping().is_ok());

    // Disconnect and verify auto-reconnect with ZERO prompt!
    sess.disconnect();
    std::thread::sleep(Duration::from_millis(80));
    let sess2 = PeerSession::connect(
        &[addr],
        cid.clone(),
        "PeerA".into(),
        Some(sid.pubkey),
        |_| panic!("trusted device should reconnect without prompt"),
    )
    .unwrap();
    assert!(sess2.ping().is_ok());
    sess2.disconnect();
    server.stop_all();
}

#[test]
fn directory_pages_are_shared_until_expiry_or_invalidation() {
    let dir = tempfile::tempdir().unwrap();
    let path = SecurityPolicy::to_wire_path(dir.path());
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let list = |path: &str| {
        env.session
            .list_dir_cached(path, true, true, false)
            .unwrap()
    };
    let first = list(&path);
    assert!(Arc::ptr_eq(&first, &list(&first.canonical_path)));
    fs::write(dir.path().join("new"), "data").unwrap();
    env.session
        .expire_idle(Instant::now() + Duration::from_secs(11));
    let next = list(&path);
    assert!(first.entries.is_empty());
    assert_eq!(next.entries.len(), 1);
    env.session.invalidate_dir_cache(&path);
    assert!(!Arc::ptr_eq(&next, &list(&next.canonical_path)));
    env.session.disconnect();
    assert!(
        env.session
            .list_dir_cached(&next.canonical_path, true, true, false)
            .is_err()
    );
}

#[test]
fn access_scope_read_only_and_data_dir_security() {
    let tmp = tempfile::tempdir().unwrap();
    let allowed = tmp.path().join("allowed");
    let forbidden = tmp.path().join("forbidden");
    fs::create_dir_all(&allowed).unwrap();
    fs::create_dir_all(&forbidden).unwrap();
    fs::write(allowed.join("ok.txt"), b"hello").unwrap();
    fs::write(forbidden.join("secret.txt"), b"top-secret").unwrap();

    let env = TestPeerEnv::new(
        AccessScope::RestrictedRoots {
            roots: vec![allowed.clone()],
        },
        false,
    );

    // GetRoots should show restricted mode & only `allowed`
    use super::protocol::{ListDirReq, MsgType};
    let roots = env
        .session
        .get_roots(Some(ListDirReq {
            path: String::new(),
            include_files: true,
            include_hidden: true,
            unlimited: false,
        }))
        .unwrap();
    assert!(roots.restricted);
    assert_eq!(roots.volumes.len(), 1);

    // Opening the default share must reuse the first page, even when
    // the wire path and canonical path differ (e.g. /tmp on macOS).
    env.server.state.set_drop_frame(Some(MsgType::ListDirResp));
    let cached = env
        .session
        .list_dir_cached(&roots.default_path, true, true, false)
        .unwrap();
    let pending = env.server.state.drop_frame.swap(0, Relaxed);
    assert_eq!(pending, MsgType::ListDirResp as u8);
    assert!(cached.entries.iter().any(|e| e.name == "ok.txt"));

    // Listing allowed works; listing forbidden or server data_dir fails
    let allowed_wire = SecurityPolicy::to_wire_path(&allowed);
    let forbidden_wire = SecurityPolicy::to_wire_path(&forbidden);
    let data_wire = SecurityPolicy::to_wire_path(&env.server_data);

    let listed = env
        .session
        .list_dir_cached(&allowed_wire, true, true, true)
        .unwrap();
    assert!(listed.entries.iter().any(|e| e.name == "ok.txt"));
    assert!(
        env.session
            .list_dir_cached(&forbidden_wire, true, true, true)
            .is_err()
    );
    assert!(
        env.session
            .list_dir_cached(&data_wire, true, true, true)
            .is_err()
    );

    // Mkdir works when writable
    let created = env.session.mkdir(&allowed_wire, "new_sub").unwrap();
    assert!(allowed.join("new_sub").is_dir());
    assert!(created.created_path.ends_with("new_sub"));

    // Hot-switch to ReadOnly -> mkdir must be rejected
    env.server.update_policy(
        true,
        AccessScope::RestrictedRoots {
            roots: vec![allowed.clone()],
        },
    );
    std::thread::sleep(Duration::from_millis(60));
    assert!(env.session.mkdir(&allowed_wire, "blocked_dir").is_err());
    assert!(!allowed.join("blocked_dir").exists());
}

#[test]
fn e2e_engine_mirror_twoway_and_content_compare() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let tmp = tempfile::tempdir().unwrap();
    let local_dir = tmp.path().join("local");
    let remote_dir = tmp.path().join("remote");
    fs::create_dir_all(local_dir.join("sub/nested")).unwrap();
    fs::create_dir_all(&remote_dir).unwrap();

    // Create 120 small files locally + 1 extra file on remote to test deletion
    for i in 0..120 {
        let p = if i % 3 == 0 {
            local_dir.join("sub/nested").join(format!("f_{i:03}.txt"))
        } else {
            local_dir.join(format!("root_{i:03}.txt"))
        };
        fs::write(&p, format!("payload-for-file-{i}-shadowfilesync")).unwrap();
    }
    fs::write(remote_dir.join("stale.txt"), b"should be deleted in mirror").unwrap();

    let remote_uri = format_peer_uri(
        &env.server_id.device_id,
        &SecurityPolicy::to_wire_path(&remote_dir),
    );

    // 1. Mirror Local -> Peer
    let mut job = Job::default();
    job.mode = Mode::Mirror;
    job.protection.deletion = Deletion::Permanent;
    job.pairs = vec![Pair {
        left: local_dir.display().to_string(),
        right: remote_uri.clone(),
        ..Default::default()
    }];

    let progress = Progress::default();
    let plan = engine::compare(job.clone(), &env.client_data, &progress).unwrap();
    let totals = engine::Totals::calculate(&plan.rows);
    assert_eq!(totals.right, 122); // 2 dirs + 120 files
    assert_eq!(totals.remove, 1); // stale.txt

    let applied = plan.apply(&progress).unwrap();
    assert_eq!(applied.right, 122);
    assert!(!remote_dir.join("stale.txt").exists());
    assert_eq!(
        fs::read_to_string(remote_dir.join("sub/nested/f_000.txt")).unwrap(),
        "payload-for-file-0-shadowfilesync"
    );

    // Re-compare must report 0 changes
    let plan2 = engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
    assert_eq!(engine::Totals::calculate(&plan2.rows).count, 0);

    // 2. Content Comparison (same size & same mtime, 1 byte differs -> detected via remote BatchHash!)
    let target_file = remote_dir.join("root_001.txt");
    let orig_mtime = fs::metadata(&target_file).unwrap().modified().unwrap();
    let mut altered = fs::read(&target_file).unwrap();
    altered[0] ^= 0x01;
    fs::write(&target_file, &altered).unwrap();
    let ft = filetime::FileTime::from_system_time(orig_mtime);
    filetime::set_file_mtime(&target_file, ft).unwrap();

    let mut content_job = job.clone();
    content_job.compare = Compare::Content;
    content_job.exact_content = true;
    let cplan = engine::compare(content_job, &env.client_data, &Progress::default()).unwrap();
    let ctotals = engine::Totals::calculate(&cplan.rows);
    assert_eq!(ctotals.count, 1);
    assert_eq!(ctotals.right, 1);
    cplan.apply(&Progress::default()).unwrap();
    assert_eq!(
        fs::read(&target_file).unwrap(),
        fs::read(local_dir.join("root_001.txt")).unwrap()
    );

    // 3. TwoWay Sync: add new file on remote & new file on local -> both sides converge
    let mut tw_job = job.clone();
    tw_job.mode = Mode::TwoWay;
    // Establish initial TwoWay baseline
    let base_plan =
        engine::compare(tw_job.clone(), &env.client_data, &Progress::default()).unwrap();
    base_plan.apply(&Progress::default()).unwrap();

    fs::write(local_dir.join("from_local.txt"), b"local addition").unwrap();
    fs::write(remote_dir.join("from_remote.txt"), b"remote addition").unwrap();

    let tw_plan = engine::compare(tw_job.clone(), &env.client_data, &Progress::default()).unwrap();
    let tw_totals = engine::Totals::calculate(&tw_plan.rows);
    assert_eq!(tw_totals.right, 1);
    assert_eq!(tw_totals.left, 1);
    tw_plan.apply(&Progress::default()).unwrap();

    assert_eq!(
        fs::read_to_string(remote_dir.join("from_local.txt")).unwrap(),
        "local addition"
    );
    assert_eq!(
        fs::read_to_string(local_dir.join("from_remote.txt")).unwrap(),
        "remote addition"
    );

    // Clean re-compare after TwoWay
    let clean_plan = engine::compare(tw_job, &env.client_data, &Progress::default()).unwrap();
    assert_eq!(engine::Totals::calculate(&clean_plan.rows).count, 0);
}

#[test]
fn e2e_large_file_transfer_and_delta_update() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let tmp = tempfile::tempdir().unwrap();
    let local_dir = tmp.path().join("local");
    let remote_dir = tmp.path().join("remote");
    fs::create_dir_all(&local_dir).unwrap();
    fs::create_dir_all(&remote_dir).unwrap();

    // 18 MiB pseudo-random incompressible file (above 16 MiB DELTA_MIN_FILE_SIZE)
    let size = 18 * 1024 * 1024usize;
    let mut data = vec![0u8; size];
    let mut state = 0x1234_5678_9abc_def0u64;
    for chunk in data.as_chunks_mut::<8>().0 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        chunk.copy_from_slice(&state.to_le_bytes());
    }
    fs::write(local_dir.join("disk.img"), &data).unwrap();

    let remote_uri = format_peer_uri(
        &env.server_id.device_id,
        &SecurityPolicy::to_wire_path(&remote_dir),
    );
    let mut job = Job::default();
    job.mode = Mode::Mirror;
    job.protection.deletion = Deletion::Permanent;
    job.pairs = vec![Pair {
        left: local_dir.display().to_string(),
        right: remote_uri.clone(),
        ..Default::default()
    }];

    // Initial full transfer
    let plan1 = engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
    plan1.apply(&Progress::default()).unwrap();
    assert_eq!(fs::read(remote_dir.join("disk.img")).unwrap(), data);

    // Modify only 4 KiB in the middle of the 18 MiB file and re-sync -> DeltaPatch kicks in!
    let sent_before = env.session.bytes_sent.load(Relaxed);
    for b in &mut data[5 * 1024 * 1024..5 * 1024 * 1024 + 4096] {
        *b ^= 0xAA;
    }
    fs::write(local_dir.join("disk.img"), &data).unwrap();
    // Bump mtime by 2s so Compare::Time picks it up immediately
    let now_plus = filetime::FileTime::from_unix_time(chrono::Utc::now().timestamp() + 2, 0);
    filetime::set_file_mtime(local_dir.join("disk.img"), now_plus).unwrap();

    // The desktop path should verify the delta on the receiver, even
    // when the commit receipt is lost. No file bytes need to come back.
    job.verify = true;
    let recv_before = env.session.bytes_recv.load(Relaxed);
    let plan2 = engine::compare(job, &env.client_data, &Progress::default()).unwrap();
    assert_eq!(engine::Totals::calculate(&plan2.rows).right, 1);
    env.server
        .state
        .set_drop_frame(Some(super::protocol::MsgType::FileReceipt));
    apply_like_desktop(&plan2);
    assert_eq!(env.server.state.drop_frame.load(Relaxed), 0);
    assert_eq!(env.session.bytes_recv.load(Relaxed), recv_before);

    let delta_sent = env.session.bytes_sent.load(Relaxed) - sent_before;
    // Delta wire transfer for a 4 KiB edit in an 18 MiB file must be well under 1 MiB!
    assert!(
        delta_sent < 1024 * 1024,
        "expected delta sync < 1 MiB, got {delta_sent} bytes"
    );
    assert_eq!(fs::read(remote_dir.join("disk.img")).unwrap(), data);
}

#[test]
fn stress_5000_small_files_scan_and_sync_no_leaks() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let tmp = tempfile::tempdir().unwrap();
    let local_dir = tmp.path().join("local_many");
    let remote_dir = tmp.path().join("remote_many");
    fs::create_dir_all(&local_dir).unwrap();
    fs::create_dir_all(&remote_dir).unwrap();

    for d in 0..50 {
        let sub = local_dir.join(format!("dir_{d:02}"));
        fs::create_dir_all(&sub).unwrap();
        for f in 0..100 {
            let content = format!("file-{d:02}-{f:03}-{}", "x".repeat(2048));
            fs::write(sub.join(format!("item_{f:03}.txt")), content).unwrap();
        }
    }

    let remote_uri = format_peer_uri(
        &env.server_id.device_id,
        &SecurityPolicy::to_wire_path(&remote_dir),
    );
    let mut job = Job::default();
    job.mode = Mode::Mirror;
    job.protection.deletion = Deletion::Permanent;
    job.pairs = vec![Pair {
        left: local_dir.display().to_string(),
        right: remote_uri,
        ..Default::default()
    }];

    let t0 = Instant::now();
    let plan = engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
    let scan_ms = t0.elapsed().as_millis();
    let totals = engine::Totals::calculate(&plan.rows);
    assert_eq!(totals.right, 5050); // 50 dirs + 5000 files

    let t1 = Instant::now();
    plan.apply(&Progress::default()).unwrap();
    let sync_ms = t1.elapsed().as_millis();
    eprintln!("Peer 5000 small files benchmark: scan={scan_ms}ms, sync={sync_ms}ms");

    // Verify zero leftover lock or .sfs_tmp files and 0 diff on rescan
    assert!(!remote_dir.join(".shadowfilesync/writer.lock").exists());
    for d in 0..50 {
        let sub = remote_dir.join(format!("dir_{d:02}"));
        let entries: Vec<_> = fs::read_dir(&sub).unwrap().filter_map(Result::ok).collect();
        assert_eq!(entries.len(), 100);
        for e in entries {
            let name = e.file_name().to_string_lossy().into_owned();
            assert!(!name.ends_with(".sfs_tmp"), "leaked temp file {name}");
        }
    }
    let rescan = engine::compare(job, &env.client_data, &Progress::default()).unwrap();
    assert_eq!(engine::Totals::calculate(&rescan.rows).count, 0);
}

#[test]
fn busy_peer_rejects_third_client_and_releases_lock_on_disconnect() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("lock_target");
    fs::create_dir_all(&dir).unwrap();
    let wire = SecurityPolicy::to_wire_path(&dir);

    let lock_id = env.session.acquire_lock(&wire).unwrap();
    assert!(dir.join(".shadowfilesync/writer.lock").exists());

    // A third peer attempting to connect while Controller A is connected must be rejected (ERR_BUSY)
    let third_id = LocalIdentity::generate_ephemeral().unwrap();
    let addr = std::net::SocketAddr::new(
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        env.server.listen_addr.port(),
    );
    let third_res = PeerSession::connect(&[addr], third_id, "Intruder".into(), None, |_| {});
    assert!(third_res.is_err());

    // Disconnect Controller A without explicitly calling release_lock -> server must clean up lock!
    let _ = lock_id;
    env.session.disconnect();
    let deadline = Instant::now() + Duration::from_secs(3);
    while dir.join(".shadowfilesync/writer.lock").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(
        !dir.join(".shadowfilesync/writer.lock").exists(),
        "lock file must be removed when controller disconnects"
    );
}

#[test]
fn rogue_server_cannot_bypass_pairing_when_unpinned() {
    use super::protocol::{
        Frame, HelloAckMsg, MsgType, PROTOCOL_VERSION, local_capabilities, read_frame, write_frame,
    };
    use super::transport::{build_server_config, handshake_server};
    use std::net::TcpListener;

    let rogue_id = LocalIdentity::generate_ephemeral().unwrap();
    let client_id = LocalIdentity::generate_ephemeral().unwrap();
    let server_cfg = build_server_config(&rogue_id).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let rogue_id_clone = rogue_id.clone();
    let rogue_thread = std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut hs = handshake_server(
            tcp,
            &rogue_id_clone,
            server_cfg,
            false,
            Duration::from_secs(5),
        )
        .unwrap();
        let req = read_frame(&mut hs.stream).unwrap();
        // Maliciously claim `authorized: true` even though client has never pinned us!
        let resp = HelloAckMsg {
            protocol_version: PROTOCOL_VERSION,
            capabilities: local_capabilities(),
            device_id: rogue_id_clone.device_id.clone(),
            device_name: "EvilHost".into(),
            os: super::identity::PeerOs::current(),
            form: super::identity::DeviceForm::current(),
            app_version: env!("CARGO_PKG_VERSION").into(),
            authorized: true,
            read_only: false,
            restricted: false,
            session_token: "forged-token".into(),
            max_buffer_bytes: 0,
            max_lanes: 0,
        };
        write_frame(
            &mut hs.stream,
            &Frame::json(MsgType::HelloAck, req.stream_id, &resp).unwrap(),
            false,
        )
        .unwrap();
    });

    let res = PeerSession::connect(&[addr], client_id, "Victim".into(), None, |_| {});
    let _ = rogue_thread.join();
    assert!(
        res.is_err(),
        "unpinned client must reject rogue server claiming authorized=true"
    );
}

#[test]
fn archive_version_folder_and_timestamp_tag_escape_blocked() {
    use super::fs_ops::archive_or_trash_file;
    use crate::model::Style;

    let tmp = tempfile::tempdir().unwrap();
    let allowed = tmp.path().join("allowed");
    let outside = tmp.path().join("outside");
    let data_dir = tmp.path().join("data_dir");
    fs::create_dir_all(&allowed).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(&data_dir).unwrap();
    let target = allowed.join("doc.txt");
    fs::write(&target, b"important").unwrap();

    let policy = SecurityPolicy::new(
        data_dir.clone(),
        AccessScope::RestrictedRoots {
            roots: vec![allowed.clone()],
        },
        false,
    );

    // 1. version_folder outside RestrictedRoots must fail
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let ok_pol = || Ok(());
    let outside_wire = SecurityPolicy::to_wire_path(&outside);
    assert!(
        archive_or_trash_file(
            &policy,
            &allowed,
            &target,
            "doc.txt",
            Deletion::Versions,
            &outside_wire,
            Style::Folder,
            "2026-01-01 120000",
            super::desktop_host().as_ref(),
            &cancel,
            &ok_pol,
        )
        .is_err()
    );
    assert!(
        target.exists(),
        "file must not be moved when version_folder is unauthorized"
    );

    // 2. version_folder pointing at data_dir must fail even under FullAccess
    let full_policy = SecurityPolicy::new(data_dir.clone(), AccessScope::FullAccess, false);
    let data_wire = SecurityPolicy::to_wire_path(&data_dir);
    assert!(
        archive_or_trash_file(
            &full_policy,
            &allowed,
            &target,
            "doc.txt",
            Deletion::Versions,
            &data_wire,
            Style::Folder,
            "2026-01-01 120000",
            super::desktop_host().as_ref(),
            &cancel,
            &ok_pol,
        )
        .is_err()
    );

    // 3. Malicious timestamp_tag containing path traversal must fail
    let vault = allowed.join("versions");
    fs::create_dir_all(&vault).unwrap();
    let vault_wire = SecurityPolicy::to_wire_path(&vault);
    for bad_tag in ["../escape", "a/b", "a\\b", "..", ".", ""] {
        assert!(
            archive_or_trash_file(
                &policy,
                &allowed,
                &target,
                "doc.txt",
                Deletion::Versions,
                &vault_wire,
                Style::Folder,
                bad_tag,
                super::desktop_host().as_ref(),
                &cancel,
                &ok_pol,
            )
            .is_err(),
            "bad timestamp_tag {bad_tag:?} must be rejected"
        );
    }
    assert!(target.exists());
}

#[test]
fn address_peer_uri_preserves_full_path_and_multi_pair_sync() {
    use crate::engine::remote::Address;

    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let parsed = Address::parse("peer://dev12345/home/user/docs").unwrap();
    assert_eq!(parsed.uri(), "peer://dev12345/home/user/docs");

    let tmp = tempfile::tempdir().unwrap();
    let local_a = tmp.path().join("local_a");
    let local_b = tmp.path().join("local_b");
    let remote_a = tmp.path().join("remote_a");
    let remote_b = tmp.path().join("remote_b");
    fs::create_dir_all(&local_a).unwrap();
    fs::create_dir_all(&local_b).unwrap();
    fs::create_dir_all(&remote_a).unwrap();
    fs::create_dir_all(&remote_b).unwrap();
    fs::write(local_a.join("a.txt"), b"alpha").unwrap();
    fs::write(local_b.join("b.txt"), b"beta").unwrap();

    let mut job = Job::default();
    job.mode = Mode::TwoWay;
    job.protection.deletion = Deletion::Permanent;
    job.pairs = vec![
        Pair {
            left: local_a.display().to_string(),
            right: format_peer_uri(
                &env.server_id.device_id,
                &SecurityPolicy::to_wire_path(&remote_a),
            ),
            ..Default::default()
        },
        Pair {
            left: local_b.display().to_string(),
            right: format_peer_uri(
                &env.server_id.device_id,
                &SecurityPolicy::to_wire_path(&remote_b),
            ),
            ..Default::default()
        },
    ];

    let plan = engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(fs::read_to_string(remote_a.join("a.txt")).unwrap(), "alpha");
    assert_eq!(fs::read_to_string(remote_b.join("b.txt")).unwrap(), "beta");

    let plan2 = engine::compare(job, &env.client_data, &Progress::default()).unwrap();
    assert_eq!(engine::Totals::calculate(&plan2.rows).count, 0);
}

#[test]
fn full_access_allows_ancestors_of_data_dir_but_hides_and_blocks_data_dir() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let parent = env.server_data.parent().unwrap();
    let parent_wire = SecurityPolicy::to_wire_path(parent);
    let data_wire = SecurityPolicy::to_wire_path(&env.server_data);
    let data_name = env
        .server_data
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();

    // Parent directory (ancestor of server_data) MUST be browsable under FullAccess
    let listed = env
        .session
        .list_dir_cached(&parent_wire, true, true, true)
        .unwrap();
    assert!(
        !listed.entries.iter().any(|e| e.name == data_name),
        "server data_dir must be filtered out from directory listings"
    );

    // Direct listing of server_data itself MUST be denied
    assert!(
        env.session
            .list_dir_cached(&data_wire, true, true, true)
            .is_err()
    );
}

#[test]
fn sync_creates_missing_remote_target_root_and_verifies_when_enabled() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let tmp = tempfile::tempdir().unwrap();
    let local_dir = tmp.path().join("src_local");
    let missing_remote = tmp.path().join("does_not_exist_yet/nested_target");
    fs::create_dir_all(&local_dir).unwrap();
    for i in 0..8 {
        fs::write(
            local_dir.join(format!("v_{i}.txt")),
            format!("verify-payload-{i}"),
        )
        .unwrap();
    }

    let mut job = Job::default();
    job.mode = Mode::Mirror;
    job.verify = true;
    job.protection.deletion = Deletion::Permanent;
    job.pairs = vec![Pair {
        left: local_dir.display().to_string(),
        right: format_peer_uri(
            &env.server_id.device_id,
            &SecurityPolicy::to_wire_path(&missing_remote),
        ),
        ..Default::default()
    }];

    let progress = Progress::default();
    let plan = engine::compare(job, &env.client_data, &progress).unwrap();
    let applied = plan.apply(&progress).unwrap();
    assert!(missing_remote.is_dir());
    assert_eq!(applied.right, 8);
    let expected_bytes: u64 = (0..8)
        .map(|i| format!("verify-payload-{i}").len() as u64)
        .sum();
    assert_eq!(
        progress.verified.load(Relaxed),
        expected_bytes,
        "job.verify=true must verify all bytes of uploaded peer files"
    );
    for i in 0..8 {
        assert_eq!(
            fs::read_to_string(missing_remote.join(format!("v_{i}.txt"))).unwrap(),
            format!("verify-payload-{i}")
        );
    }
}

#[test]
fn non_empty_dir_delete_is_skipped_and_mtime_nsec_checked() {
    use super::protocol::{BatchDeleteItem, BatchDeleteReq, BatchValidateReq, ValidateItemReq};
    use crate::model::Style;

    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let non_empty = root.join("keep_me");
    fs::create_dir_all(&non_empty).unwrap();
    fs::write(non_empty.join("inside.txt"), b"hello").unwrap();
    let fpath = root.join("precise.txt");
    fs::write(&fpath, b"12345").unwrap();

    let root_wire = SecurityPolicy::to_wire_path(&root);
    let del_resp = env
        .session
        .batch_delete(&BatchDeleteReq {
            retain: false,
            continue_on_error: false,
            root_path: root_wire.clone(),
            deletion: Deletion::Permanent,
            version_folder: String::new(),
            version_style: Style::Folder,
            timestamp_tag: String::new(),
            items: vec![BatchDeleteItem {
                expected_file_id: 0,
                expected_hash: None,
                op_id: 1,
                rel_path: "keep_me".into(),
                is_dir: true,
                expected_size: 0,
                expected_mtime_sec: 0,
                expected_mtime_nsec: 0,
            }],
        })
        .unwrap();
    assert_eq!(del_resp.len(), 1);
    assert!(del_resp[0].ok);
    assert!(
        del_resp[0].skipped,
        "non-empty dir must report skipped=true"
    );
    assert!(non_empty.is_dir());

    // Validate sub-second mtime change detection
    let meta = fs::metadata(&fpath).unwrap();
    let (sec, nsec) = super::fs_ops::system_time_to_sec_nsec(meta.modified().unwrap());
    let wrong_nsec = if nsec == 0 { 500_000_000 } else { 0 };
    let val = env
        .session
        .batch_validate(
            &BatchValidateReq {
                root_path: root_wire,
                items: vec![
                    ValidateItemReq {
                        expected_hash: None,
                        expected_file_id: 0,
                        op_id: 10,
                        rel_path: "precise.txt".into(),
                        expect_exists: true,
                        expect_dir: false,
                        expect_size: 5,
                        expect_mtime_sec: sec,
                        expect_mtime_nsec: nsec,
                        seconds_only: false,
                        expect_symlink: false,
                    },
                    ValidateItemReq {
                        expected_hash: None,
                        expected_file_id: 0,
                        op_id: 11,
                        rel_path: "precise.txt".into(),
                        expect_exists: true,
                        expect_dir: false,
                        expect_size: 5,
                        expect_mtime_sec: sec,
                        expect_mtime_nsec: wrong_nsec,
                        seconds_only: false,
                        expect_symlink: false,
                    },
                ],
            },
            false,
        )
        .unwrap();
    assert!(
        !val.mismatches.iter().any(|m| m.op_id == 10),
        "exact mtime sec+nsec must match"
    );
    assert!(
        val.mismatches.iter().any(|m| m.op_id == 11),
        "sub-second mtime difference must report mismatch"
    );
}

#[cfg(unix)]
#[test]
fn unix_executable_mode_preserved_on_peer_sync() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let tmp = tempfile::tempdir().unwrap();
    let local_dir = tmp.path().join("local_exec");
    let remote_dir = tmp.path().join("remote_exec");
    fs::create_dir_all(&local_dir).unwrap();
    fs::create_dir_all(&remote_dir).unwrap();

    let script = local_dir.join("run.sh");
    fs::write(&script, b"#!/bin/sh\necho hi\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    let mut job = Job::default();
    job.mode = Mode::Mirror;
    job.protection.deletion = Deletion::Permanent;
    job.pairs = vec![Pair {
        left: local_dir.display().to_string(),
        right: format_peer_uri(
            &env.server_id.device_id,
            &SecurityPolicy::to_wire_path(&remote_dir),
        ),
        ..Default::default()
    }];

    let plan = engine::compare(job, &env.client_data, &Progress::default()).unwrap();
    plan.apply(&Progress::default()).unwrap();

    let remote_mode = fs::metadata(remote_dir.join("run.sh"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(remote_mode, 0o755, "executable mode bits must be preserved");
}

#[test]
fn manual_address_parsing_ipv4_and_ipv6() {
    use super::discovery::DEFAULT_TCP_PORT;
    use super::parse_manual_socket_addrs;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    let a1 = parse_manual_socket_addrs("192.168.1.5").unwrap();
    assert_eq!(
        a1,
        vec![SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5)),
            DEFAULT_TCP_PORT
        )]
    );

    let a2 = parse_manual_socket_addrs("192.168.1.5:50000").unwrap();
    assert_eq!(
        a2,
        vec![SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5)),
            50000
        )]
    );

    let a3 = parse_manual_socket_addrs("[::1]").unwrap();
    assert_eq!(
        a3,
        vec![SocketAddr::new(
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            DEFAULT_TCP_PORT
        )]
    );

    let a4 = parse_manual_socket_addrs("[::1]:54321").unwrap();
    assert_eq!(
        a4,
        vec![SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 54321)]
    );
}

#[test]
fn short_id_utf8_safe_and_peer_uri_rejects_non_ascii_id() {
    use super::identity::short_id;
    use super::parse_peer_uri;

    // Must never panic on multibyte UTF-8 strings
    assert_eq!(short_id("我的电脑"), "我的电脑");
    assert_eq!(short_id("我的电脑测试设备名"), "我的电脑-测试设备");
    assert_eq!(short_id("abcdef123456"), "abcd-ef12");
    assert!(parse_peer_uri("peer://我的电脑/docs").is_none());
    assert!(parse_peer_uri("peer://abc123def/docs").is_some());
}

#[test]
fn manual_connect_to_trusted_peer_and_asymmetric_trust_re_pairing() {
    let tmp = tempfile::tempdir().unwrap();
    let sdata = tmp.path().join("s");
    let cdata = tmp.path().join("c");
    fs::create_dir_all(&sdata).unwrap();
    fs::create_dir_all(&cdata).unwrap();

    let sid = LocalIdentity::load_or_create(&sdata).unwrap();
    let cid = LocalIdentity::load_or_create(&cdata).unwrap();
    let mut store = PeerStore::default();
    store.device_name = "PeerB".into();
    store.auto_accept_trusted = true;
    store.trust_peer(
        cid.device_id.clone(),
        &cid.pubkey,
        "PeerA".into(),
        super::identity::PeerOs::current(),
        None,
    );

    let (pair_tx, pair_rx) = crossbeam_channel::bounded::<IncomingPairPrompt>(4);
    let mut server = PeerServerHandle::start(
        0,
        sid.clone(),
        Arc::new(RwLock::new(store)),
        sdata,
        super::desktop_host(),
        pair_tx,
        Arc::new(|_| {}),
    )
    .unwrap();
    let addr = std::net::SocketAddr::new(
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        server.listen_addr.port(),
    );

    // 1. Manual IP connect (expected_pubkey = None) when local store trusts server -> auto-connects!
    let sid_pub = sid.pubkey;
    let sid_id = sid.device_id.clone();
    let sess = PeerSession::connect_cancellable(
        &[addr],
        cid.clone(),
        "PeerA".into(),
        0,
        None,
        move |dev, pk| dev == sid_id && *pk == sid_pub,
        None,
        None,
        Arc::new(super::flow::Budget::new(super::flow::DEFAULT_MIB)),
        super::desktop_host(),
        |_| panic!("trusted manual IP reconnect must not prompt"),
    )
    .unwrap();
    assert!(sess.ping().is_ok());
    sess.disconnect();
    std::thread::sleep(Duration::from_millis(80));

    // 2. Asymmetric trust (client forgot trust, server still trusts client) -> server MUST force
    // interactive SAS pairing instead of failing with untrusted auto-auth error!
    let accept_thread = std::thread::spawn({
        let rx = pair_rx.clone();
        move || {
            let prompt = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            prompt
                .respond
                .send(UserPairReply {
                    accepted: true,
                    remember_trust: true,
                    read_only: false,
                    access_scope: AccessScope::FullAccess,
                })
                .unwrap();
        }
    });
    let prompted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let prompted_bg = prompted.clone();
    let sess2 = PeerSession::connect_cancellable(
        &[addr],
        cid,
        "PeerA".into(),
        0,
        None,
        |_, _| false,
        None,
        None,
        Arc::new(super::flow::Budget::new(super::flow::DEFAULT_MIB)),
        super::desktop_host(),
        move |_| {
            prompted_bg.store(true, Relaxed);
        },
    )
    .unwrap();
    accept_thread.join().unwrap();
    assert!(
        prompted.load(Relaxed),
        "asymmetric trust must go through SAS pairing"
    );
    assert!(sess2.ping().is_ok());
    sess2.disconnect();
    server.stop_all();
}

#[test]
fn idle_controller_receives_status_event_and_disconnect_in_background() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    assert!(!env.session.read_only.load(Relaxed));
    assert_eq!(env.session.policy_epoch.load(Relaxed), 0);

    // Toggle ReadOnly on server while controller is completely idle (no RPCs sent!)
    env.server.update_policy(true, AccessScope::FullAccess);
    let deadline = Instant::now() + Duration::from_secs(3);
    while !env.session.read_only.load(Relaxed) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(
        env.session.read_only.load(Relaxed),
        "idle controller must receive StatusEvent ReadOnly update"
    );
    assert!(env.session.policy_epoch.load(Relaxed) >= 1);

    // Disconnect from server side while controller is idle -> alive flips to false promptly!
    env.server.disconnect_controller();
    let deadline = Instant::now() + Duration::from_secs(3);
    while env.session.alive.load(Relaxed) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(
        !env.session.alive.load(Relaxed),
        "idle controller must detect server disconnect promptly"
    );
}

#[test]
fn peer_missing_root_under_restricted_roots_and_versions_sync() {
    let tmp = tempfile::tempdir().unwrap();
    let allowed = tmp.path().join("allowed_share");
    let local_dir = tmp.path().join("local_src");
    fs::create_dir_all(&allowed).unwrap();
    fs::create_dir_all(&local_dir).unwrap();
    fs::write(local_dir.join("notes.txt"), b"v1").unwrap();

    let env = TestPeerEnv::new(
        AccessScope::RestrictedRoots {
            roots: vec![allowed.clone()],
        },
        false,
    );

    // Missing nested target inside RestrictedRoots (must NOT fail trying to stat `/`)
    let target = allowed.join("nested/project");
    let mut job = Job::default();
    job.mode = Mode::Mirror;
    job.protection.deletion = Deletion::Versions;
    job.pairs = vec![Pair {
        left: local_dir.display().to_string(),
        right: format_peer_uri(
            &env.server_id.device_id,
            &SecurityPolicy::to_wire_path(&target),
        ),
        ..Default::default()
    }];

    let plan1 = engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
    plan1.apply(&Progress::default()).unwrap();
    assert_eq!(fs::read_to_string(target.join("notes.txt")).unwrap(), "v1");

    // Overwrite notes.txt -> old v1 must be archived in `.shadowfilesync/versions`!
    fs::write(local_dir.join("notes.txt"), b"v2-updated").unwrap();
    let future = filetime::FileTime::from_unix_time(chrono::Utc::now().timestamp() + 5, 0);
    filetime::set_file_mtime(local_dir.join("notes.txt"), future).unwrap();

    let plan2 = engine::compare(job, &env.client_data, &Progress::default()).unwrap();
    plan2.apply(&Progress::default()).unwrap();
    assert_eq!(
        fs::read_to_string(target.join("notes.txt")).unwrap(),
        "v2-updated"
    );
    assert!(
        target.join(".shadowfilesync/versions").is_dir(),
        "Deletion::Versions must archive previous remote version into .shadowfilesync/versions"
    );
}

#[cfg(unix)]
#[test]
fn batch_move_does_not_clobber_different_case_file_on_case_sensitive_fs() {
    use super::protocol::{BatchMoveItem, BatchMoveReq};

    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("case_test");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("foo.txt"), b"lower").unwrap();
    fs::write(root.join("Foo.txt"), b"upper-precious").unwrap();

    // Only assert on case-sensitive filesystems where both files actually coexist
    if fs::read(root.join("foo.txt")).unwrap() != fs::read(root.join("Foo.txt")).unwrap() {
        let outcomes = env
            .session
            .batch_move(&BatchMoveReq {
                root_path: SecurityPolicy::to_wire_path(&root),
                items: vec![BatchMoveItem {
                    expected: None,
                    op_id: 1,
                    from_rel: "foo.txt".into(),
                    to_rel: "Foo.txt".into(),
                    is_dir: false,
                }],
            })
            .unwrap();
        assert!(
            !outcomes[0].ok,
            "must refuse to overwrite unrelated different-case file"
        );
        assert_eq!(fs::read(root.join("Foo.txt")).unwrap(), b"upper-precious");
        assert_eq!(fs::read(root.join("foo.txt")).unwrap(), b"lower");
    }
}

#[test]
fn peer_manager_closes_listener_when_serving_ends_while_view_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let sdata = tmp.path().join("mgr_s");
    let cdata = tmp.path().join("mgr_c");
    fs::create_dir_all(&sdata).unwrap();
    fs::create_dir_all(&cdata).unwrap();

    let cid = LocalIdentity::load_or_create(&cdata).unwrap();
    let mut mgr = super::PeerManager::new(sdata.clone());
    {
        let mut s = mgr.store.write().unwrap();
        s.auto_accept_trusted = true;
        s.trust_peer(
            cid.device_id.clone(),
            &cid.pubkey,
            "Ctrl".into(),
            super::identity::PeerOs::current(),
            None,
        );
        s.save(&sdata).unwrap();
    }

    // Idle before opening peer view -> no listener
    assert!(mgr.listen_port().is_none());
    mgr.enter_peer_view();
    let port = mgr
        .listen_port()
        .expect("listener must start when entering peer view");
    let addr = std::net::SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), port);

    let sess = PeerSession::connect_cancellable(
        &[addr],
        cid,
        "Ctrl".into(),
        0,
        None,
        |_, _| true,
        None,
        None,
        Arc::new(super::flow::Budget::new(super::flow::DEFAULT_MIB)),
        super::desktop_host(),
        |_| panic!("trusted controller should auto-connect"),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !mgr.is_serving() && Instant::now() < deadline {
        mgr.poll();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(mgr.is_serving());

    // User closes peer view while serving -> stays serving (discovery stops, listener stays for data lanes)
    mgr.leave_peer_view();
    assert!(mgr.is_serving());
    assert!(!mgr.is_discovering());

    // Controller disconnects -> next poll MUST close TCP listener completely!
    sess.disconnect();
    let deadline = Instant::now() + Duration::from_secs(3);
    while mgr.listen_port().is_some() && Instant::now() < deadline {
        mgr.poll();
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(
        mgr.listen_port().is_none(),
        "TCP listener must close automatically after serving ends when peer view is closed"
    );
}

#[test]
fn peer_list_dir_engine_preserves_nsec_and_version_restore_e2e() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let tmp = tempfile::tempdir().unwrap();
    let local_dir = tmp.path().join("r3_local");
    let remote_dir = tmp.path().join("r3_remote");
    fs::create_dir_all(&local_dir).unwrap();
    fs::create_dir_all(&remote_dir).unwrap();

    // 1. Create a file with explicit non-zero sub-second mtime and sync with Deletion::Versions
    let local_file = local_dir.join("subsec.txt");
    fs::write(&local_file, b"v1-original").unwrap();
    let ft1 = filetime::FileTime::from_unix_time(1_700_000_000, 123_456_000);
    filetime::set_file_mtime(&local_file, ft1).unwrap();

    let remote_wire = SecurityPolicy::to_wire_path(&remote_dir);
    let mut job = Job::default();
    job.mode = Mode::Mirror;
    job.protection.deletion = Deletion::Versions;
    job.pairs = vec![Pair {
        left: local_dir.display().to_string(),
        right: format_peer_uri(&env.server_id.device_id, &remote_wire),
        ..Default::default()
    }];

    let plan1 = engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
    plan1.apply(&Progress::default()).unwrap();

    // Verify list_dir_engine preserves exact sub-second mtime and never truncates
    let expected_nsec = super::fs_ops::system_time_to_sec_nsec(
        fs::metadata(remote_dir.join("subsec.txt"))
            .unwrap()
            .modified()
            .unwrap(),
    )
    .1;
    let listed = env.session.list_dir_engine(&remote_wire).unwrap();
    assert!(!listed.truncated);
    let entry = listed
        .entries
        .iter()
        .find(|e| e.name == "subsec.txt")
        .unwrap();
    assert_eq!(entry.modified_nsec, expected_nsec);

    // 2. Overwrite file with v2 -> archives v1 with sub-second mtime
    fs::write(&local_file, b"v2-newer").unwrap();
    let ft2 = filetime::FileTime::from_unix_time(1_700_000_100, 654_321_000);
    filetime::set_file_mtime(&local_file, ft2).unwrap();
    let plan2 = engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
    plan2.apply(&Progress::default()).unwrap();
    assert_eq!(
        fs::read_to_string(remote_dir.join("subsec.txt")).unwrap(),
        "v2-newer"
    );

    // 3. List archived versions on Peer and restore v1 back onto Peer!
    let versions = engine::versions::list(&job, 0, &env.client_data).unwrap();
    assert!(
        !versions.is_empty(),
        "versions::list must discover archived Peer versions"
    );
    let restored_uri = versions[0]
        .restore(&env.client_data, &Progress::default())
        .unwrap();
    let (_, restored_wire) = super::parse_peer_uri(&restored_uri.to_string_lossy()).unwrap();
    let restored_local = SecurityPolicy::parse_wire_path(&restored_wire).unwrap();
    assert_eq!(
        fs::read_to_string(&restored_local).unwrap(),
        "v1-original",
        "restoring Peer version with sub-second mtime must succeed with exact content"
    );

    // 4. Exclusive mkdir fails when directory already exists
    env.session.mkdir(&remote_wire, "exclusive_dir").unwrap();
    assert!(remote_dir.join("exclusive_dir").is_dir());
    assert!(env.session.mkdir(&remote_wire, "exclusive_dir").is_err());
}

#[test]
fn wide_directory_chunks_over_2048_entries_and_non_recursive_scan_works() {
    use super::protocol::ScanTreeReq;
    use crate::model::{Filters, LinkMode};

    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let tmp = tempfile::tempdir().unwrap();
    let wide = tmp.path().join("wide_dir");
    let nested = wide.join("nested_child");
    fs::create_dir_all(&nested).unwrap();
    fs::write(
        nested.join("deep.txt"),
        b"should_not_appear_in_non_recursive",
    )
    .unwrap();
    for i in 0..2500 {
        fs::write(wide.join(format!("item_{i:04}.txt")), b"x").unwrap();
    }

    let wide_wire = SecurityPolicy::to_wire_path(&wide);
    let mut non_rec_count = 0usize;
    let mut chunk_batches = 0usize;
    env.session
        .scan_tree(
            &ScanTreeReq {
                root_path: wide_wire.clone(),
                filters: Filters::default(),
                link_mode: LinkMode::Exclude,
                need_file_id: true,
                sub_path: String::new(),
                non_recursive: true,
            },
            &Progress::default(),
            |_: &mut (), batches| {
                for b in batches {
                    chunk_batches += 1;
                    assert!(
                        b.rel_path.is_empty(),
                        "non_recursive scan must not descend into subdirectories"
                    );
                    non_rec_count += b.entries.len();
                }
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(non_rec_count, 2501); // 2500 files + 1 nested_child dir
    assert!(
        chunk_batches >= 2,
        "wide directory >2048 entries must be flushed across multiple chunks"
    );

    // Full recursive scan via engine::compare must merge chunked batches cleanly
    let local_dst = tmp.path().join("local_empty");
    fs::create_dir_all(&local_dst).unwrap();
    let mut job = Job::default();
    job.mode = Mode::Mirror;
    job.pairs = vec![Pair {
        left: format_peer_uri(&env.server_id.device_id, &wide_wire),
        right: local_dst.display().to_string(),
        ..Default::default()
    }];
    let plan = engine::compare(job, &env.client_data, &Progress::default()).unwrap();
    assert_eq!(engine::Totals::calculate(&plan.rows).right, 2502); // 2500 files + nested_child + deep.txt
}

#[cfg(unix)]
#[test]
fn peer_symlinks_are_excluded_cleanly_in_mirror_and_twoway_sync() {
    use std::os::unix::fs::symlink;

    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let tmp = tempfile::tempdir().unwrap();
    let local_dir = tmp.path().join("sym_local");
    let remote_dir = tmp.path().join("sym_remote");
    fs::create_dir_all(&local_dir).unwrap();
    fs::create_dir_all(&remote_dir).unwrap();

    fs::write(local_dir.join("normal.txt"), b"hello").unwrap();
    fs::write(remote_dir.join("target.txt"), b"real").unwrap();
    symlink(
        remote_dir.join("target.txt"),
        remote_dir.join("link_on_peer"),
    )
    .unwrap();

    let remote_uri = format_peer_uri(
        &env.server_id.device_id,
        &SecurityPolicy::to_wire_path(&remote_dir),
    );

    // 1. Peer -> Local Mirror: excluded symlink must NOT enter plan or fail apply
    let mut job_p2l = Job::default();
    job_p2l.mode = Mode::Mirror;
    job_p2l.protection.deletion = Deletion::Permanent;
    job_p2l.pairs = vec![Pair {
        left: remote_uri.clone(),
        right: local_dir.display().to_string(),
        ..Default::default()
    }];
    let plan1 = engine::compare(job_p2l, &env.client_data, &Progress::default()).unwrap();
    assert!(
        !plan1
            .rows
            .iter()
            .any(|r| r.rel == std::path::Path::new("link_on_peer")),
        "excluded symlink must not appear as a syncable row"
    );
    plan1.apply(&Progress::default()).unwrap();
    assert!(!local_dir.join("link_on_peer").exists());
    assert_eq!(
        fs::read_to_string(local_dir.join("target.txt")).unwrap(),
        "real"
    );

    // 2. Local -> Peer Mirror: excluded symlink on Peer must NOT be deleted!
    let mut job_l2p = Job::default();
    job_l2p.mode = Mode::Mirror;
    job_l2p.protection.deletion = Deletion::Permanent;
    job_l2p.pairs = vec![Pair {
        left: local_dir.display().to_string(),
        right: remote_uri,
        ..Default::default()
    }];
    let plan2 = engine::compare(job_l2p, &env.client_data, &Progress::default()).unwrap();
    plan2.apply(&Progress::default()).unwrap();
    assert!(
        fs::symlink_metadata(remote_dir.join("link_on_peer")).is_ok(),
        "excluded symlink on Peer must be preserved during Local -> Peer Mirror"
    );
}

fn mirror_pair(env: &TestPeerEnv, local: &std::path::Path, remote: &std::path::Path) -> Job {
    let mut job = Job::default();
    job.mode = Mode::Mirror;
    job.protection.deletion = Deletion::Permanent;
    job.pairs = vec![Pair {
        left: local.display().to_string(),
        right: format_peer_uri(
            &env.server_id.device_id,
            &SecurityPolicy::to_wire_path(remote),
        ),
        ..Default::default()
    }];
    job
}

#[test]
fn peer_time_compare_checks_content_for_precision_loss_without_hiding_edits() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    fs::create_dir_all(local.join("café")).unwrap();
    fs::create_dir_all(remote.join("cafe\u{301}")).unwrap();
    for (dir, ns) in [
        (local.join("café"), 123_456_789),
        (remote.join("cafe\u{301}"), 123_456_000),
    ] {
        for name in ["same", "edited", "empty"] {
            let path = dir.join(name);
            let data = match name {
                "edited" if ns == 123_456_000 => "edit",
                "empty" => "",
                _ => "data",
            };
            fs::write(&path, data).unwrap();
            filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(1_700_000_000, ns))
                .unwrap();
        }
    }
    let job = mirror_pair(&env, &local, &remote);
    let plan = engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
    assert_eq!(engine::Totals::calculate(&plan.rows).right, 1);
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(
        fs::read(remote.join("cafe\u{301}/edited")).unwrap(),
        b"data"
    );
    let again = engine::compare(job, &env.client_data, &Progress::default()).unwrap();
    assert_eq!(engine::Totals::calculate(&again.rows).count, 0);
}

#[test]
fn peer_content_preflight_refuses_same_metadata_overwrite_and_delete() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    fs::create_dir_all(&local).unwrap();
    fs::create_dir_all(&remote).unwrap();
    let mut job = mirror_pair(&env, &local, &remote);
    job.compare = Compare::Content;
    for delete in [false, true] {
        let file = remote.join("a");
        fs::write(&file, b"old").unwrap();
        if delete {
            job.mode = Mode::TwoWay;
            fs::write(local.join("a"), b"old").unwrap();
            engine::compare(job.clone(), &env.client_data, &Progress::default())
                .unwrap()
                .apply(&Progress::default())
                .unwrap();
            fs::remove_file(local.join("a")).unwrap();
        } else {
            fs::write(local.join("a"), b"new").unwrap();
        }
        let original = fs::metadata(&file).unwrap().modified().unwrap();
        let plan = engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
        assert_eq!(engine::Totals::calculate(&plan.rows).count, 1);
        fs::write(&file, b"!!!").unwrap();
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(original)
            .unwrap();
        assert!(plan.apply(&Progress::default()).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"!!!");
    }
}

#[test]
fn peer_control_recovers_lost_mutation_receipt_without_replaying_or_dropping_lock() {
    use super::protocol::{BatchMoveItem, BatchMoveReq, MsgType};
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let dir = env._tmp.path().join("locked");
    fs::create_dir_all(&dir).unwrap();
    let root = SecurityPolicy::to_wire_path(&dir);
    fs::write(dir.join("before"), "once").unwrap();
    let lock = env.session.acquire_lock(&root).unwrap();
    env.server
        .state
        .set_drop_frame(Some(MsgType::BatchMoveResp));
    let results = env
        .session
        .batch_move(&BatchMoveReq {
            root_path: root.clone(),
            items: vec![BatchMoveItem {
                op_id: 42,
                from_rel: "before".into(),
                to_rel: "after".into(),
                is_dir: false,
                expected: None,
            }],
        })
        .unwrap();
    assert!(results[0].ok, "{}", results[0].error);
    assert_eq!(fs::read(dir.join("after")).unwrap(), b"once");
    assert!(env.session.acquire_lock(&root).is_err());
    env.session.release_lock(lock);
    assert!(!dir.join(".shadowfilesync/writer.lock").exists());
    assert!(env.session.ping().is_ok());
}

#[test]
fn peer_data_lane_recovers_partial_streams_and_lost_receipts() {
    use super::protocol::MsgType;
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    env.session.budget.resize(4);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    fs::create_dir_all(&local).unwrap();
    fs::create_dir_all(&remote).unwrap();
    let job = mirror_pair(&env, &local, &remote);
    for (i, kind) in [
        MsgType::FileReceipt,
        MsgType::FileChunk,
        MsgType::FileReceipt,
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("f{i}");
        let data = vec![i as u8; if i == 0 { 200 } else { 4 * 1024 * 1024 + 1 }];
        fs::write(local.join(&name), &data).unwrap();
        let plan = engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
        env.server.state.set_drop_frame(Some(kind));
        let p = Progress::default();
        plan.apply(&p).unwrap();
        assert_eq!(p.bytes.load(Relaxed), data.len() as u64);
        assert!(p.retries.load(Relaxed) > 0);
        assert!(fs::read(remote.join(&name)).unwrap() == data);
    }
    fs::remove_file(local.join("f1")).unwrap();
    let mut reverse = job;
    reverse.mode = Mode::Reverse;
    let plan = engine::compare(reverse, &env.client_data, &Progress::default()).unwrap();
    env.server.state.set_drop_frame(Some(MsgType::FetchOpen));
    let p = Progress::default();
    plan.apply(&p).unwrap();
    assert!(p.retries.load(Relaxed) > 0);
    assert!(fs::read(remote.join("f1")).unwrap() == fs::read(local.join("f1")).unwrap());
    assert_eq!(fs::read_dir(remote).unwrap().count(), 3);
}

#[cfg(unix)]
#[test]
fn peer_mirror_rejects_replaced_root_even_when_directory_locks_are_off() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    fs::create_dir(&local).unwrap();
    fs::create_dir(&remote).unwrap();
    fs::write(local.join("precious"), "keep").unwrap();
    let mut job = mirror_pair(&env, &local, &remote);
    let pair = &mut job.pairs[0];
    std::mem::swap(&mut pair.left, &mut pair.right);
    job.lock_directories = false;
    let plan = engine::compare(job, &env.client_data, &Progress::default()).unwrap();
    assert_eq!(engine::Totals::calculate(&plan.rows).count, 1);
    fs::rename(&remote, remote.with_extension("saved")).unwrap();
    fs::create_dir(&remote).unwrap();
    assert!(plan.apply(&Progress::default()).is_err());
    assert_eq!(fs::read(local.join("precious")).unwrap(), b"keep");
}

fn apply_like_desktop(plan: &engine::Plan) -> engine::Totals {
    timed_desktop_apply(plan, None).0
}

fn timed_desktop_apply(
    plan: &engine::Plan,
    received: Option<(&std::sync::atomic::AtomicU64, u64)>,
) -> (engine::Totals, Duration) {
    let start_received = received.map_or(0, |(n, _)| n.load(Relaxed));
    let p = Progress::default();
    p.enable_questions();
    std::thread::scope(|scope| {
        let task = scope.spawn(|| plan.apply(&p));
        let mut transfer = None;
        let mut elapsed = Duration::ZERO;
        let mut last_bytes = 0;
        let mut last_update = Duration::ZERO;
        let mut gaps = Vec::new();
        let mut first_received = None;
        let mut committed_halfway = None;
        while !task.is_finished() {
            if p.phase() == engine::Phase::Transferring {
                elapsed = transfer.get_or_insert_with(Instant::now).elapsed();
                let bytes = p.bytes.load(Relaxed);
                if let Some((counter, total)) = received {
                    let n = counter.load(Relaxed).saturating_sub(start_received);
                    if bytes > 0 {
                        first_received.get_or_insert(n);
                    }
                    if n >= total / 2 {
                        committed_halfway.get_or_insert(bytes);
                    }
                }
                if bytes > last_bytes {
                    gaps.push(elapsed - last_update);
                    last_update = elapsed;
                    last_bytes = bytes;
                }
            }
            if let Some(issue) = p.file_issue() {
                issue.answer(engine::Decision::Cancel);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        if !gaps.is_empty() {
            let first = gaps[0];
            gaps.sort_unstable();
            eprintln!(
                "Transfer {elapsed:?}, {} observed updates, first {first:?}, gap p95 {:?}, max {:?}",
                gaps.len(),
                gaps[gaps.len() * 95 / 100],
                gaps.last().unwrap()
            );
        }
        if let Some((_, total)) = received
            && let (Some(first_received), Some(committed_halfway)) =
                (first_received, committed_halfway)
            && total > 0
        {
            eprintln!(
                "Wire payload received at first observed commit {:.1}%, committed at halfway {:.1}%",
                100. * first_received as f64 / total as f64,
                100. * committed_halfway as f64 / total as f64
            );
        }
        (task.join().unwrap().unwrap(), elapsed)
    })
}

#[test]
fn peer_desktop_small_files_bidirectional() {
    let rtt_ms = std::env::var("SFS_BENCH_RTT_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
        .min(1000);
    let env = TestPeerEnv::with_rtt(AccessScope::FullAccess, false, rtt_ms);
    if let Some(mib) = std::env::var("SFS_BENCH_MIB")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        env.session.budget.resize(mib);
    }
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    let groups = std::env::var("SFS_BENCH_DIRS")
        .ok()
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(4);
    fs::create_dir(&remote).unwrap();
    let random = std::env::var_os("SFS_BENCH_RANDOM").is_some();
    for dir in 0..groups {
        let parent = local.join(dir.to_string());
        fs::create_dir_all(&parent).unwrap();
        for i in 0..100 {
            let payload = if i == 0 {
                Vec::new()
            } else if random {
                let mut bytes = vec![0u8; 1024];
                getrandom::fill(&mut bytes).unwrap();
                bytes
            } else {
                format!("{dir}/{i}").repeat(256).into_bytes()
            };
            fs::write(parent.join(i.to_string()), payload).unwrap();
        }
    }
    let mut job = mirror_pair(&env, &local, &remote);
    job.verify = std::env::var_os("SFS_BENCH_VERIFY").is_some();
    use super::protocol::traffic;
    traffic::take();
    for direction in ["upload", "download"] {
        if direction == "download" {
            fs::rename(&local, local.with_extension("original")).unwrap();
            fs::create_dir(&local).unwrap();
            job.mode = Mode::Reverse;
        }
        let start = Instant::now();
        let plan = engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
        let scan = start.elapsed();
        eprintln!("scan frames, bytes and breakdown {:?}", traffic::take());
        let start = Instant::now();
        let totals = apply_like_desktop(&plan);
        assert_eq!(totals.count as usize, groups * 101);
        eprintln!("sync frames, bytes and breakdown {:?}", traffic::take());
        eprintln!(
            "Desktop peer {direction}, {} files: scan={scan:?}, sync={:?}",
            groups * 100,
            start.elapsed()
        );
    }
    let start = Instant::now();
    let plan = engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
    assert_eq!(engine::Totals::calculate(&plan.rows).count, 0);
    eprintln!(
        "Same tree rescan: {:?}, {:?}",
        start.elapsed(),
        traffic::take()
    );
    if std::env::var_os("SFS_BENCH_CONTENT").is_some() {
        drop(plan);
        job.compare = Compare::Content;
        let start = Instant::now();
        let checked = engine::compare(job, &env.client_data, &Progress::default()).unwrap();
        assert_eq!(engine::Totals::calculate(&checked.rows).count, 0);
        eprintln!(
            "Content rescan: {:?}, {:?}",
            start.elapsed(),
            traffic::take()
        );
    }
    for dir in 0..groups {
        for i in 0..100 {
            let rel = format!("{dir}/{i}");
            assert!(
                fs::read(local.join(&rel)).unwrap()
                    == fs::read(local.with_extension("original").join(&rel)).unwrap(),
                "{rel}"
            );
        }
    }
}

#[test]
fn peer_scan_and_content_comparison_recover_without_partial_results() {
    use super::protocol::MsgType;
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    for root in [&local, &remote] {
        fs::create_dir_all(root.join("dir")).unwrap();
        fs::write(root.join("dir/same"), b"same").unwrap();
    }
    fs::write(local.join("changed"), b"left").unwrap();
    fs::write(remote.join("changed"), b"peer").unwrap();
    let mut job = mirror_pair(&env, &local, &remote);
    job.compare = Compare::Content;
    for kind in [MsgType::ScanChunk, MsgType::HashChunk] {
        env.server.state.set_drop_frame(Some(kind));
        let plan = engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
        let totals = engine::Totals::calculate(&plan.rows);
        assert_eq!(env.server.state.drop_frame.load(Relaxed), 0);
        assert_eq!(totals.count, 1);
        assert_eq!(totals.right, 1);
        assert_eq!(totals.remove, 0);
        assert!(env.session.ping().is_ok());
    }
}

#[test]
fn peer_desktop_create_recovers_missing_receipt_without_directory_lock() {
    use super::protocol::MsgType;
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    fs::create_dir_all(&local).unwrap();
    fs::create_dir_all(&remote).unwrap();
    let mut job = mirror_pair(&env, &local, &remote);
    job.lock_directories = false;
    for i in 0..128 {
        fs::write(local.join(i.to_string()), i.to_string()).unwrap();
    }
    let plan = engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
    env.server.state.set_drop_frame(Some(MsgType::FileReceipt));
    assert_eq!(apply_like_desktop(&plan).count, 128);
    assert_eq!(env.server.state.drop_frame.load(Relaxed), 0);
    assert_eq!(fs::read_dir(&remote).unwrap().count(), 128);
    for i in 0..128 {
        assert_eq!(
            fs::read_to_string(remote.join(i.to_string())).unwrap(),
            i.to_string()
        );
    }
    let again = engine::compare(job, &env.client_data, &Progress::default()).unwrap();
    assert_eq!(engine::Totals::calculate(&again.rows).count, 0);
}

#[test]
fn peer_name_check_refuses_alias_created_after_preview() {
    let env = TestPeerEnv::with_rtt(AccessScope::FullAccess, false, 12);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    fs::create_dir(&local).unwrap();
    fs::create_dir(&remote).unwrap();
    fs::write(local.join("Café"), "new").unwrap();
    let plan = engine::compare(
        mirror_pair(&env, &local, &remote),
        &env.client_data,
        &Progress::default(),
    )
    .unwrap();
    fs::write(remote.join("cafe\u{301}"), "keep").unwrap();
    assert!(plan.apply(&Progress::default()).is_err());
    assert_eq!(fs::read(remote.join("cafe\u{301}")).unwrap(), b"keep");
    assert_eq!(fs::read_dir(&remote).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn peer_unreadable_filename_cannot_trigger_mirror_purge() {
    use std::os::unix::ffi::OsStrExt;
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    fs::create_dir(&local).unwrap();
    fs::create_dir(&remote).unwrap();
    fs::write(local.join("precious"), "keep").unwrap();
    fs::write(
        remote.join(std::ffi::OsStr::from_bytes(b"invalid\xff")),
        "file",
    )
    .unwrap();
    let mut job = mirror_pair(&env, &local, &remote);
    job.mode = Mode::Reverse;
    if let Ok(plan) = engine::compare(job, &env.client_data, &Progress::default()) {
        assert_eq!(engine::Totals::calculate(&plan.rows).remove, 0);
    }
    assert_eq!(fs::read(local.join("precious")).unwrap(), b"keep");
}

#[test]
fn peer_compact_preflight_round_trip_and_receipt_validation() {
    use super::protocol::*;
    let req = BatchValidateReq {
        root_path: "/目录".into(),
        items: [i64::MIN, -1, 0, i64::MAX]
            .into_iter()
            .enumerate()
            .map(|(i, sec)| ValidateItemReq {
                expected_hash: (i == 0).then_some([19; 16]),
                expected_file_id: u64::MAX,
                op_id: if i == 1 { u32::MAX } else { i as u32 },
                rel_path: format!("{i}/café"),
                expect_exists: true,
                expect_dir: i == 2,
                expect_size: u64::MAX,
                expect_mtime_sec: sec,
                expect_mtime_nsec: 999_999_999,
                seconds_only: false,
                expect_symlink: i == 1,
            })
            .collect(),
    };
    let encoded = req.encode();
    let decoded = BatchValidateReq::decode(&encoded).unwrap();
    assert_eq!(
        serde_json::to_value(&req).unwrap(),
        serde_json::to_value(&decoded).unwrap()
    );
    for n in 0..encoded.len() {
        assert!(BatchValidateReq::decode(&encoded[..n]).is_err());
    }
    assert!(decode_batch_ack(&[1, 0, 0, 0, 0, 3, 0, 0, 0]).is_err());
    let mut ack = BinWriter::with_capacity(20);
    ack.put_varu64(1);
    ack.put_u32(42);
    ack.put_u8(1);
    ack.put_vari64(0);
    ack.put_varu64(1_000_000_000);
    ack.put_varu64(0);
    assert!(decode_batch_ack(&ack.into_inner()).is_err());
}

#[test]
fn peer_desktop_checked_replacements_do_not_replay_a_lost_ack() {
    use super::protocol::MsgType;
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    fs::create_dir(&local).unwrap();
    fs::create_dir(&remote).unwrap();
    let mut job = mirror_pair(&env, &local, &remote);
    job.compare = Compare::Content;
    job.verify = true;
    for i in 0..64 {
        fs::write(local.join(i.to_string()), "from").unwrap();
        fs::write(remote.join(i.to_string()), "dest").unwrap();
    }
    let plan = engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
    env.server.state.set_drop_frame(Some(MsgType::FileReceipt));
    assert_eq!(apply_like_desktop(&plan).count, 64);
    assert_eq!(env.server.state.drop_frame.load(Relaxed), 0);
    assert_eq!(fs::read_dir(&remote).unwrap().count(), 64);
    for i in 0..64 {
        assert_eq!(fs::read(remote.join(i.to_string())).unwrap(), b"from");
        fs::write(remote.join(i.to_string()), "back").unwrap();
    }
    job.mode = Mode::Reverse;
    let reverse = engine::compare(job, &env.client_data, &Progress::default()).unwrap();
    assert_eq!(apply_like_desktop(&reverse).count, 64);
    for i in 0..64 {
        assert_eq!(fs::read(local.join(i.to_string())).unwrap(), b"back");
    }
}

#[test]
fn peer_stream_partial_failure_preserves_existing_target_and_counts_only_commits() {
    use super::client::UploadFile;
    use super::protocol::FileExpectation;
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let root = env._tmp.path().join("remote");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("b"), b"keep original").unwrap();
    let items: Vec<_> = ["a", "b", "c"]
        .into_iter()
        .enumerate()
        .map(|(i, name)| {
            let path = env._tmp.path().join(name);
            fs::write(&path, name.as_bytes()).unwrap();
            let meta = fs::metadata(&path).unwrap();
            let (mtime_sec, mtime_nsec) =
                super::fs_ops::system_time_to_sec_nsec(meta.modified().unwrap());
            UploadFile {
                op_id: i as u32,
                rel: name.into(),
                path,
                target: None,
                staged: false,
                source: FileExpectation {
                    size: 1,
                    mtime_sec,
                    mtime_nsec,
                    file_id: super::fs_ops::meta_file_id(&meta),
                    hash: None,
                },
            }
        })
        .collect();
    let progress = Progress::default();
    let outcomes = Mutex::new(Vec::new());
    let result = env.session.stream_put_small_files(
        &SecurityPolicy::to_wire_path(&root),
        &items,
        true,
        Deletion::Permanent,
        "",
        crate::model::Style::Folder,
        "",
        false,
        BatchLanes::only(1),
        &progress,
        &|ack| outcomes.lock().unwrap().push(ack.ok),
    );
    assert!(result.is_err());
    assert_eq!(*outcomes.lock().unwrap(), [true, false, true]);
    assert_eq!(progress.bytes.load(Relaxed), 2);
    assert_eq!(progress.verified.load(Relaxed), 2);
    assert_eq!(fs::read(root.join("a")).unwrap(), b"a");
    assert_eq!(fs::read(root.join("b")).unwrap(), b"keep original");
    assert_eq!(fs::read(root.join("c")).unwrap(), b"c");
    assert_eq!(fs::read_dir(root).unwrap().count(), 3);
}

#[test]
fn peer_verify_stage_rejects_corruption_truncation_and_extra_bytes() {
    use std::io::Write;
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(b"original").unwrap();
    super::fs_ops::verify_stream_stage(&mut file, b"original").unwrap();
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let verify = |f: &mut fs::File, data: &[u8]| {
        let hash = twox_hash::XxHash3_128::oneshot(data).to_le_bytes();
        super::fs_ops::verify_file_stage(f, data.len() as u64, hash, &cancel)
    };
    verify(&mut file, b"original").unwrap();
    for bad in ["originaL", "original+", "orig", ""] {
        assert!(super::fs_ops::verify_stream_stage(&mut file, bad.as_bytes()).is_err());
        assert!(verify(&mut file, bad.as_bytes()).is_err());
    }
    cancel.store(true, Relaxed);
    assert!(verify(&mut file, b"original").is_err());
}

#[test]
fn peer_long_link_replays_all_pending_receipts_in_order() {
    use super::client::UploadFile;
    use super::protocol::{FileExpectation, MsgType};
    let env = TestPeerEnv::with_rtt(AccessScope::FullAccess, false, 20);
    assert!(env.session.long_link());
    let root = env._tmp.path().join("remote");
    fs::create_dir(&root).unwrap();
    let path = env._tmp.path().join("source");
    fs::write(&path, b"unique").unwrap();
    let meta = fs::metadata(&path).unwrap();
    let (mtime_sec, mtime_nsec) = super::fs_ops::system_time_to_sec_nsec(meta.modified().unwrap());
    // Withhold every acknowledgement until EOF. A stop-and-wait sender stalls.
    let count = 2080u32;
    let items: Vec<_> = (0..count)
        .map(|op_id| UploadFile {
            op_id,
            rel: op_id.to_string(),
            path: path.clone(),
            target: None,
            staged: false,
            source: FileExpectation {
                size: 6,
                mtime_sec,
                mtime_nsec,
                file_id: super::fs_ops::meta_file_id(&meta),
                hash: None,
            },
        })
        .collect();
    let progress = Progress::default();
    let results = Mutex::new(Vec::new());
    env.server.state.set_drop_frame(Some(MsgType::FileInline));
    env.session
        .stream_put_small_files(
            &SecurityPolicy::to_wire_path(&root),
            &items,
            false,
            Deletion::Permanent,
            "",
            crate::model::Style::Folder,
            "",
            false,
            BatchLanes::only(1),
            &progress,
            &|ack| results.lock().unwrap().push(ack.op_id),
        )
        .unwrap();
    assert!(progress.retries.load(Relaxed) > 0);
    assert_eq!(*results.lock().unwrap(), (0..count).collect::<Vec<_>>());
    assert_eq!(progress.bytes.load(Relaxed), u64::from(count) * 6);
    assert_eq!(fs::read_dir(root).unwrap().count(), count as usize);
}

#[test]
fn buffer_preference_is_persistent_and_safe_on_save_failure() {
    use super::PeerManager;
    let dir = tempfile::tempdir().unwrap();
    fs::write(PeerStore::path(dir.path()), r#"{"device_name":"Desktop"}"#).unwrap();
    let manager = PeerManager::new(dir.path().to_owned());
    assert_eq!(manager.buffer_mib(), 256);
    manager.set_buffer_mib(49).unwrap();
    let saved = PeerManager::new(dir.path().to_owned());
    assert_eq!(saved.buffer_mib(), 49);
    assert_eq!(saved.store_snapshot().device_name, "Desktop");
    manager.set_buffer_mib(u32::MAX).unwrap();
    assert_eq!(manager.buffer_mib(), 1024);
    let invalid = PeerManager::new(PeerStore::path(dir.path()));
    assert!(invalid.set_buffer_mib(8).is_err());
    assert_eq!(invalid.buffer_mib(), 256);
}

#[test]
fn minimum_window_handles_streamed_files_in_both_directions() {
    let env = TestPeerEnv::with_rtt(AccessScope::FullAccess, false, 12);
    env.session.budget.resize(4);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    fs::create_dir(&local).unwrap();
    fs::create_dir(&remote).unwrap();
    for i in 0..17u8 {
        fs::write(local.join(i.to_string()), vec![i; 512 * 1024]).unwrap();
    }
    let mut job = mirror_pair(&env, &local, &remote);
    job.verify = true;
    for direction in [Mode::Mirror, Mode::Reverse] {
        job.mode = direction;
        if direction == Mode::Reverse {
            fs::rename(&local, env._tmp.path().join("saved")).unwrap();
            fs::create_dir(&local).unwrap();
        }
        let plan = engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
        assert_eq!(apply_like_desktop(&plan).count, 17);
    }
    for i in 0..17u8 {
        assert!(fs::read(local.join(i.to_string())).unwrap() == vec![i; 512 * 1024]);
    }
    assert!(env.session.ping().is_ok());
}

#[test]
fn peer_lock_preserves_existing_or_replaced_marker_and_blocks_further_writes() {
    use super::protocol::BatchMkdirReq;
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let dir = env._tmp.path().join("lock_owner");
    fs::create_dir_all(&dir).unwrap();
    let wire = SecurityPolicy::to_wire_path(&dir);
    let marker = dir.join(".shadowfilesync/writer.lock");
    let id = env.session.acquire_lock(&wire).unwrap();
    fs::rename(&marker, dir.join("old.lock")).unwrap();
    fs::write(&marker, b"").unwrap();
    assert!(
        env.session
            .batch_mkdir(&BatchMkdirReq {
                require_absent: false,
                continue_on_error: false,
                root_path: wire.clone(),
                rel_dirs: vec![(0, "must-not-exist".into())],
            })
            .is_err()
    );
    assert!(!dir.join("must-not-exist").exists());
    env.session.release_lock(id);
    assert!(marker.exists());
    let id = env.session.acquire_lock(&wire).unwrap();
    env.session.release_lock(id);
    assert!(marker.exists());
    fs::write(&marker, b"unrelated").unwrap();
    assert!(env.session.acquire_lock(&wire).is_err());
    assert_eq!(fs::read(&marker).unwrap(), b"unrelated");
}

#[test]
fn peer_stops_delete_batch_after_a_changed_target() {
    use super::protocol::{BatchDeleteItem, BatchDeleteReq};
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let dir = env._tmp.path().join("mirror_target");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("changed"), b"new contents").unwrap();
    fs::create_dir(dir.join("later")).unwrap();
    let changed = BatchDeleteItem {
        expected_file_id: 0,
        expected_hash: None,
        op_id: 0,
        rel_path: "changed".into(),
        is_dir: false,
        expected_size: 0,
        expected_mtime_sec: 0,
        expected_mtime_nsec: 0,
    };
    let later = BatchDeleteItem {
        op_id: 1,
        rel_path: "later".into(),
        is_dir: true,
        ..changed.clone()
    };
    let results = env
        .session
        .batch_delete(&BatchDeleteReq {
            retain: false,
            continue_on_error: false,
            root_path: SecurityPolicy::to_wire_path(&dir),
            deletion: Deletion::Permanent,
            version_folder: String::new(),
            version_style: crate::model::Style::Folder,
            timestamp_tag: String::new(),
            items: vec![changed, later],
        })
        .unwrap();
    assert!(results.iter().all(|r| !r.ok));
    assert_eq!(fs::read(dir.join("changed")).unwrap(), b"new contents");
    assert!(dir.join("later").is_dir());
}

#[cfg(unix)]
#[test]
fn stream_download_refuses_same_metadata_replacement() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let dir = env._tmp.path().join("source_identity");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("item");
    fs::write(&path, b"old").unwrap();
    let before = fs::metadata(&path).unwrap();
    let id = super::fs_ops::meta_file_id(&before);
    assert_ne!(id, 0);
    fs::rename(&path, dir.join("original")).unwrap();
    fs::write(&path, b"new").unwrap();
    fs::File::open(&path)
        .unwrap()
        .set_modified(before.modified().unwrap())
        .unwrap();
    let err = env
        .session
        .stream_get_small_files(
            &SecurityPolicy::to_wire_path(&dir),
            &[(0, "item".into(), 3, id)],
            BatchLanes::only(1),
            &Progress::default(),
            &|rx| {
                assert!(rx.recv().is_err(), "replacement must not be published");
                Ok(())
            },
        )
        .unwrap_err();
    assert!(err.to_string().contains("来源文件已被替换"), "{err:#}");
}

#[test]
fn peer_desktop_versioned_overwrites() {
    desktop_overwrites(Deletion::Versions);
}

// The private trash must live on the same volume as the temporary roots.
// Run the case in a child so the test suite never changes its own environment.
#[cfg(target_os = "linux")]
#[test]
fn peer_desktop_recycled_overwrites() {
    const CHILD: &str = "SFS_TEST_TRASH_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let temp = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "peer::tests::peer_desktop_recycled_overwrites",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("XDG_DATA_HOME", temp.path())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    desktop_overwrites(Job::default().protection.deletion);
}

fn desktop_overwrites(deletion: Deletion) {
    use super::protocol::{MsgType, traffic};
    let rtt = std::env::var("SFS_BENCH_RTT_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0u64)
        .min(1000);
    let env = TestPeerEnv::with_rtt(AccessScope::FullAccess, false, rtt);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    fs::create_dir(&local).unwrap();
    fs::create_dir(&remote).unwrap();
    let mut job = mirror_pair(&env, &local, &remote);
    job.protection.deletion = deletion;
    let count = std::env::var("SFS_BENCH_FILES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(60usize)
        .clamp(1, 100000);
    let full = std::env::var_os("SFS_BENCH_FULL").is_some();
    let mixed = std::env::var_os("SFS_BENCH_MIXED").is_some();
    let bytes = std::env::var("SFS_BENCH_BYTES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8192usize)
        .clamp(1, 128 << 20);
    let name = |i: usize| {
        if mixed {
            format!("workspace/{:03}/src/file{i:04}", i / 32)
        } else {
            format!("file{i:04}")
        }
    };
    let size = |i: usize| {
        if mixed && i % 128 == 0 {
            8 << 20
        } else if mixed && i % 16 == 0 {
            256 << 10
        } else {
            bytes
        }
    };
    let total = (0..count).map(|i| size(i) as u64).sum::<u64>();
    assert!(total <= 1024 * 1024 * 1024);
    if mixed {
        for base in [&local, &remote] {
            fs::create_dir_all(base.join("target/debug")).unwrap();
            fs::write(base.join("target/debug/excluded"), b"skip").unwrap();
            fs::write(base.join(".gitignore"), "target/\n").unwrap();
            for i in (0..count).step_by(32) {
                let dir = base.join(name(i)).parent().unwrap().to_owned();
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join(".gitignore"), format!("temp{i}*\n")).unwrap();
            }
        }
        job.filters.ignores.fill(true);
        job.filters.exclude = ".gitignore".into();
    }
    let two_way = std::env::var_os("SFS_BENCH_TWOWAY").is_some();
    if two_way {
        job.mode = Mode::TwoWay;
        job.portable_history = true;
    }
    if full {
        job.protection.max_count = 1;
        job.compare = Compare::Content;
        job.exact_content = true;
        job.verify = true;
        job.filters.ignores.fill(true);
        job.filters.cache_tag = true;
        job.portable_history = true;
    }
    for (round, label) in ["create", "overwrite", "download"].iter().enumerate() {
        let (src, dst) = if round == 2 {
            if !two_way {
                job.mode = Mode::Reverse;
            }
            (&remote, &local)
        } else {
            (&local, &remote)
        };
        let mut data = Vec::new();
        let mut previous = Vec::new();
        for i in 0..count {
            let name = name(i);
            data.resize(size(i), 0);
            if round > 0 {
                previous.push(twox_hash::XxHash3_128::oneshot(
                    &fs::read(dst.join(&name)).unwrap(),
                ));
            }
            getrandom::fill(&mut data).unwrap();
            fs::write(src.join(&name), &data).unwrap();
            filetime::set_file_mtime(
                src.join(name),
                filetime::FileTime::from_unix_time(1700000000 + round as i64 * 60, 0),
            )
            .unwrap();
        }
        traffic::take();
        let start = Instant::now();
        let plan = engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
        eprintln!(
            "Compare {label}: {:?}, {:?}",
            start.elapsed(),
            traffic::take()
        );
        if round == 1 && rtt == 0 {
            env.server.state.set_drop_frame(Some(MsgType::FileReceipt));
        }
        traffic::take();
        let start = Instant::now();
        let counter = if round == 2 {
            &env.session.bytes_recv
        } else {
            &env.server.state.bytes_recv
        };
        // Large-file byte counters can advance during staging. Only compare
        // received and published bytes on pure small-file streams.
        let measure_commits = (0..count).all(|i| size(i) <= 2 << 20);
        let (totals, transfer) =
            timed_desktop_apply(&plan, measure_commits.then_some((counter, total)));
        let elapsed = start.elapsed();
        if !transfer.is_zero() {
            eprintln!(
                "Transfer {label}: {transfer:?}, {:.1} Mbit/s logical",
                total as f64 * 8.0 / 1e6 / transfer.as_secs_f64()
            );
        }
        eprintln!(
            "{deletion:?} {label}: {count} files, {:.1} files/s, {:.1} MiB/s, {elapsed:?}, {:?}",
            count as f64 / elapsed.as_secs_f64(),
            total as f64 / 1048576.0 / elapsed.as_secs_f64(),
            traffic::take()
        );
        assert_eq!(totals.count, count);
        assert_eq!(env.server.state.drop_frame.load(Relaxed), 0);
        let archive = if deletion == Deletion::Recycle {
            assert!(!dst.join(".shadowfilesync/versions").exists());
            if round > 0 {
                let trash = std::path::PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap())
                    .join("Trash");
                assert_eq!(
                    fs::read_dir(trash.join("info")).unwrap().count(),
                    round * count
                );
                assert_eq!(
                    fs::read_dir(trash.join("files")).unwrap().count(),
                    round * count
                );
            }
            None
        } else if round > 0 {
            let mut versions = fs::read_dir(dst.join(".shadowfilesync/versions"))
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.path().join(name(0)).is_file());
            let dir = versions.next().unwrap().path();
            assert!(versions.next().is_none());
            Some(dir)
        } else {
            None
        };
        for i in 0..count {
            let name = name(i);
            assert_eq!(
                fs::read(src.join(&name)).unwrap(),
                fs::read(dst.join(&name)).unwrap()
            );
        }
        if let Some(base) = &archive {
            for (i, &expected) in previous.iter().enumerate() {
                assert_eq!(
                    twox_hash::XxHash3_128::oneshot(&fs::read(base.join(name(i))).unwrap()),
                    expected
                );
            }
        }
    }
}

#[test]
fn peer_stale_download_preview_is_rejected_before_file_data() {
    use super::protocol::{DownloadSource, FileExpectation};
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let root = env._tmp.path().join("remote");
    fs::create_dir(&root).unwrap();
    let path = root.join("asset");
    fs::write(&path, vec![42; 3 << 20]).unwrap();
    filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(1700000060, 0)).unwrap();
    let source = DownloadSource::Preview(FileExpectation {
        size: 3 << 20,
        mtime_sec: 1700000000,
        mtime_nsec: 0,
        file_id: 0,
        hash: None,
    });
    let before = env.session.bytes_recv.load(Relaxed);
    let mut data = Vec::new();
    let err = env
        .session
        .get_file_to_writer(
            &SecurityPolicy::to_wire_path(&root),
            "asset",
            &mut data,
            source,
            1,
            &Progress::default(),
        )
        .unwrap_err();
    assert!(err.to_string().contains("重新比较"), "{err:#}");
    assert!(data.is_empty());
    assert_eq!(env.session.bytes_recv.load(Relaxed), before);
}

#[test]
fn peer_portable_history_checks_digest_and_rejects_ambiguous_records() {
    use super::protocol::INLINE_RECORD;
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let root = env._tmp.path().join("remote");
    fs::create_dir(&root).unwrap();
    let wire = SecurityPolicy::to_wire_path(&root);
    let p = Progress::default();
    let probe = || env.session.read_record(&wire, false, None, &p);
    assert!(probe().unwrap().is_none());
    for size in [0, 1234, INLINE_RECORD as usize, INLINE_RECORD as usize + 1] {
        let data = vec![0x57; size];
        fs::write(root.join("sync.ffs_db"), &data).unwrap();
        let expected = Some((
            "sync.ffs_db",
            twox_hash::XxHash3_128::oneshot(&data).to_le_bytes(),
        ));
        let before = env.session.bytes_recv.load(Relaxed);
        assert_eq!(probe().unwrap(), expected);
        assert_eq!(env.session.bytes_recv.load(Relaxed), before);
        let mut body = Vec::new();
        assert_eq!(
            env.session
                .read_record(&wire, false, Some(&mut body), &p)
                .unwrap(),
            expected
        );
        assert_eq!(body, data);
        assert_eq!(env.session.bytes_recv.load(Relaxed) - before, size as u64);
    }
    fs::write(root.join(".sync.ffs_db"), b"conflict").unwrap();
    assert!(probe().is_err());
    assert!(
        env.session
            .read_record(&wire, true, None, &p)
            .unwrap()
            .is_none()
    );
}

#[test]
fn peer_two_way_versioning_rechecks_history_before_publishing() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    for root in [&local, &remote] {
        fs::create_dir(root).unwrap();
        fs::write(root.join(".gitignore"), "*.tmp\n").unwrap();
    }
    let mut job = mirror_pair(&env, &local, &remote);
    job.protection.deletion = Deletion::Versions;
    job.protection.max_count = 1;
    job.compare = Compare::Content;
    job.exact_content = true;
    job.mode = Mode::TwoWay;
    job.portable_history = true;
    job.verify = true;
    job.filters.ignores.fill(true);
    let compare = || engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
    for (i, src) in [&local, &local, &remote, &local].into_iter().enumerate() {
        let data = format!("revision {i}");
        let path = src.join("file");
        fs::write(&path, &data).unwrap();
        filetime::set_file_mtime(
            &path,
            filetime::FileTime::from_unix_time(1700000000 + i as i64 * 60, 0),
        )
        .unwrap();
        assert_eq!(apply_like_desktop(&compare()).count, 1);
        for root in [&local, &remote] {
            assert_eq!(fs::read_to_string(root.join("file")).unwrap(), data);
        }
        assert_eq!(engine::Totals::calculate(&compare().rows).count, 0);
    }
    fs::write(local.join("file"), "unpublished").unwrap();
    let plan = compare();
    assert_eq!(engine::Totals::calculate(&plan.rows).count, 1);
    let history = [".sync.ffs_db", "sync.ffs_db"]
        .map(|name| remote.join(name))
        .into_iter()
        .find(|p| p.is_file())
        .unwrap();
    let mut data = fs::read(&history).unwrap();
    data[0] ^= 1;
    fs::write(&history, &data).unwrap();
    assert!(plan.apply(&Progress::default()).is_err());
    assert_eq!(fs::read(history).unwrap(), data);
    assert_eq!(fs::read(remote.join("file")).unwrap(), b"revision 3");
}

#[test]
fn peer_ignore_rules_prune_and_recheck_both_sides() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    for root in [&local, &remote] {
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join(".gitignore"), "*.log\nnode_modules/\n").unwrap();
        fs::write(root.join("sub/.gitignore"), "!keep.log\n").unwrap();
    }
    fs::create_dir_all(remote.join("node_modules/pkg")).unwrap();
    fs::write(remote.join("node_modules/pkg/file"), "protected").unwrap();
    fs::write(local.join("sub/keep.log"), "new").unwrap();
    fs::write(remote.join("sub/skip.log"), "old").unwrap();
    fs::create_dir_all(remote.join("cache")).unwrap();
    fs::write(
        remote.join("cache/CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    )
    .unwrap();
    fs::write(remote.join("cache/only-remote"), "protected").unwrap();
    let mut job = mirror_pair(&env, &local, &remote);
    job.filters.ignores.fill(true);
    job.filters.cache_tag = true;
    job.filters.exclude = ".gitignore\n.ignore".into();
    let dirs = env
        .session
        .scan_tree(
            &super::protocol::ScanTreeReq {
                root_path: SecurityPolicy::to_wire_path(&remote),
                filters: job.filters.clone(),
                link_mode: crate::model::LinkMode::Exclude,
                need_file_id: true,
                sub_path: String::new(),
                non_recursive: false,
            },
            &Progress::default(),
            |dirs: &mut Vec<String>, batches| {
                dirs.extend(batches.into_iter().map(|b| b.rel_path));
                Ok(())
            },
        )
        .unwrap();
    assert!(dirs.iter().any(|d| d == "sub"));
    assert!(!dirs.iter().any(|d| d.starts_with("node_modules")));
    let before = env.session.bytes_recv.load(Relaxed);
    let plan = engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
    assert_eq!(env.session.bytes_recv.load(Relaxed), before);
    assert_eq!(engine::Totals::calculate(&plan.rows).count, 1);
    // A new remote-only rule must still protect both sides at apply time.
    fs::write(remote.join("sub/.ignore"), "keep.log\n").unwrap();
    assert!(plan.apply(&Progress::default()).is_err());
    assert!(!remote.join("sub/keep.log").exists());
    fs::write(remote.join("sub/.ignore"), "safe.log\n").unwrap();
    let fresh = engine::compare(job, &env.client_data, &Progress::default()).unwrap();
    assert_eq!(apply_like_desktop(&fresh).count, 1);
    for path in [
        "sub/skip.log",
        "sub/keep.log",
        "cache/only-remote",
        "node_modules/pkg/file",
    ] {
        assert!(remote.join(path).is_file());
    }
}

#[test]
fn versioned_mixed_streams_delete_and_retain_the_newest_verified_copy() {
    use crate::model::Style;
    for style in [Style::Folder, Style::File, Style::Replace] {
        let env = TestPeerEnv::new(AccessScope::FullAccess, false);
        let local = env._tmp.path().join("local");
        let remote = env._tmp.path().join("remote");
        for base in [&local, &remote] {
            fs::create_dir_all(base.join("repo")).unwrap();
        }
        let mut job = mirror_pair(&env, &local, &remote);
        job.protection.deletion = Deletion::Versions;
        job.protection.style = style;
        if style != Style::Replace {
            job.protection.max_count = 1;
        }
        job.compare = Compare::Content;
        job.verify = true;
        let rel = std::path::Path::new("repo/main.rs");
        fs::write(remote.join(rel), b"v0").unwrap();
        fs::write(local.join("repo/new.rs"), b"new").unwrap();
        let at = chrono::Local::now();
        let step = |text: Option<&str>, expected: &str| {
            if let Some(text) = text {
                fs::write(local.join(rel), text).unwrap();
            } else {
                fs::remove_file(local.join(rel)).unwrap();
            }
            let plan = engine::compare_at(job.clone(), &env.client_data, &Progress::default(), at)
                .unwrap();
            assert!(apply_like_desktop(&plan).count >= 1);
            assert_eq!(fs::read_to_string(remote.join(rel)).ok().as_deref(), text);
            assert_eq!(fs::read(remote.join("repo/new.rs")).unwrap(), b"new");
            let mut stack = vec![remote.join(".shadowfilesync/versions")];
            let mut copies = Vec::new();
            while let Some(dir) = stack.pop() {
                for item in fs::read_dir(&dir).unwrap() {
                    let path = item.unwrap().path();
                    if path.is_dir() {
                        stack.push(path)
                    } else {
                        copies.push(fs::read_to_string(path).unwrap());
                    }
                }
            }
            assert_eq!(copies, [expected], "{style:?}");
        };
        step(Some("v1"), "v0");
        step(Some("v2"), "v1");
        step(None, "v2");
    }
}

#[test]
fn remote_rule_contents_are_batched_and_deduplicated_by_digest() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    let mut expected = 0;
    for i in 0..80 {
        let name = format!("module{i}");
        for base in [&local, &remote] {
            fs::create_dir_all(base.join(&name)).unwrap();
        }
        let rules = format!("*.tmp\n!keep-{}.tmp\n", i % 10);
        if i < 10 {
            expected += rules.len() as u64;
        }
        fs::write(remote.join(&name).join(".gitignore"), rules).unwrap();
        if i % 2 == 0 {
            for base in [&local, &remote] {
                fs::write(base.join(&name).join(".ignore"), format!("unused-{i}")).unwrap();
            }
        }
        fs::write(local.join(&name).join("skip.tmp"), "skip").unwrap();
        fs::write(
            local.join(&name).join(format!("keep-{}.tmp", i % 10)),
            "keep",
        )
        .unwrap();
    }
    let mut job = mirror_pair(&env, &local, &remote);
    job.filters.ignores.fill(true);
    job.filters.exclude = ".gitignore\n.ignore".into();
    let before = env.session.bytes_recv.load(Relaxed);
    let plan = engine::compare(job, &env.client_data, &Progress::default()).unwrap();
    assert_eq!(env.session.bytes_recv.load(Relaxed) - before, expected);
    assert_eq!(engine::Totals::calculate(&plan.rows).count, 80);
}

#[test]
fn peer_move_detection_checks_contents_without_downloading_assets() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    for root in [&local, &remote] {
        fs::create_dir(root).unwrap();
    }
    let mut job = mirror_pair(&env, &local, &remote);
    job.detect_moves = true;
    job.verify = true;
    for i in 0..32 {
        for (root, prefix) in [(&local, "src"), (&remote, "dst")] {
            let path = root.join(format!("{prefix}{i}"));
            fs::write(&path, vec![i as u8; 16 * 1024 + i]).unwrap();
            filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(1700000000, 0))
                .unwrap();
        }
    }
    for mode in [Mode::Mirror, Mode::Reverse] {
        if mode == Mode::Reverse {
            for i in 0..32 {
                fs::rename(
                    remote.join(format!("src{i}")),
                    remote.join(format!("dst{i}")),
                )
                .unwrap();
            }
        }
        job.mode = mode;
        let before = (
            env.session.bytes_sent.load(Relaxed),
            env.session.bytes_recv.load(Relaxed),
        );
        let plan = engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
        assert_eq!(plan.rows.iter().filter(|r| r.moves_only()).count(), 32);
        assert_eq!(apply_like_desktop(&plan).count, 32);
        assert_eq!(
            (
                env.session.bytes_sent.load(Relaxed),
                env.session.bytes_recv.load(Relaxed)
            ),
            before
        );
        let prefix = if mode == Mode::Mirror { "src" } else { "dst" };
        for i in 0..32 {
            let path = format!("{prefix}{i}");
            assert_eq!(
                fs::read(local.join(&path)).unwrap(),
                fs::read(remote.join(path)).unwrap()
            );
        }
    }
}

#[test]
fn stalled_upload_lane_is_superseded_immediately_on_retry_without_republishing() {
    use super::protocol::*;
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let remote = env._tmp.path().join("remote");
    fs::create_dir(&remote).unwrap();

    let open_lane = || -> super::transport::PeerStream {
        let lane = env.session.open_lane(LaneKind::Transfer, false).unwrap();
        lane.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        lane
    };

    let read_receipt = |lane: &mut super::transport::PeerStream| -> Frame {
        loop {
            let f = read_frame(lane).unwrap();
            if f.msg_type == MsgType::CreditGrant {
                continue;
            }
            return f;
        }
    };

    let sid = 9001u32;
    let mut init = TransferOpenReq {
        retry: false,
        retain: false,
        verify: true,
        continue_on_error: false,
        expected: std::collections::HashMap::new(),
        root_path: SecurityPolicy::to_wire_path(&remote),
        deletion: Deletion::Permanent,
        version_folder: String::new(),
        version_style: crate::model::Style::Folder,
        timestamp_tag: String::new(),
        dirs: vec![String::new()],
        initial_window_bytes: 4 * 1024 * 1024,
    };
    let make_file = |op_id: u32, name: &str, mut data: &[u8]| {
        let len = data.len() as u64;
        encode_stream_file(&mut data, op_id, 0, name, (1_700_000_000, 0), 0o644, len)
            .unwrap()
            .0
    };
    let f1 = make_file(1, "first.txt", b"first-data");
    let f2 = make_file(2, "second.txt", b"second-data");

    // Lane 1 commits f1 and then goes silent (simulating a half-open dead TCP flow).
    let mut lane1 = open_lane();
    write_frame(
        &mut lane1,
        &Frame::json(MsgType::TransferOpen, sid, &init).unwrap(),
        true,
    )
    .unwrap();
    write_payload(&mut lane1, MsgType::FileInline, 0, sid, &f1, true).unwrap();
    let ack1 = read_receipt(&mut lane1);
    assert!(decode_file_ack(&ack1.payload).unwrap().ok);
    assert_eq!(fs::read(remote.join("first.txt")).unwrap(), b"first-data");

    // Lane 2 retries the same sid while lane1 is still open and idle.
    // The server must wake lane1 immediately instead of stalling 60s on the journal lock.
    let started = Instant::now();
    let mut lane2 = open_lane();
    init.retry = true;
    write_frame(
        &mut lane2,
        &Frame::json(MsgType::TransferOpen, sid, &init).unwrap(),
        true,
    )
    .unwrap();
    write_payload(&mut lane2, MsgType::FileInline, 0, sid, &f1, true).unwrap();
    write_payload(&mut lane2, MsgType::FileInline, 0, sid, &f2, true).unwrap();
    write_payload(&mut lane2, MsgType::FileInline, FLAG_EOS, sid, &[], false).unwrap();

    let r1 = decode_file_ack(&read_receipt(&mut lane2).payload).unwrap();
    let r2 = decode_file_ack(&read_receipt(&mut lane2).payload).unwrap();
    let eos = read_receipt(&mut lane2);
    assert!(r1.ok && r1.op_id == 1);
    assert!(r2.ok && r2.op_id == 2);
    assert!(eos.is_eos() && eos.msg_type == MsgType::FileReceipt);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "retry stalled for {:?}",
        started.elapsed()
    );
    write_payload(&mut lane2, MsgType::StreamRelease, 0, sid, &[], false).unwrap();
    lane2.shutdown();
    lane1.shutdown();
    assert_eq!(fs::read(remote.join("second.txt")).unwrap(), b"second-data");
    assert_eq!(env.server.state.buffer.used_bytes(), 0);
}

#[test]
fn upload_cancellation_stops_promptly_and_releases_buffer_and_temp_files() {
    use super::client::UploadFile;
    use super::protocol::FileExpectation;
    let env = TestPeerEnv::with_rtt(AccessScope::FullAccess, false, 15);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    fs::create_dir(&local).unwrap();
    fs::create_dir(&remote).unwrap();
    let items: Vec<_> = (0..120u32)
        .map(|op_id| {
            let path = local.join(format!("f_{op_id:03}.bin"));
            fs::write(&path, vec![op_id as u8; 4096]).unwrap();
            let meta = fs::metadata(&path).unwrap();
            let (mtime_sec, mtime_nsec) =
                super::fs_ops::system_time_to_sec_nsec(meta.modified().unwrap());
            UploadFile {
                op_id,
                rel: format!("f_{op_id:03}.bin"),
                path,
                target: None,
                staged: false,
                source: FileExpectation {
                    size: 4096,
                    mtime_sec,
                    mtime_nsec,
                    file_id: super::fs_ops::meta_file_id(&meta),
                    hash: None,
                },
            }
        })
        .collect();
    let progress = Progress::default();
    let res = env.session.stream_put_small_files(
        &SecurityPolicy::to_wire_path(&remote),
        &items,
        false,
        Deletion::Permanent,
        "",
        crate::model::Style::Folder,
        "",
        false,
        BatchLanes::only(1),
        &progress,
        &|_| {
            progress.cancel.store(true, Relaxed);
        },
    );
    assert!(res.is_err());
    assert_eq!(env.server.state.buffer.used_bytes(), 0);
    for entry in fs::read_dir(&remote).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!name.ends_with(".sfs_tmp"), "leaked temp file: {name}");
    }
}

#[cfg(unix)]
#[test]
fn directory_replace_and_symlink_guards_protect_batch_mkdir_validate_and_delete() {
    use super::protocol::{
        BatchDeleteItem, BatchDeleteReq, BatchMkdirReq, BatchValidateReq, ValidateItemReq,
    };
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let root = env._tmp.path().join("dirs");
    let wire = SecurityPolicy::to_wire_path(&root);
    fs::create_dir_all(root.join("victim")).unwrap();
    fs::create_dir_all(root.join("real_target")).unwrap();
    std::os::unix::fs::symlink(root.join("real_target"), root.join("link_dir")).unwrap();

    // batch_mkdir must reject an existing symlink at the target path.
    let mk = env
        .session
        .batch_mkdir(&BatchMkdirReq {
            require_absent: false,
            continue_on_error: false,
            root_path: wire.clone(),
            rel_dirs: vec![(1, "link_dir".into()), (2, "link_dir/child".into())],
        })
        .unwrap();
    assert!(!mk[0].ok && !mk[1].ok);

    // Capture original directory inode, then replace the directory with a new one.
    let old_id = super::fs_ops::meta_file_id(&fs::symlink_metadata(root.join("victim")).unwrap());
    assert_ne!(old_id, 0);
    fs::rename(root.join("victim"), root.join("holder")).unwrap();
    fs::create_dir(root.join("victim")).unwrap();
    let new_id = super::fs_ops::meta_file_id(&fs::symlink_metadata(root.join("victim")).unwrap());
    assert_ne!(new_id, old_id);
    let val = env
        .session
        .batch_validate(
            &BatchValidateReq {
                root_path: wire.clone(),
                items: vec![ValidateItemReq {
                    op_id: 10,
                    rel_path: "victim".into(),
                    expect_exists: true,
                    expect_dir: true,
                    expected_file_id: old_id,
                    ..Default::default()
                }],
            },
            false,
        )
        .unwrap();
    assert_eq!(val.mismatches.len(), 1);
    assert!(val.mismatches[0].reason.contains("已被替换"));

    let del = env
        .session
        .batch_delete(&BatchDeleteReq {
            root_path: wire.clone(),
            deletion: Deletion::Permanent,
            version_folder: String::new(),
            version_style: crate::model::Style::Folder,
            timestamp_tag: String::new(),
            retain: false,
            continue_on_error: false,
            items: vec![BatchDeleteItem {
                op_id: 11,
                rel_path: "victim".into(),
                is_dir: true,
                expected_size: 0,
                expected_mtime_sec: 0,
                expected_mtime_nsec: 0,
                expected_file_id: old_id,
                expected_hash: None,
            }],
        })
        .unwrap();
    assert!(!del[0].ok);
    assert!(root.join("victim").is_dir());

    // batch_delete must reject deleting a symlink when expecting a real directory.
    let del_link = env
        .session
        .batch_delete(&BatchDeleteReq {
            root_path: wire,
            deletion: Deletion::Permanent,
            version_folder: String::new(),
            version_style: crate::model::Style::Folder,
            timestamp_tag: String::new(),
            retain: false,
            continue_on_error: false,
            items: vec![BatchDeleteItem {
                op_id: 12,
                rel_path: "link_dir".into(),
                is_dir: true,
                expected_size: 0,
                expected_mtime_sec: 0,
                expected_mtime_nsec: 0,
                expected_file_id: 0,
                expected_hash: None,
            }],
        })
        .unwrap();
    assert!(!del_link[0].ok);
    assert!(root.join("real_target").is_dir());
}

#[test]
fn stream_stages_next_file_while_first_commit_is_blocked_and_cleans_up_on_failure() {
    use super::{
        fs_ops,
        protocol::{decode_stream_file, encode_stream_file},
        stream::Buffer,
    };
    let root = tempfile::tempdir().unwrap();
    let buffer = Buffer::new(4096);
    let (tx, rx) = crossbeam_channel::unbounded();
    let (staged, observed) = crossbeam_channel::bounded(1);
    let submit = |op_id| {
        let data = vec![op_id as u8; 64];
        let space = buffer.reserve(data.len(), &false.into()).unwrap();
        let cspace = super::client::CreditSpace::untracked(space);
        tx.send((
            cspace,
            decode_stream_file(
                encode_stream_file(
                    &mut data.as_slice(),
                    op_id,
                    0,
                    &op_id.to_string(),
                    (1_700_000_000, 0),
                    0o600,
                    data.len() as u64,
                )
                .unwrap()
                .0,
            )
            .unwrap(),
        ))
        .unwrap();
    };
    submit(1);
    let mut second = None;
    let error = fs_ops::stage_stream(
        rx,
        |file| {
            let tmp = sfs_peer::platform::StageFile::in_dir(root.path())?;
            if file.op_id == 2 {
                second = Some(tmp.path().to_owned());
            }
            if file.op_id == 3 {
                staged.send(fs::read(second.as_ref().unwrap())?).unwrap();
            }
            Ok(Some((tmp, ())))
        },
        |files| {
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].file.op_id, 1);
            submit(2);
            submit(3);
            assert_eq!(
                observed.recv_timeout(Duration::from_secs(5)).unwrap(),
                vec![2; 64]
            );
            // Simulate a publish failure while the network is still open.
            anyhow::bail!("commit failed")
        },
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "commit failed");
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    assert_eq!(buffer.used_bytes(), 0);
}

#[test]
fn repeated_peer_mirrors_preserve_nested_directories_until_copies_succeed() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    fs::create_dir(&local).unwrap();
    fs::create_dir(&remote).unwrap();
    let mut job = mirror_pair(&env, &local, &remote);
    job.verify = true;
    env.session.budget.resize(4);
    env.server.state.buffer.resize(4 << 20);
    for round in 0..6 {
        let (source, dest) = if round % 2 == 0 {
            job.mode = Mode::Mirror;
            (&local, &remote)
        } else {
            job.mode = Mode::Reverse;
            (&remote, &local)
        };
        let dir = format!("tree-{round}/深/level");
        fs::create_dir_all(source.join(&dir).join("empty")).unwrap();
        fs::create_dir_all(dest.join("obsolete/deep/leaf")).unwrap();
        let obsolete = dest.join("obsolete/deep/leaf/keep-until-success");
        fs::write(&obsolete, b"old").unwrap();
        for i in 0..48 {
            fs::write(
                source.join(&dir).join(i.to_string()),
                vec![i as u8; 1024 * i],
            )
            .unwrap();
        }
        let compare =
            || engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
        let stale = compare();
        fs::write(source.join(&dir).join("1"), b"changed").unwrap();
        assert!(stale.apply(&Progress::default()).is_err());
        assert_eq!(fs::read(&obsolete).unwrap(), b"old");
        let preview = compare();
        apply_like_desktop(&preview);
        assert!(dest.join(&dir).join("empty").is_dir());
        assert!(!dest.join("obsolete").exists());
        for i in 0..48 {
            let path = format!("{dir}/{i}");
            assert_eq!(
                fs::read(source.join(&path)).unwrap(),
                fs::read(dest.join(path)).unwrap()
            );
        }
        assert_eq!(fs::read_dir(dest.join(&dir)).unwrap().count(), 49);
        assert_eq!(engine::Totals::calculate(&compare().rows).count, 0);
        assert_eq!(env.server.state.buffer.used_bytes(), 0);
        assert_eq!(env.session.budget.reserved_bytes(), 0);
    }
}

#[test]
fn peer_desktop_deletes() {
    // Isolate the process-wide frame counters and never use the desktop's trash.
    const CHILD: &str = "SFS_TEST_DELETE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let data = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "peer::tests::peer_desktop_deletes",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("XDG_DATA_HOME", data.path())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    desktop_deletes(Deletion::Permanent);
    #[cfg(target_os = "linux")]
    {
        desktop_deletes(Deletion::Recycle);
        let trash = std::path::PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap())
            .join("Trash/files");
        assert_eq!(fs::read_dir(trash).unwrap().count(), 401);
    }
}

fn desktop_deletes(deletion: Deletion) {
    use super::protocol::{MsgType, traffic};
    let rtt = std::env::var("SFS_BENCH_RTT_MS")
        .ok()
        .and_then(|ms| ms.parse::<u64>().ok())
        .unwrap_or(0)
        .min(1000);
    let env = TestPeerEnv::with_rtt(AccessScope::FullAccess, false, rtt);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    fs::create_dir(&local).unwrap();
    fs::create_dir(&remote).unwrap();
    for mode in ["sync", "reverse", "manual", "mixed"] {
        let mut job = mirror_pair(&env, &local, &remote);
        job.protection.deletion = deletion;
        if mode == "reverse" {
            job.mode = Mode::Reverse;
        }
        if mode == "mixed" {
            let second = env._tmp.path().join("second");
            let target = env._tmp.path().join("target");
            fs::create_dir(&second).unwrap();
            fs::create_dir(&target).unwrap();
            fs::write(target.join("other"), "extra").unwrap();
            job.pairs
                .push(mirror_pair(&env, &second, &target).pairs.remove(0));
        }
        let root = if mode == "reverse" { &local } else { &remote };
        for i in 0..100 {
            fs::write(root.join(format!("{i:03}")), "extra").unwrap();
        }
        let plan = engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
        traffic::take();
        let start = Instant::now();
        if mode == "manual" {
            let edits = plan
                .preview_edits(
                    &(0..plan.rows.len()).collect::<Vec<_>>(),
                    &engine::EditRequest {
                        mode: if job.protection.deletion == Deletion::Recycle {
                            engine::EditMode::Recycle
                        } else {
                            engine::EditMode::Remove
                        },
                        sides: [false, true],
                        ..Default::default()
                    },
                )
                .unwrap();
            let p = Progress::default();
            plan.apply_edits(&edits, &p).unwrap();
            assert_eq!(p.done.load(Relaxed), 100);
        } else {
            assert_eq!(
                apply_like_desktop(&plan).remove,
                if mode == "mixed" { 101 } else { 100 }
            );
        }
        let (_, _, frames) = traffic::take();
        eprintln!(
            "delete {deletion:?} {mode}: {:?} {frames:?}",
            start.elapsed()
        );
        let count = |kind| {
            frames
                .iter()
                .find(|(k, _)| *k == kind)
                .map_or(0, |(_, n)| *n)
        };
        assert_eq!(count(MsgType::StatPath), 0);
        assert_eq!(
            count(MsgType::BatchDelete),
            match mode {
                "reverse" => 0,
                "mixed" => 2,
                _ => 1,
            }
        );
        for i in 0..100 {
            assert!(!root.join(format!("{i:03}")).exists());
        }
        if mode == "mixed" {
            assert!(!env._tmp.path().join("target/other").exists());
        }
    }
}

#[test]
fn manual_peer_deletes_check_the_whole_selection_before_writing() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    fs::create_dir(&local).unwrap();
    fs::create_dir(&remote).unwrap();
    let mut job = mirror_pair(&env, &local, &remote);
    job.compare = Compare::Content;
    for name in ["a", "b"] {
        fs::write(local.join(name), b"old").unwrap();
        fs::write(remote.join(name), b"old").unwrap();
    }
    let plan = engine::compare(job, &env.client_data, &Progress::default()).unwrap();
    let edits = plan
        .preview_edits(
            &[0, 1],
            &engine::EditRequest {
                mode: engine::EditMode::Remove,
                sides: [false, true],
                ..Default::default()
            },
        )
        .unwrap();
    let changed = remote.join("b");
    let before = fs::metadata(&changed).unwrap().modified().unwrap();
    fs::write(&changed, b"new").unwrap();
    fs::File::options()
        .write(true)
        .open(&changed)
        .unwrap()
        .set_modified(before)
        .unwrap();
    let p = Progress::default();
    assert!(plan.apply_edits(&edits, &p).is_err());
    assert_eq!(p.done.load(Relaxed), 0);
    assert_eq!(fs::read(remote.join("a")).unwrap(), b"old");
    assert_eq!(fs::read(changed).unwrap(), b"new");
}

#[test]
fn manual_peer_delete_recovers_a_lost_batch_receipt() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    fs::create_dir(&local).unwrap();
    fs::create_dir_all(remote.join("folder")).unwrap();
    for name in ["a", "b"] {
        fs::write(remote.join("folder").join(name), b"old").unwrap();
    }
    let job = mirror_pair(&env, &local, &remote);
    let plan = engine::compare(job, &env.client_data, &Progress::default()).unwrap();
    let folder = plan
        .rows
        .iter()
        .position(|r| r.rel == std::path::Path::new("folder"))
        .unwrap();
    let edits = plan
        .preview_edits(
            &[folder],
            &engine::EditRequest {
                mode: engine::EditMode::Remove,
                sides: [false, true],
                ..Default::default()
            },
        )
        .unwrap();
    env.server
        .state
        .set_drop_frame(Some(super::protocol::MsgType::BatchDeleteResp));
    let p = Progress::default();
    plan.apply_edits(&edits, &p).unwrap();
    assert_eq!(p.done.load(Relaxed), 3);
    assert!(!remote.join("folder").exists());
    assert_eq!(env.server.state.drop_frame.load(Relaxed), 0);
}

#[test]
fn peer_bidirectional_new_directories() {
    let rtt = std::env::var("SFS_BENCH_RTT_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
        .min(1000);
    let env = TestPeerEnv::with_rtt(AccessScope::FullAccess, false, rtt);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    let mut job = mirror_pair(&env, &local, &remote);
    job.mode = Mode::TwoWay;
    for i in 0..60 {
        let root = if i % 2 == 0 { &local } else { &remote };
        fs::create_dir_all(root.join(format!("dir{i:02}/nested"))).unwrap();
    }
    let plan = engine::compare(job.clone(), &env.client_data, &Progress::default()).unwrap();
    let before = env.session.stream_counter();
    let start = Instant::now();
    assert_eq!(apply_like_desktop(&plan).count, 120);
    let requests = env.session.stream_counter() - before;
    eprintln!(
        "Peer directory creation: {:?}, {requests} requests",
        start.elapsed()
    );
    assert!(requests < 20, "per-directory RPCs: {requests}");
    for i in 0..60 {
        for root in [&local, &remote] {
            assert!(root.join(format!("dir{i:02}/nested")).is_dir());
        }
    }
    let next = engine::compare(job, &env.client_data, &Progress::default()).unwrap();
    assert_eq!(engine::Totals::calculate(&next.rows).count, 0);
}

#[test]
fn peer_directory_batch_refuses_late_directory_and_stops_before_children() {
    use super::protocol::BatchMkdirReq;
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let remote = env._tmp.path().join("remote");
    fs::create_dir_all(remote.join("late")).unwrap();
    let mut request = BatchMkdirReq {
        root_path: SecurityPolicy::to_wire_path(&remote),
        require_absent: true,
        continue_on_error: false,
        rel_dirs: vec![(0, "late".into()), (1, "late/child".into())],
    };
    let results = env.session.batch_mkdir(&request).unwrap();
    assert!(results.iter().all(|r| !r.ok));
    assert!(!remote.join("late/child").exists());
    request.require_absent = false;
    assert!(
        env.session
            .batch_mkdir(&request)
            .unwrap()
            .iter()
            .all(|r| r.ok)
    );
    assert!(remote.join("late/child").is_dir());
}

#[test]
fn manual_peer_delete_pins_retry_contents_on_the_owner() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    fs::create_dir(&local).unwrap();
    fs::create_dir(&remote).unwrap();
    fs::write(remote.join("file"), vec![9; 3 << 20]).unwrap();
    let mut job = mirror_pair(&env, &local, &remote);
    job.retry_count = 1;
    let plan = engine::compare(job, &env.client_data, &Progress::default()).unwrap();
    let edits = plan
        .preview_edits(
            &[0],
            &engine::EditRequest {
                mode: engine::EditMode::Remove,
                sides: [false, true],
                ..Default::default()
            },
        )
        .unwrap();
    let before = env.session.bytes_recv.load(Relaxed);
    plan.apply_edits(&edits, &Progress::default()).unwrap();
    assert!(!remote.join("file").exists());
    assert_eq!(env.session.bytes_recv.load(Relaxed), before);
}

#[cfg(unix)]
#[test]
fn desktop_peer_scan_continue_on_error_skips_unreadable_remote_subdir() {
    use std::os::unix::fs::PermissionsExt;

    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    struct RestorePerm(std::path::PathBuf);
    impl Drop for RestorePerm {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    fs::create_dir_all(local.join("ok_dir")).unwrap();
    fs::create_dir_all(remote.join("locked_dir")).unwrap();
    fs::write(local.join("ok_dir/a.txt"), b"hello-desktop-peer").unwrap();
    fs::write(remote.join("locked_dir/hidden.txt"), b"nope").unwrap();

    fs::set_permissions(remote.join("locked_dir"), fs::Permissions::from_mode(0o000)).unwrap();
    let _guard = RestorePerm(remote.join("locked_dir"));

    let mut job = mirror_pair(&env, &local, &remote);
    job.continue_on_error = true;
    let plan = engine::compare(job, &env.client_data, &Progress::default()).unwrap();
    assert!(
        plan.scan_errors() >= 1,
        "unreadable remote subdir must be recorded as a scan error"
    );
    let progress = Progress::default();
    let res = plan.apply(&progress);
    assert!(
        res.is_err(),
        "desktop apply reports partial completion summary when scan errors were skipped"
    );
    assert_eq!(
        fs::read(remote.join("ok_dir/a.txt")).unwrap(),
        b"hello-desktop-peer"
    );
    assert!(remote.join("locked_dir").exists());
}

#[test]
fn desktop_peer_batch_continue_on_error_streams_healthy_files_without_rtt_cliff() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let local = env._tmp.path().join("local");
    let remote = env._tmp.path().join("remote");
    fs::create_dir(&local).unwrap();
    fs::create_dir(&remote).unwrap();
    for i in 0..30 {
        fs::write(local.join(format!("f_{i:02}.txt")), format!("payload-{i}")).unwrap();
    }
    let mut job = mirror_pair(&env, &local, &remote);
    job.continue_on_error = true;
    let plan = engine::compare(job, &env.client_data, &Progress::default()).unwrap();

    // Remove the very first file locally after compare so preflight/upload skips ONLY f_00.txt
    fs::remove_file(local.join("f_00.txt")).unwrap();

    let before_streams = env.session.stream_counter();
    let progress = Progress::default();
    let res = plan.apply(&progress);
    assert!(
        res.is_err(),
        "partial skip still reports non-zero error summary"
    );
    let streams_used = env.session.stream_counter() - before_streams;
    assert!(
        streams_used < 20,
        "must not fall back to O(N) per-file RPCs for 29 healthy files (used {streams_used} streams)"
    );
    assert!(!remote.join("f_00.txt").exists());
    for i in 1..30 {
        assert_eq!(
            fs::read_to_string(remote.join(format!("f_{i:02}.txt"))).unwrap(),
            format!("payload-{i}")
        );
    }
    let errs = progress.file_errors.lock().unwrap();
    assert_eq!(
        errs.len(),
        1,
        "only f_00.txt should be recorded as failed: {errs:?}"
    );
}

#[test]
fn peer_manager_auto_restarts_listening_when_in_peer_view_and_idle() {
    let tmp = tempfile::tempdir().unwrap();
    let mut mgr = super::PeerManager::new(tmp.path().to_owned());
    mgr.enter_peer_view();
    assert!(mgr.listen_port().is_some());
    assert!(mgr.is_discovering());
    // Simulate Desktop stopping listener while connected, then remote disconnecting while sheet stays open
    mgr.stop_discovery_and_listener();
    assert!(mgr.listen_port().is_none());
    assert!(!mgr.is_discovering());
    let _ = mgr.poll();
    assert!(
        mgr.listen_port().is_some() && mgr.is_discovering(),
        "PeerManager must auto-restart listening & discovery when in_peer_view and all sessions are gone"
    );
    mgr.leave_peer_view();
}

#[cfg(unix)]
#[test]
fn peer_remote_mkdir_exclusive_enforces_exclusivity_symlink_guard_and_writer_lock() {
    let env = TestPeerEnv::new(AccessScope::FullAccess, false);
    let root = env._tmp.path().join("mkdir_excl");
    let escape = env._tmp.path().join("escape_target");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&escape).unwrap();
    std::os::unix::fs::symlink(&escape, root.join("link_parent")).unwrap();

    let uri = format_peer_uri(
        &env.server_id.device_id,
        &SecurityPolicy::to_wire_path(&root),
    );
    let remote =
        crate::engine::remote::Remote::new(crate::engine::remote::Address::parse(&uri).unwrap());

    // Creating a brand-new directory succeeds.
    remote
        .test_peer_mkdir_exclusive(std::path::Path::new("fresh"))
        .unwrap();
    assert!(root.join("fresh").is_dir());

    // Creating an already-existing directory must fail (require_absent = true).
    assert!(
        remote
            .test_peer_mkdir_exclusive(std::path::Path::new("fresh"))
            .is_err()
    );

    // Traversing through a symlink parent must be rejected and never write outside root.
    assert!(
        remote
            .test_peer_mkdir_exclusive(std::path::Path::new("link_parent/escaped"))
            .is_err()
    );
    assert!(!escape.join("escaped").exists());

    // When a foreign writer lock replaces our lock marker, mkdir_exclusive must fail with ERR_LOCK.
    let wire = SecurityPolicy::to_wire_path(&root);
    let lock_id = env.session.acquire_lock(&wire).unwrap();
    let marker = root.join(".shadowfilesync/writer.lock");
    fs::rename(&marker, root.join("old.lock")).unwrap();
    fs::write(&marker, b"").unwrap();
    let err = remote
        .test_peer_mkdir_exclusive(std::path::Path::new("under_lock"))
        .unwrap_err();
    assert!(!root.join("under_lock").exists());
    let msg = format!("{err:#}");
    assert!(
        msg.contains("ERR_LOCK") || msg.contains("锁"),
        "expected lock rejection, got: {msg}"
    );
    env.session.release_lock(lock_id);
}
