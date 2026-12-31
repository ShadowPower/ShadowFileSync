use super::*;
use crate::model::{Overrides, Pair};
use std::time::UNIX_EPOCH;

struct Sandbox {
    _temp: tempfile::TempDir,
    l: PathBuf,
    r: PathBuf,
    data: PathBuf,
    job: Job,
}
impl Sandbox {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let l = temp.path().join("L");
        let r = temp.path().join("R");
        fs::create_dir(&l).unwrap();
        fs::create_dir(&r).unwrap();
        let mut job = Job::default();
        // Keep old files in the sandbox, never in the developer's system trash.
        job.protection.deletion = crate::model::Deletion::Versions;
        job.pairs[0] = Pair {
            local: Overrides::default(),
            left: l.display().to_string(),
            right: r.display().to_string(),
        };
        let data = temp.path().join("data");
        Self {
            _temp: temp,
            l,
            r,
            data,
            job,
        }
    }
    fn plan(&self) -> Plan {
        compare(self.job.clone(), &self.data, &Progress::default()).unwrap()
    }
    fn sync(&self) {
        self.plan().apply(&Progress::default()).unwrap();
    }
}
fn put(path: PathBuf, value: &str, second: u64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, value).unwrap();
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1700000000 + second))
        .unwrap();
}
fn read(path: PathBuf) -> String {
    fs::read_to_string(path).unwrap()
}

#[test]
fn drive_document_conflicts_and_shared_history_require_matching_object_ids() {
    let s = Sandbox::new();
    put(s.l.join("report"), "", 10);
    put(s.r.join("report"), "", 10);
    let mut plan = s.plan();
    let row = &mut plan.rows[0];
    let mut document = row.sides[0].clone().unwrap();
    document.file_id = std::num::NonZeroU64::new(11);
    document.document = Some(DriveDocument::Document);
    row.sides[0] = Some(document.clone());
    let now = SystemTime::now();
    for kind in [None, Some(DriveDocument::Spreadsheet)] {
        row.sides[1].as_mut().unwrap().document = kind;
        row.classify(&s.job, None, false, now);
        assert_eq!(row.diff, Diff::Type);
        assert!(row.locked());
    }
    let mut other = document.clone();
    other.file_id = std::num::NonZeroU64::new(22);
    let mut history = [document.clone(), other.clone()];
    for old in &mut history {
        old.document = None;
        old.seconds_only = true;
    }
    assert!(!document.same(&history[0]));
    assert!(document.matches_history(&history[0]));
    assert!(!document.matches_history(&history[1]));
    other.modified += Duration::from_secs(30);
    row.sides[1] = Some(other);
    row.classify(&s.job, Some(&history), true, now);
    assert_eq!(row.action, Action::ToLeft);
    row.sides[0].as_mut().unwrap().file_id = std::num::NonZeroU64::new(33);
    row.classify(&s.job, Some(&history), true, now);
    assert_eq!(row.action, Action::Conflict);
}

#[test]
fn two_way_remembers_deletions_conflicts_and_older_edits() {
    let s = Sandbox::new();
    put(s.l.join("A"), "old", 5);
    put(s.r.join("B"), "old", 5);
    put(s.r.join("C"), "old", 5);
    s.sync();
    fs::remove_file(s.l.join("A")).unwrap();
    put(s.l.join("B"), "old edit", 1);
    put(s.l.join("C"), "left", 6);
    put(s.r.join("C"), "right", 7);
    let plan = s.plan();
    let actions = plan.rows.iter().map(|r| r.action).collect::<Vec<_>>();
    assert_eq!(
        actions,
        [Action::DeleteRight, Action::ToRight, Action::Conflict]
    );
    plan.apply(&Progress::default()).unwrap();
    assert!(!s.r.join("A").exists());
    assert_eq!(read(s.r.join("B")), "old edit");
    assert_eq!(read(s.r.join("C")), "right");
    assert_eq!(s.plan().rows[1].action, Action::Conflict);
}

#[test]
fn mirror_keeps_versions_and_never_recursively_deletes() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.verify = true;
    put(s.l.join("a/x"), "new", 10);
    put(s.r.join("a/x"), "older", 5);
    put(s.r.join("b/keep.bin"), "keep", 2);
    put(s.r.join("b/remove"), "remove", 2);
    s.job.filters.exclude = "*.bin".into();
    s.sync();
    let v = fs::read_dir(s.r.join(".shadowfilesync/versions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(read(v.join("a/x")), "older");
    assert_eq!(read(v.join("b/remove")), "remove");
    assert_eq!(read(s.r.join("a/x")), "new");
    assert_eq!(read(s.r.join("b/keep.bin")), "keep");
    assert!(!s.r.join("b/remove").exists());
}

#[test]
fn nested_ignore_negation_and_symmetric_protection() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.filters.ignores[0] = true;
    s.job.filters.ignores[6] = true;
    s.job.filters.groups[2] = true;
    for (name, value) in [
        (".gitignore", "*.log\nonly-right\n"),
        ("x/.gitignore", "!pass.log\n/root\n"),
        ("x/pass.log", "yes"),
        ("x/fail.log", "no"),
        ("x/root", "no"),
        ("x/y/root", "yes"),
        ("node_modules/pkg/file", "no"),
        ("x/.eslintignore", "local"),
        ("x/local", "no"),
    ] {
        put(s.l.join(name), value, 0)
    }
    put(s.r.join("only-right"), "protected", 0);
    s.sync();
    for name in ["x/pass.log", "x/y/root", "only-right"] {
        assert!(s.r.join(name).is_file())
    }
    for name in ["x/fail.log", "x/root", "node_modules", "x/local"] {
        assert!(!s.r.join(name).exists())
    }
}

#[test]
fn docker_ignore_reopens_only_matching_children_and_preserves_the_peer() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.filters.ignores[2] = true;
    put(
        s.l.join(".dockerignore"),
        "build/\n!build/public/**\n!build/keep\n",
        1,
    );
    put(s.l.join("build/public/index"), "copy", 1);
    put(s.l.join("build/private"), "do not copy", 1);
    put(s.l.join("sub/build/private"), "normal", 1);
    put(s.r.join("build/local"), "protected", 1);
    put(s.r.join("build/keep"), "delete", 1);
    let plan = s.plan();
    assert!(
        plan.excluded
            .iter()
            .any(|e| e.path == Path::new("build/local") && e.reason.contains(".dockerignore"))
    );
    assert!(!plan.rows.iter().any(|r| r.rel == Path::new("build")));
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(read(s.r.join("build/public/index")), "copy");
    assert_eq!(read(s.r.join("sub/build/private")), "normal");
    assert_eq!(read(s.r.join("build/local")), "protected");
    assert!(!s.r.join("build/private").exists());
    assert!(!s.r.join("build/keep").exists());
}

#[test]
fn docker_ignore_exception_retires_its_deleted_baseline() {
    let mut s = Sandbox::new();
    s.job.filters.ignores[2] = true;
    put(s.l.join(".dockerignore"), "build\n!build/one\n", 1);
    put(s.l.join("build/one"), "first", 1);
    s.sync();
    fs::remove_file(s.l.join("build/one")).unwrap();
    s.sync();
    assert!(!s.r.join("build/one").exists());
    put(s.l.join("build/one"), "first", 1);
    let plan = s.plan();
    let row = plan
        .rows
        .iter()
        .find(|r| r.rel == Path::new("build/one"))
        .unwrap();
    assert_eq!(row.action, Action::ToRight);
}

#[test]
fn ignore_file_priorities_are_per_side_and_do_not_cancel_other_tools() {
    let mut s = Sandbox::new();
    s.job.filters.ignores.fill(true);
    put(s.l.join(".gitignore"), "hidden/\n!hidden/keep\n", 1);
    put(s.l.join(".ignore"), "!sub/one\nsub/two\n", 1);
    put(s.l.join("sub/.gitignore"), "one\n!two\n", 1);
    put(s.l.join("sub/.ignore"), "three\n", 1);
    put(
        s.l.join(".rgignore"),
        "!sub/three\n!sub/four\n!sub/five\n",
        1,
    );
    put(s.r.join(".prettierignore"), "FOUR\n", 1);
    put(s.l.join("sub/.npmignore"), "{FIVE,six}\n", 1);
    put(s.l.join(".dockerignore"), "!sub/six\n", 1);
    for path in [
        "hidden/keep",
        "sub/one",
        "sub/two",
        "sub/three",
        "sub/four",
        "sub/five",
        "sub/six",
    ] {
        put(s.l.join(path), "local", 1);
    }
    let plan = s.plan();
    let visible = |p: &str| plan.rows.iter().any(|r| r.rel == Path::new(p));
    assert!(visible("sub/one") && visible("sub/three"));
    for p in ["hidden/keep", "sub/two", "sub/four", "sub/five", "sub/six"] {
        assert!(!visible(p), "{p}");
    }
}

#[test]
fn changed_docker_ignore_rule_blocks_write_and_reports_invalid_syntax() {
    let mut s = Sandbox::new();
    s.job.filters.ignores[2] = true;
    s.job.mode = Mode::Mirror;
    put(s.r.join("remote.only"), "safe", 1);
    let plan = s.plan();
    put(s.l.join(".dockerignore"), " /remote.only/ ", 1);
    assert!(plan.apply(&Progress::default()).is_err());
    assert_eq!(read(s.r.join("remote.only")), "safe");
    put(s.l.join(".dockerignore"), "foo\n!", 2);
    let error = compare(s.job, &s.data, &Progress::default()).err().unwrap();
    let reason = format!("{error:#}");
    assert!(
        reason.contains(".dockerignore") && reason.contains("第 2 行"),
        "{reason}"
    );
}

#[test]
fn content_finds_same_size_same_timestamp_changes_and_can_override() {
    let mut s = Sandbox::new();
    put(s.l.join("f"), "cat", 0);
    put(s.r.join("f"), "dog", 0);
    assert_eq!(s.plan().rows[0].diff, Diff::Equal);
    s.job.compare = Compare::Content;
    let mut plan = s.plan();
    assert_eq!(plan.rows[0].action, Action::Conflict);
    plan.rows[0].choose(Action::ToLeft);
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(read(s.l.join("f")), "dog");
    assert_eq!(s.plan().rows[0].diff, Diff::Equal);
}

#[test]
fn validation_prevents_partial_writes_after_changes() {
    let s = Sandbox::new();
    put(s.l.join("a"), "one", 0);
    put(s.l.join("b"), "two", 0);
    let plan = s.plan();
    put(s.r.join("b"), "external", 0);
    assert!(plan.apply(&Progress::default()).is_err());
    assert!(!s.r.join("a").exists());
    assert_eq!(read(s.r.join("b")), "external");
}

#[test]
fn cancellation_and_overlapping_pairs() {
    let mut s = Sandbox::new();
    let p = Progress::default();
    p.cancel.store(true, Relaxed);
    assert!(compare(s.job.clone(), &s.data, &p).is_err());
    s.job.pairs.push(s.job.pairs[0].clone());
    assert!(compare(s.job, &s.data, &Progress::default()).is_err());
}

#[cfg(unix)]
#[test]
fn symlink_replacement_cannot_redirect_writes() {
    let s = Sandbox::new();
    put(s.l.join("dir/file"), "a", 0);
    fs::create_dir(s.r.join("dir")).unwrap();
    let plan = s.plan();
    fs::remove_dir(s.r.join("dir")).unwrap();
    let elsewhere = s._temp.path().join("other");
    fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, s.r.join("dir")).unwrap();
    assert!(plan.apply(&Progress::default()).is_err());
    assert!(!elsewhere.join("file").exists());
    assert!(s.plan().rows.is_empty());
}

#[test]
fn migration_preserves_ffs_filters_and_pair_overrides() {
    let s = Sandbox::new();
    let fixture = s._temp.path().join("工作资料.ffs_gui");
    let sub_l = s._temp.path().join("photos");
    let sub_r = s._temp.path().join("archive");
    fs::create_dir(&sub_l).unwrap();
    fs::create_dir(&sub_r).unwrap();
    let xml = format!(
        r#"<FreeFileSync XmlType="GUI" XmlFormat="23">
      <Notes>work &amp; personal</Notes>
      <Compare><Variant>TimeAndSize</Variant><Symlinks>Exclude</Symlinks><IgnoreTimeShift>1:30</IgnoreTimeShift></Compare>
      <Synchronize><Changes>
        <Left Create="right" Update="right" Delete="right"/>
        <Right Create="left" Update="left" Delete="left"/>
      </Changes><DeletionPolicy>RecycleBin</DeletionPolicy></Synchronize>
      <Filter><Include><Item>*</Item></Include><Exclude>
          <Item>*.tmp | */_cache/</Item><Item>\local\</Item>
      </Exclude><TimeSpan Type="None">0</TimeSpan></Filter>
      <FolderPairs>
        <Pair><Left>{}</Left><Right>{}</Right></Pair>
        <Pair><Left>{}</Left><Right>{}</Right>
          <Compare><Variant>Content</Variant></Compare>
          <Synchronize><Differences LeftOnly="right" LeftNewer="right" RightNewer="right" RightOnly="right"/><DeletionPolicy>Permanent</DeletionPolicy></Synchronize>
          <Filter><Include><Item>*.png</Item></Include><SizeMin Unit="Byte">3</SizeMin></Filter>
        </Pair>
      </FolderPairs><GridViewType>Action</GridViewType>
    </FreeFileSync>"#,
        s.l.display(),
        s.r.display(),
        sub_l.display(),
        sub_r.display()
    );
    fs::write(&fixture, &xml).unwrap();
    let job = Job::load(&fixture).unwrap();
    assert_eq!(job.name, "工作资料");
    assert_eq!(
        job.protection_for(0).deletion,
        crate::model::Deletion::Recycle
    );
    assert_eq!(
        job.protection_for(1).deletion,
        crate::model::Deletion::Permanent
    );
    assert_eq!(job.shift_minutes, 90);
    assert_eq!(job.mode_for(1), Mode::Mirror);
    assert_eq!(job.mode_for(0), Mode::TwoWay);
    assert!(job.migration.as_ref().unwrap().action_view);
    assert_eq!(job.migration.as_ref().unwrap().notes, "work & personal");
    for name in [
        "r/cache.TMP",
        "sync.ffs_db",
        "_cache/f",
        "d/_cache/f",
        "local/a",
        "d/local/a",
        "good.txt",
    ] {
        put(s.l.join(name), "original", 0);
    }
    put(sub_l.join("photo.PNG"), "new", 0);
    put(sub_r.join("photo.PNG"), "old", 0);
    put(sub_r.join("old.png"), "photo", 0);
    put(sub_r.join("tiny.png"), "x", 0);
    put(sub_r.join("other.jpg"), "skip me", 0);
    let plan = compare(job, &s.data, &Progress::default()).unwrap();
    assert_eq!(Totals::calculate(&plan.rows).remove, 1);
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(read(sub_r.join("photo.PNG")), "new");
    assert!(sub_r.join("tiny.png").exists());
    assert!(sub_r.join("other.jpg").exists());
    assert!(!sub_r.join("old.png").exists());
    assert!(s.r.join("good.txt").is_file());
    assert!(s.r.join("d/local/a").is_file());
    for name in [
        "r/cache.TMP",
        "sync.ffs_db",
        "_cache/f",
        "d/_cache/f",
        "local/a",
    ] {
        assert!(!s.r.join(name).exists(), "{name}")
    }
    assert_eq!(read(fixture), xml);
}

#[test]
fn old_batch_configs_never_execute_commands() {
    let s = Sandbox::new();
    let fixture = s._temp.path().join("backup.ffs_batch");
    let xml = format!(
        r#"<FreeFileSync XmlType="BATCH" XmlFormat="20">
    <Compare><Variant>Size</Variant></Compare>
    <Synchronize><Variant>Mirror</Variant><DeletionPolicy>Permanent</DeletionPolicy></Synchronize>
    <FolderPairs><Pair><Left>{}</Left><Right>{}</Right></Pair></FolderPairs>
    <PostSyncCommand>do-not-run-me</PostSyncCommand></FreeFileSync>"#,
        s.l.display(),
        s.r.display()
    );
    fs::write(&fixture, &xml).unwrap();
    let j = Job::load(&fixture).unwrap();
    assert_eq!(j.mode, Mode::Mirror);
    assert_eq!(j.protection.deletion, crate::model::Deletion::Permanent);
    assert_eq!(j.compare, Compare::Size);
    assert!(!serde_json::to_string(&j).unwrap().contains("do-not-run-me"));
    fs::write(
        &fixture,
        xml.replace("<Variant>Mirror", "<Variant>FutureMode"),
    )
    .unwrap();
    assert!(Job::load(&fixture).is_err());
    fs::write(&fixture, xml.replace("<Right>", "<Right>sftp://")).unwrap();
    assert!(Job::load(&fixture).is_err());
}

#[cfg(unix)]
#[test]
fn replaced_history_link_blocks_preview_and_pending_deletion() {
    let s = Sandbox::new();
    put(s.l.join("keep"), "original", 1);
    s.sync();
    fs::remove_file(s.r.join("keep")).unwrap();
    let plan = s.plan();
    assert_eq!(plan.rows[0].action, Action::DeleteLeft);
    let history = &plan.pairs[0].file;
    let other = s.data.join("other.json");
    fs::rename(history, &other).unwrap();
    std::os::unix::fs::symlink(&other, history).unwrap();
    assert!(plan.apply(&Progress::default()).is_err());
    assert_eq!(read(s.l.join("keep")), "original");
    assert!(compare(s.job.clone(), &s.data, &Progress::default()).is_err());
    fs::remove_file(other).unwrap();
    assert!(compare(s.job, &s.data, &Progress::default()).is_err());
}

#[test]
fn stale_history_cannot_overwrite_a_newer_baseline() {
    let s = Sandbox::new();
    let plan = s.plan();
    put(s.l.join("a"), "same", 0);
    s.sync();
    assert!(plan.apply(&Progress::default()).is_err());
    fs::remove_file(s.r.join("a")).unwrap();
    assert_eq!(s.plan().rows[0].action, Action::DeleteLeft);
}

#[test]
fn ignore_files_added_after_the_preview_can_block_deletes() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.filters.ignores[0] = true;
    put(s.r.join("protected.txt"), "safe", 0);
    let plan = s.plan();
    put(s.l.join(".gitignore"), "protected.txt", 1);
    assert!(plan.apply(&Progress::default()).is_err());
    assert_eq!(read(s.r.join("protected.txt")), "safe");
}

#[test]
fn cache_tag_is_opt_in_and_protects_both_sides_of_a_mirror() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    let tag = "Signature: 8a477f597d28d172789f06886806bc55";
    put(
        s.l.join("generated/CACHEDIR.TAG"),
        &format!("{tag}\r\n# generated"),
        1,
    );
    put(s.l.join("generated/nested/file"), "do not copy", 1);
    put(s.r.join("generated/local-only"), "keep", 1);
    put(s.l.join("left-only/CACHEDIR.TAG"), tag, 1);
    put(s.r.join("right-only/CACHEDIR.TAG"), tag, 1);
    put(s.r.join("right-only/file"), "safe", 1);
    put(s.l.join("normal"), "copy", 1);
    let old = serde_json::to_string(&s.job).unwrap();
    assert!(!old.contains("cache_tag"));
    assert!(!serde_json::from_str::<Job>(&old).unwrap().filters.cache_tag);
    assert!(
        s.plan()
            .rows
            .iter()
            .any(|row| row.rel.ends_with("generated/nested/file"))
    );

    s.job.filters.cache_tag = true;
    let json = s.data.with_extension("json");
    fs::write(&json, serde_json::to_vec(&s.job).unwrap()).unwrap();
    s.job = Job::load(&json).unwrap();
    let plan = s.plan();
    assert_eq!(plan.rows.len(), 1);
    assert_eq!(plan.excluded.len(), 3);
    assert!(
        plan.excluded.iter().all(|item| !item.can_include
            && !item.scan_error
            && item.reason.contains("CACHEDIR.TAG"))
    );
    plan.apply(&Progress::default()).unwrap();
    assert!(!s.r.join("left-only").exists());
    assert!(!s.r.join("generated/nested").exists());
    assert_eq!(read(s.r.join("generated/local-only")), "keep");
    assert_eq!(read(s.r.join("right-only/file")), "safe");
    assert_eq!(read(s.r.join("normal")), "copy");
}

#[test]
fn cache_tag_requires_an_exact_regular_file_and_signature_prefix() {
    let mut s = Sandbox::new();
    s.job.filters.cache_tag = true;
    let tag = "Signature: 8a477f597d28d172789f06886806bc55";
    put(s.l.join("short/CACHEDIR.TAG"), &tag[..42], 1);
    put(s.l.join("bad/CACHEDIR.TAG"), &format!(" {tag}"), 1);
    put(s.l.join("lower/cachedir.tag"), tag, 1);
    put(s.l.join("folder/CACHEDIR.TAG/file"), tag, 1);
    put(s.l.join("valid/CACHEDIR.TAG"), tag, 1);
    fs::write(
        s.l.join("valid/CACHEDIR.TAG"),
        [tag.as_bytes(), &[0xff, 0]].concat(),
    )
    .unwrap();
    #[cfg(unix)]
    {
        fs::create_dir(s.l.join("link")).unwrap();
        std::os::unix::fs::symlink("../valid/CACHEDIR.TAG", s.l.join("link/CACHEDIR.TAG")).unwrap();
        put(s.l.join("link/file"), "visible", 1);
        put(s.r.join("valid/peer"), "keep", 1);
        std::os::unix::fs::symlink("../missing", s.r.join("valid/CACHEDIR.TAG")).unwrap();
    }
    let plan = s.plan();
    let visible = |name: &str| plan.rows.iter().any(|r| r.rel == Path::new(name));
    for path in [
        "short/CACHEDIR.TAG",
        "bad/CACHEDIR.TAG",
        "lower/cachedir.tag",
        "folder/CACHEDIR.TAG/file",
    ] {
        assert!(visible(path), "{path}");
    }
    #[cfg(unix)]
    assert!(visible("link/file"));
    assert!(!visible("valid"));
}

#[test]
fn cache_tag_protects_ancestors_without_hiding_siblings() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.filters.cache_tag = true;
    let tag = "Signature: 8a477f597d28d172789f06886806bc55";
    put(s.l.join("Project/files/readme"), "copy", 1);
    put(s.r.join("project/files/temp/CACHEDIR.TAG"), tag, 1);
    put(s.r.join("spare/temp/CACHEDIR.TAG"), tag, 1);
    put(s.r.join("spare/delete"), "unused", 1);
    let plan = s.plan();
    assert_eq!(plan.rows.iter().filter(|row| row.active()).count(), 2);
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(read(s.r.join("project/files/readme")), "copy");
    assert_eq!(read(s.r.join("project/files/temp/CACHEDIR.TAG")), tag);
    assert_eq!(read(s.r.join("spare/temp/CACHEDIR.TAG")), tag);
    assert!(!s.r.join("spare/delete").exists());
}

#[test]
fn cache_tag_at_root_blocks_a_pending_mirror_delete() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.filters.cache_tag = true;
    put(s.r.join("only-right"), "safe", 0);
    let plan = s.plan();
    assert_eq!(plan.rows[0].action, Action::DeleteRight);
    put(
        s.l.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55",
        1,
    );
    assert!(plan.apply(&Progress::default()).is_err());
    assert_eq!(read(s.r.join("only-right")), "safe");
    let plan = s.plan();
    assert!(plan.rows.is_empty());
    assert_eq!(plan.excluded.len(), 1);
    assert!(plan.excluded[0].path.as_os_str().is_empty());
}

#[test]
fn cache_tag_at_root_prevents_creation_and_shared_history_writes() {
    let mut s = Sandbox::new();
    s.job.filters.cache_tag = true;
    s.job.portable_history = true;
    fs::remove_dir(&s.r).unwrap();
    let empty = s.plan();
    assert_eq!(empty.new_targets().count(), 1);
    put(
        s.l.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55",
        1,
    );
    assert!(empty.apply(&Progress::default()).is_err());
    let tagged = s.plan();
    assert_eq!(tagged.new_targets().count(), 0);
    tagged.apply(&Progress::default()).unwrap();
    assert!(!s.r.exists());
    fs::create_dir(&s.r).unwrap();
    s.sync();
    assert_eq!(fs::read_dir(&s.l).unwrap().count(), 1);
    assert_eq!(fs::read_dir(&s.r).unwrap().count(), 0);
}

#[test]
fn cache_tag_keeps_the_two_way_baseline() {
    let mut s = Sandbox::new();
    s.job.filters.cache_tag = true;
    put(s.l.join("work/file"), "content", 0);
    s.sync();
    fs::remove_file(s.l.join("work/file")).unwrap();
    put(
        s.r.join("work/CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55",
        1,
    );
    put(s.l.join("outside"), "content", 1);
    s.sync();
    assert!(s.r.join("work/file").exists());
    fs::remove_file(s.r.join("work/CACHEDIR.TAG")).unwrap();
    let plan = s.plan();
    let file = plan
        .rows
        .iter()
        .find(|r| r.rel == Path::new("work/file"))
        .unwrap();
    assert_eq!(file.action, Action::DeleteRight);
}

#[test]
fn mixed_size_filters_and_skips_never_delete_mismatches() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.filters.min_kb = 1;
    s.job.filters.include = "*.txt".into();
    put(s.l.join("small.txt"), "1", 0);
    put(s.r.join("small.txt"), &"x".repeat(1500), 0);
    put(s.l.join("d/kept.txt"), &"b".repeat(1030), 0);
    put(s.l.join("e/dropped.md"), &"c".repeat(1050), 0);
    let plan = s.plan();
    assert_eq!(plan.rows.len(), 1);
    plan.apply(&Progress::default()).unwrap();
    assert!(s.r.join("d/kept.txt").is_file());
    assert!(!s.r.join("e").exists());
    assert_eq!(read(s.r.join("small.txt")).len(), 1500);
}

#[test]
fn csv_export_escapes_paths_and_spreadsheet_formulas() {
    let s = Sandbox::new();
    put(s.l.join("=SUM(1,2).csv"), "test", 0);
    let report = s._temp.path().join("view.csv");
    s.plan().export_csv(&report).unwrap();
    assert!(read(report).contains("\"'=SUM(1,2).csv\""));
}

#[test]
fn type_mismatch_and_unselected_rows_are_left_untouched() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Reverse;
    put(s.l.join("folder/x"), "keep", 0);
    put(s.r.join("folder"), "file", 0);
    put(s.l.join("skip"), "unselected", 0);
    let mut plan = s.plan();
    assert_eq!(plan.rows[0].action, Action::Conflict);
    plan.rows[1].selected = false;
    plan.apply(&Progress::default()).unwrap();
    assert!(s.l.join("folder/x").is_file());
    assert!(s.l.join("skip").is_file());
}

#[test]
fn parallel_transfers_share_implicit_parents_and_archives() {
    let mut s = Sandbox::new();
    s.job.verify = true;
    s.job.filters.include = "*.txt".into();
    for i in 0..35 {
        put(s.l.join(format!("docs/{i}.txt")), "a", 0);
    }
    s.sync();
    for i in 0..35 {
        put(s.l.join(format!("docs/{i}.txt")), "b", 1);
    }
    s.sync();
    let v = fs::read_dir(s.r.join(".shadowfilesync/versions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    for i in 0..35 {
        let path = format!("docs/{i}.txt");
        assert_eq!(read(v.join(&path)), "a");
        assert_eq!(read(s.r.join(&path)), "b");
    }
    assert_eq!(Totals::calculate(&s.plan().rows).count, 0);
}

#[test]
fn xxh3_and_exact_verification_cross_buffer_boundaries() {
    let mut s = Sandbox::new();
    s.job.compare = Compare::Content;
    s.job.verify = true;
    s.job.pairs[0].local.io.buffer_kib = 64;
    let bytes = (0..500_113).map(|n| (n % 239) as u8).collect::<Vec<_>>();
    fs::write(s.l.join("large"), &bytes).unwrap();
    let expected = twox_hash::XxHash3_128::oneshot(&bytes).to_le_bytes();
    assert_eq!(
        s.plan().rows[0].sides[0].as_ref().unwrap().hash,
        Some(expected)
    );
    s.sync();
    assert_eq!(fs::read(s.r.join("large")).unwrap(), bytes);
    let plan = s.plan();
    assert_eq!(plan.rows[0].diff, Diff::Equal);
    assert_eq!(plan.rows[0].sides[1].as_ref().unwrap().hash, Some(expected));
}

#[test]
fn manual_io_choices_are_saved_and_applied() {
    use crate::storage::{Medium, Relation};
    let mut s = Sandbox::new();
    let settings = &mut s.job.pairs[0].local.io;
    settings.left = Medium::Hdd;
    settings.right = Medium::Ssd;
    settings.relation = Relation::Separate;
    settings.workers = 3;
    settings.buffer_kib = 128;
    settings.buffered_only = true;
    let path = s._temp.path().join("export.json");
    crate::model::write_json(&path, &s.job).unwrap();
    let job = Job::load(&path).unwrap();
    assert_eq!(job, s.job);
    let bytes = vec![31; 3 * 1024 * 1024 + 15];
    fs::write(s.l.join("large"), &bytes).unwrap();
    let progress = Progress::default();
    let plan = compare(job, &s.data, &progress).unwrap();
    assert_eq!(plan.policy(0).workers, 3);
    assert_eq!(plan.policy(0).buffer, 128 * 1024);
    plan.apply(&progress).unwrap();
    assert_eq!(progress.native_bytes.load(Relaxed), 0);
    assert_eq!(progress.bytes.load(Relaxed), bytes.len() as u64);
    assert_eq!(fs::read(s.r.join("large")).unwrap(), bytes);
}

#[test]
fn xxh3_history_distinguishes_same_stamp_edits() {
    let mut s = Sandbox::new();
    s.job.compare = Compare::Content;
    put(s.l.join("note"), "old", 0);
    s.sync();
    put(s.l.join("note"), "new", 0);
    assert_eq!(s.plan().rows[0].action, Action::ToRight);
    s.sync();
    put(s.r.join("note"), "333", 0);
    assert_eq!(s.plan().rows[0].action, Action::ToLeft);
    put(s.l.join("note"), "444", 0);
    assert_eq!(s.plan().rows[0].action, Action::Conflict);
}

#[test]
fn versions_can_restore_without_clobbering_or_rescheduling_deletion() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    put(s.r.join("docs/removed.txt"), "missing", 0);
    put(s.r.join("present.txt"), "original", 1);
    put(s.l.join("present.txt"), "current", 2);
    s.sync();
    let list = versions::list(&s.job, 0, &s.data).unwrap();
    assert_eq!(list.len(), 2);
    let path = list[0].restore(&s.data, &Progress::default()).unwrap();
    assert_eq!(path, s.r.join("docs/removed.txt").canonicalize().unwrap());
    let mut plan = s.plan();
    plan.protect_restored(&path);
    assert_eq!(Totals::calculate(&plan.rows).count, 0);
    let other = list[1].restore(&s.data, &Progress::default()).unwrap();
    assert_eq!(read(path), "missing");
    assert_eq!(read(other), "original");
    assert_eq!(read(s.r.join("present.txt")), "current");
    assert_eq!(versions::list(&s.job, 0, &s.data).unwrap().len(), 2);
}

#[test]
fn file_versions_prune_only_tracked_files_and_replace_keeps_latest() {
    use crate::model::Style;
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    let archive = s._temp.path().join("archives");
    put(archive.join("existing.txt"), "user", 1);
    s.job.protection.folder = archive.display().to_string();
    s.job.protection.style = Style::File;
    s.job.protection.max_count = 2;
    for i in 0..5 {
        put(s.l.join("a.txt"), &format!("v{i}"), i);
        s.sync();
    }
    let list = versions::list(&s.job, 0, &s.data).unwrap();
    assert_eq!(list.len(), 2);
    assert!(
        list[0]
            .directory()
            .unwrap()
            .starts_with(archive.canonicalize().unwrap())
    );
    assert_eq!(
        read(list[1].restore(&s.data, &Progress::default()).unwrap()),
        "v2"
    );
    assert_eq!(read(archive.join("existing.txt")), "user");
    s.job.protection.style = Style::Replace;
    for i in 5..8 {
        put(s.l.join("a.txt"), &format!("v{i}"), i);
        s.sync();
    }
    let list = versions::list(&s.job, 0, &s.data).unwrap();
    assert_eq!(
        list.iter()
            .filter(|v| v.name() == Path::new("a.txt"))
            .count(),
        3
    );
    assert_eq!(
        read(list[0].restore(&s.data, &Progress::default()).unwrap()),
        "v6"
    );
}

#[test]
fn protection_config_is_compatible_and_custom_storage_cannot_overlap() {
    let old: Job = serde_json::from_str(r#"{"versions":false}"#).unwrap();
    assert!(old.any_permanent());
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.protection.folder = s.l.display().to_string();
    put(s.r.join("keep"), "data", 0);
    assert!(s.plan().apply(&Progress::default()).is_err());
    assert_eq!(read(s.r.join("keep")), "data");
}

#[cfg(unix)]
#[test]
fn restored_path_never_follows_symlink() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    put(s.r.join("sub/x"), "old", 0);
    s.sync();
    let history = versions::list(&s.job, 0, &s.data).unwrap();
    std::os::unix::fs::symlink(&s.l, s.r.join("sub")).unwrap();
    assert!(history[0].restore(&s.data, &Progress::default()).is_err());
    assert!(!s.l.join("x").exists());
}

#[test]
fn exact_verification_detects_a_single_changed_byte_and_trailing_data() {
    let s = Sandbox::new();
    let a = s.l.join("a");
    let b = s.r.join("b");
    let mut bytes = vec![31; 65537];
    fs::write(&a, &bytes).unwrap();
    let verify = || {
        transfer::verify_bytes(
            &mut File::open(&a).unwrap(),
            &mut File::open(&b).unwrap(),
            &Progress::default(),
            65536,
        )
    };
    fs::write(&b, &bytes).unwrap();
    verify().unwrap();
    bytes[32768] ^= 1;
    fs::write(&b, &bytes).unwrap();
    assert!(verify().is_err());
    bytes[32768] ^= 1;
    bytes.push(0);
    fs::write(&b, &bytes).unwrap();
    assert!(verify().is_err());
}

#[test]
fn move_across_directories_preserves_file_and_writes_no_data() {
    let mut s = Sandbox::new();
    s.job.verify = true;
    s.job.filters.ignores[0] = true;
    put(s.l.join("dir/before"), "contents", 5);
    s.sync();
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&fs::metadata(s.r.join("dir/before")).unwrap());
    fs::create_dir(s.l.join("new")).unwrap();
    fs::rename(s.l.join("dir/before"), s.l.join("new/after")).unwrap();
    fs::remove_dir(s.l.join("dir")).unwrap();
    let plan = s.plan();
    let totals = Totals::calculate(&plan.rows);
    assert_eq!(totals.moved, 1);
    assert_eq!(totals.bytes, 0);
    let row = plan.rows.iter().find(|r| r.diff == Diff::Moved).unwrap();
    assert_eq!(row.path(0), Path::new("new/after"));
    assert_eq!(row.path(1), Path::new("dir/before"));
    let right = s.r.canonicalize().unwrap();
    assert_eq!(
        plan.file_task(row),
        FileTask::Move(right.join("dir/before"), right.join("new/after"))
    );
    let p = Progress::default();
    plan.apply(&p).unwrap();
    assert_eq!(p.bytes.load(Relaxed), 0);
    assert_eq!(read(s.r.join("new/after")), "contents");
    #[cfg(unix)]
    assert_eq!(
        std::os::unix::fs::MetadataExt::ino(&fs::metadata(s.r.join("new/after")).unwrap()),
        inode
    );
    assert!(!s.r.join("dir").exists());
    assert_eq!(Totals::calculate(&s.plan().rows).count, 0);
    fs::remove_file(s.r.join("new/after")).unwrap();
    assert_eq!(s.plan().rows[1].action, Action::DeleteLeft);
}

#[test]
fn move_can_be_reversed_skipped_or_disabled() {
    let mut s = Sandbox::new();
    put(s.l.join("before"), "contents", 5);
    s.sync();
    fs::rename(s.r.join("before"), s.r.join("after")).unwrap();
    s.job.detect_moves = false;
    assert_eq!(s.plan().rows.len(), 2);
    s.job.detect_moves = true;
    let mut plan = s.plan();
    assert_eq!(plan.rows.len(), 1);
    plan.rows[0].selected = false;
    plan.apply(&Progress::default()).unwrap();
    let mut plan = s.plan();
    assert_eq!(plan.rows[0].diff, Diff::Moved);
    plan.rows[0].choose(Action::ToRight);
    plan.apply(&Progress::default()).unwrap();
    assert!(s.r.join("before").is_file());
    assert!(!s.r.join("after").exists());
    assert_eq!(s.plan().rows[0].diff, Diff::Equal);
}

#[test]
fn move_checks_contents_duplicates_and_new_target_before_touching_files() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    put(s.r.join("old"), "first", 2);
    put(s.l.join("new"), "other", 2);
    assert_eq!(s.plan().rows.len(), 2);
    put(s.l.join("new"), "first", 2);
    put(s.l.join("copy"), "first", 2);
    assert_eq!(s.plan().rows.len(), 3);
    fs::remove_file(s.l.join("copy")).unwrap();
    let plan = s.plan();
    assert_eq!(plan.rows.len(), 1);
    put(s.r.join("new"), "do not touch", 2);
    assert!(plan.apply(&Progress::default()).is_err());
    assert_eq!(read(s.r.join("new")), "do not touch");
    assert_eq!(read(s.r.join("old")), "first");
}

