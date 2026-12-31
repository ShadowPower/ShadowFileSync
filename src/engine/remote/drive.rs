//! Google Drive v3. Resolve each path by parent ID, never by the first name
//! returned. Directory listings may span multiple pages, even when empty.
use super::*;
mod locations;
pub(in crate::engine) use locations::DrivePath;
use serde_json::json;
use std::collections::HashSet;
use ureq::http::HeaderValue;

// Like PathAccessLock in afs/gdrive.cpp, serialize just the destination
// lookup and mutation. Drive permits duplicate names, including folders.
// Different accounts can reach the same shared parent by different paths.
struct DestinationLock((String, String));
static BUSY: LazyLock<Mutex<HashSet<(String, String)>>> = LazyLock::new(Default::default);
static RELEASED: std::sync::Condvar = std::sync::Condvar::new();
impl DestinationLock {
    fn hold(parent: &str, name: &str) -> Self {
        let key = (parent.to_owned(), name.to_owned());
        let mut busy = BUSY.lock_ok();
        while busy.contains(&key) {
            busy = RELEASED.wait(busy).unwrap_or_else(|e| e.into_inner());
        }
        busy.insert(key.clone());
        Self(key)
    }
}
impl Drop for DestinationLock {
    fn drop(&mut self) {
        BUSY.lock_ok().remove(&self.0);
        RELEASED.notify_all();
    }
}

const API: &str = "https://www.googleapis.com/drive/v3";
const SHORTCUT: &str = "application/vnd.google-apps.shortcut";
// Keep file IDs across reconnects. A newly created namesake after a
// failed request is never ours to rename, recycle or permanently delete.
pub(super) struct Stage {
    id: String,
    document_version: Option<String>,
}
pub(super) type Stages = std::sync::Arc<Mutex<HashMap<String, Stage>>>;
fn lock_path(path: &str) -> bool {
    path.rsplit('/').next() == Some(lease::LOCK)
}

fn staged_path(path: &str) -> bool {
    if lock_path(path)
        || path
            .rsplit_once('/')
            .is_some_and(|(parent, _)| lock_path(parent))
    {
        return true;
    }
    path.rsplit('/')
        .next()
        .and_then(|name| name.strip_prefix(".shadow-"))
        .and_then(|s| s.strip_suffix(".sfs_tmp"))
        .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

// The read-only shortcut view must keep the path seen by the preview
// even when a pooled connection is discarded. Track directory components
// as well as aliases: a new parent would otherwise bypass the alias check.
#[derive(PartialEq, Eq)]
pub(super) struct Target {
    id: String,
    shortcut: Option<String>,
}
type FolderTargets = HashMap<String, Target>;
// Resource keys belong to this read-only view only. Never include them in
// link text, a path, a serialized stamp, or a request for a different ID.
#[derive(Default)]
pub(super) struct Followed {
    folders: HashMap<String, FolderTargets>,
    resources: HashMap<String, HeaderValue>,
}
pub(super) type Targets = std::sync::Arc<Mutex<Followed>>;
const RESOURCE_HEADER: &str = "X-Goog-Drive-Resource-Keys";

fn resource_value(id: &str, key: &str) -> Result<HeaderValue> {
    valid_id(id)?;
    ensure!(
        !key.is_empty()
            && key.len() <= 1024
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "Drive 资源密钥格式无效"
    );
    let mut value = HeaderValue::from_str(&format!("{id}/{key}"))?;
    value.set_sensitive(true);
    Ok(value)
}

impl Followed {
    fn remember(&mut self, id: &str, key: Option<&str>) -> Result<()> {
        let Some(key) = key else { return Ok(()) };
        let value = resource_value(id, key)?;
        if let Some(previous) = self.resources.get(id) {
            ensure!(*previous == value, "Drive 共享资源已改变，请重新比较");
        } else {
            self.resources.insert(id.to_owned(), value);
        }
        Ok(())
    }
}
const FOLDER: &str = "application/vnd.google-apps.folder";

pub(super) fn parse(input: &str) -> Result<Address> {
    let normalized = input.replace('\\', "/");
    let mut parts = normalized.trim_start_matches('/').split('|');
    let path = parts.next().unwrap();
    let (account, folder) = path.split_once('/').unwrap_or((path, ""));
    let (email, drive) = account.split_once(':').unwrap_or((account, ""));
    ensure!(
        email
            .split_once('@')
            .is_some_and(|(u, d)| !u.is_empty() && !d.is_empty() && !d.contains('@'))
            && !email.contains(' '),
        "请指定 Google 账号邮箱"
    );
    ensure!(
        !account.ends_with(':') && (drive.is_empty() || valid_name(drive)),
        "共享盘或星标文件夹名称无效"
    );
    let folder = folder.trim_end_matches('/');
    ensure!(
        folder.is_empty() || folder.split('/').all(valid_name),
        "Google Drive 路径无效"
    );
    let mut addr = Address {
        protocol: Protocol::Drive,
        tls: false,
        user: if drive.is_empty() {
            email.to_ascii_lowercase()
        } else {
            format!("{}:{drive}", email.to_ascii_lowercase())
        },
        folder: format!("/{folder}"),
        ..Default::default()
    };
    for option in parts {
        if option == "documents" {
            addr.documents = true;
            continue;
        }
        if option == "shortcuts" {
            addr.shortcuts = true;
            continue;
        }
        addr.timeout = option
            .strip_prefix("timeout=")
            .context("Google Drive 路径选项无效")?
            .parse()?;
        ensure!((1..=600).contains(&addr.timeout), "超时应为 1 至 600 秒");
    }
    Ok(addr)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Shortcut {
    target_id: String,
    target_resource_key: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    #[serde(default)]
    parents: Vec<String>,
    shortcut_details: Option<Shortcut>,
    resource_key: Option<String>,
    trashed: Option<bool>,
    id: String,
    name: String,
    mime_type: String,
    size: Option<String>,
    md5_checksum: Option<String>,
    version: Option<String>,
    modified_time: Option<DateTime<Utc>>,
}
impl Entry {
    fn stamp(&self, direct: bool, documents: bool) -> Result<Option<Stamp>> {
        if direct && self.mime_type == SHORTCUT {
            let target = &self
                .shortcut_details
                .as_ref()
                .context("Drive 快捷方式缺少目标")?
                .target_id;
            valid_id(target)?;
            ensure!(target != &self.id, "Drive 快捷方式不能指向自身");
            let mut stamp = remote_stamp(
                false,
                0,
                self.modified_time.context("Drive 快捷方式缺少时间")?.into(),
            );
            // Different shortcuts can refer to the same file. Compare the
            // link text across sides, but bind mutations to this alias.
            stamp.file_id = remote_fingerprint(&self.id);
            stamp.extra_mut().link = Some(links::Link::remote(target.clone()));
            return Ok(Some(stamp));
        }
        let dir = self.mime_type == FOLDER;
        // Workspace items do not support alt=media. Keep their exact kind
        // and allow only an explicit, same-account files.copy operation.
        let document = match self.mime_type.as_str() {
            "application/vnd.google-apps.document" => Some(DriveDocument::Document),
            "application/vnd.google-apps.spreadsheet" => Some(DriveDocument::Spreadsheet),
            "application/vnd.google-apps.presentation" => Some(DriveDocument::Presentation),
            "application/vnd.google-apps.drawing" => Some(DriveDocument::Drawing),
            "application/vnd.google-apps.form" => Some(DriveDocument::Form),
            mime if !dir && mime.starts_with("application/vnd.google-apps.") => return Ok(None),
            _ => None,
        };
        if document.is_some() && !documents {
            return Ok(None);
        }
        let size = if dir || document.is_some() && self.size.is_none() {
            0
        } else {
            let Some(raw_size) = self.size.as_ref() else {
                // Metadata-only placeholder files (no uploaded media blob) omit `size`
                // in Drive API v3; ignore them in listings rather than bricking the folder.
                return Ok(None);
            };
            raw_size.parse()?
        };
        let modified = if dir {
            SystemTime::UNIX_EPOCH
        } else {
            self.modified_time.context("Drive 文件缺少时间")?.into()
        };
        let mut stamp = remote_stamp(dir, size, modified);
        stamp.document = document;
        if document.is_some() {
            stamp.seconds_only = false;
            if let Some(version) = &self.version {
                stamp.extra_mut().drive_revision = Some(DriveRevision {
                    id: self.id.clone(),
                    version: version.parse().context("Drive 文档版本号无效")?,
                });
            }
        }
        stamp.file_id = remote_fingerprint(&self.id);
        Ok(Some(stamp))
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    files: Vec<Entry>,
    next_page_token: Option<String>,
    incomplete_search: bool,
}
#[derive(Deserialize)]
struct Id {
    id: String,
    version: Option<String>,
    #[serde(default)]
    parents: Vec<String>,
}
fn valid_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "Drive 返回无效 ID"
    );
    Ok(())
}

mod http;
pub(super) use http::bearer_header;
use http::{
    classify_response, read_json_limited, read_response, send_body_response, send_json_response,
};

pub(super) type FolderCache = std::sync::Arc<RwLock<HashMap<String, String>>>;

fn normalize_folder_key(path: &str) -> String {
    let trimmed = path.trim_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else {
        format!("/{trimmed}")
    }
}

fn is_lock_related(path: &str) -> bool {
    path.trim_matches('/')
        .split('/')
        .any(|part| part == lease::LOCK)
}

fn cacheable_folder(path: &str) -> bool {
    let trimmed = path.trim_matches('/');
    if trimmed.is_empty() {
        return false;
    }
    !trimmed.split('/').any(|part| {
        part == lease::LOCK
            || part
                .strip_prefix(".shadow-")
                .and_then(|s| s.strip_suffix(".sfs_tmp"))
                .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    })
}

fn is_not_found(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<ureq::Error>(),
        Some(ureq::Error::StatusCode(404))
    )
}

#[derive(Debug)]
pub(super) struct DriveDestinationExists;

impl std::fmt::Display for DriveDestinationExists {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Drive 目标已存在")
    }
}

impl std::error::Error for DriveDestinationExists {}

pub(super) fn make_agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        .max_idle_connections(16)
        .max_idle_connections_per_host(12)
        .timeout_resolve(Some(timeout))
        .timeout_connect(Some(timeout))
        .timeout_per_write(Some(timeout))
        .timeout_recv_response(Some(timeout))
        .timeout_per_read(Some(timeout))
        .max_redirects(0)
        .max_redirects_will_error(true)
        .build()
        .new_agent()
}

const RESUMABLE_THRESHOLD: u64 = 5 * 1024 * 1024;
const RESUMABLE_CHUNK: usize = 4 * 1024 * 1024;

// Drive requires a server offset before each subsequent PUT. Give large
// streams bigger ranges without multiplying the extra memory by the number
// of upload workers. A busy pool keeps the usual 4 MiB retry buffer.
struct UploadRange(usize);
static EXTRA_RANGES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(6);

