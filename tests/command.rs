use serde_json::Value;
use std::{fs, path::Path, process::Command};

fn run(home: &Path, logs: &Path, extra: &[&str]) -> (Value, bool) {
    let out = Command::new(env!("CARGO_BIN_EXE_shadowfilesync"))
        .env("SFS_DATA_DIR", home.join("data"))
        .arg(home.join("left"))
        .arg(home.join("right"))
        .args(["--json", "--log-dir"])
        .arg(logs)
        .args(extra)
        .output()
        .unwrap();
    let data = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|err| panic!("{err} stderr: {}", String::from_utf8_lossy(&out.stderr)));
    (data, out.status.success())
}
#[test]
fn machine_readable_report_matches_file_and_conflicts_stop_writes() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let logs = home.join("logs");
    let left = home.join("left");
    let right = home.join("right");
    fs::create_dir(&logs).unwrap();
    fs::create_dir(&left).unwrap();
    fs::write(left.join("notes"), "text").unwrap();
    fs::create_dir(left.join(".cache")).unwrap();
    let (report, ok) = run(&home, &logs, &["--show-excluded", "--mode", "mirror"]);
    assert!(ok);
    assert_eq!(report["syncResult"], "success");
    assert_eq!(report["excluded"][0]["path"], ".cache");
    assert_eq!(report["processedItems"], 0);
    assert_eq!(report["totalItems"], 1);
    assert!(!right.exists());
    assert_eq!(
        report,
        serde_json::from_slice::<Value>(&fs::read(report["logFile"].as_str().unwrap()).unwrap())
            .unwrap()
    );
    let (report, ok) = run(&home, &logs, &["--apply", "--mode", "mirror", "--verify"]);
    assert!(ok);
    assert_eq!(report["processedItems"], 1);
    assert_eq!(report["processedBytes"], 4);
    assert_eq!(report["verifiedBytes"], 4);
    fs::write(right.join("notes"), "edit").unwrap();
    let (report, ok) = run(&home, &logs, &["--apply", "--compare", "content"]);
    assert!(!ok);
    assert_eq!(report["syncResult"], "error");
    assert_eq!(report["conflicts"], 1);
    assert_eq!(fs::read(right.join("notes")).unwrap(), b"edit");
    assert_eq!(fs::read_dir(&logs).unwrap().count(), 3);
    let (report, ok) = run(&home, &right, &["--apply", "--mode", "mirror"]);
    assert!(!ok);
    assert!(report["logFile"].is_null());
    assert_eq!(fs::read(right.join("notes")).unwrap(), b"edit");
}

#[test]
fn cache_tag_cli_flags_protect_root_and_report_why() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let logs = home.join("logs");
    let left = home.join("left");
    fs::create_dir(&logs).unwrap();
    fs::create_dir(&left).unwrap();
    fs::write(
        left.join("CACHEDIR.TAG"),
        b"Signature: 8a477f597d28d172789f06886806bc55\n",
    )
    .unwrap();
    let (normal, ok) = run(&home, &logs, &["--mode", "mirror"]);
    assert!(ok && normal["totalItems"] == 1);
    let (preset, ok) = run(&home, &logs, &["--mode", "mirror", "--exclude-caches"]);
    assert!(ok && preset["totalItems"] == 1);
    for flag in ["--exclude-cache-tag", "--exclude-cachedir-tag"] {
        let (report, ok) = run(
            &home,
            &logs,
            &["--mode", "mirror", "--apply", "--show-excluded", flag],
        );
        assert!(ok, "{report}");
        assert_eq!(report["excluded"][0]["path"], ".");
        assert!(
            report["excluded"][0]["reason"]
                .as_str()
                .unwrap()
                .contains("CACHEDIR.TAG")
        );
        assert_eq!(report["totalItems"], 0);
        assert!(!home.join("right").exists());
    }
}

#[test]
fn repeatable_include_and_exclude_respect_both_sides_of_a_mirror() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let logs = home.join("logs");
    let left = home.join("left");
    let right = home.join("right");
    for dir in [&logs, &left, &right] {
        fs::create_dir(dir).unwrap();
    }
    for file in ["a.md", "b.txt", "c.tmp", "private.md"] {
        fs::write(left.join(file), "left").unwrap();
    }
    fs::write(right.join("keep.tmp"), "right").unwrap();
    let (report, ok) = run(
        &home,
        &logs,
        &[
            "--apply",
            "--mode",
            "mirror",
            "--include",
            "*.md",
            "--include",
            "*.txt",
            "--exclude",
            "private.*",
        ],
    );
    assert!(ok);
    assert_eq!(report["processedItems"], 2);
    assert_eq!(fs::read(right.join("keep.tmp")).unwrap(), b"right");
    assert!(!right.join("private.md").exists());
    assert!(!right.join("c.tmp").exists());
}

fn isolated(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_shadowfilesync"));
    command
        .current_dir(home)
        .env("SFS_DATA_DIR", home.join("data"));
    command
}

