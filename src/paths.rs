//! Resolve local path phrases once per comparison. Values from the environment
//! are never interpreted as commands or expanded a second time.
mod calendar;
#[cfg(windows)]
mod windows;
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Local};
use std::path::{Component, Path, PathBuf};

pub type Instant = DateTime<Local>;

pub fn dynamic(text: &str) -> bool {
    text.starts_with(['[', '~']) || text.matches('%').count() >= 2
}

fn is_uri(text: &str) -> bool {
    text.trim_start()
        .split_once("://")
        .is_some_and(|(scheme, _)| {
            scheme.len() > 1
                && scheme.as_bytes()[0].is_ascii_alphabetic()
                && scheme
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'.' | b'-'))
        })
}
pub fn absolute_phrase(path: &Path) -> Result<String> {
    let phrase = path.to_str().context("路径不是 UTF-8")?;
    if crate::engine::remote::is_remote(phrase) {
        return Ok(crate::engine::remote::Address::parse(phrase)?.phrase());
    }
    ensure!(!is_uri(phrase), "不支持的远程路径");
    if phrase.starts_with(['[', '~', '%']) {
        return Ok(phrase.to_owned());
    }
    Ok(std::path::absolute(path)?
        .to_str()
        .context("路径不是 UTF-8")?
        .to_owned())
}

pub(crate) fn date_value(name: &str, at: Instant) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let format = match lower.as_str() {
        "date" => "%Y-%m-%d",
        "time" => "%H%M%S",
        "timestamp" => "%Y-%m-%d %H%M%S",
        "year" => "%Y",
        "month" => "%m",
        "day" => "%d",
        "hour" => "%H",
        "min" => "%M",
        "sec" => "%S",
        "week" => "%V",
        _ => return calendar::symbol(&lower, at),
    };
    Some(at.format(format).to_string())
}

fn expand(text: &str, at: Instant) -> Result<String> {
    expand_macros(text, at, true)
}
pub(crate) fn env_var_os_ci(name: &str) -> Option<std::ffi::OsString> {
    if name == "_" {
        return None;
    }
    let non_empty = |key: &str| std::env::var_os(key).filter(|v| !v.is_empty());
    if let Some(v) = non_empty(name) {
        return Some(v);
    }
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "username" | "user" => non_empty("USERNAME").or_else(|| non_empty("USER")),
        "computername" | "hostname" => non_empty("COMPUTERNAME")
            .or_else(|| non_empty("HOSTNAME"))
            .or_else(|| system_hostname().map(Into::into)),
        "home" => non_empty("HOME")
            .or_else(|| directories::BaseDirs::new().map(|d| d.home_dir().as_os_str().to_owned())),
        "userprofile" => non_empty("USERPROFILE")
            .or_else(|| directories::BaseDirs::new().map(|d| d.home_dir().as_os_str().to_owned())),
        "temp" | "tmp" | "tmpdir" => non_empty("TEMP")
            .or_else(|| non_empty("TMP"))
            .or_else(|| non_empty("TMPDIR"))
            .or_else(|| {
                let dir = std::env::temp_dir();
                (!dir.as_os_str().is_empty()).then(|| dir.into_os_string())
            }),
        _ => std::env::vars_os().find_map(|(k, v)| {
            k.to_str()
                .filter(|s| s.eq_ignore_ascii_case(name))
                .filter(|_| !v.is_empty())
                .map(|_| v)
        }),
    }
}

fn env_var_ci(name: &str) -> Option<String> {
    env_var_os_ci(name)?.into_string().ok()
}

fn is_windows_drive(v: &str) -> bool {
    let bytes = v.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn has_parent_dir(v: &str) -> bool {
    Path::new(v)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
        || v.split(['/', '\\']).any(|part| part == "..")
}

fn system_hostname() -> Option<String> {
    #[cfg(unix)]
    {
        if let Ok(raw) = std::fs::read_to_string("/etc/hostname") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        let mut buf = [0u8; 256];
        // SAFETY: `gethostname` writes at most `buf.len()` bytes into `buf`.
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
        if rc == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            let name = String::from_utf8_lossy(&buf[..end]).trim().to_owned();
            if !name.is_empty() {
                return Some(name);
            }
        }
    }
    None
}

