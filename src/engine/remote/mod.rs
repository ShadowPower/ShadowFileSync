//! Remote file systems. Session pools live only for a comparison
//! and its confirmed run. A failed control connection is never reused.
use super::*;
use chrono::{DateTime, NaiveDateTime, Utc};
use std::{
    collections::HashSet,
    io::{BufRead, Seek},
    net::{SocketAddr, TcpStream, ToSocketAddrs},
    sync::{LazyLock, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard},
};

pub(super) trait RwLockExt<T> {
    fn read_ok(&self) -> RwLockReadGuard<'_, T>;
    fn write_ok(&self) -> RwLockWriteGuard<'_, T>;
}
impl<T> RwLockExt<T> for RwLock<T> {
    fn read_ok(&self) -> RwLockReadGuard<'_, T> {
        self.read().unwrap_or_else(|e| e.into_inner())
    }
    fn write_ok(&self) -> RwLockWriteGuard<'_, T> {
        self.write().unwrap_or_else(|e| e.into_inner())
    }
}
use suppaftp::{RustlsFtpStream as Ftp, Status, types::FileType};

mod creation;
mod ftp_pool;
mod lease;
pub(super) use creation::{CreatedParents, RootCreation};
mod write;
pub(super) use lease::Lease;
pub(super) use write::random_name as temporary_name;

mod drive;
pub mod mtp;
pub(in crate::engine) mod peer;
pub(super) use drive::DrivePath;
#[cfg(test)]
pub(super) use drive::tests::{workspace_auth_server, workspace_entry, workspace_server};
mod oauth;
pub(crate) use oauth::Grant;
mod sftp;
pub(crate) const DEFAULT_SFTP_CHANNELS: u32 = 8;
enum Client {
    Ftp(Box<Ftp>),
    Sftp(sftp::Channel),
    Drive(drive::Drive),
    Mtp(mtp::Mtp),
}
#[derive(Default, PartialEq, Eq, Copy, Clone, Debug)]
pub enum Protocol {
    #[default]
    Ftp,
    Sftp,
    Drive,
    Mtp,
    Peer,
}
fn scheme(text: &str) -> Option<(Protocol, usize)> {
    [
        (Protocol::Ftp, "ftp://"),
        (Protocol::Sftp, "sftp://"),
        (Protocol::Drive, "gdrive:"),
        (Protocol::Mtp, "mtp:"),
        (Protocol::Peer, "peer://"),
    ]
    .into_iter()
    .find(|(_, prefix)| {
        text.trim_start()
            .get(..prefix.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
    })
    .map(|(kind, prefix)| (kind, prefix.len()))
}
pub(crate) fn direct_links(paths: [&str; 2]) -> bool {
    // Unix and SFTP both store the UTF-8 target text. Windows also
    // needs a directory flag, while Drive shortcuts reference object IDs.
    if !paths.iter().any(|path| is_remote(path)) {
        return false;
    }
    let mut protocol = None;
    paths
        .into_iter()
        .filter(|path| !path.is_empty())
        .all(|path| {
            if !is_remote(path) {
                return cfg!(unix) && *protocol.get_or_insert(Protocol::Sftp) == Protocol::Sftp;
            }
            Address::parse(path).is_ok_and(|a| {
                !a.shortcuts
                    && !matches!(a.protocol, Protocol::Ftp | Protocol::Mtp | Protocol::Peer)
                    && *protocol.get_or_insert(a.protocol) == a.protocol
            })
        })
}
pub(super) fn validate_documents(paths: [&str; 2], comparison: Compare) -> Result<()> {
    let mut count = 0;
    let mut account = None;
    for path in paths {
        if matches!(scheme(path), Some((Protocol::Drive, _))) {
            let addr = Address::parse(path)?;
            if addr.documents {
                let email = addr.user.split(':').next().unwrap();
                ensure!(
                    account.get_or_insert_with(|| email.to_owned()) == email,
                    "同步 Google 在线文档需要使用同一账号"
                );
                count += 1;
            }
        }
    }
    if count == 0 {
        return Ok(());
    }
    ensure!(
        count == 2 || paths.contains(&""),
        "同步 Google 在线文档需要两侧都启用在线文档"
    );
    ensure!(
        paths.contains(&"") || comparison == Compare::Time,
        "Google 在线文档无法按内容或仅按大小比较，请使用时间与大小"
    );
    Ok(())
}

pub fn is_remote(text: &str) -> bool {
    scheme(text).is_some()
}
pub fn redact(text: &str) -> std::borrow::Cow<'_, str> {
    let Some((kind, start)) = scheme(text) else {
        return text.into();
    };
    let trimmed = text.trim_start();
    // Locate inline `user:pass@` even when the password itself contains `/`, `\`, or `|`.
    let inline_login: Option<(&str, usize)> =
        if matches!(kind, Protocol::Drive | Protocol::Mtp | Protocol::Peer) {
            None
        } else {
            let rest = &trimmed[start..];
            let base_first = rest.split('|').next().unwrap_or(rest);
            let auth = base_first.split(['/', '\\']).next().unwrap_or(base_first);
            if let Some((u, _)) = auth.rsplit_once('@') {
                u.split_once(':').map(|(user, _)| (user, u.len()))
            } else if !auth.starts_with('[')
                && let Some((user, after_colon)) = auth.split_once(':')
                && !user.is_empty()
                && !(after_colon.chars().all(|c| c.is_ascii_digit()) && !after_colon.is_empty())
                && let Some(at_rel) = rest[user.len() + 1..].find('@')
            {
                Some((user, user.len() + 1 + at_rel))
            } else {
                None
            }
        };
    let tail_start = inline_login.map(|(_, len)| start + len).unwrap_or(start);
    let mut parts = trimmed[tail_start..].split('|');
    let after_auth = parts.next().unwrap_or("");
    let has_pass64 = parts
        .clone()
        .any(|v| v.trim_start().to_ascii_lowercase().starts_with("pass64="));
    if inline_login.is_none() && !has_pass64 {
        return text.into();
    }
    let mut result = if let Some((user, _)) = inline_login {
        format!("{}{user}{after_auth}", &trimmed[..start])
    } else {
        format!("{}{after_auth}", &trimmed[..start])
    };
    for part in parts {
        if !part
            .trim_start()
            .to_ascii_lowercase()
            .starts_with("pass64=")
        {
            result.push('|');
            result.push_str(part);
        }
    }
    result.into()
}
pub fn is_path(path: &Path) -> bool {
    path.to_str().is_some_and(is_remote)
}

#[derive(Default, PartialEq, Eq, Clone, Copy)]
pub enum Auth {
    #[default]
    Password,
    Key,
    Agent,
}

#[derive(Clone)]
pub struct Address {
    pub protocol: Protocol,
    pub auth: Auth,
    pub key_file: String,
    pub compress: bool,
    pub shortcuts: bool,
    pub documents: bool,
    pub channels: Option<u32>,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub folder: String,
    pub tls: bool,
    pub timeout: u32,
}
impl Default for Address {
    fn default() -> Self {
        Self {
            protocol: Protocol::Ftp,
            auth: Auth::Password,
            key_file: String::new(),
            compress: false,
            shortcuts: false,
            documents: false,
            channels: None,
            host: String::new(),
            port: 21,
            user: "anonymous".into(),
            folder: "/".into(),
            tls: true,
            timeout: 15,
        }
    }
}
fn clean(text: &str) -> bool {
    !text.chars().any(char::is_control)
}
pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && clean(name)
        && !name.contains(['/', '\\'])
        && !matches!(name, "." | "..")
        && Path::new(name).file_name() == Some(std::ffi::OsStr::new(name))
        && (!cfg!(windows) || (!name.contains(':') && !name.ends_with([' ', '.'])))
}
impl Address {
    // Resolve only calendar macros in the folder. Preserve escaped account
    // names and connection options, and never send environment values.
    pub(in crate::engine) fn at(text: &str, at: crate::paths::Instant) -> Result<Self> {
        let mut address = Self::parse(text)?;
        address.expand_folder(at)?;
        Ok(address)
    }
    fn expand_folder(&mut self, at: crate::paths::Instant) -> Result<()> {
        if self.folder.contains('%') {
            let folder = crate::paths::expand_macros(&self.folder, at, false)?;
            let segs_ok = folder
                .trim_start_matches('/')
                .split('/')
                .enumerate()
                .all(|(i, s)| {
                    if i == 0
                        && self.protocol == Protocol::Peer
                        && s.len() == 2
                        && s.as_bytes()[0].is_ascii_alphabetic()
                        && s.as_bytes()[1] == b':'
                    {
                        true
                    } else {
                        valid_name(s)
                    }
                });
            ensure!(
                !folder.contains('|')
                    && folder.matches('/').count() == self.folder.matches('/').count()
                    && segs_ok,
                "远程目录变量展开后无效"
            );
            self.folder = folder;
        }
        Ok(())
    }

