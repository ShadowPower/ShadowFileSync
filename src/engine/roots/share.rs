// A drive may point at a subdirectory of a share. Compare its UNC name
// with the other roots without rewriting user paths or history keys.
use super::*;
use std::path::Prefix;

use crate::storage::share::{connection, expanded, prefix};

pub(super) fn overlap(a: &Path, b: &Path) -> bool {
    if prefix(a) == prefix(b) {
        return false;
    }
    // canonicalize() returns verbatim paths. Ordinary absolute paths
    // may still be used for a missing destination on the same drive.
    if let (
        Some(Prefix::Disk(x) | Prefix::VerbatimDisk(x)),
        Some(Prefix::Disk(y) | Prefix::VerbatimDisk(y)),
    ) = (prefix(a), prefix(b))
        && x.eq_ignore_ascii_case(&y)
    {
        let (mut left, mut right) = (a.components(), b.components());
        left.nth(1);
        right.nth(1);
        return super::component_overlap(left.as_path(), right.as_path());
    }
    match (expanded(a, connection), expanded(b, connection)) {
        (Some(left), Some(right)) => super::component_overlap(&left, &right),
        _ => false,
    }
}

#[test]
fn mapped_subfolders_and_verbatim_unc_names_compare_by_component() {
    let lookup = |letter| match letter {
        b'Y' => Some(PathBuf::from(r"\\NAS\Team Share")),
        b'Z' => Some(PathBuf::from(r"\\NAS\Team Share\docs")),
        _ => None,
    };
    let expand = |s: &str| expanded(Path::new(s), lookup).unwrap();
    let source = expand(r"\\?\Z:\Photos");
    assert_eq!(source, Path::new(r"\\NAS\Team Share\docs\Photos"));
    for alias in [
        r"\\?\UNC\nas\Team Share\DOCS",
        r"Y:\docs\photos\backup",
        r"\\nas\Team Share\docs\photos",
    ] {
        assert!(super::component_overlap(&source, &expand(alias)));
    }
    for other in [
        r"Y:\docs\photos2",
        r"\\nas\other\docs",
        r"\\elsewhere\Team Share\docs",
    ] {
        assert!(!super::component_overlap(&source, &expand(other)));
    }
    assert!(expanded(Path::new(r"C:\docs"), lookup).is_none());
}

#[test]
fn verbatim_and_plain_drive_paths_protect_the_same_tree() {
    let root = Path::new(r"\\?\C:\Team");
    assert!(overlap(root, Path::new(r"C:\team\sub")));
    assert!(overlap(root, Path::new(r"C:\")));
    assert!(!overlap(root, Path::new(r"C:\Team2")));
}
