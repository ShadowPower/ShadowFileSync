use super::*;
use std::net::TcpListener;
use std::thread;

// A fixed script of responses keeps all OAuth and file operations local.
fn fixture(replies: Vec<(&'static str, String)>) -> (Drive, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = format!("http://{}/drive/v3", listener.local_addr().unwrap());
    let worker = thread::spawn(move || {
        let mut stage_name = String::new();
        for (expected, reply) in replies {
            let (expected, resource) = expected
                .split_once(" | ")
                .map_or((expected, None), |(path, header)| (path, Some(header)));
            let mut actual_resource = None;
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = std::io::BufReader::new(&stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.contains(expected), "{line} should contain {expected}");
            if line.contains("corpora=allDrives") {
                assert!(!line.contains("driveId="));
                assert!(line.contains("includeItemsFromAllDrives=true"));
                assert!(line.contains("spaces=drive"));
            }
            let mut size = 0;
            let mut authorized = false;
            let mut conditional = false;
            let mut content_type = String::new();
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                let header = line.trim().to_lowercase();
                if let Some((name, value)) = line.trim().split_once(':')
                    && name.eq_ignore_ascii_case(RESOURCE_HEADER)
                {
                    assert!(actual_resource.replace(value.trim().to_owned()).is_none());
                }
                if let Some((name, value)) = line.trim().split_once(':')
                    && name.eq_ignore_ascii_case("content-type")
                {
                    content_type = value.trim().to_owned();
                }
                if let Some(n) = header.strip_prefix("content-length: ") {
                    size = n.parse().unwrap()
                }
                if header == r#"if-match: "marker-v1""# {
                    conditional = true;
                }
                if header == "authorization: bearer fixture" {
                    authorized = true
                }
            }
            assert!(authorized);
            assert_eq!(actual_resource.as_deref(), resource, "{expected}");
            let mut body = vec![0; size];
            reader.read_exact(&mut body).unwrap();
            if expected.starts_with("POST ") && reply.contains("created_alias") {
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert!(
                    !body
                        .windows(b"share_abc-1".len())
                        .any(|s| s == b"share_abc-1")
                );
                assert_eq!(request["shortcutDetails"], json!({"targetId":"file_1"}));
                assert_eq!(request["mimeType"], SHORTCUT);
                assert_eq!(request["modifiedTime"], "2026-01-01T12:34:56.000Z");
            }
            if expected.contains("/copy?") {
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                stage_name = request["name"].as_str().unwrap().to_owned();
            }
            let reply = reply.replace("__TEMP__", &stage_name);
            if expected.contains("file_1/copy?") {
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(request["name"], "stage");
                assert_eq!(request["parents"], json!(["team"]));
                assert_eq!(request["modifiedTime"], "2026-01-01T12:34:56.000Z");
            }
            if expected.starts_with("PATCH ") && reply.contains("real_root") {
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(request["name"], "new.txt");
                assert_eq!(request["modifiedTime"], "2026-01-01T12:34:56.000Z");
            }
            if expected.starts_with("PATCH /upload/") {
                assert_eq!(body, b"hello")
            }
            if expected.starts_with("POST /upload/") {
                let boundary = content_type
                    .strip_prefix("multipart/related; boundary=")
                    .expect("expected multipart/related content-type");
                let text = String::from_utf8_lossy(&body);
                let marker = format!("--{boundary}\r\n");
                let parts: Vec<&str> = text.split(&marker).collect();
                assert_eq!(parts.len(), 3, "expected 2 multipart sections: {text}");
                let (_, meta_json) = parts[1].split_once("\r\n\r\n").unwrap();
                let meta: serde_json::Value =
                    serde_json::from_str(meta_json.trim_end_matches("\r\n")).unwrap();
                assert_eq!(meta["name"], "hello.txt");
                assert_eq!(meta["parents"], json!(["root"]));
                assert!(meta["modifiedTime"].is_string());
                let (_, media_part) = parts[2].split_once("\r\n\r\n").unwrap();
                let payload = media_part
                    .strip_suffix(&format!("\r\n--{boundary}--\r\n"))
                    .expect("missing closing multipart boundary");
                assert_eq!(payload, "hello");
            }
            let mut status = if reply == "missing" {
                "404 Not Found"
            } else if reply == "forbidden" || reply.starts_with("{\"error\":") {
                "403 Forbidden"
            } else if reply == "unavailable" {
                "503 Service Unavailable"
            } else {
                "200 OK"
            };
            let mut headers = "";
            if matches!(
                expected,
                "PATCH /drive/v3/files/copied?" | "PATCH /drive/v3/files/restored?"
            ) {
                assert!(conditional);
            }
            if matches!(
                expected,
                "GET /drive/v3/files/marker?"
                    | "GET /drive/v3/files/copied?"
                    | "GET /drive/v3/files/restored?"
            ) {
                headers = "ETag: \"marker-v1\"\r\n";
            }
            if expected.starts_with("PATCH /drive/v3/files/marker?") {
                assert!(conditional);
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                    json!({"trashed":true})
                );
                if reply == "renewed" {
                    status = "412 Precondition Failed";
                }
            }
            let payload = if reply == "fixture-v3-lock" {
                dir_lock::header().unwrap()
            } else {
                reply.into_bytes()
            };
            let mut response = format!("HTTP/1.1 {status}\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",payload.len()).into_bytes();
            response.extend(payload);
            stream.write_all(&response).unwrap();
        }
    });
    let http = ureq::Agent::config_builder()
        .proxy(None)
        .timeout_global(Some(Duration::from_secs(5)))
        .build()
        .new_agent();
    (
        Drive {
            http,
            auth: bearer_header("fixture").unwrap(),
            root: "root".into(),
            drive_id: None,
            api,
            direct: false,
            documents: false,
            targets: None,
            stages: Default::default(),
            folders: Default::default(),
        },
        worker,
    )
}
fn page() -> serde_json::Value {
    json!({"incompleteSearch":false,"files":[{"id":"file_1","name":"hello.txt","size":"5","mimeType":"text/plain","modifiedTime":"2026-01-01T12:34:56Z"}]})
}
#[test]
fn cache_tag_read_uses_drive_media_and_rejects_shortcut_substitution() {
    let body = "Signature: 8a477f597d28d172789f06886806bc55\n# cache";
    for shortcut in [false, true] {
        let server = Remote::new(parse("tags@example.org|shortcuts").unwrap());
        let mut item = page();
        item["files"][0]["name"] = json!("CACHEDIR.TAG");
        item["files"][0]["size"] = json!(body.len().to_string());
        if shortcut {
            item["files"][0]["mimeType"] = json!(SHORTCUT);
            item["files"][0]["shortcutDetails"] = json!({"targetId":"unrelated"});
        }
        let mut replies = vec![("corpora=allDrives", item.to_string())];
        if !shortcut {
            replies.push(("alt=media", body.to_owned()));
        }
        let (drive, worker) = fixture(replies);
        server
            .idle
            .lock()
            .unwrap()
            .push((Client::Drive(drive), std::time::Instant::now()));
        let mut prefix = [0; 43];
        let result = server.read_marker_prefix(
            Path::new(""),
            "CACHEDIR.TAG",
            body.len() as u64,
            &mut prefix,
            &Progress::default(),
        );
        if shortcut {
            assert!(result.unwrap_err().to_string().contains("快捷方式"));
        } else {
            result.unwrap();
            assert_eq!(prefix, body.as_bytes()[..43]);
        }
        worker.join().unwrap();
    }
}

#[test]
fn shortcut_source_waits_for_regular_lock_but_never_follows_a_marker_alias() {
    let mut marker = page();
    marker["files"][0]["name"] = json!("sync.ffs_lock");
    let mut alias = marker.clone();
    alias["files"][0]["mimeType"] = json!(SHORTCUT);
    alias["files"][0]["shortcutDetails"] = json!({"targetId":"unrelated"});
    for replaced in [false, true] {
        let server = Remote::new(parse("locks@example.org|shortcuts").unwrap());
        let enqueue = |replies| {
            let (drive, worker) = fixture(replies);
            server
                .idle
                .lock()
                .unwrap()
                .push((Client::Drive(drive), std::time::Instant::now()));
            worker
        };
        let listing = || ("corpora=allDrives", marker.to_string());
        if replaced {
            // After the failed read, the retry uses the next pooled client.
            // Neither client should fetch target metadata or media.
            let changed = || ("corpora=allDrives", alias.to_string());
            let second = enqueue(vec![changed()]);
            let first = enqueue(vec![listing(), changed()]);
            assert!(server.wait_root(&Progress::default()).is_err());
            first.join().unwrap();
            second.join().unwrap();
        } else {
            let worker = enqueue(vec![
                listing(),
                listing(),
                ("alt=media", "fixture-v3-lock".to_owned()),
                ("corpora=allDrives", page().to_string()),
            ]);
            let progress = Progress::default();
            assert!(server.wait_root(&progress).unwrap());
            assert!(progress.lock_wait.lock().unwrap().is_none());
            worker.join().unwrap();
        }
    }
}

#[test]
fn same_account_copy_uses_cloud_and_optional_readback() {
    for verify in [false, true] {
        let source = Remote::new(parse("a@example.org").unwrap());
        let dest = Remote::new(parse("A@example.org:Team").unwrap());
        let other = Remote::new(parse("other@example.org:Team").unwrap());
        assert!(dest.can_copy_drive(&source));
        assert!(!dest.can_copy_drive(&other));
        let mut original = page();
        original["files"][0]["md5Checksum"] = json!("server-side-digest");
        let mut copy = original.clone();
        copy["files"][0]["id"] = json!("copied");
        copy["files"][0]["name"] = json!("stage");
        let mut reads = vec![("GET /drive/v3/files?", original.to_string())];
        let mut writes = vec![
            (
                "GET /drive/v3/files?",
                json!({"incompleteSearch":false,"files":[]}).to_string(),
            ),
            (
                "POST /drive/v3/files/file_1/copy?",
                json!({"id":"copied"}).to_string(),
            ),
            ("GET /drive/v3/files?", copy.to_string()),
        ];
        if verify {
            reads.extend([
                ("GET /drive/v3/files?", original.to_string()),
                ("alt=media", "hello".to_owned()),
            ]);
            writes.extend([
                ("GET /drive/v3/files?", copy.to_string()),
                ("alt=media", "hello".to_owned()),
            ]);
        }
        let (src, reader) = fixture(reads);
        let (mut dst, writer) = fixture(writes);
        dst.root = "team".to_owned();
        source
            .idle
            .lock()
            .unwrap()
            .push((Client::Drive(src), std::time::Instant::now()));
        dest.idle
            .lock()
            .unwrap()
            .push((Client::Drive(dst), std::time::Instant::now()));
        let entry: Entry = serde_json::from_value(original["files"][0].clone()).unwrap();
        let stamp = entry.stamp(false, false).unwrap().unwrap();
        let p = Progress::default();
        let saved = dest
            .stage_drive_copy(
                &source,
                Path::new("hello.txt"),
                Path::new("stage"),
                &stamp,
                verify,
                &p,
            )
            .unwrap();
        assert_eq!(saved.file_id, remote_fingerprint("copied"));
        assert_eq!(p.read.load(Relaxed), if verify { 10 } else { 0 });
        assert_eq!(p.verified.load(Relaxed), if verify { 5 } else { 0 });
        assert_eq!(saved.hash, verify.then(|| transfer::digest(b"hello")));
        reader.join().unwrap();
        writer.join().unwrap();
    }
}

#[test]
fn workspace_documents_require_explicit_same_account_time_comparison() {
    let source = "gdrive:/user@example.org/work|shortcuts|documents";
    let target = "gdrive:/USER@example.org:team/archive|documents";
    let src = Address::parse(source).unwrap();
    assert_eq!(src.phrase(), source);
    assert!(Address::parse(target).unwrap().can_archive_documents(&src));
    for vault in [
        source,
        "gdrive:/other@example.org|documents",
        "gdrive:/user@example.org",
    ] {
        assert!(!Address::parse(vault).unwrap().can_archive_documents(&src));
    }
    assert!(validate_documents([source, target], Compare::Time).is_ok());
    assert!(validate_documents(["", source], Compare::Content).is_ok());
    for mode in [Compare::Size, Compare::Content] {
        assert!(validate_documents([source, target], mode).is_err());
    }
    for invalid in [
        "local",
        "gdrive:/user@example.org/team",
        "gdrive:/other@example.org/team|documents",
    ] {
        assert!(validate_documents([invalid, source], Compare::Time).is_err());
    }
}

#[test]
fn workspace_file_types_keep_distinct_metadata_without_media_downloads() {
    for suffix in ["document", "spreadsheet", "presentation", "drawing", "form"] {
        let mut file = page()["files"][0].clone();
        file["mimeType"] = json!(format!("application/vnd.google-apps.{suffix}"));
        file.as_object_mut().unwrap().remove("size");
        let entry: Entry = serde_json::from_value(file.clone()).unwrap();
        assert!(entry.stamp(true, false).unwrap().is_none());
        let stamp = entry.stamp(false, true).unwrap().unwrap();
        assert!(stamp.document_label().is_some());
        assert_eq!(stamp.size, 0);
        assert!(!stamp.same(&remote_stamp(false, 0, stamp.modified)));
        let stored: Stamp = serde_json::from_value(serde_json::to_value(&stamp).unwrap()).unwrap();
        assert_eq!(stored, stamp);
        let (mut drive, worker) = fixture(vec![(
            "/files?",
            json!({"incompleteSearch":false,"files":[file]}).to_string(),
        )]);
        drive.documents = true;
        assert!(drive.open("/hello.txt").is_err());
        worker.join().unwrap();
    }
}