    pub fn parse(text: &str) -> Result<Self> {
        let (protocol, start) = scheme(text).context("远程地址格式错误")?;
        ensure!(clean(text), "远程地址包含控制字符");
        if protocol == Protocol::Drive {
            return drive::parse(&text.trim()[start..]);
        }
        if protocol == Protocol::Peer {
            let mut parts = text.trim()[start..].split('|');
            let raw_loc = parts.next().unwrap_or("").trim();
            let (device_id, rest_folder) = match raw_loc.split_once('/') {
                Some((id, rest)) => (id.trim(), format!("/{}", rest.trim_start_matches('/'))),
                None => (raw_loc, "/".to_owned()),
            };
            ensure!(
                !device_id.is_empty()
                    && device_id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
                "请指定有效的联机设备标识"
            );
            ensure!(
                !rest_folder.split('/').any(|s| s == ".."),
                "联机远程路径不能包含 .."
            );
            let mut addr = Self {
                protocol: Protocol::Peer,
                host: device_id.to_owned(),
                user: String::new(),
                folder: rest_folder,
                tls: true,
                ..Self::default()
            };
            for option in parts {
                if let Some(value) = option.strip_prefix("timeout=") {
                    addr.timeout = value.parse().context("超时时间格式错误")?;
                    ensure!((1..=600).contains(&addr.timeout), "超时时间超出范围");
                } else if !option.is_empty() {
                    bail!("不支持的联机路径选项：{option}");
                }
            }
            return Ok(addr);
        }
        if protocol == Protocol::Mtp {
            let mut parts = text.trim()[start..].split('|');
            let raw_loc = parts.next().unwrap_or("");
            let body = raw_loc.replace('\\', "/");
            let trimmed = body.trim_start_matches('/');
            let mut segs = trimmed.split('/');
            let device = segs.next().unwrap_or("").trim();
            let storage = segs.next().unwrap_or("").trim();
            ensure!(!device.is_empty(), "请指定 MTP 设备名称");
            let rest: Vec<&str> = segs.filter(|s| !s.is_empty()).collect();
            ensure!(
                rest.iter().all(|s| valid_name(s)),
                "MTP 远程路径不能越过目录边界"
            );
            let folder = if rest.is_empty() {
                "/".to_owned()
            } else {
                format!("/{}", rest.join("/"))
            };
            let mut addr = Self {
                protocol: Protocol::Mtp,
                host: device.to_owned(),
                user: storage.to_owned(),
                folder,
                tls: false,
                ..Self::default()
            };
            for option in parts {
                if let Some(value) = option.strip_prefix("timeout=") {
                    addr.timeout = value.parse().context("超时时间格式错误")?;
                    ensure!((1..=600).contains(&addr.timeout), "超时时间超出范围");
                } else if !option.is_empty() {
                    bail!("不支持的 MTP 连接选项：{option}");
                }
            }
            return Ok(addr);
        }
        let mut parts = text.trim_start()[start..].split('|');
        let location = parts.next().unwrap().trim_end();
        let (authority, folder) = location.split_once('/').unwrap_or((location, ""));
        ensure!(
            protocol != Protocol::Sftp || authority.contains('@'),
            "请指定 SFTP 用户名"
        );
        let (user, server) = authority
            .rsplit_once('@')
            .unwrap_or(("anonymous", authority));
        ensure!(
            !user.contains([':', '@']) && !user.is_empty(),
            "请在远程连接设置中输入密码，不要写入路径"
        );
        let mut addr = Self {
            protocol,
            port: if protocol == Protocol::Sftp { 22 } else { 21 },
            tls: false,
            user: user
                .replace("%40", "@")
                .replace("%3A", ":")
                .replace("%3a", ":")
                .replace("%25", "%"),
            ..Self::default()
        };
        if let Some(ip) = server.strip_prefix('[') {
            let (ip, port) = ip.split_once(']').context("IPv6 地址缺少右括号")?;
            addr.host = ip.parse::<std::net::Ipv6Addr>()?.to_string();
            if !port.is_empty() {
                addr.port = port
                    .strip_prefix(':')
                    .context("远程端口格式错误")?
                    .parse()?;
            }
        } else if let Ok(ip) = server.parse::<std::net::Ipv6Addr>() {
            addr.host = ip.to_string();
        } else if let Some((host, port)) = server.split_once(':') {
            addr.host = host.to_ascii_lowercase();
            addr.port = port.parse().context("远程端口格式错误")?;
        } else {
            addr.host = server.to_ascii_lowercase();
        }
        ensure!(
            !addr.host.is_empty()
                && !addr.host.contains([' ', '\\', '%', '#', '?'])
                && addr.port != 0,
            "请检查远程主机和端口"
        );
        let folder = folder.trim_matches('/');
        ensure!(
            folder.is_empty() || folder.split('/').all(valid_name),
            "远程路径不能越过目录边界"
        );
        addr.folder = format!("/{folder}");
        for raw_opt in parts {
            let trimmed_start = raw_opt.trim_start();
            if protocol == Protocol::Sftp
                && let Some(key_path) = trimmed_start.strip_prefix("keyfile=")
                && addr.auth == Auth::Password
            {
                addr.auth = Auth::Key;
                addr.key_file = key_path.to_owned();
                ensure!(!addr.key_file.is_empty(), "请选择 SFTP 密钥文件");
                continue;
            }
            match raw_opt.trim() {
                "ssl" if protocol == Protocol::Ftp => addr.tls = true,
                "pwprompt" | "" => (),
                "zlib" if protocol == Protocol::Sftp => addr.compress = true,
                "agent" if protocol == Protocol::Sftp && addr.auth == Auth::Password => {
                    addr.auth = Auth::Agent
                }
                opt if protocol == Protocol::Sftp && opt.starts_with("chan=") => {
                    let n = opt[5..].parse::<u32>()?;
                    ensure!(n > 0, "SFTP 通道数无效");
                    addr.channels = Some(n);
                }
                opt if protocol == Protocol::Sftp
                    && (opt.starts_with("con=") || opt.starts_with("cpc=")) =>
                {
                    opt.split_once('=').unwrap().1.parse::<u32>()?;
                }
                opt if opt.starts_with("timeout=") => {
                    addr.timeout = opt[8..].parse()?;
                    ensure!(
                        (1..=600).contains(&addr.timeout),
                        "远程超时应为 1 至 600 秒"
                    );
                }
                _ => bail!("远程路径含不支持的选项，密码请通过连接设置单独输入"),
            }
        }
        Ok(addr)
    }
    pub fn account(&self) -> String {
        if self.protocol == Protocol::Drive {
            return self.user.clone();
        }
        if self.protocol == Protocol::Peer {
            return self.host.clone();
        }
        if self.protocol == Protocol::Mtp {
            return if self.user.is_empty() {
                self.host.clone()
            } else {
                format!("{}/{}", self.host, self.user)
            };
        }
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        format!(
            "{}@{host}:{}",
            self.user
                .replace('%', "%25")
                .replace('@', "%40")
                .replace(':', "%3A"),
            self.port
        )
    }
    pub fn uri(&self) -> String {
        if self.protocol == Protocol::Mtp {
            // Preserve the empty storage slot (`mtp:/<device>//<path>`) when
            // `user` is blank and `folder` is non-root so round-trip parsing
            // never misinterprets the first folder segment as a storage name.
            return if self.user.is_empty() {
                if self.folder == "/" {
                    format!("mtp:/{}/", self.host)
                } else {
                    format!("mtp:/{}/{}", self.host, self.folder)
                }
            } else {
                format!("mtp:/{}/{}{}", self.host, self.user, self.folder)
            };
        }
        let prefix = match self.protocol {
            Protocol::Ftp => "ftp://",
            Protocol::Sftp => "sftp://",
            Protocol::Drive => "gdrive:/",
            Protocol::Mtp => "mtp:/",
            Protocol::Peer => "peer://",
        };
        format!("{prefix}{}{}", self.account(), self.folder)
    }
    pub fn phrase(&self) -> String {
        let mut s = self.uri();
        if self.protocol == Protocol::Ftp && self.tls {
            s.push_str("|ssl");
        }
        if self.shortcuts {
            s.push_str("|shortcuts");
        }
        if self.documents {
            s.push_str("|documents");
        }
        if self.timeout != 15 {
            s.push_str(&format!("|timeout={}", self.timeout));
        }
        if self.protocol == Protocol::Sftp {
            if let Some(n) = self.channels {
                s.push_str(&format!("|chan={n}"));
            }
            if self.compress {
                s.push_str("|zlib");
            }
            match self.auth {
                Auth::Key => s.push_str(&format!("|keyfile={}", self.key_file)),
                Auth::Agent => s.push_str("|agent"),
                Auth::Password => (),
            }
        }
        if !matches!(
            self.protocol,
            Protocol::Drive | Protocol::Mtp | Protocol::Peer
        ) && self.auth != Auth::Agent
            && !self.anonymous()
        {
            s.push_str("|pwprompt");
        }
        s
    }
    fn anonymous(&self) -> bool {
        matches!(self.protocol, Protocol::Mtp | Protocol::Peer)
            || (self.protocol == Protocol::Ftp && self.user == "anonymous")
    }
    pub fn key(&self) -> String {
        if self.protocol == Protocol::Peer {
            return format!("peer:{}", self.host);
        }
        if self.protocol == Protocol::Drive {
            return format!("gdrive:{}", self.account());
        }
        if self.protocol == Protocol::Mtp {
            return format!("mtp:{}", self.account());
        }
        if self.protocol == Protocol::Sftp {
            let mut key = format!("sftp://{}", self.account());
            match self.auth {
                Auth::Password => (),
                Auth::Agent => key.push_str("|agent"),
                Auth::Key => key.push_str(&format!("|keyfile={}", self.key_file)),
            }
            return key;
        }
        format!("{}|{}", self.account(), self.tls)
    }
}

const REMOTE_KEYRING_SERVICE: &str = "shadowfilesync-remote";

fn parse_multi_account_json(raw: &str, key: &str) -> Option<String> {
    serde_json::from_str::<HashMap<String, String>>(raw)
        .ok()
        .and_then(|map| map.get(key).cloned())
}

fn env_multi_account_secret(key: &str, auth: Auth) -> Option<String> {
    if let Ok(raw) = std::env::var("SFS_REMOTE_ACCOUNTS")
        && let Some(secret) = parse_multi_account_json(&raw, key)
        && (auth != Auth::Password || !secret.is_empty())
    {
        return Some(secret);
    }
    for i in 1..=16 {
        let acct_var = format!("SFS_FTP_ACCOUNT_{i}");
        if std::env::var(&acct_var).is_ok_and(|v| v == key) {
            let pw_var = format!("SFS_FTP_PASSWORD_{i}");
            if let Ok(secret) = std::env::var(&pw_var) {
                if auth != Auth::Password || !secret.is_empty() {
                    return Some(secret);
                }
            } else if auth != Auth::Password {
                return Some(String::new());
            }
        }
    }
    None
}

pub(super) static KEYRING_LOCK: LazyLock<Mutex<()>> = LazyLock::new(Default::default);
static KEYRING_PENDING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static KEYRING_QUEUE: LazyLock<std::sync::mpsc::Sender<Box<dyn FnOnce() + Send + 'static>>> =
    LazyLock::new(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Box<dyn FnOnce() + Send + 'static>>();
        let _ = std::thread::Builder::new()
            .name("sfs-keyring".into())
            .spawn(move || {
                while let Ok(task) = rx.recv() {
                    task();
                }
            });
        tx
    });