#[cfg(any(unix, windows))]
#[test]
fn repeated_moves_use_each_sides_id_after_copy_partial_sync_and_swapped_import() {
    let mut s = Sandbox::new();
    s.job.portable_history = true;
    let count = apply::BATCH_MIN + 2;
    for i in 0..count {
        put(
            s.l.join(format!("albums/{i}")),
            if i < 2 { "same" } else { "twin" },
            1,
        );
    }
    s.sync();
    let mut before = Vec::new();
    for i in 0..count {
        before.push([&s.l, &s.r].map(|root| {
            let path = root.join(format!("albums/{i}"));
            #[cfg(unix)]
            let id = file_id::metadata(&fs::metadata(path).unwrap());
            #[cfg(windows)]
            let id = file_id::at(&path);
            id.unwrap()
        }));
    }
    fs::create_dir(s.r.join("new")).unwrap();
    for i in 0..count {
        fs::rename(
            s.r.join(format!("albums/{i}")),
            s.r.join(format!("new/{}", count - i)),
        )
        .unwrap();
    }
    s.job.detect_moves = false;
    assert_eq!(Totals::calculate(&s.plan().rows).moved, 0);
    s.job.detect_moves = true;
    let mut preview = s.plan();
    assert_eq!(Totals::calculate(&preview.rows).moved, count);
    let mut selected = std::collections::HashSet::new();
    for (i, row) in preview.rows.iter().enumerate() {
        if row.diff == Diff::Moved {
            let n: usize = row
                .path(0)
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .parse()
                .unwrap();
            assert_eq!(row.path(1), PathBuf::from(format!("new/{}", count - n)));
            assert_eq!(
                row.sides
                    .each_ref()
                    .map(|v| v.as_ref().unwrap().file_id.unwrap()),
                before[n]
            );
            assert_eq!(row.action, Action::ToLeft);
            if n.is_multiple_of(2) {
                selected.insert(i);
            }
        }
    }
    preview.restrict_to(&selected);
    let totals = preview.apply(&Progress::default()).unwrap();
    assert_eq!((totals.moved, totals.bytes), (count / 2, 0));

    let mut reverse = s.job.clone();
    reverse.pairs[0].swap_paths();
    let device = s._temp.path().join("fresh");
    let preview = compare(reverse, &device, &Progress::default()).unwrap();
    assert!(preview.imported_history(0));
    assert_eq!(Totals::calculate(&preview.rows).moved, count / 2);
    assert!(
        preview
            .rows
            .iter()
            .filter(|r| r.diff == Diff::Moved)
            .all(|r| r.action == Action::ToRight)
    );
    preview.apply(&Progress::default()).unwrap();
    for i in 0..count {
        fs::rename(
            s.l.join(format!("new/{}", count - i)),
            s.l.join(format!("albums/{i}")),
        )
        .unwrap();
    }
    let plan = s.plan();
    assert!(plan.imported_history(0));
    assert_eq!(Totals::calculate(&plan.rows).moved, count);
    let stats = plan.apply(&Progress::default()).unwrap();
    assert_eq!((stats.moved, stats.bytes), (count, 0));
    let check = s.plan();
    assert_eq!(Totals::calculate(&check.rows).count, 0);
    for (i, ids) in before.into_iter().enumerate() {
        let stamps = &check.pairs[0].history[&PathBuf::from(format!("albums/{i}"))];
        assert_eq!(stamps.each_ref().map(|v| v.file_id.unwrap()), ids);
    }
}

#[test]
fn moved_file_uses_update_rule_and_keeps_different_times() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Changes;
    s.job.changes.0[0] = [Direction::Skip, Direction::Right, Direction::Skip];
    s.job.tolerance = 4;
    for name in ["a", "b"] {
        put(s.l.join(name), "same", 1);
        put(s.r.join(name), "same", 4);
    }
    s.sync();
    for name in ["a", "b"] {
        fs::rename(s.l.join(name), s.l.join(format!("{name}.new"))).unwrap();
    }
    let mut plan = s.plan();
    assert_eq!(Totals::calculate(&plan.rows).moved, 2);
    plan.rows[0].choose(Action::ToLeft);
    plan.apply(&Progress::default()).unwrap();
    let after = s.plan();
    assert_eq!(Totals::calculate(&after.rows).count, 0);
    for path in ["a", "b.new"] {
        let stamps = &after.pairs[0].history[Path::new(path)];
        assert_eq!(
            stamps[1]
                .modified
                .duration_since(stamps[0].modified)
                .unwrap()
                .as_secs(),
            3
        );
    }
    s.job.mode = Mode::Update;
    fs::rename(s.r.join("a"), s.r.join("a.new")).unwrap();
    let plan = s.plan();
    let row = plan.rows.iter().find(|r| r.diff == Diff::Moved).unwrap();
    assert_eq!(row.action, Action::Skip);
    plan.apply(&Progress::default()).unwrap();
    assert!(!s.r.join("a").exists());
    assert!(s.l.join("a").exists());
    assert!(s.plan().rows.iter().any(|r| r.diff == Diff::Moved));
}

#[test]
fn id_matches_never_bypass_content_metadata_or_path_validation() {
    let s = Sandbox::new();
    for name in ["a", "b", "c", "d"] {
        put(s.l.join(name), "same", 1);
    }
    s.sync();
    for name in ["a", "b", "c", "d"] {
        fs::rename(s.l.join(name), s.l.join(format!("{name}.new"))).unwrap();
    }
    put(s.l.join("a.new"), "fake", 1);
    put(s.l.join("b.new"), "same", 2);
    put(s.r.join("c"), "same", 2);
    let preview = s.plan();
    let moved: Vec<_> = preview
        .rows
        .iter()
        .filter(|r| r.diff == Diff::Moved)
        .collect();
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].path(1), Path::new("d"));
    // A different file with identical bytes, permissions and time appeared
    // after the preview. The original inode remains live under another name.
    fs::rename(s.r.join("d"), s.r.join("saved")).unwrap();
    put(s.r.join("d"), "same", 1);
    assert!(preview.apply(&Progress::default()).is_err());
    assert!(!s.r.join("d.new").exists());
    assert_eq!(read(s.r.join("d")), "same");
    assert_eq!(read(s.r.join("a")), "same");
}

#[test]
fn hard_links_and_duplicate_or_recycled_ids_cannot_claim_other_paths() {
    let s = Sandbox::new();
    for name in ["a", "b", "alias"] {
        put(s.l.join(name), "same", 1);
    }
    s.sync();
    fs::rename(s.l.join("a"), s.l.join("new")).unwrap();
    fs::remove_file(s.l.join("alias")).unwrap();
    fs::hard_link(s.l.join("new"), s.l.join("alias")).unwrap();
    assert_eq!(Totals::calculate(&s.plan().rows).moved, 0);
    fs::remove_file(s.l.join("alias")).unwrap();
    let plan = s.plan();
    let mut history = plan.pairs[0].history.clone();
    let duplicate = history[Path::new("a")][0].file_id;
    history.get_mut(Path::new("b")).unwrap()[0].file_id = duplicate;
    crate::model::write_json(&plan.pairs[0].file, &history).unwrap();
    assert_eq!(Totals::calculate(&s.plan().rows).moved, 0);
    crate::model::write_json(&plan.pairs[0].file, &plan.pairs[0].history).unwrap();
    fs::rename(s.l.join("new"), s._temp.path().join("outside")).unwrap();
    put(s.l.join("new"), "same", 1);
    assert_eq!(Totals::calculate(&s.plan().rows).moved, 0);
}

#[test]
fn update_tracks_edits_and_moves_but_never_propagates_deletion() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Update;
    put(s.l.join("source"), "version 1", 10);
    s.sync();
    put(s.l.join("source"), "edited with old time", 0);
    s.sync();
    assert_eq!(read(s.r.join("source")), "edited with old time");
    fs::rename(s.l.join("source"), s.l.join("after")).unwrap();
    assert_eq!(Totals::calculate(&s.plan().rows).moved, 1);
    s.sync();
    fs::remove_file(s.l.join("after")).unwrap();
    s.sync();
    assert!(s.r.join("after").exists());
    assert!(!s.r.join("source").exists());
    assert!(!s.l.join("after").exists());
}

#[test]
fn migrate_custom_changes_multiple_shifts_and_version_policy() {
    let s = Sandbox::new();
    let path = s._temp.path().join("job.ffs_gui");
    let archive = s._temp.path().join("old backups");
    fs::create_dir(&archive).unwrap();
    fs::write(&path,format!(r#"<FreeFileSync XmlType="GUI">
    <Compare><Variant>TimeAndSize</Variant><IgnoreTimeShift>1, 2:30; -3</IgnoreTimeShift></Compare>
    <Synchronize><Changes>
    <Left Create="right" Update="right" Delete="none"/>
    <Right Create="left" Update="right" Delete="right"/>
    </Changes><DeletionPolicy>Versioning</DeletionPolicy>
    <VersioningFolder Style="TimeStamp-File" MaxAge="15" MinCount="2" MaxCount="5">{}</VersioningFolder></Synchronize>
    <FolderPairs><Pair><Left>{}</Left><Right>{}</Right></Pair></FolderPairs></FreeFileSync>"#,archive.display(),s.l.display(),s.r.display())).unwrap();
    let j = Job::load(&path).unwrap();
    assert_eq!(j.protection.style, crate::model::Style::File);
    assert_eq!(
        (
            j.protection.days,
            j.protection.min_count,
            j.protection.max_count
        ),
        (15, 2, 5)
    );
    assert_eq!(j.mode, Mode::Changes);
    assert_eq!(j.additional_shifts, [150, 180]);
    put(s.l.join("same"), "abc", 0);
    put(s.r.join("same"), "abc", 9000);
    let compare = || compare(j.clone(), &s.data, &Progress::default()).unwrap();
    assert_eq!(compare().rows[0].diff, Diff::Equal);
    compare().apply(&Progress::default()).unwrap();
    put(s.r.join("same"), "newer", 10000);
    assert_eq!(compare().rows[0].action, Action::ToRight);
    fs::remove_file(s.r.join("same")).unwrap();
    assert_eq!(compare().rows[0].action, Action::ToRight);
}

#[test]
fn target_lock_works_across_separate_state_directories() {
    let s = Sandbox::new();
    put(s.l.join("x"), "value", 0);
    let plan = compare(
        s.job.clone(),
        &s._temp.path().join("other-data"),
        &Progress::default(),
    )
    .unwrap();
    let lock = preflight::writer(&s.r.canonicalize().unwrap()).unwrap();
    assert!(plan.apply(&Progress::default()).is_err());
    assert!(!s.r.join("x").exists());
    drop(lock);
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(read(s.r.join("x")), "value");
}

#[test]
fn shared_source_mirrors_to_two_targets_and_rejects_manual_writeback() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    let other = s._temp.path().join("second");
    fs::create_dir(&other).unwrap();
    let mut pair = s.job.pairs[0].clone();
    pair.right = other.display().to_string();
    s.job.pairs.push(pair);
    put(s.l.join("x"), "value", 5);
    let mut plan = s.plan();
    plan.rows[0].choose(Action::DeleteLeft);
    assert!(plan.apply(&Progress::default()).is_err());
    assert!(!other.join("x").exists());
    s.sync();
    assert_eq!(read(s.r.join("x")), "value");
    assert_eq!(read(other.join("x")), "value");
    assert!(!s.l.join(".shadowfilesync").exists());
}

// Synthesized binary fixtures, with distinct old timestamps on each side.
fn db_fixture(version: u32, name: &str) -> [Vec<u8>; 2] {
    db_method_fixture(version, name, 0)
}
fn db_method_fixture(version: u32, name: &str, method: u32) -> [Vec<u8>; 2] {
    db_entry_fixture(version, name, method, false)
}
fn db_entry_fixture(version: u32, name: &str, method: u32, link: bool) -> [Vec<u8>; 2] {
    use flate2::{Compression, write::ZlibEncoder};
    fn container(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(bytes);
    }
    let times = [1700000003u64, 1700000007u64];
    let ids = [0x1_0000_0102u64, 0x8000_0000_0000_0003u64];
    let parts = if version == 6 {
        vec![
            format!("{name}\0").into_bytes(),
            times.into_iter().flat_map(u64::to_le_bytes).collect(),
            if link {
                vec![]
            } else {
                ids.into_iter().flat_map(u64::to_le_bytes).collect()
            },
            if link {
                vec![]
            } else {
                3u64.to_le_bytes().to_vec()
            },
            [(!link) as u32, link as u32, 0]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect(),
            method.to_le_bytes().to_vec(),
        ]
    } else {
        let mut names = vec![];
        container(&mut names, name.as_bytes());
        let mut times_ids = Vec::new();
        for (time, id) in times.into_iter().zip(ids) {
            times_ids.extend(time.to_le_bytes());
            if version == 3 {
                let mut legacy = 42u64.to_le_bytes().to_vec();
                legacy.extend(id.to_le_bytes());
                container(&mut times_ids, &legacy);
            } else {
                times_ids.extend(id.to_le_bytes());
            }
        }
        vec![
            names,
            [1u32, method, 3, 0, 0, 0]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect(),
            times_ids,
        ]
    };
    let mut payload = Vec::new();
    for part in parts {
        let mut compressed = ZlibEncoder::new(
            (part.len() as u64).to_le_bytes().to_vec(),
            Compression::fast(),
        );
        compressed.write_all(&part).unwrap();
        container(&mut payload, &compressed.finish().unwrap());
    }
    let (a, b) = payload.split_at(payload.len() / 2);
    [(a, 1), (b, 0)].map(|(half, lead)| {
        let mut bytes = b"FreeFileSync\0".to_vec();
        bytes.extend(11u32.to_le_bytes());
        bytes.extend(1u32.to_le_bytes());
        container(&mut bytes, b"synthetic-pair");
        bytes.push(lead);
        let mut block = version.to_le_bytes().to_vec();
        if version != 6 {
            block.extend((half.len() as u64).to_le_bytes());
        }
        block.extend(half);
        container(&mut bytes, &block);
        bytes.extend(crc32fast::hash(&bytes).to_le_bytes());
        bytes
    })
}

#[test]
fn paired_history_recovers_delete_direction_and_never_modifies_ffs_files() {
    for version in 3..=6 {
        let mut s = Sandbox::new();
        s.job.read_ffs_history = true;
        s.job.tolerance = 4;
        let [a, b] = db_fixture(version, "照片");
        let l = s.l.join(".sync.ffs_db");
        let r = s.r.join(".sync.ffs_db");
        fs::write(&l, &b).unwrap();
        fs::write(&r, &a).unwrap();
        put(s.l.join("照片"), "abc", 7);
        let plan = s.plan();
        assert!(plan.imported_history(0));
        assert_eq!(
            plan.pairs[0].history[Path::new("照片")]
                .each_ref()
                .map(|s| s.file_id.unwrap().get()),
            [0x8000_0000_0000_0003, 0x1_0000_0102]
        );
        assert_eq!(plan.rows[0].action, Action::DeleteLeft);
        plan.apply(&Progress::default()).unwrap();
        assert!(!s.l.join("照片").exists());
        assert_eq!(fs::read(l).unwrap(), b);
        assert_eq!(fs::read(r).unwrap(), a);
        assert!(!s.plan().imported_history(0));
    }
}

#[test]
fn paired_history_rejects_damage_stale_pairs_and_invalid_paths() {
    let mut s = Sandbox::new();
    s.job.read_ffs_history = true;
    let [a, mut b] = db_fixture(6, "x");
    let l = s.l.join("sync.ffs_db");
    let r = s.r.join("sync.ffs_db");
    fs::write(&l, &a).unwrap();
    fs::write(&r, &a).unwrap();
    put(s.l.join("x"), "abc", 3);
    assert!(!s.plan().imported_history(0));
    fs::write(&r, &b).unwrap();
    let plan = s.plan();
    b[23] ^= 16;
    fs::write(&r, &b).unwrap();
    assert!(plan.apply(&Progress::default()).is_err());
    assert_eq!(read(s.l.join("x")), "abc");
    assert!(compare(s.job.clone(), &s.data, &Progress::default()).is_err());
    let [a, b] = db_fixture(6, "../x");
    fs::write(&l, a).unwrap();
    fs::write(&r, b).unwrap();
    assert!(compare(s.job.clone(), &s.data, &Progress::default()).is_err());
    s.job.read_ffs_history = false;
    assert_eq!(s.plan().rows[0].action, Action::ToRight);
}

#[test]
fn ignore_reasons_and_reenabled_subtree_preserve_deletion_history() {
    let mut s = Sandbox::new();
    s.job.filters.ignores[0] = true;
    put(s.l.join("docs/a"), "old", 0);
    s.sync();
    put(s.l.join(".gitignore"), "docs/\n", 1);
    fs::remove_file(s.l.join("docs/a")).unwrap();
    let plan = s.plan();
    assert!(plan.excluded.iter().any(|e| e.path == Path::new("docs")
        && e.reason.contains(".gitignore")
        && e.reason.contains("docs/")));
    plan.apply(&Progress::default()).unwrap();
    assert!(s.r.join("docs/a").is_file());
    s.job.filters.ignores[0] = false;
    let plan = s.plan();
    assert_eq!(
        plan.rows
            .iter()
            .find(|r| r.rel == Path::new("docs/a"))
            .unwrap()
            .action,
        Action::DeleteRight
    );
}

#[cfg(target_os = "linux")]
#[test]
fn staged_batch_replaces_only_selected_files_and_cleans_up() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    for i in 0..80 {
        put(s.l.join(format!("{i}.txt")), "new", 7);
        put(s.r.join(format!("{i}.txt")), "old", 1);
    }
    let mut plan = s.plan();
    plan.rows[0].selected = false;
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(read(s.r.join("0.txt")), "old");
    for i in 1..80 {
        assert_eq!(read(s.r.join(format!("{i}.txt"))), "new");
    }
    assert_eq!(versions::list(&s.job, 0, &s.data).unwrap().len(), 79);
    assert!(!fs::read_dir(s.r).unwrap().any(|item| {
        item.unwrap()
            .path()
            .extension()
            .is_some_and(|e| e == "sfs_tmp")
    }));
}

#[test]
fn stricter_comparison_cannot_delete_based_on_weaker_history() {
    let mut s = Sandbox::new();
    s.job.read_ffs_history = true;
    put(s.l.join("x"), "abc", 3);
    for (mode, compare, expected) in [
        (0, Compare::Time, Action::Conflict),
        (2, Compare::Content, Action::Conflict),
        (0, Compare::Content, Action::Conflict),
        (1, Compare::Content, Action::DeleteLeft),
        (1, Compare::Time, Action::DeleteLeft),
        (0, Compare::Size, Action::DeleteLeft),
    ] {
        let [a, b] = db_method_fixture(6, "x", mode);
        fs::write(s.l.join("sync.ffs_db"), a).unwrap();
        fs::write(s.r.join("sync.ffs_db"), b).unwrap();
        s.job.compare = compare;
        assert_eq!(s.plan().rows[0].action, expected);
    }
    s.job.read_ffs_history = false;
    s.sync();
    fs::remove_file(s.r.join("x")).unwrap();
    s.job.compare = Compare::Content;
    assert_eq!(s.plan().rows[0].action, Action::Conflict);
}

#[test]
fn macro_target_is_created_only_when_confirmed_and_uses_preview_time() {
    use chrono::TimeZone;
    let s = Sandbox::new();
    let cfg = s._temp.path().join("schedule.ffs_gui");
    let xml = format!(
        r#"<FreeFileSync XmlType="GUI"><Compare><Variant>TimeAndSize</Variant></Compare>
        <Synchronize><Variant>Mirror</Variant></Synchronize><FolderPairs><Pair>
        <Left>{}</Left><Right>{}/%Year%/%Date% %Time%</Right></Pair></FolderPairs></FreeFileSync>"#,
        s.l.display(),
        s.r.display()
    );
    fs::write(&cfg, &xml).unwrap();
    put(s.l.join("sample"), "test", 1);
    let job = Job::load(&cfg).unwrap();
    let at = chrono::Local
        .with_ymd_and_hms(2020, 12, 31, 23, 59, 59)
        .single()
        .unwrap();
    let plan = compare_at(job, &s.data, &Progress::default(), at).unwrap();
    let new = s.r.join("2020/2020-12-31 235959");
    assert!(!new.exists());
    assert_eq!(plan.new_roots().count(), 1);
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(read(new.join("sample")), "test");
    assert_eq!(read(cfg), xml);
}
#[test]
fn absent_side_cannot_authorize_deletion_or_an_unwanted_baseline() {
    let mut s = Sandbox::new();
    put(s.l.join("x"), "a", 1);
    fs::remove_dir(&s.r).unwrap();
    let mut plan = s.plan();
    assert_eq!(plan.rows[0].action, Action::ToRight);
    plan.rows[0].choose(Action::DeleteLeft);
    assert_eq!(plan.rows[0].action, Action::ToRight);
    plan.rows[0].selected = false;
    plan.apply(&Progress::default()).unwrap();
    assert!(!s.r.exists());
    s.sync();
    assert_eq!(read(s.r.join("x")), "a");
    fs::rename(&s.r, s._temp.path().join("offline")).unwrap();
    assert!(compare(s.job.clone(), &s.data, &Progress::default()).is_err());
    s.job.mode = Mode::Reverse;
    assert!(compare(s.job.clone(), &s.data, &Progress::default()).is_err());
    assert_eq!(read(s.l.join("x")), "a");
}
#[test]
fn empty_source_and_changed_or_appearing_destination() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    fs::remove_dir(&s.r).unwrap();
    let plan = s.plan();
    assert_eq!(plan.new_roots().count(), 1);
    fs::create_dir(&s.r).unwrap();
    assert!(plan.apply(&Progress::default()).is_err());
    fs::remove_dir(&s.r).unwrap();
    s.sync();
    assert!(s.r.is_dir());
    put(s.l.join("new"), "data", 4);
    let plan = s.plan();
    fs::rename(&s.r, s._temp.path().join("removed")).unwrap();
    fs::create_dir(&s.r).unwrap();
    assert!(plan.apply(&Progress::default()).is_err());
    assert!(!s.r.join("new").exists());
}

#[cfg(unix)]
#[test]
fn direct_links_copy_broken_and_external_targets_without_following() {
    use std::os::unix::fs::symlink;
    let mut s = Sandbox::new();
    let outside = s._temp.path().join("outside");
    put(outside.join("data"), "external", 1);
    symlink(&outside, s.l.join("dir")).unwrap();
    symlink("missing", s.l.join("broken")).unwrap();
    symlink("broken", s.l.join("alias")).unwrap();
    symlink(".", s.l.join("self")).unwrap();
    assert!(s.plan().rows.is_empty());
    s.job.links = LinkMode::Direct;
    s.job.compare = Compare::Content;
    s.job.verify = true;
    let plan = s.plan();
    assert_eq!(plan.rows.len(), 4);
    assert_eq!(Totals::calculate(&plan.rows).bytes, 0);
    plan.apply(&Progress::default()).unwrap();
    assert!(s.plan().rows.iter().all(|r| r.diff == Diff::Equal));
    for entry in ["dir", "broken", "alias", "self"] {
        assert_eq!(
            fs::read_link(s.l.join(entry)).unwrap(),
            fs::read_link(s.r.join(entry)).unwrap()
        );
    }
    fs::remove_file(s.l.join("dir")).unwrap();
    assert!(
        s.plan()
            .rows
            .iter()
            .any(|r| r.action == Action::DeleteRight && r.rel == Path::new("dir"))
    );
    s.sync();
    assert!(fs::symlink_metadata(s.r.join("dir")).is_err());
    assert_eq!(read(outside.join("data")), "external");
    let versions = versions::list(&s.job, 0, &s.data).unwrap();
    assert_eq!(versions.len(), 1);
    let dest = versions[0].restore(&s.data, &Progress::default()).unwrap();
    assert_eq!(fs::read_link(dest).unwrap(), outside);
}
#[cfg(unix)]
#[test]
fn direct_links_never_read_ignore_link_and_reject_unplanned_changes() {
    use std::os::unix::fs::symlink;
    let mut s = Sandbox::new();
    s.job.links = LinkMode::Direct;
    s.job.mode = Mode::Mirror;
    s.job.filters.ignores[0] = true;
    let outside = s._temp.path().join("ignore");
    put(outside.clone(), "must-copy", 1);
    symlink(&outside, s.l.join(".gitignore")).unwrap();
    put(s.l.join("must-copy"), "abc", 1);
    symlink("old", s.r.join(".gitignore")).unwrap();
    let plan = s.plan();
    assert_eq!(plan.rows.len(), 2);
    fs::remove_file(s.r.join(".gitignore")).unwrap();
    symlink("changed", s.r.join(".gitignore")).unwrap();
    assert!(plan.apply(&Progress::default()).is_err());
    assert!(!s.r.join("must-copy").exists());
    s.sync();
    assert_eq!(read(s.r.join("must-copy")), "abc");
    assert_eq!(fs::read_link(s.r.join(".gitignore")).unwrap(), outside);
    let old = versions::list(&s.job, 0, &s.data).unwrap();
    let restored = old[0].restore(&s.data, &Progress::default()).unwrap();
    assert_ne!(restored, s.r.join(".gitignore"));
    assert_eq!(fs::read_link(restored).unwrap(), Path::new("changed"));
    assert_eq!(read(outside), "must-copy");
}
#[cfg(unix)]
#[test]
fn direct_links_type_conflict_and_permanent_replacement() {
    use std::os::unix::fs::symlink;
    let mut s = Sandbox::new();
    s.job.links = LinkMode::Direct;
    s.job.mode = Mode::Mirror;
    s.job.protection.deletion = crate::model::Deletion::Permanent;
    symlink("missing", s.l.join("file")).unwrap();
    put(s.r.join("file"), "keep", 1);
    assert_eq!(s.plan().rows[0].action, Action::Conflict);
    symlink("no-such-file", s.l.join("second")).unwrap();
    symlink("../old", s.r.join("second")).unwrap();
    s.sync();
    assert_eq!(read(s.r.join("file")), "keep");
    assert_eq!(
        fs::read_link(s.r.join("second")).unwrap(),
        Path::new("no-such-file")
    );
}

#[cfg(unix)]
#[test]
fn paired_history_recovers_direct_link_deletion() {
    let mut s = Sandbox::new();
    s.job.links = LinkMode::Direct;
    s.job.read_ffs_history = true;
    s.job.tolerance = 4;
    let [a, b] = db_entry_fixture(6, "entry", 0, true);
    fs::write(s.l.join(".sync.ffs_db"), a).unwrap();
    fs::write(s.r.join(".sync.ffs_db"), b).unwrap();
    let path = s.r.join("entry");
    std::os::unix::fs::symlink("../missing", &path).unwrap();
    let mut plan = s.plan();
    let row = &mut plan.rows[0];
    row.sides[1].as_mut().unwrap().modified = UNIX_EPOCH + Duration::from_secs(1700000007);
    let before = plan.pairs[0].history.get(&row.rel);
    row.classify(&s.job, before, true, SystemTime::now());
    assert_eq!(row.action, Action::DeleteRight);
    s.job.compare = Compare::Content;
    row.classify(&s.job, before, true, SystemTime::now());
    assert_eq!(row.action, Action::Conflict);
}

#[test]
fn partial_failure_records_only_the_committed_changes() {
    let mut s = Sandbox::new();
    s.job.pairs[0].local.io.workers = 1;
    s.job.protection.style = crate::model::Style::Replace;
    put(s.l.join("a"), "copied", 1);
    put(s.l.join("z"), "new", 5);
    put(s.r.join("z"), "older", 1);
    // Ownership of this archive is unknown. The second operation must stop.
    put(s.r.join(".shadowfilesync/versions/latest/z"), "other", 1);
    let plan = s.plan();
    let p = Progress::default();
    assert!(plan.apply(&p).is_err());
    assert_eq!(p.done.load(Relaxed), 1);
    assert_eq!(read(s.r.join("a")), "copied");
    assert_eq!(read(s.r.join("z")), "older");
    fs::remove_file(s.l.join("a")).unwrap();
    let next = s.plan();
    assert_eq!(next.rows[0].action, Action::DeleteRight);
    assert_eq!(next.rows[1].action, Action::Conflict);
}

#[test]
fn paired_hash_reads_obey_storage_and_worker_limits_and_match_serial_results() {
    use crate::storage::{Medium, Relation};
    let mut s = Sandbox::new();
    s.job.compare = Compare::Content;
    s.job.mode = Mode::Mirror;
    let mut content = vec![31; 2 * 1024 * 1024 + 95];
    fs::write(s.l.join("a"), &content).unwrap();
    content[1_987_653] = 0;
    fs::write(s.r.join("a"), &content).unwrap();
    let mut first = None;
    for (left, right, relation, workers, parallel) in [
        (Medium::Nvme, Medium::Ram, Relation::Separate, 1, false),
        (Medium::Hdd, Medium::Hdd, Relation::Shared, 4, false),
        (Medium::Network, Medium::Network, Relation::Auto, 3, false),
        (Medium::Nvme, Medium::Nvme, Relation::Shared, 2, true),
        (Medium::Nvme, Medium::Ram, Relation::Separate, 4, true),
    ] {
        let io = &mut s.job.pairs[0].local.io;
        io.left = left;
        io.right = right;
        io.relation = relation;
        io.workers = workers;
        let plan = s.plan();
        assert_eq!(
            plan.policy(0).parallel_reads(content.len() as u64),
            parallel
        );
        assert!(!plan.policy(0).parallel_reads(80));
        assert_eq!(plan.rows[0].action, Action::ToRight);
        let hashes = plan.rows[0]
            .sides
            .each_ref()
            .map(|side| side.as_ref().unwrap().hash.unwrap());
        assert_ne!(hashes[0], hashes[1]);
        assert_eq!(*first.get_or_insert(hashes), hashes);
    }
    s.sync();
    assert_eq!(s.plan().rows[0].diff, Diff::Equal);
}

#[test]
fn paused_progress_can_resume_or_cancel_without_releasing_work() {
    use std::sync::mpsc;
    for cancel in [false, true] {
        let p = Progress::default();
        p.toggle_pause();
        std::thread::scope(|scope| {
            let (tx, rx) = mpsc::channel();
            let p = &p;
            scope.spawn(move || {
                tx.send(p.check().is_ok()).unwrap();
            });
            assert!(rx.recv_timeout(Duration::from_millis(80)).is_err());
            if cancel {
                p.cancel.store(true, Relaxed);
            } else {
                p.toggle_pause();
            }
            assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), !cancel);
        });
    }
}

fn has_name(dir: &Path, name: &str) -> bool {
    fs::read_dir(dir)
        .unwrap()
        .any(|d| d.unwrap().file_name() == name)
}

#[test]
fn remote_root_overlap_checks_components_and_unicode() {
    let a = Path::new("sftp://user@host:22/École");
    assert!(roots::overlap(
        a,
        Path::new("sftp://user@host:22/e\u{301}cole/sub")
    ));
    assert!(!roots::overlap(a, Path::new("sftp://user@host:22/Écoles")));
    assert!(!roots::overlap(a, Path::new("sftp://user@host:23/École")));
}

#[test]
fn whitespace_matching_preserves_actual_spelling() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.compare = Compare::Content;
    put(s.l.join(" Folder/ Copy.txt"), "one", 2);
    put(s.r.join("folder/copy.txt"), "one", 2);
    let plan = s.plan();
    assert_eq!(plan.rows.len(), 2);
    let total = plan.apply(&Progress::default()).unwrap();
    assert_eq!((total.moved, total.bytes, total.remove), (2, 0, 0));
    assert_eq!(read(s.r.join(" Folder/ Copy.txt")), "one");
    assert_eq!(
        names::key(&Path::new("  A ").join(" B ")),
        names::key(&Path::new("a").join("b"))
    );
    assert_ne!(
        names::key(Path::new("file\u{a0}")),
        names::key(Path::new("file"))
    );
    assert_eq!(names::trim_name(" \t item  \r"), "item");
}

#[test]
fn case_only_renames_propagate_both_ways_without_copying() {
    let mut s = Sandbox::new();
    s.job.compare = Compare::Content;
    s.job.verify = true;
    s.job.detect_moves = false;
    put(s.l.join("Draft.TXT"), "notes", 4);
    s.sync();
    fs::rename(s.r.join("Draft.TXT"), s.r.join("temp-name")).unwrap();
    fs::rename(s.r.join("temp-name"), s.r.join("draft.txt")).unwrap();
    let plan = s.plan();
    assert_eq!(plan.rows.len(), 1);
    assert_eq!(plan.rows[0].diff, Diff::Rename);
    assert_eq!(plan.rows[0].action, Action::ToLeft);
    let p = Progress::default();
    let totals = plan.apply(&p).unwrap();
    assert_eq!((totals.moved, totals.bytes, totals.remove), (1, 0, 0));
    assert_eq!(p.bytes.load(Relaxed), 0);
    assert!(has_name(&s.l, "draft.txt"));
    fs::rename(s.l.join("draft.txt"), s.l.join("temp-name")).unwrap();
    fs::rename(s.l.join("temp-name"), s.l.join("Draft.txt")).unwrap();
    let plan = s.plan();
    assert_eq!(plan.rows[0].action, Action::ToRight);
    plan.apply(&Progress::default()).unwrap();
    assert!(has_name(&s.r, "Draft.txt"));
    assert_eq!(s.plan().rows[0].diff, Diff::Equal);
    fs::rename(s.l.join("Draft.txt"), s.l.join("temp-name")).unwrap();
    fs::rename(s.l.join("temp-name"), s.l.join("DRAFT.txt")).unwrap();
    fs::remove_file(s.r.join("Draft.txt")).unwrap();
    let plan = s.plan();
    assert_eq!(plan.rows[0].action, Action::Conflict);
}

#[test]
fn nested_case_changes_use_real_parents_and_archive_original_spelling() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.compare = Compare::Content;
    put(s.l.join("Docs/File.md"), "new", 2);
    put(s.r.join("docs/file.MD"), "old", 2);
    put(s.r.join("docs/empty"), "delete", 2);
    put(s.l.join("Docs/Sub/new"), "added", 1);
    put(s.r.join("docs/sub/old"), "gone", 2);
    let plan = s.plan();
    let stats = Totals::calculate(&plan.rows);
    assert_eq!((stats.moved, stats.replace, stats.conflicts), (2, 1, 0));
    plan.apply(&Progress::default()).unwrap();
    assert!(has_name(&s.r, "Docs"));
    assert!(has_name(&s.r.join("Docs"), "Sub"));
    assert!(has_name(&s.r.join("Docs"), "File.md"));
    assert_eq!(read(s.r.join("Docs/File.md")), "new");
    assert_eq!(read(s.r.join("Docs/Sub/new")), "added");
    assert!(!s.r.join("Docs/empty").exists());
    let archived = versions::list(&s.job, 0, &s.data).unwrap();
    assert!(
        archived
            .iter()
            .any(|v| v.name() == Path::new("docs/file.MD"))
    );
}

#[test]
fn unconfirmed_case_changes_are_safe_to_skip_or_reverse() {
    let s = Sandbox::new();
    put(s.l.join("X"), "a", 1);
    put(s.r.join("x"), "a", 1);
    let mut plan = s.plan();
    assert_eq!(plan.rows[0].action, Action::Conflict);
    plan.rows[0].choose(Action::Skip);
    plan.apply(&Progress::default()).unwrap();
    assert!(has_name(&s.r, "x"));
    let mut plan = s.plan();
    plan.rows[0].choose(Action::ToLeft);
    plan.apply(&Progress::default()).unwrap();
    assert!(has_name(&s.l, "x"));
}

#[cfg(target_os = "linux")]
#[test]
fn unicode_composition_is_equivalent_without_renaming_or_duplicate_paths() {
    let mut s = Sandbox::new();
    s.job.compare = Compare::Content;
    put(s.l.join("café/été"), "one", 1);
    put(s.r.join("cafe\u{301}/e\u{301}te\u{301}"), "one", 1);
    let plan = s.plan();
    assert_eq!(plan.rows.len(), 2);
    assert!(plan.rows.iter().all(|row| row.diff == Diff::Equal));
    plan.apply(&Progress::default()).unwrap();
    put(s.l.join("café/été"), "two", 3);
    put(s.r.join("cafe\u{301}/new"), "create", 4);
    s.sync();
    assert_eq!(read(s.r.join("cafe\u{301}/e\u{301}te\u{301}")), "two");
    assert!(!s.r.join("café").exists());
    assert_eq!(read(s.l.join("café/new")), "create");
    fs::remove_file(s.l.join("café/été")).unwrap();
    s.sync();
    assert!(!s.r.join("cafe\u{301}/e\u{301}te\u{301}").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn ambiguous_names_protect_children_and_preflight_detects_new_aliases() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    put(s.l.join("File"), "abc", 3);
    put(s.r.join("file"), "old", 1);
    let plan = s.plan();
    put(s.r.join("FILE"), "other", 4);
    assert!(plan.apply(&Progress::default()).is_err());
    assert_eq!(read(s.r.join("file")), "old");
    put(s.l.join("A/sub"), "first", 2);
    put(s.l.join("a/sub"), "second", 2);
    let mut plan = s.plan();
    assert_eq!(Totals::calculate(&plan.rows).conflicts, 5);
    for row in &mut plan.rows {
        row.choose(Action::ToRight);
        assert!(!row.active());
    }
    plan.apply(&Progress::default()).unwrap();
    assert!(!s.r.join("A").exists());
    assert_eq!(read(s.r.join("FILE")), "other");
}

#[test]
fn recheck_clears_hash_counter_but_keeps_transfer_metrics() {
    let mut s = Sandbox::new();
    s.job.compare = Compare::Content;
    put(s.l.join("hash"), "abcd", 1);
    let p = Progress::default();
    compare(s.job.clone(), &s.data, &p)
        .unwrap()
        .apply(&p)
        .unwrap();
    compare(s.job, &s.data, &p).unwrap();
    assert_eq!(p.read.load(Relaxed), 8);
    assert_eq!(p.bytes.load(Relaxed), 4);
    p.start_pass();
    assert_eq!(p.read.load(Relaxed), 0);
    assert_eq!(p.done.load(Relaxed), 0);
    assert_eq!(p.bytes.load(Relaxed), 0);
}

#[test]
fn temporary_exclusion_preserves_history_and_manual_choices() {
    let s = Sandbox::new();
    put(s.l.join("skip/note.md"), "before", 1);
    s.sync();
    fs::remove_file(s.l.join("skip/note.md")).unwrap();
    put(s.l.join("go"), "yes", 2);
    let mut plan = s.plan();
    let folder = plan
        .rows
        .iter()
        .position(|r| r.rel == Path::new("skip"))
        .unwrap();
    let file = plan
        .rows
        .iter()
        .position(|r| r.rel == Path::new("skip/note.md"))
        .unwrap();
    plan.rows[file].choose(Action::ToLeft);
    plan.rows[file].selected = false;
    let ids = [folder].into_iter().collect();
    plan.filter_selection(&ids, Selection::Exclude);
    assert_eq!(Totals::calculate(&plan.rows).omitted, 2);
    plan.filter_selection(&ids, Selection::Include);
    assert!(!plan.rows[file].selected);
    assert!(!plan.rows[file].omitted);
    assert_eq!(plan.rows[file].action, Action::ToLeft);
    plan.rows[file].choose(Action::DeleteRight);
    plan.filter_selection(&ids, Selection::Exclude);
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(read(s.r.join("go")), "yes");
    assert_eq!(read(s.r.join("skip/note.md")), "before");
    let fresh = s.plan();
    assert_eq!(fresh.rows[file].action, Action::DeleteRight);
    assert_eq!(Totals::calculate(&fresh.rows).omitted, 0);
}

#[test]
fn temporary_extension_filter_is_scoped_and_only_never_reactivates_other_omissions() {
    let mut s = Sandbox::new();
    let left = s._temp.path().join("l2");
    let right = s._temp.path().join("r2");
    put(left.join("new.png"), "pair 2", 1);
    fs::create_dir(&right).unwrap();
    s.job.pairs.push(Pair {
        left: left.to_string_lossy().into(),
        right: right.to_string_lossy().into(),
        ..Default::default()
    });
    put(s.l.join("folder/one.PNG"), "1", 1);
    put(s.l.join("folder/two.png"), "2", 2);
    put(s.l.join("folder/three.txt"), "3", 3);
    let mut plan = s.plan();
    let id = plan
        .rows
        .iter()
        .position(|r| r.rel == Path::new("folder/one.PNG"))
        .unwrap();
    plan.filter_selection(&[id].into_iter().collect(), Selection::Extension);
    assert_eq!(Totals::calculate(&plan.rows).omitted, 2);
    assert!(!plan.rows.last().unwrap().omitted);
    let dir = [0].into_iter().collect();
    plan.filter_selection(&dir, Selection::Only);
    assert_eq!(Totals::calculate(&plan.rows).omitted, 3);
    assert_eq!(Totals::calculate(&plan.rows).count, 2);
    plan.filter_selection(&dir, Selection::Reset);
    assert_eq!(Totals::calculate(&plan.rows).count, 5);
}

#[test]
fn temporary_exclusion_blocks_parent_rename() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    put(s.l.join("Docs/note"), "new", 2);
    put(s.r.join("docs/note"), "old", 1);
    let mut plan = s.plan();
    plan.filter_selection(&[1].into_iter().collect(), Selection::Exclude);
    let total = Totals::calculate(&plan.rows);
    assert_eq!((total.omitted, total.count), (2, 0));
    plan.apply(&Progress::default()).unwrap();
    assert!(has_name(&s.r, "docs"));
    assert_eq!(read(s.r.join("docs/note")), "old");
}