#[test]
fn workspace_native_copy_requires_exact_type_and_never_reads_media() {
    for wrong_type in [false, true] {
        let mut original = page();
        original["files"][0]["version"] = json!("9");
        original["files"][0]["mimeType"] = json!("application/vnd.google-apps.document");
        original["files"][0].as_object_mut().unwrap().remove("size");
        let entry: Entry = serde_json::from_value(original["files"][0].clone()).unwrap();
        let expected = entry.stamp(false, true).unwrap().unwrap();
        let mut duplicate = original.clone();
        duplicate["files"][0]["id"] = json!("copied");
        duplicate["files"][0]["name"] = json!("stage");
        if wrong_type {
            duplicate["files"][0]["mimeType"] = json!("application/vnd.google-apps.spreadsheet");
        }
        let (src, reader) = fixture(vec![("/files?", original.to_string())]);
        let (mut dst, writer) = fixture(vec![
            (
                "/files?",
                json!({"incompleteSearch":false,"files":[]}).to_string(),
            ),
            (
                "POST /drive/v3/files/file_1/copy?",
                json!({"id":"copied","version":"9"}).to_string(),
            ),
            ("/files?", duplicate.to_string()),
        ]);
        dst.root = "team".into();
        let input = Remote::new(parse("user@example.org|documents").unwrap());
        let output = Remote::new(parse("user@example.org:team|documents").unwrap());
        for (remote, drive) in [(&input, src), (&output, dst)] {
            remote
                .idle
                .lock()
                .unwrap()
                .push((Client::Drive(drive), std::time::Instant::now()));
        }
        let p = Progress::default();
        let stage = |verify| {
            output.stage_drive_copy(
                &input,
                Path::new("hello.txt"),
                Path::new("stage"),
                &expected,
                verify,
                &p,
            )
        };
        assert!(stage(true).is_err());
        let result = stage(false);
        if wrong_type {
            assert!(result.is_err());
        } else {
            let saved = result.unwrap();
            assert_eq!(saved.document, Some(DriveDocument::Document));
            assert_eq!(saved.file_id, remote_fingerprint("copied"));
            assert!(saved.hash.is_none());
        }
        assert_eq!(p.read.load(Relaxed), 0);
        reader.join().unwrap();
        writer.join().unwrap();
    }
}

pub(in crate::engine) fn workspace_entry(id: &str, name: &str) -> serde_json::Value {
    json!({"id":id,"name":name,"version":"9","parents":["team"],"trashed":false,"mimeType":"application/vnd.google-apps.document","modifiedTime":"2026-01-01T12:34:56Z"})
}
pub(in crate::engine) fn workspace_server(
    script: Vec<(&'static str, String)>,
) -> (Remote, thread::JoinHandle<()>) {
    let (mut d, worker) = fixture(script);
    d.root = "team".into();
    d.documents = true;
    let remote = Remote::new(parse("user@example.org:team|documents").unwrap());
    remote
        .idle
        .lock()
        .unwrap()
        .push((Client::Drive(d), std::time::Instant::now()));
    (remote, worker)
}
#[test]
fn workspace_archive_binds_rename_to_revision_and_records_result() {
    for case in ["saved", "edited", "stale-response"] {
        let mut item = workspace_entry("copied", "stage");
        let mut stamp = serde_json::from_value::<Entry>(item.clone())
            .unwrap()
            .stamp(false, true)
            .unwrap()
            .unwrap();
        let mut script = vec![
            (
                "/files?",
                json!({"files":[item],"incompleteSearch":false}).to_string(),
            ),
            (
                "/files?",
                json!({"files":[],"incompleteSearch":false}).to_string(),
            ),
        ];
        if case == "edited" {
            item["version"] = json!("10");
        }
        script.push(("GET /drive/v3/files/copied?", item.to_string()));
        if case != "edited" {
            item["name"] = json!("archive");
            if case == "saved" {
                item["version"] = json!("10");
            }
            script.push(("PATCH /drive/v3/files/copied?", item.to_string()));
        }
        let (remote, worker) = workspace_server(script);
        let result =
            remote.publish_saved(Path::new("stage"), Path::new("archive"), &mut stamp, || {
                Ok(())
            });
        assert_eq!(result.is_ok(), case == "saved", "{case} {result:?}");
        assert_eq!(
            stamp.extra().drive_revision.as_ref().unwrap().version.get(),
            if case == "saved" { 10 } else { 9 }
        );
        worker.join().unwrap();
    }
}
#[test]
fn workspace_cleanup_only_trashes_the_exact_archived_revision() {
    for case in [
        "success",
        "edited",
        "moved",
        "replaced",
        "unknown",
        "missing-tag",
        "renewed",
    ] {
        let mut item = workspace_entry("marker", "archived");
        let stamp = serde_json::from_value::<Entry>(item.clone())
            .unwrap()
            .stamp(false, true)
            .unwrap()
            .unwrap();
        match case {
            "edited" => item["version"] = json!("10"),
            "moved" => item["parents"] = json!(["other"]),
            "replaced" => item["id"] = json!("new"),
            "unknown" => item["trashed"] = json!(null),
            _ => (),
        }
        let mut script = vec![(
            if case == "missing-tag" {
                "/files/marker?"
            } else {
                "GET /drive/v3/files/marker?"
            },
            item.to_string(),
        )];
        if matches!(case, "success" | "renewed") {
            script.push((
                "PATCH /drive/v3/files/marker?",
                if case == "renewed" {
                    "renewed".into()
                } else {
                    json!({"id":"marker","trashed":true}).to_string()
                },
            ));
        }
        let (remote, worker) = workspace_server(script);
        let p = Progress::default();
        assert_eq!(
            remote
                .retire_document(Path::new("archived"), &stamp, &p)
                .unwrap(),
            case == "success",
            "{case}"
        );
        assert_eq!(p.warning_count(), u64::from(case != "success"));
        worker.join().unwrap();
    }
}
#[test]
fn takeover_requires_an_unchanged_empty_marker_and_strong_validator() {
    for case in ["success", "changed", "renewed", "nonempty", "missing-tag"] {
        let mut marker = json!({"id":"marker","trashed":false,"name":"beat","mimeType":FOLDER,"parents":["lock_id"]});
        let mut script = vec![
            (
                "GET /drive/v3/files?",
                json!({"incompleteSearch":false,"files":[{"id":"lock_id","name":lease::LOCK,"mimeType":FOLDER}]})
                    .to_string(),
            ),
            (
                "GET /drive/v3/files?",
                json!({"incompleteSearch":false,"files":[marker]}).to_string(),
            ),
        ];
        if case == "changed" {
            marker["name"] = json!("new-beat");
        }
        let get = if case == "missing-tag" {
            "/files/marker?"
        } else {
            "GET /drive/v3/files/marker?"
        };
        script.push((get, marker.to_string()));
        if case != "changed" {
            script.push((
                "GET /drive/v3/files?",
                if case == "nonempty" {
                    page()
                } else {
                    json!({"incompleteSearch":false,"files":[]})
                }
                .to_string(),
            ));
        }
        if matches!(case, "success" | "renewed") {
            script.push((
                "PATCH /drive/v3/files/marker?",
                if case == "renewed" {
                    "renewed".into()
                } else {
                    json!({"id":"marker","trashed":true}).to_string()
                },
            ));
        } else if case == "missing-tag" {
            // Google Drive API v3 may omit strong ETag headers; verify ID/name/parent/empty
            // checks still run and PATCH succeeds without requiring If-Match.
            script.push((
                "/files/marker?",
                json!({"id":"marker","trashed":true}).to_string(),
            ));
        }
        let (drive, server) = fixture(script);
        let result = drive.retire_heartbeat(&format!("/{}", lease::LOCK), "beat");
        assert_eq!(
            result.is_ok(),
            matches!(case, "success" | "missing-tag"),
            "{case}: {result:?}"
        );
        server.join().unwrap();
    }
}

#[test]
fn new_drive_root_keeps_post_receipt_during_listing_failure() {
    let page = |files: serde_json::Value| {
        (
            "/files?",
            json!({"incompleteSearch":false,"files":files}).to_string(),
        )
    };
    for returned in ["ours", "other"] {
        let (drive, worker) = fixture(vec![
            page(json!([])),
            ("POST /drive/v3/files?", json!({"id":"ours"}).to_string()),
            ("/files?", "unavailable".into()),
            page(json!([{"id":returned,"name":"target","mimeType":FOLDER}])),
        ]);
        let mut receipt = None;
        let error = drive
            .mkdir_with_receipt("/target", |id| receipt = Some(id.to_owned()))
            .unwrap_err();
        assert!(decisions::io_failure(&error));
        assert_eq!(receipt.as_deref(), Some("ours"));
        let remote = Remote::new(parse("user@example.org").unwrap());
        remote
            .idle
            .lock()
            .unwrap()
            .push((Client::Drive(drive), std::time::Instant::now()));
        let result = remote.verify_created(Path::new("target"), receipt.as_deref());
        assert_eq!(result.is_ok(), returned == "ours", "{result:?}");
        worker.join().unwrap();
    }
    for code in [401, 403, 404, 412] {
        assert!(!decisions::io_failure(
            &ureq::Error::StatusCode(code).into()
        ));
    }
}

#[test]
fn drive_release_after_lost_marker_reply_requires_original_empty_owner() {
    let path = format!("/{}", lease::LOCK);
    let page = |files: serde_json::Value| {
        (
            "GET /drive/v3/files?",
            json!({"incompleteSearch":false,"files":files}).to_string(),
        )
    };
    let folder = |id: &str, name: &str| page(json!([{"id":id,"name":name,"mimeType":FOLDER}]));
    for (id, empty) in [("owner", true), ("other", true), ("owner", false)] {
        let mut script = vec![
            folder("owner", lease::LOCK),
            folder("child", "beat"),
            page(json!([])),
            ("PATCH /drive/v3/files/child?", "unavailable".into()),
            folder(id, lease::LOCK),
        ];
        if id == "owner" {
            if empty {
                script.extend([
                    page(json!([])),
                    ("PATCH /drive/v3/files/owner?", "{}".into()),
                ]);
            } else {
                script.push(folder("child", "beat"));
            }
        }
        let (drive, worker) = fixture(script);
        drive.record_stage(&path, "owner");
        drive.record_stage(&format!("{path}/beat"), "child");
        let released = drive.release_lock(&path, "beat");
        assert_eq!(released.is_ok(), id == "owner" && empty, "{released:?}");
        assert_eq!(drive.stages.lock().unwrap().is_empty(), released.is_ok());
        worker.join().unwrap();
    }
}

#[test]
fn drive_lock_ids_survive_renewal_and_clear_after_release() {
    let name = lease::LOCK;
    let path = format!("/{name}");
    let empty = || {
        (
            "GET /drive/v3/files?",
            json!({"incompleteSearch":false,"files":[]}).to_string(),
        )
    };
    let folder = |id: &str, label: &str| {
        (
            "GET /drive/v3/files?",
            json!({"incompleteSearch":false,"files":[{"id":id,"name":label,"mimeType":FOLDER}]})
                .to_string(),
        )
    };
    let owner = || folder("owner", name);
    let old = || folder("child", "old");
    let new = || folder("child", "new");
    #[rustfmt::skip]
    let script = vec![
        empty(), ("POST /drive/v3/files?", json!({"id":"owner","parents":["real_root"]}).to_string()), owner(),
        owner(), empty(), ("POST /drive/v3/files?", json!({"id":"child"}).to_string()), old(),
        owner(), old(),
        owner(), old(), owner(), empty(),
        ("PATCH /drive/v3/files/child?", json!({"id":"child","name":"new","parents":["owner"]}).to_string()),
        owner(), new(),
        owner(), new(), empty(), ("PATCH /drive/v3/files/child?", "{}".into()),
        owner(), empty(), ("PATCH /drive/v3/files/owner?", "{}".into()),
    ];
    let (drive, server) = fixture(script);
    drive.mkdir(&path).unwrap();
    drive.mkdir(&format!("{path}/old")).unwrap();
    drive.check_lock(&path, "old").unwrap();
    drive
        .rename(&format!("{path}/old"), &format!("{path}/new"))
        .unwrap();
    drive.check_lock(&path, "new").unwrap();
    drive.remove(&format!("{path}/new"), true, None).unwrap();
    drive.remove(&path, true, None).unwrap();
    assert!(drive.stages.lock().unwrap().is_empty());
    server.join().unwrap();
}

#[test]
fn drive_lock_validation_and_release_reject_same_name_replacements() {
    let name = lease::LOCK;
    let path = format!("/{name}");
    for case in ["unchanged", "parent", "token", "release"] {
        let parent = if matches!(case, "parent" | "release") {
            "other"
        } else {
            "owner"
        };
        let marker = if case == "token" { "other" } else { "marker" };
        let mut script = vec![(
            "GET /drive/v3/files?",
            json!({"incompleteSearch":false,"files":[{"id":parent,"name":name,"mimeType":FOLDER}]})
                .to_string(),
        )];
        if parent == "owner" {
            script.push((
                "GET /drive/v3/files?",
                json!({"incompleteSearch":false,"files":[{"id":marker,"name":"beat","mimeType":FOLDER}]}).to_string(),
            ));
        }
        let (drive, server) = fixture(script);
        drive.record_stage(&path, "owner");
        drive.record_stage(&format!("{path}/beat"), "marker");
        let result = if case == "release" {
            drive.remove(&path, true, None)
        } else {
            drive.check_lock(&path, "beat")
        };
        assert_eq!(result.is_ok(), case == "unchanged", "{case}: {result:?}");
        server.join().unwrap();
    }
}

#[test]
fn archive_cleanup_requires_unchanged_empty_drive_folder_and_writer() {
    for case in ["empty", "populated", "added", "moved", "lost", "edited"] {
        let mut entry = json!({"id":"marker","trashed":false,"mimeType":FOLDER,
            "parents":["root"],"name":"archive"});
        let listing = |items: serde_json::Value| {
            (
                "GET /drive/v3/files?",
                json!({"incompleteSearch":false,"files":items}).to_string(),
            )
        };
        let empty = || listing(json!([]));
        let occupied = || ("GET /drive/v3/files?", page().to_string());
        let mut script = vec![
            listing(json!([entry])),
            if case == "populated" {
                occupied()
            } else {
                empty()
            },
        ];
        if case == "moved" {
            entry["parents"] = json!(["elsewhere"]);
        }
        if case != "populated" {
            script.push(("GET /drive/v3/files/marker?", entry.to_string()));
            if case != "moved" {
                script.push(if case == "added" { occupied() } else { empty() });
            }
        }
        if matches!(case, "empty" | "edited") {
            script.push((
                "PATCH /drive/v3/files/marker?",
                if case == "edited" {
                    "renewed".into()
                } else {
                    json!({"id":"marker","trashed":true}).to_string()
                },
            ));
        }
        let (drive, worker) = fixture(script);
        let result = drive.prune_archive("/archive", || {
            ensure!(case != "lost", "writer lost");
            Ok(())
        });
        assert_eq!(
            result.is_ok(),
            matches!(case, "empty" | "populated"),
            "{case}: {result:?}"
        );
        worker.join().unwrap();
    }
}

#[test]
fn duplicate_lock_creation_retracts_only_our_unchanged_empty_folder() {
    let name = lease::LOCK;
    for case in ["empty", "moved", "populated", "renewed", "missing-parent"] {
        let mut own = json!({"id":"marker","trashed":false,"name":name,"mimeType":FOLDER,"parents":["real_root"]});
        let peer = json!({"id":"other","name":name,"mimeType":FOLDER});
        let mut script = vec![
            (
                "GET /drive/v3/files?",
                json!({"incompleteSearch":false,"files":[]}).to_string(),
            ),
            (
                "POST /drive/v3/files?",
                if case == "missing-parent" {
                    json!({"id":"marker"})
                } else {
                    json!({"id":"marker","parents":["real_root"]})
                }
                .to_string(),
            ),
            (
                "GET /drive/v3/files?",
                json!({"incompleteSearch":false,"files":[peer,own]}).to_string(),
            ),
        ];
        if case == "moved" {
            own["parents"] = json!(["new_parent"]);
        }
        if case != "missing-parent" {
            script.push(("GET /drive/v3/files/marker?", own.to_string()));
        }
        if !matches!(case, "moved" | "missing-parent") {
            script.push((
                "GET /drive/v3/files?",
                if case == "populated" {
                    page()
                } else {
                    json!({"incompleteSearch":false,"files":[]})
                }
                .to_string(),
            ));
        }
        if matches!(case, "empty" | "renewed") {
            script.push((
                "PATCH /drive/v3/files/marker?",
                if case == "renewed" {
                    "renewed".into()
                } else {
                    json!({"id":"marker","trashed":true}).to_string()
                },
            ));
        }
        let (drive, server) = fixture(script);
        let err = drive.mkdir(&format!("/{name}")).unwrap_err();
        assert!(format!("{err:#}").contains("重名"));
        assert_eq!(
            err.to_string().contains("未能安全撤回"),
            !matches!(case, "empty" | "missing-parent")
        );
        server.join().unwrap();
    }
}

#[test]
fn edited_workspace_stage_cannot_be_removed_or_published() {
    let name = ".shadow-0123456789abcdef0123456789abcdef.sfs_tmp";
    let path = format!("/{name}");
    let item = workspace_entry("copied", name);
    let (mut drive, worker) = fixture(vec![
        (
            "/files?",
            json!({"files":[item],"incompleteSearch":false}).to_string()
        );
        2
    ]);
    drive.documents = true;
    drive.record_version(&path, "copied", Some("8".into()));
    for error in [
        drive.remove(&path, false, None).unwrap_err(),
        drive.rename(&path, "/target").unwrap_err(),
    ] {
        assert!(error.to_string().contains("暂存文档版本"), "{error:#}");
    }
    worker.join().unwrap();
}

#[test]
fn replaced_stage_is_never_deleted_or_published_by_name() {
    let name = ".shadow-0123456789abcdef0123456789abcdef.sfs_tmp";
    let path = format!("/{name}");
    let replacement = page().to_string().replace("hello.txt", name);
    let (d, server) = fixture(vec![
        ("GET /drive/v3/files?", replacement.clone()),
        ("GET /drive/v3/files?", replacement),
    ]);
    d.record_stage(&path, "previous");
    for error in [
        d.remove(&path, false, None).unwrap_err(),
        d.rename(&path, "/target").unwrap_err(),
    ] {
        assert!(error.to_string().contains("暂存文件标识"), "{error:#}");
    }
    server.join().unwrap();
}

#[test]
fn parallel_writes_wait_only_on_identical_drive_destinations() {
    let first = DestinationLock::hold("same-parent", "folder");
    let _other = DestinationLock::hold("same-parent", "other");
    let _distinct = DestinationLock::hold("another-parent", "folder");
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        tx.send(false).unwrap();
        let _guard = DestinationLock::hold("same-parent", "folder");
        tx.send(true).unwrap();
    });
    assert!(!rx.recv().unwrap());
    assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
    drop(first);
    assert!(rx.recv_timeout(Duration::from_secs(3)).unwrap());
    worker.join().unwrap();
}