/// Run persistent OS keyring mutations in strict FIFO order so a clear
/// followed immediately by a save can never be reordered by thread scheduling.
pub(crate) fn enqueue_keyring(task: impl FnOnce() + Send + 'static) {
    KEYRING_PENDING.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let sent = KEYRING_QUEUE.send(Box::new(move || {
        struct PendingGuard;
        impl Drop for PendingGuard {
            fn drop(&mut self) {
                KEYRING_PENDING.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let _guard = PendingGuard;
        task();
    }));
    if sent.is_err() {
        KEYRING_PENDING.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

pub(super) fn flush_keyring_queue() {
    if KEYRING_PENDING.load(std::sync::atomic::Ordering::SeqCst) == 0 {
        return;
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(0);
    if KEYRING_QUEUE
        .send(Box::new(move || {
            let _ = tx.send(());
        }))
        .is_ok()
    {
        let _ = rx.recv_timeout(Duration::from_secs(5));
    }
}

fn keyring_entry(key: &str) -> Option<keyring::Entry> {
    if std::env::var_os("SFS_IGNORE_KEYRING").is_some() {
        return None;
    }
    keyring::Entry::new(REMOTE_KEYRING_SERVICE, key).ok()
}

impl Address {
    pub fn save_secret_to_keyring(&self, secret: &str) -> Result<()> {
        if matches!(
            self.protocol,
            Protocol::Drive | Protocol::Mtp | Protocol::Peer
        ) {
            return Ok(());
        }
        let _guard = KEYRING_LOCK.lock_ok();
        let entry = keyring::Entry::new(REMOTE_KEYRING_SERVICE, &self.key())
            .context("无法访问系统凭据库")?;
        if secret.is_empty() && self.auth == Auth::Password {
            let _ = entry.delete_credential();
            return Ok(());
        }
        entry
            .set_password(secret)
            .context("保存远程凭据到系统凭据库失败")
    }

    fn load_secret_from_keyring(&self) -> Option<String> {
        if matches!(
            self.protocol,
            Protocol::Drive | Protocol::Mtp | Protocol::Peer
        ) {
            return None;
        }
        flush_keyring_queue();
        let _guard = KEYRING_LOCK.lock_ok();
        let entry = keyring_entry(&self.key())?;
        let secret = entry.get_password().ok()?;
        if secret.is_empty() && self.auth == Auth::Password {
            return None;
        }
        SECRETS
            .lock_ok()
            .insert(self.key(), Credential::Text(secret.clone()));
        Some(secret)
    }

    pub fn remember(&self, password: String) {
        let mut secrets = SECRETS.lock_ok();
        if password.is_empty() && self.auth == Auth::Password {
            secrets.remove(&self.key());
        } else {
            secrets.insert(self.key(), Credential::Text(password));
        }
    }
    pub fn forget_memory(&self) {
        let mut secrets = SECRETS.lock_ok();
        secrets.remove(&self.key());
        if self.protocol == Protocol::Drive {
            secrets.remove(&format!("oauth:{}", self.oauth_key()));
            secrets.remove(&format!("oauth:{}", self.key()));
        }
    }
    pub fn forget_persisted(&self) -> Result<()> {
        let _guard = KEYRING_LOCK.lock_ok();
        if self.protocol != Protocol::Drive
            && let Some(entry) = keyring_entry(&self.key())
        {
            let _ = entry.delete_credential();
        }
        self.clear_google()
    }
    pub fn needs_password(&self) -> bool {
        let key = self.key();
        !self.anonymous()
            && !self.cached()
            && !(std::env::var("SFS_FTP_ACCOUNT").is_ok_and(|v| v == key)
                && (self.auth != Auth::Password || std::env::var_os("SFS_FTP_PASSWORD").is_some()))
            && env_multi_account_secret(&key, self.auth).is_none()
            && !self.restore_google().unwrap_or(false)
            && self.load_secret_from_keyring().is_none()
    }
    pub fn has_cached_credential(&self) -> bool {
        !self.anonymous() && self.cached()
    }
    fn cached(&self) -> bool {
        self.credential().is_some()
    }
    fn credential(&self) -> Option<Credential> {
        let secrets = SECRETS.lock_ok();
        let key = self.key();
        // OAuth consent covers a Google account. Manual access tokens stay
        // scoped to the specific location for which they were supplied.
        secrets
            .get(&key)
            .or_else(|| {
                if self.protocol != Protocol::Drive {
                    return None;
                }
                secrets
                    .get(&format!("oauth:{}", self.oauth_key()))
                    .or_else(|| secrets.get(&format!("oauth:{key}")))
            })
            .cloned()
    }
    fn password(&self) -> Result<String> {
        let saved = self.credential();
        if let Some(p) = saved {
            return match p {
                Credential::Text(text) => Ok(text),
                Credential::Google(grant) => grant.lock_ok().access(),
            };
        }
        if self.anonymous() {
            return Ok("anonymous@".into());
        }
        let key = self.key();
        if std::env::var("SFS_FTP_ACCOUNT").is_ok_and(|v| v == key) {
            if self.auth != Auth::Password && std::env::var_os("SFS_FTP_PASSWORD").is_none() {
                return Ok(String::new());
            }
            return std::env::var("SFS_FTP_PASSWORD").context("未设置 SFS_FTP_PASSWORD");
        }
        if let Some(secret) = env_multi_account_secret(&key, self.auth) {
            return Ok(secret);
        }
        if self.restore_google()? {
            let saved = self.credential();
            if let Some(Credential::Google(grant)) = saved {
                return grant.lock_ok().access();
            }
        }
        if let Some(secret) = self.load_secret_from_keyring() {
            return Ok(secret);
        }
        bail!(
            "请核准远程凭据，命令行请指定 SFS_FTP_ACCOUNT={} 和所需的 SFS_FTP_PASSWORD（或多账号 SFS_REMOTE_ACCOUNTS）",
            key
        )
    }
    fn connect(&self) -> Result<Client> {
        let token = self.password()?;
        match self.connect_with(token) {
            Ok(client) => Ok(client),
            Err(err) if self.protocol == Protocol::Drive && is_drive_401(&err) => {
                if let Some(Credential::Google(grant)) = self.credential()
                    && let Ok(refreshed) = grant.lock_ok().force_refresh()
                {
                    return self.connect_with(refreshed);
                }
                Err(err)
            }
            Err(err) => Err(err),
        }
    }
    pub fn browse(mut self, password: String) -> Result<Vec<String>> {
        self.expand_folder(chrono::Local::now())?;
        let server = if matches!(self.protocol, Protocol::Mtp | Protocol::Peer) {
            Remote::new(self)
        } else {
            let ftp =
                if password.is_empty() && (!self.needs_password() || self.auth == Auth::Password) {
                    self.connect()?
                } else {
                    self.connect_with(password)?
                };
            let server = Remote::new(self);
            server.idle.lock_ok().push((ftp, std::time::Instant::now()));
            server
        };
        let mut folders = server
            .list(Path::new(""), &Progress::default())?
            .into_iter()
            .filter_map(|(name, s)| {
                (s.is_some_and(|v| v.dir) && !filter::internal(Path::new(&name))).then_some(name)
            })
            .collect::<Vec<_>>();
        folders.sort_unstable();
        Ok(folders)
    }
    fn connect_with(&self, password: String) -> Result<Client> {
        ensure!(clean(&password), "密码含无效控制字符");
        let timeout = Duration::from_secs(self.timeout.into());
        if self.protocol == Protocol::Drive {
            return Ok(Client::Drive(drive::Drive::connect(
                self, password, timeout,
            )?));
        }
        if self.protocol == Protocol::Peer {
            bail!("联机设备请先在「设备联机」界面建立连接");
        }
        if self.protocol == Protocol::Mtp {
            return Ok(Client::Mtp(mtp::Mtp::connect(self)?));
        }
        let mut last_io_err = None;
        let mut connected = None;
        for addr in (self.host.as_str(), self.port).to_socket_addrs()? {
            match socket(addr, timeout) {
                Ok(stream) => {
                    connected = Some(stream);
                    break;
                }
                Err(err) => last_io_err = Some(err),
            }
        }
        let socket = match connected {
            Some(stream) => stream,
            None => match last_io_err {
                Some(err) => {
                    return Err(err).context("无法连接远程服务器，请检查地址和端口");
                }
                None => bail!("无法解析远程服务器地址"),
            },
        };
        // Keep adjacent short control writes off the delayed-ACK timer.
        socket.set_nodelay(true)?;
        if self.protocol == Protocol::Sftp {
            return Ok(Client::Sftp(sftp::connect(self, socket, password)?));
        }
        let peer = socket.peer_addr()?;
        let mut ftp = Ftp::connect_with_stream(socket)?;
        if self.tls {
            let tls = ftps_tls_connector()?;
            ftp = ftp
                .into_secure(tls, &self.host)
                .context("FTPS 连接或证书验证失败")?;
        }
        let mut ftp =
            ftp.passive_stream_builder(move |addr| socket_data(peer, addr.port(), timeout));
        ftp.set_passive_nat_workaround(true);
        if peer.is_ipv6() {
            ftp.set_mode(suppaftp::Mode::ExtendedPassive);
        }
        ftp.login(&self.user, &password)
            .context("FTP 登录失败，请检查用户和密码")?;
        // Request UTF-8 mode per RFC 2640 (best-effort; servers already in UTF-8
        // or without OPTS UTF8 support simply reply 500/502).
        let _ = ftp.custom_command("OPTS UTF8 ON", &[Status::CommandOk, Status::System]);
        ftp.transfer_type(FileType::Binary)?;
        Ok(Client::Ftp(Box::new(ftp)))
    }
}

#[derive(Clone)]
enum Credential {
    Text(String),
    Google(std::sync::Arc<Mutex<Grant>>),
}
static SECRETS: LazyLock<Mutex<HashMap<String, Credential>>> = LazyLock::new(Default::default);

fn ftps_root_certs() -> Result<std::sync::Arc<suppaftp::rustls::RootCertStore>> {
    static ROOTS: LazyLock<
        std::result::Result<std::sync::Arc<suppaftp::rustls::RootCertStore>, String>,
    > = LazyLock::new(|| {
        let loaded = rustls_native_certs::load_native_certs();
        let mut store = suppaftp::rustls::RootCertStore::empty();
        let (added, _) = store.add_parsable_certificates(loaded.certs);
        if added == 0 {
            return Err(format!(
                "无法加载系统 TLS 根证书（{}）",
                loaded
                    .errors
                    .first()
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "证书库为空".into())
            ));
        }
        Ok(std::sync::Arc::new(store))
    });
    ROOTS
        .as_ref()
        .map(std::sync::Arc::clone)
        .map_err(|msg| anyhow::anyhow!("{msg}"))
}

fn ftps_tls_connector() -> Result<suppaftp::RustlsConnector> {
    // Give each FTPS control connection its own ClientConfig so its in-memory
    // TLS session cache resumes that exact control session on every passive
    // data connection (required by vsftpd `require_ssl_reuse=YES`, FileZilla,
    // ProFTPD, Pure-FTPd).
    // Use `ring` to keep cross-platform builds free of CMake/NASM (`aws-lc-sys`).
    #[allow(deprecated)]
    let provider = suppaftp::rustls::crypto::ring::default_provider();
    let config =
        suppaftp::rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(provider))
            .with_safe_default_protocol_versions()
            .context("初始化 FTPS TLS 配置失败")?
            .with_root_certificates(ftps_root_certs()?)
            .with_no_client_auth();
    Ok(suppaftp::RustlsConnector::from(std::sync::Arc::new(config)))
}

fn socket(addr: SocketAddr, timeout: Duration) -> std::io::Result<TcpStream> {
    let stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    Ok(stream)
}
fn socket_data(
    mut peer: SocketAddr,
    port: u16,
    timeout: Duration,
) -> suppaftp::FtpResult<TcpStream> {
    peer.set_port(port);
    socket(peer, timeout).map_err(suppaftp::FtpError::ConnectionError)
}

fn is_drive_401(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<ureq::Error>(),
            Some(ureq::Error::StatusCode(401))
        )
    })
}