impl UploadRange {
    fn reserve(size: u64) -> Self {
        let wanted = size
            .div_ceil(RESUMABLE_CHUNK as u64)
            .saturating_sub(1)
            .min(3) as usize;
        let mut available = EXTRA_RANGES.load(Relaxed);
        loop {
            let extra = wanted.min(available);
            if extra == 0 {
                return Self(0);
            }
            match EXTRA_RANGES.compare_exchange_weak(available, available - extra, Relaxed, Relaxed)
            {
                Ok(_) => return Self(extra),
                Err(current) => available = current,
            }
        }
    }
    fn bytes(&self) -> usize {
        (1 + self.0) * RESUMABLE_CHUNK
    }
}

impl Drop for UploadRange {
    fn drop(&mut self) {
        EXTRA_RANGES.fetch_add(self.0, Relaxed);
    }
}

pub(super) struct Drive {
    http: ureq::Agent,
    auth: HeaderValue,
    pub(super) root: String,
    pub(super) drive_id: Option<String>,
    api: String,
    pub(super) direct: bool,
    pub(super) documents: bool,
    pub(super) targets: Option<Targets>,
    pub(super) stages: Stages,
    pub(super) folders: FolderCache,
}
impl Drive {
    pub(super) fn auth(&self) -> &HeaderValue {
        &self.auth
    }
    pub(super) fn set_auth(&mut self, header: HeaderValue) {
        self.auth = header;
    }
    pub(super) fn connect(addr: &Address, token: String, timeout: Duration) -> Result<Self> {
        Self::connect_pooled(
            addr,
            bearer_header(&token)?,
            make_agent(timeout),
            None,
            Default::default(),
        )
    }
    pub(super) fn connect_pooled(
        addr: &Address,
        auth: HeaderValue,
        http: ureq::Agent,
        known_location: Option<&(String, Option<String>)>,
        folders: FolderCache,
    ) -> Result<Self> {
        let mut client = Self {
            http,
            auth,
            root: known_location
                .map(|(r, _)| r.clone())
                .unwrap_or_else(|| "root".into()),
            drive_id: known_location.and_then(|(_, d)| d.clone()),
            api: API.into(),
            direct: false,
            documents: false,
            targets: None,
            stages: Default::default(),
            folders,
        };
        if known_location.is_none() {
            client.authorize(&addr.user)?;
        }
        Ok(client)
    }
    fn cache_get(&self, path: &str) -> Option<String> {
        if self.targets.is_some() || !cacheable_folder(path) {
            return None;
        }
        let cache = self.folders.read_ok();
        if path.starts_with('/') && !path.ends_with('/') {
            cache.get(path).cloned()
        } else {
            cache.get(&normalize_folder_key(path)).cloned()
        }
    }
    fn cache_update_live(&self, entries: Vec<(String, String)>) {
        if self.targets.is_some() || entries.is_empty() {
            return;
        }
        let mut cache = self.folders.write_ok();
        for (k, v) in entries {
            if !cacheable_folder(&k) {
                continue;
            }
            let key = normalize_folder_key(&k);
            if cache.get(&key).is_some_and(|old| old != &v) {
                // Folder ID changed: evict all descendants cached under the old folder ID.
                cache.retain(|existing, _| {
                    existing != &key
                        && !existing
                            .strip_prefix(&key)
                            .is_some_and(|rest| rest.starts_with('/'))
                });
            }
            cache.insert(key, v);
        }
    }
    fn cache_insert(&self, path: &str, id: &str) {
        if self.targets.is_some() || !cacheable_folder(path) {
            return;
        }
        self.cache_update_live(vec![(path.to_owned(), id.to_owned())]);
    }
    fn cache_invalidate(&self, path: &str) {
        let trimmed = path.trim_matches('/');
        let mut cache = self.folders.write_ok();
        if cache.is_empty() {
            return;
        }
        if trimmed.is_empty() {
            cache.clear();
            return;
        }
        let key = format!("/{trimmed}");
        cache.retain(|k, _| {
            k != &key
                && !k
                    .strip_prefix(&key)
                    .is_some_and(|rest| rest.starts_with('/'))
        });
    }
    fn authorize(&mut self, account: &str) -> Result<()> {
        let (email, drive) = account.split_once(':').unwrap_or((account, ""));
        let req = self
            .http
            .get(format!("{}/about", self.api))
            .header("Authorization", self.auth.clone())
            .query("fields", "user(emailAddress)");
        let about: serde_json::Value = read_json_limited(read_response(req)?, 1024 * 1024)?;
        ensure!(
            about["user"]["emailAddress"]
                .as_str()
                .is_some_and(|v| v.eq_ignore_ascii_case(email)),
            "Google 授权账号与路径不符"
        );
        if drive.is_empty() {
            return Ok(());
        }
        let selected = self.location(drive)?;
        self.root = selected.id;
        self.drive_id = selected.drive_id;
        Ok(())
    }

    fn resource_header(&self, id: &str) -> Option<HeaderValue> {
        self.targets.as_ref()?.lock_ok().resources.get(id).cloned()
    }

    fn resource_get(
        &self,
        id: &str,
        url: String,
    ) -> ureq::RequestBuilder<ureq::typestate::WithoutBody> {
        let req = self
            .http
            .get(url)
            .header("Authorization", self.auth.clone());
        match self.resource_header(id) {
            Some(header) => req.header(RESOURCE_HEADER, header),
            None => req,
        }
    }