#[test]
fn drive_mutations_reject_replaced_aliases_files_and_directories() {
    for kind in [SHORTCUT, FOLDER, "text/plain"] {
        let mut listing = page();
        let item = &mut listing["files"][0];
        item["mimeType"] = json!(kind);
        if kind == SHORTCUT {
            item["shortcutDetails"] = json!({"targetId":"shared_target"});
        }
        let mut replaced = listing.clone();
        replaced["files"][0]["id"] = json!("another_object");
        let (mut drive, worker) = fixture(vec![
            ("GET /drive/v3/files?", listing.to_string()),
            ("GET /drive/v3/files?", replaced.to_string()),
            ("GET /drive/v3/files?", replaced.to_string()),
            ("GET /drive/v3/files?", replaced.to_string()),
            ("GET /drive/v3/files?", replaced.to_string()),
        ]);
        drive.direct = true;
        let path = "/hello.txt";
        let stamp = drive.stat(path).unwrap().unwrap();
        let other = drive.stat(path).unwrap().unwrap();
        assert!(stamp.same(&other));
        assert!(!stamp.matches_drive(&other));
        assert_eq!(stamp.file_id, remote_fingerprint("file_1"));
        for name in [None, Some("hello.txt")] {
            let err = drive
                .remove_bound(path, stamp.dir, name, Some(&stamp))
                .unwrap_err();
            assert!(err.to_string().contains("删除前 Drive 项目已改变"));
        }
        let err = drive
            .rename_bound(path, "/other", Some(&stamp))
            .unwrap_err();
        assert!(err.to_string().contains("改名前 Drive 项目已改变"));
        worker.join().unwrap();
    }
}

#[test]
fn direct_shortcut_copies_target_id_without_downloading_referent() {
    let alias = json!({"incompleteSearch":false,"files":[{"id":"created_alias","name":"link","mimeType":SHORTCUT,
        "modifiedTime":"2026-01-01T12:34:56Z","shortcutDetails":{"targetId":"file_1"}}]})
    .to_string();
    let (mut d, server) = fixture(vec![
        ("GET /drive/v3/files?", alias.clone()),
        (
            "GET /drive/v3/files?",
            json!({"incompleteSearch":false,"files":[]}).to_string(),
        ),
        (
            "POST /drive/v3/files?",
            json!({"id":"created_alias"}).to_string(),
        ),
        ("GET /drive/v3/files?", alias.clone()),
        ("GET /drive/v3/files?", alias.clone()),
        ("GET /drive/v3/files?", alias),
        ("DELETE /drive/v3/files/created_alias?", "{}".into()),
    ]);
    d.direct = true;
    let stamp = d
        .list("/", &Progress::default())
        .unwrap()
        .pop()
        .unwrap()
        .1
        .unwrap();
    assert_eq!(stamp.link_target(), Some("file_1"));
    d.shortcut("/link", stamp.link_target().unwrap(), stamp.modified, None)
        .unwrap();
    assert!(d.stat("/link").unwrap().unwrap().same(&stamp));
    d.remove("/link", false, None).unwrap();
    server.join().unwrap();
}
fn keyed_alias() -> serde_json::Value {
    json!({"id":"alias_source","name":"link","mimeType":SHORTCUT,
           "modifiedTime":"2026-01-01T12:34:56Z",
           "shortcutDetails":{"targetId":"file_1","targetResourceKey":"share_abc-1"}})
}

#[test]
fn direct_alias_creation_scopes_the_resource_to_one_same_account_post() {
    let alias = keyed_alias();
    let expected = serde_json::from_value::<Entry>(alias.clone())
        .unwrap()
        .stamp(true, false)
        .unwrap()
        .unwrap();
    let page = json!({"incompleteSearch":false,"files":[alias]});
    for (account, post) in [
        (
            "A@example.org:Shared",
            "POST /drive/v3/files? | file_1/share_abc-1",
        ),
        ("other@example.org", "POST /drive/v3/files?"),
    ] {
        let mut source = Remote::new(parse("a@example.org").unwrap());
        source.direct = true;
        let (reader, reads) = fixture(vec![("targetResourceKey", page.to_string())]);
        source
            .idle
            .lock()
            .unwrap()
            .push((Client::Drive(reader), std::time::Instant::now()));
        let mut destination = Remote::new(parse(account).unwrap());
        destination.direct = true;
        let mut output = page.clone();
        output["files"][0]["id"] = json!("created_alias");
        output["files"][0]["name"] = json!("stage");
        let (writer, writes) = fixture(vec![
            (
                "GET /drive/v3/files?",
                json!({"incompleteSearch":false,"files":[]}).to_string(),
            ),
            (post, json!({"id":"created_alias"}).to_string()),
            ("GET /drive/v3/files?", output.to_string()),
        ]);
        destination
            .idle
            .lock()
            .unwrap()
            .push((Client::Drive(writer), std::time::Instant::now()));
        let saved = destination
            .stage_link(
                Some(&source),
                Path::new("link"),
                Path::new("stage"),
                &expected,
            )
            .unwrap();
        assert_eq!(saved.file_id, remote_fingerprint("created_alias"));
        assert_eq!(saved.extra().link, expected.extra().link);
        assert!(
            !serde_json::to_string(&saved)
                .unwrap()
                .contains("share_abc-1")
        );
        reads.join().unwrap();
        writes.join().unwrap();
    }
}

#[test]
fn direct_alias_rechecks_identity_time_target_and_key_before_creation() {
    let expected = serde_json::from_value::<Entry>(keyed_alias())
        .unwrap()
        .stamp(true, false)
        .unwrap()
        .unwrap();
    for (path, value) in [
        ("/id", "replacement"),
        ("/modifiedTime", "2026-01-01T12:34:56.500Z"),
        ("/shortcutDetails/targetId", "different"),
        ("/shortcutDetails/targetResourceKey", "invalid,extra"),
    ] {
        let mut alias = keyed_alias();
        *alias.pointer_mut(path).unwrap() = json!(value);
        let mut source = Remote::new(parse("a@example.org").unwrap());
        source.direct = true;
        let (reader, reads) = fixture(vec![(
            "targetResourceKey",
            json!({"incompleteSearch":false,"files":[alias]}).to_string(),
        )]);
        source
            .idle
            .lock()
            .unwrap()
            .push((Client::Drive(reader), std::time::Instant::now()));
        let err = source
            .stage_link(
                Some(&source),
                Path::new("link"),
                Path::new("stage"),
                &expected,
            )
            .unwrap_err();
        let detail = format!("{err:#}");
        assert!(
            detail.contains("快捷方式已改变") || detail.contains("资源密钥格式无效"),
            "{detail}"
        );
        assert!(!detail.contains(value));
        reads.join().unwrap();
    }
}

#[test]
fn drive_read_errors_keep_unknown_or_mixed_denials_fatal() {
    let reason = |s| json!({"reason":s});
    for (errors, skippable, should_retry) in [
        (vec![reason("appNotAuthorizedToFile")], true, false),
        (vec![reason("rateLimitExceeded")], true, true),
        (vec![reason("insufficientPermissions")], false, false),
        (
            vec![
                reason("insufficientFilePermissions"),
                reason("domainPolicy"),
            ],
            false,
            false,
        ),
    ] {
        let denied = json!({"error":{"message":"private details", "errors":errors}}).to_string();
        let (drive, worker) = fixture(vec![
            ("GET /drive/v3/files?", page().to_string()),
            ("alt=media", denied),
        ]);
        let err = drive.open("/hello.txt").err().unwrap();
        assert_eq!(decisions::io_failure(&err), skippable);
        assert_eq!(retry::retryable(&err), should_retry);
        assert!(!format!("{err:#}").contains("private details"));
        worker.join().unwrap();
    }
}