enum DriveAuth {
    Google {
        grant: std::sync::Arc<Mutex<Grant>>,
        token: String,
        header: ureq::http::HeaderValue,
        checked: std::time::Instant,
        checked_wall: SystemTime,
    },
    Static(ureq::http::HeaderValue),
    Unmanaged,
}

pub(crate) struct Remote {
    pub(super) address: Address,
    pub(super) archived: Mutex<Vec<(PathBuf, Stamp)>>,
    idle: ftp_pool::Idle,
    ftp_quota: Option<std::sync::Arc<ftp_pool::Quota>>,
    ftp_listings: write::FtpListings,
    creating: Mutex<HashMap<PathBuf, std::sync::Arc<Mutex<()>>>>,
    traversal: (Mutex<usize>, std::sync::Condvar),
    lease: RwLock<Option<String>>,
    pub(super) lock_disabled: AtomicBool,
    pub(super) direct: bool,
    shortcuts: drive::Targets,
    drive_stages: drive::Stages,
    drive_location: std::sync::OnceLock<(String, Option<String>)>,
    drive_http: std::sync::OnceLock<ureq::Agent>,
    drive_folders: drive::FolderCache,
    drive_auth: RwLock<Option<DriveAuth>>,
    pub(super) verified_dirs: RwLock<std::collections::BTreeSet<PathBuf>>,
    pub(super) sftp_symlink_first: std::sync::Arc<std::sync::OnceLock<bool>>,
    pub(in crate::engine) peer: Option<std::sync::Arc<peer::PeerRemote>>,
}
impl Remote {
    pub fn new(address: Address) -> Self {
        if address.protocol == Protocol::Mtp {
            mtp::register_remote(&address);
        }
        let peer = (address.protocol == Protocol::Peer)
            .then(|| std::sync::Arc::new(peer::PeerRemote::new(&address)));
        let idle = Default::default();
        let ftp_quota = (address.protocol == Protocol::Ftp)
            .then(|| ftp_pool::Quota::for_server(&address, &idle));
        Self {
            address,
            archived: Default::default(),
            idle,
            ftp_quota,
            ftp_listings: Default::default(),
            creating: Default::default(),
            traversal: (Mutex::new(0), std::sync::Condvar::new()),
            lease: Default::default(),
            lock_disabled: AtomicBool::new(false),
            direct: false,
            shortcuts: Default::default(),
            drive_stages: Default::default(),
            drive_location: Default::default(),
            drive_http: Default::default(),
            drive_folders: Default::default(),
            drive_auth: Default::default(),
            verified_dirs: Default::default(),
            sftp_symlink_first: Default::default(),
            peer,
        }
    }
    #[cfg(test)]
    pub(crate) fn test_peer_mkdir_exclusive(&self, rel: &Path) -> Result<()> {
        self.peer
            .as_ref()
            .context("not a peer remote")?
            .mkdir_exclusive(rel)
    }
    fn drive_auth_fresh(checked: std::time::Instant, checked_wall: SystemTime) -> bool {
        checked.elapsed() < Duration::from_secs(30)
            && checked_wall
                .elapsed()
                .is_ok_and(|d| d < Duration::from_secs(30))
    }
    fn force_refresh_drive_auth(
        &self,
        failed_header: Option<&ureq::http::HeaderValue>,
    ) -> Result<bool> {
        let mut guard = self.drive_auth.write_ok();
        let grant = match guard.as_mut() {
            Some(DriveAuth::Google { grant, header, .. }) => {
                if failed_header.is_some_and(|failed| failed != header) {
                    return Ok(true);
                }
                Some(grant.clone())
            }
            _ => match self.address.credential() {
                Some(Credential::Google(grant)) => Some(grant),
                _ => None,
            },
        };
        let Some(grant) = grant else {
            return Ok(false);
        };
        let next = {
            let mut g = grant.lock_ok();
            if let Some(failed) = failed_header
                && let Some(current) = g.fresh_access_token()
                && clean(current)
                && drive::bearer_header(current)
                    .ok()
                    .is_some_and(|h| h != *failed)
            {
                current.to_owned()
            } else {
                g.force_refresh()?
            }
        };
        ensure!(clean(&next), "密码含无效控制字符");
        let header = drive::bearer_header(&next)?;
        *guard = Some(DriveAuth::Google {
            grant,
            token: next,
            header,
            checked: std::time::Instant::now(),
            checked_wall: SystemTime::now(),
        });
        Ok(true)
    }
    fn connect_drive_auth(&self) -> Result<ureq::http::HeaderValue> {
        {
            let guard = self.drive_auth.read_ok();
            match guard.as_ref() {
                Some(DriveAuth::Google {
                    header,
                    checked,
                    checked_wall,
                    ..
                }) if Self::drive_auth_fresh(*checked, *checked_wall) => {
                    return Ok(header.clone());
                }
                Some(DriveAuth::Static(header)) => {
                    return Ok(header.clone());
                }
                _ => (),
            }
        }
        let mut guard = self.drive_auth.write_ok();
        match guard.as_mut() {
            Some(DriveAuth::Google {
                grant,
                token,
                header,
                checked,
                checked_wall,
            }) => {
                if Self::drive_auth_fresh(*checked, *checked_wall) {
                    return Ok(header.clone());
                }
                let next = grant.lock_ok().access()?;
                if next != *token {
                    ensure!(clean(&next), "密码含无效控制字符");
                    *header = drive::bearer_header(&next)?;
                    *token = next;
                }
                *checked = std::time::Instant::now();
                *checked_wall = SystemTime::now();
                return Ok(header.clone());
            }
            Some(DriveAuth::Static(header)) => return Ok(header.clone()),
            Some(DriveAuth::Unmanaged) | None => (),
        }
        if let Some(Credential::Google(grant)) = self.address.credential() {
            let token = grant.lock_ok().access()?;
            ensure!(clean(&token), "密码含无效控制字符");
            let header = drive::bearer_header(&token)?;
            *guard = Some(DriveAuth::Google {
                grant,
                token,
                header: header.clone(),
                checked: std::time::Instant::now(),
                checked_wall: SystemTime::now(),
            });
            return Ok(header);
        }
        let token = self.address.password()?;
        ensure!(clean(&token), "密码含无效控制字符");
        let header = drive::bearer_header(&token)?;
        if let Some(Credential::Google(grant)) = self.address.credential() {
            *guard = Some(DriveAuth::Google {
                grant,
                token,
                header: header.clone(),
                checked: std::time::Instant::now(),
                checked_wall: SystemTime::now(),
            });
        } else {
            *guard = Some(DriveAuth::Static(header.clone()));
        }
        Ok(header)
    }
    fn refresh_drive_auth(&self, d: &mut drive::Drive) -> Result<()> {
        {
            let guard = self.drive_auth.read_ok();
            match guard.as_ref() {
                Some(DriveAuth::Google {
                    header,
                    checked,
                    checked_wall,
                    ..
                }) if Self::drive_auth_fresh(*checked, *checked_wall) => {
                    d.set_auth(header.clone());
                    return Ok(());
                }
                Some(DriveAuth::Static(header)) => {
                    d.set_auth(header.clone());
                    return Ok(());
                }
                Some(DriveAuth::Unmanaged) => return Ok(()),
                _ => (),
            }
        }
        let mut guard = self.drive_auth.write_ok();
        match guard.as_mut() {
            Some(DriveAuth::Google {
                grant,
                token,
                header,
                checked,
                checked_wall,
            }) => {
                if !Self::drive_auth_fresh(*checked, *checked_wall) {
                    let next = grant.lock_ok().access()?;
                    if next != *token {
                        *header = drive::bearer_header(&next)?;
                        *token = next;
                    }
                    *checked = std::time::Instant::now();
                    *checked_wall = SystemTime::now();
                }
                d.set_auth(header.clone());
                return Ok(());
            }
            Some(DriveAuth::Static(header)) => {
                d.set_auth(header.clone());
                return Ok(());
            }
            Some(DriveAuth::Unmanaged) => return Ok(()),
            None => (),
        }
        if let Some(Credential::Google(grant)) = self.address.credential() {
            let token = grant.lock_ok().access()?;
            let header = drive::bearer_header(&token)?;
            d.set_auth(header.clone());
            *guard = Some(DriveAuth::Google {
                grant,
                token,
                header,
                checked: std::time::Instant::now(),
                checked_wall: SystemTime::now(),
            });
        } else {
            *guard = Some(DriveAuth::Unmanaged);
        }
        Ok(())
    }
    fn connect_client(&self) -> Result<Client> {
        if self.address.protocol == Protocol::Drive {
            let auth = self.connect_drive_auth()?;
            let timeout = Duration::from_secs(self.address.timeout.into());
            let http = self
                .drive_http
                .get_or_init(|| drive::make_agent(timeout))
                .clone();
            let client = match drive::Drive::connect_pooled(
                &self.address,
                auth.clone(),
                http.clone(),
                self.drive_location.get(),
                self.drive_folders.clone(),
            ) {
                Ok(client) => client,
                Err(err)
                    if is_drive_401(&err)
                        && self.force_refresh_drive_auth(Some(&auth)).unwrap_or(false) =>
                {
                    let auth = self.connect_drive_auth()?;
                    drive::Drive::connect_pooled(
                        &self.address,
                        auth,
                        http,
                        self.drive_location.get(),
                        self.drive_folders.clone(),
                    )?
                }
                Err(err) => return Err(err),
            };
            return Ok(Client::Drive(client));
        }
        self.address.connect()
    }
    fn checkout_client(&self) -> Result<Client> {
        let (cached, expired) = {
            let mut idle = self.idle.lock_ok();
            let now = std::time::Instant::now();
            let count =
                idle.partition_point(|(_, at)| now.duration_since(*at) >= Duration::from_secs(20));
            let expired: Vec<_> = idle.drain(..count).collect();
            (idle.pop(), expired)
        };
        // Drop expired clients (whose SFTP Drop may perform blocking network
        // shutdown I/O) outside `self.idle` so other workers and the lease
        // heartbeat thread are never starved.
        drop(expired);
        if let Some((mut client, returned_at)) = cached {
            // Probe FTP/SFTP connections idle >= 2s before handing them to callers
            // so server/NAT-closed sockets transparently reconnect instead of failing.
            let alive = if returned_at.elapsed() < Duration::from_secs(2) {
                true
            } else {
                match &mut client {
                    Client::Ftp(ftp) => ftp.noop().is_ok(),
                    Client::Sftp(ch) => match ch.lstat(Path::new("/")) {
                        Ok(_) => true,
                        Err(e) => !retry::sftp_interrupted(&e),
                    },
                    Client::Drive(_) | Client::Mtp(_) => true,
                }
            };
            if alive {
                Ok(client)
            } else {
                drop(client);
                self.connect_client()
            }
        } else {
            self.connect_client()
        }
    }