    fn children(
        &self,
        parent: &str,
        name: Option<&str>,
        p: Option<&Progress>,
    ) -> Result<Vec<Entry>> {
        let mut query = format!("'{parent}' in parents and trashed = false");
        if let Some(name) = name {
            query.push_str(&format!(
                " and name = '{}'",
                name.replace('\\', "\\\\").replace('\'', "\\'")
            ))
        }
        let mut token = None::<String>;
        let mut seen = HashSet::new();
        let mut names = name.is_none().then(HashSet::new);
        let mut files = Vec::new();
        loop {
            if let Some(p) = p {
                p.check()?;
            }
            let mut req = self
                .resource_get(parent, format!("{}/files", self.api))
                .query("q", &query)
                .query("pageSize", "1000")
                .query(
                    "fields",
                    "nextPageToken,incompleteSearch,files(id,name,parents,mimeType,size,md5Checksum,version,modifiedTime,resourceKey,shortcutDetails(targetId,targetResourceKey))",
                )
                .query("supportsAllDrives", "true")
                .query("includeItemsFromAllDrives", "true");
            // afs/gdrive.cpp::readFolderContent. A folder shortcut may
            // leave the source drive, including at any ancestor of parent.
            req = req.query("spaces", "drive");
            if self.targets.is_some() {
                req = req.query("corpora", "allDrives");
            } else if let Some(drive_id) = &self.drive_id {
                req = req.query("corpora", "drive").query("driveId", drive_id)
            }
            if let Some(t) = token {
                ensure!(
                    !t.is_empty() && seen.insert(t.clone()),
                    "Drive 分页无效或重复"
                );
                req = req.query("pageToken", t)
            }
            let page: Page = read_response(req)?
                .body_mut()
                .with_config()
                .limit(16 * 1024 * 1024)
                .read_json()?;
            ensure!(!page.incomplete_search, "Drive 搜索结果不完整");
            for item in page.files {
                valid_id(&item.id)?;
                ensure!(
                    valid_name(&item.name) && !item.name.contains('|'),
                    "Drive 文件名无法表示：{}",
                    item.name
                );
                if let Some(expected) = name {
                    ensure!(
                        expected == item.name && files.is_empty(),
                        "Drive 目录存在重名或名称不一致：{}",
                        item.name
                    );
                } else {
                    ensure!(
                        names.as_mut().unwrap().insert(item.name.clone()),
                        "Drive 目录存在重名或名称不一致：{}",
                        item.name
                    );
                }
                files.push(item)
            }
            token = page.next_page_token;
            if token.is_none() {
                if let Some(pins) = &self.targets
                    && let Some(known) = pins.lock_ok().folders.get(parent)
                {
                    let missing = match name {
                        Some(n) => known.contains_key(n) && files.is_empty(),
                        None => known.keys().any(|n| !names.as_ref().unwrap().contains(n)),
                    };
                    ensure!(!missing, "Drive 目录或快捷方式已消失，请重新比较");
                }
                return Ok(files);
            }
        }
    }
    fn pin_locked(guard: &mut Followed, parent: &str, item: &Entry) -> Result<Option<String>> {
        let target = if item.mime_type == SHORTCUT {
            let id = &item
                .shortcut_details
                .as_ref()
                .context("Drive 快捷方式缺少目标")?
                .target_id;
            valid_id(id)?;
            ensure!(id != parent && *id != item.id, "Drive 快捷方式形成循环");
            Some(id.clone())
        } else {
            None
        };
        let known = guard.folders.entry(parent.to_owned()).or_default();
        if let Some(previous) = known.get(&item.name) {
            ensure!(
                item.id == previous.id
                    && previous.shortcut == target
                    && (target.is_some() || item.mime_type == FOLDER),
                "Drive 目录或快捷方式目标已改变，请重新比较"
            );
        } else if target.is_some() || item.mime_type == FOLDER {
            known.insert(
                item.name.clone(),
                Target {
                    id: item.id.clone(),
                    shortcut: target.clone(),
                },
            );
        }
        guard.remember(&item.id, item.resource_key.as_deref())?;
        if let (Some(id), Some(details)) = (&target, &item.shortcut_details) {
            guard.remember(id, details.target_resource_key.as_deref())?;
        }
        Ok(target)
    }
    // As in afs/gdrive.cpp, targetMimeType may be stale. Fetch the
    // actual target and keep the alias name in the comparison tree.
    fn pin(&self, parent: &str, item: &Entry) -> Result<Option<String>> {
        let Some(pins) = &self.targets else {
            return Ok(None);
        };
        let mut guard = pins.lock_ok();
        Self::pin_locked(&mut guard, parent, item)
    }
    fn resolve(&self, parent: &str, item: Entry) -> Result<Entry> {
        let Some(target) = self.pin(parent, &item)? else {
            return Ok(item);
        };
        let mut actual = self.shortcut_target(&target, false)?;
        actual.name = item.name;
        Ok(actual)
    }
    fn shortcut_target(&self, target: &str, scanning: bool) -> Result<Entry> {
        valid_id(target)?;
        let missing = || {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Drive 快捷方式目标不可访问或已删除",
            )
        };
        let request = self
            .resource_get(target, format!("{}/files/{}", self.api, target))
            .query("supportsAllDrives", "true")
            .query(
                "fields",
                "id,name,mimeType,size,md5Checksum,version,modifiedTime,trashed",
            );
        let actual: Entry = read_response(request)
            .map_err(|err| match err.downcast_ref::<ureq::Error>() {
                Some(ureq::Error::StatusCode(404)) if scanning => anyhow::Error::from(missing()),
                _ => err,
            })?
            .body_mut()
            .with_config()
            .limit(1024 * 1024)
            .read_json()?;
        ensure!(
            actual.id == target && actual.mime_type != SHORTCUT,
            "Drive 快捷方式目标无效或已删除"
        );
        if scanning && actual.trashed == Some(true) {
            return Err(missing().into());
        }
        ensure!(actual.trashed != Some(true), "Drive 快捷方式目标已删除");
        Ok(actual)
    }
    fn writable(&self) -> Result<()> {
        ensure!(
            self.targets.is_none(),
            "跟随 Drive 快捷方式的连接仅允许读取"
        );
        Ok(())
    }
    fn resolve_dir_opt(&self, dir: &str, allow_cache: bool) -> Result<Option<(String, bool)>> {
        let trimmed = dir.trim_matches('/');
        if trimmed.is_empty() {
            return Ok(Some((self.root.clone(), false)));
        }
        let allow_cache = allow_cache && self.targets.is_none() && !is_lock_related(dir);
        let parts: Vec<&str> = trimmed.split('/').collect();
        let mut parent = self.root.clone();
        let mut start_idx = 0usize;
        let mut cached_prefix = None::<String>;
        if allow_cache {
            let cache = self.folders.read_ok();
            if !cache.is_empty() {
                let mut key = format!("/{trimmed}");
                for depth in (1..=parts.len()).rev() {
                    if cacheable_folder(&key)
                        && let Some(id) = cache.get(&key)
                    {
                        parent = id.clone();
                        start_idx = depth;
                        cached_prefix = Some(key);
                        break;
                    }
                    if let Some(pos) = key.rfind('/') {
                        key.truncate(pos);
                    }
                }
            }
        }
        if start_idx == parts.len() {
            return Ok(Some((parent, true)));
        }
        let mut cur_path = cached_prefix.clone().unwrap_or_default();
        let mut seen = HashSet::from([parent.clone()]);
        let mut new_entries = Vec::new();
        for &name in &parts[start_idx..] {
            cur_path.push('/');
            cur_path.push_str(name);
            let items = match self.children(&parent, Some(name), None) {
                Ok(items) => items,
                Err(err) if cached_prefix.is_some() && is_not_found(&err) => {
                    self.cache_invalidate(cached_prefix.as_deref().unwrap());
                    return self.resolve_dir_opt(dir, false);
                }
                Err(err) => return Err(err),
            };
            let Some(item) = items.into_iter().next() else {
                // Drive files.list returns 200 OK {"files": []} (never 404) for a
                // trashed/replaced parent ID, so always re-verify from root on miss.
                if let Some(prefix) = cached_prefix.as_deref() {
                    self.cache_invalidate(prefix);
                    return self.resolve_dir_opt(dir, false);
                }
                self.cache_invalidate(&cur_path);
                return Ok(None);
            };
            let item = self.resolve(&parent, item)?;
            ensure!(seen.insert(item.id.clone()), "Drive 快捷方式形成目录循环");
            if item.mime_type != FOLDER {
                self.cache_invalidate(&cur_path);
                bail!("Drive 父路径不是目录");
            }
            if self.targets.is_none() && cacheable_folder(&cur_path) {
                new_entries.push((cur_path.clone(), item.id.clone()));
            }
            parent = item.id;
        }
        self.cache_update_live(new_entries);
        Ok(Some((parent, cached_prefix.is_some())))
    }
    fn find(&self, path: &str) -> Result<Option<Entry>> {
        self.find_with_cache(path, true)
    }
    fn find_fresh(&self, path: &str) -> Result<Option<Entry>> {
        self.find_with_cache(path, false)
    }
    fn find_with_cache(&self, path: &str, allow_cache: bool) -> Result<Option<Entry>> {
        let trimmed = path.trim_matches('/');
        if trimmed.is_empty() {
            return Ok(None);
        }
        if self.targets.is_some() {
            let mut parent = self.root.clone();
            let mut seen = HashSet::from([parent.clone()]);
            let mut parts = trimmed.split('/').peekable();
            while let Some(name) = parts.next() {
                let Some(item) = self.children(&parent, Some(name), None)?.pop() else {
                    return Ok(None);
                };
                let item = self.resolve(&parent, item)?;
                ensure!(seen.insert(item.id.clone()), "Drive 快捷方式形成目录循环");
                if parts.peek().is_none() {
                    return Ok(Some(item));
                }
                ensure!(item.mime_type == FOLDER, "Drive 父路径不是目录");
                parent = item.id;
            }
            return Ok(None);
        }
        let allow_cache = allow_cache && !is_lock_related(path);
        if let Some((parent_dir, leaf)) = trimmed.rsplit_once('/') {
            let Some((mut parent_id, from_cache)) =
                self.resolve_dir_opt(parent_dir, allow_cache)?
            else {
                return Ok(None);
            };
            let items = match self.children(&parent_id, Some(leaf), None) {
                Ok(items) => items,
                Err(err) if from_cache && is_not_found(&err) => {
                    self.cache_invalidate(parent_dir);
                    let Some((fresh_id, _)) = self.resolve_dir_opt(parent_dir, false)? else {
                        return Ok(None);
                    };
                    parent_id = fresh_id;
                    self.children(&parent_id, Some(leaf), None)?
                }
                Err(err) => return Err(err),
            };
            let item = match items.into_iter().next() {
                Some(item) => item,
                None if from_cache => {
                    let Some((fresh_id, _)) = self.resolve_dir_opt(parent_dir, false)? else {
                        return Ok(None);
                    };
                    if fresh_id == parent_id {
                        return Ok(None);
                    }
                    parent_id = fresh_id;
                    let Some(item) = self
                        .children(&parent_id, Some(leaf), None)?
                        .into_iter()
                        .next()
                    else {
                        return Ok(None);
                    };
                    item
                }
                None => return Ok(None),
            };
            ensure!(item.id != parent_id, "Drive 快捷方式形成目录循环");
            Ok(Some(item))
        } else {
            let Some(item) = self.children(&self.root, Some(trimmed), None)?.pop() else {
                return Ok(None);
            };
            ensure!(item.id != self.root, "Drive 快捷方式形成目录循环");
            Ok(Some(item))
        }
    }
    fn directory_with_origin(&self, path: &str) -> Result<(String, bool)> {
        if path.is_empty() || path == "/" {
            return Ok((self.root.clone(), false));
        }
        if self.targets.is_some() {
            let entry = self.find(path)?.context("Drive 目录不存在")?;
            ensure!(entry.mime_type == FOLDER, "Drive 路径不是目录");
            return Ok((entry.id, false));
        }
        if is_lock_related(path) {
            return self.directory_fresh(path).map(|id| (id, false));
        }
        if let Some(id) = self.cache_get(path) {
            return Ok((id, true));
        }
        let trimmed = path.trim_matches('/');
        if let Some((parent_dir, leaf)) = trimmed.rsplit_once('/') {
            let (parent_id, from_cache) = self
                .resolve_dir_opt(parent_dir, true)?
                .context("Drive 目录不存在")?;
            let items = match self.children(&parent_id, Some(leaf), None) {
                Ok(items) => items,
                Err(err) if from_cache && is_not_found(&err) => {
                    self.cache_invalidate(parent_dir);
                    let (fresh_id, _) = self
                        .resolve_dir_opt(parent_dir, false)?
                        .context("Drive 目录不存在")?;
                    self.children(&fresh_id, Some(leaf), None)?
                }
                Err(err) => return Err(err),
            };
            let item = match items.into_iter().next() {
                Some(item) => item,
                None if from_cache => {
                    let (fresh_id, _) = self
                        .resolve_dir_opt(parent_dir, false)?
                        .context("Drive 目录不存在")?;
                    if fresh_id == parent_id {
                        self.cache_invalidate(path);
                        bail!("Drive 目录不存在");
                    }
                    self.children(&fresh_id, Some(leaf), None)?
                        .into_iter()
                        .next()
                        .context("Drive 目录不存在")?
                }
                None => {
                    self.cache_invalidate(path);
                    bail!("Drive 目录不存在");
                }
            };
            if item.mime_type != FOLDER {
                self.cache_invalidate(path);
                bail!("Drive 路径不是目录");
            }
            self.cache_insert(path, &item.id);
            Ok((item.id, false))
        } else {
            let Some(item) = self.children(&self.root, Some(trimmed), None)?.pop() else {
                self.cache_invalidate(path);
                bail!("Drive 目录不存在");
            };
            if item.mime_type != FOLDER {
                self.cache_invalidate(path);
                bail!("Drive 路径不是目录");
            }
            self.cache_insert(path, &item.id);
            Ok((item.id, false))
        }
    }
    pub(super) fn directory(&self, path: &str) -> Result<String> {
        self.directory_with_origin(path).map(|(id, _)| id)
    }
    pub(super) fn directory_fresh(&self, path: &str) -> Result<String> {
        if path.is_empty() || path == "/" {
            return Ok(self.root.clone());
        }
        if self.targets.is_some() {
            let entry = self.find(path)?.context("Drive 目录不存在")?;
            ensure!(entry.mime_type == FOLDER, "Drive 路径不是目录");
            return Ok(entry.id);
        }
        let trimmed = path.trim_matches('/');
        let (parent_id, leaf) = match trimmed.rsplit_once('/') {
            Some((parent_dir, leaf)) => (
                self.resolve_dir_opt(parent_dir, false)?
                    .context("Drive 目录不存在")?
                    .0,
                leaf,
            ),
            None => (self.root.clone(), trimmed),
        };
        let Some(entry) = self.children(&parent_id, Some(leaf), None)?.pop() else {
            self.cache_invalidate(path);
            bail!("Drive 目录不存在");
        };
        if entry.mime_type != FOLDER {
            self.cache_invalidate(path);
            bail!("Drive 路径不是目录");
        }
        self.cache_insert(path, &entry.id);
        Ok(entry.id)
    }
    pub(super) fn directory_uncached(&self, path: &str) -> Result<String> {
        self.cache_invalidate(path);
        if path.is_empty() || path == "/" {
            return Ok(self.root.clone());
        }
        let trimmed = path.trim_matches('/');
        if self.targets.is_some() {
            let entry = self.find(path)?.context("Drive 目录不存在")?;
            ensure!(entry.mime_type == FOLDER, "Drive 路径不是目录");
            return Ok(entry.id);
        }
        let (parent_id, leaf) = match trimmed.rsplit_once('/') {
            Some((parent_dir, leaf)) => (
                self.resolve_dir_opt(parent_dir, false)?
                    .context("Drive 目录不存在")?
                    .0,
                leaf,
            ),
            None => (self.root.clone(), trimmed),
        };
        let entry = self
            .children(&parent_id, Some(leaf), None)?
            .pop()
            .context("Drive 目录不存在")?;
        ensure!(entry.mime_type == FOLDER, "Drive 路径不是目录");
        Ok(entry.id)
    }
    fn destination<'a>(&self, path: &'a str) -> Result<(String, &'a str, DestinationLock)> {
        let (dir, name) = path.rsplit_once('/').context("无效 Drive 目标")?;
        // Never trust a cached parent ID on writes: Drive allows creating
        // children inside trashed or externally renamed folders by ID.
        let parent = self.directory_fresh(dir)?;
        if lock_path(dir) {
            self.check_stage(dir, &parent)?;
        }
        let guard = DestinationLock::hold(&parent, name);
        let existing = self.children(&parent, Some(name), None)?;
        if !existing.is_empty() {
            return Err(DriveDestinationExists.into());
        }
        Ok((parent, name, guard))
    }
    pub(super) fn preflight_children(
        &self,
        path: &str,
        p: &Progress,
    ) -> Result<Vec<(String, Option<Stamp>)>> {
        ensure!(self.targets.is_none(), "快捷方式需逐项核对");
        let Some((parent, _)) = self.resolve_dir_opt(path, false)? else {
            return Ok(Vec::new());
        };
        self.children(&parent, None, Some(p))?
            .into_iter()
            .map(|entry| {
                ensure!(entry.id != parent, "Drive 目录循环");
                let stamp = entry.stamp(self.direct, self.documents)?;
                Ok((entry.name, stamp))
            })
            .collect()
    }

    pub(super) fn list(&self, path: &str, p: &Progress) -> Result<Vec<(String, Option<Stamp>)>> {
        self.list_entries(path, p, false)
    }
    pub(super) fn list_entries(
        &self,
        path: &str,
        p: &Progress,
        defer: bool,
    ) -> Result<Vec<(String, Option<Stamp>)>> {
        let (mut parent, from_cache) = self.directory_with_origin(path)?;
        let mut entries = match self.children(&parent, None, Some(p)) {
            Ok(entries) => entries,
            Err(err) if from_cache && is_not_found(&err) => {
                self.cache_invalidate(path);
                parent = self.directory_fresh(path)?;
                self.children(&parent, None, Some(p))?
            }
            Err(err) => return Err(err),
        };
        if from_cache && entries.is_empty() {
            // Drive files.list returns 200 OK [] for a trashed parent folder ID.
            // Re-resolve live from root so a deleted or replaced folder is detected.
            let fresh_parent = self.directory_fresh(path)?;
            if fresh_parent != parent {
                parent = fresh_parent;
                entries = self.children(&parent, None, Some(p))?;
            }
        }
        if let Some(pins) = &self.targets {
            let pinned: Vec<Option<String>> = {
                let mut guard = pins.lock_ok();
                entries
                    .iter()
                    .map(|e| Self::pin_locked(&mut guard, &parent, e))
                    .collect::<Result<_>>()?
            };
            entries
                .into_iter()
                .zip(pinned)
                .map(|(e, target)| {
                    p.check()?;
                    // Like gdrive.cpp onSymlink, filter by alias before reading the target.
                    if defer && let Some(target) = target {
                        let mut stamp = remote_stamp(false, 0, SystemTime::UNIX_EPOCH);
                        stamp.extra_mut().link = Some(links::Link::remote(target));
                        return Ok((e.name, Some(stamp)));
                    }
                    let e = if let Some(target) = target {
                        let mut actual = self.shortcut_target(&target, false)?;
                        actual.name = e.name;
                        actual
                    } else {
                        e
                    };
                    let stamp = e.stamp(self.direct, self.documents)?;
                    Ok((e.name, stamp))
                })
                .collect()
        } else {
            let base = path.trim_matches('/');
            let mut child_folders = Vec::new();
            for e in &entries {
                if e.mime_type == FOLDER {
                    let child_path = if base.is_empty() {
                        format!("/{}", e.name)
                    } else {
                        format!("/{base}/{}", e.name)
                    };
                    if cacheable_folder(&child_path) {
                        child_folders.push((child_path, e.id.clone()));
                    }
                }
            }
            self.cache_update_live(child_folders);
            entries
                .into_iter()
                .map(|e| {
                    p.check()?;
                    let stamp = e.stamp(self.direct, self.documents)?;
                    Ok((e.name, stamp))
                })
                .collect()
        }
    }
    pub(super) fn stat(&self, path: &str) -> Result<Option<Stamp>> {
        if path == "/" {
            return Ok(Some(remote_stamp(true, 0, SystemTime::UNIX_EPOCH)));
        }
        self.find(path)?
            .map(|e| {
                e.stamp(self.direct, self.documents)?
                    .context("不能修改 Google 在线文档或快捷方式")
            })
            .transpose()
    }
    pub(super) fn stat_fresh(&self, path: &str) -> Result<Option<Stamp>> {
        if path == "/" {
            return Ok(Some(remote_stamp(true, 0, SystemTime::UNIX_EPOCH)));
        }
        self.find_fresh(path)?
            .map(|e| {
                e.stamp(self.direct, self.documents)?
                    .context("不能修改 Google 在线文档或快捷方式")
            })
            .transpose()
    }
    pub(super) fn open(&self, path: &str) -> Result<impl Read + Send + use<>> {
        let item = self.find_fresh(path)?.context("Drive 文件已不存在")?;
        self.download(&item)
    }

    // Resolve once and download that exact object. Re-resolving every path
    // component between stat and alt=media could select a different object.
    pub(super) fn digest_checked(
        &self,
        path: &str,
        expected: &Stamp,
        stage: bool,
        p: &Progress,
    ) -> Result<(Stamp, Digest)> {
        p.check()?;
        let item = self.find_fresh(path)?.context("Drive 文件已不存在")?;
        let stamp = item
            .stamp(self.direct, self.documents)?
            .context("无法核对 Drive 文件")?;
        if stage {
            self.check_stage(path, &item.id)?;
            ensure!(
                !stamp.dir
                    && stamp.size == expected.size
                    && timestamp::seconds(stamp.modified) == timestamp::seconds(expected.modified),
                "远程暂存文件大小或修改时间不一致"
            );
        } else {
            ensure!(
                stamp.matches_drive(expected),
                "远程文件已改变，请重新比较：{path}"
            );
        }
        let mut stream = self.download(&item)?;
        let (len, digest) = pump(&mut stream, &mut std::io::sink(), expected.size, p, &p.read)?;
        ensure!(len == expected.size, "远程文件大小与预览不一致，请重新比较");
        Ok((stamp, digest))
    }

    // Folder shortcuts can be part of the configured root. Never resolve
    // the marker itself, even if it changed after the directory listing.
    pub(super) fn open_marker(
        &self,
        folder: &str,
        name: &str,
        p: &Progress,
    ) -> Result<impl Read + Send + use<>> {
        let parent = self.directory_fresh(folder)?;
        let item = self
            .children(&parent, Some(name), Some(p))?
            .pop()
            .with_context(|| format!("Drive 标记文件已消失：{name}"))?;
        ensure!(
            item.mime_type != SHORTCUT && self.pin(&parent, &item)?.is_none(),
            "Drive 标记文件不能是快捷方式：{name}"
        );
        self.download(&item)
    }

    fn download(&self, item: &Entry) -> Result<impl Read + Send + use<>> {
        ensure!(
            item.stamp(false, false)?.is_some_and(|s| !s.dir),
            "无法下载此 Drive 项目"
        );
        let request = self
            .resource_get(&item.id, format!("{}/files/{}", self.api, item.id))
            .query("supportsAllDrives", "true")
            .query("alt", "media");
        Ok(read_response(request)?.into_body().into_reader())
    }
    fn record_stage(&self, path: &str, id: &str) {
        self.record_version(path, id, None);
    }
    fn record_version(&self, path: &str, id: &str, document_version: Option<String>) {
        if staged_path(path) {
            self.stages.lock_ok().insert(
                path.to_owned(),
                Stage {
                    id: id.to_owned(),
                    document_version,
                },
            );
        }
    }
    fn check_stage(&self, path: &str, id: &str) -> Result<()> {
        if staged_path(path) {
            ensure!(
                self.stages
                    .lock_ok()
                    .get(path)
                    .is_some_and(|known| known.id == id),
                "Drive {}标识已改变，已保留同名项目",
                if path.split('/').any(|part| part == lease::LOCK) {
                    "写入锁"
                } else {
                    "暂存文件"
                }
            );
        }
        Ok(())
    }

    // The same Drive object can be edited in place while a failed upload
    // is being rolled back. Never clean up an unconfirmed document revision.
    fn check_stage_version(&self, path: &str, item: &Entry, stamp: &Stamp) -> Result<()> {
        if staged_path(path) {
            let stages = self.stages.lock_ok();
            let stage = stages.get(path).context("缺少 Drive 暂存记录")?;
            ensure!(
                stage.id == item.id
                    && match &stage.document_version {
                        Some(version) =>
                            stamp.document.is_some() && item.version.as_ref() == Some(version),
                        None => stamp.document.is_none(),
                    },
                "Drive 暂存文档版本已改变，已保留原件"
            );
        }
        Ok(())
    }

    pub(super) fn record_recovered_stage(&self, path: &str) -> Result<()> {
        if !staged_path(path) {
            return Ok(());
        }
        if let Some(item) = self.find_fresh(path)? {
            let version = item
                .stamp(false, true)?
                .is_some_and(|s| s.document.is_some())
                .then(|| item.version.clone())
                .flatten();
            self.record_version(path, &item.id, version);
        }
        Ok(())
    }

    fn document_tag(&self, item: &Entry, actual: &Stamp, parent: &str) -> Result<Option<String>> {
        let parent_id = if parent == "root" {
            let [id] = item.parents.as_slice() else {
                bail!("Drive 未确认根目录标识")
            };
            id
        } else {
            parent
        };
        let (current, tag) = self.checked_entry(&item.id, &item.name, parent_id)?;
        let now = current.stamp(false, true)?.context("在线文档类型已改变")?;
        ensure!(
            now.same(actual) && now.same_receipt(actual),
            "Google 在线文档已改变"
        );
        Ok(tag)
    }

    fn create(
        &self,
        path: &str,
        mime: &str,
        shortcut: Option<(&str, SystemTime, Option<HeaderValue>)>,
        acknowledged: impl FnOnce(&str),
    ) -> Result<Entry> {
        self.writable()?;
        let (parent, name, _guard) = self.destination(path)?;
        let mut body = json!({"name":name,"parents":[parent],"mimeType":mime});
        let mut request = self
            .http
            .post(format!("{}/files", self.api))
            .header("Authorization", self.auth.clone());
        if let Some((target, modified, resource)) = shortcut {
            if let Some(header) = resource {
                request = request.header(RESOURCE_HEADER, header);
            }
            ensure!(self.direct && target != parent, "Drive 快捷方式目标无效");
            valid_id(target)?;
            body["shortcutDetails"] = json!({"targetId":target});
            body["modifiedTime"] = json!(
                DateTime::<Utc>::from(modified)
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            );
        }
        let lock = mime == FOLDER && name == lease::LOCK;
        let req = request
            .query("supportsAllDrives", "true")
            .query("fields", if lock { "id,parents" } else { "id" });
        let response = match send_json_response(req, body) {
            Ok(resp) => resp,
            Err(err) => {
                if is_not_found(&err)
                    && let Some((dir, _)) = path.rsplit_once('/')
                {
                    self.cache_invalidate(dir);
                }
                return Err(err);
            }
        };
        let file: Id = read_json_limited(response, 1024 * 1024)?;
        valid_id(&file.id)?;
        acknowledged(&file.id);
        self.record_stage(path, &file.id);
        let verified = self
            .children(&parent, Some(name), None)
            .and_then(|mut found| {
                found
                    .pop()
                    .filter(|e| e.id == file.id)
                    .context("Drive 未确认新项目")
            });
        let entry = verified.map_err(|error| {
            // Drive permits concurrent creates with identical names. Never
            // resolve a failed lock creation by name to clean it up: another
            // writer may have won the race. Use only our POST receipt.
            if lock
                && let [owner] = file.parents.as_slice()
                && (parent == "root" || *owner == parent)
                && let Err(reason) =
                    valid_id(owner).and_then(|()| self.retire_empty_lock(&file.id, name, owner))
            {
                return error.context(format!("Drive 新锁未能安全撤回：{reason:#}"));
            }
            error
        })?;
        if mime == FOLDER {
            self.cache_insert(path, &entry.id);
        }
        Ok(entry)
    }
    fn shortcut(
        &self,
        path: &str,
        target: &str,
        modified: SystemTime,
        resource: Option<HeaderValue>,
    ) -> Result<Stamp> {
        let created = self.create(path, SHORTCUT, Some((target, modified, resource)), |_| {})?;
        let saved = created
            .stamp(true, false)?
            .context("Drive 未返回新快捷方式")?;
        ensure!(
            saved.link_target() == Some(target)
                && timestamp::seconds(saved.modified) == timestamp::seconds(modified),
            "Drive 快捷方式目标或时间不一致"
        );
        Ok(saved)
    }
    pub(super) fn mkdir(&self, path: &str) -> Result<()> {
        self.mkdir_with_receipt(path, |_| {})
    }
    pub(super) fn mkdir_with_receipt(
        &self,
        path: &str,
        acknowledged: impl FnOnce(&str),
    ) -> Result<()> {
        self.create(path, FOLDER, None, acknowledged).map(drop)
    }
    pub(super) fn remove(&self, path: &str, dir: bool, trash_name: Option<&str>) -> Result<()> {
        self.remove_bound(path, dir, trash_name, None)
    }
    pub(super) fn remove_bound(
        &self,
        path: &str,
        dir: bool,
        trash_name: Option<&str>,
        expected: Option<&Stamp>,
    ) -> Result<()> {
        self.writable()?;
        let item = self
            .find_with_cache(path, expected.is_none() && !is_lock_related(path))?
            .context("Drive 项目已不存在")?;
        self.check_stage(path, &item.id)?;
        let staged_placeholder = staged_path(path)
            && expected.is_none()
            && !dir
            && !item.mime_type.starts_with("application/vnd.google-apps.")
            && item.size.is_none();
        let actual = if staged_placeholder {
            None
        } else {
            let actual = item
                .stamp(self.direct, self.documents)?
                .filter(|s| s.dir == dir)
                .context("Drive 项目类型已改变")?;
            self.check_stage_version(path, &item, &actual)?;
            if let Some(expected) = expected {
                ensure!(
                    actual.matches_drive(expected),
                    "删除前 Drive 项目已改变，保留原件"
                );
            }
            Some(actual)
        };
        let tag = if let Some(actual) = actual.as_ref().filter(|s| s.document.is_some()) {
            ensure!(
                actual.extra().drive_revision.is_some(),
                "缺少 Drive 文档版本号，已保留原件"
            );
            let parent = self.directory_fresh(path.rsplit_once('/').context("无效路径")?.0)?;
            self.document_tag(&item, actual, &parent)?
        } else {
            None
        };
        let url = format!("{}/files/{}", self.api, item.id);
        if dir {
            ensure!(
                self.children(&item.id, None, None)?.is_empty(),
                "Drive 目录非空"
            );
        }
        if dir || trash_name.is_some() {
            // Drive DELETE is recursive. Keep directories recoverable if a
            // second client adds a child between the listing and the update.
            let mut req = self.http.patch(url);
            if let Some(tag) = tag {
                req = req.header("If-Match", tag);
            }
            let req = req
                .header("Authorization", self.auth.clone())
                .query("supportsAllDrives", "true");
            if let Err(err) = send_json_response(
                req,
                json!({"trashed":true,"name":trash_name.unwrap_or(&item.name)}),
            ) {
                if is_not_found(&err) {
                    if dir {
                        self.cache_invalidate(path);
                    } else if let Some((parent_dir, _)) = path.rsplit_once('/') {
                        self.cache_invalidate(parent_dir);
                    }
                }
                return Err(err);
            }
        } else {
            let mut req = self.http.delete(url);
            if let Some(tag) = tag {
                req = req.header("If-Match", tag);
            }
            let req = req
                .header("Authorization", self.auth.clone())
                .query("supportsAllDrives", "true");
            if let Err(err) = read_response(req) {
                if is_not_found(&err)
                    && let Some((parent_dir, _)) = path.rsplit_once('/')
                {
                    self.cache_invalidate(parent_dir);
                }
                return Err(err);
            }
        }
        if dir {
            self.cache_invalidate(path);
        }
        self.stages.lock_ok().remove(path);
        Ok(())
    }
    pub(super) fn release_lock_marker(&self, path: &str, token: &str) -> Result<()> {
        let marker = format!("{path}/{token}");
        // A failed PATCH response may leave an empty owner folder behind.
        // remove() checks both the saved POST ID and emptiness on each
        // attempt, so a replacement owner or a surviving marker stops us.
        if let Err(error) = self.remove(&marker, true, None)
            && !retry::drive_io_failure(&error)
        {
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn release_lock_folder(&self, path: &str, token: &str) -> Result<()> {
        let marker = format!("{path}/{token}");
        if let Err(error) = self.remove(path, true, None) {
            if !retry::drive_io_failure(&error) {
                return Err(error);
            }
            self.remove(path, true, None)?;
        }
        self.stages.lock_ok().remove(&marker);
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn release_lock(&self, path: &str, token: &str) -> Result<()> {
        self.release_lock_marker(path, token)?;
        self.release_lock_folder(path, token)
    }

    pub(super) fn check_lock(&self, path: &str, token: &str) -> Result<()> {
        let parent = self.directory_fresh(path)?;
        self.check_stage(path, &parent)?;
        let children = self.children(&parent, None, None)?;
        let [marker] = children.as_slice() else {
            bail!("Drive 写入锁丢失或存在多个写入者");
        };
        ensure!(
            marker.name == token && marker.mime_type == FOLDER,
            "Drive 锁已被替换"
        );
        self.check_stage(&format!("{path}/{token}"), &marker.id)
    }

    pub(super) fn confirm_heartbeat(
        &self,
        path: &str,
        old: Option<&str>,
        next: &str,
    ) -> Result<()> {
        let parent = self.directory_fresh(path)?;
        self.check_stage(path, &parent)?;
        let children = self.children(&parent, None, None)?;
        let [marker] = children.as_slice() else {
            bail!("Drive 写入锁丢失或存在多个写入者");
        };
        ensure!(
            marker.name == next && marker.mime_type == FOLDER,
            "Drive 锁已被替换"
        );
        valid_id(&marker.id)?;
        let next_key = format!("{path}/{next}");
        let mut stages = self.stages.lock_ok();
        if let Some(old) = old {
            let old_key = format!("{path}/{old}");
            let known = stages
                .get(&old_key)
                .or_else(|| stages.get(&next_key))
                .context("缺少 Drive 写入锁心跳记录")?;
            ensure!(known.id == marker.id, "Drive 写入锁标识已改变");
            stages.insert(
                next_key.clone(),
                Stage {
                    id: marker.id.clone(),
                    document_version: None,
                },
            );
            if old_key != next_key {
                stages.remove(&old_key);
            }
        } else if let Some(known) = stages.get(&next_key) {
            ensure!(known.id == marker.id, "Drive 写入锁标识已改变");
        } else {
            // `path` is already verified against our recorded lock folder ID, and
            // `next` is our fresh 128-bit nonce as its sole folder child.
            stages.insert(
                next_key,
                Stage {
                    id: marker.id.clone(),
                    document_version: None,
                },
            );
        }
        Ok(())
    }

    // Pin the owner directory before the conditional heartbeat update.
    // A later removal by path must not target a new writer's directory.
    pub(super) fn retire_heartbeat(&self, path: &str, token: &str) -> Result<()> {
        self.writable()?;
        let parent = self.directory_fresh(path)?;
        let entries = self.children(&parent, None, None)?;
        let [entry] = entries.as_slice() else {
            bail!("Drive 锁已释放或包含未知标识");
        };
        ensure!(
            entry.mime_type == FOLDER && entry.name == token,
            "Drive 锁已续期或标识类型已改变"
        );
        self.retire_empty_lock(&entry.id, token, &parent)?;
        self.record_stage(path, &parent);
        Ok(())
    }

    // Drive has no nonrecursive RMD. Check all child types, then bind
    // the final update to the same folder, parent, name and strong ETag.
    fn prune_archive(&self, path: &str, verify: impl FnOnce() -> Result<()>) -> Result<()> {
        let (folder, name) = path.rsplit_once('/').context("无效的 Drive 存档路径")?;
        let parent = self.directory_fresh(folder)?;
        let (id, parent) = if parent == "root" {
            let item = self
                .children(&parent, Some(name), None)?
                .pop()
                .context("Drive 目录不存在")?;
            ensure!(item.mime_type == FOLDER, "Drive 路径不是目录");
            let [owner] = item.parents.as_slice() else {
                bail!("Drive 未确认根目录标识")
            };
            valid_id(owner)?;
            (item.id, owner.clone())
        } else {
            (self.directory_fresh(path)?, parent)
        };
        if !self.children(&id, None, None)?.is_empty() {
            return Ok(());
        }
        self.conditional_trash(&id, name, &parent, |current| {
            ensure!(
                current.mime_type == FOLDER && self.children(&id, None, None)?.is_empty(),
                "Drive 存档目录已改变"
            );
            verify()
        })?;
        self.cache_invalidate(path);
        Ok(())
    }

    fn resolve_root_id(&self) -> Result<String> {
        let req = self
            .http
            .get(format!("{}/files/root", self.api))
            .header("Authorization", self.auth.clone())
            .query("supportsAllDrives", "true")
            .query("fields", "id");
        let root: Id = read_json_limited(read_response(req)?, 64 * 1024)?;
        valid_id(&root.id)?;
        ensure!(root.id != "root", "Drive 未返回真实根目录标识");
        Ok(root.id)
    }

    fn retire_empty_lock(&self, id: &str, name: &str, parent: &str) -> Result<()> {
        self.conditional_trash(id, name, parent, |current| {
            ensure!(
                current.mime_type == FOLDER && self.children(id, None, None)?.is_empty(),
                "Drive 锁已续期或标识目录非空"
            );
            Ok(())
        })
    }

    // Address by ID and capture a strong ETag validator when the server emits one.
    // Request `Accept-Encoding: identity` so proxies do not weaken ETags; when
    // Google Drive API v3 omits an ETag header, proceed using verified ID/parent/name/version checks.
    fn checked_entry(&self, id: &str, name: &str, parent: &str) -> Result<(Entry, Option<String>)> {
        self.writable()?;
        valid_id(id)?;
        let url = format!("{}/files/{}", self.api, id);
        let req = self
            .http
            .get(&url)
            .header("Authorization", self.auth.clone())
            .header("Accept-Encoding", "identity")
            .query("supportsAllDrives", "true")
            .query(
                "fields",
                "id,name,mimeType,trashed,parents,size,modifiedTime,version",
            );
        let response = read_response(req)?;
        let tag = response
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .filter(|v| {
                v.len() > 2
                    && v.starts_with('"')
                    && v.ends_with('"')
                    && !v[1..v.len() - 1].contains('"')
            })
            .map(str::to_owned);
        let current: Entry = read_json_limited(response, 1024 * 1024)?;
        ensure!(
            current.trashed == Some(false)
                && current.id == id
                && current.name == name
                && matches!(current.parents.as_slice(), [p] if p == parent),
            "Drive 项目已改变，取消操作"
        );
        Ok((current, tag))
    }
    fn conditional_trash(
        &self,
        id: &str,
        name: &str,
        parent: &str,
        check: impl FnOnce(&Entry) -> Result<()>,
    ) -> Result<()> {
        let (current, tag) = self.checked_entry(id, name, parent)?;
        let url = format!("{}/files/{}", self.api, id);
        check(&current)?;
        let mut req = self
            .http
            .patch(&url)
            .header("Authorization", self.auth.clone())
            .query("supportsAllDrives", "true")
            .query("fields", "id,trashed");
        if let Some(tag) = tag {
            req = req.header("If-Match", tag);
        }
        let result: serde_json::Value = read_json_limited(
            send_json_response(req, json!({"trashed":true}))
                .context("Drive 项目已更改或无法移入回收站")?,
            1024 * 1024,
        )?;
        ensure!(
            result["id"] == id && result["trashed"] == true,
            "Drive 未确认项目已移入回收站"
        );
        Ok(())
    }

    fn copy_source(&self, path: &str, expected: &Stamp) -> Result<Entry> {
        let item = self.find_fresh(path)?.context("Drive 复制来源不存在")?;
        let stamp = item
            .stamp(false, self.documents)?
            .context("Drive 复制来源不是普通文件")?;
        ensure!(
            !stamp.dir && stamp.matches_drive(expected),
            "Drive 复制来源已改变"
        );
        Ok(item)
    }

    // FreeFileSync gdriveCopyFile: one files.copy request also works across
    // My Drive and a shared drive accessible to the same authorized account.
    fn copy_file(
        &self,
        source: &Entry,
        path: &str,
        resource: Option<HeaderValue>,
    ) -> Result<Stamp> {
        self.writable()?;
        let (parent, name, _guard) = self.destination(path)?;
        let modified = source.modified_time.context("缺少 Drive 文件时间")?;
        let mut request = self
            .http
            .post(format!("{}/files/{}/copy", self.api, source.id))
            .header("Authorization", self.auth.clone());
        if let Some(header) = resource {
            request = request.header(RESOURCE_HEADER, header);
        }
        let req = request
            .query("supportsAllDrives", "true")
            .query("fields", "id,version");
        let reply: Id = read_json_limited(
            send_json_response(
                req,
                json!({"name":name, "parents":[parent],
                    "modifiedTime":modified.to_rfc3339_opts(chrono::SecondsFormat::Millis,true)}),
            )?,
            1024 * 1024,
        )?;
        valid_id(&reply.id)?;
        ensure!(reply.id != source.id, "Drive 云端副本与来源标识相同");
        let document = source
            .stamp(false, self.documents)?
            .is_some_and(|s| s.document.is_some());
        if document {
            ensure!(reply.version.is_some(), "Drive 未确认副本文档版本号");
            self.record_version(path, &reply.id, reply.version.clone());
        } else {
            self.record_stage(path, &reply.id);
        }
        let saved = self
            .children(&parent, Some(name), None)?
            .pop()
            .context("未找到 Drive 云端副本")?;
        ensure!(
            saved.id == reply.id
                && (!document || reply.version == saved.version)
                && saved.mime_type == source.mime_type
                && saved.size == source.size
                && saved.modified_time == Some(modified)
                && source
                    .md5_checksum
                    .as_ref()
                    .is_none_or(|hash| saved.md5_checksum.as_ref() == Some(hash)),
            "Drive 云端副本标识、时间、大小或校验和不一致"
        );
        saved
            .stamp(false, self.documents)?
            .context("Drive 云端副本无效")
    }

    pub(super) fn rename(&self, src: &str, dst: &str) -> Result<()> {
        self.rename_bound(src, dst, None).map(|_| ())
    }

    pub(super) fn rename_bound(
        &self,
        src: &str,
        dst: &str,
        expected: Option<&Stamp>,
    ) -> Result<Option<DriveRevision>> {
        self.writable()?;
        let item = self.find_fresh(src)?.context("Drive 来源不存在")?;
        self.check_stage(src, &item.id)?;
        let actual = item
            .stamp(self.direct, self.documents)?
            .context("不能移动 Google 在线文档或快捷方式")?;
        self.check_stage_version(src, &item, &actual)?;
        if let Some(expected) = expected {
            ensure!(
                actual.matches_drive(expected),
                "改名前 Drive 项目已改变，保留原件"
            );
        }
        let (dst_dir, _) = dst.rsplit_once('/').context("无效 Drive 目标")?;
        let (src_dir, _) = src.rsplit_once('/').context("无效来源")?;
        let (parent, name, _guard) = self.destination(dst)?;
        let old = if src_dir == dst_dir {
            parent.clone()
        } else {
            self.directory_fresh(src_dir)?
        };
        let mut req = self
            .http
            .patch(format!("{}/files/{}", self.api, item.id))
            .header("Authorization", self.auth.clone())
            .query("supportsAllDrives", "true");
        if actual.document.is_some() {
            ensure!(
                actual.extra().drive_revision.is_some(),
                "缺少 Drive 文档版本号，已保留原件"
            );
            if let Some(tag) = self.document_tag(&item, &actual, &old)? {
                req = req.header("If-Match", tag);
            }
        }
        if old != parent {
            req = req.query("addParents", &parent).query("removeParents", old)
        }
        // Google can assign a new mtime on rename, including when
        // publishing the verified stage. Preserve the original explicitly.
        let mut patch = json!({"name":name});
        if let Some(time) = item.modified_time {
            patch["modifiedTime"] =
                json!(time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
        }
        // Record the new stage path only after PATCH succeeds so a failed
        // request cannot leave a bogus dst -> id entry in self.stages.
        let req = req.query("fields", "id,name,parents,modifiedTime,version");
        let response = match send_json_response(req, patch) {
            Ok(resp) => resp,
            Err(err) => {
                if is_not_found(&err) {
                    self.cache_invalidate(src_dir);
                    self.cache_invalidate(dst_dir);
                }
                return Err(err);
            }
        };
        let result: serde_json::Value = read_json_limited(response, 1024 * 1024)?;
        self.record_stage(dst, &item.id);
        ensure!(
            result["id"] == item.id
                && result["name"] == name
                && result["parents"].as_array().is_some_and(|ps| ps
                    .iter()
                    .any(|v| v == &parent || parent == "root" && v.is_string())),
            "Drive 未确认改名或移动结果"
        );
        if let Some(original) = item.modified_time {
            let modified: DateTime<Utc> = serde_json::from_value(result["modifiedTime"].clone())
                .context("Drive 未返回改名后的时间")?;
            ensure!(
                modified.timestamp_millis() == original.timestamp_millis(),
                "Drive 改名后修改时间改变"
            );
        }
        if parent == "root" {
            // The API returns the real My Drive folder ID, not its 'root' alias.
            ensure!(
                self.children(&parent, Some(name), None)?
                    .pop()
                    .is_some_and(|e| e.id == item.id),
                "Drive 根目录未确认移动结果"
            );
        }
        if actual.dir {
            self.cache_invalidate(src);
            self.cache_invalidate(dst);
        }
        self.stages.lock_ok().remove(src);
        if let Some(before) = actual.extra().drive_revision.as_ref() {
            let version: std::num::NonZeroU64 = result["version"]
                .as_str()
                .context("Drive 未确认存档文档版本")?
                .parse()?;
            ensure!(version > before.version, "Drive 未更新存档文档版本");
            self.record_version(dst, &item.id, Some(version.to_string()));
            return Ok(Some(DriveRevision {
                id: item.id,
                version,
            }));
        }
        Ok(None)
    }
    pub(super) fn upload(
        &self,
        path: &str,
        file: &mut dyn Read,
        stamp: &Stamp,
        p: &Progress,
        counter: &AtomicU64,
    ) -> Result<(u64, Digest)> {
        p.check()?;
        let upload = self.api.replace("/drive/v3", "/upload/drive/v3");
        if stamp.size <= RESUMABLE_THRESHOLD {
            return self.upload_multipart(&upload, path, file, stamp, p, counter);
        }
        // Single-step resumable creation (`POST /upload/drive/v3/files?uploadType=resumable`):
        // Google Drive only materializes the file once the final chunk succeeds, so a
        // cancelled or failed upload never leaves a blob-less placeholder behind.
        let range = UploadRange::reserve(stamp.size);
        let hash = self.upload_resumable_create(
            &upload,
            path,
            file,
            stamp.size,
            stamp.modified,
            range.bytes(),
            Duration::from_millis(500),
            p,
            counter,
        )?;
        Ok((stamp.size, hash))
    }

    fn upload_multipart(
        &self,
        upload_api: &str,
        path: &str,
        file: &mut dyn Read,
        stamp: &Stamp,
        p: &Progress,
        counter: &AtomicU64,
    ) -> Result<(u64, Digest)> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Uploaded {
            id: String,
            size: Option<String>,
            modified_time: Option<DateTime<Utc>>,
        }
        self.writable()?;
        let (parent, name, _guard) = self.destination(path)?;
        let mut rand_bytes = [0u8; 16];
        getrandom::fill(&mut rand_bytes).context("无法生成上传分隔符")?;
        let boundary = format!("sfs_{:032x}", u128::from_le_bytes(rand_bytes));
        let date = DateTime::<Utc>::from(stamp.modified)
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let metadata = serde_json::to_vec(&json!({
            "name": name,
            "parents": [parent],
            "mimeType": "application/octet-stream",
            "modifiedTime": date,
        }))?;
        let mut prefix = Vec::with_capacity(metadata.len() + 192);
        write!(
            prefix,
            "--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n"
        )?;
        prefix.extend_from_slice(&metadata);
        write!(
            prefix,
            "\r\n--{boundary}\r\nContent-Type: application/octet-stream\r\n\r\n"
        )?;
        let suffix = format!("\r\n--{boundary}--\r\n");
        let total_len = prefix.len() as u64 + stamp.size + suffix.len() as u64;
        let mut body = UploadReader {
            counter,
            file,
            p,
            remaining: stamp.size,
            hash: twox_hash::XxHash3_128::new(),
            source_err: None,
        };
        let req = self
            .http
            .post(format!("{upload_api}/files"))
            .header("Authorization", self.auth.clone())
            .header(
                "Content-Type",
                format!("multipart/related; boundary={boundary}"),
            )
            .header("Content-Length", total_len.to_string())
            .query("supportsAllDrives", "true")
            .query("uploadType", "multipart")
            .query("fields", "id,size,modifiedTime");
        let response = {
            let mut stream = std::io::Cursor::new(prefix.as_slice())
                .chain(&mut body)
                .chain(std::io::Cursor::new(suffix.as_bytes()));
            send_body_response(req, ureq::SendBody::from_reader(&mut stream))
        };
        let response = match response {
            Ok(resp) => resp,
            Err(err) => {
                if let Some(io_err) = body.source_err.take() {
                    return Err(anyhow::Error::from(io_err).context(transfer::SourceRead));
                }
                if is_not_found(&err)
                    && let Some((dir, _)) = path.rsplit_once('/')
                {
                    self.cache_invalidate(dir);
                }
                return Err(err);
            }
        };
        let reply: Uploaded = read_json_limited(response, 1024 * 1024)?;
        valid_id(&reply.id)?;
        self.record_stage(path, &reply.id);
        p.check()?;
        ensure!(
            body.remaining == 0 && body.file.read(&mut [0]).context(transfer::SourceRead)? == 0,
            "Drive 上传来源已改变"
        );
        if let Some(size) = &reply.size {
            ensure!(
                size.parse::<u64>()? == stamp.size,
                "Drive 上传文件大小不一致"
            );
        }
        if let Some(modified) = reply.modified_time {
            ensure!(
                timestamp::seconds(modified.into()) == timestamp::seconds(stamp.modified),
                "Drive 上传修改时间不一致"
            );
        }
        Ok((stamp.size, body.hash.finish_128().to_le_bytes()))
    }

    #[allow(clippy::too_many_arguments)]
    fn upload_resumable_create(
        &self,
        upload_api: &str,
        path: &str,
        file: &mut dyn Read,
        total: u64,
        modified: SystemTime,
        chunk_size: usize,
        retry_base: Duration,
        p: &Progress,
        counter: &AtomicU64,
    ) -> Result<Digest> {
        self.writable()?;
        let (parent, name, _guard) = self.destination(path)?;
        let date =
            DateTime::<Utc>::from(modified).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let init_req = self
            .http
            .post(format!("{upload_api}/files"))
            .header("Authorization", self.auth.clone())
            .header("X-Upload-Content-Type", "application/octet-stream")
            .header("X-Upload-Content-Length", total.to_string())
            .query("supportsAllDrives", "true")
            .query("uploadType", "resumable")
            .query("fields", "id,size,modifiedTime");
        let init_resp = match send_json_response(
            init_req,
            json!({
                "name": name,
                "parents": [parent],
                "mimeType": "application/octet-stream",
                "modifiedTime": date,
            }),
        ) {
            Ok(resp) => resp,
            Err(err) => {
                if is_not_found(&err)
                    && let Some((dir, _)) = path.rsplit_once('/')
                {
                    self.cache_invalidate(dir);
                }
                return Err(err);
            }
        };
        let (digest, id) = self.upload_resumable_session(
            init_resp, file, total, modified, chunk_size, retry_base, p, counter,
        )?;
        let id = id.context("Drive 续传上传未返回新文件标识")?;
        valid_id(&id)?;
        self.record_stage(path, &id);
        Ok(digest)
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn upload_resumable_inner(
        &self,
        upload_api: &str,
        id: &str,
        file: &mut dyn Read,
        total: u64,
        modified: SystemTime,
        chunk_size: usize,
        retry_base: Duration,
        p: &Progress,
        counter: &AtomicU64,
    ) -> Result<Digest> {
        let date =
            DateTime::<Utc>::from(modified).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let init_req = self
            .http
            .patch(format!("{upload_api}/files/{id}"))
            .header("Authorization", self.auth.clone())
            .header("X-Upload-Content-Type", "application/octet-stream")
            .header("X-Upload-Content-Length", total.to_string())
            .query("supportsAllDrives", "true")
            .query("uploadType", "resumable")
            .query("fields", "id,size,modifiedTime");
        let init_resp = send_json_response(init_req, json!({"modifiedTime": date}))?;
        let (digest, _) = self.upload_resumable_session(
            init_resp, file, total, modified, chunk_size, retry_base, p, counter,
        )?;
        Ok(digest)
    }

    #[allow(clippy::too_many_arguments)]
    fn upload_resumable_session(
        &self,
        init_resp: ureq::http::Response<ureq::Body>,
        file: &mut dyn Read,
        total: u64,
        modified: SystemTime,
        chunk_size: usize,
        retry_base: Duration,
        p: &Progress,
        counter: &AtomicU64,
    ) -> Result<(Digest, Option<String>)> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Uploaded {
            id: Option<String>,
            size: Option<String>,
            modified_time: Option<DateTime<Utc>>,
        }
        let session_uri = init_resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .context("Drive 未返回可续传上传会话地址")?
            .to_owned();
        let api_url = url::Url::parse(&self.api).context("Drive API 地址无效")?;
        let upload_url = url::Url::parse(&session_uri).context("Drive 续传会话地址无效")?;
        ensure!(
            upload_url.scheme() == api_url.scheme()
                && upload_url.host() == api_url.host()
                && upload_url.port_or_known_default() == api_url.port_or_known_default(),
            "Drive 续传会话地址与 API 主机不匹配"
        );
        let sleep_cancellable = |dur: Duration, p: &Progress| -> Result<()> {
            let deadline = std::time::Instant::now() + dur;
            while std::time::Instant::now() < deadline {
                p.check()?;
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                std::thread::sleep(left.min(Duration::from_millis(50)));
            }
            p.check()
        };
        let mut hasher = twox_hash::XxHash3_128::new();
        let mut buf = vec![0u8; total.min(chunk_size as u64) as usize];
        let mut offset = 0u64;
        let mut uploaded_id = None;
        while offset < total {
            p.check()?;
            let want = (total - offset).min(chunk_size as u64) as usize;
            let mut filled = 0;
            while filled < want {
                p.check()?;
                let n = file
                    .read(&mut buf[filled..want])
                    .context(transfer::SourceRead)?;
                ensure!(n > 0, "Drive 上传来源已改变");
                filled += n;
            }
            let chunk_start = offset;
            let chunk_end = chunk_start + filled as u64;
            let is_final = chunk_end == total;
            let mut sent_in_chunk = 0usize;
            let mut attempts = 0u32;
            let mut query_status = false;
            loop {
                p.check()?;
                let send_res = if query_status {
                    self.http
                        .put(&session_uri)
                        .header("Content-Range", format!("bytes */{total}"))
                        .config()
                        .http_status_as_error(false)
                        .max_redirects(0)
                        .max_redirects_will_error(false)
                        .build()
                        .send(&[][..])
                } else {
                    let cur_start = chunk_start + sent_in_chunk as u64;
                    let slice = &buf[sent_in_chunk..filled];
                    let range = format!("bytes {cur_start}-{}/{total}", chunk_end - 1);
                    let mut reader = ChunkReader { slice, pos: 0, p };
                    self.http
                        .put(&session_uri)
                        .header("Content-Type", "application/octet-stream")
                        .header("Content-Length", slice.len().to_string())
                        .header("Content-Range", &range)
                        .config()
                        .http_status_as_error(false)
                        .max_redirects(0)
                        .max_redirects_will_error(false)
                        .build()
                        .send(ureq::SendBody::from_reader(&mut reader))
                };
                let resp = match send_res {
                    Ok(resp) => resp,
                    Err(e) => {
                        p.check()?;
                        let err: anyhow::Error = e.into();
                        if attempts < 3 && retry::drive_io_failure(&err) {
                            attempts += 1;
                            query_status = true;
                            sleep_cancellable(retry_base * (1u32 << attempts), p)?;
                            continue;
                        }
                        return Err(err);
                    }
                };
                let code = resp.status().as_u16();
                if (200..300).contains(&code) {
                    ensure!(is_final, "Drive 在最终分块前提前结束了续传上传");
                    let reply: Uploaded =
                        read_json_limited(resp, 1024 * 1024).context("Drive 续传最终响应无效")?;
                    if let Some(size) = &reply.size {
                        ensure!(size.parse::<u64>()? == total, "Drive 上传文件大小不一致");
                    }
                    if let Some(saved_modified) = reply.modified_time {
                        ensure!(
                            timestamp::seconds(saved_modified.into())
                                == timestamp::seconds(modified),
                            "Drive 上传修改时间不一致"
                        );
                    }
                    uploaded_id = reply.id;
                    break;
                }
                if code == 308 {
                    let range_hdr = match resp.headers().get("range") {
                        Some(v) => {
                            Some(v.to_str().context("Drive 返回了非 UTF-8 的续传 Range 头")?)
                        }
                        None => None,
                    };
                    let committed = parse_resumable_range(range_hdr)?.unwrap_or(0);
                    ensure!(
                        committed >= chunk_start && committed <= chunk_end,
                        "Drive 续传已接收范围异常（已接收 {committed}，当前分块 {chunk_start}..{chunk_end}）"
                    );
                    if committed == chunk_end {
                        if !is_final {
                            break;
                        }
                        if attempts < 3 {
                            attempts += 1;
                            query_status = true;
                            sleep_cancellable(retry_base * (1u32 << attempts), p)?;
                            continue;
                        }
                        bail!("Drive 最终分块未返回完成状态（HTTP 308）");
                    }
                    let next_in_chunk = (committed - chunk_start) as usize;
                    if query_status {
                        sent_in_chunk = next_in_chunk;
                        query_status = false;
                        continue;
                    }
                    if next_in_chunk > sent_in_chunk {
                        sent_in_chunk = next_in_chunk;
                        attempts = 0;
                        continue;
                    }
                    if attempts < 3 {
                        attempts += 1;
                        query_status = true;
                        sleep_cancellable(retry_base * (1u32 << attempts), p)?;
                        continue;
                    }
                    bail!("Drive 续传上传未推进已接收范围");
                }
                let err = classify_response(resp).unwrap_err();
                if attempts < 3 && retry::drive_io_failure(&err) {
                    attempts += 1;
                    query_status = true;
                    let delay = err
                        .downcast_ref::<retry::RateLimited>()
                        .and_then(|r| r.retry_after)
                        .map(|d| d.min(Duration::from_secs(120)))
                        .unwrap_or_else(|| retry_base * (1u32 << attempts));
                    sleep_cancellable(delay, p)?;
                    continue;
                }
                return Err(err);
            }
            hasher.write(&buf[..filled]);
            counter.fetch_add(filled as u64, Relaxed);
            offset = chunk_end;
        }
        ensure!(
            file.read(&mut [0]).context(transfer::SourceRead)? == 0,
            "Drive 上传来源已改变"
        );
        Ok((hasher.finish_128().to_le_bytes(), uploaded_id))
    }
}

fn parse_resumable_range(header: Option<&str>) -> Result<Option<u64>> {
    let Some(raw) = header else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    let rest = trimmed
        .get(..6)
        .filter(|prefix| prefix.eq_ignore_ascii_case("bytes="))
        .map(|_| &trimmed[6..])
        .with_context(|| format!("Drive 续传 Range 头格式无效：{raw}"))?;
    let (start, end) = rest
        .split_once('-')
        .with_context(|| format!("Drive 续传 Range 头格式无效：{raw}"))?;
    let start: u64 = start
        .trim()
        .parse()
        .with_context(|| format!("Drive 续传 Range 起点无效：{raw}"))?;
    let end: u64 = end
        .trim()
        .parse()
        .with_context(|| format!("Drive 续传 Range 终点无效：{raw}"))?;
    ensure!(start == 0, "Drive 续传 Range 起点不为 0：{raw}");
    let committed = end
        .checked_add(1)
        .with_context(|| format!("Drive 续传 Range 终点溢出：{raw}"))?;
    Ok(Some(committed))
}

impl Address {
    pub(in crate::engine) fn can_archive_documents(&self, source: &Self) -> bool {
        self.protocol == Protocol::Drive
            && source.protocol == Protocol::Drive
            && self.documents
            && source.documents
            && !self.shortcuts
            && self.user.split(':').next() == source.user.split(':').next()
    }
}

impl Stamp {
    pub(super) fn matches_drive(&self, expected: &Self) -> bool {
        self.same(expected)
            && self.extra().drive_revision == expected.extra().drive_revision
            && (expected.file_id.is_none() || self.file_id == expected.file_id)
    }

    pub(in crate::engine) fn verified_receipt(&self) -> bool {
        if self.dir || self.foreign_link {
            return false;
        }
        match (&self.document, &self.extra().drive_revision) {
            (Some(_), Some(rev)) => {
                self.hash.is_none()
                    && self.extra().link.is_none()
                    && !self.seconds_only
                    && valid_id(&rev.id).is_ok()
                    && self.file_id.is_some()
                    && self.file_id == remote_fingerprint(&rev.id)
            }
            (None, None) => {
                self.hash.is_some()
                    && self
                        .link_target()
                        .is_none_or(|text| self.hash == Some(transfer::digest(text.as_bytes())))
            }
            _ => false,
        }
    }
    pub(in crate::engine) fn same_receipt(&self, other: &Self) -> bool {
        self.hash == other.hash
            && self.document == other.document
            && self.extra().drive_revision == other.extra().drive_revision
    }
}

impl Remote {
    pub(in crate::engine) fn scan_shortcut(
        &self,
        target: &str,
        recheck: Option<&Path>,
    ) -> Result<Option<Stamp>> {
        self.with_retry(|client| {
            let Client::Drive(d) = client else {
                bail!("非 Drive 快捷方式连接")
            };
            if let Some(rel) = recheck {
                let path = self.path(rel)?;
                let (dir, name) = path.rsplit_once('/').context("无效的快捷方式路径")?;
                let parent = d.directory(dir)?;
                let alias = d
                    .children(&parent, Some(name), None)?
                    .pop()
                    .context("Drive 快捷方式已消失")?;
                ensure!(
                    d.pin(&parent, &alias)?.as_deref() == Some(target),
                    "Drive 快捷方式目标已改变，请重新比较"
                );
            }
            d.shortcut_target(target, true)?.stamp(false, d.documents)
        })
    }
}
impl Remote {
    pub(in crate::engine) fn publish_saved(
        &self,
        from: &Path,
        to: &Path,
        saved: &mut Stamp,
        verify: impl Fn() -> Result<()>,
    ) -> Result<()> {
        self.publish_saved_with_progress(from, to, saved, verify, &Progress::default())
    }

    pub(in crate::engine) fn publish_saved_with_progress(
        &self,
        from: &Path,
        to: &Path,
        saved: &mut Stamp,
        verify: impl Fn() -> Result<()>,
        p: &Progress,
    ) -> Result<()> {
        if saved.document.is_none() {
            return self.publish_verified_with_progress(from, to, saved, verify, p);
        }
        verify()?;
        let (src, dst) = (self.path(from)?, self.path(to)?);
        let revision = self.with_retry(|client| {
            let Client::Drive(d) = client else {
                bail!("在线文档只能保存到 Drive")
            };
            d.rename_bound(&src, &dst, Some(saved))
        })?;
        if let Some(revision) = revision {
            saved.extra_mut().drive_revision = Some(revision);
        } else if let Some(extra) = &mut saved.extra {
            extra.drive_revision = None;
            if extra.link.is_none() && extra.archived_utc.is_none() {
                saved.extra = None;
            }
        }
        Ok(())
    }

    pub(in crate::engine) fn retire_empty_archive(&self, rel: &Path, p: &Progress) -> Result<()> {
        let path = self.path(rel)?;
        let res = self.with_retry(|client| {
            let Client::Drive(d) = client else {
                bail!("存档协议已改变")
            };
            d.prune_archive(&path, || {
                p.check()?;
                self.check_writer()
            })
        });
        self.invalidate_verified_dir(rel);
        res
    }

    pub(in crate::engine) fn retire_document(
        &self,
        rel: &Path,
        saved: &Stamp,
        p: &Progress,
    ) -> Result<bool> {
        let revision = saved
            .extra()
            .drive_revision
            .as_ref()
            .context("缺少 Drive 版本记录")?;
        ensure!(
            self.address.documents && saved.verified_receipt(),
            "Drive 文档版本记录无效"
        );
        let path = self.path(rel)?;
        let (folder, name) = path.rsplit_once('/').context("无效的 Drive 存档路径")?;
        p.check()?;
        let result = self.with_retry(|client| {
            let Client::Drive(d) = client else {
                bail!("在线文档只能存档到 Drive")
            };
            let parent = d.directory_fresh(folder)?;
            let parent = if parent == "root" {
                d.resolve_root_id()?
            } else {
                parent
            };
            d.conditional_trash(&revision.id, name, &parent, |current| {
                let stamp = current.stamp(false, true)?.context("文档类型已改变")?;
                ensure!(
                    stamp.same(saved) && stamp.same_receipt(saved),
                    "Drive 存档文档已被编辑"
                );
                p.check()
            })
        });
        if let Err(error) = result {
            p.check()?;
            p.cleanup(rel, Err(error));
            return Ok(false);
        }
        Ok(true)
    }

    pub(in crate::engine) fn can_copy_drive(&self, source: &Self) -> bool {
        self.address.protocol == Protocol::Drive
            && source.address.protocol == Protocol::Drive
            && self.address.user.split(':').next() == source.address.user.split(':').next()
    }

    // Read the shortcut itself, never its referent. The resource key is
    // requested afresh for restores and is scoped to this one creation.
    pub(super) fn stage_drive_shortcut(
        &self,
        source: &Self,
        from: &Path,
        path: &str,
        stamp: &Stamp,
    ) -> Result<Stamp> {
        ensure!(
            source.direct && self.direct && !source.address.shortcuts && !self.address.shortcuts,
            "Drive 两侧都需要启用保留链接"
        );
        let target = stamp.link_target().context("缺少快捷方式目标")?;
        let src = source.path(from)?;
        let resource = source.with_retry(|client| {
            let Client::Drive(d) = client else {
                bail!("需要 Drive 快捷方式来源")
            };
            let alias = d.find_fresh(&src)?.context("Drive 快捷方式来源已消失")?;
            let actual = alias.stamp(true, false)?.context("Drive 快捷方式已改变")?;
            ensure!(
                actual.matches_drive(stamp) && actual.modified == stamp.modified,
                "Drive 快捷方式已改变，请重新比较"
            );
            // Other accounts must have their own access to the target.
            if !self.can_copy_drive(source) {
                return Ok(None);
            }
            alias
                .shortcut_details
                .and_then(|link| link.target_resource_key)
                .map(|key| resource_value(target, &key))
                .transpose()
        })?;
        self.with(|client| {
            let Client::Drive(d) = client else {
                bail!("需要 Drive 快捷方式目标")
            };
            d.shortcut(path, target, stamp.modified, resource)
        })
    }

    pub(in crate::engine) fn stage_drive_copy(
        &self,
        source: &Self,
        from: &Path,
        to: &Path,
        expected: &Stamp,
        verify: bool,
        p: &Progress,
    ) -> Result<Stamp> {
        p.check()?;
        ensure!(self.can_copy_drive(source), "Drive 云端复制需要相同账号");
        if expected.document.is_some() {
            ensure!(
                self.address.documents && source.address.documents,
                "请在两侧启用 Google 在线文档"
            );
            ensure!(
                !verify && expected.hash.is_none(),
                "Google 在线文档不支持逐字节写后校验"
            );
            ensure!(expected.verified_receipt(), "缺少 Drive 来源文档版本号");
        }
        let src = source.path(from)?;
        let dst = self.path(to)?;
        let (item, resource) = source.with_retry(|client| {
            let Client::Drive(d) = client else {
                bail!("需要 Drive 来源")
            };
            let item = d.copy_source(&src, expected)?;
            let resource = d.resource_header(&item.id);
            Ok((item, resource))
        })?;
        let mut saved = match self.with(|client| {
            let Client::Drive(d) = client else {
                bail!("需要 Drive 目标")
            };
            d.copy_file(&item, &dst, resource)
        }) {
            Ok(saved) => saved,
            Err(err) => {
                if let Some(parent) = to.parent()
                    && !parent.as_os_str().is_empty()
                {
                    self.invalidate_verified_dir(parent);
                }
                return Err(err);
            }
        };

        if verify || expected.hash.is_some() {
            let _verify = p.verifying();
            let digest = match expected.hash {
                Some(hash) => hash,
                None => source.download_digest(from, expected.size, p)?,
            };
            ensure!(
                self.download_digest(to, saved.size, p)? == digest,
                "Drive 云端副本内容校验失败"
            );
            saved.hash = Some(digest);
            p.verified.fetch_add(saved.size, Relaxed);
        }
        Ok(saved)
    }
}

struct ChunkReader<'a> {
    slice: &'a [u8],
    pos: usize,
    p: &'a Progress,
}
impl Read for ChunkReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.p.check().map_err(std::io::Error::other)?;
        let avail = &self.slice[self.pos..];
        if avail.is_empty() {
            return Ok(0);
        }
        let n = avail.len().min(buf.len()).min(64 * 1024);
        buf[..n].copy_from_slice(&avail[..n]);
        self.pos += n;
        Ok(n)
    }
}

struct UploadReader<'a> {
    counter: &'a AtomicU64,
    file: &'a mut dyn Read,
    p: &'a Progress,
    remaining: u64,
    hash: twox_hash::XxHash3_128,
    source_err: Option<std::io::Error>,
}
impl Read for UploadReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.p.check().map_err(std::io::Error::other)?;
        let n = self.remaining.min(buf.len() as u64) as usize;
        if n == 0 {
            return Ok(0);
        }
        let n = match self.file.read(&mut buf[..n]) {
            Ok(n) => n,
            Err(err) => {
                let saved = match err.raw_os_error() {
                    Some(code) => std::io::Error::from_raw_os_error(code),
                    None => std::io::Error::new(err.kind(), err.to_string()),
                };
                self.source_err = Some(saved);
                return Err(err);
            }
        };
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        self.remaining -= n as u64;
        self.counter.fetch_add(n as u64, Relaxed);
        self.hash.write(&buf[..n]);
        Ok(n)
    }
}

#[cfg(test)]
pub(super) mod tests;