#[test]
fn shortcut_scan_filters_before_lookup_and_isolates_missing_targets() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("link"), b"keep").unwrap();
    let at = chrono::Local::now();
    for case in [
        "filtered",
        "ignore_file",
        "missing",
        "trashed",
        "document",
        "retry",
        "retarget",
        "throttled",
        "file_denied",
        "forbidden",
        "changed",
        "strict",
    ] {
        let mut job = Job {
            mode: Mode::Mirror,
            continue_on_error: case != "strict",
            retry_count: u32::from(matches!(case, "retry" | "retarget" | "throttled")),
            retry_delay: 0,
            ..Default::default()
        };
        if case == "ignore_file" {
            job.filters.ignores[0] = true;
        }
        if case == "filtered" {
            job.filters.exclude = "link".into();
        }
        let (left, a) = roots::Anchor::endpoint("gdrive:/scan@example.org|shortcuts", at).unwrap();
        let (right, b) = roots::Anchor::endpoint(dir.path().to_str().unwrap(), at).unwrap();
        let state = PairState {
            archive_workers: None,
            policy: Policy::for_roots(&left, &right, &job.pairs[0].local.io),
            roots: [left, right],
            anchors: [a, b],
            empty_side: None,
            history: Default::default(),
            deferred: Default::default(),
            failed_updates: Default::default(),
            plain_history: false,
            file: PathBuf::new(),
            tracked: false,
            reversed_history: false,
            revision: None,
            foreign: None,
        };
        let server = state.server(0).unwrap();
        let mut listing = page();
        let name = if case == "ignore_file" {
            ".gitignore"
        } else {
            "link"
        };
        listing["files"].as_array_mut().unwrap().push(json!({"id":"alias","name":name,"mimeType":SHORTCUT,"shortcutDetails":{"targetId":"target"}}));
        let mut replies = vec![
            ("/files?", listing.to_string()),
            ("/files?", listing.to_string()),
        ];
        let mut target = page()["files"][0].clone();
        target["id"] = json!("target");
        let mut workers = vec![];
        let mut enqueue = |script| {
            let (d, worker) = fixture(script);
            server
                .idle
                .lock()
                .unwrap()
                .push((Client::Drive(d), std::time::Instant::now()));
            workers.push(worker);
        };
        if case != "filtered" {
            let response = match case {
                "retry" | "retarget" | "throttled" => {
                    listing["files"].as_array_mut().unwrap().remove(0);
                    if case == "retarget" {
                        listing["files"][0]["shortcutDetails"]["targetId"] = json!("replaced");
                        enqueue(vec![("/files?", listing.to_string())]);
                    } else {
                        enqueue(vec![
                            ("/files?", listing.to_string()),
                            ("/files/target?", target.to_string()),
                        ]);
                    }
                    if case == "throttled" {
                        json!({"error":{"errors":[{"reason":"userRateLimitExceeded"}]}}).to_string()
                    } else {
                        "unavailable".into()
                    }
                }
                "file_denied" => {
                    json!({"error":{"errors":[{"reason":"insufficientFilePermissions"}]}})
                        .to_string()
                }
                "ignore_file" => {
                    listing["files"].as_array_mut().unwrap().remove(0);
                    replies.push(("/files?", listing.to_string()));
                    "missing".into()
                }
                "forbidden" => "forbidden".into(),
                "trashed" => {
                    target["trashed"] = json!(true);
                    target.to_string()
                }
                "document" => {
                    target["mimeType"] = json!("application/vnd.google-apps.document");
                    target.to_string()
                }
                "changed" => page()["files"][0].to_string(),
                _ => "missing".into(),
            };
            replies.push(("/files/target?", response));
        }
        enqueue(replies);
        let p = Progress::default();
        server.check_root(&p).unwrap();
        let excluded = Mutex::new(Vec::new());
        let rules = Rules::global(&job, at).unwrap();
        let result = Scanner {
            cache: Default::default(),
            job: &job,
            state: &state,
            pairs: std::slice::from_ref(&state),
            pair: 0,
            rules: &rules,
            progress: &p,
            latest: SystemTime::now(),
            index: Default::default(),
            data: Path::new(""),
            excluded: &excluded,
            skipped_dirs: Default::default(),
            subset: None,
        }
        .walk();
        if matches!(
            case,
            "changed" | "forbidden" | "strict" | "retarget" | "ignore_file"
        ) {
            assert!(result.is_err(), "{case}");
        } else {
            let rows = result.unwrap();
            assert!(rows.iter().any(|r| r.rel == Path::new("hello.txt")));
            if matches!(case, "retry" | "throttled") {
                assert_eq!(p.retries.load(Relaxed), 1);
                assert_eq!(rows.len(), 2);
                assert!(excluded.lock().unwrap().is_empty());
            } else {
                assert_eq!(rows.len(), 1, "{case}");
                let excluded = excluded.lock().unwrap();
                assert_eq!(excluded.len(), 1);
                assert_eq!(excluded[0].path, Path::new("link"));
                assert_eq!(
                    excluded[0].scan_error,
                    matches!(case, "missing" | "trashed" | "file_denied"),
                    "{case}"
                );
            }
        }
        for worker in workers {
            worker.join().unwrap();
        }
    }
}
#[test]
fn shortcut_uses_current_target_metadata_and_never_writes_through_alias() {
    let address = Address::parse("gdrive:/a@b.org/files|shortcuts").unwrap();
    assert!(address.shortcuts && address.phrase().ends_with("|shortcuts"));
    let alias =
        json!({"incompleteSearch":false,"files":[{"id":"alias","name":"link","mimeType":SHORTCUT,
        "shortcutDetails":{"targetId":"file_1","targetMimeType":FOLDER}}]})
        .to_string();
    let target = page()["files"][0].to_string();
    let (mut d, server) = fixture(vec![
        ("GET /drive/v3/files?", alias.clone()),
        ("GET /drive/v3/files?", alias.clone()),
        ("/files/file_1?", target.clone()),
        ("GET /drive/v3/files?", alias),
        ("/files/file_1?", target),
        ("alt=media", "hello".into()),
    ]);
    let p = Progress::default();
    assert!(d.list("/", &p).unwrap()[0].1.is_none());
    d.targets = Some(Default::default());
    let result = d.list("/", &p).unwrap();
    assert_eq!(result[0].0, "link");
    assert_eq!(result[0].1.as_ref().unwrap().size, 5);
    let mut data = String::new();
    d.open("/link").unwrap().read_to_string(&mut data).unwrap();
    assert_eq!(data, "hello");
    assert!(d.remove("/link", false, None).is_err());
    assert!(d.rename("/link", "/new").is_err());
    assert!(d.mkdir("/new").is_err());
    server.join().unwrap();
}
#[test]
fn shared_shortcut_key_is_scoped_to_target_across_reconnect_download_and_copy() {
    let alias = json!({"incompleteSearch":false,"files":[{"id":"alias","name":"link",
        "mimeType":SHORTCUT,"shortcutDetails":{"targetId":"file_1","targetResourceKey":"Key_a-1"}}]});
    let original = page()["files"][0].clone();
    let (mut first, initial) = fixture(vec![("targetResourceKey", alias.to_string())]);
    let source = Remote::new(parse("a@example.org|shortcuts").unwrap());
    first.targets = Some(source.shortcuts.clone());
    let p = Progress::default();
    let entries = first.list_entries("/", &p, true).unwrap();
    let deferred = entries[0].1.as_ref().unwrap();
    assert_eq!(deferred.link_target(), Some("file_1"));
    assert!(!serde_json::to_string(deferred).unwrap().contains("Key_a-1"));
    assert!(first.resource_header("file_1").unwrap().is_sensitive());
    drop(first);
    initial.join().unwrap();

    let (reader, reads) = fixture(vec![
        ("/files/file_1? | file_1/Key_a-1", original.to_string()),
        ("GET /drive/v3/files?", alias.to_string()),
        ("/files/file_1? | file_1/Key_a-1", original.to_string()),
        ("alt=media | file_1/Key_a-1", "hello".into()),
        ("GET /drive/v3/files?", alias.to_string()),
        ("/files/file_1? | file_1/Key_a-1", original.to_string()),
    ]);
    source
        .idle
        .lock()
        .unwrap()
        .push((Client::Drive(reader), std::time::Instant::now()));
    let stamp = source.scan_shortcut("file_1", None).unwrap().unwrap();
    let mut bytes = Vec::new();
    source
        .download(Path::new("link"), &mut bytes, 5, &p)
        .unwrap();
    assert_eq!(bytes, b"hello");
    let dest = Remote::new(parse("a@example.org:Team").unwrap());
    let mut copied = page();
    copied["files"][0]["id"] = json!("copied");
    copied["files"][0]["name"] = json!("stage");
    let (mut writer, writes) = fixture(vec![
        (
            "GET /drive/v3/files?",
            json!({"incompleteSearch":false,"files":[]}).to_string(),
        ),
        (
            "POST /drive/v3/files/file_1/copy? | file_1/Key_a-1",
            json!({"id":"copied"}).to_string(),
        ),
        ("GET /drive/v3/files?", copied.to_string()),
    ]);
    writer.root = "team".into();
    dest.idle
        .lock()
        .unwrap()
        .push((Client::Drive(writer), std::time::Instant::now()));
    let saved = dest
        .stage_drive_copy(
            &source,
            Path::new("link"),
            Path::new("stage"),
            &stamp,
            false,
            &p,
        )
        .unwrap();
    assert!(!serde_json::to_string(&saved).unwrap().contains("Key_a-1"));
    reads.join().unwrap();
    writes.join().unwrap();
}

#[test]
fn shortcut_resource_key_changes_and_invalid_values_are_rejected() {
    let mut state = Followed::default();
    state.remember("file", Some("Original")).unwrap();
    for bad in ["", "changed", "a/b", "x,y", "a\r\nb"] {
        let error = state.remember("file", Some(bad)).unwrap_err();
        assert!(!error.to_string().contains("Original"));
    }
    assert_eq!(state.resources.len(), 1);
    assert_eq!(state.resources["file"], "file/Original");
}

#[test]
fn shortcut_in_shared_drive_lists_another_drive_across_pages() {
    let alias = json!({"incompleteSearch":false,"files":[{"id":"alias","name":"mount","mimeType":SHORTCUT,
        "shortcutDetails":{"targetId":"external","targetResourceKey":"FolderKey","targetMimeType":"text/plain"}}]});
    let target = json!({"id":"external","name":"elsewhere","mimeType":FOLDER});
    let sub = json!({"incompleteSearch":false,"files":[{"id":"nested","name":"sub","mimeType":FOLDER,"resourceKey":"ChildKey"}]});
    let (mut drive, worker) = fixture(vec![
        ("corpora=allDrives", alias.to_string()),
        ("/files/external? | external/FolderKey", target.to_string()),
        ("corpora=allDrives | external/FolderKey", sub.to_string()),
        (
            "corpora=allDrives | nested/ChildKey",
            json!({"incompleteSearch":false,"files":[],"nextPageToken":"next"}).to_string(),
        ),
        ("pageToken=next | nested/ChildKey", page().to_string()),
        ("corpora=allDrives", alias.to_string()),
        ("/files/external? | external/FolderKey", target.to_string()),
        ("corpora=allDrives | external/FolderKey", sub.to_string()),
        ("corpora=allDrives | nested/ChildKey", page().to_string()),
        ("alt=media", "hello".into()),
        ("corpora=allDrives", alias.to_string()),
        ("/files/external? | external/FolderKey", target.to_string()),
        (
            "/files/external? | external/FolderKey",
            json!({"id":"external","mimeType":FOLDER,"trashed":false}).to_string(),
        ),
    ]);
    drive.root = "team".into();
    drive.targets = Some(Default::default());
    let files = drive.list("/mount/sub", &Progress::default()).unwrap();
    assert_eq!(files[0].0, "hello.txt");
    let mut bytes = String::new();
    drive
        .open("/mount/sub/hello.txt")
        .unwrap()
        .read_to_string(&mut bytes)
        .unwrap();
    assert_eq!(bytes, "hello");
    drive
        .lineage("/mount", PathBuf::new(), &Progress::default())
        .unwrap();
    worker.join().unwrap();
}

#[test]
fn followed_paths_cannot_disappear_or_change_between_connections() {
    let alias = json!({"id":"alias","name":"mount","mimeType":SHORTCUT,"shortcutDetails":{"targetId":"external"}});
    let folder = json!({"id":"folder","name":"data","mimeType":FOLDER});
    let pins = Targets::default();
    let (mut d, worker) = fixture(vec![
        (
            "corpora=allDrives",
            json!({"incompleteSearch":false,"files":[alias,folder]}).to_string(),
        ),
        (
            "/files/external?",
            json!({"id":"external","name":"elsewhere","mimeType":FOLDER}).to_string(),
        ),
    ]);
    d.targets = Some(pins.clone());
    assert_eq!(d.list("/", &Progress::default()).unwrap().len(), 2);
    worker.join().unwrap();
    let mut redirected = alias.clone();
    redirected["shortcutDetails"]["targetId"] = json!("other");
    let mut renamed = folder.clone();
    renamed["id"] = json!("new_folder");
    let (mut d, worker) = fixture(vec![
        (
            "corpora=allDrives",
            json!({"incompleteSearch":false,"files":[]}).to_string(),
        ),
        (
            "corpora=allDrives",
            json!({"incompleteSearch":false,"files":[folder]}).to_string(),
        ),
        (
            "corpora=allDrives",
            json!({"incompleteSearch":false,"files":[redirected]}).to_string(),
        ),
        (
            "corpora=allDrives",
            json!({"incompleteSearch":false,"files":[renamed]}).to_string(),
        ),
    ]);
    d.targets = Some(pins);
    assert!(d.stat("/mount").is_err());
    assert!(d.list("/", &Progress::default()).is_err());
    assert!(d.stat("/mount").is_err());
    assert!(d.stat("/data").is_err());
    worker.join().unwrap();
}

#[test]
fn missing_search_status_is_not_an_empty_folder() {
    let (d, worker) = fixture(vec![("/files?", json!({"files":[]}).to_string())]);
    assert!(d.list("/", &Progress::default()).is_err());
    worker.join().unwrap();
}

