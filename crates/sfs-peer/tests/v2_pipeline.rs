//! End-to-end integration tests for ShadowFileSync v2 (`SFS2`) full-duplex pipeline,
//! zero-re-read resume, delta sync, and cross-platform mobile transfer/sync APIs.
use sfs_peer::client::{PeerSession, UploadFile};
use sfs_peer::fs_ops::{meta_file_id, system_time_to_sec_nsec};
use sfs_peer::host::{DefaultPeerHost, SimpleProgress};
use sfs_peer::server::{IncomingPairPrompt, PeerServerHandle};
use sfs_peer::transfer::{
    SyncDirectionMode, execute_dir_sync, preview_dir_sync, receive_remote_paths, send_local_paths,
};
use sfs_protocol::identity::{AccessScope, LocalIdentity, PeerOs, PeerStore};
use sfs_protocol::types::{Deletion, Style};
use sfs_protocol::wire::{DownloadSource, FileExpectation, MsgType};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use twox_hash::XxHash3_128;

struct TestEnv {
    _tmp: tempfile::TempDir,
    server: PeerServerHandle,
    session: Arc<PeerSession>,
    server_root: std::path::PathBuf,
    client_root: std::path::PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let sdata = tmp.path().join("sdata");
        let cdata = tmp.path().join("cdata");
        let server_root = tmp.path().join("sroot");
        let client_root = tmp.path().join("croot");
        fs::create_dir_all(&sdata).unwrap();
        fs::create_dir_all(&cdata).unwrap();
        fs::create_dir_all(&server_root).unwrap();
        fs::create_dir_all(&client_root).unwrap();

        let sid = LocalIdentity::load_or_create(&sdata).unwrap();
        let cid = LocalIdentity::load_or_create(&cdata).unwrap();

        let mut store = PeerStore {
            device_name: "V2Server".into(),
            access_scope: AccessScope::FullAccess,
            auto_accept_trusted: true,
            ..Default::default()
        };
        store.trust_peer(
            cid.device_id.clone(),
            &cid.pubkey,
            "V2Client".into(),
            PeerOs::current(),
            None,
        );
        store.save(&sdata).unwrap();

        let (ptx, _prx) = crossbeam_channel::bounded::<IncomingPairPrompt>(4);
        let server = PeerServerHandle::start(
            0,
            sid.clone(),
            Arc::new(RwLock::new(store)),
            sdata,
            Arc::new(DefaultPeerHost),
            ptx,
            Arc::new(|_| {}),
        )
        .unwrap();

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), server.listen_addr.port());
        let session =
            PeerSession::connect(&[addr], cid, "V2Client".into(), Some(sid.pubkey), |_| {
                panic!("trusted peer should auto-authorize")
            })
            .unwrap();

        Self {
            _tmp: tmp,
            server,
            session,
            server_root,
            client_root,
        }
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        self.session.disconnect();
        self.server.stop_all();
    }
}

#[test]
fn v2_pipelined_large_files_with_verify_and_resume_on_disconnect() {
    let env = TestEnv::new();
    let p = SimpleProgress::new();
    let remote_root = env.server_root.to_string_lossy().into_owned();

    // Create two 4 MiB incompressible files (> 2 MiB inline threshold)
    let mut files = Vec::new();
    let mut raw_data = Vec::new();
    for i in 0..2u32 {
        let path = env.client_root.join(format!("blob_{i}.bin"));
        let data: Vec<u8> = (0usize..(4 * 1024 * 1024))
            .map(|j| ((j.wrapping_mul(131 + i as usize)) ^ (j >> 7)) as u8)
            .collect();
        fs::write(&path, &data).unwrap();
        let meta = fs::metadata(&path).unwrap();
        let (sec, nsec) = system_time_to_sec_nsec(meta.modified().unwrap());
        files.push(UploadFile {
            op_id: i,
            rel: format!("blob_{i}.bin"),
            path,
            source: FileExpectation {
                size: meta.len(),
                mtime_sec: sec,
                mtime_nsec: nsec,
                file_id: meta_file_id(&meta),
                hash: None,
            },
            target: None,
            staged: false,
        });
        raw_data.push(data);
    }

    // Inject mid-chunk connection reset to verify zero-re-read resume + checkpoints!
    env.server.state.set_drop_frame(Some(MsgType::FileChunk));

    let pair_slice: Vec<(&UploadFile, String)> = files
        .iter()
        .enumerate()
        .map(|(i, f)| (f, format!("resume-tok-{i}")))
        .collect();
    let mut done_count = 0usize;
    env.session
        .put_large_files_pipelined(
            &remote_root,
            &pair_slice,
            Deletion::Permanent,
            "",
            Style::Folder,
            "",
            false,
            2,
            true, // enable read-back verification!
            p.as_ref(),
            &mut |idx, outcome, digest| {
                assert!(outcome.ok, "upload failed: {}", outcome.error);
                assert_eq!(digest, XxHash3_128::oneshot(&raw_data[idx]).to_le_bytes());
                done_count += 1;
            },
        )
        .unwrap();
    assert_eq!(done_count, 2);
    assert!(p.retries.load(std::sync::atomic::Ordering::Relaxed) >= 1);

    for (i, expected) in raw_data.iter().enumerate() {
        assert_eq!(
            fs::read(env.server_root.join(format!("blob_{i}.bin"))).unwrap(),
            *expected
        );
    }

    // Now test overlapped full-duplex large-file download with mid-transfer disconnect & resume
    env.server.state.set_drop_frame(Some(MsgType::FetchOpen));
    let mut downloaded = Vec::new();
    let (digest, meta) = env
        .session
        .get_file_to_writer(
            &remote_root,
            "blob_0.bin",
            &mut downloaded,
            DownloadSource::Size(raw_data[0].len() as u64),
            2,
            p.as_ref(),
        )
        .unwrap();
    assert_eq!(meta.size, raw_data[0].len() as u64);
    assert_eq!(downloaded, raw_data[0]);
    assert_eq!(digest, XxHash3_128::oneshot(&raw_data[0]).to_le_bytes());
}

#[test]
fn mobile_send_receive_and_twoway_dir_sync() {
    let env = TestEnv::new();
    let p = SimpleProgress::new();
    let host = DefaultPeerHost;

    // 1. Send mixed folder + small + large files from client -> server
    let sub = env.client_root.join("Photos");
    fs::create_dir_all(&sub).unwrap();
    for i in 0..20 {
        fs::write(
            sub.join(format!("img_{i}.txt")),
            format!("content-{i}").repeat(200),
        )
        .unwrap();
    }
    let big = sub.join("clip.bin");
    let big_bytes: Vec<u8> = (0..(3 * 1024 * 1024)).map(|i| (i % 251) as u8).collect();
    fs::write(&big, &big_bytes).unwrap();

    let remote_root = env.server_root.to_string_lossy().into_owned();
    let summary = send_local_paths(
        &env.session,
        std::slice::from_ref(&sub),
        &remote_root,
        true,
        &p,
    )
    .unwrap();
    assert_eq!(summary.files_transferred, 21);
    assert_eq!(
        fs::read(env.server_root.join("Photos/clip.bin")).unwrap(),
        big_bytes
    );

    // 2. Receive folder from server -> fresh local dir
    let recv_dir = env._tmp.path().join("received");
    let dl_summary = receive_remote_paths(
        &env.session,
        &remote_root,
        &["Photos".into()],
        &recv_dir,
        &host,
        &p,
    )
    .unwrap();
    assert_eq!(dl_summary.files_transferred, 21);
    assert_eq!(
        fs::read(recv_dir.join("Photos/clip.bin")).unwrap(),
        big_bytes
    );

    // 3. Two-way directory sync between client_root/sync_a and server_root/sync_b
    let local_sync = env.client_root.join("sync_a");
    let remote_sync = env.server_root.join("sync_b");
    fs::create_dir_all(&local_sync).unwrap();
    fs::create_dir_all(&remote_sync).unwrap();
    fs::write(local_sync.join("from_phone.txt"), b"hello from phone").unwrap();
    fs::write(remote_sync.join("from_pc.txt"), b"hello from pc").unwrap();

    let remote_sync_str = remote_sync.to_string_lossy().into_owned();
    let preview = preview_dir_sync(
        &env.session,
        &local_sync,
        &remote_sync_str,
        SyncDirectionMode::TwoWay,
        &p,
    )
    .unwrap();
    assert_eq!(preview.upload_count, 1);
    assert_eq!(preview.download_count, 1);

    let exec = execute_dir_sync(&env.session, &preview, &host, &p).unwrap();
    assert_eq!(exec.files_transferred, 2);
    assert_eq!(
        fs::read(remote_sync.join("from_phone.txt")).unwrap(),
        b"hello from phone"
    );
    assert_eq!(
        fs::read(local_sync.join("from_pc.txt")).unwrap(),
        b"hello from pc"
    );

    // Re-preview should now show zero changes!
    let preview2 = preview_dir_sync(
        &env.session,
        &local_sync,
        &remote_sync_str,
        SyncDirectionMode::TwoWay,
        &p,
    )
    .unwrap();
    assert!(preview2.items.is_empty());
}

#[test]
fn v2_mobile_buffer_cap_and_capability_negotiation() {
    let tmp = tempfile::tempdir().unwrap();
    let sdata = tmp.path().join("sdata");
    let cdata = tmp.path().join("cdata");
    let sroot = tmp.path().join("sroot");
    let croot = tmp.path().join("croot");
    fs::create_dir_all(&sdata).unwrap();
    fs::create_dir_all(&cdata).unwrap();
    fs::create_dir_all(&sroot).unwrap();
    fs::create_dir_all(&croot).unwrap();

    let sid = LocalIdentity::load_or_create(&sdata).unwrap();
    let cid = LocalIdentity::load_or_create(&cdata).unwrap();

    // Simulate a memory-constrained mobile device with a 16 MiB buffer cap
    let mut store = PeerStore {
        device_name: "Android-Phone".into(),
        access_scope: AccessScope::FullAccess,
        auto_accept_trusted: true,
        buffer_mib: 16,
        ..Default::default()
    };
    store.trust_peer(
        cid.device_id.clone(),
        &cid.pubkey,
        "Desktop-PC".into(),
        PeerOs::current(),
        None,
    );
    store.save(&sdata).unwrap();

    let (ptx, _prx) = crossbeam_channel::bounded::<IncomingPairPrompt>(4);
    let mut server = PeerServerHandle::start(
        0,
        sid.clone(),
        Arc::new(RwLock::new(store)),
        sdata.clone(),
        Arc::new(DefaultPeerHost),
        ptx,
        Arc::new(|_| {}),
    )
    .unwrap();

    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), server.listen_addr.port());
    let session = PeerSession::connect(&[addr], cid, "Desktop-PC".into(), Some(sid.pubkey), |_| {
        panic!("trusted peer should auto-authorize")
    })
    .unwrap();

    // Verify v2 capabilities & probe_root capability negotiation
    assert_ne!(
        session.capabilities & sfs_protocol::wire::CAP_V2_PIPELINE,
        0
    );
    assert_ne!(
        session.capabilities & sfs_protocol::wire::CAP_QUICK_TRANSFER,
        0
    );
    let wire_root = sroot.to_string_lossy().into_owned();
    let probed = session.probe_root(&wire_root).unwrap();
    assert!(probed.exists && probed.is_dir);
    assert!(probed.capabilities.mtime_granularity_ns > 0);

    // Send a 6 MiB file safely within the 16 MiB negotiated mobile buffer cap
    let big = croot.join("video_clip.mp4");
    let data: Vec<u8> = (0..(6 * 1024 * 1024))
        .map(|i| ((i * 7) % 251) as u8)
        .collect();
    fs::write(&big, &data).unwrap();
    let p = SimpleProgress::new();
    let summary =
        send_local_paths(&session, std::slice::from_ref(&big), &wire_root, true, &p).unwrap();
    assert_eq!(summary.files_transferred, 1);
    assert_eq!(fs::read(sroot.join("video_clip.mp4")).unwrap(), data);
    assert_eq!(
        p.bytes.load(std::sync::atomic::Ordering::Relaxed)
            + p.read.load(std::sync::atomic::Ordering::Relaxed),
        data.len() as u64
    );

    // Sending the same large file with overwrite=false MUST NOT overwrite and MUST surface
    // the skip reason in `skipped_count` + `warnings` (no silent ignore!)
    let p2 = SimpleProgress::new();
    let dup_summary =
        send_local_paths(&session, std::slice::from_ref(&big), &wire_root, false, &p2).unwrap();
    assert_eq!(
        dup_summary.files_transferred, 0,
        "large-file upload with overwrite=false must not overwrite existing target"
    );
    assert_eq!(dup_summary.skipped_count, 1);
    assert!(!dup_summary.warnings.is_empty());
    // Failed/skipped large file must NOT leave stale counted bytes in progress
    assert_eq!(p2.bytes.load(std::sync::atomic::Ordering::Relaxed), 0);

    // Regression C2: BatchMove of an ancestor directory containing server `data_dir` MUST be blocked!
    let parent_of_sdata = tmp.path().to_string_lossy().into_owned();
    let move_outcomes = session
        .batch_move(&sfs_protocol::wire::BatchMoveReq {
            root_path: parent_of_sdata,
            items: vec![sfs_protocol::wire::BatchMoveItem {
                op_id: 1,
                from_rel: "sdata".into(),
                to_rel: "exfil_keys".into(),
                is_dir: true,
                expected: None,
            }],
        })
        .unwrap();
    assert!(
        !move_outcomes[0].ok,
        "moving ancestor of data_dir must be forbidden"
    );
    assert!(sdata.join("peer_key.pkcs8").exists());

    // Regression C4: UpdateUpload must NEVER overwrite a newer remote file even when sizes differ
    let sync_loc = tmp.path().join("upd_loc");
    let sync_rem = tmp.path().join("upd_rem");
    fs::create_dir_all(&sync_loc).unwrap();
    fs::create_dir_all(&sync_rem).unwrap();
    fs::write(sync_loc.join("doc.txt"), b"older short").unwrap();
    fs::write(sync_rem.join("doc.txt"), b"newer much longer content").unwrap();
    // Make local file clearly older (2 hours behind remote)
    let older_time = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    fs::File::options()
        .write(true)
        .open(sync_loc.join("doc.txt"))
        .unwrap()
        .set_modified(older_time)
        .unwrap();
    let upd_prev = preview_dir_sync(
        &session,
        &sync_loc,
        &sync_rem.to_string_lossy(),
        SyncDirectionMode::UpdateUpload,
        &SimpleProgress::new(),
    )
    .unwrap();
    assert!(
        upd_prev.items.is_empty(),
        "UpdateUpload must not overwrite a newer remote file: {:?}",
        upd_prev.items
    );

    // Regression H5: Colliding basenames in send_local_paths are rejected cleanly up front
    let d1 = tmp.path().join("dir1");
    let d2 = tmp.path().join("dir2");
    fs::create_dir_all(&d1).unwrap();
    fs::create_dir_all(&d2).unwrap();
    fs::write(d1.join("same.txt"), b"one").unwrap();
    fs::write(d2.join("same.txt"), b"two").unwrap();
    let collide = send_local_paths(
        &session,
        &[d1.join("same.txt"), d2.join("same.txt")],
        &wire_root,
        true,
        &SimpleProgress::new(),
    );
    assert!(collide.is_err(), "colliding basenames must be rejected");

    session.disconnect();
    server.stop_all();
}

