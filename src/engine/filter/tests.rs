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
