//! Stamp the desktop build and embed the application icon and VERSIONINFO on Windows.
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8(output.stdout).ok()?.trim_end().to_owned())
}

fn git_version() -> Option<String> {
    // A source archive may be unpacked inside an unrelated repository.
    if !Path::new(".git").exists() {
        return None;
    }
    // Linked worktrees have their own HEAD but share branch and tag refs.
    // Watch the directories too so adding or removing a tag invalidates the build.
    let dirs = git(&["rev-parse", "--git-dir", "--git-common-dir"])?;
    let mut dirs = dirs.lines();
    let worktree = dirs.next()?;
    let common = dirs.next()?;
    println!("cargo::rerun-if-changed={worktree}/HEAD");
    for name in ["refs/heads", "refs/tags", "packed-refs", "reftable"] {
        let path = Path::new(common).join(name);
        if path.exists() {
            println!("cargo::rerun-if-changed={}", path.display());
        }
    }

    if let Some(tags) = git(&[
        "tag",
        "--points-at",
        "HEAD",
        "--sort=-version:refname",
        "--no-column",
        "--color=never",
    ]) {
        let release = concat!("v", env!("CARGO_PKG_VERSION"));
        if let Some(tag) = tags
            .lines()
            .find(|&t| t == release)
            .or_else(|| tags.lines().next())
        {
            return Some(tag.to_owned());
        }
    }
    git(&["rev-parse", "--short=8", "HEAD"])
}

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=assets/shadowfilesync.png");
    let version = git_version().unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned());
    println!("cargo::rustc-env=SFS_BUILD_VERSION={version}");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let png = match fs::read(manifest_dir.join("assets/shadowfilesync.png")) {
        Ok(bytes) => bytes,
        Err(_) => return,
    };
    // Build a standard Vista+ PNG-compressed ICO container (256x256 = width/height byte 0).
    let ico_path = out.join("shadowfilesync.ico");
    let mut ico = Vec::with_capacity(22 + png.len());
    ico.extend_from_slice(&[0, 0, 1, 0, 1, 0]); // ICONDIR: reserved=0, type=1, count=1
    ico.extend_from_slice(&[0, 0, 0, 0, 1, 0, 32, 0]); // ICONDIRENTRY: 256x256, 32bpp
    ico.extend_from_slice(&(png.len() as u32).to_le_bytes());
    ico.extend_from_slice(&22u32.to_le_bytes());
    ico.extend_from_slice(&png);
    if fs::write(&ico_path, ico).is_err() {
        return;
    }
    let version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.2.6".into());
    let mut parts = version
        .split('.')
        .map(|s| s.parse::<u16>().unwrap_or(0))
        .chain(std::iter::repeat(0));
    let (v0, v1, v2, v3) = (
        parts.next().unwrap(),
        parts.next().unwrap(),
        parts.next().unwrap(),
        parts.next().unwrap(),
    );
    let rc_path = out.join("shadowfilesync.rc");
    let rc_content = format!(
        r#"1 ICON "{ico}"
1 VERSIONINFO
FILEVERSION {v0},{v1},{v2},{v3}
PRODUCTVERSION {v0},{v1},{v2},{v3}
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "FileDescription", "ShadowFileSync"
            VALUE "FileVersion", "{version}"
            VALUE "InternalName", "shadowfilesync"
            VALUE "OriginalFilename", "shadowfilesync.exe"
            VALUE "ProductName", "ShadowFileSync"
            VALUE "ProductVersion", "{version}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 1200
    END
END
"#,
        ico = ico_path.display().to_string().replace('\\', "\\\\")
    );
    if fs::write(&rc_path, rc_content).is_err() {
        return;
    }
    let res_path = out.join("shadowfilesync.res");
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let compiled = if target_env == "msvc" {
        Command::new("rc.exe")
            .args(["/nologo", "/fo"])
            .arg(&res_path)
            .arg(&rc_path)
            .status()
            .is_ok_and(|s| s.success())
    } else {
        let tool = if env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("aarch64") {
            "aarch64-w64-mingw32-windres"
        } else {
            "x86_64-w64-mingw32-windres"
        };
        Command::new(tool)
            .arg(&rc_path)
            .args(["-O", "coff", "-o"])
            .arg(&res_path)
            .status()
            .or_else(|_| {
                Command::new("windres")
                    .arg(&rc_path)
                    .args(["-O", "coff", "-o"])
                    .arg(&res_path)
                    .status()
            })
            .is_ok_and(|s| s.success())
    };
    if compiled {
        println!(
            "cargo::rustc-link-arg-bin=shadowfilesync={}",
            res_path.display()
        );
    }
}