#[test]
fn personal_and_shared_stars_use_folder_id_and_correct_corpus() {
    for shared in [false, true] {
        let mut star = json!({"name":"Pictures","id":"photos"});
        if shared {
            star["driveId"] = json!("team");
        }
        let (mut d, server) = fixture(vec![
            (
                "/about",
                json!({"user":{"emailAddress":"a@b.org"}}).to_string(),
            ),
            (
                "/drives",
                json!({"drives":[],"nextPageToken":"drivesNext"}).to_string(),
            ),
            (
                "pageToken=drivesNext",
                json!({"drives":[{"name":"Team","id":"team"}]}).to_string(),
            ),
            (
                "starred",
                json!({"files":[],"incompleteSearch":false,"nextPageToken":"starsNext"})
                    .to_string(),
            ),
            (
                "pageToken=starsNext",
                json!({"files":[star],"incompleteSearch":false}).to_string(),
            ),
            (
                if shared { "driveId=team" } else { "photos" },
                page().to_string(),
            ),
        ]);
        d.authorize("a@b.org:Pictures").unwrap();
        assert_eq!(d.directory("/").unwrap(), "photos");
        assert_eq!(d.drive_id.as_deref(), shared.then_some("team"));
        assert_eq!(d.list("/", &Progress::default()).unwrap()[0].0, "hello.txt");
        server.join().unwrap();
    }
}

#[test]
fn ambiguous_and_incomplete_locations_cannot_be_selected() {
    for page in [
        json!({"files":[{"name":"Team","id":"star"}],"incompleteSearch":false}),
        json!({"files":[],"incompleteSearch":true}),
        json!({"files":[]}),
    ] {
        let (d, server) = fixture(vec![
            (
                "/drives",
                json!({"drives":[{"name":"Team","id":"team"}]}).to_string(),
            ),
            ("starred", page.to_string()),
        ]);
        assert!(d.location("Team").is_err());
        server.join().unwrap();
    }
    let (d,server) = fixture(vec![
        ("/drives",json!({"drives":[]}).to_string()),
        ("starred",json!({"incompleteSearch":false,"files":[{"name":"Team","id":"a"}],"nextPageToken":"more"}).to_string()),
        ("pageToken=more",json!({"incompleteSearch":false,"files":[{"name":"Team","id":"b"}]}).to_string()),
    ]);
    assert!(d.location("Team").is_err());
    server.join().unwrap();
}

#[test]
fn star_aliases_detect_nested_roots_and_missing_destinations() {
    let parent = json!({"id":"top","mimeType":FOLDER,"trashed":false}).to_string();
    let child =
        json!({"id":"star","parents":["top"],"mimeType":FOLDER,"trashed":false}).to_string();
    let (mut d, server) = fixture(vec![
        ("/files/root?", parent.clone()),
        ("/files/star?", child.clone()),
        ("/files/top?", parent.clone()),
        ("/files/star?", child.clone()),
        ("/files/top?", parent.clone()),
        ("/files/star?", child.clone()),
        ("/files/top?", parent.clone()),
        ("/files/star?", child.clone()),
        ("/files/top?", parent),
        ("/files/star?", child),
        (
            "/files/top?",
            json!({"id":"top","mimeType":FOLDER,"trashed":false,"parents":["star"]}).to_string(),
        ),
    ]);
    let p = Progress::default();
    let drive = d.lineage("/", PathBuf::new(), &p).unwrap();
    d.root = "star".into();
    let star = d.lineage("/", PathBuf::new(), &p).unwrap();
    let missing = d.lineage("/", "new".into(), &p).unwrap();
    let nested = d.lineage("/", "new/sub".into(), &p).unwrap();
    let sibling = d.lineage("/", "new-backup".into(), &p).unwrap();
    assert!(drive.overlaps(&star) && star.overlaps(&drive));
    assert!(drive.overlaps(&missing) && star.overlaps(&missing));
    assert!(missing.overlaps(&nested) && !missing.overlaps(&sibling));
    assert!(d.lineage("/", PathBuf::new(), &p).is_err());
    server.join().unwrap();
}

#[test]
fn reconnect_rejects_a_retargeted_star_before_listing() {
    let remote = Remote::new(parse("a@b.org:Photos").unwrap());
    for id in ["first", "second"] {
        let (mut drive, worker) = fixture(vec![]);
        drive.root = id.into();
        remote
            .idle
            .lock()
            .unwrap()
            .push((Client::Drive(drive), std::time::Instant::now()));
        let result = remote.with(|_| Ok(()));
        assert_eq!(result.is_ok(), id == "first");
        remote.idle.lock().unwrap().clear();
        worker.join().unwrap();
    }
}

#[test]
fn account_shared_drive_pagination_and_download() {
    let (mut d, server) = fixture(vec![
        (
            "/about",
            json!({"user":{"emailAddress":"a@b.org"}}).to_string(),
        ),
        (
            "/drives",
            json!({"drives":[{"id":"team","name":"Team"}]}).to_string(),
        ),
        (
            "starred",
            json!({"incompleteSearch":false,"files":[]}).to_string(),
        ),
        (
            "driveId=team",
            json!({"incompleteSearch":false,"files":[],"nextPageToken":"next"}).to_string(),
        ),
        ("pageToken=next", page().to_string()),
        ("GET /drive/v3/files?", page().to_string()),
        ("/files/file_1?", "hello".into()),
    ]);
    d.authorize("a@b.org:Team").unwrap();
    let list = d.list("/", &Progress::default()).unwrap();
    assert_eq!(list[0].1.as_ref().unwrap().size, 5);
    let mut out = String::new();
    d.open("/hello.txt")
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    assert_eq!(out, "hello");
    server.join().unwrap();
}
#[test]
fn upload_stream_and_time() {
    let stamp = remote_stamp(false, 5, SystemTime::now());
    let date =
        DateTime::<Utc>::from(stamp.modified).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let (d, server) = fixture(vec![
        (
            "GET /drive/v3/files?",
            json!({"incompleteSearch":false,"files":[]}).to_string(),
        ),
        (
            "POST /upload/drive/v3/files?",
            json!({"id":"file_1","size":"5","modifiedTime":date}).to_string(),
        ),
    ]);
    let p = Progress::default();
    d.upload("/hello.txt", &mut &b"hello"[..], &stamp, &p, &p.bytes)
        .unwrap();
    assert_eq!(p.bytes.load(Relaxed), 5);
    server.join().unwrap();
}

#[test]
fn folder_cache_reuses_ids_and_invalidates_on_mutations() {
    let sub =
        json!({"incompleteSearch":false,"files":[{"id":"sub_id","name":"sub","mimeType":FOLDER}]})
            .to_string();
    let nested = json!({"incompleteSearch":false,"files":[{"id":"nested_id","name":"nested","mimeType":FOLDER}]}).to_string();
    let empty = json!({"incompleteSearch":false,"files":[]}).to_string();
    let (d, server) = fixture(vec![
        ("GET /drive/v3/files?", sub),
        ("GET /drive/v3/files?", nested.clone()),
        ("GET /drive/v3/files?", page().to_string()),
        ("GET /drive/v3/files?", nested),
        ("GET /drive/v3/files?", empty),
        ("PATCH /drive/v3/files/nested_id?", "{}".into()),
    ]);
    let p = Progress::default();
    assert_eq!(d.list("/", &p).unwrap().len(), 1);
    assert_eq!(d.list("/sub", &p).unwrap().len(), 1);
    assert_eq!(d.stat("/sub/nested/hello.txt").unwrap().unwrap().size, 5);
    d.remove("/sub/nested", true, None).unwrap();
    assert_eq!(
        d.folders.read_ok().get("/sub").map(String::as_str),
        Some("sub_id")
    );
    assert!(!d.folders.read_ok().contains_key("/sub/nested"));
    server.join().unwrap();
}
#[test]
fn rename_trash_and_delete_by_id() {
    let (d, server) = fixture(vec![
        ("GET /drive/v3/files?", page().to_string()),
        ("GET /drive/v3/files?", json!({"incompleteSearch":false,"files":[]}).to_string()),
        (
            "PATCH /drive/v3/files/file_1?",
            json!({"id":"file_1","name":"new.txt","parents":["real_root"],"modifiedTime":"2026-01-01T12:34:56Z"}).to_string(),
        ),
        (
            "GET /drive/v3/files?",
            page().to_string().replace("hello.txt", "new.txt"),
        ),
        ("GET /drive/v3/files?", page().to_string()),
        ("PATCH /drive/v3/files/file_1?", "{}".into()),
        ("GET /drive/v3/files?", page().to_string()),
        ("DELETE /drive/v3/files/file_1?", "{}".into()),
    ]);
    d.rename("/hello.txt", "/new.txt").unwrap();
    d.remove("/hello.txt", false, Some("hello.txt")).unwrap();
    d.remove("/hello.txt", false, None).unwrap();
    server.join().unwrap();
}
#[test]
fn reject_incomplete_ambiguous_or_wrong_account() {
    let (mut d, server) = fixture(vec![
        (
            "/about",
            json!({"user":{"emailAddress":"a@b.org"}}).to_string(),
        ),
        (
            "/files?",
            json!({"files":[],"incompleteSearch":true}).to_string(),
        ),
        (
            "/files?",
            json!({"incompleteSearch":false,"files":page()["files"],"nextPageToken":"next"})
                .to_string(),
        ),
        ("pageToken=next", page().to_string()),
    ]);
    assert!(d.authorize("other@b.org").is_err());
    assert!(d.list("/", &Progress::default()).is_err());
    assert!(d.stat("/hello.txt").is_err());
    server.join().unwrap();
}

#[test]
fn resumable_range_parser_validates_headers() {
    assert_eq!(parse_resumable_range(None).unwrap(), None);
    assert_eq!(parse_resumable_range(Some("bytes=0-0")).unwrap(), Some(1));
    assert_eq!(
        parse_resumable_range(Some("BYTES=0-4194303")).unwrap(),
        Some(4_194_304)
    );
    for bad in [
        "bytes=1-10",
        "items=0-10",
        "bytes=0",
        "bytes=0-abc",
        "bytes=0-18446744073709551615",
    ] {
        assert!(parse_resumable_range(Some(bad)).is_err(), "{bad}");
    }
}