#[test]
fn scoped_sync_defers_first_run_suggestions_without_authorizing_deletion() {
    let mut s = Sandbox::new();
    put(s.l.join("a"), "a", 1);
    put(s.l.join("b"), "new", 4);
    put(s.r.join("b"), "old", 1);
    put(s.l.join("c"), "old", 1);
    put(s.r.join("c"), "new", 5);
    let empty = s._temp.path().join("empty");
    let absent = s._temp.path().join("missing");
    fs::create_dir(&empty).unwrap();
    s.job.pairs.push(Pair {
        left: empty.display().to_string(),
        right: absent.display().to_string(),
        ..Default::default()
    });
    let mut plan = s.plan();
    let ids = [0].into_iter().collect();
    let backup = plan.restrict_to(&ids);
    assert_eq!(Totals::calculate(&plan.rows).count, 1);
    assert_eq!(plan.new_roots().count(), 0);
    plan.restore_selection(backup);
    assert_eq!(Totals::calculate(&plan.rows).count, 3);
    assert_eq!(plan.new_roots().count(), 1);
    plan.restrict_to(&ids);
    plan.apply(&Progress::default()).unwrap();
    assert!(!absent.exists());
    let plan = s.plan();
    assert_eq!(plan.rows[1].action, Action::ToRight);
    assert_eq!(plan.rows[2].action, Action::ToLeft);
    assert_eq!(plan.pairs[0].history.len(), 1);
    assert_eq!(plan.pairs[0].deferred.len(), 2);
    s.job.filters.exclude = "b".into();
    let mut plan = s.plan();
    plan.filter_selection(&[1].into_iter().collect(), Selection::Only);
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(read(s.l.join("c")), "new");
    s.job.filters.exclude.clear();
    fs::remove_file(s.l.join("b")).unwrap();
    let plan = s.plan();
    assert_eq!(plan.rows[1].action, Action::Conflict);
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(read(s.r.join("b")), "old");
}

#[cfg(target_os = "linux")]
#[test]
fn batches_bound_bytes_and_count_and_respect_storage_and_opt_out() {
    use crate::storage::Medium;
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    let file = s.l.join("sample");
    File::create(&file).unwrap().set_len(1024 * 1024).unwrap();
    for (kind, eligible) in [
        (Medium::Nvme, true),
        (Medium::Ssd, true),
        (Medium::Ram, false),
        (Medium::Hdd, false),
        (Medium::Network, false),
    ] {
        let io = &mut s.job.pairs[0].local.io;
        io.left = Medium::Nvme;
        io.right = kind;
        let p = s.plan();
        assert_eq!(p.can_batch(&p.rows[0]), eligible);
    }
    s.job.pairs[0].local.io.right = Medium::Ssd;
    let p = s.plan();
    let rows = vec![&p.rows[0]; 260];
    assert_eq!(
        apply::batches(&p, &rows)
            .map(<[_]>::len)
            .collect::<Vec<_>>(),
        [128, 128, 4]
    );
    fs::write(file, b"").unwrap();
    let p = s.plan();
    let rows = vec![&p.rows[0]; 2049];
    assert_eq!(
        apply::batches(&p, &rows)
            .map(<[_]>::len)
            .collect::<Vec<_>>(),
        [2048, 1]
    );
    s.job.pairs[0].local.io.per_file_flush = true;
    let p = s.plan();
    assert!(!p.can_batch(&p.rows[0]));
    s.job.pairs[0].local.io.per_file_flush = false;
    s.job.pairs[0].local.io.right = Medium::Network;
    let p = s.plan();
    assert!(!p.can_batch(&p.rows[0]));
}

#[test]
fn copy_to_uses_visible_children_and_keeps_the_sync_preview_intact() {
    let mut s = Sandbox::new();
    s.job.verify = true;
    s.job.compare = Compare::Content;
    s.job.filters.ignores[0] = true;
    put(s.l.join("tree/a.txt"), "text", 1);
    put(s.l.join("tree/nested/b"), "b", 3);
    put(s.l.join("tree/skip"), "skip", 3);
    put(s.l.join("tree/.cache/local"), "ignored", 3);
    let out = s._temp.path().join("third");
    fs::create_dir(&out).unwrap();
    let mut plan = s.plan();
    let skip = plan
        .rows
        .iter()
        .position(|r| r.rel == Path::new("tree/skip"))
        .unwrap();
    plan.filter_selection(&[skip].into_iter().collect(), Selection::Exclude);
    let ids = plan.copy_selection(&[0].into_iter().collect());
    let query = CopyTo {
        destination: out.display().to_string(),
        ..Default::default()
    };
    let total = plan.copy_totals(&ids, &query);
    assert_eq!((total.count, total.bytes), (4, 5));
    let p = Progress::default();
    let done = plan.copy_to(&ids, &query, &p).unwrap();
    assert_eq!(done.count, 4);
    assert_eq!(p.verified.load(Relaxed), 5);
    assert_eq!(read(out.join("tree/a.txt")), "text");
    assert_eq!(read(out.join("tree/nested/b")), "b");
    assert!(!out.join("tree/.cache").exists());
    assert!(!out.join("tree/skip").exists());
    assert!(!s.r.join("tree").exists());
    assert!(!plan.pairs[0].file.exists());
    assert!(plan.rows[skip].omitted);
    put(out.join("tree/a.txt"), "external", 7);
    assert!(plan.copy_to(&ids, &query, &Progress::default()).is_err());
    assert_eq!(read(out.join("tree/a.txt")), "external");
    plan.copy_to(
        &ids,
        &CopyTo {
            overwrite: true,
            ..query.clone()
        },
        &Progress::default(),
    )
    .unwrap();
    assert_eq!(read(out.join("tree/a.txt")), "text");
    put(s.l.join(".gitignore"), "tree/a.txt", 12);
    assert!(
        plan.copy_to(
            &ids,
            &CopyTo {
                relative: false,
                ..query
            },
            &Progress::default()
        )
        .is_err()
    );
    assert!(!out.join("a.txt").exists());
}

#[test]
fn external_copy_preflights_all_pairs_and_rejects_overlapping_or_colliding_paths() {
    let mut s = Sandbox::new();
    let out = s._temp.path().join("export");
    let left = s._temp.path().join("second-left");
    let right = s._temp.path().join("second-right");
    fs::create_dir(&out).unwrap();
    fs::create_dir(&left).unwrap();
    s.job.pairs.push(Pair {
        left: left.display().to_string(),
        right: right.display().to_string(),
        ..Default::default()
    });
    put(s.r.join("folder/a.txt"), "one", 1);
    put(right.join("other/A.txt"), "two", 3);
    let plan = s.plan();
    let ids: Vec<_> = (0..plan.rows.len()).collect();
    let mut query = CopyTo {
        side: 1,
        relative: false,
        destination: out.display().to_string(),
        overwrite: true,
        ..Default::default()
    };
    assert!(plan.copy_to(&ids, &query, &Progress::default()).is_err());
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
    query.relative = true;
    plan.copy_to(&ids, &query, &Progress::default()).unwrap();
    assert_eq!(read(out.join("folder/a.txt")), "one");
    assert_eq!(read(out.join("other/A.txt")), "two");
    query.destination = s.r.join("folder").display().to_string();
    assert!(plan.copy_to(&ids, &query, &Progress::default()).is_err());
    query.destination = out.display().to_string();
    query.relative = false;
    let first = plan.copy_selection(&[0].into_iter().collect());
    plan.copy_to(&first, &query, &Progress::default()).unwrap();
    assert_eq!(read(out.join("a.txt")), "one");
    put(s.r.join("folder/a.txt"), "changed", 9);
    assert!(plan.copy_to(&first, &query, &Progress::default()).is_err());
    assert_eq!(read(out.join("a.txt")), "one");
}

#[test]
fn imported_limits_match_one_complete_side_and_keep_native_protection() {
    let mut s = Sandbox::new();
    let cfg = s._temp.path().join("limits.ffs_gui");
    fs::write(
        &cfg,
        format!(
            r#"<FreeFileSync XmlType="GUI" XmlFormat="23">
    <Compare><Variant>Size</Variant></Compare>
    <Synchronize><Variant>Mirror</Variant><DeletionPolicy>Permanent</DeletionPolicy></Synchronize>
    <Filter><SizeMin Unit="Byte">3</SizeMin><Exclude><Item>q?z</Item></Exclude></Filter>
    <FolderPairs><Pair><Left>{}</Left><Right>{}</Right>
    <Filter><SizeMax Unit="Byte">5</SizeMax></Filter></Pair></FolderPairs></FreeFileSync>"#,
            s.l.display(),
            s.r.display()
        ),
    )
    .unwrap();
    s.job = Job::load(&cfg).unwrap();
    for (name, left, right) in [
        ("left", "333", "1"),
        ("right", "1", "55555"),
        ("neither", "1", "666666"),
        ("q/z", "4444", "1"),
        ("q_z", "4444", "1"),
    ] {
        put(s.l.join(name), left, 1);
        put(s.r.join(name), right, 1);
    }
    let plan = s.plan();
    assert_eq!(
        plan.rows
            .iter()
            .map(|r| r.rel.as_path())
            .collect::<Vec<_>>(),
        ["left", "q/z", "right"].map(Path::new)
    );
    plan.apply(&Progress::default()).unwrap();
    for (name, expected) in [
        ("left", "333"),
        ("right", "1"),
        ("neither", "666666"),
        ("q/z", "4444"),
        ("q_z", "1"),
    ] {
        assert_eq!(read(s.r.join(name)), expected);
    }
    s.job.filters.min_kb = 1;
    assert!(s.plan().rows.is_empty());
    assert!(crate::migration::export::document(&s.job, false).is_err());
}

#[test]
fn imported_date_uses_preview_time_and_same_side_as_size() {
    use chrono::TimeZone;
    let mut s = Sandbox::new();
    let at = chrono::Local
        .with_ymd_and_hms(2024, 1, 12, 12, 0, 0)
        .single()
        .unwrap();
    s.job.pairs[0].local.masks = Some(crate::model::Masks {
        include: "*".into(),
        time: Some(crate::model::Period::Today),
        min: Some(3),
        ..Default::default()
    });
    for (name, new) in [("time_only", "1"), ("both", "4444")] {
        put(s.l.join(name), "old", 0);
        put(s.r.join(name), new, 0);
        File::options()
            .write(true)
            .open(s.r.join(name))
            .unwrap()
            .set_modified(at.into())
            .unwrap();
    }
    let plan = compare_at(s.job, &s.data, &Progress::default(), at).unwrap();
    assert_eq!(plan.rows.len(), 1);
    assert_eq!(plan.rows[0].rel, Path::new("both"));
}

#[test]
fn legacy_update_and_ambiguous_direction_match_freefilesync() {
    let mut s = Sandbox::new();
    let cfg = s._temp.path().join("old.ffs_gui");
    let xml = format!(
        r#"<FreeFileSync XmlType="GUI" XmlFormat="18">
        <Gui><GridViewType>Action</GridViewType></Gui>
        <Compare><Variant>Content</Variant></Compare>
        <Synchronize><Variant>Update</Variant><DeletionPolicy>RecycleBin</DeletionPolicy></Synchronize>
        <FolderPairs><Pair><Left>{}</Left><Right>{}</Right></Pair></FolderPairs></FreeFileSync>"#,
        s.l.display(),
        s.r.display()
    );
    put(s.l.join("edit"), "abc", 1);
    put(s.r.join("edit"), "def", 1);
    put(s.r.join("extra"), "keep", 3);
    fs::write(&cfg, &xml).unwrap();
    s.job = Job::load(&cfg).unwrap();
    assert!(s.job.migration.as_ref().unwrap().action_view);
    assert!(!s.job.tracks_history());
    let plan = s.plan();
    assert_eq!(plan.rows[0].action, Action::ToRight);
    assert_eq!(plan.rows[1].action, Action::Skip);
    fs::write(&cfg, xml.replace("Content", "TimeAndSize")).unwrap();
    s.job = Job::load(&cfg).unwrap();
    put(s.r.join("edit"), "different size", 1);
    assert_eq!(s.plan().rows[0].action, Action::Conflict);
    let fresh = s._temp.path().join("new.ffs_gui");
    crate::migration::export::save(&s.job, &fresh).unwrap();
    s.job = Job::load(&fresh).unwrap();
    assert_eq!(s.plan().rows[0].action, Action::Conflict);
    put(s.r.join("edit"), "other", 5);
    assert_eq!(s.plan().rows[0].action, Action::Skip);
    fs::write(
        &cfg,
        xml.replace(
            "<Variant>Update</Variant>",
            "<Variant>Mirror</Variant><DetectMovedFiles>true</DetectMovedFiles>",
        ),
    )
    .unwrap();
    let mirror = Job::load(&cfg).unwrap();
    assert_eq!(mirror.changes_for(0).unwrap().0, [[Direction::Right; 3]; 2]);
}

#[test]
fn bulk_rename_uses_sorted_ids_and_preflights_the_whole_batch() {
    let mut s = Sandbox::new();
    s.job.compare = Compare::Content;
    put(s.l.join("a.txt"), "AAA", 1);
    put(s.l.join("b.txt"), "BBB", 1);
    s.sync();
    let plan = s.plan();
    let db = fs::read(&plan.pairs[0].file).unwrap();
    let mut request = EditRequest {
        mode: EditMode::Rename,
        sides: [true, true],
        pattern: "{nnn}-{stem}{ext}".into(),
        first: 7,
        template: true,
        ..Default::default()
    };
    let edits = plan.preview_edits(&[1, 0], &request).unwrap();
    assert_eq!(edits.items.len(), 4);
    put(s.r.join("008-A.txt"), "taken", 0);
    let p = Progress::default();
    assert!(plan.apply_edits(&edits, &p).is_err());
    assert_eq!(p.done.load(Relaxed), 0);
    fs::remove_file(s.r.join("008-A.txt")).unwrap();
    put(s.r.join("a.txt"), "BAD", 1);
    assert!(plan.apply_edits(&edits, &p).is_err());
    assert_eq!(p.done.load(Relaxed), 0);
    put(s.r.join("a.txt"), "AAA", 1);
    plan.apply_edits(&edits, &p).unwrap();
    for root in [&s.l, &s.r] {
        assert_eq!(read(root.join("007-b.txt")), "BBB");
        assert_eq!(read(root.join("008-a.txt")), "AAA");
    }
    assert_eq!(fs::read(&plan.pairs[0].file).unwrap(), db);
    for invalid in [
        "{ext}",
        "../parent",
        "a/b",
        "CON.txt",
        "  LPT¹.log  ",
        ".shadowfilesync",
        "x.sfs_tmp",
        "{?}",
        "",
        "..",
        "abc.",
    ] {
        request.pattern = invalid.into();
        assert!(plan.preview_edits(&[0, 1], &request).is_err(), "{invalid}");
    }
}

#[test]
fn manual_removal_blocks_protected_or_unexpected_descendants_before_writes() {
    let s = Sandbox::new();
    put(s.l.join("photos/a"), "left", 1);
    put(s.l.join("photos/nested/b"), "more", 1);
    s.sync();
    let plan = s.plan();
    let request = EditRequest {
        mode: EditMode::Remove,
        sides: [true, false],
        ..Default::default()
    };
    let edits = plan.preview_edits(&[0], &request).unwrap();
    assert_eq!(edits.items.len(), 4);
    let p = Progress::default();
    put(s.l.join("photos/nested/late"), "unexpected", 1);
    assert!(plan.apply_edits(&edits, &p).is_err());
    assert_eq!(p.done.load(Relaxed), 0);
    fs::remove_file(s.l.join("photos/nested/late")).unwrap();
    let mut partial = s.plan();
    partial.rows[1].omitted = true;
    let protected = partial.preview_edits(&[0], &request).unwrap();
    assert!(partial.apply_edits(&protected, &p).is_err());
    assert_eq!(p.done.load(Relaxed), 0);
    plan.apply_edits(&edits, &p).unwrap();
    assert_eq!(p.done.load(Relaxed), 4);
    assert!(!s.l.join("photos").exists());
    assert_eq!(read(s.r.join("photos/a")), "left");
    assert_eq!(read(s.r.join("photos/nested/b")), "more");
    assert_eq!(s.plan().rows[0].action, Action::DeleteRight);
}

#[test]
fn manual_single_name_is_literal_and_links_are_never_followed() {
    let mut s = Sandbox::new();
    s.job.links = LinkMode::Direct;
    put(s.l.join("draft"), "safe", 1);
    let plan = s.plan();
    let request = EditRequest {
        mode: EditMode::Rename,
        sides: [true, false],
        pattern: "{name}.txt".into(),
        ..Default::default()
    };
    let edits = plan.preview_edits(&[0], &request).unwrap();
    plan.apply_edits(&edits, &Progress::default()).unwrap();
    let actual = s.l.join("{name}.txt");
    assert_eq!(read(actual.clone()), "safe");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&actual, s.l.join("alias")).unwrap();
        let plan = s.plan();
        let request = EditRequest {
            mode: EditMode::Remove,
            sides: [true, false],
            ..Default::default()
        };
        let edits = plan.preview_edits(&[0], &request).unwrap();
        plan.apply_edits(&edits, &Progress::default()).unwrap();
        assert_eq!(read(actual), "safe");
        assert!(!s.l.join("alias").is_symlink());
    }
}

#[test]
fn exact_pairs_share_reads_and_preserve_independent_history_after_late_difference() {
    use crate::storage::Medium;
    let mut s = Sandbox::new();
    s.job.exact_content = true;
    s.job.compare = Compare::Content;
    let io = &mut s.job.pairs[0].local.io;
    io.left = Medium::Nvme;
    io.right = Medium::Ssd;
    io.workers = 4;
    io.buffer_kib = 64;
    let mut total = 0;
    for (i, len) in [0, 1, 32768, 32769, 1048576, 1048591, 1050001, 2134567]
        .into_iter()
        .enumerate()
    {
        let bytes = vec![i as u8; len];
        fs::write(s.l.join(i.to_string()), &bytes).unwrap();
        fs::write(s.r.join(i.to_string()), &bytes).unwrap();
        total += len as u64 * 2;
    }
    let p = Progress::default();
    let plan = compare(s.job.clone(), &s.data, &p).unwrap();
    assert_eq!(p.read.load(Relaxed), total);
    assert!(plan.rows.iter().all(|row| row.diff == Diff::Equal));
    plan.apply(&p).unwrap();
    for (i, offset) in [(3, 32768), (4, 0), (5, 1048590), (6, 70001)] {
        let path = s.l.join(i.to_string());
        let mut data = fs::read(&path).unwrap();
        data[offset] ^= 1;
        fs::write(path, data).unwrap();
    }
    let plan = s.plan();
    assert_eq!(Totals::calculate(&plan.rows).right, 4);
    for row in &plan.rows {
        for (side, root) in [&s.l, &s.r].iter().enumerate() {
            assert_eq!(
                row.sides[side].as_ref().unwrap().hash,
                Some(transfer::digest(&fs::read(root.join(&row.rel)).unwrap()))
            );
        }
    }
    plan.apply(&Progress::default()).unwrap();
    s.job.exact_content = false;
    assert!(s.plan().rows.iter().all(|r| r.diff == Diff::Equal));
}

#[test]
fn invalid_future_dates_do_not_direct_a_first_sync_and_imports_use_seconds() {
    let mut s = Sandbox::new();
    put(s.l.join("x"), "a", 0);
    put(s.r.join("x"), "b", 0);
    let file = File::options().write(true).open(s.l.join("x")).unwrap();
    file.set_modified(SystemTime::now() + Duration::from_secs(400 * 86400))
        .unwrap();
    assert_eq!(s.plan().rows[0].action, Action::Conflict);
    file.set_modified(UNIX_EPOCH + Duration::from_millis(1700000000520))
        .unwrap();
    assert_eq!(s.plan().rows[0].action, Action::ToRight);
    s.job.migration = Some(Default::default());
    assert_eq!(s.plan().rows[0].diff, Diff::Equal);
}

#[test]
fn continue_keeps_failed_files_and_deletions_pending_but_commits_other_history() {
    let mut s = Sandbox::new();
    s.job.continue_on_error = true;
    s.job.compare = Compare::Content;
    for file in ["bad", "good", "obsolete"] {
        put(s.l.join(file), "old", 0);
    }
    s.sync();
    fs::remove_file(s.l.join("obsolete")).unwrap();
    put(s.l.join("good"), "ready", 5);
    put(s.l.join("bad"), "AAA", 2);
    let plan = s.plan();
    put(s.l.join("bad"), "BBB", 2);
    let p = Progress::default();
    assert!(plan.apply(&p).is_err());
    assert_eq!(p.done.load(Relaxed), 1);
    assert!(
        p.file_errors
            .lock()
            .unwrap()
            .contains_key(&(0, PathBuf::from("bad")))
    );
    assert_eq!(read(s.r.join("good")), "ready");
    assert_eq!(read(s.r.join("bad")), "old");
    assert_eq!(read(s.r.join("obsolete")), "old");
    let retry = s.plan();
    assert_eq!(
        retry.rows.iter().map(|r| r.action).collect::<Vec<_>>(),
        [Action::ToRight, Action::Skip, Action::DeleteRight]
    );
    p.start_pass();
    assert!(p.file_errors.lock().unwrap().is_empty());
    retry.apply(&p).unwrap();
    assert_eq!(read(s.r.join("bad")), "BBB");
    assert!(!s.r.join("obsolete").exists());
}

#[test]
fn existing_ffs_locks_protect_both_roots_and_are_never_replaced() {
    let mut s = Sandbox::new();
    s.job.continue_on_error = true;
    put(s.l.join("photo"), "data", 0);
    let plan = s.plan();
    for lock in [s.l.join("sync.ffs_lock"), s.r.join(".sync.ffs_lock")] {
        fs::write(&lock, b"occupied").unwrap();
        let error = plan.apply(&Progress::default()).err().unwrap();
        assert!(error.to_string().contains("FreeFileSync"));
        assert!(!s.r.join("photo").exists());
        assert_eq!(fs::read(&lock).unwrap(), b"occupied");
        fs::remove_file(lock).unwrap();
    }
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(read(s.r.join("photo")), "data");
}

#[test]
fn soft_exceptions_preserve_choices_and_cannot_override_ignores() {
    let mut s = Sandbox::new();
    s.job.filters.min_kb = 1;
    s.job.filters.ignores[0] = true;
    s.job.compare = Compare::Content;
    s.job.mode = Mode::Mirror;
    put(s.l.join("large"), &"x".repeat(4096), 1);
    put(s.l.join("nested/small"), "abc", 1);
    put(s.r.join("nested/small"), "def", 1);
    put(s.l.join("nested/hard"), "abc", 1);
    put(s.l.join(".gitignore"), "hard\n", 1);
    put(s.r.join("stale"), "keep", 1);
    let mut plan = s.plan();
    assert_eq!(plan.rows.len(), 1);
    plan.rows[0].choose(Action::Skip);
    let select = |plan: &Plan, name: &str| {
        [plan
            .excluded
            .iter()
            .position(|e| e.path == Path::new(name))
            .unwrap()]
        .into_iter()
        .collect()
    };
    let p = Progress::default();
    assert!(
        plan.include_filtered(&select(&plan, "nested/hard"), &p)
            .is_err()
    );
    let ids = select(&plan, "nested/small");
    assert_eq!(plan.include_filtered(&ids, &p).unwrap(), [1]);
    assert_eq!(p.read.load(Relaxed), 6);
    assert_eq!(plan.rows[0].action, Action::Skip);
    let admitted = &mut plan.rows[1];
    assert!(admitted.included_by_user && !admitted.active());
    assert_eq!(admitted.action, Action::ToRight);
    admitted.selected = true;
    put(s.r.join("nested/.gitignore"), "small\n", 2);
    assert!(plan.apply(&p).is_err());
    assert_eq!(read(s.r.join("nested/small")), "def");
    fs::remove_file(s.r.join("nested/.gitignore")).unwrap();
    plan.apply(&p).unwrap();
    assert_eq!(read(s.r.join("nested/small")), "abc");
    assert_eq!(read(s.r.join("stale")), "keep");
    assert!(!s.r.join("large").exists());
    assert_eq!(s.plan().rows.len(), 1);
}