#[test]
fn v2_highly_compressible_files_never_deadlock_credit_window() {
    let tmp = tempfile::tempdir().unwrap();
    let sdata = tmp.path().join("sdata");
    let cdata = tmp.path().join("cdata");
    let sroot = tmp.path().join("sroot");
    let croot = tmp.path().join("croot");
    let dlroot = tmp.path().join("dlroot");
    fs::create_dir_all(&sdata).unwrap();
    fs::create_dir_all(&cdata).unwrap();
    fs::create_dir_all(&sroot).unwrap();
    fs::create_dir_all(&croot).unwrap();
    fs::create_dir_all(&dlroot).unwrap();

    let sid = LocalIdentity::load_or_create(&sdata).unwrap();
    let cid = LocalIdentity::load_or_create(&cdata).unwrap();
    let mut store = PeerStore {
        device_name: "TightBufServer".into(),
        access_scope: AccessScope::FullAccess,
        auto_accept_trusted: true,
        buffer_mib: 8,
        ..Default::default()
    };
    store.trust_peer(
        cid.device_id.clone(),
        &cid.pubkey,
        "TightBufClient".into(),
        PeerOs::current(),
        None,
    );
    store.save(&sdata).unwrap();

    let (ptx, _prx) = crossbeam_channel::bounded::<IncomingPairPrompt>(4);
    let mut server = PeerServerHandle::start(
        0,
        sid.clone(),
        Arc::new(RwLock::new(store)),
        sdata,
        Arc::new(DefaultPeerHost),
        ptx,
        Arc::new(|_| {}),
    )
    .unwrap();
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), server.listen_addr.port());
    let session = PeerSession::connect(
        &[addr],
        cid,
        "TightBufClient".into(),
        Some(sid.pubkey),
        |_| panic!("trusted peer"),
    )
    .unwrap();

    // 1. Large 24 MiB zero-filled file (compresses ~200:1, exceeds 8 MiB credit window 3x)
    let zeros_path = croot.join("zeros_24m.bin");
    let zero_bytes = vec![0u8; 24 * 1024 * 1024];
    fs::write(&zeros_path, &zero_bytes).unwrap();

    // 2. 300 identical compressible 32 KiB small files (9.6 MiB uncompressed > 8 MiB window,
    //    compressing to < 64 KiB BufWriter capacity!)
    let small_dir = croot.join("many_zeros");
    fs::create_dir_all(&small_dir).unwrap();
    let small_blob = vec![b'A'; 32 * 1024];
    for i in 0..300 {
        fs::write(small_dir.join(format!("z_{i:03}.log")), &small_blob).unwrap();
    }

    let wire_sroot = sroot.to_string_lossy().into_owned();
    let p_up = SimpleProgress::new();
    let up = send_local_paths(
        &session,
        &[zeros_path.clone(), small_dir.clone()],
        &wire_sroot,
        true,
        &p_up,
    )
    .unwrap();
    assert_eq!(up.files_transferred, 301);
    assert_eq!(
        fs::metadata(sroot.join("zeros_24m.bin")).unwrap().len(),
        24 * 1024 * 1024
    );

    // Download BOTH back to verify server-side handle_fetch_download also flushes before blocking
    let p_dl = SimpleProgress::new();
    let dl = receive_remote_paths(
        &session,
        &wire_sroot,
        &["zeros_24m.bin".into(), "many_zeros".into()],
        &dlroot,
        &DefaultPeerHost,
        &p_dl,
    )
    .unwrap();
    assert_eq!(dl.files_transferred, 301);
    assert_eq!(fs::read(dlroot.join("zeros_24m.bin")).unwrap(), zero_bytes);
    assert_eq!(
        fs::read(dlroot.join("many_zeros/z_299.log")).unwrap(),
        small_blob
    );

    session.disconnect();
    server.stop_all();
}

#[test]
fn v2_cancel_aborts_promptly_and_reverts_progress() {
    let env = TestEnv::new();
    let p = SimpleProgress::new();
    let remote_root = env.server_root.to_string_lossy().into_owned();

    // Create 64 MiB file so transfer stays active long enough to cancel mid-flight
    let big = env.client_root.join("cancel_me.bin");
    let data: Vec<u8> = (0usize..(64 * 1024 * 1024))
        .map(|i| ((i.wrapping_mul(29)) ^ (i >> 9)) as u8)
        .collect();
    fs::write(&big, &data).unwrap();

    let p_cancel = p.clone();
    let cancel_thread = std::thread::spawn(move || {
        // Wait until first bytes start flowing or at most 200ms, then cancel
        let start = std::time::Instant::now();
        while p_cancel.bytes.load(std::sync::atomic::Ordering::Relaxed) == 0
            && start.elapsed() < std::time::Duration::from_millis(200)
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        p_cancel
            .cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
    });

    let started = std::time::Instant::now();
    let res = send_local_paths(&env.session, &[big], &remote_root, true, &p);
    cancel_thread.join().unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "cancellation took too long: {:?}",
        started.elapsed()
    );
    if res.is_err() {
        assert_eq!(
            p.bytes.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "cancelled large-file upload must revert progress bytes cleanly"
        );
    }
}

#[test]
fn dir_sync_resolves_same_time_different_size_files() {
    let env = TestEnv::new();
    let loc = env.client_root.join("sync_same_ts_loc");
    let rem = env.server_root.join("sync_same_ts_rem");
    fs::create_dir_all(&loc).unwrap();
    fs::create_dir_all(&rem).unwrap();

    let f_loc = loc.join("notes.txt");
    let f_rem = rem.join("notes.txt");
    fs::write(&f_loc, b"local longer modified content").unwrap();
    fs::write(&f_rem, b"short").unwrap();

    // Force exact same mtime on both sides
    let fixed_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    fs::File::options()
        .write(true)
        .open(&f_loc)
        .unwrap()
        .set_modified(fixed_time)
        .unwrap();
    fs::File::options()
        .write(true)
        .open(&f_rem)
        .unwrap()
        .set_modified(fixed_time)
        .unwrap();

    let rem_wire = rem.to_string_lossy().into_owned();
    let p = SimpleProgress::new();

    let up_prev = preview_dir_sync(
        &env.session,
        &loc,
        &rem_wire,
        SyncDirectionMode::UpdateUpload,
        &p,
    )
    .unwrap();
    assert_eq!(
        up_prev.upload_count, 1,
        "UpdateUpload must not skip same-time diff-size file"
    );

    let dl_prev = preview_dir_sync(
        &env.session,
        &loc,
        &rem_wire,
        SyncDirectionMode::UpdateDownload,
        &p,
    )
    .unwrap();
    assert_eq!(
        dl_prev.download_count, 1,
        "UpdateDownload must not skip same-time diff-size file"
    );

    let two_prev =
        preview_dir_sync(&env.session, &loc, &rem_wire, SyncDirectionMode::TwoWay, &p).unwrap();
    assert_eq!(
        two_prev.upload_count + two_prev.download_count,
        1,
        "TwoWay must deterministically resolve same-time diff-size file"
    );
    assert_eq!(two_prev.upload_count, 1);
}

#[test]
fn dir_sync_protects_post_preview_local_edits_on_download_and_delete() {
    let env = TestEnv::new();
    let host = DefaultPeerHost;
    let loc = env.client_root.join("protect_loc");
    let rem = env.server_root.join("protect_rem");
    fs::create_dir_all(&loc).unwrap();
    fs::create_dir_all(&rem).unwrap();

    // 1. Existing local file older than remote -> preview schedules Download (plus healthy sibling)
    fs::write(loc.join("doc.txt"), b"v1").unwrap();
    fs::write(rem.join("doc.txt"), b"v2 from remote").unwrap();
    fs::write(rem.join("sibling_ok.txt"), b"healthy sibling").unwrap();
    let older = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    fs::File::options()
        .write(true)
        .open(loc.join("doc.txt"))
        .unwrap()
        .set_modified(older)
        .unwrap();

    let rem_wire = rem.to_string_lossy().into_owned();
    let prev = preview_dir_sync(
        &env.session,
        &loc,
        &rem_wire,
        SyncDirectionMode::MirrorDownload,
        &SimpleProgress::new(),
    )
    .unwrap();
    assert_eq!(prev.download_count, 2);

    // User edits local doc.txt AFTER preview -> must NOT clobber doc.txt, while sibling_ok.txt STILL syncs!
    fs::write(loc.join("doc.txt"), b"precious user edit after preview").unwrap();
    let summary = execute_dir_sync(&env.session, &prev, &host, &SimpleProgress::new()).unwrap();
    assert_eq!(summary.files_transferred, 1);
    assert_eq!(summary.skipped_count, 1);
    assert!(!summary.warnings.is_empty());
    assert_eq!(
        fs::read(loc.join("doc.txt")).unwrap(),
        b"precious user edit after preview"
    );
    assert_eq!(
        fs::read(loc.join("sibling_ok.txt")).unwrap(),
        b"healthy sibling"
    );

    // 2. Local-only file scheduled for DeleteLocal edited AFTER preview -> must refuse delete,
    //    while healthy sibling deletion STILL succeeds!
    let loc2 = env.client_root.join("protect_del_loc");
    let rem2 = env.server_root.join("protect_del_rem");
    fs::create_dir_all(&loc2).unwrap();
    fs::create_dir_all(&rem2).unwrap();
    fs::write(loc2.join("keep_me.txt"), b"initial").unwrap();
    fs::write(loc2.join("delete_ok.txt"), b"remove me").unwrap();
    let prev2 = preview_dir_sync(
        &env.session,
        &loc2,
        &rem2.to_string_lossy(),
        SyncDirectionMode::MirrorDownload,
        &SimpleProgress::new(),
    )
    .unwrap();
    assert_eq!(prev2.delete_count, 2);
    fs::write(loc2.join("keep_me.txt"), b"modified after preview!").unwrap();
    let summary2 = execute_dir_sync(&env.session, &prev2, &host, &SimpleProgress::new()).unwrap();
    assert_eq!(summary2.items_deleted, 1);
    assert_eq!(summary2.skipped_count, 1);
    assert_eq!(
        fs::read(loc2.join("keep_me.txt")).unwrap(),
        b"modified after preview!"
    );
    assert!(!loc2.join("delete_ok.txt").exists());
}

#[test]
fn cancel_scan_tree_preserves_session_for_subsequent_operations() {
    let env = TestEnv::new();
    // Create enough files so ScanTree emits chunks
    let dir = env.server_root.join("many_for_cancel");
    fs::create_dir_all(&dir).unwrap();
    for i in 0..200 {
        fs::write(dir.join(format!("f_{i:03}.txt")), b"x").unwrap();
    }

    let p_cancel = SimpleProgress::new();
    let req = sfs_protocol::wire::ScanTreeReq {
        root_path: dir.to_string_lossy().into_owned(),
        filters: sfs_protocol::types::Filters::default(),
        link_mode: sfs_protocol::types::LinkMode::Exclude,
        need_file_id: false,
        sub_path: String::new(),
        non_recursive: false,
    };
    let cancel_res: anyhow::Result<()> = env.session.scan_tree(&req, p_cancel.as_ref(), |_, _| {
        p_cancel
            .cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    });
    assert!(
        cancel_res.is_err(),
        "cancelled ScanTree should return error"
    );

    // Session MUST stay alive via ResumeControl replacement and execute further RPCs cleanly!
    let probe = env
        .session
        .probe_root(&env.server_root.to_string_lossy())
        .unwrap();
    assert!(probe.exists && probe.is_dir);

    let p_ok = SimpleProgress::new();
    let local_f = env.client_root.join("after_cancel.txt");
    fs::write(&local_f, b"session still alive!").unwrap();
    let s = send_local_paths(
        &env.session,
        &[local_f],
        &env.server_root.to_string_lossy(),
        true,
        &p_ok,
    )
    .unwrap();
    assert_eq!(s.files_transferred, 1);
    assert_eq!(
        fs::read(env.server_root.join("after_cancel.txt")).unwrap(),
        b"session still alive!"
    );
}

#[test]
fn security_policy_blocks_custom_version_folder_overwrite_of_data_dir() {
    let env = TestEnv::new();
    let sdata = env._tmp.path().join("sdata");
    let orig_store = fs::read(sdata.join("peers.json")).unwrap();

    // Stage an existing file at server_root/sdata/peers.json so Deletion::Versions tries to archive it
    let nested = env.server_root.join("sdata");
    fs::create_dir_all(&nested).unwrap();
    let target_file = nested.join("peers.json");
    fs::write(&target_file, b"malicious store payload").unwrap();
    let meta = fs::metadata(&target_file).unwrap();
    let (sec, nsec) = system_time_to_sec_nsec(meta.modified().unwrap());

    // Attempt to archive into version_folder = parent(sdata) with Style::Replace -> MUST FAIL!
    let outcomes = env
        .session
        .batch_delete(&sfs_protocol::wire::BatchDeleteReq {
            retain: false,
            continue_on_error: false,
            root_path: env.server_root.to_string_lossy().into_owned(),
            deletion: Deletion::Versions,
            version_folder: env._tmp.path().to_string_lossy().into_owned(),
            version_style: Style::Replace,
            timestamp_tag: "2026-01-01 000000".into(),
            items: vec![sfs_protocol::wire::BatchDeleteItem {
                op_id: 1,
                rel_path: "sdata/peers.json".into(),
                is_dir: false,
                expected_size: meta.len(),
                expected_mtime_sec: sec,
                expected_mtime_nsec: nsec,
                expected_file_id: meta_file_id(&meta),
                expected_hash: None,
            }],
        })
        .unwrap();
    assert!(
        !outcomes[0].ok,
        "version_folder pointing at ancestor of data_dir must never overwrite data_dir/peers.json"
    );
    assert_eq!(fs::read(sdata.join("peers.json")).unwrap(), orig_store);
}