    fn with<T>(&self, f: impl FnOnce(&mut Client) -> Result<T>) -> Result<T> {
        self.with_client(false, f)
    }
    fn with_retry<T>(&self, f: impl FnMut(&mut Client) -> Result<T>) -> Result<T> {
        self.with_client_retry(false, f)
    }
    fn with_client_retry<T>(
        &self,
        listing: bool,
        mut f: impl FnMut(&mut Client) -> Result<T>,
    ) -> Result<T> {
        match self.with_client(listing, &mut f) {
            Err(err) if retry::is_drive_auth_refreshed(&err) => self.with_client(listing, f),
            other => other,
        }
    }
    fn with_client<T>(&self, listing: bool, f: impl FnOnce(&mut Client) -> Result<T>) -> Result<T> {
        if self.address.protocol == Protocol::Mtp {
            // Share and serialize MTP sessions across all Remote instances in this
            // process so concurrent operations, heartbeat renewals, and same-device
            // pairs never collide with exclusive USB interface claims.
            let mut lease = mtp::MtpLease::acquire(&self.address)?;
            let mut client = Client::Mtp(lease.take());
            let result = f(&mut client)?;
            let Client::Mtp(mtp) = client else {
                unreachable!()
            };
            lease.checkin(mtp);
            return Ok(result);
        }
        // Pool independent SFTP sessions up to `chan=N` so parallel workers do not
        // serialize on a single ssh2::Session mutex, and never hold a mutex across connect().
        struct TraversalPermit<'a>(&'a (Mutex<usize>, std::sync::Condvar));
        impl Drop for TraversalPermit<'_> {
            fn drop(&mut self) {
                let mut active = self.0.0.lock_ok();
                *active = active.saturating_sub(1);
                self.0.1.notify_one();
            }
        }
        let limit = self.address.channels.unwrap_or(DEFAULT_SFTP_CHANNELS) as usize;
        let _permit = if listing && self.address.protocol == Protocol::Sftp {
            let mut active = self.traversal.0.lock_ok();
            while *active >= limit {
                active = self
                    .traversal
                    .1
                    .wait(active)
                    .unwrap_or_else(|e| e.into_inner());
            }
            *active += 1;
            Some(TraversalPermit(&self.traversal))
        } else {
            None
        };
        let (_slot, mut client) = if let Some(quota) = &self.ftp_quota {
            let (slot, client) = quota.checkout(&self.idle, || self.checkout_client())?;
            (Some(slot), client)
        } else {
            (None, self.checkout_client()?)
        };
        if let Client::Drive(d) = &mut client {
            let location = self
                .drive_location
                .get_or_init(|| (d.root.clone(), d.drive_id.clone()));
            ensure!(
                location.0 == d.root && location.1 == d.drive_id,
                "Drive 位置已改变，请重新比较"
            );
            d.direct = self.direct;
            d.documents = self.address.documents;
            d.stages = self.drive_stages.clone();
            d.folders = self.drive_folders.clone();
            if self.address.shortcuts {
                d.targets = Some(self.shortcuts.clone());
            }
            self.refresh_drive_auth(d)?;
        }
        let result = match f(&mut client) {
            Ok(v) => v,
            Err(err) => {
                if self.address.protocol == Protocol::Drive
                    && is_drive_401(&err)
                    && !retry::is_drive_auth_refreshed(&err)
                    && self
                        .force_refresh_drive_auth(match &client {
                            Client::Drive(d) => Some(d.auth()),
                            _ => None,
                        })
                        .unwrap_or(false)
                {
                    return Err(anyhow::Error::new(retry::DriveAuthRefreshed(err)));
                }
                return Err(err);
            }
        };
        let overflow = {
            let mut idle = self.idle.lock_ok();
            const MAX_IDLE: usize = 16;
            let evicted = if idle.len() >= MAX_IDLE {
                Some(idle.remove(0))
            } else {
                None
            };
            idle.push((client, std::time::Instant::now()));
            evicted
        };
        drop(overflow);
        Ok(result)
    }
    fn path(&self, rel: &Path) -> Result<String> {
        let mut out = self.address.folder.clone();
        for part in rel.components() {
            let std::path::Component::Normal(name) = part else {
                bail!("远程相对路径无效")
            };
            let name = name.to_str().context("远程文件名不是 UTF-8")?;
            ensure!(
                valid_name(name)
                    && (self.address.protocol != Protocol::Drive || !name.contains('|')),
                "远程文件名无效"
            );
            if !out.ends_with('/') {
                out.push('/');
            }
            out.push_str(name);
        }
        Ok(out)
    }
    pub(in crate::engine) fn list_for_scan(
        &self,
        rel: &Path,
        p: &Progress,
    ) -> Result<Vec<(String, Option<Stamp>)>> {
        if let Some(peer) = &self.peer {
            return peer.list_cached_or_rpc(rel, p);
        }
        if !(self.address.shortcuts || self.direct && self.address.protocol == Protocol::Sftp) {
            return self.list(rel, p);
        }
        let path = self.path(rel)?;
        self.with_client_retry(true, |client| match client {
            Client::Sftp(c) => sftp::list(c, &path, sftp::LinkListing::Deferred, p),
            Client::Drive(d) => d.list_entries(&path, p, true),
            Client::Ftp(_) | Client::Mtp(_) => bail!("此协议不支持保留链接"),
        })
    }

    pub fn list(&self, rel: &Path, p: &Progress) -> Result<Vec<(String, Option<Stamp>)>> {
        if let Some(peer) = &self.peer {
            return peer.list_cached_or_rpc(rel, p);
        }
        let path = self.path(rel)?;
        self.with_client_retry(true, |ftp| {
            let ftp = match ftp {
                Client::Ftp(c) => c,
                Client::Sftp(c) => {
                    let links = if self.direct {
                        sftp::LinkListing::Direct
                    } else {
                        sftp::LinkListing::Exclude
                    };
                    return sftp::list(c, &path, links, p);
                }
                Client::Drive(c) => return c.list(&path, p),
                Client::Mtp(c) => return c.list(&path, p),
            };
            let (_, stream) = ftp
                .custom_data_command(
                    format!("MLSD {path}"),
                    &[Status::AboutToSend, Status::AlreadyOpen],
                )
                .with_context(|| format!("无法列出 FTP 目录 {path}，服务器需支持 MLSD"))?;
            let mut stream = std::io::BufReader::with_capacity(64 * 1024, stream);
            let mut entries = Vec::new();
            let mut line = String::new();
            loop {
                p.check()?;
                line.clear();
                if (&mut stream).take(65537).read_line(&mut line)? == 0 {
                    break;
                }
                ensure!(
                    line.ends_with('\n') && line.len() <= 65536,
                    "FTP 目录清单不完整"
                );
                if let Some(item) = parse_line(line.trim_end_matches(['\n', '\r']))? {
                    entries.push(item);
                }
            }
            ftp.close_data_connection(stream)?;
            Ok(entries)
        })
    }
    pub fn download(
        &self,
        rel: &Path,
        dst: &mut impl Write,
        limit: u64,
        p: &Progress,
    ) -> Result<Digest> {
        if let Some(peer) = &self.peer {
            p.check()?;
            return peer.download_to_writer(rel, dst, limit, p);
        }
        if self.address.protocol == Protocol::Mtp {
            p.check()?;
            let path = self.path(rel)?;
            return self.with(|client| {
                let Client::Mtp(device) = client else {
                    bail!("MTP 客户端类型不匹配")
                };
                device.download(&path, dst, limit, p)
            });
        }
        self.read_stream_with_progress(rel, p, |stream| {
            let (size, hash) = if self.address.protocol == Protocol::Sftp {
                sftp::pump_stream(stream, dst, limit, p, &p.read)?
            } else {
                pump(stream, dst, limit, p, &p.read)?
            };
            ensure!(size == limit, "远程文件大小与预览不一致，请重新比较");
            Ok(hash)
        })
    }
    pub(super) fn read_marker_prefix(
        &self,
        folder: &Path,
        name: &str,
        size: u64,
        prefix: &mut [u8],
        p: &Progress,
    ) -> Result<()> {
        p.check()?;
        if self.address.protocol == Protocol::Drive {
            let path = self.path(folder)?;
            return self.with_retry(|client| {
                let Client::Drive(drive) = client else {
                    unreachable!()
                };
                drive.open_marker(&path, name, p)?.read_exact(prefix)?;
                Ok(())
            });
        }
        let file = folder.join(name);
        // FTP must finish RETR before reusing the control connection. For
        // oversized markers discard a dedicated connection after the prefix.
        const MAX_POOLED: u64 = 64 * 1024;
        if let Some(peer) = &self.peer {
            let stamp = peer
                .stat(&file)?
                .with_context(|| format!("远程标记文件不存在：{}", file.display()))?;
            ensure!(!stamp.dir, "远程标记不是普通文件：{}", file.display());
            ensure!(stamp.size >= prefix.len() as u64, "远程标记文件大小已改变");
            // Stream via bounded pipe on a single lane so large files stop after
            // reading the prefix instead of downloading the whole file to `/tmp`.
            return Self::stream_peer_read(peer, &file, stamp.size, 1, p, |stream| {
                stream.read_exact(prefix)?;
                if stamp.size <= MAX_POOLED {
                    let tail =
                        std::io::copy(&mut stream.take(MAX_POOLED + 1), &mut std::io::sink())?;
                    ensure!(
                        tail + prefix.len() as u64 == stamp.size,
                        "远程标记文件大小已改变"
                    );
                }
                Ok(())
            });
        }
        let ftp = self.address.protocol == Protocol::Ftp;
        if ftp && size > MAX_POOLED {
            let (_slot, client) = self
                .ftp_quota
                .as_ref()
                .unwrap()
                .checkout(&self.idle, || self.checkout_client())?;
            let Client::Ftp(mut client) = client else {
                unreachable!()
            };
            client
                .retr_as_stream(self.path(&file)?)?
                .read_exact(prefix)?;
            return Ok(());
        }
        self.read_stream_with_progress(&file, p, |stream| {
            stream.read_exact(prefix)?;
            if ftp {
                let tail = std::io::copy(&mut stream.take(MAX_POOLED + 1), &mut std::io::sink())?;
                ensure!(tail + prefix.len() as u64 == size, "远程标记文件大小已改变");
            }
            Ok(())
        })
    }

    // A server may admit one control connection for both sides. Only
    // retry a Busy from acquiring the *inner* connection, before its first
    // file command. A failed STOR, rename or delete is never replayed here.
    pub(super) fn read_for_transfer<T>(
        &self,
        destination: &Remote,
        rel: &Path,
        size: u64,
        p: &Progress,
        mut send: impl FnMut(&mut (dyn Read + Send)) -> Result<T>,
    ) -> Result<T> {
        let (Some(source), Some(target)) = (&self.ftp_quota, &destination.ftp_quota) else {
            return self.read_stream_with_progress(rel, p, send);
        };
        enum Relay<T> {
            Complete(T),
            Staged(File),
        }
        let direct = !std::sync::Arc::ptr_eq(source, target) || source.can_stream_pair();
        let result = self.read_stream_with_progress(rel, p, |input| {
            if direct {
                match send(input) {
                    Ok(value) => return Ok(Relay::Complete(value)),
                    Err(error) if error.is::<ftp_pool::Busy>() => (),
                    Err(error) => return Err(error),
                }
            }
            // Retain this RETR if the second slot was unavailable. Only
            // file handles cross the boundary where the first slot returns.
            p.check()?;
            let mut file = tempfile::tempfile()?;
            let (read, _) = pump(input, &mut file, size, p, &p.read)?;
            ensure!(read == size, "远程文件大小与预览不一致，请重新比较");
            Ok(Relay::Staged(file))
        })?;
        match result {
            Relay::Complete(value) => Ok(value),
            Relay::Staged(mut file) => {
                file.rewind()?;
                p.check()?;
                send(&mut file)
            }
        }
    }

    fn stream_peer_read<T>(
        peer: &peer::PeerRemote,
        rel: &Path,
        expected_size: u64,
        lanes: usize,
        p: &Progress,
        f: impl FnOnce(&mut (dyn Read + Send)) -> Result<T>,
    ) -> Result<T> {
        stream_via_channel(
            |writer, stop| {
                let gp = sfs_peer::host::GroupAbortProgress::new(p, stop);
                peer.download_to_writer_with_progress(rel, writer, expected_size, lanes, &gp)?;
                Ok(())
            },
            f,
        )
    }

    pub(super) fn read_stream_with_progress<T>(
        &self,
        rel: &Path,
        p: &Progress,
        f: impl FnOnce(&mut (dyn Read + Send)) -> Result<T>,
    ) -> Result<T> {
        p.check()?;
        if let Some(peer) = &self.peer {
            let stamp = peer
                .stat(rel)?
                .with_context(|| format!("远程文件不存在：{}", rel.display()))?;
            ensure!(!stamp.dir, "远程来源不是普通文件：{}", rel.display());
            return Self::stream_peer_read(peer, rel, stamp.size, 4, p, f);
        }
        let path = self.path(rel)?;
        if self.address.protocol == Protocol::Mtp {
            // Release the single MTP transport permit before invoking `f`, so
            // callbacks like `restore_version` can upload back to the same MTP
            // remote without deadlocking on `self.traversal`.
            let mut file = self.with(|c| {
                let Client::Mtp(m) = c else {
                    bail!("MTP 客户端类型不匹配");
                };
                m.open(&path, p)
            })?;
            return f(&mut file);
        }
        if self.address.protocol == Protocol::Drive {
            let mut stream = self.with_retry(|client| {
                let Client::Drive(c) = client else {
                    unreachable!()
                };
                c.open(&path)
            })?;
            return f(&mut stream);
        }
        self.with(|ftp| {
            let ftp = match ftp {
                Client::Ftp(c) => c,
                Client::Sftp(c) => {
                    ensure!(
                        sftp::stat(c, &path, false)?.is_some_and(|v| !v.dir),
                        "SFTP 来源不是普通文件"
                    );
                    return f(&mut c.open_read(Path::new(&path))?);
                }
                Client::Drive(_) | Client::Mtp(_) => unreachable!(),
            };
            let mut stream = ftp
                .retr_as_stream(&path)
                .with_context(|| format!("无法下载 {path}"))?;
            let value = f(&mut stream)?;
            ftp.finalize_retr_stream(stream)?;
            Ok(value)
        })
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        if self.address.protocol == Protocol::Mtp {
            mtp::unregister_remote(&self.address);
        }
    }
}

