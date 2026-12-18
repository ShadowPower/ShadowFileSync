use super::ignore_file::{Decision, Spec};
use std::path::Path;

fn check(name: &str, contents: &str, blocked: &[&str], allowed: &[&str]) {
    let file = Spec::parse(name)
        .unwrap()
        .compile(Path::new(""), contents.as_bytes())
        .unwrap();
    for (paths, expected) in [(blocked, true), (allowed, false)] {
        for path in paths {
            let dir = path.ends_with('/');
            let result = file.decision(Path::new(path), dir).unwrap();
            assert_eq!(
                matches!(result, Decision::Exclude(_) | Decision::Descend(_)),
                expected,
                "{name} {contents:?} on {path:?}"
            );
        }
    }
}

#[test]
fn git_wildmatch_and_ripgrep_globs_differ() {
    check(
        ".gitignore",
        "\u{feff}*.{js,ts}\n/root\ncache/\n\\#name\n\\!name\ntrail\\ \n[[:digit:]].txt\n*.log\n!keep.log",
        &[
            "src/foo.{js,ts}",
            "root",
            "x/cache/",
            "#name",
            "!name",
            "trail ",
            "3.txt",
            "sub/other.log",
        ],
        &[
            "src/foo.js",
            "other/root",
            "cache",
            "trail",
            "abc.txt",
            "deep/keep.log",
        ],
    );
    for name in [".ignore", ".rgignore"] {
        check(
            name,
            "*.{js,ts}\n!keep.ts\n/top\nbin/",
            &["src/test.js", "src/test.ts", "top", "a/bin/"],
            &["src/foo.{js,ts}", "keep.ts", "a/top", "bin"],
        );
    }
}

#[test]
fn docker_context_cleaning_parent_matching_and_exceptions() {
    let patterns = "\u{feff}# comment\r\n.\r\n /temp/  \r\n!temp/keep\r\ntemp/keep/*.bak\r\nx/../dir/./tail/\r\n**/cache/\r\n  #literal\n**.md\n**/[[:digit:]].js\n?.txt";
    for name in [
        ".dockerignore",
        "release.Dockerfile.dockerignore",
        "docker:build.rules",
    ] {
        check(
            name,
            patterns,
            &[
                "temp",
                "temp/",
                "temp/work/data",
                "temp/keep/test.bak",
                "dir/tail",
                "x/cache/data",
                "cache/",
                "#literal",
                "a/b/read.md",
                "src/2.js",
                "中.txt",
            ],
            &[
                "src/temp/",
                "src/temp/file",
                "temp/keep/",
                "temp/keep/note",
                "a/dir/tail",
                "comment",
                "中文.txt",
            ],
        );
        for invalid in ["!", "[abc"] {
            assert!(
                Spec::parse(name)
                    .unwrap()
                    .compile(Path::new(""), invalid.as_bytes())
                    .is_err()
            );
        }
    }
}

#[test]
fn npm_uses_minimatch_and_prettier_uses_node_ignore() {
    check(
        ".npmignore",
        "  # trim\n*.{js,ts}\n!keep.js\n/test{01..03}.txt\n@(tmp|logs)/\nsrc/!(public|test).css\n**/+(a|b).md\n!!secret\n\\!literal",
        &[
            ".test.JS",
            "some/TEST.ts",
            "test02.txt",
            "x/TMP/",
            "src/private.CSS",
            "x/ab.md",
            "secret",
            "!literal",
        ],
        &[
            "keep.JS",
            "test2.txt",
            "nested/test01.txt",
            "tmp",
            "src/public.css",
            "src/test.css",
            "c.md",
        ],
    );
    check(
        ".npmignore",
        "/build/\n*.{spec,{test,e2e}}.txt\nabc/../ignored",
        &["build/", "app.test.txt", "e/IGNORED"],
        &["a/build/", "build", "app.txt"],
    );
    for name in [".prettierignore", ".eslintignore", "prettier:format.rules"] {
        check(
            name,
            "*.{js,ts}\n/Top\n*.SNAP\n!safe.snap\n?.txt\nvendor/\n\\#literal\ntrail\\ ",
            &[
                "a.{JS,TS}",
                "top",
                "dir/file.snap",
                "中.txt",
                "x/VENDOR/",
                "#literal",
                "trail ",
            ],
            &[
                "a.js",
                "sub/top",
                "Safe.SNAP",
                "中文.txt",
                "vendor",
                "trail",
            ],
        );
    }
}