#[test]
fn resumable_upload_recovers_from_io_error_partial_308_and_rejects_final_308() {
    fn read_http_req(
        stream: &std::net::TcpStream,
    ) -> (String, std::collections::HashMap<String, String>, Vec<u8>) {
        let mut reader = std::io::BufReader::new(stream);
        let mut req_line = String::new();
        reader.read_line(&mut req_line).unwrap();
        let mut headers = std::collections::HashMap::new();
        let mut content_len = 0usize;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((k, v)) = line.trim().split_once(':') {
                let k = k.trim().to_ascii_lowercase();
                let v = v.trim().to_owned();
                if k == "content-length" {
                    content_len = v.parse().unwrap();
                }
                headers.insert(k, v);
            }
        }
        let mut body = vec![0u8; content_len];
        reader.read_exact(&mut body).unwrap();
        (req_line, headers, body)
    }

    // 1. Mid-chunk connection drop -> status query -> partial 308 resync -> final 200.
    //    Also confirms modifiedTime is sent in the initiation PATCH and validated from
    //    the final 200 OK without issuing any trailing authenticated PATCH.
    {
        let payload: Vec<u8> = b"0123456789abcdef".to_vec();
        let expected_payload = payload.clone();
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_270_896);
        let expected_date =
            DateTime::<Utc>::from(modified).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let init_date = expected_date.clone();
        let final_date = expected_date.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let upload_api = format!("http://{addr}/upload/drive/v3");
        let session_uri = format!("http://{addr}/session/1");
        let worker = thread::spawn(move || {
            // Init resumable session with JSON modifiedTime metadata
            let (mut s, _) = listener.accept().unwrap();
            let (line, hdrs, body) = read_http_req(&s);
            assert!(line.contains("PATCH /upload/drive/v3/files/f1?"));
            assert!(line.contains("uploadType=resumable"));
            assert_eq!(
                hdrs.get("content-type").map(|v| v.to_ascii_lowercase()),
                Some("application/json; charset=utf-8".into())
            );
            let meta: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(meta, json!({"modifiedTime": init_date}));
            write!(
                s,
                "HTTP/1.1 200 OK\r\nLocation: {session_uri}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            drop(s);

            // Chunk 1 attempt 1: drop TCP connection after reading body (simulates transport error)
            let (s, _) = listener.accept().unwrap();
            let (line, hdrs, body) = read_http_req(&s);
            assert!(line.starts_with("PUT /session/1 "));
            assert_eq!(
                hdrs.get("content-range").map(String::as_str),
                Some("bytes 0-7/16")
            );
            assert_eq!(body, &expected_payload[0..8]);
            drop(s);

            // Status query: report first 4 bytes committed
            let (mut s, _) = listener.accept().unwrap();
            let (line, hdrs, body) = read_http_req(&s);
            assert!(line.starts_with("PUT /session/1 "));
            assert_eq!(
                hdrs.get("content-range").map(String::as_str),
                Some("bytes */16")
            );
            assert!(body.is_empty());
            write!(
                s,
                "HTTP/1.1 308 Resume Incomplete\r\nRange: bytes=0-3\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            drop(s);

            // Chunk 1 remainder: bytes 4-7/16
            let (mut s, _) = listener.accept().unwrap();
            let (_, hdrs, body) = read_http_req(&s);
            assert_eq!(
                hdrs.get("content-range").map(String::as_str),
                Some("bytes 4-7/16")
            );
            assert_eq!(body, &expected_payload[4..8]);
            write!(
                s,
                "HTTP/1.1 308 Resume Incomplete\r\nRange: bytes=0-7\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            drop(s);

            // Chunk 2 (final): bytes 8-15/16 -> 200 OK with size and modifiedTime
            let (mut s, _) = listener.accept().unwrap();
            let (_, hdrs, body) = read_http_req(&s);
            assert_eq!(
                hdrs.get("content-range").map(String::as_str),
                Some("bytes 8-15/16")
            );
            assert_eq!(body, &expected_payload[8..16]);
            let reply = json!({"id": "f1", "size": "16", "modifiedTime": final_date}).to_string();
            write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                reply.len(),
                reply
            )
            .unwrap();
        });

        let drive = Drive {
            http: ureq::Agent::config_builder()
                .proxy(None)
                .timeout_global(Some(Duration::from_secs(5)))
                .max_redirects(0)
                .max_redirects_will_error(true)
                .build()
                .new_agent(),
            auth: bearer_header("fixture").unwrap(),
            root: "root".into(),
            drive_id: None,
            api: format!("http://{addr}/drive/v3"),
            direct: false,
            documents: false,
            targets: None,
            stages: Default::default(),
            folders: Default::default(),
        };
        let p = Progress::default();
        let digest = drive
            .upload_resumable_inner(
                &upload_api,
                "f1",
                &mut payload.as_slice(),
                payload.len() as u64,
                modified,
                8,
                Duration::from_millis(1),
                &p,
                &p.bytes,
            )
            .unwrap();
        assert_eq!(digest, transfer::digest(&payload));
        assert_eq!(p.bytes.load(Relaxed), payload.len() as u64);
        worker.join().unwrap();
    }

    // 2. Final chunk returning HTTP 308 must never be treated as completion.
    {
        let payload = b"01234567".to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let upload_api = format!("http://{addr}/upload/drive/v3");
        let session_uri = format!("http://{addr}/session/2");
        let worker = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let _ = read_http_req(&s);
            write!(
                s,
                "HTTP/1.1 200 OK\r\nLocation: {session_uri}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            drop(s);

            // Initial final chunk + 3 status queries all return 308 instead of 2xx.
            for _ in 0..4 {
                let (mut s, _) = listener.accept().unwrap();
                let _ = read_http_req(&s);
                write!(
                    s,
                    "HTTP/1.1 308 Resume Incomplete\r\nRange: bytes=0-7\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            }
        });

        let drive = Drive {
            http: ureq::Agent::config_builder()
                .proxy(None)
                .timeout_global(Some(Duration::from_secs(5)))
                .max_redirects(0)
                .max_redirects_will_error(true)
                .build()
                .new_agent(),
            auth: bearer_header("fixture").unwrap(),
            root: "root".into(),
            drive_id: None,
            api: format!("http://{addr}/drive/v3"),
            direct: false,
            documents: false,
            targets: None,
            stages: Default::default(),
            folders: Default::default(),
        };
        let p = Progress::default();
        assert!(
            drive
                .upload_resumable_inner(
                    &upload_api,
                    "f2",
                    &mut payload.as_slice(),
                    payload.len() as u64,
                    SystemTime::UNIX_EPOCH,
                    8,
                    Duration::from_millis(1),
                    &p,
                    &p.bytes,
                )
                .is_err()
        );
        assert_eq!(p.bytes.load(Relaxed), 0);
        worker.join().unwrap();
    }
}

#[test]
fn confirm_heartbeat_recovers_dropped_create_and_rename_but_rejects_hijack() {
    let path = format!("/{}", lease::LOCK);
    let list_of = |items: serde_json::Value| {
        (
            "GET /drive/v3/files?",
            json!({"incompleteSearch":false,"files":items}).to_string(),
        )
    };
    let owner = || list_of(json!([{"id":"owner","name":lease::LOCK,"mimeType":FOLDER}]));

    // 1. Recover dropped rename response: marker keeps same ID, stage migrates old -> next.
    {
        let next_marker = || list_of(json!([{"id":"marker","name":"next","mimeType":FOLDER}]));
        let (drive, worker) = fixture(vec![owner(), next_marker(), owner(), next_marker()]);
        drive.record_stage(&path, "owner");
        drive.record_stage(&format!("{path}/old"), "marker");
        drive.confirm_heartbeat(&path, Some("old"), "next").unwrap();
        assert!(
            !drive
                .stages
                .lock()
                .unwrap()
                .contains_key(&format!("{path}/old"))
        );
        drive.check_lock(&path, "next").unwrap();
        worker.join().unwrap();
    }

    // 2. Reject hijacked rename where marker ID changed.
    {
        let hijacked = list_of(json!([{"id":"foreign","name":"next","mimeType":FOLDER}]));
        let (drive, worker) = fixture(vec![owner(), hijacked]);
        drive.record_stage(&path, "owner");
        drive.record_stage(&format!("{path}/old"), "marker");
        assert!(drive.confirm_heartbeat(&path, Some("old"), "next").is_err());
        worker.join().unwrap();
    }

    // 3. Recover dropped initial create response inside our verified lock folder.
    {
        let fresh = || list_of(json!([{"id":"marker","name":"fresh","mimeType":FOLDER}]));
        let (drive, worker) = fixture(vec![owner(), fresh(), owner(), fresh()]);
        drive.record_stage(&path, "owner");
        drive.confirm_heartbeat(&path, None, "fresh").unwrap();
        drive.check_lock(&path, "fresh").unwrap();
        worker.join().unwrap();
    }

    // 4. Reject initial create confirmation if the lock directory itself was replaced.
    {
        let replaced_owner =
            list_of(json!([{"id":"other_owner","name":lease::LOCK,"mimeType":FOLDER}]));
        let (drive, worker) = fixture(vec![replaced_owner]);
        drive.record_stage(&path, "owner");
        assert!(drive.confirm_heartbeat(&path, None, "fresh").is_err());
        worker.join().unwrap();
    }
}

#[test]
fn prune_archive_and_retire_document_resolve_my_drive_real_root_id() {
    // 1. prune_archive directly under My Drive root with opaque real root ID.
    for moved in [false, true] {
        let listed = json!({
            "id": "marker",
            "trashed": false,
            "mimeType": FOLDER,
            "parents": ["0AH_real_root"],
            "name": "archive"
        });
        let mut fetched = listed.clone();
        if moved {
            fetched["parents"] = json!(["elsewhere"]);
        }
        let listing = |items: serde_json::Value| {
            (
                "GET /drive/v3/files?",
                json!({"incompleteSearch":false,"files":items}).to_string(),
            )
        };
        let empty = || listing(json!([]));
        let mut script = vec![
            listing(json!([listed])),
            empty(),
            ("GET /drive/v3/files/marker?", fetched.to_string()),
        ];
        if !moved {
            script.push(empty());
            script.push((
                "PATCH /drive/v3/files/marker?",
                json!({"id":"marker","trashed":true}).to_string(),
            ));
        }
        let (drive, worker) = fixture(script);
        let res = drive.prune_archive("/archive", || Ok(()));
        assert_eq!(res.is_ok(), !moved, "moved={moved}: {res:?}");
        worker.join().unwrap();
    }

    // 2. retire_document directly under My Drive root resolves "root" -> opaque ID.
    for moved in [false, true] {
        let mut item = workspace_entry("marker", "archived");
        item["parents"] = json!(["0AH_real_root"]);
        let stamp = serde_json::from_value::<Entry>(item.clone())
            .unwrap()
            .stamp(false, true)
            .unwrap()
            .unwrap();
        if moved {
            item["parents"] = json!(["elsewhere"]);
        }
        let mut script = vec![
            (
                "GET /drive/v3/files/root?",
                json!({"id":"0AH_real_root"}).to_string(),
            ),
            ("GET /drive/v3/files/marker?", item.to_string()),
        ];
        if !moved {
            script.push((
                "PATCH /drive/v3/files/marker?",
                json!({"id":"marker","trashed":true}).to_string(),
            ));
        }
        let (mut d, worker) = fixture(script);
        d.documents = true;
        let remote = Remote::new(parse("user@example.org|documents").unwrap());
        remote
            .idle
            .lock()
            .unwrap()
            .push((Client::Drive(d), std::time::Instant::now()));
        let p = Progress::default();
        assert_eq!(
            remote
                .retire_document(Path::new("archived"), &stamp, &p)
                .unwrap(),
            !moved,
            "moved={moved}"
        );
        worker.join().unwrap();
    }
}

#[test]
fn folder_cache_recovers_from_trashed_or_replaced_parent_returning_empty_200() {
    let list_of =
        |items: serde_json::Value| json!({"incompleteSearch":false,"files":items}).to_string();
    let folder_entry = |id: &str, name: &str| json!({"id":id,"name":name,"mimeType":FOLDER});
    let empty = list_of(json!([]));
    let sub_new = list_of(json!([folder_entry("sub_new", "sub")]));
    let created_entry = list_of(json!([folder_entry("created_id", "created")]));

    let (d, server) = fixture(vec![
        // 1. list("/sub") with stale cached sub_old returns 200 OK [] -> re-resolves
        //    live from root -> finds sub_new -> evicts stale descendants -> lists sub_new.
        ("sub_old", empty.clone()),
        ("root", sub_new.clone()),
        ("sub_new", page().to_string()),
        // 2. stat("/sub/hello.txt") with stale sub_stale returning 200 OK [] ->
        //    re-resolves live from root -> finds sub_new -> finds hello.txt.
        ("sub_stale", empty.clone()),
        ("root", sub_new.clone()),
        ("sub_new", page().to_string()),
        // 3. mkdir("/sub/created") with stale sub_stale -> destination() bypasses
        //    cache via directory_fresh -> creates directly under sub_new.
        ("root", sub_new),
        ("sub_new", empty),
        (
            "POST /drive/v3/files?",
            json!({"id":"created_id"}).to_string(),
        ),
        ("sub_new", created_entry),
    ]);

    d.folders.write_ok().insert("/sub".into(), "sub_old".into());
    d.folders
        .write_ok()
        .insert("/sub/nested".into(), "nested_old".into());

    let p = Progress::default();
    let listed = d.list("/sub", &p).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].0, "hello.txt");
    assert_eq!(
        d.folders.read_ok().get("/sub").map(String::as_str),
        Some("sub_new")
    );
    assert!(!d.folders.read_ok().contains_key("/sub/nested"));

    d.folders
        .write_ok()
        .insert("/sub".into(), "sub_stale".into());
    assert_eq!(d.stat("/sub/hello.txt").unwrap().unwrap().size, 5);
    assert_eq!(
        d.folders.read_ok().get("/sub").map(String::as_str),
        Some("sub_new")
    );

    d.folders
        .write_ok()
        .insert("/sub".into(), "sub_stale".into());
    d.mkdir("/sub/created").unwrap();
    assert_eq!(
        d.folders.read_ok().get("/sub").map(String::as_str),
        Some("sub_new")
    );
    assert_eq!(
        d.folders.read_ok().get("/sub/created").map(String::as_str),
        Some("created_id")
    );
    server.join().unwrap();
}

#[test]
fn drive_lock_checks_bypass_folder_cache_for_nested_sync_root() {
    let lock_path = format!("/sync_root/{}", lease::LOCK);
    let list_of =
        |items: serde_json::Value| json!({"incompleteSearch":false,"files":items}).to_string();
    let root_new = list_of(json!([{"id":"root_new","name":"sync_root","mimeType":FOLDER}]));
    let owner_new = list_of(json!([{"id":"owner_new","name":lease::LOCK,"mimeType":FOLDER}]));

    let (d, server) = fixture(vec![
        // check_lock must query from "root" (NOT cached "root_old") and see owner_new.
        ("root", root_new.clone()),
        ("root_new", owner_new.clone()),
        // confirm_heartbeat must also query from "root" and reject owner_new.
        ("root", root_new),
        ("root_new", owner_new),
    ]);
    d.folders
        .write_ok()
        .insert("/sync_root".into(), "root_old".into());
    d.record_stage(&lock_path, "owner_old");
    d.record_stage(&format!("{lock_path}/beat"), "marker_old");

    assert!(d.check_lock(&lock_path, "beat").is_err());
    assert!(d.confirm_heartbeat(&lock_path, None, "beat").is_err());
    assert_eq!(
        d.folders.read_ok().get("/sync_root").map(String::as_str),
        Some("root_new")
    );
    server.join().unwrap();
}

#[test]
fn drive_stale_takeover_retries_when_live_owner_renews_or_releases() {
    let lock_path = format!("/{}", lease::LOCK);
    let old_beat = "sfs-drive-heartbeat-v2-00000000000000000000000000000001";
    let new_beat = "sfs-drive-heartbeat-v2-00000000000000000000000000000002";
    let page_of = |items: serde_json::Value| {
        (
            "GET /drive/v3/files?",
            json!({"incompleteSearch":false,"files":items}).to_string(),
        )
    };
    let owner = || page_of(json!([{"id":"owner","name":lease::LOCK,"mimeType":FOLDER}]));
    let marker_obj = json!({
        "id": "marker",
        "trashed": false,
        "name": old_beat,
        "mimeType": FOLDER,
        "parents": ["owner"]
    });
    let old_list = || page_of(json!([marker_obj]));
    let new_list = || page_of(json!([{"id":"marker","name":new_beat,"mimeType":FOLDER}]));
    let empty = || page_of(json!([]));

    for renewed in [true, false] {
        let remote = Remote::new(parse("lock@example.org").unwrap());
        let mut workers = Vec::new();
        let mut enqueue = |script| {
            let (d, w) = fixture(script);
            remote
                .idle
                .lock()
                .unwrap()
                .push((Client::Drive(d), std::time::Instant::now()));
            workers.push(w);
        };

        // Clients are popped LIFO from remote.idle, so enqueue Client 4 -> Client 1.
        if renewed {
            // Client 4: re-check sees new_beat (old_beat gone) -> retries -> lock released -> mkdir succeeds.
            enqueue(vec![
                owner(),
                owner(),
                new_list(),
                empty(),
                (
                    "POST /drive/v3/files?",
                    json!({"id":"ours","parents":["real_root"]}).to_string(),
                ),
                page_of(json!([{"id":"ours","name":lease::LOCK,"mimeType":FOLDER}])),
            ]);
        } else {
            // Client 4: re-check still sees old_beat -> must propagate takeover error.
            enqueue(vec![owner(), owner(), old_list()]);
        }
        // Client 3: iter 2 stat + list + retire_heartbeat -> 412 Precondition Failed.
        enqueue(vec![
            owner(),
            owner(),
            old_list(),
            owner(),
            old_list(),
            ("GET /drive/v3/files/marker?", marker_obj.to_string()),
            empty(),
            ("PATCH /drive/v3/files/marker?", "renewed".into()),
        ]);
        // Client 2: iter 1 stat + list + iter 2 mkdir (fails because lock exists).
        enqueue(vec![owner(), owner(), old_list(), owner()]);
        // Client 1: iter 1 mkdir (fails because lock exists).
        enqueue(vec![owner()]);

        let p = Progress::default();
        let res = lease::acquire_with_timing(
            &remote,
            &lock_path,
            &p,
            Duration::from_millis(1),
            Duration::from_millis(1),
        );
        assert_eq!(res.is_ok(), renewed, "renewed={renewed}: {res:?}");
        for w in workers {
            w.join().unwrap();
        }
    }
}