thread_local! {
    static PUMP_BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn pump(
    input: &mut (impl Read + ?Sized),
    output: &mut impl Write,
    limit: u64,
    p: &Progress,
    counter: &AtomicU64,
) -> Result<(u64, Digest)> {
    pump_buffered(input, output, limit, p, counter, 256 * 1024)
}

fn pump_buffered(
    input: &mut (impl Read + ?Sized),
    output: &mut impl Write,
    limit: u64,
    p: &Progress,
    counter: &AtomicU64,
    capacity: u64,
) -> Result<(u64, Digest)> {
    let want = limit.clamp(1, capacity) as usize;
    PUMP_BUF.with(|cell| {
        // The larger SFTP windows live only for this transfer.
        let mut borrowed = (want <= 256 * 1024)
            .then(|| cell.try_borrow_mut().ok())
            .flatten();
        let mut fallback = Vec::new();
        let storage: &mut Vec<u8> = match borrowed.as_deref_mut() {
            Some(v) => v,
            None => &mut fallback,
        };
        if storage.len() < want {
            storage.resize(want, 0);
        }
        let buf = &mut storage[..want];
        let mut total = 0u64;
        let mut hash = twox_hash::XxHash3_128::new();
        loop {
            p.check()?;
            let n = loop {
                match input.read(buf) {
                    Ok(n) => break n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e).context(transfer::SourceRead),
                }
            };
            if n == 0 {
                break;
            }
            total += n as u64;
            ensure!(total <= limit, "传输中文件长度改变");
            output.write_all(&buf[..n])?;
            hash.write(&buf[..n]);
            counter.fetch_add(n as u64, Relaxed);
        }
        Ok((total, hash.finish_128().to_le_bytes()))
    })
}

// afs/ftp.cpp unique and afs/gdrive.cpp getGdriveFilePrint use zen::hashBinaryString<uint64_t>.
// Its FNV-1a step consumes a zero-padded machine word, not a single byte.
pub(super) fn remote_fingerprint(id: &str) -> FileId {
    let mut hash = 14695981039346656037u64;
    for block in id.as_bytes().chunks(8) {
        let mut word = [0u8; 8];
        word[..block.len()].copy_from_slice(block);
        hash = (hash ^ u64::from_le_bytes(word)).wrapping_mul(1099511628211);
    }
    std::num::NonZeroU64::new(hash)
}

enum PipeChunk {
    Data(Vec<u8>),
    Eof,
}

struct PipeWriter<'a> {
    tx: crossbeam_channel::Sender<PipeChunk>,
    stop: &'a AtomicBool,
}

impl Write for PipeWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.stop.load(std::sync::atomic::Ordering::Acquire) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "stream closed",
            ));
        }
        self.tx
            .send(PipeChunk::Data(buf.to_vec()))
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "stream closed"))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct PipeReader {
    rx: crossbeam_channel::Receiver<PipeChunk>,
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
    broken: bool,
}

impl Read for PipeReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            if self.pos < self.buf.len() {
                let n = (self.buf.len() - self.pos).min(out.len());
                out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
                self.pos += n;
                return Ok(n);
            }
            if self.eof {
                return Ok(0);
            }
            match self.rx.recv() {
                Ok(PipeChunk::Data(chunk)) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                Ok(PipeChunk::Eof) => {
                    self.eof = true;
                    return Ok(0);
                }
                Err(_) => {
                    self.broken = true;
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "远程文件流意外中断",
                    ));
                }
            }
        }
    }
}

fn stream_via_channel<T>(
    produce: impl FnOnce(&mut PipeWriter<'_>, &AtomicBool) -> Result<()> + Send,
    consume: impl FnOnce(&mut (dyn Read + Send)) -> Result<T>,
) -> Result<T> {
    let (tx, rx) = crossbeam_channel::bounded::<PipeChunk>(8);
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let producer = std::thread::Builder::new()
            .name("peer-read-stream".into())
            .spawn_scoped(scope, || -> Result<()> {
                let mut writer = PipeWriter { tx, stop: &stop };
                produce(&mut writer, &stop)?;
                let _ = writer.tx.send(PipeChunk::Eof);
                Ok(())
            })?;
        let mut reader = PipeReader {
            rx,
            buf: Vec::new(),
            pos: 0,
            eof: false,
            broken: false,
        };
        let consumer_res = consume(&mut reader);
        let saw_eof = reader.eof;
        let stream_broken = reader.broken;
        if !saw_eof {
            stop.store(true, std::sync::atomic::Ordering::Release);
        }
        drop(reader);
        let producer_res = producer
            .join()
            .map_err(|_| anyhow::anyhow!("远程读取线程意外中断"))?;
        match (consumer_res, producer_res) {
            (Ok(val), Ok(())) => Ok(val),
            (Ok(val), Err(_)) if !saw_eof && !stream_broken => Ok(val),
            (Ok(_), Err(prod_err)) => Err(prod_err),
            (Err(_), Err(prod_err)) if stream_broken => Err(prod_err),
            (Err(cons_err), _) => Err(cons_err),
        }
    })
}

#[test]
fn stream_via_channel_streams_full_aborts_early_and_propagates_errors() {
    // 1. Full stream without staging to disk.
    let out = stream_via_channel(
        |w, _| {
            for chunk in [b"hello ".as_slice(), b"world!"] {
                w.write_all(chunk)?;
            }
            Ok(())
        },
        |r| {
            let mut s = String::new();
            r.read_to_string(&mut s)?;
            Ok(s)
        },
    )
    .unwrap();
    assert_eq!(out, "hello world!");

    // 2. Early stop (bounded prefix read) cancels producer without draining a huge stream.
    let produced_chunks = std::sync::atomic::AtomicUsize::new(0);
    let prefix = stream_via_channel(
        |w, stop| {
            for _ in 0..10_000 {
                if stop.load(std::sync::atomic::Ordering::Acquire) {
                    bail!("aborted");
                }
                produced_chunks.fetch_add(1, Relaxed);
                w.write_all(&[b'x'; 4096])?;
            }
            Ok(())
        },
        |r| {
            let mut buf = [0u8; 43];
            r.read_exact(&mut buf)?;
            Ok(buf)
        },
    )
    .unwrap();
    assert_eq!(prefix, [b'x'; 43]);
    assert!(produced_chunks.load(Relaxed) < 32);

    // 3. Producer failure propagates the real producer error instead of false EOF.
    let err = stream_via_channel(
        |w, _| {
            w.write_all(b"partial")?;
            bail!("network_checksum_mismatch")
        },
        |r| {
            let mut buf = Vec::new();
            r.read_to_end(&mut buf)?;
            Ok(buf)
        },
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("network_checksum_mismatch"),
        "{err:#}"
    );
}

#[test]
fn remote_ids_match_reference_binary_string_hash() {
    // Values from the 14.13 zen/string_tools.h implementation on x86_64.
    for (id, want) in [
        ("file_1", 15827752730531213273u64),
        ("12345678", 5328416202895131900),
        ("1a-F83_d3bZ45-9_8", 3182603270958431231),
        ("1234567890123456", 5836981346934500031),
    ] {
        assert_eq!(remote_fingerprint(id).unwrap().get(), want);
    }
}

fn parse_line(line: &str) -> Result<Option<(String, Option<Stamp>)>> {
    parse_mlsx_line(line, false)
}