#[test]
fn failed_soft_exception_leaves_entire_preview_intact() {
    let mut s = Sandbox::new();
    s.job.pairs[0].local.masks = Some(crate::model::Masks {
        include: "*".into(),
        min: Some(20),
        ..Default::default()
    });
    for name in ["a", "b"] {
        put(s.r.join(name), "small", 1);
    }
    let mut plan = s.plan();
    assert!(plan.rows.is_empty());
    fs::remove_file(s.r.join("b")).unwrap();
    assert!(
        plan.include_filtered(&[0, 1].into_iter().collect(), &Progress::default())
            .is_err()
    );
    assert!(plan.rows.is_empty());
    assert_eq!(plan.excluded.len(), 2);
    assert_eq!(
        plan.include_filtered(&[0].into_iter().collect(), &Progress::default())
            .unwrap(),
        [0]
    );
    assert!(!plan.rows[0].active());
    assert_eq!(plan.excluded.len(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn manual_rename_preflights_case_aliases_even_for_dangling_links() {
    let s = Sandbox::new();
    for name in ["first", "second"] {
        put(s.l.join(name), "keep", 1);
    }
    let plan = s.plan();
    let edits = plan
        .preview_edits(
            &[0, 1],
            &EditRequest {
                mode: EditMode::Rename,
                sides: [true, false],
                pattern: "{name}-new".into(),
                template: true,
                ..Default::default()
            },
        )
        .unwrap();
    std::os::unix::fs::symlink("missing", s.l.join("SECOND")).unwrap();
    let p = Progress::default();
    assert!(plan.apply_edits(&edits, &p).is_err());
    assert_eq!(p.done.load(Relaxed), 0);
    assert!(s.l.join("SECOND").is_symlink());
    assert!(s.l.join("first").is_file());
}

#[cfg(unix)]
#[test]
fn imported_time_links_preserve_mtime_and_reject_changed_targets_or_times() {
    use std::os::unix::fs::symlink;
    let mut s = Sandbox::new();
    let left = s.l.join("link");
    let right = s.r.join("link");
    let outside = s._temp.path().join("outside");
    put(outside.clone(), "untouched", 400);
    let original = fs::metadata(&outside).unwrap().modified().unwrap();
    symlink(&outside, &left).unwrap();
    symlink("missing", &right).unwrap();
    let set = |path: &Path, sec: u64| {
        links::set_time(path, UNIX_EPOCH + Duration::from_secs(1_700_000_000 + sec)).unwrap();
    };
    set(&left, 10);
    set(&right, 9);
    s.job.links = LinkMode::Direct;
    s.job.tolerance = 2;
    assert_eq!(s.plan().rows[0].diff, Diff::Different);
    s.job.migration = Some(Default::default());
    assert_eq!(s.plan().rows[0].diff, Diff::Equal);
    s.job.compare = Compare::Size;
    assert_eq!(s.plan().rows[0].diff, Diff::Different);
    s.job.compare = Compare::Content;
    assert_eq!(s.plan().rows[0].diff, Diff::Different);
    s.job.compare = Compare::Time;
    set(&left, 40);
    let plan = s.plan();
    assert_eq!(plan.rows[0].diff, Diff::NewLeft);
    assert_eq!(plan.rows[0].action, Action::ToRight);
    set(&left, 60);
    assert!(plan.apply(&Progress::default()).is_err());
    assert_eq!(fs::read_link(&right).unwrap(), Path::new("missing"));
    s.sync();
    assert_eq!(fs::read_link(&right).unwrap(), outside);
    assert_eq!(
        fs::symlink_metadata(&right).unwrap().modified().unwrap(),
        fs::symlink_metadata(&left).unwrap().modified().unwrap()
    );
    assert_eq!(s.plan().rows[0].diff, Diff::Equal);
    set(&right, 120);
    assert_eq!(s.plan().rows[0].action, Action::ToLeft);
    s.sync();
    assert_eq!(s.plan().rows[0].diff, Diff::Equal);
    assert_eq!(
        fs::metadata(&outside).unwrap().modified().unwrap(),
        original
    );
}

#[test]
#[ignore = "requires FFS_REFERENCE pointing to a FreeFileSync binary and a desktop session"]
fn reference_waits_for_shadow_writer() {
    use std::{process::Command, thread, time::Instant};
    let mut s = Sandbox::new();
    let home = s._temp.path();
    s.job.mode = Mode::Mirror;
    s.job.protection.deletion = crate::model::Deletion::Permanent;
    let batch = home.join("test.ffs_batch");
    crate::migration::export::save(&s.job, &batch).unwrap();
    put(s.l.join("queued"), "after unlock", 0);
    let p = Progress::default();
    let guard = dir_lock::Writers::hold([&s.r.canonicalize().unwrap()], &p).unwrap();
    p.toggle_pause();
    let marker = s.r.join("sync.ffs_lock");
    let initial = fs::read(&marker).unwrap();
    let mut child = Command::new(std::env::var_os("FFS_REFERENCE").expect("set FFS_REFERENCE"))
        .arg(&batch)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_DATA_HOME", home.join("data"))
        .spawn()
        .unwrap();
    let start = Instant::now();
    // Longer than the reference application's abandoned lock interval.
    while start.elapsed() < Duration::from_secs(16) {
        if child.try_wait().unwrap().is_some() || s.r.join("queued").exists() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("reference wrote or exited before lock release");
        }
        thread::sleep(Duration::from_millis(100));
    }
    let active = fs::read(&marker).unwrap();
    drop(guard);
    let status = loop {
        if let Some(exit) = child.try_wait().unwrap() {
            break exit;
        }
        if start.elapsed() > Duration::from_secs(35) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("reference failed to resume after release");
        }
        thread::sleep(Duration::from_millis(100));
    };
    assert!(active.starts_with(&initial) && active.len() > initial.len());
    assert!(status.success(), "{status:?}");
    assert_eq!(read(s.r.join("queued")), "after unlock");
    assert!(!marker.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn cloned_or_buffered_small_files_remain_independent_and_verifiable() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.verify = true;
    let bytes = vec![247; 4103];
    fs::write(s.l.join("a"), &bytes).unwrap();
    let progress = Progress::default();
    let mut plan = s.plan();
    // Exercise the fallback on tmpfs and other non-cloning filesystems.
    plan.pairs[0].policy.reflink = true;
    plan.apply(&progress).unwrap();
    assert_eq!(progress.verified.load(Relaxed), bytes.len() as u64);
    fs::write(s.l.join("a"), "edited").unwrap();
    assert_eq!(fs::read(s.r.join("a")).unwrap(), bytes);
    fs::write(s.r.join("a"), "other").unwrap();
    assert_eq!(fs::read(s.l.join("a")).unwrap(), b"edited");
}

#[test]
fn swapping_paths_keeps_edits_deletions_and_original_baseline_orientation() {
    let mut s = Sandbox::new();
    s.job.tolerance = 2;
    put(s.l.join("edited"), "old", 0);
    put(s.r.join("edited"), "old", 1);
    put(s.l.join("gone"), "gone", 1);
    s.sync();
    let file = s.plan().pairs[0].file.clone();
    s.job.pairs[0].swap_paths();
    fs::remove_file(s.l.join("gone")).unwrap();
    put(s.r.join("edited"), "updated on reversed left", 9);
    let plan = s.plan();
    assert_eq!(plan.pairs[0].file, file);
    assert_eq!(plan.rows[0].action, Action::ToRight);
    assert_eq!(plan.rows[1].action, Action::DeleteLeft);
    plan.apply(&Progress::default()).unwrap();
    assert!(!s.r.join("gone").exists() && !s.l.join("gone").exists());
    assert_eq!(read(s.l.join("edited")), "updated on reversed left");
    put(s.l.join("new"), "new", 12);
    s.sync();
    s.job.pairs[0].swap_paths();
    fs::remove_file(s.r.join("new")).unwrap();
    let plan = s.plan();
    assert_eq!(plan.pairs[0].file, file);
    assert_eq!(plan.rows[1].action, Action::DeleteLeft);
    assert_eq!(fs::read_dir(s.data.join("state")).unwrap().count(), 1);
}

#[test]
fn reverse_history_appearing_after_preview_invalidates_old_plan() {
    let mut s = Sandbox::new();
    put(s.l.join("pending"), "not agreed", 4);
    let stale = s.plan();
    s.job.pairs[0].swap_paths();
    let reverse = s.plan();
    history::Snapshot::default()
        .save(&reverse.pairs[0].file)
        .unwrap();
    let error = stale.apply(&Progress::default()).err().unwrap();
    assert!(error.to_string().contains("历史"));
    assert!(!s.r.join("pending").exists());
    history::Snapshot::default()
        .save(&stale.pairs[0].file)
        .unwrap();
    let error = compare(s.job, &s.data, &Progress::default()).err().unwrap();
    assert!(error.to_string().contains("两个方向"));
}

#[test]
fn swapped_deferred_records_are_not_promoted_to_a_common_baseline() {
    let mut s = Sandbox::new();
    put(s.l.join("unresolved"), "newer", 9);
    put(s.r.join("unresolved"), "older", 1);
    let mut plan = s.plan();
    plan.rows[0].selected = false;
    plan.apply(&Progress::default()).unwrap();
    s.job.pairs[0].swap_paths();
    let plan = s.plan();
    assert_eq!(plan.rows[0].action, Action::ToLeft);
    assert_eq!(plan.pairs[0].deferred.len(), 1);
    fs::remove_file(s.r.join("unresolved")).unwrap();
    assert_eq!(s.plan().rows[0].action, Action::Conflict);
}

#[test]
fn legacy_link_preferences_and_overrides_round_trip() {
    let old = r#"{"direct_links":true,"pairs":[{"left":"A","right":"B","local":{"direct_links":false}}]}"#;
    let mut job: Job = serde_json::from_str(old).unwrap();
    assert_eq!(job.links, LinkMode::Direct);
    assert_eq!(job.links_for(0), LinkMode::Exclude);
    job.pairs[0].local.links = Some(LinkMode::Follow);
    let serialized = serde_json::to_string(&job).unwrap();
    assert_eq!(job, serde_json::from_str(&serialized).unwrap());
    assert!(!job.allow_external_links);
}

#[cfg(unix)]
mod following {
    use super::*;
    use std::os::unix::fs::symlink;

    fn sample() -> (Sandbox, PathBuf) {
        let mut s = Sandbox::new();
        s.job.links = LinkMode::Follow;
        s.job.allow_external_links = true;
        s.job.mode = Mode::Mirror;
        s.job.compare = Compare::Content;
        s.job.exact_content = true;
        s.job.verify = true;
        let external = s._temp.path().join("outside");
        fs::create_dir(&external).unwrap();
        (s, external)
    }

    #[test]
    fn follows_files_and_directories_and_propagates_two_way_changes() {
        let (mut s, ext) = sample();
        s.job.mode = Mode::TwoWay;
        put(ext.join("x"), "first", 1);
        put(ext.join("tree/sub/one"), "one", 1);
        symlink(ext.join("x"), s.l.join("alias")).unwrap();
        symlink(ext.join("tree"), s.l.join("photos")).unwrap();
        s.sync();
        assert_eq!(read(s.r.join("photos/sub/one")), "one");
        assert!(!s.r.join("photos").is_symlink());
        assert!(!s.r.join("alias").is_symlink());
        assert_eq!(read(s.r.join("alias")), "first");
        assert!(s.plan().rows.iter().all(|r| r.diff == Diff::Equal));
        put(s.r.join("alias"), "other", 2);
        put(s.r.join("photos/new/deeper"), "added", 3);
        fs::remove_file(s.r.join("photos/sub/one")).unwrap();
        let plan = s.plan();
        let ext_canon = ext.canonicalize().unwrap_or_else(|_| ext.clone());
        assert!(plan.external_writes().contains(ext_canon.as_path()));
        plan.apply(&Progress::default()).unwrap();
        assert_eq!(read(ext.join("x")), "other");
        assert_eq!(read(ext.join("tree/new/deeper")), "added");
        assert!(!ext.join("tree/sub/one").exists());
        assert!(s.l.join("alias").is_symlink());
        assert!(s.l.join("photos").is_symlink());
        assert!(s.plan().rows.iter().all(|r| r.diff == Diff::Equal));
        let old = versions::list(&s.job, 0, &s.data).unwrap();
        let nested = old
            .iter()
            .find(|v| v.name() == Path::new("photos/sub/one"))
            .unwrap();
        let restored = nested.restore(&s.data, &Progress::default()).unwrap();
        let s_l = s.l.canonicalize().unwrap_or_else(|_| s.l.clone());
        assert!(restored.starts_with(&s_l) && !restored.starts_with(s_l.join("photos")));
        assert_eq!(read(restored), "one");
        assert!(!ext.join("tree/sub/one").exists());
        let v = old.iter().find(|v| v.name() == Path::new("alias")).unwrap();
        assert_eq!(
            read(v.restore(&s.data, &Progress::default()).unwrap()),
            "first"
        );
        assert_eq!(read(ext.join("x")), "other");
    }

    #[test]
    fn remove_links_only_even_if_descendants_are_selected() {
        for permanent in [false, true] {
            let (mut s, ext) = sample();
            if permanent {
                s.job.protection.deletion = crate::model::Deletion::Permanent;
            }
            put(ext.join("a"), "safe", 1);
            put(ext.join("dir/sub/b"), "keep", 1);
            symlink(ext.join("a"), s.r.join("file")).unwrap();
            symlink(ext.join("dir"), s.r.join("tree")).unwrap();
            let mut plan = s.plan();
            assert!(plan.external_writes().is_empty());
            for row in &mut plan.rows {
                row.choose(Action::DeleteRight);
            }
            assert_eq!(Totals::calculate(&plan.rows).remove, 2);
            let totals = plan.apply(&Progress::default()).unwrap();
            assert_eq!(totals.remove, 2);
            assert!(!s.r.join("file").is_symlink());
            assert!(!s.r.join("tree").is_symlink());
            assert_eq!(read(ext.join("a")), "safe");
            assert_eq!(read(ext.join("dir/sub/b")), "keep");
            if !permanent {
                let old = versions::list(&s.job, 0, &s.data).unwrap();
                assert_eq!(old.len(), 2);
                for v in old {
                    assert!(
                        v.restore(&s.data, &Progress::default())
                            .unwrap()
                            .is_symlink()
                    );
                }
            }
        }
    }

    #[test]
    fn followed_directory_manual_delete_and_copy_to() {
        let (s, ext) = sample();
        put(ext.join("sub/x"), "keep", 1);
        fs::create_dir(s.l.join("folder")).unwrap();
        symlink(&ext, s.l.join("folder/tree")).unwrap();
        let plan = s.plan();
        let dest = s._temp.path().join("export");
        fs::create_dir(&dest).unwrap();
        let ids = plan.copy_selection(&[0].into());
        let mut request = CopyTo {
            destination: ext.display().to_string(),
            ..Default::default()
        };
        assert!(plan.copy_to(&ids, &request, &Progress::default()).is_err());
        request.destination = dest.display().to_string();
        plan.copy_to(&ids, &request, &Progress::default()).unwrap();
        assert_eq!(read(dest.join("folder/tree/sub/x")), "keep");
        assert!(!dest.join("folder/tree").is_symlink());
        let edits = plan
            .preview_edits(
                &ids,
                &EditRequest {
                    mode: EditMode::Remove,
                    sides: [true, false],
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(edits.items.len(), 2);
        plan.apply_edits(&edits, &Progress::default()).unwrap();
        assert!(!s.l.join("folder").exists());
        assert_eq!(read(ext.join("sub/x")), "keep");
    }

    #[test]
    fn rejects_retargeting_replacements_cycles_and_multiple_writes() {
        let (s, ext) = sample();
        put(s.l.join("tree/a"), "next", 1);
        put(ext.join("one/a"), "test", 1);
        put(ext.join("two/a"), "test", 1);
        let link = s.r.join("tree");
        symlink(ext.join("one"), &link).unwrap();
        let plan = s.plan();
        fs::remove_file(&link).unwrap();
        symlink(ext.join("two"), &link).unwrap();
        assert!(plan.apply(&Progress::default()).is_err());
        assert_eq!(read(ext.join("two/a")), "test");
        let plan = s.plan();
        fs::rename(ext.join("two"), ext.join("moved")).unwrap();
        put(ext.join("two/a"), "test", 1);
        assert!(plan.apply(&Progress::default()).is_err());
        symlink(".", ext.join("two/loop")).unwrap();
        assert!(compare(s.job.clone(), &s.data, &Progress::default()).is_err());
        fs::remove_file(ext.join("two/loop")).unwrap();
        symlink(ext.join("two/a"), s.r.join("other")).unwrap();
        put(s.l.join("other"), "overwrite", 1);
        assert!(s.plan().apply(&Progress::default()).is_err());
        assert_eq!(read(ext.join("two/a")), "test");
    }

    #[test]
    fn broken_link_skip_preserves_counterpart_and_blocks_deletions() {
        let (mut s, ext) = sample();
        s.job.continue_on_error = true;
        symlink("missing", s.l.join("link")).unwrap();
        put(s.r.join("link"), "protected", 1);
        put(s.r.join("unrelated"), "keep", 1);
        put(s.l.join("new"), "copied", 2);
        let plan = s.plan();
        assert_eq!(plan.scan_errors(), 1);
        assert!(!plan.rows.iter().any(|r| r.rel == Path::new("link")));
        assert!(plan.apply(&Progress::default()).is_err());
        assert_eq!(read(s.r.join("link")), "protected");
        assert_eq!(read(s.r.join("unrelated")), "keep");
        assert_eq!(read(s.r.join("new")), "copied");
        symlink("loop", s.l.join("loop")).unwrap();
        assert!(compare(s.job.clone(), &s.data, &Progress::default()).is_err());
        fs::remove_file(s.l.join("loop")).unwrap();
        s.job.allow_external_links = false;
        symlink(ext, s.l.join("outside")).unwrap();
        assert!(compare(s.job.clone(), &s.data, &Progress::default()).is_err());
    }

    #[test]
    fn retry_second_link_restores_both_routes() {
        let (s, ext) = sample();
        put(ext.join("left"), "new", 10);
        symlink(ext.join("left"), s.l.join("link")).unwrap();
        symlink(ext.join("right"), s.r.join("link")).unwrap();
        let p = Progress::default();
        p.enable_questions();
        let plan = std::thread::scope(|scope| {
            let run = scope.spawn(|| compare(s.job.clone(), &s.data, &p));
            let issue = answer_issue(&p, None, |_| {
                put(ext.join("right"), "old", 1);
                Decision::Retry
            });
            assert!(issue.scanning);
            run.join().unwrap().unwrap()
        });
        assert_eq!(plan.scan_errors(), 0);
        assert_eq!(p.retries.load(Relaxed), 1);
        assert!(plan.rows[0].follows_leaf(0) && plan.rows[0].follows_leaf(1));
        plan.apply(&Progress::default()).unwrap();
        assert_eq!(read(ext.join("right")), "new");
        assert!(s.r.join("link").is_symlink());
    }

    #[test]
    fn filters_dangling_links_and_requires_explicit_external_access() {
        let (mut s, ext) = sample();
        symlink("missing", s.l.join("dangling")).unwrap();
        put(s.r.join("dangling"), "protected", 1);
        assert!(compare(s.job.clone(), &s.data, &Progress::default()).is_err());
        s.job.filters.exclude = "dangling".into();
        s.job.allow_external_links = false;
        assert!(s.plan().rows.is_empty());
        symlink(&ext, s.l.join("alias")).unwrap();
        assert!(compare(s.job.clone(), &s.data, &Progress::default()).is_err());
        s.job.allow_external_links = true;
        s.sync();
        assert_eq!(read(s.r.join("dangling")), "protected");
        symlink(&s.r, s.l.join("opposite")).unwrap();
        assert!(compare(s.job.clone(), &s.data, &Progress::default()).is_err());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn deep_trees_preserve_ancestor_ignore_rules_without_recursing_on_the_io_stack() {
    let mut s = Sandbox::new();
    s.job.filters.ignores[0] = true;
    put(s.l.join(".gitignore"), "ignored\n", 1);
    let leaf = s.l.join("a/".repeat(320));
    put(leaf.join("included"), "data", 1);
    put(leaf.join("ignored"), "skip", 1);
    let plan = s.plan();
    assert!(plan.rows.iter().any(|row| row.rel.ends_with("included")));
    assert!(
        plan.excluded
            .iter()
            .any(|row| row.path.ends_with("ignored"))
    );
}

fn db_name() -> &'static str {
    if cfg!(windows) {
        "sync.ffs_db"
    } else {
        ".sync.ffs_db"
    }
}

#[test]
fn portable_baseline_moves_between_installations_and_keeps_local_hashes() {
    let mut s = Sandbox::new();
    s.job.portable_history = true;
    s.job.compare = Compare::Content;
    put(s.l.join("dir/file"), "old", 3);
    put(s.l.join("delete"), "file", 4);
    let preview = s.plan();
    assert!(!s.l.join(db_name()).exists() && !s.r.join(db_name()).exists());
    preview.apply(&Progress::default()).unwrap();
    let original = [&s.l, &s.r].map(|root| fs::read(root.join(db_name())).unwrap());
    s.sync();
    assert_eq!(
        original,
        [&s.l, &s.r].map(|root| fs::read(root.join(db_name())).unwrap())
    );
    put(s.l.join("dir/file"), "new", 3);
    let check = s.plan();
    assert!(!check.imported_history(0));
    assert!(check.rows.iter().any(|row| row.action == Action::ToRight));
    check.apply(&Progress::default()).unwrap();
    assert_eq!(read(s.r.join("dir/file")), "new");
    let mut remote = s.job.clone();
    remote.pairs[0].swap_paths();
    let alternate = s._temp.path().join("other-device");
    fs::remove_file(s.l.join("delete")).unwrap();
    let plan = compare(remote, &alternate, &Progress::default()).unwrap();
    assert!(plan.imported_history(0));
    assert!(plan.rows.iter().any(|row| row.action == Action::DeleteLeft));
    plan.apply(&Progress::default()).unwrap();
    assert!(!s.r.join("delete").exists());
    assert!(s.plan().imported_history(0));
    s.sync();
    assert!(!s.plan().imported_history(0));
    s.job.pairs[0].swap_paths();
    assert!(!s.plan().imported_history(0));
}

#[test]
fn shared_hashes_follow_file_order_and_reject_mismatched_sessions() {
    let mut s = Sandbox::new();
    s.job.portable_history = true;
    s.job.compare = Compare::Content;
    for name in ["a/z", "a/a", "z", "b/b"] {
        put(s.l.join(name), name, 5);
    }
    s.sync();
    let fresh = s._temp.path().join("fresh");
    put(s.l.join("a/z"), "new", 5);
    put(s.r.join("b/b"), "abc", 5);
    let plan = compare(s.job.clone(), &fresh, &Progress::default()).unwrap();
    for (name, action) in [("a/z", Action::ToRight), ("b/b", Action::ToLeft)] {
        assert!(
            plan.rows
                .iter()
                .any(|row| row.rel == Path::new(name) && row.action == action)
        );
    }
    let db = s.l.join(db_name());
    let mut bytes = fs::read(&db).unwrap();
    let prefix = b"ShadowFileSync/Hash/v1\0";
    let pos = bytes
        .windows(prefix.len())
        .position(|w| w == prefix)
        .unwrap();
    // Keep the container CRC valid while breaking the table's binding.
    bytes[pos + prefix.len() + 16 + 1 + 4] ^= 1;
    let len = bytes.len() - 4;
    let crc = crc32fast::hash(&bytes[..len]);
    bytes[len..].copy_from_slice(&crc.to_le_bytes());
    fs::write(&db, bytes).unwrap();
    assert!(compare(s.job, &s.data, &Progress::default()).is_err());
}

#[test]
fn portable_database_keeps_other_sessions_and_checks_both_sides_before_writes() {
    let mut s = Sandbox::new();
    s.job.portable_history = true;
    put(s.l.join("a"), "abc", 1);
    s.sync();
    let other = s._temp.path().join("other");
    fs::create_dir(&other).unwrap();
    let mut second = s.job.clone();
    second.pairs[0].right = other.display().to_string();
    compare(second.clone(), &s.data, &Progress::default())
        .unwrap()
        .apply(&Progress::default())
        .unwrap();
    put(s.l.join("b"), "abc", 2);
    s.sync();
    fs::remove_file(other.join("a")).unwrap();
    let fresh = s._temp.path().join("fresh");
    let plan = compare(second, &fresh, &Progress::default()).unwrap();
    assert!(plan.imported_history(0));
    assert!(
        plan.rows
            .iter()
            .any(|row| row.rel == Path::new("a") && row.action == Action::DeleteLeft)
    );
    put(s.l.join("c"), "new", 3);
    let preview = s.plan();
    let left = fs::read(s.l.join(db_name())).unwrap();
    fs::remove_file(s.r.join(db_name())).unwrap();
    assert!(preview.apply(&Progress::default()).is_err());
    assert!(!s.r.join("c").exists());
    assert_eq!(left, fs::read(s.l.join(db_name())).unwrap());
    assert!(compare(s.job, &s.data, &Progress::default()).is_err());
}

#[test]
fn shared_history_refuses_corruption_and_new_or_replaced_files_before_commit() {
    let mut s = Sandbox::new();
    s.job.portable_history = true;
    put(s.l.join("x"), "v", 1);
    let plan = s.plan();
    let db = s.l.join(db_name());
    fs::write(&db, b"unrecognized").unwrap();
    assert!(plan.apply(&Progress::default()).is_err());
    assert!(compare(s.job.clone(), &s.data, &Progress::default()).is_err());
    assert_eq!(fs::read(&db).unwrap(), b"unrecognized");
    assert!(!s.r.join("x").exists());
    assert!(!s.r.join(db_name()).exists());
    fs::remove_file(&db).unwrap();
    s.sync();
    let plan = s.plan();
    let changed = db.with_file_name(if cfg!(windows) {
        ".sync.ffs_db"
    } else {
        "sync.ffs_db"
    });
    fs::rename(&db, &changed).unwrap();
    assert!(plan.apply(&Progress::default()).is_err());
    assert!(!db.exists() && changed.exists());
}

#[test]
fn shared_database_preserves_filtered_deletions_across_devices() {
    let mut s = Sandbox::new();
    s.job.portable_history = true;
    put(s.l.join("keep/nested"), "ok", 4);
    s.sync();
    s.job.filters.exclude = "keep/".into();
    fs::remove_file(s.l.join("keep/nested")).unwrap();
    put(s.l.join("unrelated"), "more", 5);
    s.sync();
    s.job.filters.exclude.clear();
    let other = compare(s.job, &s._temp.path().join("other"), &Progress::default()).unwrap();
    assert!(
        other
            .rows
            .iter()
            .any(|r| r.rel == Path::new("keep/nested") && r.action == Action::DeleteRight)
    );
}

#[test]
fn portable_baseline_retries_after_partial_commit_even_if_the_next_run_is_empty() {
    let mut s = Sandbox::new();
    s.job.portable_history = true;
    s.job.continue_on_error = true;
    s.job.compare = Compare::Content;
    put(s.l.join("a"), "first", 1);
    s.sync();
    let before = fs::read(s.l.join(db_name())).unwrap();
    put(s.l.join("b"), "second", 2);
    put(s.l.join("c"), "third", 2);
    let plan = s.plan();
    fs::remove_file(s.l.join("c")).unwrap();
    assert!(plan.apply(&Progress::default()).is_err());
    assert_eq!(read(s.r.join("b")), "second");
    assert_eq!(fs::read(s.l.join(db_name())).unwrap(), before);
    let retry = s.plan();
    assert_eq!(Totals::calculate(&retry.rows).count, 0);
    retry.apply(&Progress::default()).unwrap();
    assert_ne!(fs::read(s.l.join(db_name())).unwrap(), before);
    fs::remove_file(s.l.join("b")).unwrap();
    let fresh = compare(s.job, &s._temp.path().join("new"), &Progress::default()).unwrap();
    assert!(
        fresh
            .rows
            .iter()
            .any(|r| r.rel == Path::new("b") && r.action == Action::DeleteRight)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn shared_database_handles_deep_and_branching_trees() {
    let mut s = Sandbox::new();
    s.job.portable_history = true;
    s.job.filters.include = "*.bin".into();
    let deep = PathBuf::from("z/".repeat(320)).join("one.bin");
    for rel in [
        &deep,
        Path::new("side/a.bin"),
        Path::new("side/nested/b.bin"),
        Path::new("side/other/c.bin"),
    ] {
        put(s.l.join(rel), "content", 1);
    }
    s.sync();
    fs::remove_file(s.r.join(&deep)).unwrap();
    let plan = compare(s.job, &s._temp.path().join("device"), &Progress::default()).unwrap();
    assert_eq!(plan.rows.len(), 4);
    assert_eq!(Totals::calculate(&plan.rows).remove, 1);
    assert!(
        plan.rows
            .iter()
            .any(|r| r.rel == deep && r.action == Action::DeleteLeft)
    );
}

#[test]
fn sync_visible_never_includes_hidden_children_or_previously_omitted_rows() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    put(s.l.join("new/visible.txt"), "copy", 2);
    put(s.l.join("new/hidden.txt"), "private", 1);
    put(s.l.join("ignored.txt"), "omitted", 2);
    put(s.r.join("old/keep.txt"), "preserve", 1);
    let mut plan = s.plan();
    let id = |path: &str| {
        plan.rows
            .iter()
            .position(|r| r.rel == Path::new(path))
            .unwrap()
    };
    let visible = [
        id("old"),
        id("new/visible.txt"),
        id("new"),
        id("ignored.txt"),
    ];
    let ignored = id("ignored.txt");
    plan.filter_selection(&[ignored].into_iter().collect(), Selection::Exclude);
    let initial = plan.rows.iter().map(|r| r.omitted).collect::<Vec<_>>();
    let backup = plan.restrict_visible(&visible);
    assert_eq!(Totals::calculate(&plan.rows).count, 3);
    assert!(plan.rows[ignored].omitted);
    plan.restore_selection(backup);
    assert!(!plan.limited);
    assert_eq!(
        initial,
        plan.rows.iter().map(|r| r.omitted).collect::<Vec<_>>()
    );
    plan.restrict_visible(&visible);
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(read(s.r.join("new/visible.txt")), "copy");
    assert_eq!(read(s.r.join("old/keep.txt")), "preserve");
    assert!(!s.r.join("new/hidden.txt").exists());
    assert!(!s.r.join("ignored.txt").exists());
}

#[test]
fn sync_visible_with_hidden_descendants_keeps_folder_spelling() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    put(s.l.join("Album/hidden"), "new", 2);
    put(s.r.join("album/hidden"), "old", 1);
    put(s.l.join("visible"), "copy", 2);
    let mut plan = s.plan();
    let visible: Vec<_> = plan
        .rows
        .iter()
        .enumerate()
        .filter_map(|(id, r)| (!r.rel.ends_with("hidden")).then_some(id))
        .collect();
    plan.restrict_visible(&visible);
    assert_eq!(Totals::calculate(&plan.rows).count, 1);
    plan.apply(&Progress::default()).unwrap();
    assert!(has_name(&s.r, "album"));
    assert_eq!(read(s.r.join("album/hidden")), "old");
    assert_eq!(read(s.r.join("visible")), "copy");
}

#[test]
fn historical_stamps_keep_signed_seconds_and_read_existing_json() {
    let raw = r#"{"dir":false,"size":4,"modified":{"secs_since_epoch":1,"nanos_since_epoch":250000000},"hash":null}"#;
    let mut stamp: Stamp = serde_json::from_str(raw).unwrap();
    assert_eq!(serde_json::to_string(&stamp).unwrap(), raw);
    assert!(serde_json::from_str::<Stamp>(&raw.replace("250000000", "1000000000")).is_err());
    let mut shared = stamp.clone();
    shared.seconds_only = true;
    shared.modified = UNIX_EPOCH - Duration::from_secs(1);
    assert!(!shared.same(&stamp));
    for (ms, seconds) in [(0, 0), (1, -1), (750, -1), (1000, -1), (1750, -2)] {
        stamp.modified = UNIX_EPOCH - Duration::from_millis(ms);
        assert_eq!(timestamp::seconds(stamp.modified), seconds);
        assert_eq!(shared.same(&stamp), seconds == -1);
        let data = serde_json::to_vec(&stamp).unwrap();
        assert_eq!(serde_json::from_slice::<Stamp>(&data).unwrap(), stamp);
    }
}

#[test]
#[cfg(target_os = "linux")]
fn pre_epoch_file_can_be_copied_rechecked_and_read_from_both_histories() {
    let mut s = Sandbox::new();
    s.job.portable_history = true;
    put(s.l.join("old"), "data", 1);
    let t = UNIX_EPOCH - Duration::from_millis(1750);
    File::options()
        .write(true)
        .open(s.l.join("old"))
        .unwrap()
        .set_modified(t)
        .unwrap();
    s.sync();
    assert_eq!(
        fs::metadata(s.r.join("old")).unwrap().modified().unwrap(),
        t
    );
    let plan = s.plan();
    assert_eq!(plan.pairs[0].history[Path::new("old")][0].modified, t);
    assert_eq!(plan.rows[0].diff, Diff::Equal);
    s.data = s._temp.path().join("other-device");
    let migrated = s.plan();
    assert!(migrated.imported_history(0));
    let shared = &migrated.pairs[0].history[Path::new("old")][0];
    assert_eq!(shared.modified, UNIX_EPOCH - Duration::from_secs(2));
    assert!(shared.same(migrated.rows[0].sides[0].as_ref().unwrap()));
    assert_eq!(Totals::calculate(&migrated.rows).count, 0);
}

fn answer_issue(
    p: &Progress,
    previous: Option<&FileIssue>,
    decide: impl FnOnce(&FileIssue) -> Decision,
) -> std::sync::Arc<FileIssue> {
    let start = std::time::Instant::now();
    loop {
        if let Some(issue) = p.file_issue()
            && previous.is_none_or(|old| !std::ptr::eq(old, issue.as_ref()))
        {
            issue.answer(decide(&issue));
            return issue;
        }
        if start.elapsed() > Duration::from_secs(5) {
            p.cancel.store(true, Relaxed);
            panic!("no interactive error reported");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn desktop_retry_rechecks_hash_and_never_publishes_a_changed_source() {
    let mut s = Sandbox::new();
    s.job.compare = Compare::Content;
    put(s.l.join("file"), "before", 1);
    let plan = s.plan();
    put(s.l.join("file"), "change", 1);
    let p = Progress::default();
    p.enable_questions();
    std::thread::scope(|scope| {
        let run = scope.spawn(|| plan.apply(&p));
        let first = answer_issue(&p, None, |_| Decision::Retry);
        let second = answer_issue(&p, Some(&first), |_| {
            put(s.l.join("file"), "before", 1);
            Decision::Retry
        });
        drop(second);
        run.join().unwrap().unwrap();
        assert_eq!(first.path, Path::new("file"));
    });
    assert_eq!(p.retries.load(Relaxed), 2);
    assert!(p.file_issue().is_none());
    assert_eq!(read(s.r.join("file")), "before");
    assert!(p.file_errors.lock().unwrap().is_empty());
    assert_eq!(s.plan().rows[0].diff, Diff::Equal);
}

#[test]
fn replacing_source_during_retry_blocks_copy_and_mirror_deletion() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    put(s.l.join("file"), "before", 1);
    put(s.r.join("obsolete"), "preserve", 1);
    let plan = s.plan();
    fs::remove_file(s.l.join("file")).unwrap();
    let p = Progress::default();
    p.enable_questions();
    std::thread::scope(|scope| {
        let run = scope.spawn(|| plan.apply(&p));
        answer_issue(&p, None, |_| {
            fs::rename(&s.l, s.l.with_file_name("old-source")).unwrap();
            fs::create_dir(&s.l).unwrap();
            put(s.l.join("file"), "before", 1);
            Decision::Retry
        });
        let error = run
            .join()
            .unwrap()
            .err()
            .expect("source replacement accepted");
        assert!(format!("{error:#}").contains("已改变"), "{error:#}");
    });
    assert!(!s.r.join("file").exists());
    assert_eq!(read(s.r.join("obsolete")), "preserve");
    assert!(!s.r.join("sync.ffs_lock").exists());
}

#[test]
fn desktop_skip_all_keeps_old_targets_blocks_purges_and_does_not_become_a_preference() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    for i in 0..28 {
        put(s.l.join(i.to_string()), "old", 1);
    }
    s.sync();
    put(s.r.join("obsolete"), "preserve", 1);
    for i in 0..28 {
        put(s.l.join(i.to_string()), "new", 3);
    }
    let plan = s.plan();
    for i in 0..4 {
        put(s.l.join(i.to_string()), "changed", 5);
    }
    let p = Progress::default();
    p.enable_questions();
    std::thread::scope(|scope| {
        let run = scope.spawn(|| plan.apply(&p));
        let first = answer_issue(&p, None, |_| Decision::Skip);
        let second = answer_issue(&p, Some(&first), |_| Decision::SkipAll);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !run.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if !run.is_finished() {
            p.cancel.store(true, Relaxed);
        }
        assert!(run.join().unwrap().is_err());
        assert_ne!(first.path, second.path);
    });
    assert!(!p.cancel.load(Relaxed));
    assert_eq!(p.file_errors.lock().unwrap().len(), 4);
    assert_eq!(p.done.load(Relaxed), 24);
    for i in 0..28 {
        assert_eq!(
            read(s.r.join(i.to_string())),
            if i < 4 { "old" } else { "new" }
        );
    }
    assert_eq!(read(s.r.join("obsolete")), "preserve");
    assert!(!plan.job.continue_on_error);
    p.start_pass();
    let next = s.plan();
    assert_eq!(Totals::calculate(&next.rows).count, 5);
    put(s.l.join("0"), "newer", 6);
    std::thread::scope(|scope| {
        let run = scope.spawn(|| next.apply(&p));
        answer_issue(&p, None, |_| Decision::Cancel);
        assert!(run.join().unwrap().is_err());
    });
    assert!(p.cancel.load(Relaxed));
    assert_eq!(p.done.load(Relaxed), 0);
    assert_eq!(read(s.r.join("0")), "old");
    assert!(!s.r.join("sync.ffs_lock").exists());
}

#[test]
fn desktop_close_during_file_question_releases_workers_and_directory_locks() {
    let s = Sandbox::new();
    put(s.l.join("file"), "before", 1);
    let plan = s.plan();
    fs::remove_file(s.l.join("file")).unwrap();
    let p = Progress::default();
    p.enable_questions();
    std::thread::scope(|scope| {
        let run = scope.spawn(|| plan.apply(&p));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while p.file_issue().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let waiting = p.file_issue().is_some();
        p.cancel.store(true, Relaxed);
        assert!(run.join().unwrap().is_err());
        assert!(waiting);
    });
    assert!(p.file_issue().is_none());
    assert!(!s.r.join("file").exists());
    assert!(!s.r.join("sync.ffs_lock").exists());
}

#[cfg(target_os = "linux")]
mod metadata_copy {
    use super::*;
    use rustix::fs::{XattrFlags, fgetxattr, fsetxattr};
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    fn set(path: &Path, name: &[u8], data: &[u8]) {
        let file = File::open(path).unwrap();
        fsetxattr(&file, name, data, XattrFlags::empty()).unwrap();
    }
    fn get(path: &Path, name: &[u8]) -> Option<Vec<u8>> {
        let file = File::open(path).unwrap();
        let mut bytes = vec![0; 65536];
        match fgetxattr(&file, name, &mut bytes[..]) {
            Ok(n) => {
                bytes.truncate(n);
                Some(bytes)
            }
            Err(rustix::io::Errno::NODATA) => None,
            Err(e) => panic!("{e}"),
        }
    }

    // The native Linux ACL xattr format. An extra named user makes this
    // ACL distinct from the mode bits even with the same effective mask.
    fn acl(user: u32) -> Vec<u8> {
        let mut bytes = 2u32.to_le_bytes().to_vec();
        for (tag, bits, id) in [
            (1u16, 7u16, u32::MAX),
            (2, 4, user),
            (4, 0, u32::MAX),
            (16, 4, u32::MAX),
            (32, 0, u32::MAX),
        ] {
            bytes.extend(tag.to_le_bytes());
            bytes.extend(bits.to_le_bytes());
            bytes.extend(id.to_le_bytes());
        }
        bytes
    }
    const ACCESS: &[u8] = b"system.posix_acl_access";
    const DEFAULT: &[u8] = b"system.posix_acl_default";
    const LABEL: &[u8] = b"user.label";

    #[test]
    fn mirror_move_does_not_reuse_stale_metadata() {
        let mut s = Sandbox::new();
        s.job.mode = Mode::Mirror;
        s.job.metadata.xattrs = true;
        put(s.l.join("new"), "content", 1);
        put(s.r.join("old"), "content", 1);
        set(&s.l.join("new"), LABEL, b"wanted");
        set(&s.r.join("old"), LABEL, b"stale");
        s.sync();
        assert_eq!(get(&s.r.join("new"), LABEL).unwrap(), b"wanted");
        assert!(!s.r.join("old").exists());
    }

    #[test]
    fn filtered_parent_copies_permissions_and_xattrs_once_for_siblings() {
        let mut s = Sandbox::new();
        s.job.mode = Mode::Mirror;
        s.job.filters.include = "*.txt".into();
        s.job.metadata.permissions = true;
        s.job.metadata.xattrs = true;
        for i in 0..apply::BATCH_MIN + 4 {
            put(s.l.join(format!("dir/sub/{i}.txt")), "test", 1);
        }
        fs::create_dir(s.r.join("dir")).unwrap();
        set(&s.r.join("dir"), LABEL, b"existing");
        set(&s.l.join("dir/sub"), LABEL, b"new");
        fs::set_permissions(s.l.join("dir/sub"), fs::Permissions::from_mode(0o700)).unwrap();
        s.sync();
        assert_eq!(get(&s.r.join("dir"), LABEL).unwrap(), b"existing");
        assert_eq!(get(&s.r.join("dir/sub"), LABEL).unwrap(), b"new");
        assert_eq!(
            s.r.join("dir/sub").metadata().unwrap().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn read_only_new_root_and_nested_directories_are_sealed_after_transfer() {
        let mut s = Sandbox::new();
        s.job.metadata.permissions = true;
        fs::remove_dir(&s.r).unwrap();
        put(s.l.join("a/b/test"), "hello", 1);
        for path in [s.l.join("a/b"), s.l.join("a"), s.l.clone()] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
        }
        s.sync();
        assert_eq!(read(s.r.join("a/b/test")), "hello");
        assert!(!s.r.join("sync.ffs_lock").exists());
        for root in [&s.l, &s.r] {
            for path in [root.clone(), root.join("a"), root.join("a/b")] {
                assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o555);
                fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
    }

    #[test]
    fn copy_owner_mode_acls_binary_labels_and_versions_without_touching_existing_directories() {
        let mut s = Sandbox::new();
        s.job.metadata.permissions = true;
        s.job.metadata.xattrs = true;
        s.job.verify = true;
        let dir = s.l.join("sub");
        let file = dir.join("report");
        put(file.clone(), "first", 1);
        set(&s.r, DEFAULT, &acl(24001));
        set(&s.r, LABEL, b"old root");
        set(&dir, DEFAULT, &acl(24002));
        set(&dir, ACCESS, &acl(24003));
        set(&dir, LABEL, b"folder");
        set(&file, ACCESS, &acl(24004));
        set(&file, LABEL, b"\0\x80\xff");
        set(&file, b"user.empty", b"");
        put(s.l.join("plain"), "plain", 1);
        s.sync();
        let target = s.r.join("sub/report");
        for (a, b) in [(&dir, s.r.join("sub")), (&file, target.clone())] {
            let src = fs::metadata(a).unwrap();
            let dst = fs::metadata(&b).unwrap();
            assert_eq!(
                (src.uid(), src.gid(), src.mode()),
                (dst.uid(), dst.gid(), dst.mode())
            );
            for name in [ACCESS, LABEL] {
                assert_eq!(get(a, name), get(&b, name));
            }
        }
        assert_eq!(get(&target, b"user.empty"), Some(Vec::new()));
        assert_eq!(get(&s.r.join("sub"), DEFAULT), Some(acl(24002)));
        assert_eq!(get(&s.r.join("plain"), ACCESS), None);
        assert_eq!(get(&s.r, DEFAULT), Some(acl(24001)));
        assert_eq!(get(&s.r, LABEL).unwrap(), b"old root");

        put(file.clone(), "second", 2);
        set(&file, LABEL, b"updated");
        s.sync();
        assert_eq!(get(&target, LABEL).unwrap(), b"updated");
        let versions = versions::list(&s.job, 0, &s.data).unwrap();
        let recovered = versions[0].restore(&s.data, &Progress::default()).unwrap();
        assert_eq!(get(&recovered, LABEL).unwrap(), b"\0\x80\xff");
        assert_eq!(get(&recovered, ACCESS), Some(acl(24004)));
        assert_eq!(read(recovered), "first");
        assert_eq!(read(target), "second");
    }

    #[test]
    fn metadata_switches_are_independent_and_direct_links_never_touch_their_referents() {
        let mut s = Sandbox::new();
        s.job.links = LinkMode::Direct;
        let outside = s._temp.path().join("outside");
        put(outside.clone(), "original", 7);
        set(&outside, LABEL, b"protected");
        symlink(&outside, s.l.join("direct")).unwrap();
        symlink("missing", s.l.join("broken")).unwrap();
        for n in 0..apply::BATCH_MIN + 1 {
            let path = s.l.join(n.to_string());
            put(path.clone(), "data", 3);
            set(&path, LABEL, b"batch");
            set(&path, ACCESS, &acl(25001));
        }
        s.job.metadata.permissions = true;
        s.sync();
        assert_eq!(get(&s.r.join("0"), LABEL), None);
        assert_eq!(get(&s.r.join("0"), ACCESS), Some(acl(25001)));
        assert_eq!(fs::read_link(s.r.join("direct")).unwrap(), outside);
        assert!(s.r.join("broken").is_symlink());
        assert_eq!(get(&outside, LABEL).unwrap(), b"protected");
        s.job.metadata.permissions = false;
        s.job.metadata.xattrs = true;
        fs::remove_dir_all(&s.r).unwrap();
        s.job.mode = Mode::Mirror;
        set(&s.l, LABEL, b"base");
        s.sync();
        assert_eq!(get(&s.r, LABEL).unwrap(), b"base");
        for n in 0..apply::BATCH_MIN + 1 {
            let target = s.r.join(n.to_string());
            assert_eq!(get(&target, LABEL).unwrap(), b"batch");
            assert_eq!(get(&target, ACCESS), None);
            assert_eq!(
                fs::metadata(target).unwrap().permissions().mode() & 0o777,
                0o740
            );
        }
    }
}

#[test]
fn one_folder_mode_skips_history_and_supports_manual_copy_after_filtering() {
    let mut s = Sandbox::new();
    s.job.pairs[0].left.clear();
    s.job.filters.min_kb = 1;
    s.job.portable_history = true;
    s.job.filters.ignores[0] = true;
    put(s.r.join("sub/hello"), "browse", 1);
    put(s.r.join(db_name()), "foreign", 1);
    let mut plan = s.plan();
    assert!(plan.rows.is_empty() && plan.new_roots().next().is_none());
    let i = plan.excluded.iter().position(|e| e.can_include).unwrap();
    let ids = plan
        .include_filtered(&[i].into_iter().collect(), &Progress::default())
        .unwrap();
    let row = &mut plan.rows[ids[0]];
    assert!(row.browse_only && !row.can_delete);
    row.choose(Action::DeleteRight);
    row.choose(Action::ToLeft);
    assert!(!row.active());
    assert!(plan.apply(&Progress::default()).is_err());
    assert!(!s.data.exists());
    let output = s._temp.path().join("out");
    fs::create_dir(&output).unwrap();
    let query = CopyTo {
        destination: output.display().to_string(),
        side: 1,
        ..Default::default()
    };
    plan.copy_to(&ids, &query, &Progress::default()).unwrap();
    assert_eq!(read(output.join("sub/hello")), "browse");
    assert_eq!(read(s.r.join(db_name())), "foreign");
    assert!(!s.data.join("state").exists());
    s.job.pairs.push(Pair {
        left: s.l.display().to_string(),
        right: output.display().to_string(),
        ..Default::default()
    });
    assert!(compare(s.job, &s.data, &Progress::default()).is_err());
}

#[test]
fn mixed_copy_respects_clicked_sides_descendants_and_new_target_with_global_collision_check() {
    let s = Sandbox::new();
    for (dir, label) in [(&s.l, "left"), (&s.r, "right")] {
        put(dir.join("top"), label, 1);
        put(dir.join("folder/inside"), label, 1);
        put(dir.join("folder/override"), label, 1);
    }
    put(s.l.join("a/file"), "one", 1);
    put(s.r.join("b/File"), "two", 1);
    let plan = s.plan();
    let id = |name: &str| {
        plan.rows
            .iter()
            .position(|r| r.rel == Path::new(name))
            .unwrap()
    };
    let chosen = [
        (id("top"), 0),
        (id("folder"), 1),
        (id("folder/override"), 0),
        (id("a/file"), 1),
        (id("b/File"), 0),
    ]
    .into_iter()
    .collect::<HashMap<_, _>>();
    let marked = chosen.keys().copied().collect();
    let ids = plan.copy_selection(&marked);
    let dest = s._temp.path().join("new/nested");
    let mut query = CopyTo {
        mixed: plan.selected_sources(&ids, &marked, &chosen, 0).into(),
        side: CopyTo::MIXED,
        relative: false,
        destination: dest.display().to_string(),
        overwrite: true,
        ..Default::default()
    };
    assert!(plan.copy_to(&ids, &query, &Progress::default()).is_err());
    assert!(!dest.exists());
    query.relative = true;
    let totals = plan.copy_totals(&ids, &query);
    assert_eq!((totals.count, totals.bytes), (6, 19));
    plan.copy_to(&ids, &query, &Progress::default()).unwrap();
    for (name, expected) in [
        ("top", "left"),
        ("folder/inside", "right"),
        ("folder/override", "left"),
        ("a/file", "one"),
        ("b/File", "two"),
    ] {
        assert_eq!(read(dest.join(name)), expected);
    }
    assert!(!s.data.join("state").exists());
}

#[test]
fn foreign_archives_are_read_only_and_not_added_to_retention() {
    let s = Sandbox::new();
    let old = s._temp.path().join("archive");
    let snapshot = old.join("2025-06-28 121314");
    put(snapshot.join("a/report.md"), "from-folder", 10);
    put(
        old.join("a/report.md 2025-06-27 091211.md"),
        "from-file",
        11,
    );
    put(old.join("a/plain"), "untagged", 12);
    put(snapshot.join(".shadowfilesync/cache"), "internal", 13);
    put(snapshot.join("sync.ffs_db"), "internal", 14);
    put(s.r.join("a/report.md"), "original", 15);
    #[cfg(unix)]
    std::os::unix::fs::symlink(&s.r, snapshot.join("external")).unwrap();
    let p = Progress::default();
    let scan = |replace| {
        versions::legacy_versions(&s.job, 0, &s.data, 1, old.to_str().unwrap(), replace, &p)
            .unwrap()
    };
    let versions = scan(false);
    assert_eq!(versions.len(), 2);
    for (v, expected) in versions.iter().zip(["from-folder", "from-file"]) {
        assert_eq!(v.name(), Path::new("a/report.md"));
        let recovered = v.restore(&s.data, &p).unwrap();
        assert_ne!(recovered, s.r.join("a/report.md"));
        assert_eq!(read(recovered), expected);
    }
    assert_eq!(read(s.r.join("a/report.md")), "original");
    assert_eq!(read(snapshot.join("a/report.md")), "from-folder");
    assert!(versions::list(&s.job, 0, &s.data).unwrap().is_empty());
    let replacement = scan(true);
    let plain = replacement
        .iter()
        .find(|v| v.name() == Path::new("a/plain"))
        .unwrap();
    assert_eq!(read(plain.restore(&s.data, &p).unwrap()), "untagged");
    fs::write(snapshot.join("a/report.md"), "new").unwrap();
    assert!(versions[0].restore(&s.data, &p).is_err());
    assert!(
        versions::legacy_versions(&s.job, 0, &s.data, 1, s.l.to_str().unwrap(), false, &p).is_err()
    );
    p.cancel.store(true, Relaxed);
    assert!(
        versions::legacy_versions(&s.job, 0, &s.data, 1, old.to_str().unwrap(), false, &p).is_err()
    );
}

#[test]
fn consecutive_pairs_share_global_masks_without_inheriting_local_exclusions() {
    use crate::model::{Masks, Migration};
    let mut s = Sandbox::new();
    let other = Sandbox::new();
    let mask = |name: &str| Masks {
        include: "*".into(),
        exclude: name.into(),
        ..Default::default()
    };
    s.job.mode = Mode::Mirror;
    s.job.migration = Some(Migration {
        masks: Some(mask("all.txt")),
        ..Default::default()
    });
    s.job.pairs.push(other.job.pairs[0].clone());
    s.job.pairs[0].local.masks = Some(mask("first.txt"));
    s.job.pairs[0].local.extra_masks.push(mask("only.txt"));
    s.job.pairs[1].local.masks = Some(mask("second.txt"));
    for root in [&s.l, &other.l] {
        for file in ["all.txt", "first.txt", "only.txt", "second.txt"] {
            put(root.join(file), "test", 1);
        }
    }
    s.sync();
    for root in [&s.r, &other.r] {
        assert!(!root.join("all.txt").exists());
    }
    assert!(
        s.r.join("second.txt").exists()
            && !s.r.join("first.txt").exists()
            && !s.r.join("only.txt").exists()
    );
    assert!(
        other.r.join("first.txt").exists()
            && other.r.join("only.txt").exists()
            && !other.r.join("second.txt").exists()
    );
}

#[test]
#[ignore = "invoked with a temporary loopback service by scripts/check_ftp.py --edits"]
fn loopback_ftp_edits() {
    let mut s = Sandbox::new();
    let port = std::env::var("SFS_FIXTURE_PORT")
        .unwrap()
        .parse::<u16>()
        .unwrap();
    for (mode, folder) in [
        (EditMode::Rename, "rename-tests"),
        (EditMode::Remove, "delete-tests"),
    ] {
        let mut job = s.job.clone();
        job.pairs[0].left = format!("ftp://fixture@127.0.0.1:{port}/{folder}");
        job.pairs[0].right.clear();
        job.retry_count = 1;
        job.retry_delay = 0;
        let plan = compare(job, &s.data, &Progress::default()).unwrap();
        for name in ["drop", "retry", "change"] {
            let id = plan
                .rows
                .iter()
                .position(|row| row.path(0) == Path::new(name))
                .unwrap();
            let edits = plan
                .preview_edits(
                    &[id],
                    &EditRequest {
                        mode,
                        sides: [true, false],
                        pattern: format!("{name}-new"),
                        ..Default::default()
                    },
                )
                .unwrap();
            let p = Progress::default();
            let result = plan.apply_edits(&edits, &p);
            assert_eq!(result.is_err(), name == "change", "{result:?}");
            assert_eq!(p.retries.load(Relaxed), if name == "drop" { 0 } else { 1 });
        }
    }
    s.job.pairs[0].left = format!("ftp://fixture@127.0.0.1:{port}/edits");
    s.job.pairs[0].right.clear();
    let p = Progress::default();
    let plan = s.plan();
    {
        let server = plan.pairs[0].anchors[0].server.clone().unwrap();
        let lease = remote::Lease::hold(server.clone(), &p).unwrap();
        let token = || {
            server
                .list(Path::new(".shadowfilesync-lock.sfs_tmp"), &p)
                .unwrap()
                .pop()
                .unwrap()
                .0
        };
        let old = token();
        let start = std::time::Instant::now();
        while token() == old {
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(200));
        }
        lease.verify().unwrap();
    }
    let id = plan
        .rows
        .iter()
        .position(|row| row.path(0) == Path::new("sub/a"))
        .unwrap();
    let source = remote::Snapshot::capture(&plan.pairs[0], &plan.rows[id], 0).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let path = source.download(temp.path(), &p).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "example");
    fs::write(path, "local edits").unwrap();
    drop(temp);
    let copy = CopyTo {
        destination: s.r.display().to_string(),
        ..Default::default()
    };
    plan.copy_to(&[id], &copy, &p).unwrap();
    assert_eq!(read(s.r.join("sub/a")), "example");
    let rename = |name: &str| {
        plan.preview_edits(
            &[id],
            &EditRequest {
                mode: EditMode::Rename,
                pattern: name.into(),
                sides: [true, false],
                ..Default::default()
            },
        )
        .unwrap()
    };
    assert!(plan.apply_edits(&rename("b"), &p).is_err());
    plan.apply_edits(&rename("c"), &p).unwrap();
    assert!(plan.apply_edits(&rename("d"), &p).is_err());
    let mut filtered = s.job.clone();
    filtered.filters.exclude = "*/b".into();
    let partial = compare(filtered, &s.data, &p).unwrap();
    let remove = |plan: &Plan| {
        let id = plan
            .rows
            .iter()
            .position(|row| row.path(0) == Path::new("sub"))
            .unwrap();
        let edits = plan
            .preview_edits(
                &[id],
                &EditRequest {
                    mode: EditMode::Remove,
                    sides: [true, false],
                    ..Default::default()
                },
            )
            .unwrap();
        plan.apply_edits(&edits, &p)
    };
    assert!(remove(&partial).is_err());
    let all = s.plan();
    assert_eq!(all.rows.len(), 3);
    remove(&all).unwrap();
    assert!(s.plan().rows.is_empty());

    let address = s.job.pairs[0].left.clone();
    s.job.pairs[0].right = address;
    s.job.pairs[0].left = s.l.display().to_string();
    s.job.mode = Mode::Mirror;
    s.job.protection.max_count = 1;
    for (i, text) in ["one", "second", "third value"].iter().enumerate() {
        put(s.l.join("远端.txt"), text, 5 * i as u64);
        s.sync();
    }
    let items = versions::list(&s.job, 0, &s.data).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].size(), 6);
    let recovered = items[0].restore(&s.data, &p).unwrap();
    let mut plan = s.plan();
    plan.protect_restored(&recovered);
    let recovered_name = recovered.file_name().unwrap();
    assert!(recovered_name.to_string_lossy().contains("恢复"));
    let row = plan
        .rows
        .iter()
        .find(|r| r.path(1) == Path::new(recovered_name))
        .unwrap();
    assert!(!row.selected);
    let snapshot = remote::Snapshot::capture(&plan.pairs[0], row, 1).unwrap();
    let temp = tempfile::tempdir().unwrap();
    assert_eq!(read(snapshot.download(temp.path(), &p).unwrap()), "second");
    assert_eq!(versions::list(&s.job, 0, &s.data).unwrap().len(), 1);
    let vault = tempfile::tempdir().unwrap();
    s.job.protection.folder = vault.path().display().to_string();
    fs::remove_file(s.l.join("远端.txt")).unwrap();
    s.sync();
    let saved = versions::list(&s.job, 0, &s.data).unwrap();
    assert_eq!(saved.len(), 2);
    let item = saved
        .iter()
        .find(|v| v.name() == Path::new("远端.txt"))
        .unwrap();
    assert!(item.directory().unwrap().is_dir());
    item.restore(&s.data, &p).unwrap();
    let plan = s.plan();
    let snapshot = remote::Snapshot::capture(&plan.pairs[0], &plan.rows[0], 1).unwrap();
    assert_eq!(
        read(snapshot.download(temp.path(), &p).unwrap()),
        "third value"
    );
    s.job.protection.folder = format!("ftp://fixture@127.0.0.1:{port}/vault");
    s.sync();
    let saved = versions::list(&s.job, 0, &s.data).unwrap();
    assert_eq!(saved.len(), 1);
    let offline = tempfile::tempdir().unwrap();
    let discovered = versions::list(&s.job, 0, offline.path()).unwrap();
    assert_eq!(discovered.len(), 1);
    discovered[0].restore(offline.path(), &p).unwrap();
    assert_eq!(s.plan().rows.len(), 1);
    let legacy =
        versions::legacy_versions(&s.job, 0, &s.data, 0, &s.job.protection.folder, false, &p)
            .unwrap();
    assert_eq!(legacy.len(), 1);
    assert_eq!(read(legacy[0].restore(&s.data, &p).unwrap()), "legacy");
    put(
        vault.path().join("from-local.txt 2025-09-12 120000.txt"),
        "legacy local",
        1,
    );
    let legacy = versions::legacy_versions(
        &s.job,
        0,
        &s.data,
        1,
        vault.path().to_str().unwrap(),
        false,
        &p,
    )
    .unwrap();
    assert_eq!(legacy.len(), 1);
    legacy[0].restore(&s.data, &p).unwrap();

    put(s.l.join("local/one.txt"), "local copy", 10);
    fs::create_dir_all(s.l.join("local/empty")).unwrap();
    s.job.verify = true;
    let plan = s.plan();
    let ids: Vec<_> = (0..plan.rows.len()).collect();
    let mut copy = CopyTo {
        side: CopyTo::MIXED,
        mixed: ids
            .iter()
            .map(|&i| (i, usize::from(plan.rows[i].sides[0].is_none())))
            .collect::<HashMap<_, _>>()
            .into(),
        destination: format!("ftp://fixture@127.0.0.1:{port}/export/new/sub"),
        ..Default::default()
    };
    let done = plan.copy_to(&ids, &copy, &Progress::default()).unwrap();
    assert_eq!(done.count, ids.len());
    assert!(plan.copy_to(&ids, &copy, &Progress::default()).is_err());
    copy.overwrite = true;
    plan.copy_to(&ids, &copy, &Progress::default()).unwrap();
    copy.destination = format!("ftp://fixture@127.0.0.1:{port}/export/flat");
    copy.relative = false;
    plan.copy_to(&ids, &copy, &Progress::default()).unwrap();
    copy.destination = format!("ftp://fixture@127.0.0.1:{port}/edits/collection/new");
    copy.relative = true;
    plan.copy_to(&ids, &copy, &Progress::default()).unwrap();
    let mut missing = s.job.clone();
    missing.pairs[0].right = format!("ftp://fixture@127.0.0.1:{port}/copy-missing/peer");
    let missing = compare(missing, &s.data, &p).unwrap();
    let input = missing
        .rows
        .iter()
        .position(|r| r.rel == Path::new("local/one.txt"))
        .unwrap();
    let new = CopyTo {
        destination: format!("ftp://fixture@127.0.0.1:{port}/copy-missing/peer/sub"),
        relative: false,
        ..Default::default()
    };
    missing
        .copy_to(&[input], &new, &Progress::default())
        .unwrap();
    assert!(
        missing
            .copy_to(&[input], &new, &Progress::default())
            .is_err()
    );
    copy.relative = false;
    copy.destination = format!("ftp://fixture@127.0.0.1:{port}/EDITS/overlap");
    assert!(plan.copy_to(&ids, &copy, &Progress::default()).is_err());
    copy.destination = format!("ftp://fixture@127.0.0.1:{port}/rollback");
    put(s.l.join("change"), "new", 30);
    let plan = s.plan();
    let id = plan
        .rows
        .iter()
        .position(|r| r.rel == Path::new("change"))
        .unwrap();
    copy.side = 0;
    assert!(plan.copy_to(&[id], &copy, &Progress::default()).is_err());
    s.job.pairs[0].left = format!("ftp://fixture@127.0.0.1:{port}/editor");
    s.job.pairs[0].right.clear();
    let plan = s.plan();
    let mut snapshot = remote::Snapshot::capture(&plan.pairs[0], &plan.rows[0], 0).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let file = snapshot.download_copy(temp.path(), &p).unwrap();
    assert!(!snapshot.write_back(&file, &p).unwrap());
    fs::write(&file, "changed").unwrap();
    assert!(snapshot.write_back(&file, &p).unwrap());
    fs::write(&file, "stale").unwrap();
    assert!(snapshot.write_back(&file, &p).is_err());
    #[cfg(unix)]
    {
        let plan = s.plan();
        let snapshot = remote::Snapshot::capture(&plan.pairs[0], &plan.rows[0], 0).unwrap();
        let path = plan.pairs[0].roots[0].join("edit.txt");
        let prepared = crate::external::prepare(
            Some(r#"sh -c 'echo edited > "$1"' editor %local_path%"#),
            &[[path.clone(), PathBuf::new()]],
            HashMap::from([(path, snapshot)]),
            Default::default(),
        )
        .unwrap();
        assert_eq!(prepared.edit().unwrap(), 1);
    }
    remote_empty_legacy_dirs(&format!("ftp://fixture@127.0.0.1:{port}"));
    remote_editor_batch(format!("ftp://fixture@127.0.0.1:{port}/multi"));
}

fn remote_empty_legacy_dirs(account: &str) {
    let mut s = Sandbox::new();
    let p = Progress::default();
    let base = s._temp.path().join("old");
    let snapshot = base.join("2025-09-12 120000");
    fs::create_dir_all(snapshot.join("tree/empty")).unwrap();
    fs::create_dir_all(snapshot.join("changed")).unwrap();
    fs::create_dir_all(snapshot.join("excluded")).unwrap();
    fs::write(snapshot.join("excluded/sync.ffs_db"), b"internal").unwrap();
    s.job.pairs[0].right = format!("{account}/empty-dest");
    let list = versions::legacy_versions(&s.job, 0, &s.data, 1, base.to_str().unwrap(), false, &p)
        .unwrap();
    assert_eq!(list.len(), 2);
    let changed = list
        .iter()
        .find(|v| v.name() == Path::new("changed"))
        .unwrap();
    fs::write(snapshot.join("changed/new"), b"keep").unwrap();
    assert!(changed.restore(&s.data, &p).is_err());
    let empty = list
        .iter()
        .find(|v| v.name() == Path::new("tree/empty"))
        .unwrap();
    assert_eq!(empty.kind(), Some("空目录"));
    empty.restore(&s.data, &p).unwrap();
    empty.restore(&s.data, &p).unwrap();

    let vault = format!("{account}/empty-source");
    for side in [0, 1] {
        let list = versions::legacy_versions(&s.job, 0, &s.data, side, &vault, false, &p).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name(), Path::new("remote/empty"));
        assert_eq!(list[0].kind(), Some("空目录"));
        let dest = list[0].restore(&s.data, &p).unwrap();
        if side == 0 {
            assert!(dest.is_dir());
        }
    }
    let list = versions::legacy_versions(&s.job, 0, &s.data, 0, &vault, true, &p).unwrap();
    let item = list
        .iter()
        .find(|v| v.name() == Path::new("plain"))
        .unwrap();
    assert!(item.restore(&s.data, &p).unwrap().is_dir());
}

fn remote_editor_batch(folder: String) {
    let mut s = Sandbox::new();
    let p = Progress::default();
    s.job.pairs[0].left = folder;
    s.job.pairs[0].right.clear();
    let edit = |mode: &str, list: bool| {
        let plan = s.plan();
        let pair = &plan.pairs[0];
        let mut sources = crate::external::Sources::new();
        let mut items = Vec::new();
        for part in ["first", "second"] {
            let rel = Path::new(part).join("same name.txt");
            let row = plan.rows.iter().find(|r| r.path(0) == rel).unwrap();
            let path = pair.roots[0].join(&rel);
            sources.insert(
                path.clone(),
                remote::Snapshot::capture(pair, row, 0).unwrap(),
            );
            items.push([path, PathBuf::new()]);
        }
        let paths = if list {
            "%local_paths%"
        } else {
            "%local_path%"
        };
        #[cfg(unix)]
        let command = format!(
            r#"sh -c 'for f do echo {mode} > "$f"; done; case "$1" in */0002/*) test {mode} != fail;; esac' editor {paths}"#
        );
        #[cfg(windows)]
        let command = {
            let script = s._temp.path().join(format!("fixture-{mode}.cmd"));
            fs::write(
                &script,
                format!(
                    concat!(
                        "@echo off\r\n",
                        "echo {0}> \"%~1\"\r\n",
                        "if not \"%~2\"==\"\" echo {0}> \"%~2\"\r\n",
                        "set \"file=%~1\"\r\n",
                        "if {0}==fail if not \"%file%\"==\"%file:0002=%\" exit /b 1\r\n",
                        "exit /b 0\r\n"
                    ),
                    mode
                ),
            )
            .unwrap();
            format!(r#"cmd.exe /d /c "{}" {paths}"#, script.display())
        };
        crate::external::prepare(Some(&command), &items, sources, Default::default()).unwrap()
    };
    let failed = edit("fail", false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(failed.session_dir())
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0
        );
    }
    let dir = failed.session_dir();
    assert!(
        failed
            .edit()
            .unwrap_err()
            .to_string()
            .contains(&*dir.to_string_lossy())
    );
    for folder in ["0001", "0002"] {
        let file = dir.join(folder).join("same name.txt");
        assert_eq!(fs::read_to_string(file).unwrap().trim(), "fail");
    }
    let index = fs::read_to_string(dir.join("sources.json")).unwrap();
    assert!(!index.contains("test-only"));
    let sources: HashMap<String, String> = serde_json::from_str(&index).unwrap();
    for (folder, part) in [("0001", "first"), ("0002", "second")] {
        assert!(Path::new(&sources[folder]).ends_with(Path::new(part).join("same name.txt")));
    }
    fs::remove_dir_all(dir).unwrap();
    let stale = edit("stale", true);
    let single = edit("single", false);
    let dir = single.session_dir();
    assert_eq!(single.edit().unwrap(), 2);
    assert!(!dir.exists());
    let dir = stale.session_dir();
    assert!(
        stale
            .edit()
            .unwrap_err()
            .to_string()
            .contains(&*dir.to_string_lossy())
    );
    for folder in ["0001", "0002"] {
        let file = dir.join(folder).join("same name.txt");
        assert_eq!(fs::read_to_string(file).unwrap().trim(), "stale");
    }
    fs::remove_dir_all(dir).unwrap();
    assert_eq!(edit("batch", true).edit().unwrap(), 2);
    assert_eq!(edit("batch", true).edit().unwrap(), 0);

    // A different writer changes the second file during the session.
    // Preserve its new data and report the already committed first file.
    let partial = edit("partial", true);
    let dir = partial.session_dir();
    let plan = s.plan();
    let row = plan
        .rows
        .iter()
        .find(|row| row.path(0) == Path::new("second/same name.txt"))
        .unwrap();
    let mut other = remote::Snapshot::capture(&plan.pairs[0], row, 0).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let file = other.download_copy(temp.path(), &p).unwrap();
    fs::write(&file, "concurrent").unwrap();
    assert!(other.write_back(&file, &p).unwrap());
    let error = partial.edit().unwrap_err();
    assert!(error.to_string().contains("已回写 1 个文件"), "{error:#}");
    assert_eq!(
        fs::read_to_string(dir.join("0002/same name.txt"))
            .unwrap()
            .trim(),
        "partial"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(windows)]
#[test]
fn sharing_violation_requires_explicit_vss_opt_in() {
    use std::os::windows::fs::OpenOptionsExt;
    let s = Sandbox::new();
    assert!(!s.job.copy_locked);
    put(s.l.join("锁定.txt"), "source", 1);
    let plan = s.plan();
    let _lock = File::options()
        .read(true)
        .share_mode(0)
        .open(s.l.join("锁定.txt"))
        .unwrap();
    let p = Progress::default();
    assert!(plan.apply(&p).is_err());
    assert!(!s.r.join("锁定.txt").exists());
    for code in [5, 32, 33, 112] {
        let error = anyhow::Error::from(std::io::Error::from_raw_os_error(code)).context("stage");
        assert!(!snapshot::locked(&error));
        assert_eq!(
            snapshot::locked(&error.context(transfer::SourceRead)),
            matches!(code, 32 | 33)
        );
    }
}

#[cfg(windows)]
#[test]
#[ignore = "requires VSS backup privileges on a local Windows volume"]
fn vss_locked_sources_share_one_snapshot_and_release_on_return() {
    use std::os::windows::fs::OpenOptionsExt;
    let mut s = Sandbox::new();
    s.job.copy_locked = true;
    s.job.verify = true;
    for name in ["锁定.txt", "second"] {
        put(s.l.join(name), "source", 1);
    }
    let plan = s.plan();
    let _locks = ["锁定.txt", "second"].map(|name| {
        File::options()
            .read(true)
            .share_mode(0)
            .open(s.l.join(name))
            .unwrap()
    });
    let p = Progress::default();
    plan.apply(&p).unwrap();
    for name in ["锁定.txt", "second"] {
        assert_eq!(read(s.r.join(name)), "source");
    }
    assert_eq!(p.verified.load(Relaxed), 12);
}

#[cfg(target_os = "macos")]
#[test]
fn mac_large_copy_verifies_bytes_and_timestamp() {
    let mut s = Sandbox::new();
    s.job.verify = true;
    let src = s.l.join("数据");
    let dst = s.r.join("数据");
    fs::write(&src, vec![0x73; 8 * 1024 * 1024 + 1]).unwrap();
    s.sync();
    assert_eq!(fs::read(&src).unwrap(), fs::read(&dst).unwrap());
    assert_eq!(
        src.metadata().unwrap().modified().unwrap(),
        dst.metadata().unwrap().modified().unwrap()
    );
}

#[cfg(windows)]
#[test]
fn ntfs_streams_survive_verified_staging_and_restore() {
    let mut s = Sandbox::new();
    s.job.verify = true;
    put(s.l.join("report"), "original", 1);
    fs::write(s.l.join("report:备注"), b"comment").unwrap();
    fs::write(s.l.join("report:empty"), b"").unwrap();
    s.sync();
    assert_eq!(read(s.r.join("report:备注")), "comment");
    assert_eq!(read(s.r.join("report:empty")), "");
    fs::remove_file(s.l.join("report")).unwrap();
    s.sync();
    let versions = versions::list(&s.job, 0, &s.data).unwrap();
    versions[0].restore(&s.data, &Progress::default()).unwrap();
    assert_eq!(read(s.r.join("report:备注")), "comment");
}

#[test]
fn native_archive_discovery_is_read_only_without_local_receipts() {
    for style in [
        crate::model::Style::Folder,
        crate::model::Style::File,
        crate::model::Style::Replace,
    ] {
        let mut s = Sandbox::new();
        s.job.mode = Mode::Mirror;
        s.job.protection.style = style;
        put(s.r.join("a/旧 文件.文 本"), "old", 1);
        s.sync();
        let elsewhere = s._temp.path().join("other-device");
        let items = versions::list(&s.job, 0, &elsewhere).unwrap();
        assert_eq!(items.len(), 1, "{style:?}");
        assert_eq!(items[0].name(), Path::new("a/旧 文件.文 本"));
        assert_eq!(
            read(items[0].restore(&elsewhere, &Progress::default()).unwrap()),
            "old"
        );
        assert!(!elsewhere.join("versions").exists());
    }
}

#[cfg(unix)]
#[test]
fn foreign_archives_restore_empty_dirs_and_direct_links_without_traversal() {
    let mut s = Sandbox::new();
    let base = s._temp.path().join("backup");
    let snapshot = base.join("2025-06-28 121314");
    fs::create_dir_all(snapshot.join("empty")).unwrap();
    std::os::unix::fs::symlink("missing", snapshot.join("broken")).unwrap();
    let p = Progress::default();
    let scan = |job: &Job| {
        versions::legacy_versions(job, 0, &s.data, 1, base.to_str().unwrap(), false, &p).unwrap()
    };
    assert_eq!(scan(&s.job).len(), 1);
    s.job.links = LinkMode::Direct;
    let items = scan(&s.job);
    assert_eq!(items.len(), 2);
    for item in items {
        item.restore(&s.data, &p).unwrap();
    }
    assert!(s.r.join("empty").is_dir());
    assert_eq!(
        fs::read_link(s.r.join("broken")).unwrap(),
        Path::new("missing")
    );
    assert!(!s.r.join("missing").exists());
}

#[test]
fn recovery_group_scopes_archive_run_and_protects_nested_paths() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    let archive = s._temp.path().join("versions");
    for (rel, content) in [
        ("2025-06-28 121314/reports/a", "first"),
        ("2025-06-28 121314/reports/sub/b", "second"),
        ("2025-06-28 121314/reports2/c", "outside"),
        ("2025-06-27 121314/reports/sub/b", "previous"),
    ] {
        put(archive.join(rel), content, 1);
    }
    put(s.r.join("reports/a"), "current", 3);
    let p = Progress::default();
    let items =
        versions::legacy_versions(&s.job, 0, &s.data, 1, archive.to_str().unwrap(), false, &p)
            .unwrap();
    let group = items
        .iter()
        .find(|item| item.name() == Path::new("reports/a"))
        .unwrap()
        .folder_group(&items);
    assert_eq!(group.len(), 2);
    let other =
        versions::legacy_versions(&s.job, 0, &s.data, 1, archive.to_str().unwrap(), false, &p)
            .unwrap();
    let selection = [
        group[0].clone(),
        other[0].clone(),
        group[0].clone(),
        group[1].clone(),
        group[1].clone(),
    ];
    let batches = versions::Version::restore_batches(&selection, &p).unwrap();
    assert_eq!(batches.iter().map(Vec::len).collect::<Vec<_>>(), [2, 1, 2]);
    for (batch, expected) in batches.iter().zip([&[0, 3][..], &[1], &[2, 4]]) {
        for (item, index) in batch.iter().zip(expected) {
            assert!(std::ptr::eq(*item, &selection[*index]));
        }
    }
    let paths = versions::Version::restore_group(&group, &s.data, &p).unwrap();
    assert_eq!(read(s.r.join("reports/a")), "current");
    assert_eq!(read(s.r.join("reports/sub/b")), "second");
    assert!(paths.iter().any(|path| read(path.clone()) == "first"));
    assert!(!s.r.join("reports2").exists());
    let mut plan = s.plan();
    plan.protect_recovery(&paths);
    assert!(
        plan.rows
            .iter()
            .filter(|r| r.active())
            .all(|r| r.path(1) == Path::new("reports/a"))
    );
    assert_eq!(p.done.load(Relaxed), 2);
    assert!(!s.r.join("sync.ffs_lock").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn mac_xattrs_and_read_only_folders_survive_copy_and_restore() {
    use rustix::fs::{XattrFlags, fgetxattr, fsetxattr};
    use std::os::unix::fs::PermissionsExt;
    let mut s = Sandbox::new();
    s.job.metadata.xattrs = true;
    s.job.metadata.permissions = true;
    s.job.verify = true;
    let src = s.l.join("sub/a");
    let folder = s.l.join("sub");
    let label = b"org.shadowfilesync.test";
    put(src.clone(), "original", 3);
    for path in [&src, &folder] {
        fsetxattr(
            File::open(path).unwrap(),
            label.as_slice(),
            b"saved",
            XattrFlags::empty(),
        )
        .unwrap();
    }
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).unwrap();
    s.sync();
    let target = s.r.join("sub");
    let mode = target.metadata().unwrap().mode() & 0o777;
    for dir in [&folder, &target] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert_eq!(mode, 0o555);
    let check = |path: &Path| {
        let mut buf = [0; 16];
        let n = fgetxattr(File::open(path).unwrap(), label.as_slice(), &mut buf[..]).unwrap();
        assert_eq!(&buf[..n], b"saved");
    };
    check(&target);
    check(&target.join("a"));
    put(src, "second", 8);
    s.sync();
    let versions = versions::list(&s.job, 0, &s.data).unwrap();
    let recovered = versions[0].restore(&s.data, &Progress::default()).unwrap();
    check(&recovered);
    assert_eq!(read(recovered), "original");
}

#[cfg(windows)]
#[test]
fn hidden_files_and_directory_lock_retain_hidden_attribute() {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;
    let s = Sandbox::new();
    let source = s.l.join("hidden");
    File::options()
        .write(true)
        .create_new(true)
        .attributes(FILE_ATTRIBUTE_HIDDEN)
        .open(&source)
        .unwrap();
    let hidden = |path: &Path| path.metadata().unwrap().file_attributes() & FILE_ATTRIBUTE_HIDDEN;
    s.sync();
    assert_eq!(hidden(&s.r.join("hidden")), hidden(&source));
    let _guard =
        dir_lock::Writers::hold([&s.r.canonicalize().unwrap()], &Progress::default()).unwrap();
    // Wine hosts without DOS attribute support may ignore the creation flag.
    assert_eq!(hidden(&s.r.join("sync.ffs_lock")), hidden(&source));
}

#[cfg(target_os = "macos")]
#[test]
fn mac_copy_retains_file_and_folder_creation_dates() {
    use std::os::darwin::fs::FileTimesExt;
    let s = Sandbox::new();
    put(s.l.join("folder/file"), "body", 30);
    let birth = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    for path in ["folder", "folder/file"] {
        File::open(s.l.join(path))
            .unwrap()
            .set_times(fs::FileTimes::new().set_created(birth))
            .unwrap();
    }
    s.sync();
    for path in ["folder", "folder/file"] {
        assert_eq!(s.r.join(path).metadata().unwrap().created().unwrap(), birth);
    }
}

#[test]
fn device_threads_follow_swaps_and_share_limits_across_pairs() {
    let mut s = Sandbox::new();
    s.job.pairs[0].local.io.device_workers = [2, 4];
    let mut second = s.job.pairs[0].clone();
    second.swap_paths();
    assert_eq!(second.local.io.device_workers, [4, 2]);
    for (name, path) in [("otherL", &mut second.left), ("otherR", &mut second.right)] {
        let dir = s._temp.path().join(name);
        fs::create_dir(&dir).unwrap();
        *path = dir.display().to_string();
    }
    second.local.io.device_workers = [0, 6];
    s.job.pairs.push(second);
    let plan = s.plan();
    assert_eq!(plan.policy(0).workers, 6);
    assert_eq!(plan.policy(1).workers, 6);
    s.job.pairs[0].local.io.workers = 1;
    let plan = s.plan();
    assert_eq!(plan.policy(0).workers, 1);
    assert_eq!(plan.policy(1).workers, 6);
}

#[cfg(unix)]
#[test]
fn failed_item_stat_protects_spelling_alias_and_retries_fresh_metadata() {
    use std::os::unix::fs::PermissionsExt;
    let mut s = Sandbox::new();
    let folder = s.l.join("folder");
    put(folder.join("Item"), "new data", 10);
    put(s.r.join("folder/item"), "old", 1);
    put(s.l.join("independent"), "ok", 2);
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o400)).unwrap();
    if folder.join("Item").symlink_metadata().is_ok() || fs::read_dir(&folder).is_err() {
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    s.job.continue_on_error = true;
    let plan = s.plan();
    assert_eq!(plan.scan_errors(), 1);
    assert!(
        plan.excluded
            .iter()
            .any(|item| item.path == Path::new("folder/Item") && item.scan_error)
    );
    assert!(!plan.rows.iter().any(|row| row.rel.ends_with("item")));
    assert!(
        plan.rows
            .iter()
            .any(|row| row.rel == Path::new("independent"))
    );
    s.job.continue_on_error = false;
    let p = Progress::default();
    p.enable_questions();
    let plan = std::thread::scope(|scope| {
        let run = scope.spawn(|| compare(s.job.clone(), &s.data, &p));
        let issue = answer_issue(&p, None, |_| {
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
            Decision::Retry
        });
        assert_eq!(issue.path, Path::new("folder/Item"));
        run.join().unwrap().unwrap()
    });
    let row = plan
        .rows
        .iter()
        .find(|r| r.rel == Path::new("folder/Item"))
        .unwrap();
    assert_eq!(row.path(1), Path::new("folder/item"));
    assert_eq!(row.sides[0].as_ref().unwrap().size, 8);
    assert_eq!(row.sides[1].as_ref().unwrap().size, 3);
}

#[cfg(unix)]
#[test]
fn incomplete_subtree_protects_both_sides_and_history_while_other_files_copy() {
    use std::os::unix::fs::PermissionsExt;
    let mut s = Sandbox::new();
    let path = s.l.join("private");
    put(path.join("base"), "preserved", 1);
    put(s.l.join("delete"), "old", 2);
    s.sync();
    fs::remove_file(s.l.join("delete")).unwrap();
    put(s.l.join("added"), "new", 3);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&path).is_ok() {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    assert!(compare(s.job.clone(), &s.data, &Progress::default()).is_err());
    s.job.continue_on_error = true;
    let plan = s.plan();
    assert_eq!(plan.scan_errors(), 1);
    assert!(
        !plan
            .rows
            .iter()
            .any(|r| r.rel.starts_with("private") || r.action.deletes())
    );
    let p = Progress::default();
    assert!(plan.apply(&p).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(p.file_errors.lock().unwrap().len(), 1);
    assert_eq!(read(s.r.join("added")), "new");
    assert_eq!(read(s.r.join("private/base")), "preserved");
    assert_eq!(read(s.r.join("delete")), "old");
    fs::remove_file(path.join("base")).unwrap();
    let fresh = s.plan();
    assert!(
        fresh
            .rows
            .iter()
            .any(|r| r.rel == Path::new("private/base") && r.action == Action::DeleteRight)
    );
}

#[cfg(unix)]
#[test]
fn interactive_comparison_retries_unreadable_content_without_writing() {
    use std::os::unix::fs::PermissionsExt;
    let mut s = Sandbox::new();
    s.job.compare = Compare::Content;
    let src = s.l.join("item");
    put(src.clone(), "aaa", 1);
    put(s.r.join("item"), "bbb", 1);
    fs::set_permissions(&src, fs::Permissions::from_mode(0o000)).unwrap();
    if File::open(&src).is_ok() {
        return;
    }
    let p = Progress::default();
    p.enable_questions();
    std::thread::scope(|scope| {
        let run = scope.spawn(|| compare(s.job.clone(), &s.data, &p));
        let question = answer_issue(&p, None, |_| {
            fs::set_permissions(&src, fs::Permissions::from_mode(0o644)).unwrap();
            Decision::Retry
        });
        assert!(question.scanning);
        let plan = run.join().unwrap().unwrap();
        assert_eq!(plan.scan_errors(), 0);
        assert_ne!(plan.rows[0].diff, Diff::Equal);
    });
    assert_eq!(read(s.r.join("item")), "bbb");
    assert_eq!(p.retries.load(Relaxed), 1);
}

#[cfg(windows)]
#[test]
#[ignore = "requires a native Windows volume with NTFS extended attributes"]
fn native_ntfs_extended_attributes_are_copied_verbatim() {
    check_ntfs_attributes(false);
}

#[cfg(windows)]
#[test]
#[ignore = "requires NTFS and permission to create symlinks"]
fn native_ntfs_extended_attributes_on_broken_link() {
    check_ntfs_attributes(true);
}

#[cfg(windows)]
fn check_ntfs_attributes(link: bool) {
    use std::os::windows::fs::{OpenOptionsExt, symlink_file};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_EA, FILE_WRITE_EA,
    };
    use windows_sys::{
        Wdk::Storage::FileSystem::{NtQueryEaFile, NtSetEaFile},
        Win32::{Foundation::STATUS_SUCCESS, System::IO::IO_STATUS_BLOCK},
    };
    let mut s = Sandbox::new();
    s.job.metadata.xattrs = true;
    if link {
        s.job.links = LinkMode::Direct;
        if let Err(error) = symlink_file("absent", s.l.join("ea")) {
            if error.raw_os_error()
                == Some(windows_sys::Win32::Foundation::ERROR_PRIVILEGE_NOT_HELD as i32)
            {
                eprintln!("跳过 NTFS 链接测试，当前账户无创建符号链接权限");
                return;
            }
            panic!("创建 NTFS 测试链接失败：{error}");
        }
    } else {
        put(s.l.join("ea"), "test", 10);
    }
    let mut status = IO_STATUS_BLOCK::default();
    let file = File::options()
        .access_mode(FILE_WRITE_EA)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(s.l.join("ea"))
        .unwrap();
    // FILE_FULL_EA_INFORMATION with name SFS and a four-byte binary value.
    let data = [0u32, 0x00040300, 0x00534653, 0x123400ff];
    // SAFETY: Live synchronous handle with an aligned 16-byte input record.
    assert_eq!(
        unsafe { NtSetEaFile(file.as_raw_handle(), &mut status, data.as_ptr().cast(), 16) },
        STATUS_SUCCESS
    );
    drop(file);
    s.sync();
    if link {
        assert_eq!(fs::read_link(s.r.join("ea")).unwrap(), Path::new("absent"));
        assert!(!s.r.join("absent").exists());
    }
    let target = File::options()
        .access_mode(FILE_READ_EA)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(s.r.join("ea"))
        .unwrap();
    let mut result = [0u32; 64];
    // SAFETY: The aligned output buffer has capacity for 256 bytes.
    assert_eq!(
        unsafe {
            NtQueryEaFile(
                target.as_raw_handle(),
                &mut status,
                result.as_mut_ptr().cast(),
                256,
                false,
                std::ptr::null(),
                0,
                std::ptr::null(),
                true,
            )
        },
        STATUS_SUCCESS
    );
    assert_eq!(&result[..4], data.as_slice());
}

#[cfg(windows)]
#[test]
#[ignore = "requires Windows EFS and a user certificate"]
fn native_efs_file_remains_encrypted_through_staging() {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_ENCRYPTED;
    let mut s = Sandbox::new();
    s.job.verify = true;
    s.job.metadata.permissions = true;
    let input = s.l.join("encrypted");
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .attributes(FILE_ATTRIBUTE_ENCRYPTED)
        .open(&input)
        .unwrap();
    assert_ne!(
        file.metadata().unwrap().file_attributes() & FILE_ATTRIBUTE_ENCRYPTED,
        0
    );
    file.write_all(b"sample").unwrap();
    drop(file);
    s.sync();
    let output = s.r.join("encrypted");
    assert_ne!(
        output.metadata().unwrap().file_attributes() & FILE_ATTRIBUTE_ENCRYPTED,
        0
    );
    assert_eq!(read(output), "sample");
}

#[cfg(target_os = "macos")]
#[test]
fn mac_link_attributes_stay_on_links_including_dangling_links() {
    use std::{os::unix::fs::symlink, process::Command};
    let mut s = Sandbox::new();
    s.job.links = LinkMode::Direct;
    s.job.metadata.xattrs = true;
    let outside = s.data.join("referent");
    fs::create_dir_all(&s.data).unwrap();
    fs::write(&outside, "unchanged").unwrap();
    let attr = "org.shadowfilesync.test";
    for name in ["external", "broken"] {
        let source = s.l.join(name);
        symlink(
            if name == "broken" {
                Path::new("missing")
            } else {
                outside.as_path()
            },
            &source,
        )
        .unwrap();
        assert!(
            Command::new("/usr/bin/xattr")
                .args(["-s", "-w", attr, name])
                .arg(source)
                .status()
                .unwrap()
                .success()
        );
    }
    s.sync();
    for name in ["external", "broken"] {
        let result = Command::new("/usr/bin/xattr")
            .args(["-s", "-p", attr])
            .arg(s.r.join(name))
            .output()
            .unwrap();
        assert!(result.status.success());
        assert_eq!(String::from_utf8(result.stdout).unwrap().trim(), name);
    }
    let result = Command::new("/usr/bin/xattr")
        .arg(&outside)
        .output()
        .unwrap();
    assert!(result.status.success());
    assert!(!String::from_utf8(result.stdout).unwrap().contains(attr));
}

#[test]
fn global_default_filter_protects_mirror_and_only_applies_to_new_jobs() {
    let mut s = Sandbox::new();
    let path = s._temp.path().join("GlobalSettings.xml");
    fs::write(
        &path,
        r#"<FreeFileSync XmlType="GLOBAL" XmlFormat="23">
        <DefaultFilter>
          <Include><Item>*</Item></Include>
          <Exclude><Item>*\$RECYCLE.BIN\</Item><Item>*/._*</Item></Exclude>
          <SizeMin Unit="Byte">3</SizeMin>
        </DefaultFilter>
    </FreeFileSync>"#,
    )
    .unwrap();
    let settings = crate::model::Settings {
        default_filter: crate::migration::recent(&path).unwrap().default_filter,
        ..Default::default()
    };
    let settings: crate::model::Settings =
        serde_json::from_slice(&serde_json::to_vec(&settings).unwrap()).unwrap();
    assert!(settings.jobs[0].job.global_filter().is_none());
    s.job = Job {
        pairs: s.job.pairs,
        mode: Mode::Mirror,
        ..settings.new_job()
    };
    assert!(s.job.migration.is_none());
    assert!(!s.job.filters.groups.contains(&true));
    put(s.l.join("cache/keep"), "payload", 4);
    put(s.l.join("tiny"), "x", 1);
    put(s.r.join("._metadata"), "saved", 2);
    put(s.r.join("nested/$RECYCLE.BIN/old"), "saved", 2);
    s.sync();
    assert_eq!(read(s.r.join("cache/keep")), "payload");
    assert!(!s.r.join("tiny").exists());
    assert_eq!(read(s.r.join("._metadata")), "saved");
    assert_eq!(read(s.r.join("nested/$RECYCLE.BIN/old")), "saved");
}

#[test]
fn skipped_directory_gates_descendants_but_not_another_pair_or_sibling() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.continue_on_error = true;
    let second = s._temp.path().join("second");
    let dest = s._temp.path().join("dest");
    fs::create_dir(&dest).unwrap();
    put(second.join("blocked/child"), "second", 1);
    s.job.pairs.push(Pair {
        left: second.display().to_string(),
        right: dest.display().to_string(),
        local: Overrides::default(),
    });
    put(s.l.join("blocked/sub/item"), "source", 1);
    put(s.l.join("blocked-other/file"), "sibling", 1);
    put(s.r.join("obsolete"), "protected", 1);
    let plan = s.plan();
    // A directory from another writer appeared between preview and apply.
    put(s.r.join("blocked/foreign"), "untouched", 1);
    let p = Progress::default();
    assert!(plan.apply(&p).is_err());
    let errors = p.file_errors.lock().unwrap();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors.contains_key(&(0, "blocked".into())));
    drop(errors);
    assert!(!s.r.join("blocked/sub").exists());
    assert_eq!(read(s.r.join("blocked/foreign")), "untouched");
    assert_eq!(read(s.r.join("blocked-other/file")), "sibling");
    assert_eq!(read(dest.join("blocked/child")), "second");
    assert_eq!(read(s.r.join("obsolete")), "protected");
    p.start_pass();
    s.plan().apply(&p).unwrap();
    assert_eq!(read(s.r.join("blocked/sub/item")), "source");
    assert!(!s.r.join("obsolete").exists());
}

#[test]
fn desktop_retry_directory_revalidates_before_allowing_children() {
    let s = Sandbox::new();
    put(s.l.join("folder/file"), "copy", 1);
    let plan = s.plan();
    fs::create_dir(s.r.join("folder")).unwrap();
    let p = Progress::default();
    p.enable_questions();
    std::thread::scope(|scope| {
        let run = scope.spawn(|| plan.apply(&p));
        let issue = answer_issue(&p, None, |_| {
            fs::remove_dir(s.r.join("folder")).unwrap();
            Decision::Retry
        });
        run.join().unwrap().unwrap();
        assert_eq!(issue.path, Path::new("folder"));
    });
    assert_eq!(read(s.r.join("folder/file")), "copy");
    assert_eq!(p.retries.load(Relaxed), 1);
}

#[cfg(unix)]
#[test]
fn direct_link_skip_keeps_prior_baseline_and_allows_independent_links() {
    use std::os::unix::fs::symlink;
    let mut s = Sandbox::new();
    s.job.links = LinkMode::Direct;
    s.job.continue_on_error = true;
    symlink("original", s.l.join("link")).unwrap();
    s.sync();
    let saved = s.plan().pairs[0].history[Path::new("link")].clone();
    for (name, target) in [("link", "updated"), ("other", "missing")] {
        let path = s.l.join(name);
        if name == "link" {
            fs::remove_file(&path).unwrap();
        }
        symlink(target, &path).unwrap();
        links::set_time(&path, SystemTime::now() + Duration::from_secs(10)).unwrap();
    }
    let plan = s.plan();
    fs::remove_file(s.l.join("link")).unwrap();
    symlink("unexpected", s.l.join("link")).unwrap();
    let p = Progress::default();
    assert!(plan.apply(&p).is_err());
    assert_eq!(p.file_errors.lock().unwrap().len(), 1);
    assert_eq!(
        fs::read_link(s.r.join("link")).unwrap(),
        Path::new("original")
    );
    assert_eq!(
        fs::read_link(s.r.join("other")).unwrap(),
        Path::new("missing")
    );
    let next = s.plan();
    assert_eq!(next.pairs[0].history[Path::new("link")], saved);
}

#[cfg(unix)]
#[test]
fn failed_new_root_skips_one_pair_without_locks_or_baseline() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let mut s = Sandbox::new();
    s.job.continue_on_error = true;
    s.job.read_ffs_history = true;
    s.job.portable_history = true;
    let missing = s.r.join("parent/destination");
    s.job.pairs[0].right = missing.display().to_string();
    put(s.l.join("nested/never"), "left", 1);
    let second = s._temp.path().join("second");
    let dest = s._temp.path().join("dest");
    fs::create_dir(&dest).unwrap();
    put(second.join("kept"), "second", 1);
    s.job.pairs.push(Pair {
        left: second.display().to_string(),
        right: dest.display().to_string(),
        local: Overrides::default(),
    });
    let plan = s.plan();
    let p = Progress::default();
    fs::set_permissions(&s.r, fs::Permissions::from_mode(0o555)).unwrap();
    let outcome = plan.apply(&p);
    fs::set_permissions(&s.r, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(outcome.is_err());
    assert!(
        p.file_errors
            .lock()
            .unwrap()
            .contains_key(&(0, plan.pairs[0].roots[1].clone()))
    );
    assert_eq!(read(dest.join("kept")), "second");
    assert!(!missing.exists());
    assert!(!plan.pairs[0].file.exists());
    assert!(!s.l.join("sync.ffs_db").exists());
    assert!(!s.l.join("sync.ffs_lock").exists());
    p.start_pass();
    s.plan().apply(&p).unwrap();
    assert_eq!(read(missing.join("nested/never")), "left");
}

#[cfg(unix)]
#[test]
fn retrying_new_root_does_not_adopt_an_appeared_directory() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let mut s = Sandbox::new();
    let root = s.r.join("target");
    s.job.pairs[0].right = root.display().to_string();
    put(s.l.join("new"), "source", 1);
    let plan = s.plan();
    fs::set_permissions(&s.r, fs::Permissions::from_mode(0o555)).unwrap();
    let p = Progress::default();
    p.enable_questions();
    std::thread::scope(|scope| {
        let run = scope.spawn(|| plan.apply(&p));
        let first = answer_issue(&p, None, |_| {
            fs::set_permissions(&s.r, fs::Permissions::from_mode(0o755)).unwrap();
            put(root.join("foreign"), "keep", 1);
            Decision::Retry
        });
        let second = answer_issue(&p, Some(&first), |_| Decision::Skip);
        assert!(run.join().unwrap().is_err());
        assert_eq!(first.path, root.canonicalize().unwrap());
        assert_eq!(first.path, second.path);
    });
    assert_eq!(read(root.join("foreign")), "keep");
    assert!(!root.join("new").exists());
    assert_eq!(p.done.load(Relaxed), 0);
}

#[cfg(unix)]
#[test]
fn creation_errors_skip_both_a_real_subtree_and_unpublished_link() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let mut s = Sandbox::new();
    s.job.links = LinkMode::Direct;
    s.job.mode = Mode::Mirror;
    s.job.continue_on_error = true;
    s.job.retry_count = 1;
    s.job.retry_delay = 0;
    let readonly = s.r.join("parent");
    fs::create_dir(&readonly).unwrap();
    put(s.l.join("parent/missing/nested/file"), "blocked", 1);
    put(s.l.join("independent"), "written", 1);
    symlink("absent", s.l.join("parent/link")).unwrap();
    put(s.r.join("protected"), "old", 1);
    let plan = s.plan();
    fs::set_permissions(&readonly, fs::Permissions::from_mode(0o555)).unwrap();
    let p = Progress::default();
    let result = plan.apply(&p);
    fs::set_permissions(&readonly, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(result.is_err());
    assert_eq!(p.retries.load(Relaxed), 2);
    let errors = p.file_errors.lock().unwrap();
    assert_eq!(errors.len(), 2, "{errors:?}");
    for path in ["parent/missing", "parent/link"] {
        assert!(errors.contains_key(&(0, path.into())));
    }
    drop(errors);
    assert_eq!(fs::read_dir(&readonly).unwrap().count(), 0);
    assert_eq!(read(s.r.join("protected")), "old");
    assert_eq!(read(s.r.join("independent")), "written");
    s.sync();
    assert_eq!(read(readonly.join("missing/nested/file")), "blocked");
    assert_eq!(
        fs::read_link(readonly.join("link")).unwrap(),
        Path::new("absent")
    );
    assert!(!s.r.join("protected").exists());
}

#[test]
fn rename_parent_and_child_in_one_preview() {
    let s = Sandbox::new();
    put(s.l.join("照片甲/照片乙"), "content", 1);
    let plan = s.plan();
    let ids = [0, 1];
    let sides = [true, false];
    assert_eq!(
        plan.rename_pattern(
            &ids,
            &EditRequest {
                sides,
                ..Default::default()
            }
        ),
        "照片❶"
    );
    let edits = plan
        .preview_edits(
            &ids,
            &EditRequest {
                mode: EditMode::Rename,
                sides,
                pattern: "{nn}-❶".into(),
                first: 1,
                template: true,
                ..Default::default()
            },
        )
        .unwrap();
    plan.apply_edits(&edits, &Progress::default()).unwrap();
    assert_eq!(read(s.l.join("01-甲/02-乙")), "content");
}

#[test]
fn copy_both_versions_and_copy_to_unused_peer() {
    let s = Sandbox::new();
    put(s.l.join("same"), "left", 1);
    put(s.r.join("same"), "right", 2);
    let plan = s.plan();
    let out = s._temp.path().join("export");
    let mut query = CopyTo {
        side: CopyTo::BOTH,
        destination: out.display().to_string(),
        ..Default::default()
    };
    let p = Progress::default();
    assert_eq!(plan.copy_totals(&[0], &query).count, 2);
    plan.copy_to(&[0], &query, &p).unwrap();
    assert_eq!(read(out.join("Left/same")), "left");
    assert_eq!(read(out.join("Right/same")), "right");
    query.destination = s.r.display().to_string();
    assert!(plan.copy_to(&[0], &query, &p).is_err());
    query.side = 0;
    assert!(plan.copy_to(&[0], &query, &p).is_err());
    query.overwrite = true;
    plan.copy_to(&[0], &query, &p).unwrap();
    assert_eq!(read(s.r.join("same")), "left");
    assert!(!plan.pairs[0].file.exists());
}

#[test]
fn portable_local_retention_merges_independent_installations() {
    for custom in [false, true] {
        let mut s = Sandbox::new();
        s.job.portable_history = true;
        s.job.protection.max_count = 1;
        let vault = s._temp.path().join("vault");
        if custom {
            fs::create_dir(&vault).unwrap();
            s.job.protection.folder = vault.display().to_string();
            s.job.protection.style = crate::model::Style::File;
        }
        for i in 0..4 {
            s.data = s._temp.path().join(format!("device-{}", i % 2));
            put(s.l.join("dir/a.txt"), &format!("v{i}"), i * 10);
            s.sync();
        }
        let versions = versions::list(&s.job, 0, &s.data).unwrap();
        assert_eq!(versions.len(), 1);
        assert_eq!(
            read(versions[0].restore(&s.data, &Progress::default()).unwrap()),
            "v2"
        );
        assert!(!vault.join("sync.ffs_lock").exists());
    }
}

#[test]
fn portable_retention_protects_same_stamp_substitution() {
    let mut s = Sandbox::new();
    s.job.portable_history = true;
    s.job.protection.max_count = 1;
    put(s.l.join("a"), "one", 1);
    s.sync();
    put(s.l.join("a"), "two", 11);
    s.sync();
    let list = versions::list(&s.job, 0, &s.data).unwrap();
    let old = list[0].directory().unwrap().join("a");
    put(old.clone(), "BAD", 1);
    s.data = s._temp.path().join("different");
    put(s.l.join("a"), "next", 21);
    let err = s
        .plan()
        .apply(&Progress::default())
        .err()
        .expect("清理已替换的版本必须失败");
    assert!(format!("{err:#}").contains("内容已改变"), "{err:#}");
    assert_eq!(read(old), "BAD");
    assert_eq!(read(s.r.join("a")), "next");
}

#[test]
fn portable_retention_never_overwrites_conflicting_receipts() {
    let mut s = Sandbox::new();
    s.job.portable_history = true;
    s.job.protection.max_count = 1;
    put(s.l.join("a"), "one", 1);
    s.sync();
    put(s.l.join("a"), "two", 11);
    s.sync();
    let path = s.r.join(".shadowfilesync/retention-native-v1.json");
    let mut records: Vec<(String, Stamp)> =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    records[0].1.hash = Some(transfer::digest(b"BAD"));
    let changed = serde_json::to_vec(&records).unwrap();
    fs::write(&path, &changed).unwrap();
    let err = s
        .plan()
        .apply(&Progress::default())
        .err()
        .expect("共享摘要冲突");
    assert!(format!("{err:#}").contains("版本摘要不一致"), "{err:#}");
    assert_eq!(fs::read(path).unwrap(), changed);
}

#[cfg(unix)]
#[test]
fn portable_retention_keeps_nonportable_names_local() {
    let mut s = Sandbox::new();
    s.job.portable_history = true;
    s.job.protection.max_count = 1;
    for i in 1..=3 {
        put(s.l.join("name:1"), &format!("v{i}"), i * 10);
        s.sync();
    }
    assert_eq!(versions::list(&s.job, 0, &s.data).unwrap().len(), 1);
    assert!(
        !s.r.join(".shadowfilesync/retention-native-v1.json")
            .exists()
    );
}

#[test]
fn local_retention_without_copy_locks_only_the_indexed_side() {
    let mut s = Sandbox::new();
    s.job.protection.max_count = 1;
    put(s.l.join("file"), "old", 1);
    s.sync();
    put(s.l.join("file"), "replacement", 11);
    s.sync();
    let plan = s.plan();
    let writers = preflight::acquire(
        &plan,
        &[],
        &preflight::shared_roots(&plan),
        &Default::default(),
        &Progress::default(),
    )
    .unwrap();
    assert!(!s.l.join("sync.ffs_lock").exists());
    assert!(s.r.join("sync.ffs_lock").is_file());
    drop(writers);
    assert!(!s.r.join("sync.ffs_lock").exists());
}

#[cfg(unix)]
#[test]
fn desktop_delete_retry_checks_direct_link_again_after_prompt() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    for (replace, late) in [
        (false, None),
        (true, None),
        (false, Some(0)),
        (false, Some(1)),
    ] {
        let mut s = Sandbox::new();
        s.job.mode = Mode::Mirror;
        s.job.links = LinkMode::Direct;
        s.job.protection.deletion = crate::model::Deletion::Permanent;
        let parent = s.r.join("folder");
        let link = parent.join("link");
        fs::create_dir(&parent).unwrap();
        symlink("old", &link).unwrap();
        let plan = s.plan();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
        let p = Progress::default();
        p.enable_questions();
        std::thread::scope(|scope| {
            let run = scope.spawn(|| plan.apply(&p));
            let issue = answer_issue(&p, None, |_| {
                fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
                if replace {
                    fs::remove_file(&link).unwrap();
                    symlink("new", &link).unwrap();
                }
                if let Some(side) = late {
                    fs::write([&s.l, &s.r][side].join(".sync.ffs_lock"), b"busy").unwrap();
                }
                Decision::Retry
            });
            assert_eq!(run.join().unwrap().is_err(), replace || late.is_some());
            assert!(issue.retryable);
            assert_eq!(issue.path, Path::new("folder/link"));
        });
        if replace {
            assert_eq!(fs::read_link(&link).unwrap(), Path::new("new"));
        } else if let Some(side) = late {
            assert_eq!(fs::read_link(&link).unwrap(), Path::new("old"));
            assert_eq!(read([&s.l, &s.r][side].join(".sync.ffs_lock")), "busy");
        } else {
            assert!(!parent.exists());
        }
    }
}