#[test]
fn resumable_single_step_create_records_stage_and_rejects_malformed_final_json() {
    fn read_req(
        stream: &std::net::TcpStream,
    ) -> (String, std::collections::HashMap<String, String>, Vec<u8>) {
        let mut reader = std::io::BufReader::new(stream);
        let mut req_line = String::new();
        reader.read_line(&mut req_line).unwrap();
        let mut headers = std::collections::HashMap::new();
        let mut content_len = 0usize;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((k, v)) = line.trim().split_once(':') {
                let k = k.trim().to_ascii_lowercase();
                let v = v.trim().to_owned();
                if k == "content-length" {
                    content_len = v.parse().unwrap();
                }
                headers.insert(k, v);
            }
        }
        let mut body = vec![0u8; content_len];
        reader.read_exact(&mut body).unwrap();
        (req_line, headers, body)
    }

    let stage = "/.shadow-0123456789abcdef0123456789abcdef.sfs_tmp";
    let payload = b"0123456789abcdef".to_vec();
    let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_270_896);
    let expected_date =
        DateTime::<Utc>::from(modified).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);

    for malformed in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let upload_api = format!("http://{addr}/upload/drive/v3");
        let session_uri = format!("http://{addr}/session/create");
        let final_date = expected_date.clone();
        let expected_payload = payload.clone();
        let worker = thread::spawn(move || {
            // 1. destination() existence check
            let (mut s, _) = listener.accept().unwrap();
            let (line, _, _) = read_req(&s);
            assert!(line.starts_with("GET /drive/v3/files?"));
            let empty = json!({"incompleteSearch": false, "files": []}).to_string();
            write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                empty.len(),
                empty
            )
            .unwrap();
            drop(s);

            // 2. Single-step POST /upload/drive/v3/files?uploadType=resumable
            let (mut s, _) = listener.accept().unwrap();
            let (line, _, body) = read_req(&s);
            assert!(line.starts_with("POST /upload/drive/v3/files?"));
            assert!(line.contains("uploadType=resumable"));
            let meta: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(meta["name"], &stage[1..]);
            assert_eq!(meta["parents"], json!(["root"]));
            write!(
                s,
                "HTTP/1.1 200 OK\r\nLocation: {session_uri}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            drop(s);

            // 3. Single chunk PUT
            let (mut s, _) = listener.accept().unwrap();
            let (_, _, body) = read_req(&s);
            assert_eq!(body, expected_payload);
            let reply = if malformed {
                "{truncated".to_owned()
            } else {
                json!({"id": "created_resumable", "size": "16", "modifiedTime": final_date})
                    .to_string()
            };
            write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                reply.len(),
                reply
            )
            .unwrap();
        });

        let drive = Drive {
            http: ureq::Agent::config_builder()
                .proxy(None)
                .timeout_global(Some(Duration::from_secs(5)))
                .max_redirects(0)
                .max_redirects_will_error(true)
                .build()
                .new_agent(),
            auth: bearer_header("fixture").unwrap(),
            root: "root".into(),
            drive_id: None,
            api: format!("http://{addr}/drive/v3"),
            direct: false,
            documents: false,
            targets: None,
            stages: Default::default(),
            folders: Default::default(),
        };
        let p = Progress::default();
        let res = drive.upload_resumable_create(
            &upload_api,
            stage,
            &mut payload.as_slice(),
            payload.len() as u64,
            modified,
            16,
            Duration::from_millis(1),
            &p,
            &p.bytes,
        );
        if malformed {
            assert!(res.is_err());
        } else {
            assert_eq!(res.unwrap(), transfer::digest(&payload));
            assert_eq!(
                drive.stages.lock_ok().get(stage).map(|s| s.id.as_str()),
                Some("created_resumable")
            );
        }
        worker.join().unwrap();
    }
}

#[test]
fn blobless_placeholder_files_are_skipped_in_listing_and_cleanable_when_staged() {
    let stage = ".shadow-0123456789abcdef0123456789abcdef.sfs_tmp";
    let placeholder = json!({
        "id": "empty_blob",
        "name": stage,
        "mimeType": "application/octet-stream",
        "modifiedTime": "2026-01-01T12:34:56Z"
    });
    let normal = json!({
        "id": "file_1",
        "name": "ok.txt",
        "size": "5",
        "mimeType": "text/plain",
        "modifiedTime": "2026-01-01T12:34:56Z"
    });
    let (drive, worker) = fixture(vec![
        (
            "GET /drive/v3/files?",
            json!({"incompleteSearch": false, "files": [placeholder, normal]}).to_string(),
        ),
        (
            "GET /drive/v3/files?",
            json!({"incompleteSearch": false, "files": [placeholder]}).to_string(),
        ),
        ("DELETE /drive/v3/files/empty_blob?", String::new()),
    ]);
    let listed = drive.list("/", &Progress::default()).unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed[0].1.is_none()); // placeholder skipped cleanly, does not brick folder
    assert_eq!(listed[1].0, "ok.txt");
    assert!(listed[1].1.is_some());

    let stage_path = format!("/{stage}");
    drive.record_stage(&stage_path, "empty_blob");
    drive.remove(&stage_path, false, None).unwrap();
    worker.join().unwrap();
}

#[test]
fn resolve_dir_opt_propagates_cached_prefix_origin_so_stale_ancestors_recover() {
    let page_of = |files: serde_json::Value| {
        (
            "GET /drive/v3/files?",
            json!({"incompleteSearch": false, "files": files}).to_string(),
        )
    };
    let (drive, worker) = fixture(vec![
        // 1. Lookup `b` under stale cached `/a` (`old_a`) -> returns stale `old_b`
        page_of(json!([{"id": "old_b", "name": "b", "mimeType": FOLDER}])),
        // 2. Lookup `file.txt` under stale `old_b` -> empty []
        page_of(json!([])),
        // 3. Because resolve_dir_opt returned from_cache=true, re-resolve `/a/b` live from root:
        page_of(json!([{"id": "new_a", "name": "a", "mimeType": FOLDER}])),
        page_of(json!([{"id": "new_b", "name": "b", "mimeType": FOLDER}])),
        // 4. Lookup `file.txt` under fresh `new_b` -> found!
        page_of(json!([{
            "id": "real_file",
            "name": "file.txt",
            "size": "5",
            "mimeType": "text/plain",
            "modifiedTime": "2026-01-01T12:34:56Z"
        }])),
    ]);
    drive.cache_insert("/a", "old_a");
    let found = drive.find("/a/b/file.txt").unwrap().unwrap();
    assert_eq!(found.id, "real_file");
    assert_eq!(drive.cache_get("/a").as_deref(), Some("new_a"));
    assert_eq!(drive.cache_get("/a/b").as_deref(), Some("new_b"));
    worker.join().unwrap();
}

#[test]
fn external_shared_drive_starred_folder_is_kept_without_drive_corpus() {
    let (mut d, worker) = fixture(vec![
        (
            "/about",
            json!({"user":{"emailAddress":"u@example.org"}}).to_string(),
        ),
        ("/drives", json!({"drives":[]}).to_string()),
        (
            "starred",
            json!({
                "incompleteSearch": false,
                "files": [{"id": "ext_folder", "name": "SharedSub", "driveId": "external_team_drive"}]
            })
            .to_string(),
        ),
    ]);
    d.authorize("u@example.org:SharedSub").unwrap();
    assert_eq!(d.root, "ext_folder");
    assert_eq!(d.drive_id, None);
    worker.join().unwrap();
}

#[test]
fn publish_verified_rejects_preflight_errors_and_records_recovered_drive_stage() {
    let stage_name = ".shadow-0123456789abcdef0123456789abcdef.sfs_tmp";
    let stage_rel = Path::new(stage_name);
    let src_rel = Path::new("doc.txt");
    let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_270_896);
    let stamp = remote_stamp(false, 5, modified);
    let page_of = |files: serde_json::Value| {
        (
            "GET /drive/v3/files?",
            json!({"incompleteSearch": false, "files": files}).to_string(),
        )
    };
    let existing = json!({
        "id": "existing_id",
        "name": stage_name,
        "size": "5",
        "mimeType": "text/plain",
        "modifiedTime": "2026-01-01T12:34:56Z"
    });
    // Case A: Pre-flight target-exists error must NOT trigger verify() reconciliation.
    {
        let remote = Remote::new(parse("pub@example.org").unwrap());
        let (d, worker) = fixture(vec![page_of(json!([existing]))]);
        remote
            .idle
            .lock()
            .unwrap()
            .push((Client::Drive(d), std::time::Instant::now()));
        let err = remote
            .publish_verified(src_rel, stage_rel, &stamp, || Ok(()))
            .unwrap_err();
        assert!(err.to_string().contains("远程目标已存在"), "{err:#}");
        worker.join().unwrap();
    }
    // Case B: Transport failure after PATCH -> verify succeeds AND populates drive_stages[to].
    {
        let remote = Remote::new(parse("pub@example.org").unwrap());
        let moved = json!({
            "id": "moved_id",
            "name": stage_name,
            "size": "5",
            "mimeType": "text/plain",
            "modifiedTime": "2026-01-01T12:34:56Z",
            "version": "7"
        });
        let source_item = json!({
            "id": "moved_id",
            "name": "doc.txt",
            "size": "5",
            "mimeType": "text/plain",
            "modifiedTime": "2026-01-01T12:34:56Z"
        });
        // Client 2 (popped second after Client 1 fails PATCH with 503):
        // confirm_renamed(src absent), validate(to), validate(to), confirm_renamed(src absent),
        // record_recovered_stage(find_fresh(to))
        let (d2, w2) = fixture(vec![
            page_of(json!([])),
            page_of(json!([moved])),
            page_of(json!([moved])),
            page_of(json!([])),
            page_of(json!([moved])),
        ]);
        // Client 1 (popped first): stat_fresh(to)=None, find_fresh(src), destination(to)=None, PATCH -> 503
        let (d1, w1) = fixture(vec![
            page_of(json!([])),
            page_of(json!([source_item])),
            page_of(json!([])),
            ("PATCH /drive/v3/files/moved_id?", "unavailable".into()),
        ]);
        remote
            .idle
            .lock()
            .unwrap()
            .push((Client::Drive(d2), std::time::Instant::now()));
        remote
            .idle
            .lock()
            .unwrap()
            .push((Client::Drive(d1), std::time::Instant::now()));
        remote
            .publish_verified(src_rel, stage_rel, &stamp, || Ok(()))
            .unwrap();
        let stages = remote.drive_stages.lock_ok();
        let stage = stages
            .get(&format!("/{stage_name}"))
            .expect("expected recovered stage");
        assert_eq!(stage.id.as_str(), "moved_id");
        assert_eq!(
            stage.document_version, None,
            "regular binary file must not set document_version"
        );
        w1.join().unwrap();
        w2.join().unwrap();
    }
}

#[test]
fn drive_checked_download_resolves_metadata_once_and_pins_the_object() {
    let item: Entry = serde_json::from_value(page()["files"][0].clone()).unwrap();
    let mut stamp = item.stamp(false, false).unwrap().unwrap();
    stamp.hash = Some(transfer::digest(b"hello"));
    for replace in [false, true] {
        let mut listing = page();
        if replace {
            listing["files"][0]["id"] = json!("substitute");
        }
        let mut script = vec![("GET /drive/v3/files?", listing.to_string())];
        if !replace {
            script.push(("GET /drive/v3/files/file_1?", "hello".into()));
        }
        let (server, task) = workspace_server(script);
        let p = Progress::default();
        let result = server.validate(Path::new("hello.txt"), Some(&stamp), true, &p);
        assert_eq!(result.is_ok(), !replace, "{result:?}");
        assert_eq!(p.read.load(Relaxed), if replace { 0 } else { 5 });
        task.join().unwrap();
    }
}

#[test]
fn drive_preflight_checks_a_directory_with_one_fresh_listing() {
    let mut entries = Vec::new();
    let mut rows = Vec::new();
    for i in 0..24 {
        let mut item = page()["files"][0].clone();
        item["name"] = json!(format!("name{i}"));
        item["id"] = json!(format!("id{i}"));
        let entry: Entry = serde_json::from_value(item.clone()).unwrap();
        let stamp = entry.stamp(false, false).unwrap();
        rows.push(Row {
            browse_only: false,
            route: Default::default(),
            pair: 0,
            rel: entry.name.into(),
            names: None,
            sides: [stamp.clone(), stamp],
            diff: Diff::Different,
            action: Action::ToRight,
            suggested: Action::ToRight,
            selected: true,
            omitted: false,
            included_by_user: false,
            can_delete: false,
        });
        if i == 7 {
            item["id"] = json!("changed");
        }
        entries.push(item);
    }
    let (server, task) = workspace_server(vec![(
        "GET /drive/v3/files?",
        json!({"incompleteSearch":false,"files":entries}).to_string(),
    )]);
    let checked = server
        .preflight_files(&rows.iter().collect::<Vec<_>>(), 1, &Progress::default())
        .unwrap();
    assert_eq!(checked.len(), 23);
    assert!(!checked.contains(&7));
    task.join().unwrap();
}