#[test]
fn custom_ignore_files_select_a_parser_without_allowing_paths() {
    check(
        "npm:.select",
        "*.{one,two}",
        &["file.TWO"],
        &["file.{one,two}"],
    );
    check(
        "git:.select",
        "*.{one,two}",
        &["file.{one,two}"],
        &["file.two"],
    );
    for spec in [
        "unknown:file",
        "docker:../rules",
        "git:",
        "git:a/b",
        "rg:..",
        "npm:a\\b",
    ] {
        assert!(Spec::parse(spec).is_err(), "{spec}");
    }
}

fn make_layer(parent: super::Layer, files: Vec<super::File>) -> super::Layer {
    let has_files = !files.is_empty() || parent.has_files(0);
    super::Layer(Some(std::sync::Arc::new(super::IgnoreFiles {
        parent,
        files: [
            files.into_iter().map(std::sync::Arc::new).collect(),
            Vec::new(),
        ],
        has_files: [has_files, false],
        both_identical: false,
    })))
}

#[test]
fn nested_independent_ignore_files_override_same_syntax_ancestors() {
    for (name, parent_rules, child_rules, allowed, blocked) in [
        (
            ".npmignore",
            "*.log\n",
            "!keep.log\n",
            "sub/keep.log",
            "sub/other.log",
        ),
        (
            ".prettierignore",
            "*.snap\n",
            "!keep.snap\n",
            "sub/keep.snap",
            "sub/other.snap",
        ),
        (
            ".dockerignore",
            "sub/*.tmp\n",
            "!keep.tmp\n",
            "sub/keep.tmp",
            "sub/other.tmp",
        ),
    ] {
        let spec = Spec::parse(name).unwrap();
        let root = make_layer(
            super::Layer::default(),
            vec![
                spec.compile(Path::new(""), parent_rules.as_bytes())
                    .unwrap(),
            ],
        );
        let child = make_layer(
            root,
            vec![
                spec.compile(Path::new("sub"), child_rules.as_bytes())
                    .unwrap(),
            ],
        );
        assert!(
            child
                .reason(Path::new(allowed), false, 0)
                .unwrap()
                .is_none(),
            "{name} child !pattern should override ancestor exclude on {allowed}"
        );
        let block = child
            .reason(Path::new(blocked), false, 0)
            .unwrap()
            .expect("ancestor rule should still exclude unmatched sibling");
        assert!(!block.descend, "{name} on {blocked}");
    }

    // A child .dockerignore returning Descend must not be pruned by an ancestor .dockerignore.
    let docker = Spec::parse(".dockerignore").unwrap();
    let root = make_layer(
        super::Layer::default(),
        vec![docker.compile(Path::new(""), b"sub/inner/\n").unwrap()],
    );
    let child = make_layer(
        root,
        vec![
            docker
                .compile(Path::new("sub"), b"inner/\n!inner/keep.txt\n")
                .unwrap(),
        ],
    );
    let dir_block = child
        .reason(Path::new("sub/inner"), true, 0)
        .unwrap()
        .expect("child dockerignore should mark sub/inner as descend");
    assert!(
        dir_block.descend,
        "child Descend must not be turned into prune by ancestor .dockerignore"
    );
    assert!(
        child
            .reason(Path::new("sub/inner/keep.txt"), false, 0)
            .unwrap()
            .is_none()
    );

    // Cross-syntax isolation: a child .npmignore exception must never cancel an ancestor .prettierignore exclusion.
    let prettier = Spec::parse(".prettierignore").unwrap();
    let npm = Spec::parse(".npmignore").unwrap();
    let root = make_layer(
        super::Layer::default(),
        vec![prettier.compile(Path::new(""), b"*.log\n").unwrap()],
    );
    let child = make_layer(
        root,
        vec![npm.compile(Path::new("sub"), b"!keep.log\n").unwrap()],
    );
    let cross = child
        .reason(Path::new("sub/keep.log"), false, 0)
        .unwrap()
        .expect("unrelated syntax exclusion must still apply");
    assert!(!cross.descend);
}

