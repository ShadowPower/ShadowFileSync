use super::*;
use ssh2::{
    CheckResult, ErrorCode, FileStat, KnownHostFileKind, OpenFlags, OpenType, Session, Sftp,
};

use std::sync::{Arc, OnceLock};

pub(super) struct Channel {
    stream: Sftp,
    _session: Arc<Session>,
}
impl Channel {
    pub fn open_channel(session: Arc<Session>) -> Result<Self> {
        let stream = session.sftp().with_context(|| {
            format!(
                "无法打开第 {} 个 SFTP 通道，请检查服务器通道上限",
                Arc::strong_count(&session)
            )
        })?;
        Ok(Self {
            stream,
            _session: session,
        })
    }
}
impl std::ops::Deref for Channel {
    type Target = Sftp;
    fn deref(&self) -> &Sftp {
        &self.stream
    }
}

struct PasswordPrompter<'a> {
    password: &'a str,
    used: bool,
}

impl ssh2::KeyboardInteractivePrompt for PasswordPrompter<'_> {
    fn prompt<'a>(
        &mut self,
        _username: &str,
        _instructions: &str,
        prompts: &[ssh2::Prompt<'a>],
    ) -> Vec<String> {
        // Only answer a single hidden (non-echo) password prompt once so we
        // never leak passwords into echoed prompts or multi-round OTP/2FA flows.
        if !self.used && prompts.len() == 1 && !prompts[0].echo {
            self.used = true;
            vec![self.password.to_owned()]
        } else {
            vec![String::new(); prompts.len()]
        }
    }
}

pub(super) fn connect(addr: &Address, socket: TcpStream, password: String) -> Result<Channel> {
    let mut session = Session::new()?;
    session.set_compress(addr.compress);
    session.set_timeout(addr.timeout.saturating_mul(1000));
    session.set_tcp_stream(socket);
    session.handshake().context("SSH 握手失败")?;
    let (key, _) = session.host_key().context("服务器未提供 SSH 主机密钥")?;
    let path = directories::BaseDirs::new()
        .context("未找到用户目录")?
        .home_dir()
        .join(".ssh/known_hosts");
    let mut known = session.known_hosts()?;
    known
        .read_file(&path, KnownHostFileKind::OpenSSH)
        .with_context(|| format!("无法读取 {}", path.display()))?;
    let host = if addr.port == 22 {
        addr.host.clone()
    } else {
        format!("[{}]:{}", addr.host, addr.port)
    };
    ensure!(
        matches!(known.check(&host, key), CheckResult::Match),
        "SSH 主机密钥未知或已改变，请核实 {host} 在 known_hosts 中的记录"
    );
    match addr.auth {
        Auth::Password => {
            let methods = session.auth_methods(&addr.user).unwrap_or("");
            let offers_ki = methods
                .split(',')
                .any(|m| m.trim() == "keyboard-interactive");
            let offers_pw =
                methods.is_empty() || methods.split(',').any(|m| m.trim() == "password");
            if offers_pw {
                let result = session.userauth_password(&addr.user, &password);
                if result.is_ok() || session.authenticated() || !offers_ki {
                    result
                } else {
                    let mut prompter = PasswordPrompter {
                        password: &password,
                        used: false,
                    };
                    if session
                        .userauth_keyboard_interactive(&addr.user, &mut prompter)
                        .is_ok()
                        && session.authenticated()
                    {
                        Ok(())
                    } else {
                        result
                    }
                }
            } else if offers_ki {
                let mut prompter = PasswordPrompter {
                    password: &password,
                    used: false,
                };
                session.userauth_keyboard_interactive(&addr.user, &mut prompter)
            } else {
                session.userauth_password(&addr.user, &password)
            }
        }
        Auth::Key => {
            let path = crate::paths::resolve(&addr.key_file, chrono::Local::now())?;
            ensure!(
                path.is_absolute() && path.is_file(),
                "请核对 SFTP 密钥文件的绝对路径"
            );
            session.userauth_pubkey_file(
                &addr.user,
                None,
                &path,
                (!password.is_empty()).then_some(password.as_str()),
            )
        }
        Auth::Agent => session.userauth_agent(&addr.user),
    }
    .context("SFTP 登录失败")?;
    Channel::open_channel(Arc::new(session))
}

// During a scan only the type and timestamp are needed for filtering.
// Read the target separately so a failed READLINK is an item error.
fn stamp(
    meta: FileStat,
    direct: bool,
    read_link: impl FnOnce() -> Result<String>,
) -> Result<Option<Stamp>> {
    let dir = meta.is_dir();
    ensure!(meta.perm.is_some(), "SFTP 未返回文件类型");
    if direct && meta.file_type().is_symlink() {
        let target = read_link()?;
        let modified = SystemTime::UNIX_EPOCH
            .checked_add(Duration::from_secs(
                meta.mtime.context("缺少 SFTP 链接时间")?,
            ))
            .context("链接时间越界")?;
        let mut result = remote_stamp(false, 0, modified);
        result.extra_mut().link = Some(links::Link::remote(target));
        return Ok(Some(result));
    }
    if !dir && !meta.is_file() {
        return Ok(None);
    }
    let secs = if dir {
        meta.mtime.unwrap_or_default()
    } else {
        meta.mtime.context("缺少 SFTP 文件时间")?
    };
    let modified = SystemTime::UNIX_EPOCH
        .checked_add(Duration::from_secs(secs))
        .context("SFTP 文件时间越界")?;
    let size = if dir {
        0
    } else {
        meta.size.context("缺少 SFTP 文件大小")?
    };
    Ok(Some(remote_stamp(dir, size, modified)))
}
fn link_text(s: &Sftp, path: &Path) -> Result<String> {
    let text = s
        .readlink(path)?
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("SFTP 链接目标不是 UTF-8"))?;
    ensure!(!text.is_empty(), "SFTP 返回空链接目标");
    Ok(text)
}

