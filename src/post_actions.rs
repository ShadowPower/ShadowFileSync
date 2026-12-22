//! Only explicitly enabled local settings may trigger external actions.
//! Neither SMTP credentials nor a power request belong in a portable job.
use crate::{
    engine::Progress,
    model::{MailCondition, PostSync, SmtpConfig},
    safety::MutexExt,
};
use anyhow::{Context, Result, ensure};
use lettre::{
    Message, SmtpTransport, Transport, message::Mailbox,
    transport::smtp::authentication::Credentials,
};
use std::{
    process::Command,
    sync::{LazyLock, Mutex, atomic::Ordering::Relaxed},
    time::Duration,
};

const SMTP_KEYRING_SERVICE: &str = "shadowfilesync-smtp";
static SMTP_CONFIG: LazyLock<Mutex<Option<SmtpConfig>>> = LazyLock::new(Default::default);

pub fn set_smtp_config(cfg: SmtpConfig) {
    *SMTP_CONFIG.lock_ok() = (!cfg.host.trim().is_empty()).then_some(cfg);
}

pub fn save_smtp_password(user: &str, password: &str) -> Result<()> {
    ensure!(!user.trim().is_empty(), "请先填写 SMTP 用户名");
    let entry =
        keyring::Entry::new(SMTP_KEYRING_SERVICE, user.trim()).context("无法访问系统凭据库")?;
    if password.is_empty() {
        let _ = entry.delete_credential();
        return Ok(());
    }
    entry
        .set_password(password)
        .context("保存 SMTP 密码到系统凭据库失败")
}

pub fn load_smtp_password(user: &str) -> Option<String> {
    if std::env::var_os("SFS_IGNORE_KEYRING").is_some() || user.trim().is_empty() {
        return None;
    }
    keyring::Entry::new(SMTP_KEYRING_SERVICE, user.trim())
        .ok()?
        .get_password()
        .ok()
        .filter(|s| !s.is_empty())
}

pub fn clear_smtp_password(user: &str) {
    if !user.trim().is_empty()
        && let Ok(entry) = keyring::Entry::new(SMTP_KEYRING_SERVICE, user.trim())
    {
        let _ = entry.delete_credential();
    }
}