#[test]
fn legacy_directory_pairs_can_replace_paths_but_never_bypass_edit_mode() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    for name in ["original", "input a", "input b"] {
        fs::create_dir(home.join(name)).unwrap();
        fs::write(home.join(name).join("data"), name).unwrap();
    }
    let original = isolated(&home)
        .args([
            "original",
            "old-target",
            "--mode",
            "mirror",
            "--deletion",
            "permanent",
            "--export-ffs",
            "task.ffs_batch",
        ])
        .output()
        .unwrap();
    assert!(original.status.success(), "{:?}", original);
    let task = fs::read(home.join("task.ffs_batch")).unwrap();
    let pairs = [
        "task.ffs_batch",
        "-DirPair",
        "input a",
        "new A",
        "-DIRPAIR",
        "input b",
        "new B",
    ];
    for switch in ["-Edit", "-edit"] {
        let result = isolated(&home)
            .args(pairs)
            .args([switch, "--apply"])
            .output()
            .unwrap();
        assert!(!result.status.success());
    }
    let preview = isolated(&home).args(pairs).arg("--json").output().unwrap();
    assert!(preview.status.success(), "{preview:?}");
    let report: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(report["pairs"].as_array().unwrap().len(), 2);
    assert_eq!(report["totalItems"], 2);
    assert!(!home.join("new A").exists());
    let result = isolated(&home)
        .args(pairs)
        .args(["--json", "--apply"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(!home.join("old-target").exists());
    assert_eq!(fs::read(home.join("new A/data")).unwrap(), b"input a");
    assert_eq!(fs::read(home.join("new B/data")).unwrap(), b"input b");
    assert_eq!(fs::read(home.join("task.ffs_batch")).unwrap(), task);
}

#[test]
fn multiple_jobs_preserve_execution_order_and_validate_all_configs_first() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    fs::create_dir(home.join("a")).unwrap();
    fs::write(home.join("a/first"), "chain").unwrap();
    for (name, left, right) in [("one", "a", "b"), ("two", "b", "c")] {
        let job = serde_json::json!({"name":name,"mode":"mirror",
            "pairs":[{"left":home.join(left),"right":home.join(right)}]});
        fs::write(home.join(format!("{name}.json")), job.to_string()).unwrap();
    }
    let csv = isolated(&home)
        .args(["one.json", "two.json", "--export-csv", "out.csv", "--apply"])
        .output()
        .unwrap();
    assert!(!csv.status.success());
    assert!(!home.join("out.csv").exists());
    assert!(!home.join("b").exists());
    let result = isolated(&home)
        .args(["one.json", "absent.json", "--apply"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(!home.join("b").exists());
    let result = isolated(&home)
        .args(["one.json", "two.json", "--apply", "--json"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let lines: Vec<Value> = String::from_utf8(result.stdout)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["job"], "one");
    assert_eq!(lines[1]["job"], "two");
    assert_eq!(fs::read(home.join("c/first")).unwrap(), b"chain");
    let result = isolated(&home)
        .args(["--job", "one.json", "--job", "two.json", "--json"])
        .output()
        .unwrap();
    assert!(result.status.success());
    assert_eq!(String::from_utf8(result.stdout).unwrap().lines().count(), 2);
    let result = isolated(&home)
        .args(["one.json", "two.json", "-DirPair", "a", "d", "--apply"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(!home.join("d").exists());
}

#[test]
fn detailed_status_reflects_commits_on_partial_failure_and_blocked_runs() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let logs = home.join("logs");
    let left = home.join("left");
    let right = home.join("right");
    fs::create_dir(&logs).unwrap();
    fs::create_dir(&left).unwrap();
    let occupied = right.join(".shadowfilesync/versions/latest");
    fs::create_dir_all(&occupied).unwrap();
    fs::write(left.join("a"), "first").unwrap();
    fs::write(left.join("z"), "modified").unwrap();
    fs::write(right.join("z"), "old").unwrap();
    fs::write(occupied.join("z"), "foreign").unwrap();
    let (preview, ok) = run(&home, &logs, &["--details", "--mode", "mirror"]);
    assert!(ok);
    let saved = fs::read(preview["logFile"].as_str().unwrap()).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&saved).unwrap(), preview);
    assert_eq!(
        preview["items"][0]["followedPaths"],
        serde_json::json!([null, null])
    );
    assert_eq!(preview["items"][0]["status"], "planned");
    assert_eq!(preview["items"][0]["difference"], "onlyLeft");
    assert_eq!(preview["items"][0]["left"]["path"], "a");
    assert!(preview["items"][0]["right"].is_null());
    let result = isolated(&home)
        .args([
            "left",
            "right",
            "--details",
            "--mode",
            "mirror",
            "--apply",
            "--workers",
            "1",
            "--version-style",
            "replace",
            "--log-dir",
            "logs",
        ])
        .output()
        .unwrap();
    assert!(!result.status.success());
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["items"][0]["status"], "completed", "{report}");
    assert_eq!(report["items"][1]["status"], "notCompleted");
    assert_eq!(report["processedItems"], 1);
    assert_eq!(fs::read(right.join("a")).unwrap(), b"first");
    assert_eq!(fs::read(right.join("z")).unwrap(), b"old");
    assert_eq!(fs::read(occupied.join("z")).unwrap(), b"foreign");
    fs::write(left.join("b"), "blocked").unwrap();
    let (blocked, ok) = run(
        &home,
        &logs,
        &["--details", "--apply", "--compare", "content"],
    );
    assert!(!ok);
    assert_eq!(blocked["items"][0]["status"], "notCompleted");
    assert_eq!(blocked["items"][1]["status"], "conflict");
    assert!(!right.join("b").exists());
}

#[test]
fn alternate_global_settings_and_ffs_status_codes_only_run_explicit_jobs() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    fs::create_dir(home.join("a")).unwrap();
    fs::create_dir(home.join("b")).unwrap();
    fs::write(home.join("a/x"), "old").unwrap();
    let settings = r#"<FreeFileSync XmlType="GLOBAL"><FileTimeTolerance Seconds="9"/>
        <VerifyCopiedFiles Enabled="true"/><CopyFilePermissions Enabled="true"/>
        <Configurations><Item Config="missing.ffs_batch"/></Configurations></FreeFileSync>"#;
    fs::write(home.join("GlobalSettings.xml"), settings).unwrap();
    fs::write(home.join("job.ffs_batch"), r#"<FreeFileSync XmlType="BATCH"><Compare><Variant>Content</Variant></Compare>
        <Synchronize><Variant>Mirror</Variant><DeletionPolicy>Permanent</DeletionPolicy></Synchronize>
        <FolderPairs><Pair><Left>a</Left><Right>b</Right></Pair></FolderPairs><Errors Ignore="true"/></FreeFileSync>"#).unwrap();
    let run = |args: &[&str]| {
        isolated(&home)
            .args(args)
            .args(["--ffs-exit-codes", "--json"])
            .output()
            .unwrap()
    };
    let blocked = run(&["GlobalSettings.xml", "--apply"]);
    assert_eq!(blocked.status.code(), Some(2));
    assert!(!home.join("b/x").exists());
    let result = run(&["job.ffs_batch", "GlobalSettings.xml", "--apply"]);
    assert_eq!(result.status.code(), Some(0), "{result:?}");
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["timeToleranceSec"], 9);
    assert_eq!(report["copyPermissions"], true);
    assert_eq!(report["copyXattrs"], false);
    assert_eq!(report["pairs"][0]["exactContent"], true);
    assert_eq!(report["continueOnError"], true);
    assert_eq!(report["skipConflicts"], true);
    assert_eq!(report["verifiedBytes"], 3);
    fs::write(home.join("b/x"), "new").unwrap();
    let preview = run(&[
        "a",
        "b",
        "--global-settings",
        "GlobalSettings.xml",
        "--copy-permissions",
        "false",
        "--compare",
        "content",
    ]);
    assert_eq!(preview.status.code(), Some(1), "{preview:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&preview.stdout).unwrap()["copyPermissions"],
        false
    );
    let conflict = run(&["a", "b", "--compare", "content", "--apply"]);
    assert_eq!(conflict.status.code(), Some(2));
    assert_eq!(fs::read(home.join("a/x")).unwrap(), b"old");
    assert_eq!(
        fs::read_to_string(home.join("GlobalSettings.xml")).unwrap(),
        settings
    );
}

