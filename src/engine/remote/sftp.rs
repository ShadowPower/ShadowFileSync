use super::*;
use ssh2::{
    CheckResult, ErrorCode, FileStat, KnownHostFileKind, OpenFlags, OpenType, Session, Sftp,
};

use std::sync::{Arc, OnceLock};

pub(super) struct Channel {
    stream: Sftp,
    session: Arc<Session>,
}
impl Channel {
    pub fn open_channel(session: Arc<Session>) -> Result<Self> {
        let stream = session.sftp().with_context(|| {
            format!(
                "无法打开第 {} 个 SFTP 通道，请检查服务器通道上限",
                Arc::strong_count(&session)
            )
        })?;
        Ok(Self { stream, session })
    }

    pub fn open_read(&self, path: &Path) -> Result<SftpIo> {
        let file = self.stream.open(path)?;
        Ok(SftpIo {
            file,
            session: self.session.clone(),
        })
    }
}
impl std::ops::Deref for Channel {
    type Target = Sftp;
    fn deref(&self) -> &Sftp {
        &self.stream
    }
}

/// Wrapper around `ssh2::File` that preserves `libssh2` transport error codes
/// (`SOCKET_SEND`, `SOCKET_DISCONNECT`, `SOCKET_TIMEOUT`, `SOCKET_RECV`, etc.)
/// which `ssh2::File`'s `Read`/`Write` impls otherwise erase to `ErrorKind::Other`.
pub(super) struct SftpIo {
    file: ssh2::File,
    session: Arc<Session>,
}

impl SftpIo {
    fn enrich_io_err(&self, err: std::io::Error) -> std::io::Error {
        if err.kind() == std::io::ErrorKind::Other
            && let Some(ssh_err) = ssh2::Error::last_session_error(&self.session)
            && retry::sftp_interrupted(&ssh_err)
        {
            let kind = if matches!(ssh_err.code(), ErrorCode::Session(-9 | -30)) {
                std::io::ErrorKind::TimedOut
            } else {
                std::io::ErrorKind::ConnectionReset
            };
            return std::io::Error::new(kind, ssh_err);
        }
        err
    }
}

impl Read for SftpIo {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.file.read(buf).map_err(|e| self.enrich_io_err(e))
    }
}

impl Write for SftpIo {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.file.write(buf).map_err(|e| self.enrich_io_err(e))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush().map_err(|e| self.enrich_io_err(e))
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

fn known_host_matches_entry(entry_name: &str, host: &str, port: u16) -> bool {
    let bracketed = format!("[{host}]:{port}");
    for pattern in entry_name.split(',') {
        let p = pattern.trim();
        if p.eq_ignore_ascii_case(&bracketed) {
            return true;
        }
        if port == 22 && p.eq_ignore_ascii_case(host) {
            return true;
        }
    }
    false
}

fn known_host_key_algos(key_b64: &str) -> &'static [&'static str] {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let Ok(bytes) = STANDARD.decode(key_b64) else {
        return &[];
    };
    if bytes.len() < 4 {
        return &[];
    }
    let len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let Some(algo) = bytes
        .get(4..4 + len)
        .and_then(|s| std::str::from_utf8(s).ok())
    else {
        return &[];
    };
    match algo {
        "ssh-ed25519" => &["ssh-ed25519"],
        "ecdsa-sha2-nistp256" => &["ecdsa-sha2-nistp256"],
        "ecdsa-sha2-nistp384" => &["ecdsa-sha2-nistp384"],
        "ecdsa-sha2-nistp521" => &["ecdsa-sha2-nistp521"],
        "ssh-rsa" => &["rsa-sha2-512", "rsa-sha2-256", "ssh-rsa"],
        _ => &[],
    }
}