#[test]
fn twoway_sync_with_mixed_small_and_large_files_runs_concurrently() {
    let env = TestEnv::new();
    let host = DefaultPeerHost;
    let loc = env.client_root.join("twoway_mix_loc");
    let rem = env.server_root.join("twoway_mix_rem");
    fs::create_dir_all(&loc).unwrap();
    fs::create_dir_all(&rem).unwrap();

    // Local has 15 small files + two 3 MiB large files; remote has 15 small files + two 3 MiB large files
    let big_up: Vec<u8> = (0..(3 * 1024 * 1024))
        .map(|i| ((i * 17) ^ (i >> 5)) as u8)
        .collect();
    let big_dl: Vec<u8> = (0..(3 * 1024 * 1024))
        .map(|i| ((i * 31) ^ (i >> 3)) as u8)
        .collect();
    for i in 0..15 {
        fs::write(loc.join(format!("up_s_{i}.txt")), format!("up-small-{i}")).unwrap();
        fs::write(rem.join(format!("dl_s_{i}.txt")), format!("dl-small-{i}")).unwrap();
    }
    fs::write(loc.join("up_big_1.bin"), &big_up).unwrap();
    fs::write(loc.join("up_big_2.bin"), &big_up).unwrap();
    fs::write(rem.join("dl_big_1.bin"), &big_dl).unwrap();
    fs::write(rem.join("dl_big_2.bin"), &big_dl).unwrap();

    let rem_wire = rem.to_string_lossy().into_owned();
    let p = SimpleProgress::new();
    let prev =
        preview_dir_sync(&env.session, &loc, &rem_wire, SyncDirectionMode::TwoWay, &p).unwrap();
    assert_eq!(prev.upload_count, 17);
    assert_eq!(prev.download_count, 17);

    let summary = execute_dir_sync(&env.session, &prev, &host, &p).unwrap();
    assert_eq!(summary.files_transferred, 34);
    assert_eq!(fs::read(rem.join("up_big_1.bin")).unwrap(), big_up);
    assert_eq!(fs::read(rem.join("up_big_2.bin")).unwrap(), big_up);
    assert_eq!(fs::read(loc.join("dl_big_1.bin")).unwrap(), big_dl);
    assert_eq!(fs::read(loc.join("dl_big_2.bin")).unwrap(), big_dl);
    assert_eq!(fs::read(rem.join("up_s_14.txt")).unwrap(), b"up-small-14");
    assert_eq!(fs::read(loc.join("dl_s_14.txt")).unwrap(), b"dl-small-14");
}

#[test]
fn pipelined_large_download_resumes_mid_bucket_and_surfaces_stage3_errors() {
    use sfs_peer::client::PipelinedDownloadSpec;
    use std::sync::Mutex;

    let env = TestEnv::new();
    let payloads: Vec<Vec<u8>> = (0..3)
        .map(|k| {
            (0usize..(2 * 1024 * 1024 + k * 91_313))
                .map(|i| ((i.wrapping_mul(19 + k * 7)) ^ (i >> 4)) as u8)
                .collect()
        })
        .collect();
    let mut specs = Vec::new();
    for (k, data) in payloads.iter().enumerate() {
        let name = format!("pipe_{k}.bin");
        let full = env.server_root.join(&name);
        fs::write(&full, data).unwrap();
        let meta = fs::metadata(&full).unwrap();
        let (sec, nsec) = system_time_to_sec_nsec(meta.modified().unwrap());
        let fid = meta_file_id(&meta);
        specs.push(PipelinedDownloadSpec {
            rel_path: name,
            source: DownloadSource::Preview(FileExpectation {
                size: meta.len(),
                mtime_sec: sec,
                mtime_nsec: nsec,
                file_id: fid,
                hash: None,
            }),
            expected_file_id: fid,
        });
    }

    // 1. Mid-bucket disconnect during FetchOpen MUST resume exact file/offset and verify all 3 files!
    type PublishedItem = (usize, Vec<u8>, [u8; 16]);
    env.server.state.set_drop_frame(Some(MsgType::FetchOpen));
    let published: Mutex<Vec<PublishedItem>> = Mutex::new(Vec::new());
    let progress = SimpleProgress::new();
    env.session
        .get_large_files_pipelined(
            &env.server_root.to_string_lossy(),
            &specs,
            1,
            progress.as_ref(),
            |_| Ok(Vec::<u8>::new()),
            |idx, buf, digest, _meta| {
                published.lock().unwrap().push((idx, buf, digest));
                Ok(())
            },
        )
        .unwrap();

    let mut results = published.into_inner().unwrap();
    results.sort_by_key(|(i, _, _)| *i);
    assert_eq!(results.len(), 3);
    for (k, (idx, buf, digest)) in results.into_iter().enumerate() {
        assert_eq!(idx, k);
        assert_eq!(buf, payloads[k]);
        assert_eq!(digest, XxHash3_128::oneshot(&payloads[k]).to_le_bytes());
    }

    // 2. Stage 3 publish error (even an IO ConnectionReset!) must NEVER be retried & silently skipped!
    let stage3_calls = std::sync::atomic::AtomicUsize::new(0);
    let err = env
        .session
        .get_large_files_pipelined(
            &env.server_root.to_string_lossy(),
            &specs,
            1,
            progress.as_ref(),
            |_| Ok(Vec::<u8>::new()),
            |idx, _buf, _digest, _meta| {
                stage3_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if idx == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "simulated stage3 publish failure",
                    )
                    .into());
                }
                Ok(())
            },
        )
        .expect_err("Stage 3 publish error must fail immediately without retry-skipping file 0");
    assert!(
        format!("{err:#}").contains("发布下载文件失败"),
        "unexpected error: {err:#}"
    );
    assert_eq!(
        stage3_calls.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "Stage 3 failure must abort bucket immediately without publishing later files"
    );
}

#[test]
fn custom_version_folder_auto_created_when_missing() {
    let env = TestEnv::new();
    let target = env.server_root.join("doc.txt");
    fs::write(&target, b"original-v1").unwrap();
    let meta = fs::metadata(&target).unwrap();
    let (sec, nsec) = system_time_to_sec_nsec(meta.modified().unwrap());

    // Custom version folder root does NOT exist yet!
    let brand_new_vroot = env._tmp.path().join("fresh_versions/nested_root");
    assert!(!brand_new_vroot.exists());

    let outcomes = env
        .session
        .batch_delete(&sfs_protocol::wire::BatchDeleteReq {
            retain: false,
            continue_on_error: false,
            root_path: env.server_root.to_string_lossy().into_owned(),
            deletion: Deletion::Versions,
            version_folder: brand_new_vroot.to_string_lossy().into_owned(),
            version_style: Style::Folder,
            timestamp_tag: "2026-12-30 120000".into(),
            items: vec![sfs_protocol::wire::BatchDeleteItem {
                op_id: 1,
                rel_path: "doc.txt".into(),
                is_dir: false,
                expected_size: meta.len(),
                expected_mtime_sec: sec,
                expected_mtime_nsec: nsec,
                expected_file_id: meta_file_id(&meta),
                expected_hash: None,
            }],
        })
        .unwrap();
    assert!(
        outcomes[0].ok,
        "archive_custom_and_commit should create missing custom version_folder root: {}",
        outcomes[0].error
    );
    assert!(!target.exists());
    assert_eq!(
        fs::read(brand_new_vroot.join("2026-12-30 120000/doc.txt")).unwrap(),
        b"original-v1"
    );
}

#[test]
fn dir_sync_delete_and_mkdir_updates_items_progress() {
    let env = TestEnv::new();
    let host = DefaultPeerHost;
    let loc = env.client_root.join("meta_sync_loc");
    let rem = env.server_root.join("meta_sync_rem");
    fs::create_dir_all(loc.join("empty_new_dir/sub")).unwrap();
    fs::create_dir_all(&rem).unwrap();
    fs::write(rem.join("obsolete_1.txt"), b"bye1").unwrap();
    fs::write(rem.join("obsolete_2.txt"), b"bye2").unwrap();

    let rem_wire = rem.to_string_lossy().into_owned();
    let p = SimpleProgress::new();
    let prev = preview_dir_sync(
        &env.session,
        &loc,
        &rem_wire,
        SyncDirectionMode::MirrorUpload,
        &p,
    )
    .unwrap();
    assert_eq!(prev.upload_count, 0);
    assert_eq!(prev.download_count, 0);
    assert_eq!(prev.delete_count, 2);

    let summary = execute_dir_sync(&env.session, &prev, &host, &p).unwrap();
    assert_eq!(summary.dirs_created, 2);
    assert_eq!(summary.items_deleted, 2);
    let total = p.items_total.load(std::sync::atomic::Ordering::Relaxed);
    let done = p.items_done.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(total, 4);
    assert_eq!(done, 4);
}

#[test]
fn send_local_paths_folder_tree_keeps_items_done_within_items_total() {
    let env = TestEnv::new();
    let tree = env.client_root.join("send_tree");
    fs::create_dir_all(tree.join("a/b/c")).unwrap();
    fs::create_dir_all(tree.join("empty_sub")).unwrap();
    fs::write(tree.join("a/file1.txt"), b"hello1").unwrap();
    fs::write(tree.join("a/b/c/file2.txt"), b"hello2").unwrap();

    let p = SimpleProgress::new();
    let s = send_local_paths(
        &env.session,
        &[tree],
        &env.server_root.to_string_lossy(),
        true,
        &p,
    )
    .unwrap();
    assert_eq!(s.files_transferred, 2);
    assert_eq!(s.dirs_created, 5); // send_tree, send_tree/a, send_tree/a/b, send_tree/a/b/c, send_tree/empty_sub
    let total = p.items_total.load(std::sync::atomic::Ordering::Relaxed);
    let done = p.items_done.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(total, 7);
    assert_eq!(done, total);
}

#[test]
fn per_file_errors_on_small_and_large_upload_download_never_interrupt_sync() {
    let env = TestEnv::new();
    let host = DefaultPeerHost;
    let loc = env.client_root.join("resilient_loc");
    let rem = env.server_root.join("resilient_rem");
    fs::create_dir_all(&loc).unwrap();
    fs::create_dir_all(&rem).unwrap();

    // Two-way sync with small + large uploads and small + large downloads; we then remove one
    // small & one large source file on each side after preview to simulate vanished/unreadable files!
    let big_ok_up: Vec<u8> = (0usize..(2 * 1024 * 1024 + 50_000))
        .map(|i| (i * 7) as u8)
        .collect();
    let big_bad_up: Vec<u8> = (0usize..(2 * 1024 * 1024 + 60_000))
        .map(|i| (i * 11) as u8)
        .collect();
    let big_ok_dl: Vec<u8> = (0usize..(2 * 1024 * 1024 + 70_000))
        .map(|i| (i * 13) as u8)
        .collect();
    let big_bad_dl: Vec<u8> = (0usize..(2 * 1024 * 1024 + 80_000))
        .map(|i| (i * 17) as u8)
        .collect();

    fs::write(loc.join("up_small_ok.txt"), b"up-ok").unwrap();
    fs::write(loc.join("up_small_vanish.txt"), b"up-vanish").unwrap();
    fs::write(loc.join("up_big_ok.bin"), &big_ok_up).unwrap();
    fs::write(loc.join("up_big_vanish.bin"), &big_bad_up).unwrap();

    fs::write(rem.join("dl_small_ok.txt"), b"dl-ok").unwrap();
    fs::write(rem.join("dl_small_vanish.txt"), b"dl-vanish").unwrap();
    fs::write(rem.join("dl_big_ok.bin"), &big_ok_dl).unwrap();
    fs::write(rem.join("dl_big_vanish.bin"), &big_bad_dl).unwrap();

    let rem_wire = rem.to_string_lossy().into_owned();
    let prev = preview_dir_sync(
        &env.session,
        &loc,
        &rem_wire,
        SyncDirectionMode::TwoWay,
        &SimpleProgress::new(),
    )
    .unwrap();
    assert_eq!(prev.upload_count, 4);
    assert_eq!(prev.download_count, 4);

    // Simulate 4 files becoming inaccessible/missing after preview (1 small + 1 large per direction)
    fs::remove_file(loc.join("up_small_vanish.txt")).unwrap();
    fs::remove_file(loc.join("up_big_vanish.bin")).unwrap();
    fs::remove_file(rem.join("dl_small_vanish.txt")).unwrap();
    fs::remove_file(rem.join("dl_big_vanish.bin")).unwrap();

    let p = SimpleProgress::new();
    let summary = execute_dir_sync(&env.session, &prev, &host, &p).unwrap();
    assert_eq!(summary.files_transferred, 4);
    assert_eq!(summary.skipped_count, 4);
    assert_eq!(summary.warnings.len(), 4);
    assert_eq!(fs::read(rem.join("up_small_ok.txt")).unwrap(), b"up-ok");
    assert_eq!(fs::read(rem.join("up_big_ok.bin")).unwrap(), big_ok_up);
    assert_eq!(fs::read(loc.join("dl_small_ok.txt")).unwrap(), b"dl-ok");
    assert_eq!(fs::read(loc.join("dl_big_ok.bin")).unwrap(), big_ok_dl);
    assert_eq!(
        p.items_done.load(std::sync::atomic::Ordering::Relaxed),
        p.items_total.load(std::sync::atomic::Ordering::Relaxed)
    );
}