pub(super) fn stat(s: &Sftp, path: &str, direct: bool) -> Result<Option<Stamp>> {
    match s.lstat(Path::new(path)) {
        Ok(meta) => Ok(Some(
            stamp(meta, direct, || link_text(s, Path::new(path)))?
                .context("不允许操作 SFTP 链接或特殊文件")?,
        )),
        Err(e) if matches!(e.code(), ErrorCode::SFTP(2 | 10)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}
pub(super) enum LinkListing {
    Exclude,
    Deferred,
    Direct,
}

pub(super) fn list(
    s: &Sftp,
    path: &str,
    links: LinkListing,
    p: &Progress,
) -> Result<Vec<(String, Option<Stamp>)>> {
    ensure!(
        stat(s, path, false)?.is_some_and(|v| v.dir),
        "SFTP 目录不存在或为链接"
    );
    let mut dir = s.opendir(Path::new(path))?;
    let mut entries = Vec::new();
    loop {
        p.check()?;
        let (name, meta) = match dir.readdir() {
            Ok(v) => v,
            // libssh2 reports end of directory as LIBSSH2_ERROR_FILE.
            Err(e) if e.code() == ErrorCode::Session(-16) => break,
            Err(e) => return Err(e.into()),
        };
        let name = name.to_str().context("SFTP 文件名不是 UTF-8")?;
        if matches!(name, "." | "..") {
            continue;
        }
        ensure!(valid_name(name), "SFTP 返回无效文件名");
        entries.push((
            name.to_owned(),
            stamp(meta, !matches!(links, LinkListing::Exclude), || {
                if matches!(links, LinkListing::Deferred) {
                    // Only list_for_scan may produce this sentinel. The
                    // scanner resolves every retained link before making rows.
                    Ok(String::new())
                } else {
                    link_text(s, &Path::new(path).join(name))
                }
            })?,
        ));
    }
    Ok(entries)
}
// An exclusive create that did not return a handle gives us no
// ownership of the requested name, even if the server now lists it.
#[derive(Debug)]
pub(super) struct UnownedStage;
impl std::fmt::Display for UnownedStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("未能独占创建 SFTP 临时文件")
    }
}

pub(super) fn upload(
    s: &Sftp,
    path: &str,
    file: &mut dyn Read,
    stamp: &Stamp,
    p: &Progress,
    counter: &AtomicU64,
) -> Result<(u64, Digest)> {
    let time = u32::try_from(timestamp::seconds(stamp.modified))
        .context("时间超出 SFTP v3 范围")
        .context(UnownedStage)? as u64;
    let mut out = s
        .open_mode(
            Path::new(path),
            OpenFlags::CREATE | OpenFlags::EXCLUSIVE | OpenFlags::WRITE,
            0o644,
            OpenType::File,
        )
        .context(UnownedStage)?;
    let result = pump(file, &mut out, stamp.size, p, counter)?;
    out.setstat(FileStat {
        size: None,
        uid: None,
        gid: None,
        perm: None,
        mtime: Some(time),
        atime: Some(time),
    })?;
    out.close()?;
    Ok(result)
}

// SSH_FXP_SYMLINK argument order differs between SFTP v3 and OpenSSH.
// Probe once per Remote with two fresh names in the staging directory
// before sending any user-supplied target. Only unlink a verified probe.
pub(super) fn create_link(
    channel: &Channel,
    path: &str,
    text: &str,
    symlink_first: &OnceLock<bool>,
) -> Result<()> {
    let s: &Sftp = channel;
    let path = Path::new(path);
    ensure!(
        !text.is_empty() && !text.contains('\0') && !(cfg!(windows) && text.contains('\\')),
        "SFTP 链接目标无法无损表示"
    );
    let first = if let Some(&cached) = symlink_first.get() {
        cached
    } else {
        let a = path.with_file_name(temporary_name()?);
        let b = path.with_file_name(temporary_name()?);
        s.symlink(&a, &b)?;
        let first = match s.lstat(&a) {
            Ok(meta) if meta.file_type().is_symlink() => true,
            Err(e) if matches!(e.code(), ErrorCode::SFTP(2 | 10)) => {
                ensure!(s.lstat(&b)?.file_type().is_symlink(), "SFTP 链接探测失败");
                false
            }
            _ => bail!("无法确认 SFTP 链接参数顺序"),
        };
        let (probe, target) = if first { (&a, &b) } else { (&b, &a) };
        // The other name is just link text and can belong to another writer.
        let verified = s
            .readlink(probe)
            .map_err(anyhow::Error::from)
            .and_then(|got| {
                ensure!(got == *target, "SFTP 服务器修改了链接目标");
                Ok(())
            });
        let removed = s.unlink(probe);
        verified?;
        removed?;
        let _ = symlink_first.set(first);
        first
    };
    if first {
        s.symlink(path, Path::new(text))?;
    } else {
        s.symlink(Path::new(text), path)?;
    }
    Ok(())
}
