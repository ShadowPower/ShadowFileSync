//! End-to-end integration, security, and performance stress tests for ShadowFileSync Peer sync.
#![allow(deprecated, clippy::field_reassign_with_default)]
use super::client::PeerSession;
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

struct TestPeerEnv {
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
            pair_tx,
            Arc::new(|_| {}),
        )
        .unwrap();

        let addr = std::net::SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            server.listen_addr.port(),
        );
        let session = PeerSession::connect(
            &[addr],
            client_id.clone(),
            "TestClient".into(),
            Some(server_id.pubkey),
            |_| panic!("trusted client should auto-authorize without prompt"),
        )
        .unwrap();
        register_session(session.clone());

        Self {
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
    let roots = env.session.get_roots().unwrap();
    assert!(roots.restricted);
    assert_eq!(roots.volumes.len(), 1);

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

    let plan2 = engine::compare(job, &env.client_data, &Progress::default()).unwrap();
    assert_eq!(engine::Totals::calculate(&plan2.rows).right, 1);
    plan2.apply(&Progress::default()).unwrap();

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
        ALL_CAPABILITIES, Frame, HelloAckMsg, MsgType, PROTOCOL_VERSION, read_frame, write_frame,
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
            capabilities: ALL_CAPABILITIES,
            device_id: rogue_id_clone.device_id.clone(),
            device_name: "EvilHost".into(),
            os: super::identity::PeerOs::current(),
            app_version: env!("CARGO_PKG_VERSION").into(),
            authorized: true,
            read_only: false,
            restricted: false,
            session_token: "forged-token".into(),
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

    let policy = SecurityPolicy {
        access_scope: AccessScope::RestrictedRoots {
            roots: vec![allowed.clone()],
        },
        read_only: false,
        data_dir: data_dir.clone(),
    };

    // 1. version_folder outside RestrictedRoots must fail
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
        )
        .is_err()
    );
    assert!(
        target.exists(),
        "file must not be moved when version_folder is unauthorized"
    );

    // 2. version_folder pointing at data_dir must fail even under FullAccess
    let full_policy = SecurityPolicy {
        access_scope: AccessScope::FullAccess,
        read_only: false,
        data_dir: data_dir.clone(),
    };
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
            root_path: root_wire.clone(),
            deletion: Deletion::Permanent,
            version_folder: String::new(),
            version_style: Style::Folder,
            timestamp_tag: String::new(),
            items: vec![BatchDeleteItem {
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
        .batch_validate(&BatchValidateReq {
            root_path: root_wire,
            items: vec![
                ValidateItemReq {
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
        })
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
        None,
        move |dev, pk| dev == sid_id && *pk == sid_pub,
        None,
        None,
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
        None,
        |_, _| false,
        None,
        None,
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
        None,
        |_, _| true,
        None,
        None,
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
            |batches| {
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