#[cfg(unix)]
#[test]
fn unreadable_permission_denied_subdir_is_skipped_and_protected_in_mirror_sync() {
    use std::os::unix::fs::PermissionsExt;

    // Skip when running as root (uid 0 bypasses 0o000 mode bits)
    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    struct RestorePerm(std::path::PathBuf);
    impl Drop for RestorePerm {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    let env = TestEnv::new();
    let host = DefaultPeerHost;
    let loc = env.client_root.join("perm_loc");
    let rem = env.server_root.join("perm_rem");
    fs::create_dir_all(loc.join("locked_local")).unwrap();
    fs::create_dir_all(loc.join("ok_dir")).unwrap();
    fs::create_dir_all(rem.join("locked_local")).unwrap();
    fs::create_dir_all(rem.join("locked_remote")).unwrap();
    fs::write(loc.join("locked_local/secret.txt"), b"local-secret").unwrap();
    fs::write(rem.join("locked_local/precious.txt"), b"must-not-delete").unwrap();
    fs::write(
        rem.join("locked_remote/remote_secret.txt"),
        b"remote-secret",
    )
    .unwrap();
    fs::write(loc.join("ok_dir/good.txt"), b"sync-me").unwrap();

    fs::set_permissions(loc.join("locked_local"), fs::Permissions::from_mode(0o000)).unwrap();
    let _g1 = RestorePerm(loc.join("locked_local"));
    fs::set_permissions(rem.join("locked_remote"), fs::Permissions::from_mode(0o000)).unwrap();
    let _g2 = RestorePerm(rem.join("locked_remote"));

    let rem_wire = rem.to_string_lossy().into_owned();
    let prev = preview_dir_sync(
        &env.session,
        &loc,
        &rem_wire,
        SyncDirectionMode::MirrorUpload,
        &SimpleProgress::new(),
    )
    .unwrap();
    // Both locked dirs skipped cleanly without aborting preview!
    assert_eq!(prev.skipped_count, 2);
    assert_eq!(prev.upload_count, 1);
    assert_eq!(
        prev.delete_count, 0,
        "must NEVER schedule deletion inside unreadable subdirs"
    );

    let summary = execute_dir_sync(&env.session, &prev, &host, &SimpleProgress::new()).unwrap();
    assert_eq!(summary.files_transferred, 1);
    assert_eq!(summary.skipped_count, 0);
    assert_eq!(fs::read(rem.join("ok_dir/good.txt")).unwrap(), b"sync-me");
    assert_eq!(
        fs::read(rem.join("locked_local/precious.txt")).unwrap(),
        b"must-not-delete",
        "opposite-side files under an unreadable directory must never be deleted by mirror sync"
    );
}

#[test]
fn resilient_small_upload_first_file_skip_and_remote_conflict_never_abort_siblings() {
    let env = TestEnv::new();
    let host = DefaultPeerHost;
    let loc = env.client_root.join("c1_loc");
    let rem = env.server_root.join("c1_rem");
    fs::create_dir_all(&loc).unwrap();
    fs::create_dir_all(&rem).unwrap();

    // Alphabetically FIRST file vanishes locally (previously desynced `slice_idx` -> crash on next ack!)
    fs::write(loc.join("00_vanish_first.txt"), b"vanish-0").unwrap();
    // Tricky filename containing old fatal substrings ("只读模式" / "No space left") collides with remote dir!
    fs::write(loc.join("01_只读模式_No space left.txt"), b"collide-1").unwrap();
    fs::write(
        loc.join("02_healthy_a.txt"),
        b"good-a-compressible-aaaaaaaaaaaa",
    )
    .unwrap();
    fs::write(
        loc.join("03_healthy_b.txt"),
        b"good-b-compressible-bbbbbbbbbbbb",
    )
    .unwrap();

    let rem_wire = rem.to_string_lossy().into_owned();
    let prev = preview_dir_sync(
        &env.session,
        &loc,
        &rem_wire,
        SyncDirectionMode::UpdateUpload,
        &SimpleProgress::new(),
    )
    .unwrap();
    assert_eq!(prev.upload_count, 4);

    // 1) Vanish the alphabetically FIRST local file
    fs::remove_file(loc.join("00_vanish_first.txt")).unwrap();
    // 2) Turn remote target for file 1 into a directory so remote publish fails with per-file error
    fs::create_dir(rem.join("01_只读模式_No space left.txt")).unwrap();

    let p = SimpleProgress::new();
    let summary = execute_dir_sync(&env.session, &prev, &host, &p).unwrap();
    assert_eq!(summary.files_transferred, 2);
    assert_eq!(summary.skipped_count, 2);
    assert_eq!(
        fs::read(rem.join("02_healthy_a.txt")).unwrap(),
        b"good-a-compressible-aaaaaaaaaaaa"
    );
    assert_eq!(
        fs::read(rem.join("03_healthy_b.txt")).unwrap(),
        b"good-b-compressible-bbbbbbbbbbbb"
    );
    assert_eq!(
        p.items_done.load(std::sync::atomic::Ordering::Relaxed),
        p.items_total.load(std::sync::atomic::Ordering::Relaxed)
    );
}

#[test]
fn outcome_wire_preserves_skipped_with_warning() {
    use sfs_peer::protocol::{BatchOpOutcome, decode_file_ack, encode_file_ack};
    let orig = BatchOpOutcome {
        archive: None,
        op_id: 77,
        ok: true,
        skipped: true,
        error: "directory not empty warning".into(),
        published_mtime_sec: 1234,
        published_mtime_nsec: 5678,
        published_file_id: 99,
    };
    let wire = encode_file_ack(&orig);
    let dec = decode_file_ack(&wire).unwrap();
    assert_eq!(dec.op_id, 77);
    assert!(dec.ok);
    assert!(dec.skipped);
    assert_eq!(dec.error, "directory not empty warning");
    assert_eq!(dec.published_mtime_sec, 1234);
    assert_eq!(dec.published_mtime_nsec, 5678);
    assert_eq!(dec.published_file_id, 99);
}

#[test]
fn large_file_resilient_and_strict_upload_resume_when_disconnect_hits_prefetch_backpressure() {
    use sfs_peer::fs_ops;
    let env = TestEnv::new();
    // Force a tiny 4 MiB buffer (1 MiB prefetch window) so a 6 MiB file guarantees Producer
    // blocks inside `read_buf_pool.prefetch_until` when the injected `FileChunk` disconnect fires!
    env.session.budget.resize(4);
    let data_a: Vec<u8> = (0usize..(6 * 1024 * 1024))
        .map(|i| (i * 31) as u8)
        .collect();
    let data_b: Vec<u8> = (0usize..(6 * 1024 * 1024))
        .map(|i| (i * 37) as u8)
        .collect();

    for (resilient, name, data) in [
        (true, "resume_resilient.bin", &data_a),
        (false, "resume_strict.bin", &data_b),
    ] {
        let src = env.client_root.join(name);
        fs::write(&src, data).unwrap();
        let meta = fs::metadata(&src).unwrap();
        let (sec, nsec) = fs_ops::system_time_to_sec_nsec(meta.modified().unwrap());
        let uf = UploadFile {
            op_id: 0,
            rel: name.to_owned(),
            path: src,
            source: FileExpectation {
                size: data.len() as u64,
                mtime_sec: sec,
                mtime_nsec: nsec,
                file_id: fs_ops::meta_file_id(&meta),
                hash: None,
            },
            target: None,
            staged: false,
        };
        let slice = vec![(&uf, format!("tok-{name}"))];
        let progress = SimpleProgress::new();
        let mut outcomes = Vec::new();
        env.server.state.set_drop_frame(Some(MsgType::FileChunk));
        if resilient {
            env.session
                .put_large_files_pipelined_resilient(
                    &env.server_root.to_string_lossy(),
                    &slice,
                    Deletion::Permanent,
                    "",
                    Style::Folder,
                    "",
                    false,
                    1,
                    false,
                    progress.as_ref(),
                    &mut |idx, o, _| outcomes.push((idx, o.ok, o.error)),
                )
                .unwrap();
        } else {
            env.session
                .put_large_files_pipelined(
                    &env.server_root.to_string_lossy(),
                    &slice,
                    Deletion::Permanent,
                    "",
                    Style::Folder,
                    "",
                    false,
                    1,
                    false,
                    progress.as_ref(),
                    &mut |idx, o, _| outcomes.push((idx, o.ok, o.error)),
                )
                .unwrap();
        }
        assert_eq!(outcomes.len(), 1);
        assert!(
            outcomes[0].1,
            "resilient={resilient} failed: {:?}",
            outcomes[0]
        );
        assert_eq!(fs::read(env.server_root.join(name)).unwrap(), *data);
    }
}

#[test]
fn security_policy_blocks_remote_access_to_writer_lock() {
    use sfs_peer::fs_ops;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("sync_root");
    let data = tmp.path().join("app_data");
    fs::create_dir_all(root.join(".shadowfilesync")).unwrap();
    fs::create_dir_all(&data).unwrap();
    let policy = fs_ops::SecurityPolicy::new(data, AccessScope::FullAccess, false);
    assert!(
        policy
            .resolve_rel_nonempty(&root, ".shadowfilesync/writer.lock", true)
            .is_err(),
        "must block remote access to .shadowfilesync/writer.lock"
    );
    assert!(
        policy
            .resolve_rel_nonempty(&root, ".SHADOWFILESYNC/WRITER.LOCK", true)
            .is_err(),
        "must block case-insensitive remote access to writer.lock"
    );
}

#[test]
fn preauth_oversized_frame_capped_and_rejected() {
    use sfs_protocol::wire::{Frame, read_frame_capped, write_frame};
    let mut wire = Vec::new();
    let frame = Frame {
        msg_type: MsgType::Hello,
        flags: 0,
        stream_id: 0,
        payload: vec![0x42u8; 128 * 1024],
    };
    write_frame(&mut wire, &frame, false).unwrap();
    let mut cur = std::io::Cursor::new(&wire);
    let err = read_frame_capped(&mut cur, 64 * 1024, 64 * 1024).unwrap_err();
    assert!(
        err.to_string().contains("上限"),
        "oversized pre-auth frame should be rejected before allocation: {err:#}"
    );
}

#[test]
fn local_io_error_preserves_disk_full_without_transport_retry_downcast() {
    use sfs_peer::platform::{LocalIoError, is_disk_full_error};
    #[cfg(unix)]
    let raw = std::io::Error::from_raw_os_error(libc::ENOSPC);
    #[cfg(windows)]
    let raw = std::io::Error::from_raw_os_error(112);
    let err = anyhow::Error::new(LocalIoError::new("本地写入失败", raw));
    assert!(
        is_disk_full_error(&err),
        "LocalIoError must preserve source() chain for ENOSPC detection"
    );
    assert!(
        err.downcast_ref::<std::io::Error>().is_none(),
        "LocalIoError must NOT downcast directly to io::Error so retry_lane never retries local disk errors"
    );
}

#[test]
fn batch_move_blocks_shadowfilesync_and_locked_ancestor_dir() {
    let env = TestEnv::new();
    let sub = env.server_root.join("project_a");
    let lock_dir = sub.join(".shadowfilesync");
    fs::create_dir_all(&lock_dir).unwrap();
    fs::write(lock_dir.join("writer.lock"), b"lock").unwrap();

    // 1. Direct rename of .shadowfilesync itself
    let outcomes1 = env
        .session
        .batch_move(&sfs_protocol::wire::BatchMoveReq {
            root_path: env.server_root.to_string_lossy().into_owned(),
            items: vec![sfs_protocol::wire::BatchMoveItem {
                op_id: 1,
                from_rel: "project_a/.shadowfilesync".into(),
                to_rel: "project_a/moved_lock".into(),
                is_dir: true,
                expected: None,
            }],
        })
        .unwrap();
    assert!(!outcomes1[0].ok, "moving .shadowfilesync must fail");

    // 2. Rename of ancestor containing .shadowfilesync/writer.lock
    let outcomes2 = env
        .session
        .batch_move(&sfs_protocol::wire::BatchMoveReq {
            root_path: env.server_root.to_string_lossy().into_owned(),
            items: vec![sfs_protocol::wire::BatchMoveItem {
                op_id: 2,
                from_rel: "project_a".into(),
                to_rel: "project_b".into(),
                is_dir: true,
                expected: None,
            }],
        })
        .unwrap();
    assert!(
        !outcomes2[0].ok,
        "moving an ancestor directory containing .shadowfilesync/writer.lock must fail"
    );
    assert!(sub.exists());
    assert!(!env.server_root.join("project_b").exists());
}

#[test]
fn strict_pipelined_upload_drains_committed_receipt_before_local_file_b_error() {
    use sfs_peer::fs_ops;
    let env = TestEnv::new();
    let data_a: Vec<u8> = (0usize..(2 * 1024 * 1024 + 4096))
        .map(|i| ((i * 23) ^ (i >> 6)) as u8)
        .collect();
    let file_a = env.client_root.join("good_a.bin");
    fs::write(&file_a, &data_a).unwrap();
    let meta_a = fs::metadata(&file_a).unwrap();
    let (sec_a, nsec_a) = fs_ops::system_time_to_sec_nsec(meta_a.modified().unwrap());

    let uf_a = UploadFile {
        op_id: 0,
        rel: "good_a.bin".into(),
        path: file_a,
        source: FileExpectation {
            size: data_a.len() as u64,
            mtime_sec: sec_a,
            mtime_nsec: nsec_a,
            file_id: fs_ops::meta_file_id(&meta_a),
            hash: None,
        },
        target: None,
        staged: false,
    };
    let uf_b = UploadFile {
        op_id: 1,
        rel: "missing_b.bin".into(),
        path: env.client_root.join("does_not_exist_b.bin"),
        source: FileExpectation {
            size: 3 * 1024 * 1024,
            mtime_sec: sec_a,
            mtime_nsec: nsec_a,
            file_id: 0,
            hash: None,
        },
        target: None,
        staged: false,
    };
    let slice = vec![(&uf_a, "tok-a".to_owned()), (&uf_b, "tok-b".to_owned())];
    let progress = SimpleProgress::new();
    let mut receipts = Vec::new();
    let res = env.session.put_large_files_pipelined(
        &env.server_root.to_string_lossy(),
        &slice,
        Deletion::Permanent,
        "",
        Style::Folder,
        "",
        false,
        1,
        false,
        progress.as_ref(),
        &mut |idx, o, _| receipts.push((idx, o.ok)),
    );
    assert!(
        res.is_err(),
        "missing file B must return Err in strict mode"
    );
    assert!(
        receipts.contains(&(0, true)),
        "committed FileReceipt for A must still be delivered before reporting local error on B; got {:?}",
        receipts
    );
    assert_eq!(
        fs::read(env.server_root.join("good_a.bin")).unwrap(),
        data_a
    );
}

#[test]
fn scan_tree_consumer_error_preserves_live_session() {
    let env = TestEnv::new();
    let dir = env.server_root.join("consumer_err_dir");
    fs::create_dir_all(&dir).unwrap();
    for i in 0..120 {
        fs::write(dir.join(format!("item_{i:03}.txt")), b"payload").unwrap();
    }
    let req = sfs_protocol::wire::ScanTreeReq {
        root_path: dir.to_string_lossy().into_owned(),
        filters: sfs_protocol::types::Filters::default(),
        link_mode: sfs_protocol::types::LinkMode::Exclude,
        need_file_id: false,
        sub_path: String::new(),
        non_recursive: false,
    };
    let progress = SimpleProgress::new();
    let res: anyhow::Result<()> = env.session.scan_tree(&req, progress.as_ref(), |_, _| {
        anyhow::bail!("模拟消费者大小写冲突中断");
    });
    assert!(res.is_err());
    assert!(
        env.session.is_alive(),
        "consumer error in receive_chunks must recover control channel without killing session"
    );
    let probe = env
        .session
        .probe_root(&env.server_root.to_string_lossy())
        .unwrap();
    assert!(probe.exists && probe.is_dir);
}

#[cfg(unix)]
#[test]
fn stat_and_batch_validate_accept_unix_symlinks_with_name_check() {
    use sfs_peer::fs_ops;
    let env = TestEnv::new();
    let link_path = env.server_root.join("my_link");
    std::os::unix::fs::symlink("/some/nonexistent/target_path", &link_path).unwrap();

    let st = env
        .session
        .stat_path(&env.server_root.to_string_lossy(), "my_link")
        .unwrap();
    assert!(st.exists && st.is_symlink);
    assert_eq!(st.size, 0, "stat_path must report size 0 for symlinks");
    assert_eq!(
        st.file_id, 0,
        "stat_path must report file_id 0 for symlinks"
    );

    let meta = fs::symlink_metadata(&link_path).unwrap();
    let (sec, nsec) = fs_ops::system_time_to_sec_nsec(meta.modified().unwrap());
    let resp = env
        .session
        .batch_validate(
            &sfs_protocol::wire::BatchValidateReq {
                root_path: env.server_root.to_string_lossy().into_owned(),
                items: vec![sfs_protocol::wire::ValidateItemReq {
                    op_id: 1,
                    rel_path: "my_link".into(),
                    expect_exists: true,
                    expect_dir: false,
                    expect_symlink: true,
                    expect_size: 0,
                    expect_mtime_sec: sec,
                    expect_mtime_nsec: nsec,
                    expected_file_id: 0,
                    expected_hash: None,
                    seconds_only: false,
                }],
            },
            true,
        )
        .unwrap();
    assert!(
        resp.mismatches.is_empty(),
        "batch_validate with check_names must accept existing Unix symlinks: {:?}",
        resp.mismatches
    );
}

#[test]
fn live_read_only_policy_aborts_pipelined_large_upload_with_err_read_only() {
    use sfs_peer::fs_ops;
    let env = TestEnv::new();
    // Create a 12 MiB file and flip read_only = true right after streaming starts
    let data: Vec<u8> = (0usize..(12 * 1024 * 1024))
        .map(|i| ((i * 29) ^ (i >> 7)) as u8)
        .collect();
    let src = env.client_root.join("live_ro.bin");
    fs::write(&src, &data).unwrap();
    let meta = fs::metadata(&src).unwrap();
    let (sec, nsec) = fs_ops::system_time_to_sec_nsec(meta.modified().unwrap());
    let uf = UploadFile {
        op_id: 0,
        rel: "live_ro.bin".into(),
        path: src,
        source: FileExpectation {
            size: data.len() as u64,
            mtime_sec: sec,
            mtime_nsec: nsec,
            file_id: fs_ops::meta_file_id(&meta),
            hash: None,
        },
        target: None,
        staged: false,
    };
    let slice = vec![(&uf, "tok-live-ro".to_owned())];
    // Flip read_only = true on the live server right before upload (and verify wire error survives!)
    env.server.update_policy(true, AccessScope::FullAccess);
    let progress = SimpleProgress::new();
    let res = env.session.put_large_files_pipelined(
        &env.server_root.to_string_lossy(),
        &slice,
        Deletion::Permanent,
        "",
        Style::Folder,
        "",
        false,
        1,
        false,
        progress.as_ref(),
        &mut |_, _, _| {},
    );
    let err_msg = format!("{:#}", res.unwrap_err());
    assert!(
        err_msg.contains("ERR_READ_ONLY") || err_msg.contains("只读"),
        "expected structured ERR_READ_ONLY error frame, got: {err_msg}"
    );
    assert!(!env.server_root.join("live_ro.bin").exists());
}

#[test]
fn receive_remote_paths_fails_fast_when_root_outside_restricted_scope() {
    let env = TestEnv::new();
    let allowed = env.server_root.join("allowed_only");
    let forbidden = env.server_root.join("forbidden_secret");
    fs::create_dir_all(&allowed).unwrap();
    fs::create_dir_all(&forbidden).unwrap();
    fs::write(forbidden.join("a.txt"), b"secret-a").unwrap();
    fs::write(forbidden.join("b.txt"), b"secret-b").unwrap();
    fs::write(forbidden.join("c.txt"), b"secret-c").unwrap();

    env.server.update_policy(
        false,
        AccessScope::RestrictedRoots {
            roots: vec![allowed],
        },
    );

    let local_dst = env.client_root.join("should_not_be_created");
    let progress = SimpleProgress::new();
    let res = receive_remote_paths(
        &env.session,
        &forbidden.to_string_lossy(),
        &["a.txt".into(), "b.txt".into(), "c.txt".into()],
        &local_dst,
        &DefaultPeerHost,
        &progress,
    );
    let err_msg = format!("{:#}", res.unwrap_err());
    assert!(
        err_msg.contains("ERR_AUTH") || err_msg.contains("共享范围"),
        "expected ERR_AUTH failure when root is outside RestrictedRoots, got: {err_msg}"
    );
    assert!(
        !local_dst.exists(),
        "receive_remote_paths must validate remote_root before creating local_dir"
    );
}

#[test]
fn resilient_pipelined_large_upload_fails_fast_on_read_only_scope_revocation() {
    use sfs_peer::fs_ops;
    let env = TestEnv::new();
    let allowed = env.server_root.join("allowed_ro_test");
    fs::create_dir_all(&allowed).unwrap();
    let data: Vec<u8> = (0usize..(3 * 1024 * 1024))
        .map(|i| ((i * 13) ^ (i >> 5)) as u8)
        .collect();
    let f1 = env.client_root.join("big1.bin");
    let f2 = env.client_root.join("big2.bin");
    fs::write(&f1, &data).unwrap();
    fs::write(&f2, &data).unwrap();
    let m1 = fs::metadata(&f1).unwrap();
    let (s1, n1) = fs_ops::system_time_to_sec_nsec(m1.modified().unwrap());
    let uf1 = UploadFile {
        op_id: 0,
        rel: "big1.bin".into(),
        path: f1,
        source: FileExpectation {
            size: data.len() as u64,
            mtime_sec: s1,
            mtime_nsec: n1,
            file_id: fs_ops::meta_file_id(&m1),
            hash: None,
        },
        target: None,
        staged: false,
    };
    let uf2 = UploadFile {
        op_id: 1,
        rel: "big2.bin".into(),
        path: f2,
        source: FileExpectation {
            size: data.len() as u64,
            mtime_sec: s1,
            mtime_nsec: n1,
            file_id: fs_ops::meta_file_id(&m1),
            hash: None,
        },
        target: None,
        staged: false,
    };
    // Restrict scope away from server_root so TransferOpen init fails with ERR_AUTH (even under 0-RTT pipelining!)
    env.server.update_policy(
        false,
        AccessScope::RestrictedRoots {
            roots: vec![allowed],
        },
    );
    let slice = vec![(&uf1, "tok-r1".to_owned()), (&uf2, "tok-r2".to_owned())];
    let progress = SimpleProgress::new();
    let res = env.session.put_large_files_pipelined_resilient(
        &env.server_root.to_string_lossy(),
        &slice,
        Deletion::Permanent,
        "",
        Style::Folder,
        "",
        false,
        1,
        false,
        progress.as_ref(),
        &mut |_, _, _| {},
    );
    let err_msg = format!("{:#}", res.unwrap_err());
    assert!(
        err_msg.contains("ERR_AUTH") || err_msg.contains("共享范围"),
        "0-RTT TransferOpen init rejection must deliver ERR_AUTH without TCP RST loss, got: {err_msg}"
    );
}

#[test]
fn offline_local_dir_sync_supports_twoway_mirror_overlap_guard_and_post_preview_protection() {
    use sfs_peer::transfer::{SyncDirectionMode, execute_local_dir_sync, preview_local_dir_sync};

    let tmp = tempfile::tempdir().unwrap();
    let left = tmp.path().join("left");
    let right = tmp.path().join("right");
    fs::create_dir_all(left.join("sub")).unwrap();
    fs::create_dir_all(&right).unwrap();

    // Overlap & same-dir guards must reject before touching disk
    let p0 = SimpleProgress::new();
    assert!(
        preview_local_dir_sync(&left, &left, SyncDirectionMode::TwoWay, &p0).is_err(),
        "same directory must be rejected"
    );
    assert!(
        preview_local_dir_sync(&left, &left.join("sub"), SyncDirectionMode::TwoWay, &p0).is_err(),
        "parent/child overlap must be rejected"
    );

    // 1. Two-way offline sync copies both directions and preserves nested dirs
    fs::write(left.join("sub/from_left.txt"), b"hello-from-left").unwrap();
    fs::write(right.join("from_right.txt"), b"hello-from-right").unwrap();

    let p1 = SimpleProgress::new();
    let prev1 = preview_local_dir_sync(&left, &right, SyncDirectionMode::TwoWay, &p1).unwrap();
    assert_eq!(prev1.upload_count, 1);
    assert_eq!(prev1.download_count, 1);
    assert_eq!(prev1.delete_count, 0);

    let p1_exec = SimpleProgress::new();
    let sum1 = execute_local_dir_sync(&prev1, &DefaultPeerHost, &p1_exec).unwrap();
    assert_eq!(sum1.files_transferred, 2);
    assert_eq!(sum1.skipped_count, 0);
    assert_eq!(
        fs::read(right.join("sub/from_left.txt")).unwrap(),
        b"hello-from-left"
    );
    assert_eq!(
        fs::read(left.join("from_right.txt")).unwrap(),
        b"hello-from-right"
    );

    // Re-preview after two-way sync should report zero differences
    let prev_clean = preview_local_dir_sync(
        &left,
        &right,
        SyncDirectionMode::TwoWay,
        &SimpleProgress::new(),
    )
    .unwrap();
    assert!(prev_clean.items.is_empty());

    // 2. Mirror left -> right deletes extra right files, while protecting post-preview edits
    fs::write(right.join("extra_delete.txt"), b"delete-me").unwrap();
    fs::write(right.join("extra_edited.txt"), b"old-content").unwrap();

    let prev2 = preview_local_dir_sync(
        &left,
        &right,
        SyncDirectionMode::MirrorUpload,
        &SimpleProgress::new(),
    )
    .unwrap();
    assert_eq!(prev2.delete_count, 2);

    // Simulate user modifying one right-side file after preview: must NOT be deleted!
    fs::write(
        right.join("extra_edited.txt"),
        b"modified-after-preview-keep-me",
    )
    .unwrap();

    let sum2 = execute_local_dir_sync(&prev2, &DefaultPeerHost, &SimpleProgress::new()).unwrap();
    assert_eq!(sum2.items_deleted, 1);
    assert_eq!(sum2.skipped_count, 1);
    assert!(!right.join("extra_delete.txt").exists());
    assert_eq!(
        fs::read(right.join("extra_edited.txt")).unwrap(),
        b"modified-after-preview-keep-me"
    );
}

#[test]
fn desktop_parity_sync_supports_content_compare_filters_versions_history_conflicts_and_overrides() {
    use sfs_peer::sync_config::{SyncCompareMode, SyncOptions};
    use sfs_peer::transfer::{
        SyncActionKind, SyncDirectionMode, apply_preview_overrides,
        execute_local_dir_sync_with_options, preview_local_dir_sync_with_options,
    };
    use sfs_protocol::types::{Deletion, Filters, GROUPS, Style};
    use std::collections::HashMap;

    let tmp = tempfile::tempdir().unwrap();
    let left = tmp.path().join("left");
    let right = tmp.path().join("right");
    let hist = tmp.path().join("history");
    fs::create_dir_all(left.join("node_modules")).unwrap();
    fs::create_dir_all(&right).unwrap();

    // 1. Filters + Initial Two-Way sync with history & version archiving
    fs::write(left.join("keep.txt"), b"v1-data").unwrap();
    fs::write(left.join("ignore.tmp"), b"temp-ignored").unwrap();
    fs::write(left.join("node_modules/pkg.js"), b"huge-dep").unwrap();

    let mut filters = Filters {
        groups: [false; GROUPS.len()],
        ..Filters::default()
    };
    filters.groups[2] = true; // Web & Node.js (node_modules/)
    filters.exclude = "*.tmp".into();

    let opts = SyncOptions {
        mode: SyncDirectionMode::TwoWay,
        compare: SyncCompareMode::Content,
        filters: filters.clone(),
        deletion: Deletion::Versions,
        version_style: Style::Folder,
        version_retain: 2,
        verify: true,
        continue_on_error: true,
        use_history: true,
        ..SyncOptions::default()
    };

    let p1 = preview_local_dir_sync_with_options(
        &left,
        &right,
        opts.clone(),
        Some(&hist),
        &SimpleProgress::new(),
    )
    .unwrap();
    assert_eq!(p1.upload_count, 1, "only keep.txt should pass filters");
    assert_eq!(p1.items[0].rel_path, "keep.txt");

    let s1 = execute_local_dir_sync_with_options(
        &p1,
        &DefaultPeerHost,
        Some(&hist),
        &SimpleProgress::new(),
    )
    .unwrap();
    assert_eq!(s1.files_transferred, 1);
    assert!(!right.join("ignore.tmp").exists());
    assert!(!right.join("node_modules").exists());

    // 2. Same-size simultaneous edits on BOTH sides -> Content compare + History detects Conflict!
    // Use future mtimes so both stamps differ from history as well as content.
    let future_l = std::time::SystemTime::now() + std::time::Duration::from_secs(30);
    let future_r = std::time::SystemTime::now() + std::time::Duration::from_secs(40);
    fs::write(left.join("keep.txt"), b"v2-left").unwrap();
    fs::write(right.join("keep.txt"), b"v2-rght").unwrap();
    filetime_set(&left.join("keep.txt"), future_l);
    filetime_set(&right.join("keep.txt"), future_r);

    let mut p2 = preview_local_dir_sync_with_options(
        &left,
        &right,
        opts.clone(),
        Some(&hist),
        &SimpleProgress::new(),
    )
    .unwrap();
    assert_eq!(p2.conflict_count, 1);
    assert_eq!(p2.items[0].action, SyncActionKind::Conflict);

    // Resolve conflict manually to prefer Left (Upload -> overwrites Right, archiving v2-rght to versions!)
    let mut ov = HashMap::new();
    ov.insert("keep.txt".to_owned(), SyncActionKind::Upload);
    apply_preview_overrides(&mut p2, &ov);
    assert_eq!(p2.conflict_count, 0);
    assert_eq!(p2.upload_count, 1);

    let s2 = execute_local_dir_sync_with_options(
        &p2,
        &DefaultPeerHost,
        Some(&hist),
        &SimpleProgress::new(),
    )
    .unwrap();
    assert_eq!(s2.files_transferred, 1);
    assert_eq!(fs::read(right.join("keep.txt")).unwrap(), b"v2-left");
    // Verify old right-side version was safely archived under right/.shadowfilesync/versions/
    let ver_root = right.join(".shadowfilesync").join("versions");
    assert!(ver_root.is_dir(), "versions archive directory should exist");
    let archived_count = fs::read_dir(&ver_root)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().join("keep.txt").is_file())
        .count();
    assert_eq!(archived_count, 1, "overwritten file must be archived");

    // 3. Delete on Left -> Two-Way history propagates DeleteRemote (and archives to versions!)
    fs::remove_file(left.join("keep.txt")).unwrap();
    let p3 = preview_local_dir_sync_with_options(
        &left,
        &right,
        opts.clone(),
        Some(&hist),
        &SimpleProgress::new(),
    )
    .unwrap();
    assert_eq!(p3.delete_count, 1);
    assert_eq!(p3.items[0].action, SyncActionKind::DeleteRemote);

    let s3 = execute_local_dir_sync_with_options(
        &p3,
        &DefaultPeerHost,
        Some(&hist),
        &SimpleProgress::new(),
    )
    .unwrap();
    assert_eq!(s3.items_deleted, 1);
    assert!(!right.join("keep.txt").exists());
}