impl MailCondition {
    pub fn matches(self, ok: bool, warning: bool) -> bool {
        match self {
            Self::Always => true,
            Self::ErrorWarning => !ok || warning,
            Self::ErrorOnly => !ok,
        }
    }
}
struct MailConfig {
    host: String,
    port: u16,
    starttls: bool,
    user: String,
    password: String,
    from: Mailbox,
    to: Mailbox,
}
impl MailConfig {
    fn from_parts(
        raw_host: String,
        port: u16,
        starttls: bool,
        user: String,
        password: String,
        from_raw: String,
        to: &str,
    ) -> Result<Self> {
        let host = raw_host
            .trim()
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(raw_host.trim())
            .to_owned();
        ensure!(
            host.parse::<std::net::IpAddr>().is_ok()
                || (!host.is_empty()
                    && host
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))),
            "请提供有效的 SMTP 主机名或 IP 地址"
        );
        ensure!(port != 0, "SMTP 端口无效");
        let from_addr = if from_raw.trim().is_empty() {
            user.clone()
        } else {
            from_raw
        };
        let from = from_addr.parse().context("发件地址无效")?;
        Ok(Self {
            port,
            starttls,
            host,
            user,
            password,
            from,
            to: to.parse().context("收件地址无效")?,
        })
    }

    fn load(to: &str) -> Result<Self> {
        let env_non_empty = |key: &str| std::env::var(key).ok().filter(|v| !v.trim().is_empty());
        let saved = SMTP_CONFIG.lock_ok().clone();
        let has_env_host = env_non_empty("SFS_SMTP_HOST").is_some();
        if !has_env_host && let Some(cfg) = saved {
            let password = env_non_empty("SFS_SMTP_PASSWORD")
                .or_else(|| load_smtp_password(&cfg.user))
                .context(
                    "未找到已保存的 SMTP 密码，请在偏好设置中保存密码或设置 SFS_SMTP_PASSWORD",
                )?;
            return Self::from_parts(
                cfg.host,
                cfg.port,
                cfg.starttls,
                cfg.user,
                password,
                cfg.from,
                to,
            );
        }
        let required = |key: &str| {
            env_non_empty(key)
                .with_context(|| format!("邮件通知需要环境变量 {key} 或在偏好设置中配置 SMTP"))
        };
        let user = required("SFS_SMTP_USER")?;
        let raw_host = required("SFS_SMTP_HOST")?;
        let from = std::env::var("SFS_SMTP_FROM").unwrap_or_else(|_| user.clone());
        let port = std::env::var("SFS_SMTP_PORT")
            .unwrap_or_else(|_| "465".into())
            .parse()
            .context("SMTP 端口无效")?;
        let starttls = match std::env::var("SFS_SMTP_TLS")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "" => port == 587,
            "starttls" => true,
            "implicit" | "tls" => false,
            _ => anyhow::bail!("SFS_SMTP_TLS 仅支持 implicit 或 starttls"),
        };
        Self::from_parts(
            raw_host,
            port,
            starttls,
            user,
            required("SFS_SMTP_PASSWORD")?,
            from,
            to,
        )
    }

    fn send_message(&self, message: &Message) -> Result<()> {
        let builder = if self.starttls {
            SmtpTransport::starttls_relay(&self.host)?
        } else {
            SmtpTransport::relay(&self.host)?
        };
        let smtp = builder
            .port(self.port)
            .timeout(Some(Duration::from_secs(20)))
            .credentials(Credentials::new(self.user.clone(), self.password.clone()))
            .build();
        smtp.send(message).context("SMTP 投递失败")?;
        Ok(())
    }

    fn message(&self, name: &str, p: &Progress, ok: bool) -> Result<Message> {
        let conflicts = p.skipped_conflicts.load(Relaxed);
        let differences = p.difference_count.load(Relaxed);
        let streams = p.omitted_streams.lock_ok().len();
        let cleanup_list = p.cleanup_warnings.lock_ok().clone();
        let identity_list = p.identity_warnings.lock_ok().clone();
        let file_errors = p.file_errors.lock_ok().clone();
        let cleanup = cleanup_list.len();
        let result = if !ok {
            "失败"
        } else if mail_warning(p) {
            "有警告"
        } else {
            "成功"
        };
        let name = name.replace(['\r', '\n'], " ");
        let count = p.done.load(Relaxed);
        let retries = p.retries.load(Relaxed);
        let mut body = format!(
            "任务 {name}\n同步{result}\n已完成 {count} 项\n重试 {retries} 次\n跳过冲突 {conflicts} 项\n目录差异过大 {differences} 组\n未复制备用数据流 {streams} 项\n清理警告 {cleanup} 项\n"
        );
        if !file_errors.is_empty() {
            body.push_str("\n文件错误明细：\n");
            for (path, err) in file_errors.iter().take(20) {
                body.push_str(&format!("- {}: {err}\n", path.1.display()));
            }
            if file_errors.len() > 20 {
                body.push_str(&format!("… 另有 {} 项错误\n", file_errors.len() - 20));
            }
        }
        if !cleanup_list.is_empty() {
            body.push_str("\n清理警告明细：\n");
            for warn in cleanup_list.iter().take(20) {
                body.push_str(&format!("- {warn}\n"));
            }
            if cleanup_list.len() > 20 {
                body.push_str(&format!("… 另有 {} 项警告\n", cleanup_list.len() - 20));
            }
        }
        if !identity_list.is_empty() {
            body.push_str("\n目录身份保护提示：\n");
            for warn in identity_list.iter().take(20) {
                body.push_str(&format!("- {warn}\n"));
            }
            if identity_list.len() > 20 {
                body.push_str(&format!("… 另有 {} 项提示\n", identity_list.len() - 20));
            }
        }
        Ok(Message::builder()
            .from(self.from.clone())
            .to(self.to.clone())
            .header(lettre::message::header::ContentType::TEXT_PLAIN)
            .subject(format!("ShadowFileSync · 同步{result}"))
            .body(body)?)
    }
}

pub fn send_test_email(cfg: &SmtpConfig, password: &str, to: &str) -> Result<()> {
    let pw = if password.is_empty() {
        load_smtp_password(&cfg.user).context("请输入 SMTP 密码或先保存到系统凭据库")?
    } else {
        password.to_owned()
    };
    let config = MailConfig::from_parts(
        cfg.host.clone(),
        cfg.port,
        cfg.starttls,
        cfg.user.clone(),
        pw,
        cfg.from.clone(),
        to,
    )?;
    let message = Message::builder()
        .from(config.from.clone())
        .to(config.to.clone())
        .header(lettre::message::header::ContentType::TEXT_PLAIN)
        .subject("ShadowFileSync · SMTP 测试邮件")
        .body(String::from(
            "这是一封来自 ShadowFileSync 的测试邮件，说明当前 SMTP 配置可以正常投递。\n",
        ))?;
    config.send_message(&message)
}
// A recovered retry also triggers ErrorWarning mail. It does not change
// the batch exit code or the policy for scheduled power actions.
fn mail_warning(p: &Progress) -> bool {
    p.retries.load(Relaxed) > 0 || p.has_warnings(false)
}