#[test]
fn combined_ffs_jobs_keep_opposite_mirrors_and_intersected_filters() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    for name in ["a", "b", "c", "d"] {
        fs::create_dir(home.join(name)).unwrap();
    }
    for name in [
        "a/report.txt",
        "a/test.txt",
        "a/report.log",
        "b/keep.txt",
        "b/report.bak",
        "d/next.log",
        "c/keep.txt",
    ] {
        fs::write(home.join(name), name).unwrap();
    }
    let first = r#"<FreeFileSync XmlType="BATCH" XmlFormat="23"><Notes>First</Notes>
        <Compare><Variant>Content</Variant><Symlinks>Direct</Symlinks></Compare>
        <Synchronize><Variant>Mirror</Variant><DeletionPolicy>Permanent</DeletionPolicy></Synchronize>
        <Filter><Include><Item>*.txt</Item></Include></Filter>
        <FolderPairs><Pair><Left>a</Left><Right>b</Right><Filter><Include><Item>r*</Item></Include></Filter></Pair></FolderPairs>
        <Errors Ignore="true" Retry="2" Delay="0"/></FreeFileSync>"#;
    let second = r#"<FreeFileSync XmlType="GUI" XmlFormat="23"><Notes>Second</Notes>
        <Compare><Variant>Size</Variant></Compare><Synchronize>
        <Differences LeftOnly="left" RightOnly="left" LeftNewer="left" RightNewer="left"/>
        <DeletionPolicy>RecycleBin</DeletionPolicy></Synchronize>
        <Filter><Include><Item>*.log</Item></Include></Filter>
        <FolderPairs><Pair><Left>c</Left><Right>d</Right></Pair></FolderPairs></FreeFileSync>"#;
    let write = |first: &str| fs::write(home.join("one.ffs_batch"), first).unwrap();
    write(&first.replace("r*", "*/r?*/"));
    fs::write(home.join("two.ffs_gui"), second).unwrap();
    let run = |args: &[&str]| {
        isolated(&home)
            .args(["one.ffs_batch", "two.ffs_gui", "--merge"])
            .args(args)
            .output()
            .unwrap()
    };
    let nested = run(&["--export-ffs", "nested.ffs_batch"]);
    assert!(nested.status.success(), "{nested:?}");
    fs::create_dir_all(home.join("a/dir/reports")).unwrap();
    fs::write(home.join("a/dir/reports/item.txt"), "ok").unwrap();
    let preview = isolated(&home)
        .args(["nested.ffs_batch", "--details"])
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(report["totalItems"], 2, "{report}");
    assert_eq!(
        Path::new(report["items"][0]["left"]["path"].as_str().unwrap()),
        Path::new("dir/reports/item.txt")
    );
    fs::remove_dir_all(home.join("a/dir")).unwrap();
    write(
        &first
            .replace("*.txt", &"*a".repeat(40))
            .replace("r*", &"*b".repeat(40)),
    );
    let denied = run(&["--export-ffs", "lossy.ffs_batch"]);
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("多层过滤"));
    assert!(!home.join("lossy.ffs_batch").exists());
    write(first);
    let exported = run(&["--export-ffs", "scoped.ffs_batch"]);
    assert!(exported.status.success(), "{exported:?}");
    let xml = fs::read_to_string(home.join("scoped.ffs_batch")).unwrap();
    assert!(xml.contains("<Item>r*.txt</Item>"));
    let result = run(&["--apply", "--json"]);
    assert!(result.status.success(), "{result:?}");
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["pairs"].as_array().unwrap().len(), 2);
    assert_eq!(report["processedItems"], 2);
    assert_eq!(report["continueOnError"], false);
    for file in ["b/keep.txt", "b/report.bak", "c/keep.txt"] {
        assert_eq!(fs::read(home.join(file)).unwrap(), file.as_bytes());
    }
    assert_eq!(
        fs::read(home.join("b/report.txt")).unwrap(),
        b"a/report.txt"
    );
    assert_eq!(fs::read(home.join("c/next.log")).unwrap(), b"d/next.log");
    assert!(!home.join("b/test.txt").exists());
    assert!(!home.join("b/report.log").exists());
    assert_eq!(
        fs::read_to_string(home.join("one.ffs_batch")).unwrap(),
        first
    );
    assert_eq!(
        fs::read_to_string(home.join("two.ffs_gui")).unwrap(),
        second
    );
    write(&first.replace("r*", "*"));
    let result = run(&["--export-ffs", "both.ffs_gui"]);
    assert!(result.status.success(), "{result:?}");
    let xml = fs::read_to_string(home.join("both.ffs_gui")).unwrap();
    assert!(xml.contains("<Notes>First\n\nSecond</Notes>"));
    let reread = isolated(&home)
        .args(["both.ffs_gui", "--json"])
        .output()
        .unwrap();
    assert!(reread.status.success(), "{reread:?}");
    let report: Value = serde_json::from_slice(&reread.stdout).unwrap();
    assert_eq!(report["totalItems"], 2); // copy test.txt, remove keep.txt only on b
}