#[test]
fn mixed_worker_limits_overlap_only_for_independent_endpoints() {
    let mut s = Sandbox::new();
    let mut other = s.job.pairs[0].clone();
    let second = s._temp.path().join("source");
    let target = s._temp.path().join("dest");
    fs::create_dir(&target).unwrap();
    put(second.join("b"), "second", 2);
    put(s.l.join("a"), "first", 1);
    other.left = second.display().to_string();
    other.right = target.display().to_string();
    other.local.io.workers = 2;
    s.job.pairs[0].local.io.workers = 1;
    s.job.pairs.push(other);
    let mut plan = s.plan();
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(read(s.r.join("a")), "first");
    assert_eq!(read(target.join("b")), "second");

    // Exercise scheduling without relying on a second mounted volume.
    let coordinator = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let check = |pairs: &[PairState], independent| {
        let entered = AtomicU64::new(0);
        let active = AtomicU64::new(0);
        let peak = AtomicU64::new(0);
        let limits = coordinator.install(|| {
            parallel::run(
                &s.job,
                pairs,
                &mut Workers::new(false),
                pairs,
                |i, state| (i, state.policy),
                |_, _| {
                    peak.fetch_max(active.fetch_add(1, Relaxed) + 1, Relaxed);
                    entered.fetch_add(1, Relaxed);
                    if independent {
                        let until = std::time::Instant::now() + Duration::from_secs(3);
                        while entered.load(Relaxed) < 2 && std::time::Instant::now() < until {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    }
                    active.fetch_sub(1, Relaxed);
                    Ok(rayon::current_num_threads())
                },
            )
            .unwrap()
        });
        assert_eq!(limits, [1, 2]);
        assert_eq!(peak.load(Relaxed), if independent { 2 } else { 1 });
    };
    check(&plan.pairs, false);
    for side in 0..2 {
        let path = format!("ftp://user@example.invalid/path{side}");
        plan.pairs[1].anchors[side] = roots::Anchor::endpoint(&path, plan.at).unwrap().1;
    }
    check(&plan.pairs, true);
    plan.pairs[0].anchors[0] = plan.pairs[1].anchors[1].clone();
    check(&plan.pairs, false);
}

#[cfg(unix)]
#[test]
#[ignore = "scripts/check_sftp.py --restore supplies the SFTP fixture"]
fn loopback_sftp_link_restore() {
    let home = PathBuf::from(std::env::var_os("SFS_FIXTURE_HOME").unwrap());
    let port: u16 = std::env::var("SFS_FIXTURE_PORT").unwrap().parse().unwrap();
    let account = format!("sftp://fixture@127.0.0.1:{port}");
    remote_empty_legacy_dirs(&account);
    remote_editor_batch(format!("{account}/multi"));
    let mut s = Sandbox::new();
    s.job.links = LinkMode::Direct;
    s.job.pairs[0].right = format!("{account}/unix-links");
    std::os::unix::fs::symlink("/local-link", s.l.join("local")).unwrap();
    let plan = s.plan();
    for (side, name, destination) in [
        (0, "local", format!("{account}/link-export")),
        (1, "item", s.r.display().to_string()),
    ] {
        let id = plan
            .rows
            .iter()
            .position(|r| r.path(side) == Path::new(name))
            .unwrap();
        let request = CopyTo {
            side,
            destination,
            ..Default::default()
        };
        plan.copy_to(&[id], &request, &Progress::default()).unwrap();
        assert!(plan.copy_to(&[id], &request, &Progress::default()).is_err());
    }
    assert_eq!(
        fs::read_link(s.r.join("item")).unwrap(),
        Path::new("/broken-three")
    );
    s.job.pairs[0].left.clear();
    for (destination, vault, name) in [
        (
            format!("{account}/copy"),
            home.join("local-vault").display().to_string(),
            "item",
        ),
        (
            home.join("links-right").display().to_string(),
            format!("{account}/vault"),
            "old",
        ),
    ] {
        s.job.pairs[0].right = destination;
        s.job.protection.folder = vault;
        let list = versions::list(&s.job, 0, &s.data).unwrap();
        let version = list.iter().find(|v| v.name() == Path::new(name)).unwrap();
        assert_eq!(version.kind(), Some("符号链接"));
        version.restore(&s.data, &Progress::default()).unwrap();
    }
}

#[test]
fn desktop_archive_failure_offers_skip_only_and_protects_pending_deletions() {
    for deletion in [false, true] {
        let mut s = Sandbox::new();
        s.job.mode = Mode::Mirror;
        s.job.pairs[0].local.io.workers = 1;
        s.job.protection.style = crate::model::Style::Replace;
        if !deletion {
            put(s.l.join("blocked"), "updated", 5);
        }
        put(s.r.join("blocked"), "prior", 1);
        let unknown = s.r.join(".shadowfilesync/versions/latest/blocked");
        put(unknown.clone(), "foreign", 1);
        put(s.l.join("independent"), "copy", 1);
        put(s.r.join("pending"), "protected", 1);
        let plan = s.plan();
        let p = Progress::default();
        p.enable_questions();
        std::thread::scope(|scope| {
            let run = scope.spawn(|| plan.apply(&p));
            let issue = answer_issue(&p, None, |_| Decision::Skip);
            assert!(run.join().unwrap().is_err());
            assert!(!issue.retryable);
            assert_eq!(issue.path, Path::new("blocked"));
        });
        assert_eq!(p.done.load(Relaxed), 1);
        assert_eq!(p.file_errors.lock().unwrap().len(), 1);
        assert_eq!(read(unknown), "foreign");
        assert_eq!(read(s.r.join("blocked")), "prior");
        assert_eq!(read(s.r.join("pending")), "protected");
        assert_eq!(read(s.r.join("independent")), "copy");
    }
}

#[test]
fn custom_vault_is_previewed_once_and_created_only_for_selected_archives() {
    let mut s = Sandbox::new();
    let vault = s._temp.path().join("missing/nested/vault");
    s.job.protection.folder = vault.display().to_string();
    s.job.protection.max_count = 1;
    s.job.mode = Mode::Mirror;
    put(s.l.join("new"), "created", 1);
    let plan = s.plan();
    assert_eq!(plan.new_roots().count(), 0);
    plan.apply(&Progress::default()).unwrap();
    assert!(!vault.exists());
    let mut second = s.job.pairs[0].clone();
    let src = s._temp.path().join("source");
    let dst = s._temp.path().join("target");
    fs::create_dir(&src).unwrap();
    put(dst.join("other"), "deleted", 2);
    second.left = src.display().to_string();
    second.right = dst.display().to_string();
    s.job.pairs.push(second);
    put(s.l.join("new"), "changed", 6);
    let mut plan = s.plan();
    assert_eq!(plan.new_roots().count(), 1);
    assert!(!vault.exists());
    for row in &mut plan.rows {
        row.selected = false;
    }
    assert_eq!(plan.new_roots().count(), 0);
    plan.apply(&Progress::default()).unwrap();
    assert!(!vault.exists());
    s.sync();
    assert!(vault.is_dir());
    assert_eq!(read(s.r.join("new")), "changed");
    assert!(!dst.join("other").exists());
    for (pair, expected) in ["created", "deleted"].iter().enumerate() {
        let list = versions::list(&s.job, pair, &s.data).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(
            read(list[0].restore(&s.data, &Progress::default()).unwrap()),
            *expected
        );
    }
}

#[test]
fn vault_creation_rejects_collision_overlap_and_replaced_parent() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    put(s.r.join("keep"), "data", 1);
    let parent = s._temp.path().join("storage");
    let vault = parent.join("backup");
    fs::create_dir(&parent).unwrap();
    s.job.protection.folder = vault.display().to_string();
    let plan = s.plan();
    fs::create_dir(&vault).unwrap();
    assert!(plan.apply(&Progress::default()).is_err());
    assert_eq!(fs::read_dir(&vault).unwrap().count(), 0);
    fs::remove_dir(&vault).unwrap();
    #[cfg(unix)]
    {
        let plan = s.plan();
        fs::rename(&parent, s._temp.path().join("gone")).unwrap();
        fs::create_dir(&parent).unwrap();
        assert!(plan.apply(&Progress::default()).is_err());
        assert!(!vault.exists());
    }
    let nested = s.l.join("bad/vault");
    s.job.protection.folder = nested.display().to_string();
    assert!(s.plan().apply(&Progress::default()).is_err());
    assert!(!s.l.join("bad").exists());
    assert_eq!(read(s.r.join("keep")), "data");
}