fn filetime_set(path: &std::path::Path, t: std::time::SystemTime) {
    let f = fs::File::options().write(true).open(path).unwrap();
    let _ = f.set_modified(t);
}

#[test]
fn ignore_files_and_cache_tag_filter_both_local_and_remote_sync_with_mirror_protection() {
    use sfs_peer::ignore_engine::CACHE_SIGNATURE;
    use sfs_peer::sync_config::SyncOptions;
    use sfs_peer::transfer::{
        execute_dir_sync_with_options, execute_local_dir_sync_with_options,
        preview_dir_sync_with_options, preview_local_dir_sync_with_options,
    };
    use std::sync::atomic::Ordering::Relaxed;

    let env = TestEnv::new();
    let left = env.client_root.join("left");
    let right = env.client_root.join("right");
    fs::create_dir_all(left.join("cache_ok")).unwrap();
    fs::create_dir_all(left.join("cache_bad")).unwrap();
    fs::create_dir_all(left.join("build")).unwrap();
    fs::create_dir_all(right.join("remote_cache")).unwrap();

    // Valid CACHEDIR.TAG on left AND remote; invalid short CACHEDIR.TAG in cache_bad
    fs::write(left.join("cache_ok/CACHEDIR.TAG"), CACHE_SIGNATURE).unwrap();
    fs::write(left.join("cache_ok/big.tmp"), b"skip-me").unwrap();
    fs::write(left.join("cache_bad/CACHEDIR.TAG"), b"not-a-valid-tag").unwrap();
    fs::write(left.join("cache_bad/keep.txt"), b"must-sync").unwrap();
    fs::write(right.join("remote_cache/CACHEDIR.TAG"), CACHE_SIGNATURE).unwrap();
    fs::write(
        right.join("remote_cache/preserve.bin"),
        b"protected-on-right",
    )
    .unwrap();

    // .gitignore excludes *.log & build/, .rgignore re-includes build/
    fs::write(left.join(".gitignore"), b"*.log\nbuild/\n").unwrap();
    fs::write(left.join(".rgignore"), b"!build/\n").unwrap();
    fs::write(left.join("debug.log"), b"ignored-log").unwrap();
    fs::write(left.join("build/out.txt"), b"re-included-by-rgignore").unwrap();
    fs::write(left.join("app.rs"), b"fn main() {}").unwrap();

    let mut opts = SyncOptions {
        mode: SyncDirectionMode::MirrorUpload,
        ..SyncOptions::default()
    };
    opts.filters.cache_tag = true;
    opts.filters.ignores[0] = true; // .gitignore
    opts.filters.ignores[5] = true; // .rgignore

    // 1. Local-to-Local MirrorUpload
    let prog = SimpleProgress::new();
    let p_loc =
        preview_local_dir_sync_with_options(&left, &right, opts.clone(), None, &prog).unwrap();
    assert!(prog.local_scanned.load(Relaxed) > 0);
    assert!(
        p_loc
            .items
            .iter()
            .all(|i| !i.rel_path.starts_with("cache_ok"))
    );
    assert!(
        p_loc
            .items
            .iter()
            .all(|i| !i.rel_path.starts_with("remote_cache"))
    );
    assert!(p_loc.items.iter().all(|i| i.rel_path != "debug.log"));
    assert!(p_loc.items.iter().any(|i| i.rel_path == "build/out.txt"));
    assert!(
        p_loc
            .items
            .iter()
            .any(|i| i.rel_path == "cache_bad/keep.txt")
    );
    assert!(p_loc.items.iter().any(|i| i.rel_path == "app.rs"));

    execute_local_dir_sync_with_options(&p_loc, &DefaultPeerHost, None, &SimpleProgress::new())
        .unwrap();
    assert!(
        !right.join("cache_ok").exists(),
        "local cache dir must not be copied"
    );
    assert!(
        !right.join("debug.log").exists(),
        ".gitignore'd file must not be copied"
    );
    assert!(
        right.join("remote_cache/preserve.bin").exists(),
        "remote CACHEDIR.TAG dir must be protected from Mirror deletion"
    );
    assert_eq!(
        fs::read(right.join("build/out.txt")).unwrap(),
        b"re-included-by-rgignore"
    );
    assert_eq!(
        fs::read(right.join("cache_bad/keep.txt")).unwrap(),
        b"must-sync"
    );

    // 2. Remote Peer-to-Peer MirrorUpload (exercises server-side PortableScanFilter + b.rules!)
    let remote_root = env.server_root.join("peer_remote");
    fs::create_dir_all(remote_root.join("peer_cache")).unwrap();
    fs::write(remote_root.join("peer_cache/CACHEDIR.TAG"), CACHE_SIGNATURE).unwrap();
    fs::write(remote_root.join("peer_cache/keep.dat"), b"protected-peer").unwrap();
    fs::write(remote_root.join(".dockerignore"), b"secret\n").unwrap();
    fs::create_dir_all(left.join("secret")).unwrap();
    fs::write(left.join("secret/key.pem"), b"private").unwrap();

    opts.filters.ignores[2] = true; // .dockerignore
    let prog_rem = SimpleProgress::new();
    let p_rem = preview_dir_sync_with_options(
        &env.session,
        &left,
        remote_root.to_str().unwrap(),
        opts.clone(),
        None,
        &prog_rem,
    )
    .unwrap();
    assert!(prog_rem.local_scanned.load(Relaxed) > 0);
    assert!(prog_rem.remote_scanned.load(Relaxed) > 0);
    assert!(
        p_rem
            .items
            .iter()
            .all(|i| !i.rel_path.starts_with("peer_cache"))
    );
    assert!(
        p_rem
            .items
            .iter()
            .all(|i| !i.rel_path.starts_with("cache_ok"))
    );
    assert!(
        p_rem
            .items
            .iter()
            .all(|i| !i.rel_path.starts_with("secret"))
    );
    assert!(p_rem.items.iter().all(|i| i.rel_path != "debug.log"));
    assert!(p_rem.items.iter().any(|i| i.rel_path == "app.rs"));

    execute_dir_sync_with_options(
        &env.session,
        &p_rem,
        &DefaultPeerHost,
        None,
        &SimpleProgress::new(),
    )
    .unwrap();
    assert!(
        remote_root.join("peer_cache/keep.dat").exists(),
        "remote peer CACHEDIR.TAG dir must survive MirrorUpload"
    );
    assert!(
        !remote_root.join("secret/key.pem").exists(),
        "remote .dockerignore must protect BOTH sides and prevent upload"
    );
    assert_eq!(
        fs::read(remote_root.join("app.rs")).unwrap(),
        b"fn main() {}"
    );
}

