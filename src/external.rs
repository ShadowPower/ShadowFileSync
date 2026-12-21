//! Expand FreeFileSync file macros directly into process arguments. Paths are
//! opaque OS strings and never pass through a shell or a second expansion.
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    path::PathBuf,
    process::Command,
};

pub type Item = [PathBuf; 2];
pub type Sources = HashMap<PathBuf, crate::engine::remote::Snapshot>;
#[derive(Default)]
struct Copies {
    sources: Sources,
    paths: HashMap<PathBuf, PathBuf>,
    dir: Option<tempfile::TempDir>,
    order: Vec<PathBuf>,
    progress: std::sync::Arc<crate::engine::Progress>,
}
impl Copies {
    fn local(&mut self, path: &PathBuf) -> Result<OsString> {
        if !crate::engine::remote::is_path(path) {
            return Ok(path.as_os_str().to_owned());
        }
        if let Some(copy) = self.paths.get(path) {
            return Ok(copy.as_os_str().to_owned());
        }
        let source = self
            .sources
            .get_mut(path)
            .context("远程文件不在比较结果中，请重新比较")?;
        // One recoverable session, separate directories for identical basenames.
        if self.dir.is_none() {
            let mut builder = tempfile::Builder::new();
            #[cfg(unix)]
            builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
            self.dir = Some(builder.prefix("shadow-view-").tempdir()?);
        }
        let folder = self
            .dir
            .as_ref()
            .unwrap()
            .path()
            .join(format!("{:04}", self.order.len() + 1));
        std::fs::create_dir(&folder)?;
        let copy = source.download_copy(&folder, &self.progress)?;
        self.paths.insert(path.clone(), copy.clone());
        self.order.push(path.clone());
        Ok(copy.into_os_string())
    }
}

fn split(command: &str) -> Result<Vec<String>> {
    let mut args = Vec::new();
    let mut word = String::new();
    let mut quoted = None;
    let mut started = false;
    for ch in command.chars() {
        if quoted == Some(ch) {
            quoted = None;
        } else if quoted.is_some() {
            word.push(ch);
        } else if ch == '"' || ch == '\'' {
            quoted = Some(ch);
        } else if ch.is_whitespace() {
            if started {
                args.push(std::mem::take(&mut word));
                started = false;
            }
            continue;
        } else {
            ensure!(
                !"|;&<>`".contains(ch),
                "不支持 Shell 操作符，请直接填写应用程序及参数"
            );
            word.push(ch);
        }
        started = true;
    }
    ensure!(quoted.is_none(), "引号没有闭合");
    if started {
        args.push(word);
    }
    ensure!(
        args.first()
            .is_some_and(|s| !s.is_empty() && !s.contains('%')),
        "请填写固定的程序名称或路径"
    );
    Ok(args)
}

fn field(item: &Item, name: &str, copies: &mut Copies) -> Result<OsString> {
    let path = &item[usize::from(name.ends_with('2'))];
    match name.strip_suffix('2').unwrap_or(name) {
        "local_path" => copies.local(path),
        "item_path" => Ok(path.as_os_str().to_owned()),
        "item_name" => Ok(path.file_name().unwrap_or_default().to_owned()),
        "parent_path" | "item_folder" => Ok(path
            .parent()
            .map(|p| p.as_os_str())
            .unwrap_or_default()
            .to_owned()),
        _ => bail!("未知占位符 %{name}%"),
    }
}

fn format_word(
    word: &str,
    at: crate::paths::Instant,
    item: Option<(&Item, &mut Copies)>,
    per_item: &mut bool,
) -> Result<OsString> {
    let mut item = item;
    let mut arg = OsString::new();
    let mut rest = word;
    while let Some((prefix, tail)) = rest.split_once('%') {
        arg.push(prefix);
        let (name, after) = tail
            .split_once('%')
            .context("占位符缺少结束的 %，单个百分号请写为 %%")?;
        if name.is_empty() {
            arg.push("%");
        } else if let Some(value) = crate::paths::date_value(name, at) {
            arg.push(value);
        } else if item.is_none() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            let upper = name.to_ascii_uppercase();
            ensure!(
                !upper.starts_with("SFS_"),
                "请在子程序内读取允许传递的 SFS_ 变量"
            );
            let allowed = matches!(
                upper.as_str(),
                "HOME"
                    | "PATH"
                    | "USERPROFILE"
                    | "TEMP"
                    | "TMP"
                    | "TMPDIR"
                    | "USER"
                    | "USERNAME"
                    | "COMPUTERNAME"
                    | "HOSTNAME"
                    | "APPDATA"
                    | "LOCALAPPDATA"
                    | "PROGRAMDATA"
                    | "PROGRAMFILES"
                    | "SYSTEMROOT"
                    | "LANG"
                    | "PWD"
            ) || upper.starts_with("XDG_")
                || upper.starts_with("LC_");
            ensure!(
                allowed,
                "出于安全限制，同步后命令不允许将环境变量 %{name}% 展开到命令行参数"
            );
            arg.push(
                crate::paths::env_var_os_ci(name)
                    .with_context(|| format!("未设置环境变量 %{name}%"))?,
            );
        } else {
            let (item, copies) = item
                .as_mut()
                .with_context(|| format!("同步后命令不支持 %{name}%"))?;
            *per_item = true;
            arg.push(field(item, name, copies)?);
        }
        rest = after;
    }
    arg.push(rest);
    Ok(arg)
}