pub(super) fn parse_mlst_line(line: &str) -> Result<Stamp> {
    let (facts, _) = line
        .trim_start()
        .split_once(' ')
        .context("远程文件属性无效")?;
    let (_, stamp) =
        parse_mlsx_line(&format!("{facts} entry"), true)?.context("远程文件类型已改变")?;
    stamp.context("不能写入 远程特殊文件或链接")
}

fn parse_mlsx_line(line: &str, allow_nav_dir: bool) -> Result<Option<(String, Option<Stamp>)>> {
    let (facts, name) = line.split_once(' ').context("FTP 清单缺少文件名")?;
    let mut kind: Option<&str> = None;
    let mut raw_modified: Option<&str> = None;
    let mut raw_size: Option<&str> = None;
    let mut id = None;
    for pair in facts.split(';').filter(|v| !v.is_empty()) {
        let Some((k, v)) = pair.split_once('=') else {
            // Defer strict syntax check until we know this isn't an ignored entry
            // (e.g. a symlink whose OS.unix target contains `;`).
            if kind.is_some_and(|t| t.eq_ignore_ascii_case("file") || t.eq_ignore_ascii_case("dir"))
            {
                bail!("FTP 属性格式错误");
            }
            continue;
        };
        if k.eq_ignore_ascii_case("type") {
            ensure!(kind.is_none(), "FTP 返回重复的类型属性");
            kind = Some(v);
        } else if k.eq_ignore_ascii_case("size") {
            ensure!(raw_size.is_none(), "FTP 返回重复的大小属性");
            raw_size = Some(v);
        } else if k.eq_ignore_ascii_case("unique") {
            if !v.is_empty() {
                ensure!(id.is_none(), "FTP 返回重复的 unique 属性");
                id = remote_fingerprint(v);
            }
        } else if k.eq_ignore_ascii_case("modify") {
            ensure!(raw_modified.is_none(), "FTP 返回重复的时间属性");
            raw_modified = Some(v);
        }
    }
    let kind = kind.context("FTP 清单缺少类型")?;
    let nav_dir = kind.eq_ignore_ascii_case("cdir") || kind.eq_ignore_ascii_case("pdir");
    if nav_dir && !allow_nav_dir {
        return Ok(None);
    }
    ensure!(valid_name(name), "FTP 返回无效文件名");
    let dir = kind.eq_ignore_ascii_case("dir") || nav_dir;
    if !dir && !kind.eq_ignore_ascii_case("file") {
        return Ok(Some((name.into(), None)));
    }
    let parse_modify = |v: &str| -> Result<SystemTime> {
        let dt = NaiveDateTime::parse_from_str(v, "%Y%m%d%H%M%S%.f")?.and_utc();
        let secs = dt.timestamp();
        let nanos = dt.timestamp_subsec_nanos();
        ensure!(nanos < 1_000_000_000, "FTP 修改时间含不支持的闰秒");
        if secs >= 0 {
            SystemTime::UNIX_EPOCH
                .checked_add(Duration::new(secs as u64, nanos))
                .context("FTP 修改时间超出支持范围")
        } else {
            let abs_secs = secs.unsigned_abs();
            let before = if nanos == 0 {
                Duration::new(abs_secs, 0)
            } else {
                Duration::new(abs_secs.saturating_sub(1), 1_000_000_000 - nanos)
            };
            SystemTime::UNIX_EPOCH
                .checked_sub(before)
                .context("FTP 修改时间早于系统支持范围")
        }
    };
    let size = if dir {
        0
    } else {
        raw_size.context("FTP 清单缺少文件大小")?.parse::<u64>()?
    };
    let modified = if dir {
        raw_modified
            .and_then(|v| parse_modify(v).ok())
            .unwrap_or(SystemTime::UNIX_EPOCH)
    } else {
        parse_modify(raw_modified.context("FTP 清单缺少修改时间")?)?
    };
    let mut stamp = remote_stamp(dir, size, modified);
    // RFC 3659 only promises stability over one control connection.
    // Use it as a move candidate, never as proof of a completed operation.
    if !dir {
        stamp.file_id = id;
    }
    Ok(Some((name.into(), Some(stamp))))
}

#[test]
fn ftp_rejects_ambiguous_facts_and_unsupported_leap_seconds() {
    for facts in [
        "type=cdir;type=file;size=1;modify=20240101000000;",
        "type=file;size=1;Size=2;modify=20240101000000;",
        "type=file;size=1;modify=20240101000000;Modify=20240101000001;",
        "type=file;size=1;modify=19691231235960.5;",
    ] {
        assert!(parse_line(&format!("{facts} file")).is_err());
    }
}

pub(super) fn remote_stamp(dir: bool, size: u64, modified: SystemTime) -> Stamp {
    Stamp {
        dir,
        size,
        modified,
        file_id: None,
        hash: None,
        extra: None,
        seconds_only: true,
        document: None,
        foreign_link: false,
        compared_content: false,
    }
}

/// Keep the verified endpoint from the comparison. The display URI alone
/// omits connection options such as TLS and must never be used to reconnect.
#[derive(Clone)]
pub(crate) struct Snapshot {
    server: std::sync::Arc<Remote>,
    rel: PathBuf,
    stamp: Stamp,
    copy_root: Option<std::sync::Arc<same_file::Handle>>,
}
impl Snapshot {
    pub fn capture(pair: &PairState, row: &Row, side: usize) -> Option<Self> {
        Some(Self {
            server: pair.anchors[side].server.clone()?,
            rel: row.path(side).to_owned(),
            stamp: row.sides[side].clone()?,
            copy_root: None,
        })
    }
    #[cfg(test)]
    pub fn download(&self, dir: &Path, p: &Progress) -> Result<PathBuf> {
        self.clone().download_copy(dir, p)
    }
    pub fn download_copy(&mut self, dir: &Path, p: &Progress) -> Result<PathBuf> {
        ensure!(
            self.stamp.document.is_none(),
            "Google 在线文档不能下载为普通文件，请使用同账号 Drive 云端复制"
        );
        ensure!(
            !self.stamp.dir && self.stamp.extra().link.is_none(),
            "请用 Ctrl+T 复制远程目录，或选择文件打开"
        );
        self.server
            .validate(&self.rel, Some(&self.stamp), false, p)?;
        let dir = dir.canonicalize()?;
        self.copy_root = Some(std::sync::Arc::new(same_file::Handle::from_path(&dir)?));
        let path = dir.join(self.rel.file_name().context("缺少文件名")?);
        let mut f = File::create_new(&path)?;
        let digest = self
            .server
            .download(&self.rel, &mut f, self.stamp.size, p)?;
        ensure!(
            self.stamp.hash.is_none_or(|h| h == digest),
            "远程文件内容已变化"
        );
        self.server
            .validate(&self.rel, Some(&self.stamp), false, p)?;
        self.stamp.hash = Some(digest);
        Ok(path)
    }
}