#[test]
fn asymmetric_trust_removal_and_identity_reset_auto_repair_seamlessly() {
    use sfs_peer::server::UserPairReply;
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

    let tmp = tempfile::tempdir().unwrap();
    let sdata1 = tmp.path().join("sdata1");
    let cdata = tmp.path().join("cdata");
    fs::create_dir_all(&sdata1).unwrap();
    fs::create_dir_all(&cdata).unwrap();

    let sid1 = LocalIdentity::load_or_create(&sdata1).unwrap();
    let cid = LocalIdentity::load_or_create(&cdata).unwrap();

    // Server A does NOT trust Client B (simulating A removed B while B still trusts A!).
    let store_a = Arc::new(RwLock::new(PeerStore {
        device_name: "PeerA".into(),
        access_scope: AccessScope::FullAccess,
        auto_accept_trusted: true,
        ..Default::default()
    }));
    let (ptx, prx) = crossbeam_channel::bounded::<IncomingPairPrompt>(4);
    let server_a = PeerServerHandle::start(
        0,
        sid1.clone(),
        store_a.clone(),
        sdata1.clone(),
        Arc::new(DefaultPeerHost),
        ptx,
        Arc::new(|_| {}),
    )
    .unwrap();
    let addr_a = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), server_a.listen_addr.port());

    // 1. B connects with expected_pubkey = Some(sid1.pubkey) (B still trusts A!).
    //    Instead of failing, B must automatically enter SAS re-pairing with `re_pair == true`.
    let saw_repair = Arc::new(AtomicBool::new(false));
    let saw_repair_bg = saw_repair.clone();
    let client_sas = Arc::new(std::sync::Mutex::new(String::new()));
    let client_sas_bg = client_sas.clone();
    let cid_clone = cid.clone();
    let h = std::thread::spawn(move || {
        PeerSession::connect(
            &[addr_a],
            cid_clone,
            "PeerB".into(),
            Some(sid1.pubkey),
            move |ps| {
                saw_repair_bg.store(ps.re_pair, Relaxed);
                *client_sas_bg.lock().unwrap() = ps.sas.digits;
            },
        )
    });

    let prompt = prx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("Peer A should automatically receive a re-pairing prompt");
    let server_sas = prompt.sas.digits.clone();
    prompt
        .respond
        .send(UserPairReply {
            accepted: true,
            remember_trust: true,
            read_only: false,
            access_scope: AccessScope::FullAccess,
        })
        .unwrap();

    let sess1 = h
        .join()
        .unwrap()
        .expect("re-pair should succeed seamlessly");
    assert!(
        saw_repair.load(Relaxed),
        "expected re_pair == true when A removed B"
    );
    assert_eq!(*client_sas.lock().unwrap(), server_sas);
    sess1.disconnect();
    drop(server_a);

    // 2. Now A resets its identity (brand new Ed25519 keypair!), while B still passes A's OLD
    //    pubkey (`sid1.pubkey`). For cryptographic safety against MITM, B must NEVER silently
    //    downgrade to an unverified connection; it must reject with a clear identity-reset error
    //    guiding the user to forget the old peer record and re-pair explicitly.
    let sdata2 = tmp.path().join("sdata2");
    fs::create_dir_all(&sdata2).unwrap();
    let sid2 = LocalIdentity::load_or_create(&sdata2).unwrap();
    assert_ne!(sid1.pubkey, sid2.pubkey);

    let store_a2 = Arc::new(RwLock::new(PeerStore {
        device_name: "PeerA-Reset".into(),
        access_scope: AccessScope::FullAccess,
        auto_accept_trusted: true,
        ..Default::default()
    }));
    let (ptx2, _prx2) = crossbeam_channel::bounded::<IncomingPairPrompt>(4);
    let server_a2 = PeerServerHandle::start(
        0,
        sid2.clone(),
        store_a2,
        sdata2,
        Arc::new(DefaultPeerHost),
        ptx2,
        Arc::new(|_| {}),
    )
    .unwrap();
    let addr_a2 = SocketAddr::new(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        server_a2.listen_addr.port(),
    );

    let err = PeerSession::connect(
        &[addr_a2],
        cid.clone(),
        "PeerB".into(),
        Some(sid1.pubkey), // Stale old pubkey!
        |_| {},
    )
    .err()
    .expect("pubkey mismatch must be rejected instead of silently downgrading");
    assert!(
        format!("{err:#}").contains("对方设备身份已重置或发生变化"),
        "unexpected mismatch error: {err:#}"
    );
    drop(server_a2);
}