#[test]
fn migrated_reports_require_opt_in_and_preserve_literal_filenames() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    for name in ["a", "b", "reports", "global"] {
        fs::create_dir(home.join(name)).unwrap();
    }
    for name in ["error", "success", "1 & 2"] {
        fs::write(home.join("a").join(name), name).unwrap();
    }
    fs::write(home.join("task.ffs_batch"),r#"<FreeFileSync XmlType="BATCH"><Compare><Variant>Size</Variant></Compare>
        <Synchronize><Variant>Mirror</Variant><DeletionPolicy>Permanent</DeletionPolicy></Synchronize>
        <FolderPairs><Pair><Left>a</Left><Right>b</Right></Pair></FolderPairs><LogFolder>reports</LogFolder></FreeFileSync>"#).unwrap();
    fs::write(home.join("prefs.xml"),r#"<FreeFileSync XmlType="GLOBAL"><LogFiles MaxAge="7" Format="Text"/><LogFolder>global</LogFolder></FreeFileSync>"#).unwrap();
    let run = |flags: &[&str]| {
        let result = isolated(&home)
            .args(["task.ffs_batch", "prefs.xml", "--details"])
            .args(flags)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        serde_json::from_slice::<Value>(&result.stdout).unwrap()
    };
    assert!(run(&[])["logFile"].is_null());
    assert_eq!(fs::read_dir(home.join("reports")).unwrap().count(), 0);
    let text = run(&["--task-log"]);
    let path = Path::new(text["logFile"].as_str().unwrap());
    assert_eq!(path.extension().unwrap(), "txt");
    let text = fs::read_to_string(path).unwrap();
    assert!(
        text.contains("1 & 2")
            && text.contains("success")
            && text.contains("error")
            && text.contains("计划")
    );
    let html = run(&["--task-log", "--log-format", "html", "--apply"]);
    let html = fs::read_to_string(html["logFile"].as_str().unwrap()).unwrap();
    assert!(html.contains("1 &amp; 2") && html.contains("已完成 3 / 3 项"));
    assert_eq!(fs::read_dir(home.join("reports")).unwrap().count(), 2);
    assert_eq!(fs::read_dir(home.join("global")).unwrap().count(), 0);
    fs::write(home.join("a/new"), "new").unwrap();
    let blocked = isolated(&home)
        .args(["task.ffs_batch", "--log-dir", "b", "--apply", "--json"])
        .output()
        .unwrap();
    assert!(!blocked.status.success());
    assert!(!home.join("b/new").exists());
}

#[test]
fn single_folder_browsing_is_available_for_both_sides_and_never_enables_sync() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    fs::create_dir(home.join("only")).unwrap();
    fs::write(home.join("only/keep"), b"test").unwrap();
    for (paths, side) in [(&["only"][..], 0), (&["", "only"][..], 1)] {
        let run = |extra: &[&str]| {
            isolated(home)
                .args(paths)
                .args([
                    "--details",
                    "--ffs-exit-codes",
                    "--mode",
                    "mirror",
                    "--deletion",
                    "permanent",
                ])
                .args(extra)
                .output()
                .unwrap()
        };
        let check = run(&[]);
        assert_eq!(check.status.code(), Some(1), "{check:?}");
        let report: Value = serde_json::from_slice(&check.stdout).unwrap();
        assert_eq!(report["browseOnly"], true);
        assert_eq!(report["comparedItems"], 1);
        assert_eq!(report["totalItems"], 0);
        assert_eq!(report["plannedDeletes"], 0);
        assert!(report["pairs"][0]["roots"][1 - side].is_null());
        assert_eq!(report["foldersToCreate"], serde_json::json!([]));
        assert_eq!(report["items"][0][["left", "right"][side]]["path"], "keep");
        let attempt = run(&["--apply"]);
        assert_eq!(attempt.status.code(), Some(2), "{attempt:?}");
        assert_eq!(fs::read(home.join("only/keep")).unwrap(), b"test");
        assert_eq!(fs::read_dir(home.join("only")).unwrap().count(), 1);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn post_command_is_explicit_conditional_and_does_not_pollute_json() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for name in ["left", "right", "logs"] {
        fs::create_dir(root.join(name)).unwrap();
    }
    fs::write(root.join("left/new"), "first").unwrap();
    let script = root.join("capture result.py");
    fs::write(
        &script,
        r#"import os,sys,pathlib
print("must not reach report")
pathlib.Path(sys.argv[1]).write_text(os.environ["SFS_SYNC_RESULT"])"#,
    )
    .unwrap();
    let result = root.join("result");
    let cmd = format!(r#"python3 "{}" "{}""#, script.display(), result.display());
    let invoke = |when: &str| {
        run(
            root,
            &root.join("logs"),
            &[
                "--apply",
                "--post-command",
                &cmd,
                "--post-when",
                when,
                "--background-priority",
                "true",
            ],
        )
    };
    // FreeFileSync and ShadowFileSync both detach after 100 ms. Python
    // startup can outlast that window, especially during a parallel build.
    let expect_result = |expected: &str| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let output = fs::read_to_string(&result);
            if output.as_deref().is_ok_and(|text| text == expected) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "expected {expected}, got {output:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };
    let (report, ok) = invoke("errors");
    assert!(ok && !result.exists());
    assert_eq!(report["backgroundPriority"], true);
    assert!(invoke("success").1);
    expect_result("success");
    fs::write(root.join("left/new"), "different").unwrap();
    fs::write(root.join("right/new"), "third").unwrap();
    let (_, ok) = invoke("errors");
    assert!(!ok);
    expect_result("error");
    let (report, ok) = run(
        root,
        &root.join("logs"),
        &["--apply", "--post-command", "false"],
    );
    assert!(!ok && report["error"].as_str().unwrap().contains("同步后命令"));
}

#[cfg(unix)]
#[test]
fn partial_scan_reports_errors_in_preview_and_prevents_mirror_purges() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let logs = home.join("logs");
    let left = home.join("left");
    let right = home.join("right");
    let denied = left.join("blocked");
    fs::create_dir_all(&denied).unwrap();
    fs::create_dir_all(right.join("blocked")).unwrap();
    fs::create_dir(&logs).unwrap();
    fs::write(left.join("allowed"), "ok").unwrap();
    fs::write(right.join("blocked/keep"), "original").unwrap();
    fs::write(right.join("obsolete"), "keep too").unwrap();
    fs::set_permissions(&denied, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&denied).is_ok() {
        return;
    }
    for apply in [false, true] {
        let mut args = vec![
            "--continue-on-error",
            "true",
            "--mode",
            "mirror",
            "--details",
        ];
        if apply {
            args.push("--apply");
        }
        let (report, ok) = run(&home, &logs, &args);
        assert!(!ok);
        assert_eq!(report["syncResult"], "error");
        assert_eq!(report["fileErrors"][0]["path"], "blocked");
        assert_eq!(right.join("allowed").exists(), apply);
        assert_eq!(fs::read(right.join("blocked/keep")).unwrap(), b"original");
        assert!(right.join("obsolete").exists());
    }
    fs::set_permissions(&denied, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn portable_profiles_do_not_share_the_application_lock() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    for dir in ["left", "right", "data"] {
        fs::create_dir(home.join(dir)).unwrap();
    }
    fs::write(home.join("left/file"), "profile").unwrap();
    let lock = fs::File::create(home.join("data/sync.lock")).unwrap();
    lock.try_lock().unwrap();
    let apply = |profile: &Path| {
        isolated(&home)
            .env("SFS_DATA_DIR", profile)
            .args(["left", "right", "--mode", "mirror", "--apply", "--json"])
            .output()
            .unwrap()
    };
    let invalid = apply(Path::new("relative"));
    assert!(!invalid.status.success());
    let blocked = apply(&home.join("data"));
    assert!(!blocked.status.success());
    assert!(!home.join("right/file").exists());
    let other = home.join("other");
    let success = apply(&other);
    assert!(success.status.success(), "{success:?}");
    assert!(other.join("sync.lock").exists());
    assert_eq!(fs::read(home.join("right/file")).unwrap(), b"profile");
}

#[test]
fn ignored_conflict_warning_keeps_the_conflict_and_commits_only_other_changes() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    for name in ["left", "right"] {
        fs::create_dir(home.join(name)).unwrap();
        fs::write(home.join(name).join("both"), name).unwrap();
    }
    fs::write(home.join("left/only"), "copy").unwrap();
    let global = r#"<FreeFileSync XmlType="GLOBAL"><OptionalDialogs>
        <WarnUnresolvedConflicts Show="false"/>
        </OptionalDialogs></FreeFileSync>"#;
    fs::write(home.join("GlobalSettings.xml"), global).unwrap();
    let run = |args: &[&str], code| {
        let result = isolated(&home)
            .args([
                "left",
                "right",
                "--compare",
                "content",
                "--ffs-exit-codes",
                "--details",
                "--apply",
            ])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(code), "{result:?}");
        serde_json::from_slice::<Value>(&result.stdout).unwrap()
    };
    let strict = run(
        &[
            "--global-settings",
            "GlobalSettings.xml",
            "--skip-conflicts",
            "false",
        ],
        2,
    );
    assert_eq!(strict["skipConflicts"], false);
    assert!(!home.join("right/only").exists());
    let warning = run(&["--global-settings", "GlobalSettings.xml"], 1);
    assert_eq!(warning["syncResult"], "warning");
    assert_eq!(warning["warnings"], 1);
    assert_eq!(warning["errors"], 0);
    assert_eq!(warning["continueOnError"], false);
    assert_eq!(warning["items"][0]["status"], "conflict");
    assert_eq!(warning["items"][1]["status"], "completed");
    assert_eq!(fs::read(home.join("right/only")).unwrap(), b"copy");
    let again = run(&["--skip-conflicts", "true"], 1);
    assert_eq!(again["processedItems"], 0);
    assert_eq!(again["conflicts"], 1);
    for name in ["left", "right"] {
        assert_eq!(
            fs::read(home.join(name).join("both")).unwrap(),
            name.as_bytes()
        );
    }
}