#[test]
fn significant_difference_threshold_uses_each_pair_and_current_selection() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.stop_on_difference = true;
    for i in 0..10 {
        put(s.l.join(format!("new-{i}")), "one", 1);
    }
    assert!(!s.plan().stop_for_difference(), "initial one-sided copy");
    fs::remove_file(s.l.join("new-9")).unwrap();
    put(s.r.join("stale"), "two", 1);
    let mut plan = s.plan();
    assert!(plan.stop_for_difference());
    plan.rows
        .iter_mut()
        .find(|r| r.action.deletes())
        .unwrap()
        .selected = false;
    assert!(!plan.stop_for_difference());
    for i in 0..10 {
        for dir in [&s.l, &s.r] {
            put(dir.join(format!("same-{i}")), "same", 1);
        }
    }
    assert!(!s.plan().stop_for_difference(), "exactly half");
    for dir in [&s.l, &s.r] {
        fs::remove_file(dir.join("same-0")).unwrap();
    }
    let l = s._temp.path().join("left2");
    let r = s._temp.path().join("right2");
    for dir in [&l, &r] {
        fs::create_dir(dir).unwrap();
        for i in 0..20 {
            put(dir.join(format!("same-{i}")), "same", 1);
        }
    }
    s.job.pairs.push(Pair {
        left: l.display().to_string(),
        right: r.display().to_string(),
        local: Default::default(),
    });
    let warnings = s.plan().warnings().differences;
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("第 1 组"));
}

#[cfg(windows)]
#[test]
#[ignore = "Requires a compression-capable NTFS volume"]
fn native_ntfs_compression_files_and_directory_inheritance() {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_COMPRESSED;
    let mut s = Sandbox::new();
    s.job.verify = true;
    let dir = s.l.join("compressed-dir");
    let file = s.l.join("compressed-file");
    fs::create_dir(&dir).unwrap();
    fs::write(&file, vec![42u8; 256 * 1024]).unwrap();
    let compressed = |path: &Path| {
        assert_ne!(
            path.metadata().unwrap().file_attributes() & FILE_ATTRIBUTE_COMPRESSED,
            0,
            "{path:?}"
        );
    };
    for path in [&dir, &file] {
        assert!(
            std::process::Command::new("compact.exe")
                .arg("/C")
                .arg(path)
                .status()
                .unwrap()
                .success()
        );
        compressed(path);
    }
    s.sync();
    let output = s.r.join("compressed-file");
    compressed(&output);
    assert_eq!(fs::read(output).unwrap(), fs::read(file).unwrap());
    let target = s.r.join("compressed-dir");
    compressed(&target);
    let child = target.join("later");
    fs::write(&child, b"sample").unwrap();
    compressed(&child);
}

#[cfg(any(unix, windows))]
#[test]
fn simultaneous_renames_use_both_update_rules_and_allow_manual_resolution() {
    let mut s = Sandbox::new();
    s.job.portable_history = true;
    put(s.l.join("base"), "same", 1);
    s.sync();
    fs::rename(s.l.join("base"), s.l.join("one")).unwrap();
    fs::rename(s.r.join("base"), s.r.join("two")).unwrap();
    s.data = s._temp.path().join("other-device");
    let plan = s.plan();
    assert_eq!(plan.rows.len(), 1);
    let row = &plan.rows[0];
    assert_eq!(row.diff, Diff::Moved);
    assert_eq!(row.action, Action::Conflict);
    assert_eq!(row.path(0), Path::new("one"));
    assert_eq!(row.path(1), Path::new("two"));
    s.job.mode = Mode::Changes;
    for dir in [Direction::Left, Direction::Right, Direction::Skip] {
        s.job.changes.0 = [[Direction::Review, dir, Direction::Review]; 2];
        let plan = s.plan();
        assert_eq!(plan.rows[0].action, row.directional(dir));
    }
    s.job.mode = Mode::TwoWay;
    s.job.filters.ignores[0] = true;
    let mut resolve = s.plan();
    resolve.rows[0].choose(Action::ToLeft);
    resolve.apply(&Progress::default()).unwrap();
    assert!(!s.l.join("one").exists());
    assert_eq!(read(s.l.join("two")), "same");
    assert_eq!(s.plan().rows[0].diff, Diff::Equal);
}

#[cfg(any(unix, windows))]
#[test]
fn simultaneous_renames_require_unchanged_contents_absent_base_and_same_parent() {
    for scenario in ["different", "occupied", "separate", "disabled"] {
        let mut s = Sandbox::new();
        put(s.l.join("base"), "same", 1);
        s.sync();
        fs::rename(s.l.join("base"), s.l.join("one")).unwrap();
        fs::rename(s.r.join("base"), s.r.join("two")).unwrap();
        match scenario {
            "different" => put(s.r.join("two"), "edit", 1),
            "occupied" => put(s.l.join("base"), "other", 3),
            "separate" => {
                fs::create_dir(s.l.join("sub")).unwrap();
                fs::rename(s.l.join("one"), s.l.join("sub/one")).unwrap();
            }
            _ => s.job.detect_moves = false,
        }
        assert!(
            s.plan().rows.iter().all(|r| r.diff != Diff::Moved),
            "{scenario}"
        );
    }
}

#[test]
fn missing_history_ids_use_side_times_and_preserve_ambiguous_copies() {
    let mut s = Sandbox::new();
    s.job.tolerance = 5;
    for (name, data) in [("a", "111"), ("b", "222"), ("c", "333"), ("d", "333")] {
        put(s.l.join(name), data, 1);
        put(s.r.join(name), data, 4);
    }
    s.sync();
    let mut plan = s.plan();
    let pair = &mut plan.pairs[0];
    for stamps in pair.history.values_mut() {
        stamps[0].file_id = None;
    }
    crate::model::write_json(&pair.file, &pair.history).unwrap();
    for name in ["a", "b", "c", "d"] {
        fs::rename(s.l.join(name), s.l.join(format!("new-{name}"))).unwrap();
    }
    s.job.mode = Mode::Changes;
    s.job.changes.0[0] = [Direction::Skip, Direction::Right, Direction::Skip];
    let plan = s.plan();
    let totals = Totals::calculate(&plan.rows);
    assert_eq!((totals.moved, totals.count, totals.bytes), (2, 2, 0));
    plan.apply(&Progress::default()).unwrap();
    for name in ["a", "b"] {
        assert!(s.r.join(format!("new-{name}")).is_file());
        assert!(!s.r.join(name).exists());
    }
    for name in ["c", "d"] {
        assert!(!s.r.join(format!("new-{name}")).exists());
        assert!(s.r.join(name).is_file());
    }
}

#[cfg(any(unix, windows))]
#[test]
fn partial_sync_keeps_the_absent_baseline_for_dual_rename_resolution() {
    let s = Sandbox::new();
    put(s.l.join("base"), "same", 1);
    s.sync();
    fs::rename(s.l.join("base"), s.l.join("one")).unwrap();
    fs::rename(s.r.join("base"), s.r.join("two")).unwrap();
    put(s.l.join("independent"), "ok", 2);
    let mut plan = s.plan();
    plan.limited = true;
    let row = plan
        .rows
        .iter_mut()
        .find(|r| r.diff == Diff::Moved)
        .unwrap();
    row.choose(Action::Skip);
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(read(s.r.join("independent")), "ok");
    let next = s.plan();
    assert_eq!(Totals::calculate(&next.rows).conflicts, 1);
    assert!(next.pairs[0].history.contains_key(Path::new("base")));
}

#[test]
fn portable_archives_precede_limits_and_trim_on_clean_device_switch() {
    for custom in [false, true] {
        let mut s = Sandbox::new();
        s.job.portable_history = true;
        if custom {
            s.job.protection.folder = s._temp.path().join("vault").display().to_string();
        }
        for i in 0..3 {
            put(s.l.join("dir/file"), &format!("v{i}"), i * 10);
            s.sync();
        }
        let before = versions::list(&s.job, 0, &s.data).unwrap();
        assert_eq!(before.len(), 2);
        s.data = s._temp.path().join("clean-client");
        s.job.protection.max_count = 1;
        let preview = s.plan();
        assert_eq!(Totals::calculate(&preview.rows).count, 0);
        assert_eq!(versions::list(&s.job, 0, &s.data).unwrap().len(), 2);
        preview.apply(&Progress::default()).unwrap();
        let after = versions::list(&s.job, 0, &s.data).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(
            read(after[0].restore(&s.data, &Progress::default()).unwrap()),
            "v1"
        );
    }
}

#[test]
fn late_local_writer_during_preflight_blocks_copy_and_mirror_deletion() {
    for (side, name) in [
        (0, "sync.ffs_lock"),
        (0, ".sync.ffs_lock"),
        (1, ".sync.ffs_lock"),
    ] {
        let mut s = Sandbox::new();
        s.job.mode = Mode::Mirror;
        s.job.compare = Compare::Content;
        s.job.protection.deletion = crate::model::Deletion::Permanent;
        put(s.l.join("file"), "before", 1);
        put(s.r.join("obsolete"), "preserve", 1);
        let plan = s.plan();
        put(s.l.join("file"), "changed-size", 1);
        let marker = [&s.l, &s.r][side].join(name);
        let p = Progress::default();
        p.enable_questions();
        std::thread::scope(|scope| {
            let run = scope.spawn(|| plan.apply(&p));
            answer_issue(&p, None, |_| {
                put(s.l.join("file"), "before", 1);
                fs::write(&marker, b"another writer").unwrap();
                Decision::Retry
            });
            let error = run.join().unwrap().err().expect("late lock ignored");
            assert!(format!("{error:#}").contains("目录锁"), "{error:#}");
        });
        assert_eq!(read(marker), "another writer");
        assert!(!s.r.join("file").exists());
        assert_eq!(read(s.r.join("obsolete")), "preserve");
        assert!(!s.r.join("sync.ffs_lock").exists());
    }
}

#[test]
fn copy_into_disjoint_pair_subfolder_uses_root_and_preserves_source() {
    let s = Sandbox::new();
    put(s.l.join("folder/input"), "from left", 1);
    put(s.r.join("other"), "from right", 2);
    let plan = s.plan();
    let ids: Vec<_> = (0..plan.rows.len()).collect();
    let parent = s.r.join("collection");
    let out = parent.join("nested");
    let mut query = CopyTo {
        destination: out.display().to_string(),
        side: CopyTo::MIXED,
        mixed: ids
            .iter()
            .map(|&id| (id, usize::from(plan.rows[id].sides[0].is_none())))
            .collect::<HashMap<_, _>>()
            .into(),
        ..Default::default()
    };
    let p = Progress::default();
    let lock = s.r.join("sync.ffs_lock");
    fs::write(&lock, b"busy").unwrap();
    assert!(plan.copy_to(&ids, &query, &p).is_err());
    assert!(!parent.exists());
    fs::remove_file(lock).unwrap();
    let (result, refresh) = plan.copy_selected(&ids, &query, &p);
    result.unwrap();
    assert!(refresh);
    assert_eq!(read(out.join("folder/input")), "from left");
    assert_eq!(read(out.join("other")), "from right");
    assert!(!out.join(".shadowfilesync").exists());
    assert_eq!(read(s.r.join("other")), "from right");
    assert!(plan.copy_to(&ids, &query, &p).is_err());
    query.overwrite = true;
    plan.copy_to(&ids, &query, &p).unwrap();
    for dest in [
        s.l.join("folder/sub"),
        s.l.join("folder"),
        s.r.join(".shadowfilesync/target"),
        s.r.join("sync.ffs_db/target"),
    ] {
        query.destination = dest.display().to_string();
        assert!(plan.copy_to(&ids, &query, &p).is_err());
    }
    assert!(!s.l.join("folder/sub").exists());
    assert!(!plan.pairs[0].file.exists());
}

#[test]
fn copy_into_missing_peer_creates_its_root_and_rejects_stale_preview() {
    for nested in ["", "new/deep"] {
        let s = Sandbox::new();
        fs::remove_dir(&s.r).unwrap();
        put(s.l.join("dir/a"), "hello", 1);
        let plan = s.plan();
        let id = plan
            .rows
            .iter()
            .position(|r| r.rel == Path::new("dir/a"))
            .unwrap();
        let out = s.r.join(nested);
        let query = CopyTo {
            destination: out.display().to_string(),
            relative: false,
            ..Default::default()
        };
        let (result, refresh) = plan.copy_selected(&[id], &query, &Progress::default());
        result.unwrap();
        assert!(refresh);
        assert_eq!(read(out.join("a")), "hello");
        fs::remove_file(out.join("a")).unwrap();
        assert!(plan.copy_to(&[id], &query, &Progress::default()).is_err());
        assert!(!out.join("a").exists());
    }
}

#[test]
fn mixed_copy_nearest_directory_override_uses_its_actual_spelling() {
    let s = Sandbox::new();
    put(s.l.join("Folder/Sub/shared"), "left", 1);
    put(s.l.join("Folder/Sub/left-only"), "extra", 1);
    put(s.r.join("folder/sub/shared"), "right", 1);
    put(s.r.join("folder/sub/right-only"), "extra", 1);
    let plan = s.plan();
    let id = |rel: &str| {
        plan.rows
            .iter()
            .position(|row| row.rel == Path::new(rel))
            .unwrap()
    };
    let chosen = HashMap::from([(id("Folder"), 0), (id("Folder/Sub"), 1)]);
    let marked = chosen.keys().copied().collect();
    let ids = plan.copy_selection(&marked);
    let sources = plan.selected_sources(&ids, &marked, &chosen, 0);
    assert_eq!(sources.get(&id("Folder/Sub/shared")), Some(&1));
    assert_eq!(sources.get(&id("Folder/Sub/right-only")), Some(&1));
    assert!(!sources.contains_key(&id("Folder/Sub/left-only")));
    let out = s._temp.path().join("export");
    let query = CopyTo {
        destination: out.display().to_string(),
        side: CopyTo::MIXED,
        mixed: sources.into(),
        ..Default::default()
    };
    let (result, refresh) = plan.copy_selected(&ids, &query, &Progress::default());
    result.unwrap();
    assert!(!refresh);
    assert_eq!(read(out.join("Folder/sub/shared")), "right");
    assert_eq!(read(out.join("Folder/sub/right-only")), "extra");
    assert!(!out.join("Folder/sub/left-only").exists());
    let visible: Vec<_> = fs::read_dir(out)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .filter(|name| name != ".shadowfilesync")
        .collect();
    assert_eq!(visible, ["Folder"]);
}