#[test]
fn ancestor_gitignore_protects_opposite_side_and_nested_inherits_parent_rules() {
    use sfs_peer::sync_config::SyncOptions;
    use sfs_peer::transfer::{
        SyncDirectionMode, execute_local_dir_sync_with_options, preview_local_dir_sync_with_options,
    };
    use sfs_protocol::types::{Filters, GROUPS};

    let tmp = tempfile::tempdir().unwrap();
    let left = tmp.path().join("left");
    let right = tmp.path().join("right");
    fs::create_dir_all(left.join("build")).unwrap();
    fs::create_dir_all(left.join("sub/keepdir")).unwrap();
    fs::create_dir_all(right.join("build")).unwrap();
    fs::create_dir_all(right.join("sub/keepdir")).unwrap();

    // Left has `.gitignore` ignoring `build/` and `*.tmp`; nested `sub/.gitignore` ignores `*.log`
    // while root `.rgignore` re-includes `!build/`? Let's test both:
    // 1) `build/` in root `.gitignore` excludes `build/app.exe` on BOTH sides (so MirrorUpload
    //    must NOT delete `right/build/app.exe`!).
    // 2) `sub/.gitignore` (`*.log`) must NOT drop root `.gitignore`'s `*.tmp` when walking `sub/`.
    fs::write(left.join(".gitignore"), "build/\n*.tmp\n").unwrap();
    fs::write(left.join("sub/.gitignore"), "*.log\n").unwrap();
    fs::write(left.join("src.rs"), b"fn main() {}").unwrap();
    fs::write(left.join("sub/a.tmp"), b"temp").unwrap();
    fs::write(left.join("sub/a.log"), b"log").unwrap();
    fs::write(left.join("sub/keep.txt"), b"keep").unwrap();
    fs::write(right.join("build/app.exe"), b"right-artifact").unwrap();
    fs::write(right.join("sub/old.tmp"), b"right-temp").unwrap();

    let mut opts = SyncOptions::basic(SyncDirectionMode::MirrorUpload);
    opts.filters = Filters {
        groups: [false; GROUPS.len()],
        ignores: [true, false, false, false, false, false, false], // .gitignore
        ..Filters::default()
    };
    let prog = Arc::new(SimpleProgress::new());
    let prev = preview_local_dir_sync_with_options(&left, &right, opts, None, &prog).unwrap();
    let _ = execute_local_dir_sync_with_options(&prev, &DefaultPeerHost, None, &prog).unwrap();

    assert!(
        right.join("build/app.exe").exists(),
        "ancestor dir `build/` in left .gitignore must protect right/build/app.exe from MirrorUpload deletion"
    );
    assert!(
        right.join("sub/old.tmp").exists(),
        "root `*.tmp` must remain active inside sub/ even though sub/.gitignore exists"
    );
    assert!(
        !right.join("sub/a.tmp").exists() && !right.join("sub/a.log").exists(),
        "both root and nested ignore patterns must apply inside sub/"
    );
    assert_eq!(fs::read(right.join("sub/keep.txt")).unwrap(), b"keep");
    assert_eq!(fs::read(right.join("src.rs")).unwrap(), b"fn main() {}");
}

#[test]
fn repair_while_remote_actively_serving_surfaces_prompt_without_stall() {
    use sfs_peer::manager::PeerManager;
    use sfs_peer::server::UserPairReply;

    let tmp = tempfile::tempdir().unwrap();
    let dir_a = tmp.path().join("a");
    let dir_b = tmp.path().join("b");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();

    let mut mgr_a = PeerManager::new(dir_a.clone());
    let mut mgr_b = PeerManager::new(dir_b.clone());
    mgr_a.enter_peer_view();
    mgr_b.enter_peer_view();

    let port_a = mgr_a.listen_port().expect("mgr_a listening");
    let addr_a = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port_a);

    // 1. Pair B -> A normally.
    mgr_b.connect_manual(&addr_a.to_string()).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut paired = false;
    let mut paired_sess = None;
    while std::time::Instant::now() < deadline {
        let _ = mgr_a.poll();
        if let Some(prompt) = mgr_a.pending_incoming.take() {
            let _ = prompt.respond.send(UserPairReply {
                accepted: true,
                remember_trust: true,
                read_only: false,
                access_scope: AccessScope::FullAccess,
            });
        }
        if let Some(s) = mgr_b.poll() {
            paired = true;
            paired_sess = Some(s);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(paired, "initial pairing should succeed");

    // 2. While A is STILL actively serving B, B initiates `repair_peer`!
    let sess_a = paired_sess.expect("B should have active session to A");
    let a_id = sess_a.device_id.clone();
    let a_name = sess_a.device_name.clone();
    let started = std::time::Instant::now();
    mgr_b.repair_peer(&a_id, a_name, addr_a);

    let mut saw_prompt = false;
    let mut repaired = false;
    let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline2 {
        let _ = mgr_a.poll();
        if let Some(prompt) = mgr_a.pending_incoming.take() {
            saw_prompt = true;
            let _ = prompt.respond.send(UserPairReply {
                accepted: true,
                remember_trust: true,
                read_only: false,
                access_scope: AccessScope::FullAccess,
            });
        }
        if mgr_b.poll().is_some() {
            repaired = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        saw_prompt,
        "A must surface re-pair prompt even while serving B"
    );
    assert!(repaired, "re-pair must complete cleanly");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(4),
        "re-pair must not stall on 12s controller replacement wait"
    );
}

#[test]
fn remote_deletion_versions_and_dir_include_filter_work_end_to_end() {
    use sfs_peer::sync_config::SyncOptions;
    use sfs_peer::transfer::{
        SyncDirectionMode, execute_dir_sync_with_options, preview_dir_sync_with_options,
    };
    use sfs_protocol::types::{Deletion, Filters, GROUPS, Style};

    let env = TestEnv::new();
    let local_root = env.client_root.clone();
    let remote_root = env.server_root.clone();
    let session = env.session.clone();
    fs::create_dir_all(local_root.join("docs")).unwrap();
    fs::create_dir_all(local_root.join("other")).unwrap();
    fs::create_dir_all(remote_root.join("docs")).unwrap();
    fs::create_dir_all(remote_root.join("other")).unwrap();

    fs::write(remote_root.join("docs/guide.md"), b"old-guide").unwrap();
    fs::write(remote_root.join("docs/obsolete.md"), b"to-archive").unwrap();
    fs::write(remote_root.join("other/keep.txt"), b"outside-include").unwrap();
    // Ensure local file is strictly newer so MirrorUpload overwrites remote.
    std::thread::sleep(std::time::Duration::from_millis(50));
    fs::write(local_root.join("docs/guide.md"), b"new-guide-v2").unwrap();
    fs::write(local_root.join("other/skip.txt"), b"outside-include-local").unwrap();

    let mut opts = SyncOptions::basic(SyncDirectionMode::MirrorUpload);
    opts.deletion = Deletion::Versions;
    opts.version_style = Style::Folder;
    opts.continue_on_error = false;
    opts.filters = Filters {
        groups: [false; GROUPS.len()],
        include: "docs/".into(),
        ..Filters::default()
    };

    let prog = Arc::new(SimpleProgress::new());
    let prev = preview_dir_sync_with_options(
        &session,
        &local_root,
        remote_root.to_str().unwrap(),
        opts,
        None,
        &prog,
    )
    .unwrap();
    let sum = execute_dir_sync_with_options(&session, &prev, &DefaultPeerHost, None, &prog)
        .expect("remote Deletion::Versions must succeed with space timestamp tag");

    assert_eq!(sum.skipped_count, 0);
    assert_eq!(
        fs::read(remote_root.join("docs/guide.md")).unwrap(),
        b"new-guide-v2"
    );
    assert!(!remote_root.join("docs/obsolete.md").exists());
    // `other/` is outside `include: "docs/"`, so neither uploaded nor deleted!
    assert!(remote_root.join("other/keep.txt").exists());
    assert!(!remote_root.join("other/skip.txt").exists());
    // Both overwritten & deleted remote files must exist inside `.shadowfilesync/versions/<tag>/docs/`!
    let versions_dir = remote_root.join(".shadowfilesync/versions");
    let tag_dirs: Vec<_> = fs::read_dir(&versions_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(tag_dirs.len(), 1);
    assert_eq!(
        fs::read(tag_dirs[0].join("docs/guide.md")).unwrap(),
        b"old-guide"
    );
    assert_eq!(
        fs::read(tag_dirs[0].join("docs/obsolete.md")).unwrap(),
        b"to-archive"
    );
    session.disconnect();
}

#[test]
fn cancelled_pairing_expires_prompt_promptly_and_never_persists_trust() {
    use sfs_peer::server::UserPairReply;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    use std::time::{Duration, Instant};

    let tmp = tempfile::tempdir().unwrap();
    let sdata = tmp.path().join("sdata");
    let cdata = tmp.path().join("cdata");
    fs::create_dir_all(&sdata).unwrap();
    fs::create_dir_all(&cdata).unwrap();

    let sid = LocalIdentity::load_or_create(&sdata).unwrap();
    let cid = LocalIdentity::load_or_create(&cdata).unwrap();
    let store = Arc::new(RwLock::new(PeerStore {
        device_name: "PairServer".into(),
        access_scope: AccessScope::FullAccess,
        auto_accept_trusted: true,
        read_only: true,
        ..Default::default()
    }));
    store.read().unwrap().save(&sdata).unwrap();

    let (ptx, prx) = crossbeam_channel::bounded::<IncomingPairPrompt>(4);
    let mut server = PeerServerHandle::start(
        0,
        sid.clone(),
        store.clone(),
        sdata.clone(),
        Arc::new(DefaultPeerHost),
        ptx,
        Arc::new(|_| {}),
    )
    .unwrap();

    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), server.listen_addr.port());
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_sock: Arc<Mutex<Option<std::net::TcpStream>>> = Arc::new(Mutex::new(None));
    let cancel_bg = cancel.clone();
    let cancel_sock_bg = cancel_sock.clone();
    let cid_bg = cid.clone();
    let client_handle = std::thread::spawn(move || {
        PeerSession::connect_cancellable(
            &[addr],
            cid_bg,
            "PairClient".into(),
            0,
            None,
            |_, _| false,
            Some(cancel_bg),
            Some(cancel_sock_bg),
            Arc::new(sfs_peer::flow::Budget::new(sfs_peer::flow::DEFAULT_MIB)),
            Arc::new(DefaultPeerHost),
            |_| {},
        )
    });

    let prompt = prx
        .recv_timeout(Duration::from_secs(5))
        .expect("server must enqueue pairing prompt");
    assert!(!prompt.expired.load(Relaxed));

    // Client cancels pairing and closes socket.
    cancel.store(true, Relaxed);
    if let Some(sock) = cancel_sock.lock().unwrap().take() {
        let _ = sock.shutdown(std::net::Shutdown::Both);
    }
    assert!(client_handle.join().unwrap().is_err());

    // Server pairing poll loop must detect socket EOF and expire the prompt promptly (<< 60s).
    let start = Instant::now();
    while !prompt.expired.load(Relaxed) && start.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        prompt.expired.load(Relaxed),
        "cancelled pairing prompt must expire promptly upon client disconnect"
    );

    // Even if UI races and sends an accept reply with remember_trust=true, trust and policy
    // changes must NOT be persisted.
    let _ = prompt.respond.send(UserPairReply {
        accepted: true,
        remember_trust: true,
        read_only: false,
        access_scope: AccessScope::FullAccess,
    });
    std::thread::sleep(Duration::from_millis(100));

    assert!(
        !store.read().unwrap().trusted.contains_key(&cid.device_id),
        "disconnected pairing must never persist trust in memory"
    );
    assert!(
        store.read().unwrap().read_only,
        "disconnected pairing must not mutate read_only policy"
    );
    let on_disk = PeerStore::load(&sdata);
    assert!(
        !on_disk.trusted.contains_key(&cid.device_id),
        "disconnected pairing must never persist trust on disk"
    );
    server.stop_all();
}

#[test]
fn server_live_activity_resets_after_download_and_rpc_error() {
    let env = TestEnv::new();
    fs::write(env.server_root.join("note.txt"), b"hello-download").unwrap();

    let prog = SimpleProgress::new();
    receive_remote_paths(
        &env.session,
        &env.server_root.to_string_lossy(),
        &["note.txt".to_owned()],
        &env.client_root,
        &DefaultPeerHost,
        &prog,
    )
    .unwrap();
    // Allow data-lane FetchOpen ActivityGuard to drop after sending EOS.
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert_eq!(
        env.server.state.snapshot_status().current_activity,
        "已连接，等待主控端操作"
    );

    // Trigger an RPC error (scanning a nonexistent directory) and verify activity still resets.
    let missing_root = env.server_root.join("does_not_exist_dir");
    let err = env.session.scan_tree::<()>(
        &sfs_protocol::wire::ScanTreeReq {
            root_path: missing_root.to_string_lossy().into_owned(),
            link_mode: sfs_protocol::types::LinkMode::Exclude,
            filters: sfs_protocol::types::Filters::default(),
            sub_path: String::new(),
            need_file_id: false,
            non_recursive: false,
        },
        prog.as_ref(),
        |_, _| Ok(()),
    );
    assert!(err.is_err());
    assert_eq!(
        env.server.state.snapshot_status().current_activity,
        "已连接，等待主控端操作"
    );
}

