//! Shared sync model types exchanged over the ShadowFileSync v2 protocol.
//! Re-exported by the desktop application so all existing CLI/UI/engine code keeps identical types.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

#[derive(Hash, Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "kebab-case")]
pub enum LinkMode {
    #[default]
    Exclude,
    Direct,
    Follow,
}

impl From<bool> for LinkMode {
    fn from(direct: bool) -> Self {
        if direct { Self::Direct } else { Self::Exclude }
    }
}

// JSON jobs before Follow stored a boolean at both job and pair level.
impl<'de> Deserialize<'de> for LinkMode {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Stored {
            Legacy(bool),
            Name(String),
        }
        match Stored::deserialize(d)? {
            Stored::Legacy(v) => Ok(v.into()),
            Stored::Name(s) => match s.as_str() {
                "exclude" => Ok(Self::Exclude),
                "direct" => Ok(Self::Direct),
                "follow" => Ok(Self::Follow),
                other => Err(serde::de::Error::custom(format!(
                    "invalid LinkMode: {other}"
                ))),
            },
        }
    }
}

#[derive(Hash, Clone, Copy, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "kebab-case")]
pub enum Deletion {
    Versions,
    #[default]
    Recycle,
    Permanent,
}

impl Deletion {
    pub fn label(self) -> &'static str {
        match self {
            Self::Versions => "保留历史版本",
            Self::Recycle => "移到系统回收站",
            Self::Permanent => "永久删除",
        }
    }
}

#[derive(Hash, Clone, Copy, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "kebab-case")]
pub enum Style {
    #[default]
    Folder,
    File,
    Replace,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "lowercase")]
pub enum Medium {
    #[default]
    Auto,
    Hdd,
    Ssd,
    Nvme,
    Network,
    Ram,
}

impl Medium {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "未识别",
            Self::Hdd => "HDD",
            Self::Ssd => "SSD",
            Self::Nvme => "NVMe",
            Self::Network => "网络",
            Self::Ram => "内存盘",
        }
    }
}