#[cfg(unix)]
#[test]
fn copy_over_link_replaces_only_the_link_and_rechecks_its_target() {
    use std::os::unix::fs::symlink;
    let mut s = Sandbox::new();
    s.job.links = LinkMode::Direct;
    let outside = s._temp.path().join("outside");
    put(outside.clone(), "preserve", 1);
    let out = s.r.join("nested");
    fs::create_dir(&out).unwrap();
    let target = out.join("alias");
    symlink("../broken", s.l.join("alias")).unwrap();
    symlink(&outside, &target).unwrap();
    let plan = s.plan();
    let id = plan
        .rows
        .iter()
        .position(|r| r.rel == Path::new("alias"))
        .unwrap();
    let mut query = CopyTo {
        destination: out.display().to_string(),
        ..Default::default()
    };
    let p = Progress::default();
    assert!(plan.copy_to(&[id], &query, &p).is_err());
    assert_eq!(fs::read_link(&target).unwrap(), outside);
    query.overwrite = true;
    let (prepared, _) = plan.prepare_copy(&[id], &query, &p).unwrap();
    fs::remove_file(&target).unwrap();
    symlink("new-target", &target).unwrap();
    assert!(prepared.apply(&p).is_err());
    assert_eq!(fs::read_link(&target).unwrap(), Path::new("new-target"));
    fs::remove_file(&target).unwrap();
    symlink(&outside, &target).unwrap();
    plan.copy_to(&[id], &query, &p).unwrap();
    assert_eq!(fs::read_link(&target).unwrap(), Path::new("../broken"));
    assert_eq!(read(outside), "preserve");
    fs::remove_file(&target).unwrap();
    put(target.clone(), "ordinary", 3);
    assert!(plan.copy_to(&[id], &query, &p).is_err());
    assert_eq!(read(target), "ordinary");
}

#[test]
fn copy_into_peer_rechecks_the_destination_directory_after_preflight() {
    let s = Sandbox::new();
    put(s.l.join("source"), "safe", 1);
    let dest = s.r.join("collection");
    fs::create_dir(&dest).unwrap();
    let plan = s.plan();
    let id = plan
        .rows
        .iter()
        .position(|r| r.rel == Path::new("source"))
        .unwrap();
    let p = Progress::default();
    let (export, refresh) = plan
        .prepare_copy(
            &[id],
            &CopyTo {
                destination: dest.display().to_string(),
                ..Default::default()
            },
            &p,
        )
        .unwrap();
    assert!(refresh);
    fs::rename(&dest, s.r.join("replaced")).unwrap();
    fs::create_dir(&dest).unwrap();
    assert!(export.apply(&p).is_err());
    assert!(!dest.join("source").exists());
    assert!(!s.r.join("replaced/source").exists());
}

#[test]
fn copy_to_existing_directory_is_idempotent_and_preserves_contents() {
    let s = Sandbox::new();
    fs::create_dir(s.l.join("empty")).unwrap();
    let dest = s._temp.path().join("out");
    put(dest.join("empty/keep"), "untouched", 1);
    let plan = s.plan();
    let p = Progress::default();
    let request = CopyTo {
        destination: dest.display().to_string(),
        ..Default::default()
    };
    let before = fs::metadata(dest.join("empty"))
        .unwrap()
        .modified()
        .unwrap();
    let totals = plan.copy_to(&[0], &request, &p).unwrap();
    assert_eq!((totals.count, totals.bytes, totals.replace), (1, 0, 0));
    assert_eq!(p.done.load(Relaxed), 1);
    assert_eq!(read(dest.join("empty/keep")), "untouched");
    assert_eq!(
        fs::metadata(dest.join("empty"))
            .unwrap()
            .modified()
            .unwrap(),
        before
    );
}

#[test]
fn mixed_rename_preserves_literals_numbering_and_unselected_peers() {
    let s = Sandbox::new();
    for root in [&s.l, &s.r] {
        for name in ["P{n}❶-甲.txt", "P{n}❶-乙.txt"] {
            put(root.join(name), "original", 1);
        }
    }
    let plan = s.plan();
    let a = plan
        .rows
        .iter()
        .position(|r| r.path(0) == Path::new("P{n}❶-甲.txt"))
        .unwrap();
    let b = 1 - a;
    let ids = [b, a];
    let mut request = EditRequest {
        mixed: [(a, 0), (b, 1)].into(),
        template: true,
        first: 1,
        ..Default::default()
    };
    request.pattern = plan.rename_pattern(&ids, &request);
    assert_eq!(request.pattern, "P{{n}{❶}-❶.txt");
    assert!(plan.preview_edits(&ids, &request).is_err());
    request.pattern.insert_str(0, "{nn}-");
    let edits = plan.preview_edits(&ids, &request).unwrap();
    plan.apply_edits(&edits, &Progress::default()).unwrap();
    for path in [
        s.l.join("02-P{n}❶-甲.txt"),
        s.r.join("01-P{n}❶-乙.txt"),
        s.r.join("P{n}❶-甲.txt"),
        s.l.join("P{n}❶-乙.txt"),
    ] {
        assert_eq!(read(path), "original");
    }
}

#[test]
fn mixed_rename_uses_left_name_to_break_ties() {
    let s = Sandbox::new();
    put(s.l.join("ab"), "l", 1);
    put(s.r.join("ba"), "r", 2);
    let plan = s.plan();
    let a = plan.rows.iter().position(|r| r.sides[0].is_some()).unwrap();
    let b = 1 - a;
    let mut req = EditRequest {
        mixed: [(a, 0), (b, 1)].into(),
        template: true,
        ..Default::default()
    };
    req.pattern = plan.rename_pattern(&[b, a], &req);
    assert_eq!(req.pattern, "❶a❷");
    assert!(plan.preview_edits(&[b, a], &req).is_err());
}

#[cfg(unix)]
#[test]
fn desktop_rename_retry_and_skip_protect_children() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    for mode in [EditMode::Rename, EditMode::Remove] {
        for scenario in ["retry", "replace", "occupied", "swap", "skip", "lock"] {
            if mode == EditMode::Remove && scenario == "occupied" {
                continue;
            }
            let mut s = Sandbox::new();
            s.job.retry_count = 0;
            let parent = s.l.join("folder");
            let child = parent.join("file");
            put(child.clone(), "old", 1);
            put(s.l.join("other"), "other", 2);
            let plan = s.plan();
            let edits = plan
                .preview_edits(
                    &[0, 1, 2],
                    &EditRequest {
                        mode,
                        sides: [true, false],
                        template: true,
                        pattern: "new-{name}".into(),
                        ..Default::default()
                    },
                )
                .unwrap();
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
            let p = Progress::default();
            p.enable_questions();
            std::thread::scope(|scope| {
                let run = scope.spawn(|| plan.apply_edits(&edits, &p));
                let issue = answer_issue(&p, None, |_| {
                    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
                    match scenario {
                        "lock" => fs::write(s.l.join(".sync.ffs_lock"), b"busy").unwrap(),
                        "swap" => {
                            fs::remove_file(&child).unwrap();
                            put(child.clone(), "old", 1);
                        }
                        "replace" => put(child.clone(), "new", 1),
                        "occupied" => put(parent.join("new-file"), "other", 2),
                        "skip" => return Decision::Skip,
                        _ => (),
                    }
                    Decision::Retry
                });
                assert!(issue.retryable);
                assert_eq!(issue.path, Path::new("folder/file"));
                assert_eq!(run.join().unwrap().is_ok(), scenario == "retry");
            });
            match scenario {
                "retry" if mode == EditMode::Remove => assert!(!parent.exists()),
                "swap" | "lock" => assert_eq!(read(child), "old"),
                "retry" => assert_eq!(read(s.l.join("new-folder/new-file")), "old"),
                "replace" => assert_eq!(read(child), "new"),
                "occupied" => assert_eq!(read(parent.join("new-file")), "other"),
                _ => {
                    assert_eq!(read(child), "old");
                    if mode == EditMode::Rename {
                        assert_eq!(read(s.l.join("new-other")), "other");
                    }
                    assert!(!s.l.join("other").exists());
                    assert_eq!(p.done.load(Relaxed), 1);
                }
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn retention_retry_rechecks_version_and_skip_preserves_shared_receipt() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    for scenario in [
        "retry",
        "skip",
        "ignore",
        "changed",
        "lock",
        "skip-lock",
        "unshared",
    ] {
        let mut s = Sandbox::new();
        s.job.portable_history = scenario != "unshared";
        s.job.protection.max_count = 0;
        for i in 0..3 {
            for name in ["protected/file", "other/file"] {
                put(s.l.join(name), &format!("v{i}"), 10 * i);
            }
            s.sync();
        }
        let versions = versions::list(&s.job, 0, &s.data).unwrap();
        assert_eq!(versions.len(), 4);
        let oldest = |dir: &str| {
            versions
                .iter()
                .filter_map(|v| v.directory())
                .find(|p| p.ends_with(dir) && read(p.join("file")) == "v0")
                .unwrap()
        };
        let folder = oldest("protected");
        let old = folder.join("file");
        let other = oldest("other").join("file");
        let catalog = s.r.join(".shadowfilesync/retention-native-v1.json");
        if s.job.portable_history {
            s.data = s._temp.path().join("other-device");
        }
        s.job.protection.max_count = 1;
        s.job.continue_on_error = scenario == "ignore";
        let plan = s.plan();
        let p = Progress::default();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).unwrap();
        let writable = || fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        if scenario == "ignore" {
            assert!(plan.apply(&p).is_err());
            writable();
        } else {
            p.enable_questions();
            std::thread::scope(|scope| {
                let run = scope.spawn(|| plan.apply(&p));
                let issue = answer_issue(&p, None, |_| {
                    writable();
                    match scenario {
                        "skip" => return Decision::Skip,
                        "changed" | "unshared" => put(old.clone(), "XX", 0),
                        "skip-lock" => {
                            fs::write(s.r.join(".sync.ffs_lock"), b"busy").unwrap();
                            return Decision::Skip;
                        }
                        "lock" => fs::write(s.r.join(".sync.ffs_lock"), b"busy").unwrap(),
                        _ => (),
                    }
                    Decision::Retry
                });
                assert!(issue.retryable);
                assert_eq!(issue.action, "清理过期版本");
                let rel = old
                    .strip_prefix(&s.r)
                    .or_else(|_| old.strip_prefix(s.r.canonicalize().unwrap()))
                    .unwrap();
                assert_eq!(issue.path, rel);
                assert_eq!(run.join().unwrap().is_ok(), scenario == "retry");
            });
        }
        assert_eq!(p.done.load(Relaxed), 0);
        match scenario {
            "changed" | "unshared" => assert_eq!(read(old), "XX"),
            "lock" | "skip-lock" => {
                assert_eq!(read(old), "v0");
                let records: Vec<(String, Stamp)> =
                    serde_json::from_slice(&fs::read(&catalog).unwrap()).unwrap();
                assert_eq!(records.len(), 4);
            }
            _ => {
                assert!(!other.exists());
                let receipts = || {
                    serde_json::from_slice::<Vec<(String, Stamp)>>(&fs::read(&catalog).unwrap())
                        .unwrap()
                };
                if scenario != "retry" {
                    assert_eq!(read(old.clone()), "v0");
                    assert_eq!(receipts().len(), 3);
                    assert_eq!(p.file_errors.lock().unwrap().len(), 1);
                    s.data = s._temp.path().join("fresh-device");
                    s.sync();
                }
                assert!(!old.exists());
                assert_eq!(receipts().len(), 2);
            }
        }
    }
}

#[cfg(windows)]
#[test]
#[ignore = "Requires native Windows NTFS and symlink creation rights"]
fn native_ntfs_invalid_file_link_protects_peer_and_skips_only_bad_entry() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.links = LinkMode::Follow;
    let alias = s.l.join("alias");
    if let Err(e) = std::os::windows::fs::symlink_file("folder", &alias) {
        if e.raw_os_error() == Some(windows_sys::Win32::Foundation::ERROR_PRIVILEGE_NOT_HELD as i32)
        {
            eprintln!("Skipping invalid file link test without symlink creation rights");
            return;
        }
        panic!("{e}");
    }
    fs::create_dir(s.l.join("folder")).unwrap();
    put(s.r.join("alias"), "protected", 1);
    put(s.l.join("independent"), "copy", 2);
    assert!(compare(s.job.clone(), &s.data, &Progress::default()).is_err());
    s.job.continue_on_error = true;
    let plan = s.plan();
    assert_eq!(plan.scan_errors(), 1);
    assert!(!plan.rows.iter().any(|row| row.rel == Path::new("alias")));
    assert!(plan.apply(&Progress::default()).is_err());
    assert_eq!(read(s.r.join("alias")), "protected");
    assert_eq!(read(s.r.join("independent")), "copy");
}

#[test]
fn parallel_preflight_gates_writes_and_all_version_indexes_are_attempted() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.pairs.clear();
    for i in 0..3 {
        let left = s._temp.path().join(format!("left{i}"));
        let right = s._temp.path().join(format!("right{i}"));
        put(left.join("entry"), "replacement", 10);
        put(right.join("entry"), "original", 1);
        let mut pair = Pair {
            left: left.display().to_string(),
            right: right.display().to_string(),
            local: Overrides::default(),
        };
        pair.local.io.workers = 3;
        s.job.pairs.push(pair);
    }

    let plan = s.plan();
    put(
        plan.pairs[2].roots[0].join("entry"),
        "changed after preview",
        20,
    );
    assert!(plan.apply(&Progress::default()).is_err());
    for pair in &plan.pairs {
        assert_eq!(read(pair.roots[1].join("entry")), "original");
    }

    let plan = s.plan();
    let p = Progress::default();
    let writers = dir_lock::Writers::hold(plan.pairs.iter().map(|v| &v.roots[1]), &p).unwrap();
    let rows = plan.rows.iter().filter(|r| r.active()).collect::<Vec<_>>();
    assert_eq!(rows.len(), 3);
    let archives = versions::Archives::prepare(
        &plan,
        &rows,
        &Default::default(),
        &mut Default::default(),
        &p,
    )
    .unwrap();
    for row in rows {
        let versions::Removal::Moved(path) = archives.remove(&plan, row, &p).unwrap() else {
            panic!("expected local move")
        };
        assert_eq!(read(path), "original");
    }
    // Simulate local index damage after publication but before registration.
    for pair in &plan.pairs[..2] {
        let root = pair.roots[1].canonicalize().unwrap();
        let key = transfer::key(&(&root, &root)).unwrap();
        put(
            s.data.join("versions").join(format!("{key}.json")),
            "broken",
            1,
        );
    }
    let error = archives
        .finish(
            true,
            true,
            &p,
            &plan,
            &mut Workers::new(false),
            &writers,
            Default::default(),
        )
        .unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("第 1 组") && message.contains("第 2 组"),
        "{message}"
    );
    drop(writers);
    let list = versions::list(&s.job, 2, &s.data).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].name(), Path::new("entry"));
}

#[test]
fn version_device_limits_replacements_without_throttling_new_files() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.pairs[0].local.io.workers = 6;
    s.job.protection.folder = s._temp.path().join("vault").display().to_string();
    s.job.protection.workers = 1;
    put(s.l.join("new"), "new", 3);
    put(s.l.join("replace"), "replacement", 3);
    put(s.r.join("replace"), "original", 1);
    let limits = |plan: &Plan| {
        ["new", "replace"].map(|name| {
            let row = plan.rows.iter().find(|r| r.rel == Path::new(name)).unwrap();
            plan.transfer_policy(row).workers
        })
    };
    assert_eq!(limits(&s.plan()), [6, 1]);
    // As in config.cpp, an explicit device setting also applies when the
    // version folder is on the same volume.
    s.job.pairs[0].local.io.device_workers = [3, 2];
    let plan = s.plan();
    assert_eq!(limits(&plan), [6, 3]);
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(versions::list(&s.job, 0, &s.data).unwrap().len(), 1);
}

#[cfg(unix)]
#[test]
fn shared_link_hashes_detect_same_second_changes_after_filter_and_swap() {
    let mut s = Sandbox::new();
    s.job.portable_history = true;
    s.job.compare = Compare::Content;
    s.job.links = LinkMode::Direct;
    let make = |path: PathBuf, target: &str| {
        std::os::unix::fs::symlink(target, &path).unwrap();
        links::set_time(&path, UNIX_EPOCH + Duration::from_secs(1700000000)).unwrap();
    };
    put(s.l.join("dir/file"), "text", 2);
    for name in ["root", "dir/link"] {
        make(s.l.join(name), "../original-private-target");
    }
    s.sync();
    let mut filtered = s.job.clone();
    filtered.filters.exclude = "dir/".into();
    put(s.l.join("extra"), "new", 4);
    compare(filtered, &s.data.join("other"), &Progress::default())
        .unwrap()
        .apply(&Progress::default())
        .unwrap();
    fs::remove_file(s.l.join("dir/link")).unwrap();
    make(s.l.join("dir/link"), "../other");
    fs::remove_file(s.r.join("root")).unwrap();
    make(s.r.join("root"), "../another");
    fs::remove_file(s.l.join("root")).unwrap();
    let fresh = s._temp.path().join("fresh");
    for action in [Action::ToRight, Action::ToLeft] {
        let plan = compare(s.job.clone(), &fresh, &Progress::default()).unwrap();
        for (name, expected) in [("dir/link", action), ("root", Action::Conflict)] {
            assert_eq!(
                plan.rows
                    .iter()
                    .find(|r| r.rel == Path::new(name))
                    .unwrap()
                    .action,
                expected
            );
        }
        let pair = &mut s.job.pairs[0];
        std::mem::swap(&mut pair.left, &mut pair.right);
    }
    let db = s.l.join(db_name());
    let mut bytes = fs::read(&db).unwrap();
    let secret = b"original-private-target";
    assert!(!bytes.windows(secret.len()).any(|w| w == secret));
    let prefix = b"ShadowFileSync/LinkHash/v1\0";
    let pos = bytes
        .windows(prefix.len())
        .position(|w| w == prefix)
        .unwrap();
    bytes[pos + prefix.len() + 16 + 1 + 4] ^= 1;
    let len = bytes.len() - 4;
    let crc = crc32fast::hash(&bytes[..len]);
    bytes[len..].copy_from_slice(&crc.to_le_bytes());
    fs::write(db, bytes).unwrap();
    assert!(compare(s.job, &fresh, &Progress::default()).is_err());
}

#[test]
fn idle_portable_job_retries_unpublished_version_receipts_without_limits() {
    for custom in [false, true] {
        let mut s = Sandbox::new();
        s.job.portable_history = true;
        let vault = if custom {
            let base = s._temp.path().join("external");
            s.job.protection.folder = base.display().to_string();
            let key = transfer::key(&s.r.canonicalize().unwrap()).unwrap();
            base.join(".shadowfilesync").join(&key[..24])
        } else {
            s.r.join(".shadowfilesync")
        };
        let ledger = vault.join("retention-native-v1.json");
        put(s.l.join("a"), "one", 1);
        s.sync();
        put(s.l.join("a"), "two", 11);
        s.sync();
        let valid = fs::read(&ledger).unwrap();
        fs::write(&ledger, b"invalid").unwrap();
        put(s.l.join("a"), "three", 21);
        assert!(s.plan().apply(&Progress::default()).is_err());
        assert_eq!(read(s.r.join("a")), "three");
        assert_eq!(read(ledger.clone()), "invalid");
        fs::write(&ledger, &valid).unwrap();
        let plan = s.plan();
        assert!(!plan.rows.iter().any(Row::active));
        assert_eq!(fs::read(&ledger).unwrap(), valid);
        plan.apply(&Progress::default()).unwrap();
        let saved: Vec<(String, Stamp)> =
            serde_json::from_slice(&fs::read(&ledger).unwrap()).unwrap();
        assert_eq!(saved.len(), 2);
        assert!(fs::read_dir(s.data.join("versions")).unwrap().all(|v| {
            !v.unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "pending")
        }));
        s.data = s._temp.path().join("other-device");
        s.job.protection.max_count = 1;
        s.sync();
        let entries = versions::list(&s.job, 0, &s.data).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            read(entries[0].restore(&s.data, &Progress::default()).unwrap()),
            "two"
        );
    }
}
#[cfg(any(unix, windows))]
#[test]
fn reconnected_share_ids_require_unique_content_and_retired_identities() {
    // Exercise real scans, content checks and commits with only the volume
    // probe and historical network indices simulated.
    for scenario in [
        "one",
        "dual",
        "reused_old",
        "reused_new",
        "different",
        "duplicates",
    ] {
        let mut s = Sandbox::new();
        s.job.compare = Compare::Time;
        put(s.l.join("base"), "data", 1);
        put(s.l.join("other"), "keep", 2);
        s.sync();
        let mut initial = s.plan();
        let state = &mut initial.pairs[0];
        let old = state.history[Path::new("base")][1].file_id.unwrap();
        let other = state.history[Path::new("other")][1].file_id.unwrap();
        let changed = std::num::NonZeroU64::new(old.get() ^ (1 << 55)).unwrap();
        assert_ne!(other, changed);
        state.history.get_mut(Path::new("base")).unwrap()[1].file_id =
            Some(if scenario == "reused_old" {
                other
            } else {
                changed
            });
        if scenario == "reused_new" {
            state.history.get_mut(Path::new("other")).unwrap()[1].file_id = Some(old);
        }
        crate::model::write_json(&state.file, &state.history).unwrap();
        fs::rename(s.r.join("base"), s.r.join("new")).unwrap();
        match scenario {
            "dual" => fs::rename(s.l.join("base"), s.l.join("peer")).unwrap(),
            "different" => put(s.r.join("new"), "edit", 1),
            "duplicates" => put(s.r.join("extra"), "data", 1),
            _ => (),
        }
        let mut plan = s.plan();
        assert!(
            plan.rows.iter().all(|r| r.diff != Diff::Moved),
            "{scenario}"
        );
        plan.pairs[0].policy.network_volume = [false, true];
        let p = Progress::default();
        let scanner = Scanner {
            cache: Default::default(),
            job: &s.job,
            state: &plan.pairs[0],
            pairs: &plan.pairs,
            pair: 0,
            rules: &Rules::new(&s.job.filters, SystemTime::now()).unwrap(),
            index: names::Index::default(),
            progress: &p,
            data: &s.data,
            latest: SystemTime::now(),
            excluded: &Default::default(),
            skipped_dirs: Default::default(),
            subset: None,
        };
        moves::identify(&mut plan.rows, &scanner, false).unwrap();
        let moved = plan.rows.iter().find(|r| r.diff == Diff::Moved);
        match scenario {
            "one" => {
                assert_eq!(moved.unwrap().action, Action::ToLeft);
                assert!(p.read.load(Relaxed) >= 8);
                let result = plan.apply(&p).unwrap();
                assert_eq!((result.moved, result.bytes), (1, 0));
                assert_eq!(read(s.l.join("new")), "data");
                assert_eq!(Totals::calculate(&s.plan().rows).count, 0);
            }
            "dual" => assert_eq!(moved.unwrap().action, Action::Conflict),
            _ => assert!(moved.is_none(), "{scenario}"),
        }
    }
}

#[cfg(unix)]
#[test]
fn excluded_link_does_not_hide_opposite_ignore_rules() {
    for flip in [false, true] {
        let mut s = Sandbox::new();
        s.job.mode = Mode::Mirror;
        s.job.filters.ignores[0] = true;
        let (rules, link) = if flip { (&s.r, &s.l) } else { (&s.l, &s.r) };
        put(rules.join(".gitignore"), "protected", 1);
        std::os::unix::fs::symlink("missing", link.join(".gitignore")).unwrap();
        put(s.r.join("protected"), "keep", 1);
        put(s.l.join("other"), "copy", 1);
        s.sync();
        assert_eq!(read(s.r.join("protected")), "keep");
        assert_eq!(read(s.r.join("other")), "copy");
        assert!(link.join(".gitignore").is_symlink());
    }
}

#[test]
fn system_preset_handles_windows_casing_without_changing_user_globs() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.filters.exclude = "*.TXT".into();
    put(s.r.join("$Recycle.Bin/item"), "keep", 1);
    put(s.l.join("folder/Desktop.ini"), "system", 1);
    put(s.l.join("report.txt"), "copy", 1);
    s.sync();
    assert_eq!(read(s.r.join("$Recycle.Bin/item")), "keep");
    assert!(!s.r.join("folder/Desktop.ini").exists());
    assert_eq!(read(s.r.join("report.txt")), "copy");
}

#[test]
fn new_target_rechecks_cache_tags_after_preflight_retry() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.filters.cache_tag = true;
    fs::remove_dir(&s.r).unwrap();
    put(s.l.join("file"), "before", 1);
    let plan = s.plan();
    put(s.l.join("file"), "changed-size", 1);
    let p = Progress::default();
    p.enable_questions();
    std::thread::scope(|scope| {
        let run = scope.spawn(|| plan.apply(&p));
        answer_issue(&p, None, |_| {
            put(s.l.join("file"), "before", 1);
            put(
                s.l.join("CACHEDIR.TAG"),
                "Signature: 8a477f597d28d172789f06886806bc55",
                1,
            );
            Decision::Retry
        });
        let error = run.join().unwrap().err().expect("late marker ignored");
        assert!(format!("{error:#}").contains("CACHEDIR.TAG"), "{error:#}");
    });
    assert!(!s.r.join("file").exists());
}

#[test]
fn cache_tag_overrides_type_conflicts_without_exposing_children() {
    for flip in [false, true] {
        let mut s = Sandbox::new();
        s.job.filters.cache_tag = true;
        let (dirs, files) = if flip { (&s.r, &s.l) } else { (&s.l, &s.r) };
        for name in ["tagged", "normal"] {
            put(files.join(name), "file", 1);
            put(dirs.join(name).join("hidden"), "child", 1);
        }
        put(
            dirs.join("tagged/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
            1,
        );
        let plan = s.plan();
        assert_eq!(plan.rows.len(), 1);
        assert_eq!(plan.rows[0].rel, Path::new("normal"));
        assert_eq!(plan.rows[0].diff, Diff::Type);
        assert!(plan.excluded.iter().any(|e| e.path == Path::new("tagged")));
    }
}

#[test]
fn ignored_descendants_block_ancestor_rename_and_delete_but_allow_siblings() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.filters.ignores[0] = true;
    put(s.l.join(".gitignore"), "keep", 1);
    put(s.l.join("Work/readme"), "copy", 1);
    put(s.r.join("work/nested/keep"), "safe", 1);
    put(s.l.join("Work/nested/keep"), "different", 2);
    put(s.r.join("work/keep"), "safe", 1);
    put(s.l.join("Work/keep"), "source", 2);
    put(s.r.join("spare/keep"), "safe", 1);
    put(s.r.join("spare/delete"), "obsolete", 1);
    let plan = s.plan();
    assert!(!plan.rows.iter().any(|r| r.is_dir() && r.active()));
    plan.apply(&Progress::default()).unwrap();
    assert!(has_name(&s.r, "work"));
    assert_eq!(read(s.r.join("work/keep")), "safe");
    assert_eq!(read(s.r.join("work/readme")), "copy");
    assert_eq!(read(s.r.join("work/nested/keep")), "safe");
    assert_eq!(read(s.r.join("spare/keep")), "safe");
    assert!(!s.r.join("spare/delete").exists());
}

#[test]
fn npmignore_multi_segment_negation_protects_excluded_dirs_in_mirror_sync() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.filters.ignores[3] = true; // .npmignore
    put(
        s.l.join(".npmignore"),
        "secrets/\ndist/\n!dist/README.md\n!**/public.md\n",
        1,
    );
    put(s.l.join("dist/README.md"), "readme", 1);
    put(s.l.join("secrets/private.key"), "secret", 1);
    put(s.l.join("secrets/public.md"), "pub", 1);
    put(s.r.join("dist/local-artifact.bin"), "keep-me", 1);
    put(s.r.join("secrets/right-only.key"), "keep-me-too", 1);
    s.sync();
    assert_eq!(read(s.r.join("dist/README.md")), "readme");
    assert_eq!(read(s.r.join("secrets/public.md")), "pub");
    assert_eq!(read(s.r.join("dist/local-artifact.bin")), "keep-me");
    assert_eq!(read(s.r.join("secrets/right-only.key")), "keep-me-too");
    assert!(!s.r.join("secrets/private.key").exists());
}

#[test]
fn enabling_portable_history_rejects_clobbering_diverged_local_history() {
    let mut s = Sandbox::new();
    s.job.portable_history = true;
    put(s.l.join("old.txt"), "v1", 1);
    s.sync();

    // Turn off portable_history and advance local history independently.
    s.job.portable_history = false;
    fs::remove_file(s.l.join("old.txt")).unwrap();
    put(s.l.join("new.txt"), "v2", 2);
    s.sync();
    assert!(!s.r.join("old.txt").exists());
    assert!(s.r.join("new.txt").exists());

    // Re-enabling portable_history while stale .sync.ffs_db remains must fail
    // instead of silently clobbering the newer local history.
    s.job.portable_history = true;
    put(s.r.join("old.txt"), "v1", 1);
    assert!(compare(s.job, &s.data, &Progress::default()).is_err());
}

#[test]
fn unrenamed_directory_casing_does_not_corrupt_portable_ffs_db() {
    let mut s = Sandbox::new();
    s.job.portable_history = true;
    s.job.filters.groups[0] = true; // excludes .DS_Store
    put(s.l.join("work/doc.txt"), "v1", 1);
    put(s.l.join("work/.DS_Store"), "meta", 1);
    put(s.r.join("work/.DS_Store"), "meta", 1);
    s.sync();

    // Rename directory on Left while .DS_Store keeps directory rename suppressed.
    fs::rename(s.l.join("work"), s.l.join("temp-name")).unwrap();
    fs::rename(s.l.join("temp-name"), s.l.join("WORK")).unwrap();
    assert!(has_name(&s.l, "WORK"));
    put(s.l.join("WORK/doc.txt"), "v2", 2);
    s.sync();

    // Reloading .sync.ffs_db on another device must not fail with duplicate
    // canonical directories or reverse the rename.
    fs::remove_file(s.l.join("WORK/.DS_Store")).unwrap();
    fs::remove_file(s.r.join("work/.DS_Store")).unwrap();
    let other = s._temp.path().join("other-machine");
    let plan = compare(s.job, &other, &Progress::default()).unwrap();
    let dir_row = plan
        .rows
        .iter()
        .find(|r| r.is_dir() && r.rel == Path::new("WORK"))
        .expect("expected WORK rename row");
    assert_eq!(dir_row.action, Action::ToRight);
}

#[test]
fn two_way_parent_delete_with_child_create_reconciles_without_crashing() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::TwoWay;
    fs::create_dir(s.l.join("sub")).unwrap();
    s.sync();
    assert!(s.r.join("sub").is_dir());

    // Right deletes empty `sub/`, while Left adds `sub/new.txt`.
    fs::remove_dir(s.r.join("sub")).unwrap();
    put(s.l.join("sub/new.txt"), "important", 2);

    let plan = s.plan();
    let sub_row = plan
        .rows
        .iter()
        .find(|r| r.rel == Path::new("sub"))
        .expect("sub row");
    assert_eq!(sub_row.action, Action::ToRight);
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(read(s.r.join("sub/new.txt")), "important");
    assert_eq!(read(s.l.join("sub/new.txt")), "important");
}

#[test]
fn allows_dir_filtered_directories_keep_two_way_history_baseline() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::TwoWay;
    fs::create_dir(s.l.join("notes")).unwrap();
    put(s.l.join("work/a.txt"), "v1", 1);
    s.sync();
    assert!(s.r.join("notes").is_dir());

    // Sync with an include filter that causes allows_dir("notes") == false.
    s.job.filters.include = "*.txt".into();
    put(s.l.join("work/a.txt"), "v2", 2);
    s.sync();

    // Remove the filter and delete `notes/` on Left: it must be deleted on Right,
    // NOT resurrected onto Left.
    s.job.filters.include.clear();
    fs::remove_dir(s.l.join("notes")).unwrap();
    let plan = s.plan();
    let notes = plan
        .rows
        .iter()
        .find(|r| r.rel == Path::new("notes"))
        .expect("notes row");
    assert_eq!(notes.action, Action::DeleteRight);
    plan.apply(&Progress::default()).unwrap();
    assert!(!s.l.join("notes").exists());
    assert!(!s.r.join("notes").exists());
}

#[test]
fn local_replace_version_rollback_preserves_previous_backup() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.protection.deletion = crate::model::Deletion::Versions;
    s.job.protection.style = crate::model::Style::Replace;
    put(s.l.join("doc.txt"), "v2", 2);
    put(s.r.join("doc.txt"), "v1", 1);
    s.sync();
    // Now live right/doc.txt = v2, archived latest/doc.txt = v1.
    let v_before = versions::list(&s.job, 0, &s.data).unwrap();
    assert_eq!(v_before.len(), 1);
    let p = Progress::default();
    assert_eq!(
        fs::read(v_before[0].restore(&s.data, &p).unwrap()).unwrap(),
        b"v1"
    );

    // Prepare Run 2: v3 replacing v2, then inject publication failure.
    put(s.l.join("doc.txt"), "v3", 3);
    let plan = s.plan();
    let row = plan
        .rows
        .iter()
        .find(|r| r.rel == Path::new("doc.txt"))
        .unwrap();
    let writers = dir_lock::Writers::default();
    let mut parents = remote::CreatedParents::default();
    let archives = versions::Archives::prepare(
        &plan,
        &[row],
        &std::collections::HashSet::new(),
        &mut parents,
        &p,
    )
    .unwrap();
    let dst = row.physical(&plan.pairs[row.pair], 1, false);
    let err = plan
        .publish(row, &archives, &p, &dst, |_| bail!("injected write error"))
        .unwrap_err();
    assert_eq!(err.to_string(), "injected write error");
    // Both live v2 AND previous archived backup v1 must be intact!
    assert_eq!(read(dst), "v2");
    archives
        .finish(
            false,
            false,
            &p,
            &plan,
            &mut Workers::new(false),
            &writers,
            Default::default(),
        )
        .unwrap();
    let v_after = versions::list(&s.job, 0, &s.data).unwrap();
    assert_eq!(v_after.len(), 1);
    assert_eq!(
        fs::read(v_after[0].restore(&s.data, &p).unwrap()).unwrap(),
        b"v1"
    );
}

#[test]
fn legacy_ffs_v18_update_with_pair_compare_override_preserves_newer_right() {
    let tmp = tempfile::tempdir().unwrap();
    let l = tmp.path().join("left");
    let r = tmp.path().join("right");
    fs::create_dir_all(&l).unwrap();
    fs::create_dir_all(&r).unwrap();
    let xml = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<FreeFileSync XmlType="GUI" XmlFormat="18">
    <Compare>
        <Variant>Content</Variant>
        <Symlinks>Exclude</Symlinks>
        <IgnoreTimeShift/>
    </Compare>
    <Synchronize>
        <Variant>Update</Variant>
        <DetectMovedFiles>false</DetectMovedFiles>
        <DeletionPolicy>RecycleBin</DeletionPolicy>
    </Synchronize>
    <FolderPairs>
        <Pair>
            <Left>{}</Left>
            <Right>{}</Right>
            <Compare>
                <Variant>TimeAndSize</Variant>
                <Symlinks>Exclude</Symlinks>
                <IgnoreTimeShift/>
            </Compare>
        </Pair>
    </FolderPairs>
</FreeFileSync>"#,
        l.display(),
        r.display()
    );
    let ffs = tmp.path().join("legacy.ffs_gui");
    fs::write(&ffs, xml).unwrap();
    let job = Job::load(&ffs).unwrap();
    put(l.join("a.txt"), "older", 1);
    put(r.join("a.txt"), "newer-content", 10);
    let plan = compare(job, &tmp.path().join("data"), &Progress::default()).unwrap();
    let row = plan
        .rows
        .iter()
        .find(|r| r.rel == Path::new("a.txt"))
        .unwrap();
    assert_eq!(row.diff, Diff::NewRight);
    assert_eq!(row.action, Action::Skip);
}

#[test]
fn pair_additional_shifts_apply_without_changing_shift_minutes() {
    let mut s = Sandbox::new();
    s.job.pairs[0].local.compare = Some(Compare::Time);
    s.job.pairs[0].local.additional_shifts = vec![60];
    put(s.l.join("photo.jpg"), "same", 100);
    put(s.r.join("photo.jpg"), "same", 100 + 3600);
    let plan = s.plan();
    let row = plan
        .rows
        .iter()
        .find(|r| r.rel == Path::new("photo.jpg"))
        .unwrap();
    assert_eq!(row.diff, Diff::Equal);
}

#[cfg(unix)]
#[test]
fn stale_preview_cannot_delete_or_overwrite_same_size_same_time_replacement() {
    for overwrite in [false, true] {
        let mut s = Sandbox::new();
        s.job.mode = Mode::Mirror;
        s.job.protection.deletion = crate::model::Deletion::Permanent;
        if overwrite {
            put(s.l.join("report"), "incoming", 50);
        }
        let path = s.r.join("report");
        put(path.clone(), "old", 1);
        let plan = s.plan();
        let edits = plan
            .preview_edits(
                &[0],
                &EditRequest {
                    mode: EditMode::Remove,
                    sides: [false, true],
                    ..Default::default()
                },
            )
            .unwrap();
        let replacement = s.r.join("replacement");
        put(replacement.clone(), "new", 1);
        fs::rename(replacement, &path).unwrap();
        assert!(plan.apply_edits(&edits, &Progress::default()).is_err());
        assert!(plan.apply(&Progress::default()).is_err());
        assert_eq!(read(path), "new");
    }
}

#[test]
fn copy_to_rejects_unscanned_type_conflict_directory_but_allows_file() {
    let s = Sandbox::new();
    put(s.l.join("tree/child"), "child", 1);
    put(s.r.join("tree"), "file", 1);
    let plan = s.plan();
    let out = s._temp.path().join("export");
    let mut request = CopyTo {
        destination: out.display().to_string(),
        ..Default::default()
    };
    assert!(plan.copy_to(&[0], &request, &Progress::default()).is_err());
    assert!(!out.exists());
    request.side = 1;
    plan.copy_to(&[0], &request, &Progress::default()).unwrap();
    assert_eq!(read(out.join("tree")), "file");
}

#[cfg(unix)]
#[test]
fn copy_to_rejects_folders_with_scan_errors_but_allows_readable_files() {
    let mut s = Sandbox::new();
    s.job.links = LinkMode::Follow;
    s.job.continue_on_error = true;
    put(s.l.join("tree/good"), "ok", 1);
    std::os::unix::fs::symlink("missing", s.l.join("tree/broken")).unwrap();
    let plan = s.plan();
    assert_eq!(plan.scan_errors(), 1);
    let out = s._temp.path().join("export");
    let request = CopyTo {
        destination: out.display().to_string(),
        ..Default::default()
    };
    let ids = plan.copy_selection(&[0].into());
    assert!(plan.copy_to(&ids, &request, &Progress::default()).is_err());
    assert!(!out.exists());
    plan.copy_to(&[1], &request, &Progress::default()).unwrap();
    assert_eq!(read(out.join("tree/good")), "ok");
}

#[test]
fn empty_or_stale_scope_never_expands_to_all_rows() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    put(s.r.join("keep"), "original", 1);
    let mut plan = s.plan();
    assert!(plan.rows[0].active());
    for ids in [Default::default(), [99].into()] {
        let backup = plan.restrict_to(&ids);
        assert!(plan.limited && !plan.rows[0].active());
        plan.restore_selection(backup);
        assert!(plan.rows[0].active());
    }
    plan.restrict_visible(&[99]);
    assert!(!plan.rows[0].active());
}