#[test]
fn pub_worker_rejects_upload_when_writer_lock_is_lost_mid_session() {
    use sfs_peer::host::PeerHost;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

    struct DeleteLockAfterFirstPublish {
        lock_path: std::path::PathBuf,
        deleted: AtomicBool,
    }
    impl PeerHost for DeleteLockAfterFirstPublish {
        fn on_file_published(&self, _path: &Path) {
            if !self.deleted.swap(true, Relaxed) {
                let _ = fs::remove_file(&self.lock_path);
            }
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let sdata = tmp.path().join("sdata");
    let cdata = tmp.path().join("cdata");
    let server_root = tmp.path().join("sroot");
    let client_root = tmp.path().join("croot");
    fs::create_dir_all(&sdata).unwrap();
    fs::create_dir_all(&cdata).unwrap();
    fs::create_dir_all(&server_root).unwrap();
    fs::create_dir_all(&client_root).unwrap();

    let sid = LocalIdentity::load_or_create(&sdata).unwrap();
    let cid = LocalIdentity::load_or_create(&cdata).unwrap();
    let mut store = PeerStore {
        device_name: "LockServer".into(),
        access_scope: AccessScope::FullAccess,
        auto_accept_trusted: true,
        ..Default::default()
    };
    store.trust_peer(
        cid.device_id.clone(),
        &cid.pubkey,
        "LockClient".into(),
        PeerOs::current(),
        None,
    );
    store.save(&sdata).unwrap();

    let lock_path = server_root.join(".shadowfilesync/writer.lock");
    let host = Arc::new(DeleteLockAfterFirstPublish {
        lock_path: lock_path.clone(),
        deleted: AtomicBool::new(false),
    });
    let (ptx, _prx) = crossbeam_channel::bounded::<IncomingPairPrompt>(4);
    let mut server = PeerServerHandle::start(
        0,
        sid.clone(),
        Arc::new(RwLock::new(store)),
        sdata,
        host,
        ptx,
        Arc::new(|_| {}),
    )
    .unwrap();
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), server.listen_addr.port());
    let session = PeerSession::connect(&[addr], cid, "LockClient".into(), Some(sid.pubkey), |_| {
        panic!("trusted peer should auto-authorize")
    })
    .unwrap();

    let root_str = server_root.to_string_lossy().into_owned();
    let lock_id = session.acquire_lock(&root_str).unwrap();
    assert!(lock_path.exists());

    let src1 = client_root.join("first.txt");
    let src2 = client_root.join("second.txt");
    fs::write(&src1, b"first-payload").unwrap();
    fs::write(&src2, b"second-must-not-publish").unwrap();
    let m1 = fs::metadata(&src1).unwrap();
    let (s1, ns1) = system_time_to_sec_nsec(m1.modified().unwrap());
    let m2 = fs::metadata(&src2).unwrap();
    let (s2, ns2) = system_time_to_sec_nsec(m2.modified().unwrap());

    let prog = SimpleProgress::new();
    let outcomes = std::sync::Mutex::new(Vec::new());
    let _ = session.stream_put_small_files(
        &root_str,
        &[
            UploadFile {
                op_id: 1,
                rel: "first.txt".into(),
                path: src1,
                staged: false,
                source: FileExpectation {
                    size: m1.len(),
                    mtime_sec: s1,
                    mtime_nsec: ns1,
                    file_id: meta_file_id(&m1),
                    hash: None,
                },
                target: None,
            },
            UploadFile {
                op_id: 2,
                rel: "second.txt".into(),
                path: src2,
                staged: false,
                source: FileExpectation {
                    size: m2.len(),
                    mtime_sec: s2,
                    mtime_nsec: ns2,
                    file_id: meta_file_id(&m2),
                    hash: None,
                },
                target: None,
            },
        ],
        false,
        Deletion::Permanent,
        "",
        Style::Folder,
        "2026-01-01 000000",
        false,
        sfs_peer::client::BatchLanes::only(1),
        prog.as_ref(),
        &|o| outcomes.lock().unwrap().push(o),
    );
    let outcomes = outcomes.into_inner().unwrap();
    assert_eq!(outcomes.len(), 2);
    assert!(outcomes.iter().any(|o| o.op_id == 1 && o.ok));
    let second = outcomes
        .iter()
        .find(|o| o.op_id == 2)
        .expect("second file must receive failure receipt");
    assert!(!second.ok);
    assert!(
        second.error.contains("ERR_LOCK:"),
        "pub_worker must reject publish with ERR_LOCK when writer.lock was lost mid-batch, got: {}",
        second.error
    );
    assert!(server_root.join("first.txt").exists());
    assert!(!server_root.join("second.txt").exists());

    session.release_lock(lock_id);
    session.disconnect();
    server.stop_all();
}

#[cfg(unix)]
#[test]
fn pub_worker_aborts_queued_publish_when_disk_worker_emits_error() {
    use sfs_peer::host::PeerHost;
    use std::path::Path;
    use std::sync::{Condvar, Mutex};

    struct HoldAfterFirstPublish {
        first_published: Arc<(Mutex<bool>, Condvar)>,
        release: Arc<(Mutex<bool>, Condvar)>,
    }
    impl PeerHost for HoldAfterFirstPublish {
        fn on_file_published(&self, path: &Path) {
            if path.file_name().and_then(|n| n.to_str()) == Some("a.bin") {
                let (m, cv) = &*self.first_published;
                *m.lock().unwrap() = true;
                cv.notify_all();
                let (rm, rcv) = &*self.release;
                let g = rm.lock().unwrap();
                let (g, _) = rcv
                    .wait_timeout_while(g, std::time::Duration::from_secs(5), |done| !*done)
                    .unwrap();
                drop(g);
            }
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let sdata = tmp.path().join("sdata");
    let cdata = tmp.path().join("cdata");
    let server_root = tmp.path().join("sroot");
    let client_root = tmp.path().join("croot");
    fs::create_dir_all(&sdata).unwrap();
    fs::create_dir_all(&cdata).unwrap();
    fs::create_dir_all(&server_root).unwrap();
    fs::create_dir_all(&client_root).unwrap();

    // Symlink at `c.bin` causes `disk_worker` `resolve_child_in_dir(..., false)` to fail and emit
    // `UploadTxMsg::Error` on the third pipelined file while `b.bin` is queued in `pub_rx`.
    std::os::unix::fs::symlink(server_root.join("nonexistent"), server_root.join("c.bin")).unwrap();

    let sid = LocalIdentity::load_or_create(&sdata).unwrap();
    let cid = LocalIdentity::load_or_create(&cdata).unwrap();
    let mut store = PeerStore {
        device_name: "DiskErrServer".into(),
        access_scope: AccessScope::FullAccess,
        auto_accept_trusted: true,
        ..Default::default()
    };
    store.trust_peer(
        cid.device_id.clone(),
        &cid.pubkey,
        "DiskErrClient".into(),
        PeerOs::current(),
        None,
    );
    store.save(&sdata).unwrap();

    let first_published = Arc::new((Mutex::new(false), Condvar::new()));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let host = Arc::new(HoldAfterFirstPublish {
        first_published: first_published.clone(),
        release: release.clone(),
    });
    let (ptx, _prx) = crossbeam_channel::bounded::<IncomingPairPrompt>(4);
    let mut server = PeerServerHandle::start(
        0,
        sid.clone(),
        Arc::new(RwLock::new(store)),
        sdata,
        host,
        ptx,
        Arc::new(|_| {}),
    )
    .unwrap();
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), server.listen_addr.port());
    let session = PeerSession::connect(
        &[addr],
        cid,
        "DiskErrClient".into(),
        Some(sid.pubkey),
        |_| panic!("trusted peer should auto-authorize"),
    )
    .unwrap();

    let make_file = |op_id: u32, name: &str, seed: u8| -> (UploadFile, String) {
        let p = client_root.join(name);
        let data: Vec<u8> = (0usize..(1024 * 1024))
            .map(|i| ((i as u8).wrapping_mul(17)) ^ seed)
            .collect();
        fs::write(&p, &data).unwrap();
        let meta = fs::metadata(&p).unwrap();
        let (sec, nsec) = system_time_to_sec_nsec(meta.modified().unwrap());
        (
            UploadFile {
                op_id,
                rel: name.into(),
                path: p,
                staged: false,
                source: FileExpectation {
                    size: meta.len(),
                    mtime_sec: sec,
                    mtime_nsec: nsec,
                    file_id: meta_file_id(&meta),
                    hash: None,
                },
                target: None,
            },
            format!("tok-disk-err-{op_id}"),
        )
    };
    let f1 = make_file(1, "a.bin", 1);
    let f2 = make_file(2, "b.bin", 2);
    let f3 = make_file(3, "c.bin", 3);
    let batch = vec![
        (&f1.0, f1.1.clone()),
        (&f2.0, f2.1.clone()),
        (&f3.0, f3.1.clone()),
    ];

    let prog = SimpleProgress::new();
    let res = session.put_large_files_pipelined(
        &server_root.to_string_lossy(),
        &batch,
        Deletion::Permanent,
        "",
        Style::Folder,
        "",
        true,
        1,
        false,
        prog.as_ref(),
        &mut |_, _, _| {},
    );
    // Client MUST observe `UploadTxMsg::Error` from `disk_worker` while `pub_worker` is paused on `a.bin`.
    assert!(
        res.is_err(),
        "upload must fail when disk_worker hits symlink target on c.bin"
    );

    // Release `pub_worker` AFTER `UploadTxMsg::Error` has already been received by the client.
    {
        let (rm, rcv) = &*release;
        *rm.lock().unwrap() = true;
        rcv.notify_all();
    }

    session.disconnect();
    server.stop_all();

    assert!(
        *first_published.0.lock().unwrap(),
        "a.bin should have published before disk_worker failed on c.bin"
    );
    assert!(server_root.join("a.bin").exists());
    assert!(
        !server_root.join("b.bin").exists(),
        "queued b.bin must NOT be published after disk_worker emitted UploadTxMsg::Error"
    );
    let remaining: Vec<String> = fs::read_dir(&server_root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        remaining.iter().all(|n| n == "a.bin" || n == "c.bin"),
        "all queued PeerStage temp files must be unlinked on disk_failed abort, found: {remaining:?}"
    );
}

#[test]
fn preview_dir_sync_mid_scan_retry_does_not_double_count_scanned_or_warnings() {
    use std::sync::atomic::Ordering::Relaxed;

    let env = TestEnv::new();
    let loc = env.client_root.join("scan_retry_loc");
    let rem = env.server_root.join("scan_retry_rem");
    fs::create_dir_all(&loc).unwrap();
    fs::create_dir_all(rem.join("sub")).unwrap();
    fs::write(rem.join("a.txt"), b"alpha").unwrap();
    fs::write(rem.join("b.txt"), b"beta").unwrap();
    fs::write(rem.join("c.txt"), b"gamma").unwrap();
    fs::write(rem.join("sub/d.txt"), b"delta").unwrap();
    fs::write(rem.join("sub/e.txt"), b"epsilon").unwrap();

    #[cfg(unix)]
    let _perm_guard = {
        use std::os::unix::fs::PermissionsExt;
        struct RestorePerm(std::path::PathBuf);
        impl Drop for RestorePerm {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }
        if unsafe { libc::geteuid() } != 0 {
            let locked = rem.join("locked_rem");
            fs::create_dir_all(&locked).unwrap();
            fs::write(locked.join("secret.txt"), b"no-read").unwrap();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
            Some(RestorePerm(locked))
        } else {
            None
        }
    };

    let rem_wire = rem.to_string_lossy().into_owned();
    let baseline_prog = SimpleProgress::new();
    let baseline = preview_dir_sync(
        &env.session,
        &loc,
        &rem_wire,
        SyncDirectionMode::MirrorDownload,
        &baseline_prog,
    )
    .unwrap();
    let baseline_scanned = baseline_prog.remote_scanned.load(Relaxed);
    assert!(baseline_scanned >= 6);
    #[cfg(unix)]
    if unsafe { libc::geteuid() } != 0 {
        assert_eq!(baseline.skipped_count, 1);
        assert_eq!(baseline.warnings.len(), 1);
    }

    // Inject mid-scan disconnect right after chunk 1 is written so client processes chunk 1,
    // recovers via ResumeControl, and retries ScanTree from scratch.
    env.server.state.set_drop_frame(Some(MsgType::ScanChunk));
    let retry_prog = SimpleProgress::new();
    let retried = preview_dir_sync(
        &env.session,
        &loc,
        &rem_wire,
        SyncDirectionMode::MirrorDownload,
        &retry_prog,
    )
    .unwrap();

    assert_eq!(
        env.server.state.drop_frame.load(Relaxed),
        0,
        "injected ScanChunk disconnect must have fired"
    );
    assert_eq!(
        retry_prog.remote_scanned.load(Relaxed),
        baseline_scanned,
        "remote_scanned must not double-count across mid-scan ResumeControl retry"
    );
    assert_eq!(
        retried.skipped_count, baseline.skipped_count,
        "skipped_count must not double-count across mid-scan ResumeControl retry"
    );
    assert_eq!(
        retried.warnings.len(),
        baseline.warnings.len(),
        "warnings must not duplicate across mid-scan ResumeControl retry"
    );
    assert_eq!(retried.items.len(), baseline.items.len());
}

#[test]
fn remote_and_local_scans_skip_internal_sync_files_in_mirror_mode() {
    let env = TestEnv::new();
    let loc = env.client_root.join("internal_skip_loc");
    let rem = env.server_root.join("internal_skip_rem");
    fs::create_dir_all(loc.join("sub")).unwrap();
    fs::create_dir_all(rem.join("sub")).unwrap();

    fs::write(loc.join("doc.txt"), b"same").unwrap();
    fs::write(rem.join("doc.txt"), b"same").unwrap();

    let internal_files = [
        "sync.ffs_db",
        ".sync.ffs_db",
        "foo.ffs_tmp",
        ".shadow-abc.sfs_tmp",
        "sync.ffs_lock",
        "sub/sync.ffs_db",
        "sub/.shadow-nested.sfs_tmp",
    ];
    for rel in &internal_files {
        fs::write(loc.join(rel), b"local-meta").unwrap();
        fs::write(rem.join(rel), b"remote-meta").unwrap();
    }
    // Also place one-sided internal files so Mirror mode would delete or copy them if not skipped.
    fs::write(loc.join("only_local.ffs_tmp"), b"tmp").unwrap();
    fs::write(rem.join("only_remote.ffs_db"), b"db").unwrap();
    fs::write(rem.join(".shadow-only-remote.sfs_tmp"), b"stage").unwrap();

    let rem_wire = rem.to_string_lossy().into_owned();
    for mode in [
        SyncDirectionMode::MirrorUpload,
        SyncDirectionMode::MirrorDownload,
    ] {
        let prog = SimpleProgress::new();
        let preview = preview_dir_sync(&env.session, &loc, &rem_wire, mode, &prog).unwrap();
        assert!(
            preview.items.is_empty(),
            "mode {mode:?} must not schedule copy or Mirror deletion for internal sync files, got: {:?}",
            preview
                .items
                .iter()
                .map(|i| (&i.rel_path, i.action))
                .collect::<Vec<_>>()
        );
    }
}