pub(super) fn connect(addr: &Address, socket: TcpStream, password: String) -> Result<Channel> {
    let mut session = Session::new()?;
    session.set_compress(addr.compress);
    session.set_timeout(addr.timeout.saturating_mul(1000));
    let path = directories::BaseDirs::new()
        .context("未找到用户目录")?
        .home_dir()
        .join(".ssh/known_hosts");
    let mut known = session.known_hosts()?;
    known
        .read_file(&path, KnownHostFileKind::OpenSSH)
        .with_context(|| format!("无法读取 {}", path.display()))?;
    // Prioritize host-key algorithms already present in known_hosts for this
    // host before handshake so multi-key servers do not trigger false mismatches.
    if let Ok(hosts) = known.hosts() {
        let mut prefs: Vec<&'static str> = Vec::new();
        for entry in &hosts {
            if let Some(name) = entry.name()
                && known_host_matches_entry(name, &addr.host, addr.port)
            {
                for &algo in known_host_key_algos(entry.key()) {
                    if !prefs.contains(&algo) {
                        prefs.push(algo);
                    }
                }
            }
        }
        if !prefs.is_empty() {
            let _ = session.method_pref(ssh2::MethodType::HostKey, &prefs.join(","));
        }
    }
    session.set_tcp_stream(socket);
    session.handshake().context("SSH 握手失败")?;
    let (key, _) = session.host_key().context("服务器未提供 SSH 主机密钥")?;
    let host_display = if addr.port == 22 {
        addr.host.clone()
    } else {
        format!("[{}]:{}", addr.host, addr.port)
    };
    let mut host_matched = matches!(
        known.check_port(&addr.host, addr.port, key),
        CheckResult::Match
    );
    if !host_matched && let Ok(hosts) = known.hosts() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        // Also handle case-insensitive hostnames (Address::parse lowercases host)
        // and explicit `[host]:22` entries in OpenSSH known_hosts.
        host_matched = hosts.iter().any(|entry| {
            entry
                .name()
                .is_some_and(|n| known_host_matches_entry(n, &addr.host, addr.port))
                && STANDARD.decode(entry.key()).is_ok_and(|raw| raw == key)
        });
    }
    ensure!(
        host_matched,
        "SSH 主机密钥未知或已改变，请核实 {host_display} 在 known_hosts 中的记录"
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
        Auth::Agent => {
            // `session.userauth_agent` in ssh2 only tries `identities[0]`.
            // Iterate all identities in ssh-agent until one authenticates.
            let mut agent = session.agent()?;
            agent.connect()?;
            agent.list_identities()?;
            let identities = agent.identities()?;
            let mut last_err = None;
            for identity in &identities {
                match agent.userauth(&addr.user, identity) {
                    Ok(()) if session.authenticated() => {
                        last_err = None;
                        break;
                    }
                    Ok(()) => (),
                    Err(e) => last_err = Some(e),
                }
            }
            let _ = agent.disconnect();
            if session.authenticated() {
                Ok(())
            } else {
                Err(last_err.unwrap_or_else(|| ssh2::Error::from_errno(ErrorCode::Session(-18))))
            }
        }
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

// libssh2 pipelines up to four read buffers and constructs multiple
// outstanding write packets from one input slice. Keep small files cheap.
pub(super) fn pump_stream(
    input: &mut (impl Read + ?Sized),
    output: &mut impl Write,
    size: u64,
    p: &Progress,
    counter: &AtomicU64,
) -> Result<(u64, Digest)> {
    pump_buffered(input, output, size, p, counter, 2 * 1024 * 1024)
}

pub(super) fn upload(
    channel: &Channel,
    path: &str,
    file: &mut dyn Read,
    stamp: &Stamp,
    p: &Progress,
    counter: &AtomicU64,
) -> Result<(u64, Digest)> {
    let s: &Sftp = channel;
    let time = u32::try_from(timestamp::seconds(stamp.modified))
        .context("时间超出 SFTP v3 范围")
        .context(UnownedStage)? as u64;
    let out = s
        .open_mode(
            Path::new(path),
            OpenFlags::CREATE | OpenFlags::EXCLUSIVE | OpenFlags::WRITE,
            0o644,
            OpenType::File,
        )
        .context(UnownedStage)?;
    let mut out = SftpIo {
        file: out,
        session: channel.session.clone(),
    };
    let result = pump_stream(file, &mut out, stamp.size, p, counter)?;
    // Close handle BEFORE setting mtime so servers backed by Win32-OpenSSH,
    // NFS/SMB/FUSE, or cloud gateways neither reset mtime on flush nor fail
    // with SSH_FX_OP_UNSUPPORTED on FSETSTAT.
    out.file.close()?;
    s.setstat(
        Path::new(path),
        FileStat {
            size: None,
            uid: None,
            gid: None,
            perm: None,
            mtime: Some(time),
            atime: Some(time),
        },
    )?;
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
        let cleanup_probe = |p: &Path, expected_target: &Path| {
            if s.lstat(p).is_ok_and(|m| m.file_type().is_symlink())
                && s.readlink(p).is_ok_and(|got| got == expected_target)
            {
                let _ = s.unlink(p);
            }
        };
        let first = match s.lstat(&a) {
            Ok(meta) if meta.file_type().is_symlink() => true,
            Err(e) if matches!(e.code(), ErrorCode::SFTP(2 | 10)) => match s.lstat(&b) {
                Ok(meta) if meta.file_type().is_symlink() => false,
                Ok(_) => {
                    cleanup_probe(&a, &b);
                    bail!("SFTP 链接探测失败");
                }
                Err(err) => {
                    cleanup_probe(&a, &b);
                    cleanup_probe(&b, &a);
                    return Err(err.into());
                }
            },
            _ => {
                cleanup_probe(&a, &b);
                cleanup_probe(&b, &a);
                bail!("无法确认 SFTP 链接参数顺序");
            }
        };
        let (probe, target) = if first { (&a, &b) } else { (&b, &a) };
        // The other name is just link text and can belong to another writer.
        // A failed readlink may mean that another writer replaced our probe.
        // Leave the path alone unless it still points at the random target.
        let got = s.readlink(probe)?;
        ensure!(got == *target, "SFTP 服务器修改了链接目标");
        s.unlink(probe)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_host_matching_supports_case_insensitive_hosts_bracketed_port_22_and_algos() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        assert!(known_host_matches_entry("Example.COM", "example.com", 22));
        assert!(known_host_matches_entry(
            "[Example.COM]:22",
            "example.com",
            22
        ));
        assert!(known_host_matches_entry(
            "a.org,[example.com]:2222",
            "example.com",
            2222
        ));
        assert!(!known_host_matches_entry(
            "example.com",
            "example.com",
            2222
        ));

        let make_key = |algo: &str| {
            let mut raw = Vec::new();
            raw.extend_from_slice(&(algo.len() as u32).to_be_bytes());
            raw.extend_from_slice(algo.as_bytes());
            raw.extend_from_slice(&[1, 2, 3, 4]);
            STANDARD.encode(raw)
        };
        assert_eq!(
            known_host_key_algos(&make_key("ssh-ed25519")),
            &["ssh-ed25519"]
        );
        assert_eq!(
            known_host_key_algos(&make_key("ssh-rsa")),
            &["rsa-sha2-512", "rsa-sha2-256", "ssh-rsa"]
        );
        assert_eq!(
            known_host_key_algos(&make_key("ecdsa-sha2-nistp256")),
            &["ecdsa-sha2-nistp256"]
        );
    }
}