#[test]
fn freefilesync_cli_masks_round_trip_and_narrow_existing_tasks() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    for dir in ["src/docs", "src/misc", "dst/docs"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    for name in [
        "src/docs/A.txt",
        "src/docs/B.png",
        "src/docs/C.tmp",
        "src/misc/D.txt",
    ] {
        fs::write(root.join(name), b"1234").unwrap();
    }
    fs::write(root.join("dst/docs/A.txt"), b"old target").unwrap();
    fs::write(root.join("dst/docs/keep.txt"), b"1234").unwrap();
    let args = [
        "src",
        "dst",
        "--mode",
        "mirror",
        "--compare",
        "size",
        "--deletion",
        "permanent",
        "--ffs-include",
        "*.txt:",
        "--ffs-include",
        "*.png:",
        "--ffs-exclude",
        "*/keep.txt",
        "--ffs-min-bytes",
        "3",
        "--ffs-max-bytes",
        "5",
        "--ffs-time-span",
        "7",
    ];
    let export = isolated(&root)
        .args(args)
        .args(["--export-ffs", "first.ffs_batch"])
        .output()
        .unwrap();
    assert!(export.status.success(), "{export:?}");
    let xml = fs::read_to_string(root.join("first.ffs_batch")).unwrap();
    assert!(xml.contains(r#"<TimeSpan Type="x-days">7</TimeSpan>"#));
    let rerun = isolated(&root)
        .args([
            "first.ffs_batch",
            "--ffs-include",
            "docs/*",
            "--ffs-exclude",
            "*.png",
            "--export-ffs",
            "second.ffs_batch",
        ])
        .output()
        .unwrap();
    assert!(rerun.status.success(), "{rerun:?}");
    let apply = isolated(&root)
        .args(["second.ffs_batch", "--apply", "--json"])
        .output()
        .unwrap();
    assert!(apply.status.success(), "{apply:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&apply.stdout).unwrap()["processedItems"],
        1
    );
    assert_eq!(fs::read(root.join("dst/docs/A.txt")).unwrap(), b"1234");
    assert!(root.join("dst/docs/keep.txt").is_file());
    for name in ["docs/B.png", "docs/C.tmp", "misc/D.txt"] {
        assert!(!root.join("dst").join(name).exists());
    }
    let bad = isolated(&root)
        .args(["src", "dst", "--ffs-include", " | ", "--apply"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
}

#[test]
fn significant_difference_preserves_both_roots_until_explicit_override() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    for dir in ["left", "right"] {
        fs::create_dir(root.join(dir)).unwrap();
        for i in 0..5 {
            fs::write(root.join(dir).join(format!("{dir}-{i}")), dir).unwrap();
        }
    }
    let export = isolated(&root)
        .args([
            "left",
            "right",
            "--mode",
            "mirror",
            "--deletion",
            "permanent",
            "--export-ffs",
            "sync.ffs_batch",
        ])
        .output()
        .unwrap();
    assert!(export.status.success(), "{export:?}");
    let check = |extra: &[&str], code| {
        let out = isolated(&root)
            .args(["sync.ffs_batch", "--details", "--ffs-exit-codes"])
            .args(extra)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        let data: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(data["differenceWarnings"].as_array().unwrap().len(), 1);
        assert_eq!(data["warnings"], 1);
        data
    };
    let preview = check(&[], 1);
    assert_eq!(preview["stopOnDifference"], true);
    assert_eq!(preview["plannedDeletes"], 5);
    let blocked = check(&["--apply"], 3);
    assert_eq!(blocked["syncResult"], "cancelled");
    assert_eq!(blocked["processedItems"], 0);
    assert!(blocked["error"].as_str().unwrap().contains("差异过大"));
    fs::write(root.join("GlobalSettings.xml"),r#"<FreeFileSync XmlType="GLOBAL"><OptionalDialogs><WarnSignificantDifference Show="false"/></OptionalDialogs></FreeFileSync>"#).unwrap();
    let global = ["--global-settings", "GlobalSettings.xml"];
    assert_eq!(check(&global, 1)["stopOnDifference"], false);
    check(
        &[
            global[0],
            global[1],
            "--apply",
            "--stop-on-difference",
            "true",
        ],
        3,
    );
    for i in 0..5 {
        assert_eq!(
            fs::read(root.join(format!("right/right-{i}"))).unwrap(),
            b"right"
        );
        assert!(!root.join(format!("right/left-{i}")).exists());
    }
    let done = check(&["--apply", "--stop-on-difference", "false"], 1);
    assert_eq!(done["processedItems"], 10);
    assert_eq!(done["syncResult"], "warning");
    for i in 0..5 {
        assert!(!root.join(format!("right/right-{i}")).exists());
        assert_eq!(
            fs::read(root.join(format!("right/left-{i}"))).unwrap(),
            b"left"
        );
    }
}

#[test]
fn csv_export_protects_inputs_and_accepts_relative_output() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    fs::create_dir(home.join("left")).unwrap();
    fs::write(home.join("left/input.csv"), "original").unwrap();
    let export = |path: &str| {
        isolated(&home)
            .args([
                "left",
                "right",
                "--mode",
                "mirror",
                "--dry-run",
                "--export-csv",
                path,
            ])
            .output()
            .unwrap()
    };
    for path in ["left/input.csv", "left/new.csv", "right"] {
        assert!(!export(path).status.success(), "{path}");
    }
    assert_eq!(fs::read(home.join("left/input.csv")).unwrap(), b"original");
    assert!(!home.join("left/new.csv").exists());
    assert!(!home.join("right").exists());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(home.join("left"), home.join("alias")).unwrap();
        assert!(!export("alias/input.csv").status.success());
    }
    let result = export("report.csv");
    assert!(result.status.success(), "{result:?}");
    assert!(
        fs::read_to_string(home.join("report.csv"))
            .unwrap()
            .contains("input.csv")
    );
}

#[test]
fn directories_with_task_extensions_are_valid_inputs() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    fs::create_dir(home.join("source.json")).unwrap();
    let result = isolated(&home)
        .args(["source.json", "destination", "--dry-run"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
}

#[test]
fn desktop_switches_reject_terminal_only_modes() {
    for flag in ["--dry-run", "--quiet", "--continue-jobs"] {
        for mode in ["--edit", "--send-to"] {
            let result = Command::new(env!("CARGO_BIN_EXE_shadowfilesync"))
                .args([mode, "missing-test-dir", flag])
                .output()
                .unwrap();
            assert_eq!(result.status.code(), Some(2), "{mode} {flag}: {result:?}");
        }
    }
}

#[test]
fn ignore_file_only_accepts_builtin_formats_before_any_mirror_changes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let left = root.join("left");
    let right = root.join("right");
    fs::create_dir(&left).unwrap();
    fs::create_dir(&right).unwrap();
    fs::write(right.join("keep.js"), "original").unwrap();
    fs::write(left.join(".eslintignore"), "*.JS\n").unwrap();
    for value in [
        "build.rules",
        "docker:build.rules",
        "git:.npmignore",
        "a.dockerignore",
        ".eslintignore",
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_shadowfilesync"))
            .env("SFS_DATA_DIR", root.join("data"))
            .arg(&left)
            .arg(&right)
            .args(["--apply", "--mode", "mirror", "--ignore-file", value])
            .output()
            .unwrap();
        assert_eq!(
            result.status.success(),
            value == ".eslintignore",
            "{value}: {result:?}"
        );
        assert_eq!(fs::read(right.join("keep.js")).unwrap(), b"original");
        assert_eq!(
            right.join(".eslintignore").exists(),
            value == ".eslintignore"
        );
    }
}

#[test]
fn unsupported_legacy_ignore_blocks_mirror_until_reviewed() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let left = root.join("left");
    let right = root.join("right");
    fs::create_dir(&left).unwrap();
    fs::create_dir(&right).unwrap();
    fs::write(right.join("protected"), "keep").unwrap();
    let path = root.join("job.json");
    let job = serde_json::json!({
        "name": "legacy",
        "pairs": [{"left": left, "right": right}],
        "filters": {"extra_names": "docker:build.rules"}
    });
    fs::write(&path, job.to_string()).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_shadowfilesync"))
        .env("SFS_DATA_DIR", root.join("data"))
        .arg(&path)
        .args(["--apply", "--mode", "mirror"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("docker:build.rules"),
        "{result:?}"
    );
    assert_eq!(fs::read(right.join("protected")).unwrap(), b"keep");
}

#[test]
fn watch_mode_protects_mirror_and_two_way_from_same_path_empty_dir_replacement() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::Duration;

    for (mode, replace_right) in [("mirror", false), ("two-way", false), ("two-way", true)] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let left = home.join("left");
        let right = home.join("right");
        let saved = home.join("unplugged");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        for i in 0..30 {
            fs::write(left.join(format!("test-{i:02}.txt")), format!("data-{i}")).unwrap();
        }

        let mut child = isolated(&home)
            .args([
                "left",
                "right",
                "--mode",
                mode,
                "--deletion",
                "permanent",
                "--watch",
                "1",
                "--apply",
                "--json",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel::<Value>();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(json) = serde_json::from_str::<Value>(&line)
                    && tx.send(json).is_err()
                {
                    break;
                }
            }
        });

        let next_report = |label: &str| {
            rx.recv_timeout(Duration::from_secs(15))
                .unwrap_or_else(|e| panic!("{mode} ({label}): timed out waiting for report: {e}"))
        };

        // Round 1: initial sync copies all 30 files.
        let first = next_report("initial");
        assert_eq!(first["syncResult"], "success", "{mode}: {first}");
        for i in 0..30 {
            assert_eq!(
                fs::read_to_string(right.join(format!("test-{i:02}.txt"))).unwrap(),
                format!("data-{i}")
            );
        }

        // Replace one side with an empty directory at the exact same path.
        let (victim, survivor) = if replace_right {
            (&right, &left)
        } else {
            (&left, &right)
        };
        fs::rename(victim, &saved).unwrap();
        fs::create_dir(victim).unwrap();

        // Subsequent watch passes must reject the replacement and keep all 30 files intact.
        for round in ["replaced-1", "replaced-2"] {
            let report = next_report(round);
            assert_eq!(report["syncResult"], "error", "{mode} {round}: {report}");
            let msg = report["error"].as_str().unwrap_or("");
            assert!(
                msg.contains("原目录") && msg.contains("替换"),
                "{mode} {round}: unexpected error: {report}"
            );
            for i in 0..30 {
                assert_eq!(
                    fs::read_to_string(survivor.join(format!("test-{i:02}.txt"))).unwrap(),
                    format!("data-{i}"),
                    "{mode} {round}: file {i} missing or modified"
                );
            }
        }

        // Restoring the original directory allows syncing to resume normally.
        fs::remove_dir(victim).unwrap();
        fs::rename(&saved, victim).unwrap();
        fs::write(victim.join("test-30.txt"), "after-restore").unwrap();

        let mut restored = false;
        for _ in 0..5 {
            let report = next_report("restore");
            if report["syncResult"] == "success" && survivor.join("test-30.txt").is_file() {
                restored = true;
                break;
            }
        }
        assert!(
            restored,
            "{mode}: did not resume after restoring original directory"
        );
        assert_eq!(
            fs::read_to_string(survivor.join("test-30.txt")).unwrap(),
            "after-restore"
        );
        for i in 0..30 {
            assert_eq!(
                fs::read_to_string(survivor.join(format!("test-{i:02}.txt"))).unwrap(),
                format!("data-{i}")
            );
        }

        let _ = child.kill();
        let _ = child.wait();
        let _ = reader.join();
    }
}
