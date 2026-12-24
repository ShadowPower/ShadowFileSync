//! Windows canonical paths are needed for I/O and history keys. Only change
//! their presentation, including paths embedded in diagnostics.
use super::*;
use std::borrow::Cow;

const PREFIX: &str = r"\\?\";

// Return the prefix length to skip and its user-facing replacement.
// Volume GUIDs and device namespaces have no equivalent ordinary path.
fn replacement(tail: &str) -> Option<(usize, &'static str)> {
    if matches!(tail.as_bytes(), [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic()) {
        return Some((0, ""));
    }
    if tail.get(..4)?.eq_ignore_ascii_case(r"UNC\") {
        let (server, share) = tail[4..].split_once('\\')?;
        if !server.is_empty() && !share.is_empty() && !share.starts_with('\\') {
            return Some((4, r"\\"));
        }
    }
    None
}

fn windows_label(value: &str) -> Cow<'_, str> {
    if let Some(tail) = value.strip_prefix(PREFIX)
        && let Some((skip, prefix)) = replacement(tail)
    {
        return if prefix.is_empty() {
            Cow::Borrowed(tail)
        } else {
            Cow::Owned(format!("{prefix}{}", &tail[skip..]))
        };
    }
    Cow::Borrowed(value)
}

pub(super) fn path_label(value: &str) -> Cow<'_, str> {
    if let Some((dev_id, remote_path)) = crate::peer::parse_peer_uri(value) {
        let name = crate::peer::get_active_session(&dev_id)
            .map(|s| s.device_name.clone())
            .unwrap_or_else(|| crate::peer::identity::short_id(&dev_id));
        return Cow::Owned(format!("[{name}] {remote_path}"));
    }
    if cfg!(windows) {
        windows_label(value)
    } else {
        Cow::Borrowed(value)
    }
}

pub(super) fn short_folder_label(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let last_segment = |path: &str| {
        path.split(['/', '\\'])
            .rfind(|part| !part.is_empty())
            .map(str::to_owned)
    };
    if let Some((dev_id, remote_path)) = crate::peer::parse_peer_uri(trimmed) {
        let name = crate::peer::get_active_session(&dev_id)
            .map(|s| s.device_name.clone())
            .unwrap_or_else(|| crate::peer::identity::short_id(&dev_id));
        let leaf = last_segment(&remote_path).unwrap_or(remote_path);
        return format!("[{name}] {leaf}");
    }
    if engine::remote::is_remote(trimmed)
        && let Ok(addr) = engine::remote::Address::parse(trimmed)
    {
        let leaf = last_segment(&addr.folder);
        return match addr.protocol {
            engine::remote::Protocol::Drive => match leaf {
                Some(name) => format!("[Drive] {name}"),
                None if !addr.user.is_empty() => format!("[Drive] {}", addr.user),
                None => "Google Drive".to_owned(),
            },
            engine::remote::Protocol::Mtp if !addr.user.is_empty() => match leaf {
                Some(name) => format!("[{}] {}/{}", addr.host, addr.user, name),
                None => format!("[{}] {}", addr.host, addr.user),
            },
            _ => match (addr.host.is_empty(), leaf) {
                (false, Some(name)) => format!("[{}] {name}", addr.host),
                (false, None) => format!("[{}] /", addr.host),
                (true, Some(name)) => name,
                (true, None) => path_label(trimmed).into_owned(),
            },
        };
    }
    let shown = path_label(trimmed);
    Path::new(shown.as_ref())
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| shown.into_owned())
}

pub(super) fn path_text(path: &Path) -> Cow<'_, str> {
    match path.to_string_lossy() {
        Cow::Borrowed(s) => path_label(s),
        Cow::Owned(s) => Cow::Owned(path_label(&s).into_owned()),
    }
}

fn windows_message(value: &str) -> Cow<'_, str> {
    let mut out = String::new();
    let mut start = 0;
    for (pos, _) in value.match_indices(PREFIX) {
        let tail = pos + PREFIX.len();
        if let Some((skip, prefix)) = replacement(&value[tail..]) {
            out.push_str(&value[start..pos]);
            out.push_str(prefix);
            start = tail + skip;
        }
    }
    if start == 0 {
        return Cow::Borrowed(value);
    }
    out.push_str(&value[start..]);
    Cow::Owned(out)
}

pub(super) fn message_text(value: &str) -> Cow<'_, str> {
    if cfg!(windows) {
        windows_message(value)
    } else {
        Cow::Borrowed(value)
    }
}

pub(super) fn error_text(template: &'static str, error: &impl std::fmt::Display) -> String {
    tf(template, &[&message_text(&format!("{error:#}"))])
}

pub(super) fn path_input(ui: &mut Ui<'_>, value: &mut String, prompt: &str) -> Response {
    let mut draw = |s: &mut String| {
        ui.text_input(s)
            .w_fill()
            .clearable()
            .placeholder(prompt)
            .response()
    };
    if let Some((dev_id, remote_path)) = crate::peer::parse_peer_uri(value) {
        return edit_peer_path(value, &dev_id, remote_path, draw, Response::changed);
    }
    if !cfg!(windows) || !value.starts_with(PREFIX) {
        return draw(value);
    }
    edit_windows_path(value, draw, Response::changed)
}