// A missing remote directory has no handle to lock. Walk bottom-up from the
// requested path to find the nearest existing ancestor (avoiding top-down
// `lstat`/`MLST` on symlinked or 0711 intermediate directories like `/tmp` or
// `/home`), then verify the missing boundary against a directory listing.
pub(super) fn destination(
    mut address: remote::Address,
    p: &Progress,
) -> Result<(Address, PathBuf)> {
    if address.protocol == Protocol::Peer {
        p.check()?;
        let server = remote::Remote::new(address.clone());
        let peer = server.peer.as_ref().context("缺少联机远程实例")?;
        let info = peer.probe()?;
        if info.exists {
            ensure!(info.is_dir, "目标路径不是目录：{}", address.folder);
            address.folder = info.existing_ancestor.clone();
            return Ok((address, PathBuf::new()));
        }
        address.folder = info.existing_ancestor.clone();
        let suffix: PathBuf = info.missing_suffix.iter().collect();
        if let Some(missing_head) = info.missing_suffix.first() {
            let anc_server = remote::Remote::new(address.clone());
            let key = names::key(Path::new(missing_head));
            ensure!(
                !anc_server
                    .list(Path::new(""), p)?
                    .iter()
                    .any(|(name, _)| names::key(Path::new(name)) == key),
                "远程目录不可访问或存在同名项目"
            );
        }
        return Ok((address, suffix));
    }
    let requested = std::mem::replace(&mut address.folder, "/".into());
    let server = remote::Remote::new(address.clone());
    let path = Path::new(requested.trim_start_matches('/'));
    let parts: Vec<_> = path.iter().collect();
    let mut found_depth = 0usize;
    for depth in (1..=parts.len()).rev() {
        p.check()?;
        let candidate: PathBuf = parts[..depth].iter().collect();
        if let Some(item) = server.stat(&candidate)? {
            ensure!(item.dir, "目标的上级路径不是目录：{}", candidate.display());
            found_depth = depth;
            break;
        }
    }
    let parent: PathBuf = parts[..found_depth].iter().collect();
    if let Some(&missing_head) = parts.get(found_depth) {
        let key = names::key(Path::new(missing_head));
        ensure!(
            !server
                .list(&parent, p)?
                .iter()
                .any(|(name, _)| names::key(Path::new(name)) == key),
            "远程目录不可访问或存在同名项目"
        );
    }
    address.folder = format!(
        "/{}",
        parent
            .iter()
            .map(|part| part.to_str().unwrap())
            .collect::<Vec<_>>()
            .join("/")
    );
    Ok((address, path.strip_prefix(parent)?.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_dates_do_not_change_account_or_expand_environment() {
        use chrono::TimeZone;
        let at = chrono::Local
            .with_ymd_and_hms(2024, 12, 31, 23, 59, 59)
            .unwrap();
        for phrase in [
            "ftp://user%40name@host/%Date%/%Time%/%HOME%|ssl",
            "sftp://user@host/%Date%/%Time%/%HOME%|agent",
            "gdrive:/user@example.com/%Date%/%Time%/%HOME%",
        ] {
            let raw = Address::parse(phrase).unwrap();
            let address = Address::at(phrase, at).unwrap();
            assert_eq!(address.folder, "/2024-12-31/235959/%HOME%");
            assert_eq!(address.key(), raw.key());
            assert_eq!(raw.folder, "/%Date%/%Time%/%HOME%");
        }
    }
    #[test]
    fn direct_links_require_compatible_target_representations() {
        let sftp = "sftp://user@host/path";
        let drive = "gdrive:user@example.org/path";
        assert!(direct_links([sftp, sftp]));
        assert!(direct_links([drive, drive]));
        assert_eq!(direct_links([sftp, "/local"]), cfg!(unix));
        assert_eq!(direct_links(["/local", sftp]), cfg!(unix));
        assert!(!direct_links([drive, "/local"]));
        assert!(!direct_links([drive, sftp]));
        assert!(!direct_links(["/local", "ftp://host/path"]));
    }

    #[test]
    fn ftp_address_and_listing_boundaries() {
        let a = Address::parse("ftp://alice%40example.org@[::1]:2121/照片|ssl|timeout=42").unwrap();
        assert_eq!(a.user, "alice@example.org");
        let encoded = Address::parse("ftp://u%3a%2540%40name@host/").unwrap();
        assert_eq!(encoded.user, "u:%40@name");
        assert_eq!(encoded.account(), "u%3A%2540%40name@host:21");
        assert_eq!(
            a.phrase(),
            "ftp://alice%40example.org@[::1]:2121/照片|ssl|timeout=42|pwprompt"
        );
        for invalid in [
            "ftp://host/../tmp",
            "ftp://host/foo\r\n",
            "ftp://host|timeout=0",
            "ftp://host|unknown",
            "ftp://host/a\\b",
            "ftp://host:0",
            "ftp://x:y@host/",
            "ftp://host|pass64=abc",
        ] {
            assert!(Address::parse(invalid).is_err(), "{invalid}");
        }
        for bad in [
            "type=file;size=1; no-date",
            "type=dir; ../alias",
            "type=dir; ..",
            "type=dir; /root",
            "size=1; unknown",
        ] {
            assert!(parse_line(bad).is_err());
        }
        assert!(parse_line("type=pdir; ..").unwrap().is_none());
        assert!(
            parse_line("type=cdir;modify=20260101123456; .")
                .unwrap()
                .is_none()
        );

        let cdir = parse_mlst_line("type=cdir;modify=20260101123456; /").unwrap();
        assert!(cdir.dir);
        assert_eq!(cdir.size, 0);
        let pdir = parse_mlst_line(" type=pdir;modify=20260101123456; /parent").unwrap();
        assert!(pdir.dir);
        let cdir_no_mtime = parse_mlst_line("type=CDIR; /").unwrap();
        assert!(cdir_no_mtime.dir);
        assert_eq!(cdir_no_mtime.modified, SystemTime::UNIX_EPOCH);
        assert!(parse_mlst_line("type=OS.unix=symlink; /link").is_err());
    }

    #[test]
    fn folder_json_never_stores_ftp_password_options() {
        let pair = crate::model::Pair {
            left: "ftp://user:test-only@host/path|ssl|pass64=test-only".into(),
            right: "ftp://other/folder@home|pass64=test-only".into(),
            ..Default::default()
        };
        let json = serde_json::to_string(&pair).unwrap();
        assert!(!json.contains("test-only"));
        let parsed:crate::model::Pair=serde_json::from_str(r#"{"left":"ftp://user:test-only@host/path|ssl","right":"ftp://other/folder@home|pass64=test-only"}"#).unwrap();
        assert_eq!(parsed.left, "ftp://user@host/path|ssl");
        assert_eq!(parsed.right, "ftp://other/folder@home");
    }

    #[test]
    fn multi_account_json_matches_exact_key_only() {
        let json = r#"{"sftp://alice@host1:22":"pw1","ftp://bob@host2:21|true":"pw2"}"#;
        assert_eq!(
            parse_multi_account_json(json, "sftp://alice@host1:22").as_deref(),
            Some("pw1")
        );
        assert_eq!(
            parse_multi_account_json(json, "ftp://bob@host2:21|true").as_deref(),
            Some("pw2")
        );
        assert_eq!(
            parse_multi_account_json(json, "ftp://bob@host2:21|false"),
            None
        );
        assert_eq!(
            parse_multi_account_json("not-json", "sftp://alice@host1:22"),
            None
        );
    }

    #[test]
    fn mtp_address_parses_ffs_and_posix_variants() {
        let a = Address::parse(r"mtp:\Pixel 8\Internal shared storage\DCIM\Camera").unwrap();
        assert_eq!(a.protocol, Protocol::Mtp);
        assert_eq!(a.host, "Pixel 8");
        assert_eq!(a.user, "Internal shared storage");
        assert_eq!(a.folder, "/DCIM/Camera");
        assert!(a.anonymous());
        assert!(!a.needs_password());
        assert_eq!(
            a.phrase(),
            "mtp:/Pixel 8/Internal shared storage/DCIM/Camera"
        );
        let b = Address::parse(&a.phrase()).unwrap();
        assert_eq!(b.host, a.host);
        assert_eq!(b.user, a.user);
        assert_eq!(b.folder, a.folder);
        // Empty storage with non-root folder & non-default timeout must round-trip losslessly
        let c = Address::parse("mtp:/Pixel 8//DCIM/Camera|timeout=30").unwrap();
        assert_eq!(c.host, "Pixel 8");
        assert_eq!(c.user, "");
        assert_eq!(c.folder, "/DCIM/Camera");
        assert_eq!(c.timeout, 30);
        assert_eq!(c.phrase(), "mtp:/Pixel 8//DCIM/Camera|timeout=30");
        let c2 = Address::parse(&c.phrase()).unwrap();
        assert_eq!(c2.host, c.host);
        assert_eq!(c2.user, c.user);
        assert_eq!(c2.folder, c.folder);
        assert_eq!(c2.timeout, c.timeout);
        assert!(Address::parse("mtp:/Pixel 8/Storage/../escape").is_err());
    }

    #[test]
    fn redact_strips_inline_passwords_containing_slashes_and_pipes() {
        assert_eq!(redact("ftp://alice:p/ss@host/dir"), "ftp://alice@host/dir");
        assert_eq!(
            redact(r"sftp://alice:p\ss@host/dir"),
            "sftp://alice@host/dir"
        );
        assert_eq!(
            redact("ftp://alice:p|ss@host/dir|ssl|pass64=secret"),
            "ftp://alice@host/dir|ssl"
        );
        // Numeric host:port with `@` in path or already-redacted user@host:port must stay untouched.
        assert_eq!(
            redact("ftp://host:21/dir/mail@box"),
            "ftp://host:21/dir/mail@box"
        );
        assert_eq!(redact("ftp://alice@host:21/dir"), "ftp://alice@host:21/dir");
    }

    #[test]
    fn mlsx_tolerates_zero_modify_on_nav_and_dir_and_semicolon_symlinks() {
        assert!(
            parse_line("type=cdir;modify=00000000000000; .")
                .unwrap()
                .is_none()
        );
        assert!(
            parse_line("type=pdir;modify=00000000000000; ..")
                .unwrap()
                .is_none()
        );
        let (dir_name, dir_stamp) = parse_line("type=dir;modify=00000000000000; sub")
            .unwrap()
            .unwrap();
        assert_eq!(dir_name, "sub");
        let dir_stamp = dir_stamp.unwrap();
        assert!(dir_stamp.dir);
        assert_eq!(dir_stamp.modified, SystemTime::UNIX_EPOCH);
        let (link_name, link_stamp) = parse_line("type=OS.unix=slink:a;b;modify=invalid; mylink")
            .unwrap()
            .unwrap();
        assert_eq!(link_name, "mylink");
        assert!(link_stamp.is_none());
    }

    #[test]
    fn address_phrase_omits_ssl_for_non_ftp_and_preserves_keyfile_trailing_space() {
        let sftp = Address {
            protocol: Protocol::Sftp,
            host: "example.org".into(),
            port: 22,
            user: "alice".into(),
            ..Address::default()
        };
        assert!(!sftp.phrase().contains("|ssl"));
        let parsed = Address::parse("sftp://alice@example.org/dir|keyfile=/tmp/my key ").unwrap();
        assert_eq!(parsed.key_file, "/tmp/my key ");
    }

    #[test]
    fn ftps_rustls_connector_initializes_with_system_root_certs() {
        assert!(ftps_tls_connector().is_ok());
    }

    #[test]
    fn is_drive_401_detects_direct_and_wrapped_401_only() {
        let direct = anyhow::Error::new(ureq::Error::StatusCode(401));
        assert!(is_drive_401(&direct));
        let wrapped = direct.context("authorize failed");
        assert!(is_drive_401(&wrapped));
        assert!(!is_drive_401(&anyhow::Error::new(ureq::Error::StatusCode(
            403
        ))));
        assert!(!is_drive_401(&anyhow::Error::new(ureq::Error::StatusCode(
            500
        ))));
        assert!(!is_drive_401(&anyhow::anyhow!("HTTP 401 text only")));
    }

    #[test]
    fn force_refresh_drive_auth_skips_when_cached_header_already_rotated() {
        let addr = Address::parse("gdrive:/test@example.com/").unwrap();
        let remote = Remote::new(addr);
        let grant = std::sync::Arc::new(Mutex::new(Grant::dummy_for_test("fresh-token")));
        let old_header = drive::bearer_header("stale-token").unwrap();
        let new_header = drive::bearer_header("fresh-token").unwrap();
        *remote.drive_auth.write_ok() = Some(DriveAuth::Google {
            grant: std::sync::Arc::clone(&grant),
            token: "fresh-token".into(),
            header: new_header.clone(),
            checked: std::time::Instant::now(),
            checked_wall: SystemTime::now(),
        });
        // Even though `grant` has no refresh_token (so hitting Google's token
        // endpoint would fail), passing the stale header returns Ok(true)
        // immediately without stampeding the token endpoint.
        assert!(remote.force_refresh_drive_auth(Some(&old_header)).unwrap());
        // Cross-Remote stampede prevention: another Remote sharing the same
        // Grant with its local cache still on `old_header` adopts `grant`'s
        // already-rotated fresh token instead of refreshing again.
        let other = Remote::new(Address::parse("gdrive:/test@example.com/sub").unwrap());
        *other.drive_auth.write_ok() = Some(DriveAuth::Google {
            grant,
            token: "stale-token".into(),
            header: old_header.clone(),
            checked: std::time::Instant::now(),
            checked_wall: SystemTime::now(),
        });
        assert!(other.force_refresh_drive_auth(Some(&old_header)).unwrap());
        assert!(matches!(
            other.drive_auth.read_ok().as_ref(),
            Some(DriveAuth::Google { header, .. }) if *header == new_header
        ));
    }

    #[test]
    fn flush_keyring_queue_fast_path_and_fifo_ordering() {
        use std::sync::Arc;
        use std::sync::atomic::Ordering::SeqCst;

        // Fast-path when queue is drained.
        flush_keyring_queue();
        assert_eq!(KEYRING_PENDING.load(SeqCst), 0);

        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        let done = Arc::new(AtomicBool::new(false));
        let done_worker = Arc::clone(&done);
        enqueue_keyring(move || {
            let _ = gate_rx.recv();
            done_worker.store(true, SeqCst);
        });
        assert!(KEYRING_PENDING.load(SeqCst) >= 1);
        assert!(!done.load(SeqCst));

        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(15));
                let _ = gate_tx.send(());
            });
            flush_keyring_queue();
        });
        assert!(done.load(SeqCst));
        assert_eq!(KEYRING_PENDING.load(SeqCst), 0);
        // Subsequent flush takes the zero-cost fast path.
        flush_keyring_queue();
    }
}