pub(crate) fn expand_macros(text: &str, at: Instant, local: bool) -> Result<String> {
    expand_macros_with(text, at, local, env_var_ci)
}

fn expand_macros_with(
    text: &str,
    at: Instant,
    local: bool,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<String> {
    let mut rest = text;
    let mut out = String::with_capacity(text.len());
    let mut need_drive_root_sep = false;
    while let Some((literal, tail)) = rest.split_once('%') {
        out.push_str(literal);
        let Some((name, after)) = tail.split_once('%') else {
            out.push('%');
            rest = tail;
            break;
        };
        if need_drive_root_sep {
            need_drive_root_sep = false;
            ensure!(
                literal.is_empty()
                    && local
                    && !name.is_empty()
                    && name != "_"
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    && (after.is_empty() || after.starts_with(['/', '\\'])),
                "目录变量 %{name}% 未设置或未指向有效绝对路径"
            );
            let value = lookup(name)
                .filter(|v| {
                    !v.contains([':', '\0']) && v.starts_with(['/', '\\']) && !has_parent_dir(v)
                })
                .with_context(|| format!("目录变量 %{name}% 未设置或未指向有效绝对路径"))?;
            out.push_str(&value);
            rest = after;
            continue;
        }
        if let Some(value) = date_value(name, at) {
            out.push_str(&value);
        } else if local
            && !name.is_empty()
            && name != "_"
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            let at_root = out.is_empty() && (after.is_empty() || after.starts_with(['/', '\\']));
            if at_root {
                #[cfg(windows)]
                if let Some(path) = windows::folder(name)? {
                    out.push_str(&path);
                    rest = after;
                    continue;
                }
                let value = lookup(name)
                    .filter(|v| {
                        !v.contains('\0')
                            && !has_parent_dir(v)
                            && (Path::new(v).is_absolute()
                                || (after.starts_with(['/', '\\']) && is_windows_drive(v)))
                    })
                    .with_context(|| format!("目录变量 %{name}% 未设置或未指向有效绝对路径"))?;
                out.push_str(&value);
            } else if out.is_empty()
                && after.starts_with('%')
                && let Some(value) = lookup(name).filter(|v| is_windows_drive(v))
            {
                out.push_str(&value);
                need_drive_root_sep = true;
            } else if let Some(value) = lookup(name) {
                ensure!(
                    !value.contains(['/', '\\', ':', '\0']) && value != "." && value != "..",
                    "路径中间变量 %{name}% 的值包含非法路径字符"
                );
                out.push_str(&value);
            } else {
                // Keep literal '%' intact (e.g. "my%20project%20v2" or "100%_daily_%Date%")
                // when an unset middle token is not an environment variable.
                out.push('%');
                rest = tail;
                continue;
            }
        } else {
            out.push('%');
            rest = tail;
            continue;
        }
        rest = after;
    }
    ensure!(!need_drive_root_sep, "目录变量未指向有效绝对路径");
    out.push_str(rest);
    Ok(out)
}