#[test]
fn negated_character_classes_never_cross_slashes() {
    check(
        ".prettierignore",
        "a[!b]*\na[^b]*\n",
        &["ac", "dir/ac"],
        &["ab", "a/c", "a/b"],
    );
    check(
        ".prettierignore",
        "a*[!~]*z\n",
        &["axz", "dir/a1z"],
        &["ax/yz", "a~z", "a/z"],
    );
    check(
        ".dockerignore",
        "a[^b]*\n",
        &["ac", "ac/nested"],
        &["ab", "a/c", "a/b"],
    );
    check(
        ".dockerignore",
        "a[^-b]*\n",
        &["a0", "aA", "aa", "ac"],
        &["a-", "ab", "a/c", "a/0"],
    );
}

#[test]
fn docker_globstar_handles_mid_segment_and_boundary_cases() {
    check(
        ".dockerignore",
        "src/**.js\n",
        &["src/app.js", "src/a/b/app.js", "src/.js"],
        &["other/app.js", "src/app.ts"],
    );
    check(
        ".dockerignore",
        "**test*\n",
        &["test", "mytest1", "dir/mytest1", "dir/test/file"],
        &["dir/other", "src/app.rs"],
    );
    check(
        ".dockerignore",
        "a**b\n",
        &["ab", "axb", "a/x/yb"],
        &["xab", "a/x/yc"],
    );
    check(
        ".dockerignore",
        "a**/b\n",
        &["a/b", "ax/b", "ax/y/b", "a/b/c"],
        &["ab", "xb", "a/c"],
    );
    check(
        ".dockerignore",
        "a/**/b\n",
        &["a/b", "a/x/b", "a/x/y/b"],
        &["ab", "ax/b", "b"],
    );
    check(
        ".dockerignore",
        "**/b\n",
        &["b", "x/b", "x/y/b"],
        &["xb", "a/xb"],
    );
    check(
        ".dockerignore",
        "a/**\n",
        &["a/x", "a/x/y"],
        &["a", "ab", "b/a/x"],
    );
}

#[test]
fn system_temp_preset_covers_macos_windows_linux_nas_and_locks() {
    let mut groups = [false; crate::model::GROUPS.len()];
    groups[0] = true;
    let matcher = super::patterns("", &groups).unwrap();
    for (path, is_dir) in [
        (".DS_Store", false),
        ("nested/.DS_Store", false),
        ("._photo.jpg", false),
        ("nested/._Report.docx", false),
        (".Trashes", true),
        (".Spotlight-V100", true),
        (".fseventsd", true),
        (".TemporaryItems", true),
        (".DocumentRevisions-V100", true),
        (".AppleDouble", true),
        (".AppleDB", true),
        (".AppleDesktop", true),
        ("THUMBS.DB", false),
        ("dir/ehthumbs.db", false),
        ("dir/ehthumbs_vista.db", false),
        ("Desktop.ini", false),
        ("$RECYCLE.BIN", true),
        ("RECYCLER", true),
        ("System Volume Information", true),
        ("PageFile.sys", false),
        ("hiberfil.sys", false),
        ("swapfile.sys", false),
        (".Trash-1000", true),
        ("lost+found", true),
        ("photos/@eaDir", true),
        ("#recycle", true),
        ("photos/.@__thumb", true),
        ("~$Budget.xlsx", false),
        (".~lock.Budget.ods#", false),
        ("notes.swp", false),
        ("notes.swo", false),
        ("notes.swn", false),
    ] {
        assert!(
            matcher
                .matched_path_or_any_parents(Path::new(path), is_dir)
                .is_ignore(),
            "expected system temp preset to exclude {path:?} (dir={is_dir})"
        );
    }
    for (path, is_dir) in [
        ("photo.jpg", false),
        ("_readme.md", false),
        (".env", false),
        ("recycle.txt", false),
        ("lock.txt", false),
        ("report.tmp", false),
        ("#recycle", false),
        ("lost+found", false),
    ] {
        assert!(
            !matcher
                .matched_path_or_any_parents(Path::new(path), is_dir)
                .is_ignore(),
            "system temp preset must not exclude {path:?} (dir={is_dir})"
        );
    }
    let mut job = crate::model::Job::default();
    job.pairs[0].left = "/tmp/left".into();
    job.pairs[0].right = "/tmp/right".into();
    job.protection.deletion = crate::model::Deletion::Recycle;
    let exported = crate::migration::export::document(&job, false).unwrap();
    assert!(exported.contains("<Item>*/._*</Item>"));
    assert!(exported.contains("<Item>*/#recycle/</Item>"));
    assert!(!exported.contains("\\#recycle"));
}