pub const GROUPS: [(&str, &str, &str); 7] = [
    (
        "系统临时文件",
        ".DS_Store、._*、Thumbs.db、回收站",
        ".DS_Store\n._*\n.Trashes/\n.Spotlight-V100/\n.fseventsd/\n.TemporaryItems/\n.DocumentRevisions-V100/\n.AppleDouble/\n.AppleDB/\n.AppleDesktop/\nThumbs.db\nehthumbs.db\nehthumbs_vista.db\ndesktop.ini\n$RECYCLE.BIN/\nRECYCLER/\nSystem Volume Information/\npagefile.sys\nhiberfil.sys\nswapfile.sys\n.Trash-*/\nlost+found/\n@eaDir/\n\\#recycle/\n.@__thumb/\n~$*\n.~lock.*#\n*.swp\n*.swo\n*.swn",
    ),
    (
        "应用缓存",
        ".cache、Cache、GPUCache、Code Cache",
        ".cache/\nCache/\nGPUCache/\nCode Cache/\n.cache-loader/\n.npm/\n.yarn/cache/\n.parcel-cache/",
    ),
    (
        "Web 与 Node.js",
        "node_modules、.next、.nuxt、.vite",
        "node_modules/\n.next/\n.nuxt/\n.vite/\n.turbo/\n.pnpm-store/\n.svelte-kit/",
    ),
    (
        "Python 环境",
        "__pycache__、.venv、.pytest_cache",
        "__pycache__/\n*.py[co]\n.venv/\n.tox/\n.pytest_cache/\n.mypy_cache/\n.ruff_cache/\n.ipynb_checkpoints/",
    ),
    (
        "编译输出",
        "target、build、dist、.gradle、obj",
        "target/\nbuild/\ndist/\n.gradle/\nobj/\nDerivedData/\ncmake-build-*/\n.dart_tool/",
    ),
    (
        "版本控制",
        ".git、.svn、.hg、.bzr",
        ".git\n.svn/\n.hg/\n.bzr/",
    ),
    (
        "编辑器配置",
        ".idea、.vscode、.vs、.settings",
        ".idea/\n.vscode/\n.vs/\n.settings/",
    ),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IgnoreFormat {
    Git,
    Ignore,
    Ripgrep,
    Docker,
    Npm,
    Prettier,
    Eslint,
}

// Positions are persisted in the task's ignores array. Append new formats.
pub const IGNORE_FILES: [(&str, IgnoreFormat); 7] = [
    (".gitignore", IgnoreFormat::Git),
    (".ignore", IgnoreFormat::Ignore),
    (".dockerignore", IgnoreFormat::Docker),
    (".npmignore", IgnoreFormat::Npm),
    (".prettierignore", IgnoreFormat::Prettier),
    (".rgignore", IgnoreFormat::Ripgrep),
    (".eslintignore", IgnoreFormat::Eslint),
];

/// Length-tolerant array serde so adding or removing fixed slots never breaks
/// deserialization of saved configs.
mod flex_array {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<T: Serialize, const N: usize, S: Serializer>(
        value: &[T; N],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.as_slice().serialize(serializer)
    }

    pub fn deserialize<'de, T: Deserialize<'de> + Default, const N: usize, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<[T; N], D::Error> {
        let mut items = Vec::<T>::deserialize(deserializer)?.into_iter();
        Ok(std::array::from_fn(|_| items.next().unwrap_or_default()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Filters {
    #[serde(with = "flex_array")]
    pub groups: [bool; GROUPS.len()],
    #[serde(with = "flex_array")]
    pub ignores: [bool; IGNORE_FILES.len()],
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cache_tag: bool,
    // Unresolved entries from older tasks are kept until explicitly removed.
    #[serde(rename = "extra_names", skip_serializing_if = "String::is_empty")]
    pub legacy_ignores: String,
    pub exclude: String,
    pub include: String,
    pub min_kb: u64,
    pub max_kb: u64,
    pub days: u32,
}

impl Default for Filters {
    fn default() -> Self {
        Self {
            groups: [true, true, false, false, false, false, false],
            ignores: [false; IGNORE_FILES.len()],
            cache_tag: false,
            legacy_ignores: String::new(),
            exclude: String::new(),
            include: String::new(),
            min_kb: 0,
            max_kb: 0,
            days: 0,
        }
    }
}

impl Filters {
    pub fn read<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut filters = Self::deserialize(d)?;
        let legacy = std::mem::take(&mut filters.legacy_ignores);
        for value in legacy.split_whitespace() {
            if value == "CACHEDIR.TAG" {
                filters.cache_tag = true;
                continue;
            }
            let (prefix, name) = value
                .split_once(':')
                .map_or((None, value), |(p, n)| (Some(p), n));
            if let Some(i) = IGNORE_FILES.iter().position(|&(file, format)| {
                name == file
                    && prefix.is_none_or(|p| {
                        p == match format {
                            IgnoreFormat::Git => "git",
                            IgnoreFormat::Ignore => "ignore",
                            IgnoreFormat::Ripgrep => "rg",
                            IgnoreFormat::Docker => "docker",
                            IgnoreFormat::Npm => "npm",
                            IgnoreFormat::Prettier | IgnoreFormat::Eslint => "prettier",
                        }
                    })
            }) {
                filters.ignores[i] = true;
            } else {
                if !filters.legacy_ignores.is_empty() {
                    filters.legacy_ignores.push(' ');
                }
                filters.legacy_ignores.push_str(value);
            }
        }
        Ok(filters)
    }

    pub fn count(&self) -> usize {
        self.groups
            .iter()
            .chain(&self.ignores)
            .filter(|&&x| x)
            .count()
            + usize::from(self.cache_tag)
            + self.legacy_ignores.split_whitespace().count()
            + [&self.exclude, &self.include]
                .iter()
                .filter(|v| !v.trim().is_empty())
                .count()
            + [self.min_kb, self.max_kb, self.days as u64]
                .iter()
                .filter(|&&v| v != 0)
                .count()
    }
}

/// Check whether `name` is a reserved Windows DOS device name (CON, PRN, AUX, NUL, COM1..9, LPT1..9),
/// including forms with an extension such as `NUL.txt` or `com1.log`.
fn is_windows_reserved_device(name: &str) -> bool {
    let bytes = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end_matches(' ')
        .as_bytes();
    if bytes.len() == 3 {
        bytes.eq_ignore_ascii_case(b"CON")
            || bytes.eq_ignore_ascii_case(b"PRN")
            || bytes.eq_ignore_ascii_case(b"AUX")
            || bytes.eq_ignore_ascii_case(b"NUL")
    } else if bytes.len() == 4 {
        let (prefix, last) = bytes.split_at(3);
        matches!(last[0], b'1'..=b'9')
            && (prefix.eq_ignore_ascii_case(b"COM") || prefix.eq_ignore_ascii_case(b"LPT"))
    } else {
        false
    }
}

/// Validate a single wire path leaf component (never empty, control chars, separators, or `.`/`..`).
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.chars().any(char::is_control)
        && !name.contains(['/', '\\'])
        && !matches!(name, "." | "..")
        && Path::new(name).file_name() == Some(std::ffi::OsStr::new(name))
        && (!cfg!(windows)
            || (!name.contains(':')
                && !name.ends_with([' ', '.'])
                && !is_windows_reserved_device(name)))
}

/// Case- and NFC/NFD-folding helper for OS path component comparisons without trimming whitespace.
pub fn fold_path_segment(s: &str) -> String {
    if s.is_ascii() {
        s.to_ascii_lowercase()
    } else {
        let mut out = String::with_capacity(s.len());
        let mut changed = false;
        for c in s.nfc() {
            for lower in c.to_lowercase() {
                changed |= lower != c;
                out.push(lower);
            }
        }
        if changed { out.nfc().collect() } else { out }
    }
}

/// FreeFileSync-compatible canonical name normalization (NFC + uppercase + post-uppercase NFC + trim)
/// matching desktop `engine::names::canonical` for cross-platform case/normalization alias checks.
pub fn canonical_name(s: &str) -> String {
    let trimmed = s.trim_matches(|c| matches!(c, ' ' | '\t'..='\r'));
    let s = match trimmed {
        "" | "." | ".." => s,
        name => name,
    };
    if s.is_ascii() {
        s.to_ascii_uppercase()
    } else {
        let mut out = String::with_capacity(s.len());
        let mut changed = false;
        for c in s.nfc() {
            for upper in c.to_uppercase() {
                changed |= upper != c;
                out.push(upper);
            }
        }
        if changed { out.nfc().collect() } else { out }
    }
}

/// Deterministic archive path under `.shadowfilesync/versions` shared by desktop & mobile peers.
pub fn remote_archive(rel: &Path, style: Style, stamp: &str) -> Result<PathBuf> {
    let base = Path::new(".shadowfilesync/versions");
    Ok(match style {
        Style::Folder => base.join(stamp).join(rel),
        Style::File => {
            let name = rel
                .file_name()
                .and_then(|n| n.to_str())
                .context("文件名无效")?;
            let ext = name.rfind('.').map_or("", |i| &name[i..]);
            let stamped = format!("{name} {stamp}{ext}");
            if stamped.len() > 255 {
                base.join(stamp).join(rel)
            } else {
                base.join(".shadowfilesync/files")
                    .join(rel.with_file_name(stamped))
            }
        }
        Style::Replace => base.join("latest").join(rel),
    })
}

pub fn replace_path(rel: &Path, scoped: bool) -> PathBuf {
    if scoped {
        PathBuf::from(format!("latest-{}", rel.components().count())).join(rel)
    } else {
        Path::new("latest").join(rel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_reserved_device_handles_multibyte_utf8_without_panicking() {
        for safe in [
            "1月.jpg",
            "2日.txt",
            "a中",
            "café.pdf",
            "éé.md",
            "😀.png",
            "COM0.txt",
            "LPT0",
        ] {
            assert!(!is_windows_reserved_device(safe), "should allow {safe}");
            assert!(valid_name(safe), "valid_name should accept {safe}");
        }
        for reserved in [
            "CON", "con.txt", "PRN ", "AUX.log", "NUL.md", "COM1", "com9.bin", "LPT4.dat",
        ] {
            assert!(
                is_windows_reserved_device(reserved),
                "should block {reserved}"
            );
        }
    }
}