pub fn resolve(text: &str, at: Instant) -> Result<PathBuf> {
    ensure!(!text.trim().is_empty(), crate::i18n::tr("路径为空"));
    ensure!(
        !crate::engine::remote::is_remote(text) && !is_uri(text),
        "此操作需要本地目录"
    );
    if !dynamic(text) {
        return Ok(PathBuf::from(text));
    }
    let value = expand(text, at)?;
    if let Some(tail) = value.strip_prefix('[')
        && let Some((label, suffix)) = tail.split_once(']')
    {
        ensure!(
            !label.is_empty() && !label.contains(['/', '\\', ':', '\0']),
            "卷标无效"
        );
        let suffix = suffix
            .strip_prefix(':')
            .unwrap_or(suffix)
            .trim_start_matches(['/', '\\']);
        let suffix = suffix.replace(['/', '\\'], std::path::MAIN_SEPARATOR_STR);
        ensure!(
            Path::new(&suffix)
                .components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
            "卷标路径不能越过卷根目录"
        );
        return Ok(crate::storage::volume(label)?.join(suffix));
    }
    if value == "~" || value.starts_with("~/") || value.starts_with("~\\") {
        let dirs = directories::BaseDirs::new().context("无法确定用户主目录")?;
        let tail = value[1..]
            .trim_start_matches(['/', '\\'])
            .replace(['/', '\\'], std::path::MAIN_SEPARATOR_STR);
        ensure!(
            Path::new(&tail)
                .components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
            "主目录路径不能包含上级目录跳转"
        );
        return Ok(dirs.home_dir().join(tail));
    }
    Ok(value.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    #[test]
    fn frozen_timestamp_and_week() {
        let at = Local
            .with_ymd_and_hms(2021, 1, 3, 4, 5, 6)
            .single()
            .unwrap();
        assert_eq!(
            expand("%DATE% %time% %TimeStamp%", at).unwrap(),
            "2021-01-03 040506 2021-01-03 040506"
        );
        assert_eq!(
            expand(
                "%Year%%Month%%Day% %Hour%%Min%%Sec% %Week% %WeekDay% %MonthName% %WeekDayName%",
                at
            )
            .unwrap(),
            format!(
                "20210103 040506 53 {} {} {}",
                date_value("WeekDay", at).unwrap(),
                date_value("MonthName", at).unwrap(),
                date_value("WeekDayName", at).unwrap()
            )
        );
        assert_eq!(
            expand("100%/%date%/50%", at).unwrap(),
            "100%/2021-01-03/50%"
        );
        assert!(resolve("%SHADOW_TEST_UNKNOWN_PATH_5928519%/files", at).is_err());
        assert!(resolve("[test]:/../elsewhere", at).is_err());
        assert!(resolve("~/bin", at).unwrap().is_absolute());
        #[cfg(unix)]
        assert_eq!(
            resolve("%HOME%/bin", at).unwrap(),
            resolve("~/bin", at).unwrap()
        );
        // Middle-position built-in macros such as %ComputerName% and %UserName%
        if let Some(host) = env_var_ci("ComputerName") {
            let expanded = expand("/backups/%ComputerName%/%Date%", at).unwrap();
            assert_eq!(expanded, format!("/backups/{host}/2021-01-03"));
        }
        // Literal '%' in middle of local paths must remain intact when not an env var
        assert_eq!(
            expand("/home/user/my%20project%20v2", at).unwrap(),
            "/home/user/my%20project%20v2"
        );
        assert_eq!(
            expand("/backups/100%_daily_%Date%", at).unwrap(),
            "/backups/100%_daily_2021-01-03"
        );
        // Reject path traversal or separators injected via middle-position variables
        assert!(expand("/backups/%HOME%/sub", at).is_err());
        // Unix shell-internal '_' must never hijack literal '%' before a date macro
        assert_eq!(
            expand("/backups/100%_%Date%", at).unwrap(),
            "/backups/100%_2021-01-03"
        );
        let fake_env = |name: &str| match name.to_ascii_lowercase().as_str() {
            "_" => Some("/usr/bin/sh".into()),
            "systemdrive" | "homedrive" => Some("C:".into()),
            "homepath" => Some(r"\Users\Alice".into()),
            "badpath" => Some(r"\Users\..\Admin".into()),
            _ => None,
        };
        assert_eq!(
            expand_macros_with("/backups/100%_%Date%", at, true, fake_env).unwrap(),
            "/backups/100%_2021-01-03"
        );
        assert_eq!(
            expand_macros_with(r"%SystemDrive%\Windows\Temp", at, true, fake_env).unwrap(),
            r"C:\Windows\Temp"
        );
        assert_eq!(
            expand_macros_with("%HOMEDRIVE%/Users/Alice", at, true, fake_env).unwrap(),
            "C:/Users/Alice"
        );
        assert_eq!(
            expand_macros_with(r"%HOMEDRIVE%%HOMEPATH%\Docs", at, true, fake_env).unwrap(),
            r"C:\Users\Alice\Docs"
        );
        assert_eq!(
            expand_macros_with("%HOMEDRIVE%%HOMEPATH%", at, true, fake_env).unwrap(),
            r"C:\Users\Alice"
        );
        assert!(expand_macros_with("%HOMEDRIVE%", at, true, fake_env).is_err());
        assert!(expand_macros_with("%HOMEDRIVE%%BADPATH%", at, true, fake_env).is_err());
        assert!(expand_macros_with("%HOMEDRIVE%%MISSING%", at, true, fake_env).is_err());
        assert!(expand_macros_with("%HOMEDRIVE%%Date%", at, true, fake_env).is_err());
    }
}