pub(crate) fn post_arguments(command: &str) -> Result<Vec<OsString>> {
    let at = chrono::Local::now();
    split(command)?
        .iter()
        .map(|word| format_word(word, at, None, &mut false))
        .collect()
}

fn expand(command: &str, items: &[Item], copies: &mut Copies) -> Result<Vec<Vec<OsString>>> {
    ensure!(!items.is_empty(), "请先选择文件或文件夹");
    let at = chrono::Local::now();
    let words = split(command)?;
    if items.len() > 64 {
        let mut has_list = false;
        let mut has_per_item = false;
        for word in &words {
            if let Some(name) = word.strip_prefix('%').and_then(|s| s.strip_suffix("s%"))
                && matches!(
                    name,
                    "item_path" | "local_path" | "parent_path" | "item_folder" | "item_name"
                )
            {
                has_list = true;
                continue;
            }
            let mut rest = word.as_str();
            while let Some((before, tail)) = rest.split_once('%') {
                let _ = before;
                let Some((name, after)) = tail.split_once('%') else {
                    break;
                };
                if matches!(
                    name,
                    "item_path"
                        | "local_path"
                        | "parent_path"
                        | "item_folder"
                        | "item_name"
                        | "item_name2"
                        | "item_path2"
                        | "local_path2"
                        | "parent_path2"
                        | "item_folder2"
                ) {
                    has_per_item = true;
                }
                rest = after;
            }
        }
        ensure!(
            !(has_list && has_per_item),
            "大量选择时请分开使用单项和列表占位符"
        );
    }
    let mut per_item = false;
    let mut list = false;
    let mut seen = HashSet::new();
    let mut calls = Vec::new();
    for item in items {
        let mut args = Vec::new();
        for word in &words {
            if let Some(name) = word.strip_prefix('%').and_then(|s| s.strip_suffix("s%"))
                && matches!(
                    name,
                    "item_path" | "local_path" | "parent_path" | "item_folder" | "item_name"
                )
            {
                list = true;
                for entry in items {
                    args.push(field(entry, name, copies)?);
                }
                continue;
            }
            args.push(format_word(word, at, Some((item, copies)), &mut per_item)?);
        }
        ensure!(
            !(list && per_item && items.len() > 64),
            "大量选择时请分开使用单项和列表占位符"
        );
        if seen.insert(args.clone()) {
            calls.push(args);
        }
        if !per_item {
            break;
        }
    }
    Ok(calls)
}

pub struct Prepared {
    copies: Copies,
    calls: Vec<Vec<OsString>>,
    paths: Vec<OsString>,
}
pub fn prepare(
    command: Option<&str>,
    items: &[Item],
    sources: Sources,
    progress: std::sync::Arc<crate::engine::Progress>,
) -> Result<Prepared> {
    let mut copies = Copies {
        sources,
        progress,
        ..Default::default()
    };
    let mut paths = Vec::new();
    let mut calls = Vec::new();
    if let Some(command) = command {
        calls = expand(command, items, &mut copies)?;
    } else {
        for [path, _] in items {
            paths.push(copies.local(path)?);
        }
    }
    Ok(Prepared {
        calls,
        paths,
        copies,
    })
}

fn application(args: &[OsString]) -> Command {
    let mut command = Command::new(&args[0]);
    crate::safety::scrub_sfs_env(&mut command);
    command.args(&args[1..]);
    command
}

impl Prepared {
    #[cfg(test)]
    pub(crate) fn session_dir(&self) -> PathBuf {
        self.copies.dir.as_ref().unwrap().path().to_owned()
    }