fn edit_peer_path<R>(
    value: &mut String,
    dev_id: &str,
    remote_path: String,
    edit: impl FnOnce(&mut String) -> R,
    changed: impl FnOnce(&R) -> bool,
) -> R {
    // Show just the clean remote path inside the input box (the device name pill sits right above);
    // preserve `peer://<device_id>` when editing the remote path, or switch cleanly if cleared/replaced.
    let mut shown = remote_path;
    let response = edit(&mut shown);
    if changed(&response) {
        let trimmed = shown.trim();
        if trimmed.is_empty() {
            value.clear();
        } else if crate::engine::remote::is_remote(trimmed) {
            *value = trimmed.to_owned();
        } else if trimmed.starts_with('/') {
            *value = crate::peer::format_peer_uri(dev_id, trimmed);
        } else {
            *value = shown;
        }
    }
    response
}

fn edit_windows_path<R>(
    value: &mut String,
    edit: impl FnOnce(&mut String) -> R,
    changed: impl FnOnce(&R) -> bool,
) -> R {
    // Merely viewing an existing task must not dirty it or change its roots.
    let mut shown = windows_label(value).into_owned();
    let response = edit(&mut shown);
    if changed(&response) {
        *value = shown;
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_drive_and_share_labels() {
        for (raw, expected) in [
            (r"\\?\C:\", r"C:\"),
            (r"\\?\d:\资料\A B.txt", r"d:\资料\A B.txt"),
            (r"\\?\UNC\服务器\共享\文件", r"\\服务器\共享\文件"),
            (r"\\?\unc\nas\share", r"\\nas\share"),
        ] {
            assert_eq!(windows_label(raw), expected);
            assert_eq!(
                path_text(Path::new(raw)),
                if cfg!(windows) { expected } else { raw }
            );
        }
    }

    #[test]
    fn preserves_devices_ordinary_paths_and_other_phrases() {
        for value in [
            r"\\?\Volume{abc}\",
            r"\\?\GLOBALROOT\Device",
            r"\\.\C:",
            r"\\?\UNC\host",
            r"\\?\C:relative",
            r"\\nas\share",
            r"C:\",
            "sftp://host/path",
            "%home%",
        ] {
            assert_eq!(windows_label(value), value);
            assert_eq!(windows_message(value), value);
        }
    }

    #[test]
    fn viewing_an_input_preserves_the_stored_path_until_edited() {
        let original = r"\\?\UNC\nas\share";
        let mut value = original.to_owned();
        edit_windows_path(
            &mut value,
            |shown| assert_eq!(shown, r"\\nas\share"),
            |_| false,
        );
        assert_eq!(value, original);
        edit_windows_path(&mut value, |shown| shown.push_str(r"\docs"), |_| true);
        assert_eq!(value, r"\\nas\share\docs");
    }

    #[test]
    fn multiple_paths_in_one_warning() {
        assert_eq!(
            windows_message(r"无法复制 \\?\C:\源 → \\?\UNC\nas\共享\目标 (\\?\Volume{abc}\)"),
            r"无法复制 C:\源 → \\nas\共享\目标 (\\?\Volume{abc}\)"
        );
    }

    #[test]
    fn peer_path_input_preserves_device_id_and_clears_cleanly() {
        let dev = "41d43b64753c2075aa0680adb2c90961";
        let orig = crate::peer::format_peer_uri(dev, "/StudioDrive/Assets");
        let mut value = orig.clone();
        edit_peer_path(
            &mut value,
            dev,
            "/StudioDrive/Assets".into(),
            |shown| assert_eq!(shown, "/StudioDrive/Assets"),
            |_| false,
        );
        assert_eq!(value, orig);
        edit_peer_path(
            &mut value,
            dev,
            "/StudioDrive/Assets".into(),
            |shown| *shown = "/StudioDrive/Photos".into(),
            |_| true,
        );
        assert_eq!(
            value,
            crate::peer::format_peer_uri(dev, "/StudioDrive/Photos")
        );
        edit_peer_path(
            &mut value,
            dev,
            "/StudioDrive/Photos".into(),
            |shown| shown.clear(),
            |_| true,
        );
        assert!(value.is_empty());
    }

    #[test]
    fn short_folder_label_handles_local_peer_and_remote_paths() {
        assert_eq!(short_folder_label(""), "");
        assert_eq!(short_folder_label("/data/work/Photos"), "Photos");
        assert_eq!(short_folder_label("/"), "/");
        assert_eq!(
            short_folder_label("mtp:/Phone/Internal/"),
            "[Phone] Internal"
        );
        assert_eq!(short_folder_label("mtp:/Phone/SD/DCIM"), "[Phone] SD/DCIM");
        let dev = "41d43b64753c2075aa0680adb2c90961";
        let peer_sub = crate::peer::format_peer_uri(dev, "/StudioDrive/Photos");
        assert!(short_folder_label(&peer_sub).ends_with("] Photos"));
        let peer_root = crate::peer::format_peer_uri(dev, "/");
        assert!(short_folder_label(&peer_root).ends_with("] /"));
        assert!(!short_folder_label(&peer_root).contains(dev));
        assert_eq!(
            short_folder_label("sftp://alice@nas.local:22/backups/docs"),
            "[nas.local] docs"
        );
        assert_eq!(
            short_folder_label("sftp://alice@nas.local:22/"),
            "[nas.local] /"
        );
    }
}