#[test]
fn admitting_a_filtered_file_preserves_scan_error_protection() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    put(s.r.join("keep"), "original", 1);
    s.job.filters.min_kb = 1;
    let mut plan = s.plan();
    plan.excluded.push(Excluded {
        scan_error: true,
        descended: false,
        pair: 0,
        path: "unreadable".into(),
        reason: "read error".into(),
        can_include: false,
    });
    plan.include_filtered(&[0].into(), &Progress::default())
        .unwrap();
    let row = &mut plan.rows[0];
    assert_eq!(row.suggested, Action::Skip);
    row.choose(Action::DeleteRight);
    assert!(!row.active() && !row.can_delete);
}

#[cfg(target_os = "linux")]
#[test]
fn copy_to_rejects_ambiguous_descendants_on_the_requested_side() {
    let s = Sandbox::new();
    put(s.l.join("tree/name"), "first", 1);
    put(s.l.join("tree/NAME"), "second", 1);
    put(s.r.join("tree/good"), "ok", 1);
    let plan = s.plan();
    let out = s._temp.path().join("export");
    let mut request = CopyTo {
        destination: out.display().to_string(),
        ..Default::default()
    };
    let ids = plan.copy_selection(&[0].into());
    assert!(plan.copy_to(&ids, &request, &Progress::default()).is_err());
    assert!(!out.exists());
    request.side = 1;
    plan.copy_to(&ids, &request, &Progress::default()).unwrap();
    assert_eq!(read(out.join("tree/good")), "ok");
}

#[test]
fn first_partial_failure_keeps_uncommitted_update_deferred() {
    let mut s = Sandbox::new();
    s.job.continue_on_error = true;
    put(s.l.join("ok"), "committed", 1);
    put(s.l.join("update"), "new", 10);
    put(s.r.join("update"), "old", 1);
    let plan = s.plan();
    assert_eq!(plan.rows[1].action, Action::ToRight);
    let original = s._temp.path().join("unavailable");
    fs::rename(s.l.join("update"), &original).unwrap();
    assert!(plan.apply(&Progress::default()).is_err());
    assert_eq!(read(s.r.join("ok")), "committed");
    assert_eq!(read(s.r.join("update")), "old");
    assert_eq!(s.plan().rows[1].action, Action::Conflict);
    fs::rename(&original, s.l.join("update")).unwrap();
    let retry = s.plan();
    assert_eq!(retry.rows[1].action, Action::Conflict);
    retry.apply(&Progress::default()).unwrap();
    assert_eq!(read(s.r.join("update")), "old");
    let mut resolved = s.plan();
    assert_eq!(resolved.rows[1].action, Action::Conflict);
    resolved.rows[1].choose(Action::ToRight);
    resolved.apply(&Progress::default()).unwrap();
    assert_eq!(read(s.r.join("update")), "new");
    assert!(s.plan().pairs[0].failed_updates.is_empty());
}

#[test]
fn skipped_dual_rename_conflict_is_not_two_creations_on_next_pass() {
    let mut s = Sandbox::new();
    s.job.skip_conflicts = true;
    put(s.l.join("base"), "same", 1);
    s.sync();
    fs::rename(s.l.join("base"), s.l.join("one")).unwrap();
    fs::rename(s.r.join("base"), s.r.join("two")).unwrap();
    put(s.l.join("independent"), "ok", 2);
    let plan = s.plan();
    assert_eq!(Totals::calculate(&plan.rows).conflicts, 1);
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(read(s.r.join("independent")), "ok");
    let retry = s.plan();
    assert_eq!(Totals::calculate(&retry.rows).conflicts, 1);
    retry.apply(&Progress::default()).unwrap();
    assert!(!s.l.join("two").exists() && !s.r.join("one").exists());
}

#[test]
fn deferred_history_survives_spelling_changes_and_excludes_move_candidates() {
    let s = Sandbox::new();
    put(s.l.join("pending"), "left", 10);
    put(s.r.join("pending"), "right", 1);
    put(s.l.join("base"), "same", 3);
    let mut plan = s.plan();
    plan.rows[1].selected = false;
    plan.apply(&Progress::default()).unwrap();

    fs::remove_file(s.r.join("pending")).unwrap();
    fs::rename(s.l.join("pending"), s.l.join("temp-name")).unwrap();
    fs::rename(s.l.join("temp-name"), s.l.join("Pending")).unwrap();
    assert!(has_name(&s.l, "Pending"));
    let alias = s.plan();
    assert_eq!(alias.rows[0].action, Action::Conflict);
    alias.apply(&Progress::default()).unwrap();
    assert!(!s.r.join("Pending").exists());

    fs::remove_file(s.l.join("Pending")).unwrap();
    fs::rename(s.l.join("base"), s.l.join("pending")).unwrap();
    let candidate = s.plan();
    assert_eq!(Totals::calculate(&candidate.rows).conflicts, 2);
    candidate.apply(&Progress::default()).unwrap();
    assert_eq!(read(s.r.join("base")), "same");
    assert!(!s.r.join("pending").exists());
}

#[test]
fn invalid_edit_selection_aborts_before_mutating_any_file() {
    let s = Sandbox::new();
    put(s.l.join("a"), "one", 1);
    put(s.l.join("b"), "two", 2);
    let plan = s.plan();
    let request = EditRequest {
        sides: [true, false],
        pattern: "❶-new".into(),
        template: true,
        ..Default::default()
    };
    assert!(plan.preview_edits(&[0, 99], &request).is_err());
    assert!(plan.rename_pattern(&[0, 99], &request).is_empty());
    let request = EditRequest {
        mode: EditMode::Remove,
        ..request
    };
    let mut edits = plan.preview_edits(&[0, 1], &request).unwrap();
    edits.items[1].side = 2;
    assert!(plan.apply_edits(&edits, &Progress::default()).is_err());
    edits.items[1].side = 0;
    edits.mode = EditMode::Rename;
    assert!(plan.apply_edits(&edits, &Progress::default()).is_err());
    assert_eq!(read(s.l.join("a")), "one");
    assert_eq!(read(s.l.join("b")), "two");
}

#[test]
fn unchanged_local_history_skips_write_and_equal_edits_update_baseline() {
    let s = Sandbox::new();
    for root in [&s.l, &s.r] {
        fs::create_dir(root.join("unchanged")).unwrap();
    }
    put(s.l.join("item"), "old", 1);
    s.sync();
    let plan = s.plan();
    let path = plan.pairs[0].file.clone();
    let past = UNIX_EPOCH + Duration::from_secs(1700000000);
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(past)
        .unwrap();
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), past);
    for root in [&s.l, &s.r] {
        put(root.join("item"), "updated", 42);
    }
    s.sync();
    fs::remove_file(s.l.join("item")).unwrap();
    assert_eq!(s.plan().rows[0].action, Action::DeleteRight);
}

#[cfg(target_os = "linux")]
#[test]
fn desktop_batch_skips_changed_source_and_blocks_mirror_deletion() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.pairs[0].local.io.right = crate::storage::Medium::Ssd;
    for i in 0..80 {
        put(s.l.join(i.to_string()), "new", 7);
    }
    put(s.r.join("obsolete"), "preserve", 1);
    let plan = s.plan();
    assert_eq!(plan.rows.iter().filter(|r| plan.can_batch(r)).count(), 80);
    fs::remove_file(s.l.join("17")).unwrap();
    let p = Progress::default();
    p.enable_questions();
    std::thread::scope(|scope| {
        let run = scope.spawn(|| plan.apply(&p));
        let issue = answer_issue(&p, None, |_| Decision::Skip);
        assert_eq!(issue.path, Path::new("17"));
        assert!(run.join().unwrap().is_err());
    });
    assert!(s.r.join("obsolete").exists());
    assert!(!s.r.join("17").exists());
    for i in (0..80).filter(|i| *i != 17) {
        assert_eq!(read(s.r.join(i.to_string())), "new");
    }
    assert!(!fs::read_dir(&s.r).unwrap().any(|item| {
        item.unwrap()
            .path()
            .extension()
            .is_some_and(|ext| ext == "sfs_tmp")
    }));
}

#[cfg(target_os = "linux")]
#[test]
fn wide_directory_batches_keep_order_identity_and_errors() {
    use std::os::unix::{ffi::OsStringExt, fs::symlink};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for n in 0..2700 {
        fs::write(root.join(format!("item-{n}")), n.to_string()).unwrap();
    }
    fs::create_dir(root.join("target")).unwrap();
    fs::hard_link(root.join("item-0"), root.join("hard-link")).unwrap();
    fs::write(root.join(std::ffi::OsString::from_vec(vec![0xff])), "raw").unwrap();
    symlink("missing", root.join("link")).unwrap();
    let expected: Vec<_> = fs::read_dir(root)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name(),
                Stamp::read(&entry.metadata().unwrap()).unwrap(),
            )
        })
        .collect();
    let mut found = Vec::new();
    let p = Progress::default();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(3)
        .build()
        .unwrap();
    for network in [false, true] {
        found.clear();
        pool.install(|| {
            batch_metadata(fs::read_dir(root).unwrap(), &p, network, |name, m| {
                found.push((name, Stamp::read(&m?)?));
                Ok(())
            })
        })
        .unwrap();
        assert_eq!(found, expected);
    }
    let mut seen = 0;
    let error = batch_metadata(fs::read_dir(root).unwrap(), &p, true, |_, _| {
        seen += 1;
        if seen == 514 {
            bail!("stop");
        }
        Ok(())
    })
    .unwrap_err();
    assert_eq!(seen, 514);
    assert_eq!(error.to_string(), "stop");
    p.cancel.store(true, Relaxed);
    assert!(batch_metadata(fs::read_dir(root).unwrap(), &p, true, |_, _| panic!()).is_err());
}

#[test]
fn compact_stamp_preserves_flat_history_and_archive_fields() {
    let plain = r#"{"dir":false,"size":42,"modified":{"secs_since_epoch":-1,"nanos_since_epoch":250000000},"file_id":13,"hash":null}"#;
    let stamp: Stamp = serde_json::from_str(plain).unwrap();
    assert!(stamp.extra.is_none());
    assert_eq!(serde_json::to_string(&stamp).unwrap(), plain);
    let mut full = stamp.clone();
    full.document = Some(DriveDocument::Document);
    full.extra_mut().drive_revision = Some(DriveRevision {
        id: "saved".into(),
        version: 7.try_into().unwrap(),
    });
    full.extra_mut().archived_utc = Some(-10);
    full.extra_mut().link = Some(links::Link::remote("target".into()));
    full.hash = Some(transfer::digest(b"target"));
    full.seconds_only = true;
    full.foreign_link = true;
    full.compared_content = true;
    let value = serde_json::to_value(&full).unwrap();
    assert_eq!(value["link"]["text"], "target");
    assert_eq!(value["archived_utc"], -10);
    assert_eq!(value["drive_revision"]["version"], 7);
    assert_eq!(serde_json::from_value::<Stamp>(value).unwrap(), full);
    assert!(stamp.extra.is_none());
}

#[test]
fn large_directory_pairs_across_blocks_and_suppresses_failed_aliases() {
    let mut entries = names::Entries::default();
    let stamp = Stamp::local(false, 1, UNIX_EPOCH, None);
    for n in 0..3100 {
        entries.add(format!("file{n}").into(), 0, Some(stamp.clone()));
    }
    for n in (0..3100).rev() {
        entries.add(format!("FILE{n}").into(), 1, Some(stamp.clone()));
    }
    assert!(entries.ignore_file("FILE2048", 1, false).unwrap().is_some());
    for n in [1023, 1024] {
        entries.add(format!("File{n}").into(), 0, Some(stamp.clone()));
    }
    entries.unreadable("fILe1023".into());
    let items: Vec<_> = entries.items().collect();
    assert_eq!(items.len(), 3101);
    assert_eq!(items.iter().filter(|e| e.ambiguous).count(), 3);
    for item in items {
        let key = names::canonical(item.name.to_str().unwrap());
        assert_ne!(key, "FILE1023");
        assert_eq!(item.ambiguous, key == "FILE1024");
        if !item.ambiguous {
            assert_eq!(item.right.unwrap(), std::ffi::OsString::from(key));
            assert!(item.sides.iter().all(Option::is_some));
        }
    }
}

#[test]
fn repeated_filter_reasons_share_storage_without_losing_paths() {
    let mut s = Sandbox::new();
    s.job.filters.exclude = "*.tmp".into();
    for name in ["a.tmp", "b.tmp", "c.tmp"] {
        put(s.l.join(name), "excluded", 1);
    }
    let plan = s.plan();
    assert_eq!(plan.excluded.len(), 3);
    assert_eq!(plan.excluded[2].path, Path::new("c.tmp"));
    assert!(std::sync::Arc::ptr_eq(
        &plan.excluded[0].reason,
        &plan.excluded[2].reason
    ));
}

#[test]
#[cfg(target_pointer_width = "64")]
fn scan_record_size_budget() {
    use std::mem::size_of;
    eprintln!(
        "Stamp {} Row {} Entry {} Excluded {}",
        size_of::<Stamp>(),
        size_of::<Row>(),
        size_of::<names::Entry>(),
        size_of::<Excluded>()
    );
    assert!(size_of::<Stamp>() <= 64);
    assert!(size_of::<Row>() <= 184);
}

#[test]
fn progress_tracks_live_workers_and_restores_copy_after_verification() {
    let p = Progress::default();
    let copy = FileTask::Copy("left/big".into(), "right/big".into());
    let big = p.track(copy.clone());
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let _small = p.track(FileTask::Copy("left/small".into(), "right/small".into()));
            let _verify = p.verifying().unwrap();
            assert_eq!(p.current_file(), Some((copy.clone(), 2)));
        });
    });
    assert_eq!(p.current_file(), Some((copy.clone(), 1)));
    {
        let _verify = p.verifying().unwrap();
        assert_eq!(
            p.current_file(),
            Some((FileTask::Verify("right/big".into()), 1))
        );
    }
    assert_eq!(p.current_file(), Some((copy, 1)));
    let next = FileTask::Delete("right/old".into());
    let other = p.track(next.clone());
    drop(big);
    assert_eq!(p.current_file(), Some((next, 1)));
    drop(other);
    assert_eq!(p.current_file(), None);
}

#[test]
fn progress_uses_absolute_endpoints_in_both_directions() {
    let s = Sandbox::new();
    put(s.l.join("left.txt"), "left", 1);
    put(s.r.join("right.txt"), "right", 2);
    let plan = s.plan();
    let left = s.l.canonicalize().unwrap();
    let right = s.r.canonicalize().unwrap();
    for (name, from, to) in [("left.txt", &left, &right), ("right.txt", &right, &left)] {
        let row = plan
            .rows
            .iter()
            .find(|row| row.rel == Path::new(name))
            .unwrap();
        assert_eq!(
            plan.file_task(row),
            FileTask::Copy(from.join(name), to.join(name))
        );
    }
    let p = Progress::default();
    plan.apply(&p).unwrap();
    assert_eq!(p.current_file(), None);
}

#[cfg(any(unix, windows))]
#[test]
fn archived_hard_links_are_independent_for_removal_and_replacement() {
    for replace in [false, true] {
        let mut s = Sandbox::new();
        s.job.mode = Mode::Mirror;
        s.job.filters.exclude = "keep".into();
        put(s.r.join("entry"), "old", 1);
        fs::hard_link(s.r.join("entry"), s.r.join("keep")).unwrap();
        if replace {
            put(s.l.join("entry"), "replacement", 2);
        }
        s.sync();
        assert_eq!(s.r.join("entry").exists(), replace);
        put(s.r.join("keep"), "changed", 3);
        let versions = versions::list(&s.job, 0, &s.data).unwrap();
        assert_eq!(versions.len(), 1);
        let restored = versions[0].restore(&s.data, &Progress::default()).unwrap();
        assert_eq!(read(restored), "old");
        assert_eq!(read(s.r.join("keep")), "changed");
    }
}

#[test]
fn filtered_new_parents_track_deletion_after_filter_is_removed() {
    for reverse in [false, true] {
        let mut s = Sandbox::new();
        let (source, target) = if reverse { (&s.r, &s.l) } else { (&s.l, &s.r) };
        s.job.filters.include = "*.txt".into();
        put(source.join("a/b/entry.txt"), "old", 1);
        s.sync();
        fs::remove_dir_all(target.join("a")).unwrap();
        s.job.filters.include.clear();
        s.sync();
        assert!(!target.join("a").exists());
        assert!(!source.join("a").exists());
    }
}

#[test]
fn replace_archives_survive_both_file_directory_transitions() {
    for (old, current) in [("a", "a/b"), ("a/b", "a")] {
        let mut s = Sandbox::new();
        s.job.mode = Mode::Mirror;
        s.job.protection.style = crate::model::Style::Replace;
        put(s.r.join(old), "original", 1);
        s.sync();
        for i in 2..=4 {
            put(s.l.join(current), &format!("version {i}"), i);
            s.sync();
        }
        let before = versions::list(&s.job, 0, &s.data).unwrap();
        assert_eq!(before.len(), 2);
        assert!(before.iter().any(|v| v.name() == Path::new(old)));
        let item = before
            .iter()
            .find(|v| v.name() == Path::new(current))
            .unwrap();
        let restored = item.restore(&s.data, &Progress::default()).unwrap();
        assert_eq!(read(restored), "version 3");
        let fresh = s._temp.path().join("other-data");
        let discovered = versions::list(&s.job, 0, &fresh).unwrap();
        assert!(discovered.iter().any(|v| v.name() == Path::new(current)));
    }
}

#[cfg(unix)]
#[test]
fn long_timestamped_names_restore_and_obey_retention() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.protection.style = crate::model::Style::File;
    s.job.protection.max_count = 1;
    let name = format!("{}.txt", "x".repeat(225));
    for i in 1..=3 {
        put(s.l.join(&name), &format!("v{i}"), i);
        s.sync();
    }
    let list = versions::list(&s.job, 0, &s.data).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].name(), Path::new(&name));
    fs::remove_file(s.r.join(&name)).unwrap();
    let restored = list[0].restore(&s.data, &Progress::default()).unwrap();
    assert_eq!(read(restored), "v2");
}

#[cfg(unix)]
#[test]
fn filtered_parent_recreation_retires_old_spelling_and_ignores_skipped_siblings() {
    let mut s = Sandbox::new();
    put(s.l.join("dir/old.txt"), "old", 1);
    s.sync();
    fs::remove_dir_all(s.r.join("dir")).unwrap();
    fs::rename(s.l.join("dir"), s.l.join("DIR")).unwrap();
    put(s.l.join("DIR/new.txt"), "new", 2);
    put(s.l.join("other/skip.txt"), "skip", 2);
    s.job.filters.include = "*.txt".into();
    let mut plan = s.plan();
    for row in &mut plan.rows {
        if row.rel.starts_with("other") {
            row.selected = false;
        }
    }
    plan.apply(&Progress::default()).unwrap();
    let plan = s.plan();
    let history = &plan.pairs[0].history;
    assert!(history.contains_key(Path::new("DIR")));
    assert!(!history.contains_key(Path::new("dir")));
    assert!(!history.contains_key(Path::new("other")));
}

#[test]
fn choose_rejects_impossible_directional_actions_without_panicking_totals() {
    let s = Sandbox::new();
    put(s.r.join("only-right.txt"), "data", 1);
    let mut plan = s.plan();
    let row = plan
        .rows
        .iter_mut()
        .find(|r| r.rel == Path::new("only-right.txt"))
        .unwrap();
    let before = row.action;
    row.choose(Action::ToRight);
    assert_eq!(row.action, before);
    row.choose(Action::DeleteLeft);
    assert_eq!(row.action, before);
    let totals = Totals::calculate(&plan.rows);
    assert_eq!(totals.bytes, 4);
}

#[cfg(unix)]
#[test]
fn selection_omissions_cover_moved_endpoints_and_renamed_parents() {
    let mut s = Sandbox::new();
    s.job.detect_moves = true;
    put(s.l.join("dir/a.txt"), "payload", 1);
    put(s.l.join("sub/keep.txt"), "keep", 1);
    s.sync();

    // Move dir/a.txt -> other/a.txt on Left (Diff::Moved: rel = "other/a.txt", path(1) = "dir/a.txt")
    // and rename sub -> Sub on Right (Diff::Rename: rel = "sub", path(1) = "Sub").
    fs::create_dir_all(s.l.join("other")).unwrap();
    fs::rename(s.l.join("dir/a.txt"), s.l.join("other/a.txt")).unwrap();
    fs::rename(s.r.join("sub"), s.r.join("Sub")).unwrap();

    let mut plan = s.plan();
    let moved_id = plan
        .rows
        .iter()
        .position(|r| r.diff == Diff::Moved && r.rel == Path::new("other/a.txt"))
        .expect("expected Diff::Moved row");
    let dir_id = plan
        .rows
        .iter()
        .position(|r| r.is_dir() && r.rel == Path::new("dir"))
        .expect("expected dir row");
    let sub_id = plan
        .rows
        .iter()
        .position(|r| r.diff == Diff::Rename && r.is_dir() && r.rel == Path::new("sub"))
        .expect("expected Diff::Rename sub row");
    let child_id = plan
        .rows
        .iter()
        .position(|r| r.rel == Path::new("sub/keep.txt"))
        .expect("expected sub/keep.txt row");

    // Excluding `dir` must also exclude `other/a.txt` whose alternate endpoint is `dir/a.txt`.
    plan.filter_selection(
        &std::collections::HashSet::from([dir_id]),
        Selection::Exclude,
    );
    assert!(plan.rows[moved_id].omitted);

    // Excluding `sub/keep.txt` must protect its renamed parent `sub <-> Sub`.
    plan.filter_selection(
        &std::collections::HashSet::from([child_id]),
        Selection::Exclude,
    );
    assert!(plan.rows[sub_id].omitted);
}

#[test]
fn dockerignore_descended_dir_retires_deleted_file_from_history() {
    let mut s = Sandbox::new();
    s.job.filters.ignores.fill(true);
    put(s.l.join(".dockerignore"), "*\n!sub/keep.txt\n", 1);
    put(s.l.join("sub/keep.txt"), "v1", 1);
    s.sync();
    assert_eq!(read(s.r.join("sub/keep.txt")), "v1");

    // Delete on both sides and sync so history retires the deleted re-included file.
    fs::remove_file(s.l.join("sub/keep.txt")).unwrap();
    fs::remove_file(s.r.join("sub/keep.txt")).unwrap();
    s.sync();

    // Recreate on Left: must NOT be deleted by a zombie baseline from descended `sub`.
    put(s.l.join("sub/keep.txt"), "v2", 10);
    let plan = s.plan();
    let row = plan
        .rows
        .iter()
        .find(|r| r.rel == Path::new("sub/keep.txt"))
        .expect("expected sub/keep.txt");
    assert_eq!(row.action, Action::ToRight);
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(read(s.l.join("sub/keep.txt")), "v2");
    assert_eq!(read(s.r.join("sub/keep.txt")), "v2");
}

#[test]
fn shift_minutes_and_tolerance_match_history_for_two_way_edit_and_delete() {
    let mut s = Sandbox::new();
    s.job.compare = Compare::Time;
    s.job.tolerance = 2;
    s.job.shift_minutes = 60;
    put(s.l.join("edit.txt"), "base", 100);
    put(s.l.join("gone.txt"), "base", 100);
    s.sync();

    // Simulate DST +1h shift on Left (same content & size) while Right edits/deletes.
    put(s.l.join("edit.txt"), "base", 100 + 3600);
    put(s.l.join("gone.txt"), "base", 100 + 3600);
    put(s.r.join("edit.txt"), "updated-right", 200);
    fs::remove_file(s.r.join("gone.txt")).unwrap();

    let plan = s.plan();
    let edit_row = plan
        .rows
        .iter()
        .find(|r| r.rel == Path::new("edit.txt"))
        .unwrap();
    let gone_row = plan
        .rows
        .iter()
        .find(|r| r.rel == Path::new("gone.txt"))
        .unwrap();
    assert_eq!(edit_row.action, Action::ToLeft);
    assert_eq!(gone_row.action, Action::DeleteLeft);
    plan.apply(&Progress::default()).unwrap();
    assert_eq!(read(s.l.join("edit.txt")), "updated-right");
    assert!(!s.l.join("gone.txt").exists());
}

#[cfg(unix)]
#[test]
fn copy_selection_handles_case_variant_right_child_and_excludes_out_of_selection_moved_side() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::TwoWay;
    s.job.detect_moves = true;
    put(s.l.join("Dir/moved.txt"), "moved-data", 1);
    put(s.l.join("Sub/base.txt"), "base", 1);
    s.sync();
    // Move Dir/moved.txt -> outside/moved.txt on Right, and case-rename Sub -> sub on Right
    // with a right-only child under `sub/`.
    fs::create_dir(s.r.join("outside")).unwrap();
    fs::rename(s.r.join("Dir/moved.txt"), s.r.join("outside/moved.txt")).unwrap();
    fs::rename(s.r.join("Sub"), s.r.join("sub")).unwrap();
    put(s.r.join("sub/only_right.txt"), "right-only", 2);

    let plan = s.plan();
    let dir_id = plan
        .rows
        .iter()
        .position(|r| r.is_dir() && r.path(0) == Path::new("Dir"))
        .expect("expected Dir row");
    let sub_id = plan
        .rows
        .iter()
        .position(|r| r.is_dir() && r.path(0) == Path::new("Sub"))
        .expect("expected Sub row");
    let right_child_id = plan
        .rows
        .iter()
        .position(|r| r.path(1) == Path::new("sub/only_right.txt"))
        .expect("expected sub/only_right.txt");
    let moved_id = plan
        .rows
        .iter()
        .position(|r| r.diff == Diff::Moved)
        .expect("expected Diff::Moved row");

    let marked = std::collections::HashSet::from([dir_id, sub_id]);
    let ids = plan.copy_selection(&marked);
    assert!(ids.contains(&right_child_id));
    assert!(ids.contains(&moved_id));
    let allowed = plan.selected_sides(&ids, &marked);
    assert_eq!(allowed.get(&moved_id), Some(&[true, false]));

    let dst = s._temp.path().join("export-both");
    let request = CopyTo {
        destination: dst.display().to_string(),
        side: CopyTo::BOTH,
        allowed: allowed.into(),
        relative: true,
        overwrite: true,
        ..Default::default()
    };
    plan.copy_to(&ids, &request, &Progress::default()).unwrap();
    assert_eq!(read(dst.join("Left/Dir/moved.txt")), "moved-data");
    assert_eq!(read(dst.join("Right/sub/only_right.txt")), "right-only");
    assert!(
        !dst.join("Right/outside/moved.txt").exists(),
        "out-of-selection moved side must not be copied"
    );
}

#[test]
fn partial_sync_with_style_replace_cleans_displaced_backup_without_warning() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.protection.deletion = crate::model::Deletion::Versions;
    s.job.protection.style = crate::model::Style::Replace;
    put(s.l.join("a.txt"), "v1", 1);
    put(s.l.join("b.txt"), "b1", 1);
    s.sync();

    // First replacement creates the initial archived version of a.txt.
    put(s.l.join("a.txt"), "v2", 10);
    put(s.l.join("b.txt"), "b2", 10);
    s.sync();

    // Second replacement under partial sync ("Sync Selected"): only sync a.txt.
    put(s.l.join("a.txt"), "v3", 20);
    put(s.l.join("b.txt"), "b3", 20);
    let mut plan = s.plan();
    let a_idx = plan
        .rows
        .iter()
        .position(|r| r.rel == Path::new("a.txt"))
        .unwrap();
    let _prev = plan.restrict_visible(&[a_idx]);
    let p = Progress::default();
    plan.apply(&p).unwrap();
    assert!(
        p.cleanup_warnings.lock().unwrap().is_empty(),
        "unexpected warnings: {:?}",
        p.cleanup_warnings.lock().unwrap()
    );
    let latest_dir = s.r.join(".shadowfilesync/versions/latest");
    for entry in fs::read_dir(&latest_dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.contains(".shadow-old-"),
            "displaced backup leaked: {name}"
        );
    }
    assert_eq!(read(s.r.join("a.txt")), "v3");
    assert_eq!(read(s.r.join("b.txt")), "b2");
}

#[cfg(unix)]
#[test]
fn min_kb_does_not_exclude_direct_symlinks() {
    use std::os::unix::fs::symlink;
    let mut s = Sandbox::new();
    s.job.links = LinkMode::Direct;
    s.job.filters.min_kb = 10;
    symlink("short", s.l.join("direct-link")).unwrap();
    put(s.l.join("small.txt"), "tiny", 1);
    let plan = s.plan();
    assert!(
        plan.rows.iter().any(|r| r.rel == Path::new("direct-link")),
        "direct symlink should not be excluded by min_kb"
    );
    assert!(
        !plan.rows.iter().any(|r| r.rel == Path::new("small.txt")),
        "small regular file should still be excluded by min_kb"
    );
}

#[test]
fn lock_directories_false_skips_lock_on_newly_created_custom_vault() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.lock_directories = false;
    let vault = s._temp.path().join("custom-vault");
    s.job.protection.deletion = crate::model::Deletion::Versions;
    s.job.protection.folder = vault.display().to_string();
    put(s.l.join("doc.txt"), "v2", 10);
    put(s.r.join("doc.txt"), "v1", 1);
    s.sync();
    assert!(vault.is_dir());
    assert!(!vault.join("sync.ffs_lock").exists());
    let versions = versions::list(&s.job, 0, &s.data).unwrap();
    assert_eq!(versions.len(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn many_new_readonly_dirs_under_case_renamed_ancestor_seal_cleanly() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.metadata.permissions = true;
    fs::create_dir(s.l.join("Dir")).unwrap();
    fs::create_dir(s.r.join("dir")).unwrap();
    for i in 0..36 {
        let sub = s.l.join(format!("Dir/d{i:02}"));
        fs::create_dir(&sub).unwrap();
        put(sub.join("f.txt"), "data", 1);
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o555)).unwrap();
    }
    s.sync();
    assert!(s.r.join("Dir").is_dir());
    for i in 0..36 {
        let dst = s.r.join(format!("Dir/d{i:02}"));
        assert_eq!(fs::metadata(&dst).unwrap().mode() & 0o777, 0o555);
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(
            s.l.join(format!("Dir/d{i:02}")),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
}

#[test]
fn network_mixed_copies_preserve_small_files_and_assets() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.verify = true;
    s.job.pairs[0].local.io.right = crate::storage::Medium::Network;
    put(s.l.join("asset"), &"A".repeat(3 << 20), 100);
    for i in 0..33 {
        put(s.l.join(format!("src/{i}")), "new", 100);
        put(s.r.join(format!("src/{i}")), "old", 10);
    }
    let mut plan = s.plan();
    let policy = &mut plan.pairs[0].policy;
    policy.network_volume[1] = true;
    policy.workers = 4;
    let p = Progress::default();
    let totals = plan.apply(&p).unwrap();
    assert_eq!(totals.count, 34);
    assert_eq!(read(s.r.join("asset")), "A".repeat(3 << 20));
    for i in 0..33 {
        assert_eq!(read(s.r.join(format!("src/{i}"))), "new");
    }
    assert_eq!(Totals::calculate(&s.plan().rows).count, 0);
}

#[test]
fn stale_preview_content_mirror_preserves_late_edits() {
    for overwrite in [false, true] {
        let mut s = Sandbox::new();
        s.job.mode = Mode::Mirror;
        s.job.compare = Compare::Content;
        s.job.protection.deletion = crate::model::Deletion::Permanent;
        if overwrite {
            put(s.l.join("report"), "incoming", 50);
        }
        let path = s.r.join("report");
        put(path.clone(), "old", 1);
        let plan = s.plan();
        put(path.clone(), "new", 1);
        assert!(plan.apply(&Progress::default()).is_err());
        assert_eq!(read(path), "new");
    }
}

#[test]
fn stale_preview_preserves_replaced_hard_link() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.protection.deletion = crate::model::Deletion::Permanent;
    let path = s.r.join("report");
    put(path.clone(), "old", 1);
    fs::hard_link(&path, s._temp.path().join("alias")).unwrap();
    let plan = s.plan();
    let edits = plan
        .preview_edits(
            &[0],
            &EditRequest {
                mode: EditMode::Remove,
                sides: [false, true],
                ..Default::default()
            },
        )
        .unwrap();
    fs::remove_file(&path).unwrap();
    put(path.clone(), "new", 1);
    assert!(plan.apply_edits(&edits, &Progress::default()).is_err());
    assert!(plan.apply(&Progress::default()).is_err());
    assert_eq!(read(path), "new");
}

#[test]
fn stale_preview_preserves_replaced_directory() {
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    let path = s.r.join("folder");
    fs::create_dir(&path).unwrap();
    let plan = s.plan();
    fs::rename(&path, s._temp.path().join("saved")).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(plan.apply(&Progress::default()).is_err());
    assert!(path.is_dir());
}

#[test]
fn stale_preview_checks_unchanged_parent_before_mirror_writes() {
    for replaced in [0, 1] {
        let mut s = Sandbox::new();
        s.job.mode = Mode::Mirror;
        s.job.protection.deletion = crate::model::Deletion::Permanent;
        fs::create_dir(s.l.join("folder")).unwrap();
        put(s.r.join("folder/report"), "keep", 1);
        put(s.l.join("incoming"), "pending", 2);
        let plan = s.plan();
        let path = [&s.l, &s.r][replaced].join("folder");
        let saved = s._temp.path().join("saved");
        fs::rename(&path, &saved).unwrap();
        fs::create_dir(&path).unwrap();
        if replaced == 1 {
            fs::rename(saved.join("report"), path.join("report")).unwrap();
        }
        assert!(plan.apply(&Progress::default()).is_err());
        assert_eq!(read(s.r.join("folder/report")), "keep");
        assert!(!s.r.join("incoming").exists());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn verified_batch_size_reserves_descriptors_already_in_use() {
    assert_eq!(apply::verified_batch_limit(1_048_576, 100, 1), 256);
    assert_eq!(apply::verified_batch_limit(64, 4, 1), 22);
    assert_eq!(apply::verified_batch_limit(64, 40, 1), 4);
    assert_eq!(apply::verified_batch_limit(64, 4, 2), 11);
    assert_eq!(apply::verified_batch_limit(64, 48, 1), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn verified_local_batches_read_back_all_files_before_mirror_cleanup() {
    use crate::storage::Medium;
    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    s.job.protection.deletion = crate::model::Deletion::Permanent;
    s.job.verify = true;
    s.job.pairs[0].local.io.left = Medium::Ssd;
    s.job.pairs[0].local.io.right = Medium::Ssd;
    let mut bytes = 0;
    for i in 0..300 {
        let content = "a".repeat(i);
        bytes += content.len() as u64;
        put(s.l.join(i.to_string()), &content, 5);
        if i % 2 == 0 {
            put(s.r.join(i.to_string()), "old", 3);
        }
    }
    put(s.r.join("obsolete"), "original", 2);
    let plan = s.plan();
    assert_eq!(plan.rows.iter().filter(|r| plan.can_batch(r)).count(), 300);
    let progress = Progress::default();
    let totals = plan.apply(&progress).unwrap();
    assert_eq!(totals.count, 301);
    assert_eq!(progress.verified.load(Relaxed), bytes);
    assert_eq!(progress.bytes.load(Relaxed), bytes);
    assert!(!s.r.join("obsolete").exists());
    for i in 0..300 {
        assert_eq!(read(s.r.join(i.to_string())), "a".repeat(i));
    }
    assert_eq!(Totals::calculate(&s.plan().rows).count, 0);
}

#[cfg(target_os = "linux")]
#[test]
fn batched_copy_checks_the_open_source_identity_not_just_the_path() {
    let s = Sandbox::new();
    let source = s.l.join("item");
    put(source.clone(), "aaa", 1);
    let stamp = Stamp::read(&fs::metadata(&source).unwrap()).unwrap();
    fs::rename(&source, s.l.join("saved")).unwrap();
    put(source.clone(), "bbb", 1);
    let plan = s.plan();
    let mut stage = transfer::stage(&s.r.join("item")).unwrap();
    let result = transfer::copy_staged(
        &source,
        &mut stage,
        &stamp,
        plan.policy(0),
        transfer::Options {
            verify: false,
            flush: false,
            metadata: Default::default(),
        },
        true,
        &Progress::default(),
    );
    assert!(result.is_err());
    assert_eq!(stage.as_file().metadata().unwrap().len(), 0);
}

#[test]
fn start_pass_and_start_recheck_reset_scan_sides_and_scan_active() {
    let p = Progress::default();
    assert!(!p.scan_active());
    let meta = ScanSideMeta {
        label: "Phone".into(),
        peer_device: Some((
            crate::peer::identity::PeerOs::Android,
            crate::peer::identity::DeviceForm::Phone,
        )),
    };
    p.set_scan_sides(meta.clone(), ScanSideMeta::default());
    assert!(p.scan_active());
    assert_eq!(p.scan_sides()[0].label, "Phone");

    let gen0 = p.pass_generation();
    p.start_pass();
    assert!(!p.scan_active());
    assert!(p.scan_sides()[0].label.is_empty());
    assert!(p.scan_sides()[0].peer_device.is_none());
    assert_eq!(p.pass_generation(), gen0 + 1);

    p.set_scan_sides(ScanSideMeta::default(), meta);
    assert!(p.scan_active());
    p.start_recheck();
    assert!(!p.scan_active());
    assert!(p.scan_sides()[1].label.is_empty());
    assert!(p.scan_sides()[1].peer_device.is_none());
    assert_eq!(p.pass_generation(), gen0 + 2);
}

#[cfg(unix)]
#[test]
fn non_utf8_filename_respects_continue_on_error_and_protects_incomplete_scan() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let mut s = Sandbox::new();
    s.job.mode = Mode::Mirror;
    put(s.l.join("good.txt"), "hello", 1);
    put(s.r.join("extra_on_right.txt"), "keep_safe", 1);
    let bad_name = OsStr::from_bytes(b"bad_\xff_name.txt");
    put(s.l.join(bad_name), "invalid_utf8", 1);

    // Without continue_on_error (and non-interactive), non-UTF-8 aborts scan.
    let err = compare(s.job.clone(), &s.data, &Progress::default())
        .err()
        .expect("non-UTF-8 should fail without continue_on_error");
    assert!(format!("{err:#}").contains("UTF-8"), "{err:#}");

    // With continue_on_error, the bad item is recorded as a scan error and
    // incomplete-scan protection prevents deleting `extra_on_right.txt`.
    s.job.continue_on_error = true;
    let p = Progress::default();
    let plan = compare(s.job.clone(), &s.data, &p).unwrap();
    assert_eq!(plan.scan_errors(), 1);
    let extra = plan
        .rows
        .iter()
        .find(|r| r.rel == Path::new("extra_on_right.txt"))
        .expect("extra_on_right.txt should remain listed");
    assert_eq!(extra.action, Action::Skip);
    let good = plan
        .rows
        .iter()
        .find(|r| r.rel == Path::new("good.txt"))
        .expect("good.txt should still be synced");
    assert_eq!(good.action, Action::ToRight);
    let apply_err = plan
        .apply(&p)
        .err()
        .expect("apply should report the skipped scan error after committing safe items");
    assert!(format!("{apply_err:#}").contains("UTF-8"), "{apply_err:#}");
    assert_eq!(read(s.r.join("good.txt")), "hello");
    assert_eq!(read(s.r.join("extra_on_right.txt")), "keep_safe");
}
