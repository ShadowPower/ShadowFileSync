use super::ignore_file::{Decision, Spec};
use std::path::Path;

fn builtin(name: &str) -> Spec {
    let &(file, format) = super::IGNORE_FILES
        .iter()
        .find(|&&(file, _)| file == name)
        .unwrap();
    Spec::new(file, format)
}

fn check(name: &str, contents: &str, blocked: &[&str], allowed: &[&str]) {
    let file = builtin(name)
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
    let name = ".dockerignore";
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
            builtin(name)
                .compile(Path::new(""), invalid.as_bytes())
                .is_err()
        );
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
    for name in [".prettierignore", ".eslintignore"] {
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
fn legacy_files_require_a_matching_builtin_format() {
    use crate::model::Job;
    let mut job: Job = serde_json::from_value(serde_json::json!({
        "filters": {"ignores": [true, false, false, false, false, true],
                    "extra_names": ".eslintignore docker:.dockerignore CACHEDIR.TAG npm:.gitignore build.rules"}
    })).unwrap();
    assert_eq!(
        job.filters.ignores,
        [true, false, true, false, false, true, true]
    );
    assert!(job.filters.cache_tag);
    assert_eq!(job.filters.legacy_ignores, "npm:.gitignore build.rules");
    assert!(crate::engine::validate_filters(&job.filters).is_err());
    let saved = serde_json::to_value(&job).unwrap();
    assert_eq!(
        saved["filters"]["extra_names"],
        "npm:.gitignore build.rules"
    );
    job.filters.legacy_ignores.clear();
    assert!(crate::engine::validate_filters(&job.filters).is_ok());
    assert!(
        serde_json::to_value(&job).unwrap()["filters"]
            .get("extra_names")
            .is_none()
    );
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
        let spec = builtin(name);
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
    let docker = builtin(".dockerignore");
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
    let prettier = builtin(".prettierignore");
    let npm = builtin(".npmignore");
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

#[test]
fn npm_multi_segment_negation_preserves_directory_exclusions() {
    let file = builtin(".npmignore")
        .compile(
            Path::new(""),
            b"secrets/\nnode_modules/\ndist/\n!dist/README.md\n!**/public.md\n",
        )
        .unwrap();
    // Excluded directories with later partial negations return Descend (not Include).
    assert!(matches!(
        file.decision(Path::new("dist"), true).unwrap(),
        Decision::Descend(_)
    ));
    assert!(matches!(
        file.decision(Path::new("secrets"), true).unwrap(),
        Decision::Descend(_)
    ));
    // Unmatched children inside excluded directories stay excluded.
    assert!(matches!(
        file.decision(Path::new("dist/secret.js"), false).unwrap(),
        Decision::Exclude(_)
    ));
    assert!(matches!(
        file.decision(Path::new("secrets/private.key"), false)
            .unwrap(),
        Decision::Exclude(_)
    ));
    assert!(matches!(
        file.decision(Path::new("node_modules/pkg/index.js"), false)
            .unwrap(),
        Decision::Exclude(_)
    ));
    // Explicitly re-included files are allowed.
    assert!(matches!(
        file.decision(Path::new("dist/README.md"), false).unwrap(),
        Decision::Include
    ));
    assert!(matches!(
        file.decision(Path::new("secrets/public.md"), false)
            .unwrap(),
        Decision::Include
    ));

    // Re-including an entire subdirectory un-ignores its descendants unless excluded later.
    let sub = builtin(".npmignore")
        .compile(Path::new(""), b"dist/\n!dist/keep/\n*.log\n")
        .unwrap();
    assert!(matches!(
        sub.decision(Path::new("dist"), true).unwrap(),
        Decision::Descend(_)
    ));
    assert!(matches!(
        sub.decision(Path::new("dist/other.js"), false).unwrap(),
        Decision::Exclude(_)
    ));
    assert!(matches!(
        sub.decision(Path::new("dist/keep"), true).unwrap(),
        Decision::Include
    ));
    assert!(matches!(
        sub.decision(Path::new("dist/keep/app.js"), false).unwrap(),
        Decision::None
    ));
    assert!(matches!(
        sub.decision(Path::new("dist/keep/debug.log"), false)
            .unwrap(),
        Decision::Exclude(_)
    ));

    // Fallback matcher (extglob lookaround) behaves identically.
    let fb = builtin(".npmignore")
        .compile(Path::new(""), b"dist/\n!dist/!(secret).md\n")
        .unwrap();
    assert!(matches!(
        fb.decision(Path::new("dist"), true).unwrap(),
        Decision::Descend(_)
    ));
    assert!(matches!(
        fb.decision(Path::new("dist/secret.md"), false).unwrap(),
        Decision::Exclude(_)
    ));
    assert!(matches!(
        fb.decision(Path::new("dist/other.js"), false).unwrap(),
        Decision::Exclude(_)
    ));
    assert!(matches!(
        fb.decision(Path::new("dist/readme.md"), false).unwrap(),
        Decision::Include
    ));
}

#[test]
fn eslint_exclusions_stay_isolated_from_ripgrep_precedence() {
    let eslint = builtin(".eslintignore");
    let git = builtin(".gitignore");
    let ignore = builtin(".ignore");
    let rg = builtin(".rgignore");

    // A child .gitignore / .ignore / .rgignore negation must NOT cancel a parent .eslintignore.
    let root = make_layer(
        super::Layer::default(),
        vec![eslint.compile(Path::new(""), b"*.pem\n").unwrap()],
    );
    let child = make_layer(
        root,
        vec![
            git.compile(Path::new("vendor"), b"!test.pem\n").unwrap(),
            ignore.compile(Path::new("vendor"), b"!test.pem\n").unwrap(),
            rg.compile(Path::new("vendor"), b"!test.pem\n").unwrap(),
        ],
    );
    let block = child
        .reason(Path::new("vendor/test.pem"), false, 0)
        .unwrap()
        .expect(".eslintignore exclusion must survive ripgrep/git negations");
    assert!(!block.descend);

    // Same-directory .eslintignore negation must NOT cancel .gitignore exclusion.
    let same = make_layer(
        super::Layer::default(),
        vec![
            git.compile(Path::new(""), b"*.key\n").unwrap(),
            eslint.compile(Path::new(""), b"!keep.key\n").unwrap(),
        ],
    );
    let block = same
        .reason(Path::new("keep.key"), false, 0)
        .unwrap()
        .expect(".gitignore exclusion must survive .eslintignore negation");
    assert!(!block.descend);
}

#[test]
fn docker_and_prettier_positive_char_classes_never_cross_slashes_and_descend_respects_boundaries() {
    // Positive character classes like `[.-0]` and `[[:punct:]]` must never match `/`.
    check(
        ".dockerignore",
        "a[.-0]b\na[[:punct:]]c\n",
        &["a.b", "a0b", "a-c"],
        &["a/b", "a/c", "a/b/nested"],
    );
    check(
        ".prettierignore",
        "a[.-0]b\na[[:punct:]]c\n",
        &["a.b", "a0b", "a-c"],
        &["a/b", "a/c"],
    );
    // `.dockerignore` negation descent must check path-segment boundaries.
    let f1 = builtin(".dockerignore")
        .compile(Path::new(""), b"*\n!foobar/keep.txt\n")
        .unwrap();
    assert!(matches!(
        f1.decision(Path::new("foo"), true).unwrap(),
        Decision::Exclude(_)
    ));
    assert!(matches!(
        f1.decision(Path::new("foobar"), true).unwrap(),
        Decision::Descend(_)
    ));
    let f2 = builtin(".dockerignore")
        .compile(Path::new(""), b"*\n!foo\n")
        .unwrap();
    assert!(matches!(
        f2.decision(Path::new("foobar"), true).unwrap(),
        Decision::Exclude(_)
    ));
    assert!(matches!(
        f2.decision(Path::new("foobar/sub"), true).unwrap(),
        Decision::Exclude(_)
    ));
}

#[test]
fn npm_nested_negative_extglobs_and_char_class_hyphens() {
    // Nested negative extglobs and trailing wildcards after `!(...)`.
    check(
        ".npmignore",
        "@(foo|!(bar)).js\n",
        &["foo.js", "baz.js", "a.js"],
        &["bar.js"],
    );
    check(
        ".npmignore",
        "src/!(a|!(b)).js\n",
        &["src/b.js"],
        &["src/a.js", "src/c.js"],
    );
    check(
        ".npmignore",
        "src/!(test)foo.js\n",
        &["src/appfoo.js", "src/foo.js", "src/test2foo.js"],
        &["src/testfoo.js"],
    );
    check(".npmignore", "src/!(*)\n", &[], &["src/a.js", "src/foo"]);

    // Hyphen edge cases inside character classes must not hijack regex set-difference (`--`)
    // or fail compilation when adjacent to POSIX classes.
    for file in [".npmignore", ".prettierignore", ".dockerignore"] {
        check(file, "[a-z--b]\n", &["b", "-", "a", "z"], &["~"]);
        check(
            file,
            "[a--]\n[a-[:digit:]]\n[[:digit:]-z]\n",
            &["-", "a", "0", "z"],
            &["_", "~"],
        );
    }
}

#[test]
fn npm_deeply_nested_extglob_is_polynomial_and_depth_bounded() {
    // 6-level nested negative extglob against a 100-char name would take
    // exponential time without shared span memoization.
    let long_name = "a".repeat(100);
    let nested = "!(a|!(a|!(a|!(a|!(a|!(a))))))\n";
    let start = std::time::Instant::now();
    check(".npmignore", nested, &[], &[long_name.as_str()]);
    assert!(
        start.elapsed() < std::time::Duration::from_secs(2),
        "nested extglob took too long: {:?}",
        start.elapsed()
    );
    // Nesting deeper than 8 must be rejected cleanly at compile time.
    let too_deep = "!(a|!(a|!(a|!(a|!(a|!(a|!(a|!(a|!(a|!(a))))))))))";
    assert!(super::javascript::Extglob::compile(too_deep).is_err());
}

#[test]
fn npm_basename_negation_descends_into_excluded_directories() {
    check(
        ".npmignore",
        "*\n!*.md\n!keep.txt\n",
        &["sub/other.js", "a/b/ignore.log"],
        &["sub/README.md", "a/b/keep.txt"],
    );
    // A later directory exclusion must still block earlier basename negations.
    check(
        ".npmignore",
        "*\n!*.md\nsecret/\n",
        &["secret/README.md", "sub/other.js"],
        &["sub/README.md"],
    );
}