impl PostSync {
    pub fn validate_mail(&self) -> Result<()> {
        if self.mail_enabled {
            self.recipient.parse::<Mailbox>().context("收件地址无效")?;
        }
        Ok(())
    }
    pub fn notify(&self, name: &str, p: &Progress, ok: bool) -> Result<()> {
        if !self.mail_enabled
            || !self.mail_when.matches(ok, mail_warning(p))
            || p.cancel.load(Relaxed)
        {
            return Ok(());
        }
        let config = MailConfig::load(&self.recipient)?;
        let message = config.message(name, p, ok)?;
        config.send_message(&message)
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Power {
    Sleep,
    Shutdown,
}
impl Power {
    pub fn execute_now(self) -> Result<()> {
        self.execute()
    }
    #[cfg(not(target_os = "windows"))]
    fn execute(self) -> Result<()> {
        #[cfg(target_os = "macos")]
        let (program, args) = match self {
            Self::Sleep => ("/usr/bin/pmset", &["sleepnow"][..]),
            Self::Shutdown => (
                "/usr/bin/osascript",
                &["-e", "tell application \"System Events\" to shut down"][..],
            ),
        };
        #[cfg(not(target_os = "macos"))]
        let (program, args) = match self {
            Self::Sleep => ("/usr/bin/systemctl", &["suspend"][..]),
            Self::Shutdown => ("/usr/bin/systemctl", &["poweroff"][..]),
        };
        let mut command = Command::new(program);
        crate::safety::scrub_sfs_env(&mut command);
        command.args(args).stdout(std::process::Stdio::null());
        ensure!(
            command
                .status()
                .context("无法启动系统电源管理程序")?
                .success(),
            "系统拒绝电源操作请求"
        );
        Ok(())
    }
    #[cfg(target_os = "windows")]
    fn execute(self) -> Result<()> {
        match self {
            Self::Sleep => {
                // SAFETY: Calling Win32 SetSuspendState with valid boolean flags.
                let ok = unsafe {
                    windows_sys::Win32::System::Power::SetSuspendState(false, false, false)
                };
                ensure!(ok, "系统拒绝睡眠请求");
                Ok(())
            }
            Self::Shutdown => {
                use std::os::windows::ffi::OsStringExt;
                use std::os::windows::process::CommandExt;
                let mut buf = [0u16; 260];
                // SAFETY: Buffer length matches `buf.len()`.
                let n = unsafe {
                    windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW(
                        buf.as_mut_ptr(),
                        buf.len() as u32,
                    )
                } as usize;
                ensure!(n > 0 && n < buf.len(), "无法定位 Windows System32 目录");
                let program = std::path::PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]))
                    .join("shutdown.exe");
                let mut command = Command::new(program);
                crate::safety::scrub_sfs_env(&mut command);
                command
                    .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
                    .args(["/s", "/t", "0"])
                    .stdout(std::process::Stdio::null());
                ensure!(
                    command
                        .status()
                        .context("无法启动系统电源管理程序")?
                        .success(),
                    "系统拒绝关机请求"
                );
                Ok(())
            }
        }
    }
    pub fn finish(self, p: &Progress) -> Result<()> {
        let label = match self {
            Self::Sleep => "睡眠",
            Self::Shutdown => "关机",
        };
        eprintln!("所有任务已成功完成，30 秒后将{label}。按 Ctrl+C 取消。");
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(30) {
            ensure!(!p.cancel.load(Relaxed), "已取消{label}");
            std::thread::park_timeout(Duration::from_millis(200));
        }
        ensure!(!p.cancel.load(Relaxed), "已取消{label}");
        self.execute()
            .with_context(|| format!("系统拒绝{label}请求"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn conditions_and_message_do_not_include_credentials() {
        assert!(MailCondition::Always.matches(true, false));
        assert!(!MailCondition::ErrorOnly.matches(true, true));
        assert!(MailCondition::ErrorWarning.matches(true, true));
        assert!(!MailCondition::ErrorWarning.matches(true, false));
        assert!(MailCondition::ErrorOnly.matches(false, false));
        let progress = Progress::default();
        progress.retries.store(1, Relaxed);
        assert!(MailCondition::ErrorWarning.matches(true, mail_warning(&progress)));
        progress.start_pass();
        assert!(!mail_warning(&progress));
        let config = MailConfig {
            host: "smtp.example.org".into(),
            port: 465,
            starttls: false,
            user: "user".into(),
            password: "private-value".into(),
            from: "a@example.org".parse().unwrap(),
            to: "b@example.org".parse().unwrap(),
        };
        let msg = config
            .message("job\r\nBcc: x@example.org", &Progress::default(), true)
            .unwrap();
        let bytes = msg.formatted();
        let data = String::from_utf8_lossy(&bytes);
        assert!(!data.contains("private-value") && !data.contains("\r\nBcc:"));
        assert!(data.contains("To: b@example.org"));
    }
    #[test]
    fn power_options_require_apply_and_a_finite_run() {
        use clap::Parser;
        assert!(crate::Args::try_parse_from(["app", "--post-action", "sleep"]).is_err());
        assert!(
            crate::Args::try_parse_from([
                "app",
                "--apply",
                "--post-action",
                "shutdown",
                "--watch",
                "10"
            ])
            .is_err()
        );
        assert!(crate::Args::try_parse_from(["app", "--apply", "--post-action", "sleep"]).is_ok());
    }

    #[test]
    fn notify_only_skips_on_real_cancellation() {
        let post = PostSync {
            mail_enabled: true,
            recipient: "invalid-address".into(),
            mail_when: MailCondition::ErrorOnly,
            ..Default::default()
        };
        let p = Progress::default();
        // When not cancelled (e.g. StoppedOnDifference), notify attempts delivery.
        assert!(post.notify("job", &p, false).is_err());
        // When cancelled (Ctrl+C), notify skips delivery cleanly.
        p.cancel.store(true, Relaxed);
        assert!(post.notify("job", &p, false).is_ok());
    }
}
