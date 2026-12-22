pub(crate) mod mask;
mod merge;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Hash, Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, clap::ValueEnum)]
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
            Stored::Name(s) => {
                <Self as clap::ValueEnum>::from_str(&s, false).map_err(serde::de::Error::custom)
            }
        }
    }
}

#[derive(
    Hash, Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum,
)]
#[serde(rename_all = "kebab-case")]
pub enum Compare {
    #[default]
    Time,
    Size,
    Content,
}

#[derive(
    Hash, Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum,
)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    #[default]
    TwoWay,
    Mirror,
    Reverse,
    Update,
    Custom,
    Changes,
}

#[derive(Hash, Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Left,
    Right,
    Review,
    #[default]
    Skip,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pair {
    #[serde(with = "folder_path")]
    pub left: String,
    #[serde(with = "folder_path")]
    pub right: String,
    #[serde(default)]
    pub local: Overrides,
}

mod folder_path {
    use crate::engine::remote::redact;
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(value: &str, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&redact(value))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        Ok(redact(&String::deserialize(d)?).into_owned())
    }
}
impl Pair {
    pub fn empty_side(&self) -> Option<usize> {
        match (self.left.trim().is_empty(), self.right.trim().is_empty()) {
            (true, false) => Some(0),
            (false, true) => Some(1),
            _ => None,
        }
    }
    pub fn swap_paths(&mut self) {
        std::mem::swap(&mut self.left, &mut self.right);
        std::mem::swap(&mut self.local.io.left, &mut self.local.io.right);
        self.local.io.device_workers.swap(0, 1);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Overrides {
    pub compare: Option<Compare>,
    #[serde(alias = "direct_links")]
    pub links: Option<LinkMode>,
    pub shift_minutes: Option<u32>,
    pub additional_shifts: Vec<u32>,
    pub changes: Option<ChangeRules>,
    pub mode: Option<Mode>,
    pub custom: Option<[Direction; 5]>,
    pub masks: Option<Masks>,
    // Each inherited include list must match independently after a merge.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extra_masks: Vec<Masks>,
    pub io: crate::storage::Tuning,
    pub protection: Option<Protection>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Masks {
    pub include: String,
    pub exclude: String,
    pub min: Option<u64>,
    pub max: Option<u64>,
    pub time: Option<Period>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Period {
    Today,
    Month,
    Year,
    Days(u32),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Migration {
    pub notes: String,
    pub warnings: Vec<String>,
    pub action_view: bool,
    pub masks: Option<Masks>,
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

pub const SCHEMA_VERSION: u32 = 1;

fn schema_version() -> u32 {
    SCHEMA_VERSION
}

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
    fn read<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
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

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum PathFormat {
    Item,
    #[default]
    Relative,
    Full,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum FileField {
    #[default]
    Name,
    Extension,
    Size,
    Date,
}

impl FileField {
    pub const DEFAULT_ORDER: [Self; 4] = [Self::Name, Self::Extension, Self::Size, Self::Date];
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct FileColumns {
    #[serde(with = "flex_array")]
    pub order: [FileField; 4],
    pub path: PathFormat,
    pub size: bool,
    pub date: bool,
    pub extension: bool,
    pub size_width: u16,
    pub date_width: u16,
    pub extension_width: u16,
}
impl Default for FileColumns {
    fn default() -> Self {
        Self {
            order: FileField::DEFAULT_ORDER,
            path: PathFormat::Relative,
            size: true,
            date: true,
            extension: false,
            size_width: 66,
            date_width: 101,
            extension_width: 58,
        }
    }
}
impl FileColumns {
    pub fn visible(self) -> impl Iterator<Item = FileField> {
        self.order.into_iter().filter(move |field| match field {
            FileField::Name => true,
            FileField::Extension => self.extension,
            FileField::Size => self.size,
            FileField::Date => self.date,
        })
    }

    pub fn fit(mut self, width: f32) -> Self {
        if !FileField::DEFAULT_ORDER
            .iter()
            .all(|f| self.order.contains(f))
        {
            self.order = FileField::DEFAULT_ORDER;
        }
        self.size_width = self.size_width.clamp(62, 140);
        self.date_width = self.date_width.clamp(101, 200);
        self.extension_width = self.extension_width.clamp(54, 140);
        let size = if self.size { self.size_width + 9 } else { 0 };
        let ext = if self.extension {
            self.extension_width + 9
        } else {
            0
        };
        self.date &= width >= (size + ext + self.date_width + 155) as f32;
        self.extension &= width >= (size + ext + 120) as f32;
        self
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum TreeSort {
    Name,
    Items,
    #[default]
    Size,
    Write,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TreePrefs {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub docked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub widths: Option<[u16; 3]>,
    pub sort: TreeSort,
    pub ascending: bool,
    pub hide_percent: bool,
}

/// Display settings have no effect on the comparison or write plan.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ViewPrefs {
    pub tree: TreePrefs,
    pub case_sensitive: bool,
    pub columns: [FileColumns; 2],
    pub hide_icons: bool,
    pub sort: usize,
    pub desc: bool,
    pub actions: Option<bool>,
    #[serde(with = "flex_array")]
    pub hidden: [bool; 15],
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct MetadataOptions {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub audit: bool,
    pub permissions: bool,
    pub xattrs: bool,
}

fn yes() -> bool {
    true
}
fn default_smtp_port() -> u16 {
    465
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum PostSyncPower {
    #[default]
    None,
    Sleep,
    Shutdown,
    Exit,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum BatchErrorDialog {
    #[default]
    Cancel,
    Show,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct BatchOptions {
    pub minimized: bool,
    pub auto_close: bool,
    pub error_dialog: BatchErrorDialog,
    pub post_action: PostSyncPower,
}
impl Default for BatchOptions {
    fn default() -> Self {
        Self {
            minimized: true,
            auto_close: true,
            error_dialog: BatchErrorDialog::Cancel,
            post_action: PostSyncPower::None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ConfirmPrefs {
    #[serde(default = "yes")]
    pub sync: bool,
    #[serde(default = "yes")]
    pub delete: bool,
    #[serde(default = "yes")]
    pub external: bool,
}
impl Default for ConfirmPrefs {
    fn default() -> Self {
        Self {
            sync: true,
            delete: true,
            external: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SmtpConfig {
    pub host: String,
    #[serde(default = "default_smtp_port")]
    pub port: u16,
    pub starttls: bool,
    pub user: String,
    pub from: String,
}
impl Default for SmtpConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 465,
            starttls: false,
            user: String::new(),
            from: String::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Job {
    #[serde(default = "schema_version")]
    pub schema_version: u32,
    pub log: LogOptions,
    pub view: ViewPrefs,
    #[serde(
        default,
        deserialize_with = "read_layouts",
        skip_serializing_if = "std::collections::BTreeMap::is_empty"
    )]
    pub column_layouts: std::collections::BTreeMap<u16, [FileColumns; 2]>,
    #[serde(
        default,
        deserialize_with = "read_layouts",
        skip_serializing_if = "std::collections::BTreeMap::is_empty"
    )]
    pub tree_layouts: std::collections::BTreeMap<u16, TreePrefs>,
    pub name: String,
    pub migration: Option<Migration>,
    // Native jobs can inherit FFS masks without changing timestamp or history semantics.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inherited_filter: Option<Masks>,
    pub pairs: Vec<Pair>,
    pub mode: Mode,
    pub compare: Compare,
    pub exact_content: bool,
    #[serde(alias = "direct_links")]
    pub links: LinkMode,
    pub allow_external_links: bool,
    pub tolerance: u32,
    pub shift_minutes: u32,
    pub additional_shifts: Vec<u32>,
    pub changes: ChangeRules,
    pub detect_moves: bool,
    pub read_ffs_history: bool,
    pub portable_history: bool,
    pub monitor: MonitorOptions,
    #[serde(deserialize_with = "Filters::read")]
    pub filters: Filters,
    #[serde(alias = "versions", deserialize_with = "read_protection")]
    pub protection: Protection,
    pub verify: bool,
    #[serde(default = "yes")]
    pub lock_directories: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub copy_locked: bool,
    pub background_priority: bool,
    pub metadata: MetadataOptions,
    pub continue_on_error: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub skip_conflicts: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stop_on_difference: bool,
    pub retry_count: u32,
    pub retry_delay: u32,
    #[serde(default)]
    pub batch: BatchOptions,
    // Only left, only right, newer left, newer right, undated differences.
    #[serde(with = "flex_array")]
    pub custom: [Direction; 5],
}
// StoredJob flattens Job. Serde buffers flattened JSON keys as strings,
// bypassing serde_json's numeric map-key conversion.
fn read_layouts<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    input: D,
) -> std::result::Result<std::collections::BTreeMap<u16, T>, D::Error> {
    let layouts = std::collections::BTreeMap::<String, T>::deserialize(input)?;
    layouts
        .into_iter()
        .map(|(key, columns)| {
            let scale = key.parse().map_err(serde::de::Error::custom)?;
            Ok((scale, columns))
        })
        .collect()
}

impl Job {
    pub(crate) fn validate_mask_layers(&self) -> Result<()> {
        self.global_filter()
            .into_iter()
            .chain(
                self.pairs
                    .iter()
                    .flat_map(|p| p.local.masks.iter().chain(&p.local.extra_masks)),
            )
            .try_for_each(Masks::validate_include)
    }
    pub fn global_filter(&self) -> Option<&Masks> {
        self.migration
            .as_ref()
            .and_then(|m| m.masks.as_ref())
            .or(self.inherited_filter.as_ref())
    }
    pub fn tree_at(&self, scale: u16) -> TreePrefs {
        let mut tree = self.view.tree;
        if let Some(layout) = self.tree_layouts.get(&scale) {
            tree.widths = layout.widths;
            tree.docked = layout.docked;
        }
        tree
    }
    pub fn save_tree(&mut self, scale: u16, prefs: TreePrefs) {
        self.view.tree.sort = prefs.sort;
        self.view.tree.ascending = prefs.ascending;
        self.view.tree.hide_percent = prefs.hide_percent;
        if scale == 100 {
            self.view.tree = prefs;
        }
        self.tree_layouts.insert(scale, prefs);
    }
    pub fn columns_at(&self, scale: u16) -> [FileColumns; 2] {
        self.column_layouts
            .get(&scale)
            .copied()
            .unwrap_or(self.view.columns)
    }
    pub fn save_columns(&mut self, scale: u16, columns: [FileColumns; 2]) {
        if scale == 100 {
            self.view.columns = columns;
        }
        self.column_layouts.insert(scale, columns);
    }
}
impl Default for Job {
    fn default() -> Self {
        use Direction::*;
        Self {
            schema_version: SCHEMA_VERSION,
            log: LogOptions::default(),
            view: ViewPrefs::default(),
            column_layouts: Default::default(),
            tree_layouts: Default::default(),
            name: crate::i18n::tr("默认任务").into(),
            migration: None,
            inherited_filter: None,
            pairs: vec![Pair::default()],
            mode: Mode::TwoWay,
            compare: Compare::Time,
            exact_content: false,
            links: LinkMode::Exclude,
            allow_external_links: false,
            tolerance: 0,
            shift_minutes: 0,
            additional_shifts: Vec::new(),
            changes: ChangeRules::default(),
            detect_moves: true,
            read_ffs_history: false,
            portable_history: false,
            monitor: MonitorOptions::default(),
            filters: Filters::default(),
            protection: Protection::default(),
            verify: false,
            lock_directories: true,
            copy_locked: false,
            background_priority: false,
            metadata: MetadataOptions::default(),
            continue_on_error: false,
            skip_conflicts: false,
            stop_on_difference: false,
            retry_count: 0,
            retry_delay: 5,
            batch: BatchOptions::default(),
            custom: [Right, Left, Right, Left, Skip],
        }
    }
}
impl Overrides {
    pub fn has_rules(&self) -> bool {
        self.compare.is_some()
            || self.links.is_some()
            || self.mode.is_some()
            || self.changes.is_some()
            || self.masks.is_some()
            || !self.extra_masks.is_empty()
            || self.shift_minutes.is_some()
            || !self.additional_shifts.is_empty()
            || self.custom.is_some()
            || self.protection.is_some()
    }
}
impl Job {
    pub fn protection_for(&self, idx: usize) -> &Protection {
        self.pairs[idx]
            .local
            .protection
            .as_ref()
            .unwrap_or(&self.protection)
    }
    pub fn any_permanent(&self) -> bool {
        (0..self.pairs.len()).any(|i| self.protection_for(i).deletion == Deletion::Permanent)
    }
    pub fn mode_for(&self, idx: usize) -> Mode {
        self.pairs[idx].local.mode.unwrap_or(self.mode)
    }
    pub fn links_for(&self, idx: usize) -> LinkMode {
        self.pairs[idx].local.links.unwrap_or(self.links)
    }
    pub fn compare_for(&self, idx: usize) -> Compare {
        self.pairs[idx].local.compare.unwrap_or(self.compare)
    }
    pub fn browse_only(&self) -> bool {
        !self.pairs.is_empty() && self.pairs.iter().all(|p| p.empty_side().is_some())
    }
    pub fn changes_for(&self, i: usize) -> Option<ChangeRules> {
        self.mode_for(i)
            .change_rules(self.pairs[i].local.changes.unwrap_or(self.changes))
    }
    pub fn tracks_history(&self) -> bool {
        (0..self.pairs.len()).any(|i| self.changes_for(i).is_some())
    }

    pub fn load(path: &Path) -> Result<Self> {
        if crate::migration::is_ffs(path) {
            return crate::migration::read(path);
        }
        let job: Self = serde_json::from_slice(&crate::safety::read_limited(
            path,
            crate::safety::MAX_CONFIG_BYTES,
        )?)?;
        ensure!(
            job.schema_version <= SCHEMA_VERSION,
            "任务配置版本 ({}) 高于当前程序支持的版本 ({SCHEMA_VERSION})，请升级程序",
            job.schema_version
        );
        ensure!(
            !job.pairs.is_empty() && !job.name.trim().is_empty(),
            "任务缺少名称或文件夹对"
        );
        Ok(job)
    }
}

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
pub struct Record {
    pub time: String,
    pub job: String,
    pub message: String,
    pub error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<RunResult>,
}
impl Record {
    pub fn outcome(&self) -> RunResult {
        self.result.unwrap_or(if self.error {
            RunResult::Error
        } else {
            RunResult::Success
        })
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CopyPreferences {
    #[serde(with = "folder_path")]
    pub destination: String,
    #[serde(with = "folder_path")]
    pub last_selected: String,
    pub relative: bool,
    pub overwrite: bool,
}
impl CopyPreferences {
    pub fn clear_paths(&mut self) {
        self.destination.clear();
        self.last_selected.clear();
    }
}

/// Most recently used local folder phrases. Separate from exported jobs.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct FolderHistory(pub [Vec<String>; 3]);

impl FolderHistory {
    pub fn remember(&mut self, kind: usize, phrase: &str) {
        if phrase.trim().is_empty()
            || crate::engine::remote::is_remote(phrase)
            || phrase.contains("://")
            || phrase.chars().any(char::is_control)
        {
            return;
        }
        let items = &mut self.0[kind];
        if items.first().is_some_and(|s| s == phrase) {
            return;
        }
        items.retain(|s| s != phrase);
        items.insert(0, phrase.to_owned());
        items.truncate(20);
    }

    pub fn merge(&mut self, history: &Self) {
        for (kind, paths) in history.0.iter().enumerate() {
            for path in paths.iter().rev() {
                self.remember(kind, path);
            }
        }
    }

    pub fn count(&self) -> usize {
        self.0.iter().map(Vec::len).sum()
    }
}

// Desktop-only metadata stays with a job when tasks are reordered or
// renamed, but never enters exports or the engine's comparison key.
#[derive(Clone, Serialize, Deserialize, Default)]
pub struct StoredJob {
    #[serde(flatten)]
    pub job: Job,
    #[serde(default)]
    pub info: TaskInfo,
}

#[derive(Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub enum RunResult {
    Success,
    Warning,
    Error,
    Stopped,
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Serialize, Deserialize, Default, Debug)]
#[serde(default)]
pub struct RunInfo {
    pub finished_ns: i64,
    pub time: i64,
    pub result: RunResult,
    pub items: Option<u64>,
    pub bytes: Option<u64>,
    pub millis: Option<u64>,
    pub errors: Option<u64>,
    pub warnings: Option<u64>,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum When {
    #[default]
    Completion,
    Success,
    Errors,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum MailCondition {
    #[default]
    Always,
    ErrorWarning,
    ErrorOnly,
}

#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct PostSync {
    pub mail_enabled: bool,
    pub recipient: String,
    pub mail_when: MailCondition,
    pub enabled: bool,
    pub command: String,
    pub when: When,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct TaskInfo {
    pub post: PostSync,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<PathBuf>,
    pub color: Option<u32>,
    pub last: Option<RunInfo>,
    pub overdue_days: u32,
}
impl Default for TaskInfo {
    fn default() -> Self {
        Self {
            post: Default::default(),
            color: None,
            report: None,
            last: None,
            overdue_days: 7,
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
pub enum TaskSort {
    #[default]
    Added,
    Name,
    Recent,
    Oldest,
    Attention,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorMode {
    System,
    Light,
    Dark,
}

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
pub struct WindowLayout {
    pub positions: std::collections::BTreeMap<u16, [i32; 2]>,
    pub sizes: std::collections::BTreeMap<u16, [u32; 2]>,
    pub scale: u16,
    pub maximized: bool,
}
impl WindowLayout {
    pub fn size(&self, scale: u16) -> [u32; 2] {
        let [w, h] = self
            .sizes
            .get(&scale)
            .or_else(|| self.sizes.get(&self.scale))
            .copied()
            .unwrap_or([1240, 790]);
        [w.clamp(960, 8192), h.clamp(620, 8192)]
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    #[serde(default = "schema_version")]
    pub schema_version: u32,
    #[serde(with = "flex_array")]
    pub sounds: [String; 3],
    pub window: WindowLayout,
    pub task_sort: TaskSort,
    pub external_apps: Vec<(String, String)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_diff_app: Option<usize>,
    pub confirm: ConfirmPrefs,
    pub smtp: SmtpConfig,
    pub folders: FolderHistory,
    pub copy_to: CopyPreferences,
    pub default_filter: Option<Masks>,
    pub disable_history: bool,
    pub recompare_after_sync: bool,
    pub jobs: Vec<StoredJob>,
    pub selected: usize,
    pub dark: bool,
    pub follow_system: bool,
    pub language: crate::i18n::Language,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub shortcuts: std::collections::BTreeMap<String, String>,
    pub records: Vec<Record>,
}
impl Default for Settings {
    fn default() -> Self {
        Settings {
            schema_version: SCHEMA_VERSION,
            sounds: Default::default(),
            window: Default::default(),
            folders: FolderHistory::default(),
            copy_to: Default::default(),
            default_filter: None,
            disable_history: false,
            recompare_after_sync: true,
            task_sort: TaskSort::default(),
            external_apps: Vec::new(),
            default_diff_app: None,
            confirm: ConfirmPrefs::default(),
            smtp: SmtpConfig::default(),
            jobs: vec![StoredJob::default()],
            selected: 0,
            dark: false,
            follow_system: false,
            language: crate::i18n::Language::default(),
            shortcuts: Default::default(),
            records: Vec::new(),
        }
    }
}
impl Settings {
    pub fn new_job(&self) -> Job {
        let mut job = Job::default();
        if let Some(filter) = &self.default_filter {
            job.filters.groups.fill(false);
            job.inherited_filter = Some(filter.clone());
        }
        job
    }
    pub fn color_mode(&self) -> ColorMode {
        if self.follow_system {
            ColorMode::System
        } else if self.dark {
            ColorMode::Dark
        } else {
            ColorMode::Light
        }
    }
    pub fn load(path: &Path) -> Result<Self> {
        if !path.try_exists()? {
            return Ok(Self::default());
        }
        let saved: Self = serde_json::from_slice(&crate::safety::read_limited(
            path,
            crate::safety::MAX_CONFIG_BYTES,
        )?)?;
        ensure!(
            saved.schema_version <= SCHEMA_VERSION,
            "配置文件版本 ({}) 高于当前程序支持的版本 ({SCHEMA_VERSION})，请升级程序",
            saved.schema_version
        );
        ensure!(
            saved.selected < saved.jobs.len().max(1)
                && saved.jobs.iter().all(|j| !j.job.pairs.is_empty()),
            "任务配置无效"
        );
        Ok(saved)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let _guard = crate::lock::Exclusive::open(&path.with_extension("lock"))
            .context("无法锁定配置文件，请检查权限或稍后重试")?;
        write_json_limited(path, self, crate::safety::MAX_CONFIG_BYTES)
    }
}

pub fn data_dir() -> Result<PathBuf> {
    // ProjectDirs uses known folders on Windows and Application Support on
    // macOS. XDG_DATA_HOME cannot isolate portable profiles on those hosts.
    if let Some(path) = std::env::var_os("SFS_DATA_DIR") {
        let path = PathBuf::from(path);
        ensure!(path.is_absolute(), "SFS_DATA_DIR 必须是绝对路径");
        return Ok(path);
    }
    let dirs = directories::ProjectDirs::from("io", "ShadowFileSync", "ShadowFileSync")
        .context("无法确定用户数据目录")?;
    Ok(dirs.data_local_dir().to_owned())
}

pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    persist_json(path, value, u64::MAX)?;
    crate::safety::sync_parent_dir_checked(path)
}

pub fn write_json_limited(path: &Path, value: &impl Serialize, limit: u64) -> Result<()> {
    persist_json(path, value, limit)?;
    crate::safety::sync_parent_dir(path);
    Ok(())
}

fn persist_json(path: &Path, value: &impl Serialize, limit: u64) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    {
        let mut out = std::io::BufWriter::new(tmp.as_file_mut());
        serde_json::to_writer(&mut out, value)?;
        out.flush()?;
    }
    if limit != u64::MAX {
        ensure!(
            tmp.as_file().metadata()?.len() <= limit,
            "文件超过大小上限（{limit} 字节），未覆盖原文件：{}",
            path.display()
        );
    }
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

#[derive(
    Hash, Clone, Copy, Default, Debug, Serialize, Deserialize, PartialEq, Eq, clap::ValueEnum,
)]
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

#[derive(
    Hash, Clone, Copy, Default, Debug, Serialize, Deserialize, PartialEq, Eq, clap::ValueEnum,
)]
#[serde(rename_all = "kebab-case")]
pub enum Style {
    #[default]
    Folder,
    File,
    Replace,
}
#[derive(Hash, Clone, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Protection {
    pub workers: u8,
    pub deletion: Deletion,
    #[serde(with = "folder_path")]
    pub folder: String,
    pub style: Style,
    pub days: u32,
    pub min_count: u32,
    pub max_count: u32,
}
impl Protection {
    pub fn validate(&self) -> Result<()> {
        if self.deletion == Deletion::Versions {
            if crate::engine::remote::is_remote(&self.folder) {
                ensure!(
                    crate::engine::remote::redact(&self.folder) == self.folder,
                    "版本目录地址不能包含密码"
                );
                crate::engine::remote::Address::parse(&self.folder)?;
            }
            ensure!(
                self.folder.is_empty()
                    || crate::engine::remote::is_remote(&self.folder)
                    || Path::new(&self.folder).is_absolute()
                    || self.folder.starts_with(['~', '%', '[']),
                "请指定绝对路径作为版本目录"
            );
            ensure!(
                self.style == Style::Replace
                    || self.max_count == 0
                    || self.min_count <= self.max_count,
                "保留版本数下限不能超过上限"
            );
        }
        Ok(())
    }
}

fn read_protection<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Protection, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Format {
        Legacy(bool),
        Current(Protection),
    }
    Ok(match Format::deserialize(d)? {
        Format::Legacy(false) => Protection {
            deletion: Deletion::Permanent,
            ..Default::default()
        },
        Format::Legacy(true) => Protection {
            deletion: Deletion::Versions,
            ..Default::default()
        },
        Format::Current(v) => v,
    })
}

/// Rows correspond to sides. Columns correspond to create, modify and delete.
#[derive(Hash, Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChangeRules(pub [[Direction; 3]; 2]);
impl Default for ChangeRules {
    fn default() -> Self {
        Self([[Direction::Right; 3], [Direction::Left; 3]])
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct MonitorOptions {
    pub delay: u32,
    pub directories: Vec<String>,
}
impl Default for MonitorOptions {
    fn default() -> Self {
        Self {
            delay: 5,
            directories: Vec::new(),
        }
    }
}

impl Mode {
    pub fn change_rules(self, rules: ChangeRules) -> Option<ChangeRules> {
        use Direction::*;
        match self {
            Mode::TwoWay => Some(ChangeRules::default()),
            Mode::Update => Some(ChangeRules([[Right, Right, Skip], [Skip; 3]])),
            Mode::Changes => Some(rules),
            _ => None,
        }
    }
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    #[default]
    Json,
    Html,
    Text,
}

#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LogOptions {
    pub enabled: bool,
    pub folder: String,
    pub format: LogFormat,
    pub keep_days: u32,
}

#[test]
fn legacy_settings_recompare_by_default_and_remember_opt_out() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tasks.json");
    std::fs::write(&path, "{}").unwrap();
    let mut settings = Settings::load(&path).unwrap();
    assert!(settings.recompare_after_sync);
    settings.recompare_after_sync = false;
    settings.save(&path).unwrap();
    assert!(!Settings::load(&path).unwrap().recompare_after_sync);
}

#[test]
fn stored_job_reloads_per_scale_layouts() {
    let mut settings = Settings::default();
    let job = &mut settings.jobs[0].job;
    let mut cols = job.view.columns;
    cols[0].size_width = 90;
    job.save_columns(100, cols);
    cols[0].size_width = 130;
    job.save_columns(150, cols);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("tasks.json");
    write_json(&file, &settings).unwrap();
    let saved = Settings::load(&file).unwrap();
    assert_eq!(saved.jobs[0].job.columns_at(100)[0].size_width, 90);
    assert_eq!(saved.jobs[0].job.columns_at(150)[0].size_width, 130);
}

#[test]
fn oversized_settings_do_not_replace_readable_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tasks.json");
    let mut settings = Settings::default();
    settings.save(&path).unwrap();
    let before = fs::read(&path).unwrap();
    settings.jobs[0].job.name = "a".repeat(crate::safety::MAX_CONFIG_BYTES as usize);
    assert!(settings.save(&path).is_err());
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn overrides_has_rules_includes_additional_shifts() {
    let mut ov = Overrides::default();
    assert!(!ov.has_rules());
    ov.additional_shifts.push(60);
    assert!(ov.has_rules());
}

#[test]
fn new_jobs_recycle_and_explicit_versions_survive_loading() {
    assert_eq!(
        Settings::default().new_job().protection.deletion,
        Deletion::Recycle
    );
    for (raw, expected) in [
        (r#"{}"#, Deletion::Recycle),
        (r#"{"protection":{}}"#, Deletion::Recycle),
        (r#"{"versions":true}"#, Deletion::Versions),
        (r#"{"versions":false}"#, Deletion::Permanent),
        (
            r#"{"protection":{"deletion":"versions"}}"#,
            Deletion::Versions,
        ),
    ] {
        let job: Job = serde_json::from_str(raw).unwrap();
        assert_eq!(job.protection.deletion, expected);
        let saved = serde_json::to_string(&job).unwrap();
        assert_eq!(
            serde_json::from_str::<Job>(&saved)
                .unwrap()
                .protection
                .deletion,
            expected
        );
    }
}