#[test]
fn upload_range_pool_bounds_extra_memory_and_releases_it() {
    let guards: Vec<_> = (0..12).map(|_| UploadRange::reserve(64 << 20)).collect();
    let bytes: usize = guards.iter().map(|g| g.bytes() - RESUMABLE_CHUNK).sum();
    assert!(bytes <= 24 << 20);
    assert_eq!(UploadRange::reserve(64 << 20).bytes(), RESUMABLE_CHUNK);
    drop(guards);
    assert_eq!(UploadRange::reserve(64 << 20).bytes(), 16 << 20);
    assert_eq!(UploadRange::reserve(6 << 20).bytes(), 8 << 20);
}

fn auth_remote_with_address(
    addr: &str,
    root: &str,
    documents: bool,
    replies: Vec<(&'static str, &'static str, String)>,
    clients: usize,
) -> (std::sync::Arc<Remote>, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = format!("http://{}/drive/v3", listener.local_addr().unwrap());
    let worker = thread::spawn(move || {
        let mut stage_name = String::new();
        let mut copy_names = Vec::new();
        for (expected, expected_token, reply) in replies {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = std::io::BufReader::new(&stream);
            let mut req_line = String::new();
            reader.read_line(&mut req_line).unwrap();
            assert!(
                req_line.contains(expected),
                "{req_line} should contain {expected}"
            );
            let mut size = 0usize;
            let mut auth = String::new();
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                let lower = line.trim().to_ascii_lowercase();
                if let Some(n) = lower.strip_prefix("content-length: ") {
                    size = n.parse().unwrap();
                }
                if let Some(v) = lower.strip_prefix("authorization: ") {
                    auth = v.to_owned();
                }
            }
            assert_eq!(
                auth,
                format!("bearer {expected_token}"),
                "token mismatch for {expected}"
            );
            let mut body = vec![0; size];
            reader.read_exact(&mut body).unwrap();
            if expected.contains("/copy?")
                && !body.is_empty()
                && let Ok(req) = serde_json::from_slice::<serde_json::Value>(&body)
                && let Some(name) = req["name"].as_str()
            {
                stage_name = name.to_owned();
                copy_names.push(stage_name.clone());
            }
            let reply = reply.replace("__TEMP__", &stage_name);
            let (status, payload) = match reply.as_str() {
                "unauthorized" => ("401 Unauthorized", "{}".to_owned()),
                "missing" => ("404 Not Found", "{}".to_owned()),
                "unavailable" => ("503 Service Unavailable", "{}".to_owned()),
                "renewed" => ("412 Precondition Failed", "{}".to_owned()),
                _ => ("200 OK", reply),
            };
            let extra_headers = if matches!(
                expected,
                "GET /drive/v3/files/marker?" | "GET /drive/v3/files/copied?"
            ) {
                "ETag: \"marker-v1\"\r\n"
            } else {
                ""
            };
            let mut response = format!(
                "HTTP/1.1 {status}\r\n{extra_headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            )
            .into_bytes();
            response.extend(payload.into_bytes());
            stream.write_all(&response).unwrap();
        }
        copy_names
    });
    let remote = std::sync::Arc::new(Remote::new(parse(addr).unwrap()));
    let grant = std::sync::Arc::new(Mutex::new(Grant::dummy_for_test("fresh")));
    *remote.drive_auth.write_ok() = Some(DriveAuth::Google {
        grant,
        token: "stale".into(),
        header: bearer_header("stale").unwrap(),
        checked: std::time::Instant::now(),
        checked_wall: SystemTime::now(),
    });
    for _ in 0..clients {
        let http = ureq::Agent::config_builder()
            .proxy(None)
            .timeout_global(Some(Duration::from_secs(5)))
            .build()
            .new_agent();
        remote.idle.lock_ok().push((
            Client::Drive(Drive {
                http,
                auth: bearer_header("stale").unwrap(),
                root: root.into(),
                drive_id: None,
                api: api.clone(),
                direct: false,
                documents,
                targets: None,
                stages: Default::default(),
                folders: Default::default(),
            }),
            std::time::Instant::now(),
        ));
    }
    (remote, worker)
}

fn auth_remote(
    replies: Vec<(&'static str, &'static str, String)>,
    clients: usize,
) -> (std::sync::Arc<Remote>, thread::JoinHandle<Vec<String>>) {
    auth_remote_with_address("auth@example.org", "root", false, replies, clients)
}

pub(in crate::engine) fn workspace_auth_server(
    replies: Vec<(&'static str, &'static str, String)>,
    clients: usize,
) -> (std::sync::Arc<Remote>, thread::JoinHandle<Vec<String>>) {
    auth_remote_with_address(
        "user@example.org:team|documents",
        "team",
        true,
        replies,
        clients,
    )
}

#[test]
fn drive_read_stream_retries_401_and_outer_with_client_skips_already_refreshed_error() {
    // 1. Remote::download (via read_stream_with_progress) refreshes & retries 401 on Drive open().
    let (remote, worker) = auth_remote(
        vec![
            ("GET /drive/v3/files?", "stale", "unauthorized".into()),
            ("GET /drive/v3/files?", "fresh", page().to_string()),
            ("GET /drive/v3/files/file_1?", "fresh", "hello".into()),
        ],
        2,
    );
    let mut out = Vec::new();
    let digest = remote
        .download(Path::new("hello.txt"), &mut out, 5, &Progress::default())
        .unwrap();
    assert_eq!(out, b"hello");
    assert_eq!(digest, transfer::digest(b"hello"));
    worker.join().unwrap();

    // 2. An outer Drive Remote::with_client must NOT refresh its own auth when the inner
    // closure already returned an inner Remote's DriveAuthRefreshed(401) error.
    let (outer, outer_worker) = auth_remote(vec![], 1);
    let inner_err = anyhow::Error::new(retry::DriveAuthRefreshed(
        ureq::Error::StatusCode(401).into(),
    ));
    let err = outer.with::<()>(|_| Err(inner_err)).unwrap_err();
    assert!(retry::is_drive_auth_refreshed(&err));
    // Verify it was NOT double-wrapped and outer auth stayed on "stale".
    let refreshed_count = err
        .chain()
        .filter(|c| c.is::<retry::DriveAuthRefreshed>())
        .count();
    assert_eq!(refreshed_count, 1);
    assert!(matches!(
        outer.drive_auth.read_ok().as_ref(),
        Some(DriveAuth::Google { token, .. }) if token == "stale"
    ));
    outer_worker.join().unwrap();
}

#[test]
fn drive_lease_drop_retries_401_on_folder_without_retrying_marker() {
    let lock_path = format!("/{}", lease::LOCK);
    let marker_path = format!("{lock_path}/beat");
    let page_of =
        |files: serde_json::Value| json!({"incompleteSearch": false, "files": files}).to_string();
    let owner = || page_of(json!([{"id": "owner", "name": lease::LOCK, "mimeType": FOLDER}]));
    let child = || page_of(json!([{"id": "child", "name": "beat", "mimeType": FOLDER}]));
    let empty = || page_of(json!([]));
    let (remote, worker) = auth_remote(
        vec![
            // Step 1 (stale): remove marker succeeds.
            ("GET /drive/v3/files?", "stale", owner()),
            ("GET /drive/v3/files?", "stale", child()),
            ("GET /drive/v3/files?", "stale", empty()),
            ("PATCH /drive/v3/files/child?", "stale", "{}".into()),
            // Step 2 attempt 1 (stale): removing lock folder hits 401.
            ("GET /drive/v3/files?", "stale", "unauthorized".into()),
            // Step 2 retry (fresh): ONLY removes lock folder (never retries marker!).
            ("GET /drive/v3/files?", "fresh", owner()),
            ("GET /drive/v3/files?", "fresh", empty()),
            ("PATCH /drive/v3/files/owner?", "fresh", "{}".into()),
        ],
        2,
    );
    {
        let mut stages = remote.drive_stages.lock_ok();
        stages.insert(
            lock_path.clone(),
            Stage {
                id: "owner".into(),
                document_version: None,
            },
        );
        stages.insert(
            marker_path,
            Stage {
                id: "child".into(),
                document_version: None,
            },
        );
    }
    *remote.lease.write_ok() = Some("beat".into());
    let p = Progress::default();
    let lease = lease::Lease::from_held_for_test(std::sync::Arc::clone(&remote), &p);
    drop(lease);
    assert!(remote.drive_stages.lock_ok().is_empty());
    worker.join().unwrap();
}

#[test]
fn drive_stale_lock_takeover_retries_once_on_401() {
    let lock_path = format!("/{}", lease::LOCK);
    let old_beat = "sfs-drive-heartbeat-v2-00112233445566778899aabbccddeeff";
    let page_of =
        |files: serde_json::Value| json!({"incompleteSearch": false, "files": files}).to_string();
    let owner = || page_of(json!([{"id": "owner", "name": lease::LOCK, "mimeType": FOLDER}]));
    let old_list = || page_of(json!([{"id": "marker", "name": old_beat, "mimeType": FOLDER}]));
    let empty = || page_of(json!([]));
    let marker_obj = json!({
        "id": "marker",
        "name": old_beat,
        "mimeType": FOLDER,
        "parents": ["owner"],
        "trashed": false
    })
    .to_string();
    let (remote, worker) = auth_remote(
        vec![
            // Iter 1 (stale): mkdir sees existing lock, stat_fresh, list -> observes old_beat.
            ("GET /drive/v3/files?", "stale", owner()),
            ("GET /drive/v3/files?", "stale", owner()),
            ("GET /drive/v3/files?", "stale", owner()),
            ("GET /drive/v3/files?", "stale", old_list()),
            // Iter 2 (stale): mkdir sees existing lock, stat_fresh, list -> unchanged >= stale.
            ("GET /drive/v3/files?", "stale", owner()),
            ("GET /drive/v3/files?", "stale", owner()),
            ("GET /drive/v3/files?", "stale", owner()),
            ("GET /drive/v3/files?", "stale", old_list()),
            // Takeover attempt 1 (stale): retire_heartbeat hits 401 before marker_removed.
            ("GET /drive/v3/files?", "stale", "unauthorized".into()),
            // Takeover retry (fresh): retire_heartbeat + rmdir(LOCK) succeed.
            ("GET /drive/v3/files?", "fresh", owner()),
            ("GET /drive/v3/files?", "fresh", old_list()),
            ("GET /drive/v3/files/marker?", "fresh", marker_obj),
            ("GET /drive/v3/files?", "fresh", empty()),
            (
                "PATCH /drive/v3/files/marker?",
                "fresh",
                json!({"id": "marker", "trashed": true}).to_string(),
            ),
            ("GET /drive/v3/files?", "fresh", owner()),
            ("GET /drive/v3/files?", "fresh", empty()),
            ("PATCH /drive/v3/files/owner?", "fresh", "{}".into()),
            // Iter 3 (fresh): mkdir acquires new lock!
            ("GET /drive/v3/files?", "fresh", empty()),
            (
                "POST /drive/v3/files?",
                "fresh",
                json!({"id": "ours", "parents": ["real_root"]}).to_string(),
            ),
            (
                "GET /drive/v3/files?",
                "fresh",
                page_of(json!([{"id": "ours", "name": lease::LOCK, "mimeType": FOLDER}])),
            ),
        ],
        4,
    );
    let p = Progress::default();
    lease::acquire_with_timing(
        &remote,
        &lock_path,
        &p,
        Duration::from_millis(1),
        Duration::from_millis(1),
    )
    .unwrap();
    worker.join().unwrap();
}

#[test]
fn drive_restore_empty_dir_retries_401_only_before_post_receipt() {
    let page_of =
        |files: serde_json::Value| json!({"incompleteSearch": false, "files": files}).to_string();
    let created = || page_of(json!([{"id": "new_dir", "name": "empty", "mimeType": FOLDER}]));
    let empty = || page_of(json!([]));

    // Case 1: 401 before POST receipt -> refreshes token and retries mkdir_with_receipt once.
    let (remote, worker) = auth_remote(
        vec![
            // validate(empty, None)
            ("GET /drive/v3/files?", "stale", empty()),
            // mkdir_with_receipt attempt 1 -> 401 before POST
            ("GET /drive/v3/files?", "stale", "unauthorized".into()),
            // mkdir_with_receipt retry -> destination + POST + verify children
            ("GET /drive/v3/files?", "fresh", empty()),
            (
                "POST /drive/v3/files?",
                "fresh",
                json!({"id": "new_dir"}).to_string(),
            ),
            ("GET /drive/v3/files?", "fresh", created()),
            // verify_created(empty, Some("new_dir")) -> directory_uncached
            ("GET /drive/v3/files?", "fresh", created()),
            // list(empty) -> directory_with_origin (from cache -> children empty -> live recheck)
            ("GET /drive/v3/files?", "fresh", created()),
            ("GET /drive/v3/files?", "fresh", empty()),
        ],
        2,
    );
    remote.lock_disabled.store(true, Relaxed);
    remote
        .restore_empty_dir(Path::new("empty"), &Progress::default())
        .unwrap();
    worker.join().unwrap();

    // Case 2: 401 AFTER POST receipt (during follow-up children check) -> must NOT retry POST.
    let (remote2, worker2) = auth_remote(
        vec![
            // validate(empty, None)
            ("GET /drive/v3/files?", "stale", empty()),
            // destination check succeeds, POST returns receipt id="new_dir", follow-up children hits 401
            ("GET /drive/v3/files?", "stale", empty()),
            (
                "POST /drive/v3/files?",
                "stale",
                json!({"id": "new_dir"}).to_string(),
            ),
            ("GET /drive/v3/files?", "stale", "unauthorized".into()),
        ],
        2,
    );
    remote2.lock_disabled.store(true, Relaxed);
    let err = remote2
        .restore_empty_dir(Path::new("empty"), &Progress::default())
        .unwrap_err();
    assert!(retry::is_drive_auth_refreshed(&err), "{err:#}");
    worker2.join().unwrap();
}