    // Some macros reuse the same copy across calls. Wait for the last
    // editor before publishing anything, then write each distinct copy once.
    pub fn edit(mut self) -> Result<usize> {
        ensure!(
            !self.calls.is_empty() && !self.copies.order.is_empty(),
            "回写需要自定义编辑器和远程临时副本，请使用 %local_path% 或 %local_paths%"
        );
        let copies = &mut self.copies;
        for remote in &copies.order {
            ensure!(
                copies.sources[remote].editable(),
                "此远程连接为只读，无法回写 {}",
                remote.display()
            );
        }
        // Write the map before handing the directory to a third-party
        // application. It is removed with the copies on success.
        if copies.order.len() > 1 {
            let mut index = std::collections::BTreeMap::new();
            for (i, remote) in copies.order.iter().enumerate() {
                let address = remote.to_string_lossy();
                index.insert(
                    format!("{:04}", i + 1),
                    crate::engine::remote::redact(&address).into_owned(),
                );
            }
            let path = copies.dir.as_ref().unwrap().path().join("sources.json");
            serde_json::to_writer_pretty(std::fs::File::create_new(path)?, &index)?;
        }
        let mut started = false;
        let mut written = 0;
        let result = (|| {
            for args in self.calls {
                let mut child = application(&args).spawn().context("无法启动编辑器")?;
                started = true;
                let status = child.wait().context("无法确认编辑器退出状态")?;
                ensure!(
                    status.success(),
                    "编辑器异常退出（{status}），未上传任何副本"
                );
            }
            for remote in &copies.order {
                let local = &copies.paths[remote];
                let changed = copies.sources[remote]
                    .write_back(local, &Default::default())
                    .with_context(|| {
                        format!(
                            "无法确认 {} 的回写结果，对应副本为 {}",
                            remote.display(),
                            local.display()
                        )
                    })?;
                written += usize::from(changed);
            }
            Ok(written)
        })();
        result.map_err(|e: anyhow::Error| {
            if !started {
                return e;
            }
            let folder = copies.dir.take().unwrap().keep();
            e.context(format!(
                "已回写 {written} 个文件，已停止后续操作。编辑目录已保留在 {}",
                folder.display()
            ))
        })
    }

    pub fn launch(self, cache: &mut Vec<tempfile::TempDir>) -> Result<()> {
        cache.extend(self.copies.dir);
        for path in self.paths {
            crate::safety::open_detached_clean(path)?;
        }
        for args in self.calls {
            let mut child = application(&args)
                .spawn()
                .with_context(|| format!("无法启动 {}", args[0].to_string_lossy()))?;
            std::thread::Builder::new()
                .name("external-app".into())
                .spawn(move || {
                    let _ = child.wait();
                })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn expand(command: &str, items: &[Item]) -> Result<Vec<Vec<OsString>>> {
        super::expand(command, items, &mut Copies::default())
    }
    #[test]
    fn time_macros_are_single_arguments_in_both_contexts() {
        let args = post_arguments("log --at=%TimeStamp% 100%%").unwrap();
        assert_eq!(args.len(), 3);
        assert_eq!(args[1].len(), 22);
        assert_eq!(args[2], "100%");
        assert!(post_arguments("log %item_path%").is_err());
        assert!(post_arguments("log %SFS_SMTP_PASSWORD%").is_err());
        if let Some(path) = std::env::var_os("PATH") {
            assert_eq!(
                post_arguments("log %PATH%").unwrap(),
                [OsString::from("log"), path.clone()]
            );
            assert_eq!(
                post_arguments("log %path%").unwrap(),
                [OsString::from("log"), path]
            );
        }
        let temp_args = post_arguments("log %TEMP% %tmp%").unwrap();
        assert_eq!(temp_args.len(), 3);
        assert!(!temp_args[1].is_empty() && !temp_args[2].is_empty());
        if let Some(host) = crate::paths::env_var_os_ci("ComputerName") {
            assert_eq!(
                post_arguments("log %ComputerName%").unwrap(),
                [OsString::from("log"), host]
            );
        }
        if let Some(user) = crate::paths::env_var_os_ci("UserName") {
            assert_eq!(
                post_arguments("log %UserName%").unwrap(),
                [OsString::from("log"), user]
            );
        }
        let calls = expand(
            "log %TimeStamp% %item_paths%",
            &[[PathBuf::from("/%date%"), PathBuf::new()]],
        )
        .unwrap();
        assert_eq!(calls[0][1].len(), 17);
        assert_eq!(calls[0][2], "/%date%");
    }

    #[test]
    fn paths_are_single_arguments_and_never_reparsed() {
        let items = [
            [
                PathBuf::from("/a/图 '%item_path2%' & $.txt"),
                PathBuf::from("/b/x"),
            ],
            [PathBuf::from("/a/y"), PathBuf::new()],
        ];
        let calls = expand(
            r#""my diff" --file="%local_path%" %item_name2% %parent_path% %local_path2%"#,
            &items,
        )
        .unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0],
            [
                "my diff",
                "--file=/a/图 '%item_path2%' & $.txt",
                "x",
                "/a",
                "/b/x"
            ]
        );
        assert_eq!(calls[1], ["my diff", "--file=/a/y", "", "/a", ""]);
        let list = expand("view \"%item_paths%\" %item_names% %parent_paths%", &items).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(
            list[0],
            [
                "view",
                "/a/图 '%item_path2%' & $.txt",
                "/a/y",
                "图 '%item_path2%' & $.txt",
                "y",
                "/a",
                "/a"
            ]
        );
        assert_eq!(expand("view %parent_path%", &items).unwrap().len(), 1);
        assert_eq!(
            expand("view %item_folder% %item_folder2%", &items).unwrap()[0],
            ["view", "/a", "/b"]
        );
        for invalid in ["view %missing%", "view \"oops", "view | cat", "%item_path%"] {
            assert!(expand(invalid, &items).is_err());
        }
    }
}
