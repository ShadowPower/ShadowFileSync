//! Legacy FreeFileSync %csidl_*% names. Query the shell rather than
//! concatenating profile paths, which would ignore known-folder redirection.
use anyhow::{Context, Result, ensure};
use std::{ffi::OsString, os::windows::ffi::OsStringExt, ptr::null_mut};
use windows_sys::Win32::{System::Com::CoTaskMemFree, UI::Shell::*};

pub(super) fn folder(name: &str) -> Result<Option<String>> {
    let lower = name.to_ascii_lowercase();
    let Some(key) = lower.strip_prefix("csidl_") else {
        return Ok(None);
    };
    let id = match key.replace('_', "").as_str() {
        "desktop" | "desktopdirectory" => FOLDERID_Desktop,
        "personal" | "documents" | "mydocuments" => FOLDERID_Documents,
        "downloads" => FOLDERID_Downloads,
        "music" | "mymusic" => FOLDERID_Music,
        "videos" | "myvideo" => FOLDERID_Videos,
        "pictures" | "mypictures" => FOLDERID_Pictures,
        "appdata" | "roamingappdata" => FOLDERID_RoamingAppData,
        "localappdata" => FOLDERID_LocalAppData,
        "commonappdata" | "programdata" => FOLDERID_ProgramData,
        "commonprograms" => FOLDERID_CommonPrograms,
        "commonstartmenu" => FOLDERID_CommonStartMenu,
        "commonstartup" => FOLDERID_CommonStartup,
        "commontemplates" => FOLDERID_CommonTemplates,
        "commondesktopdirectory" | "publicdesktop" => FOLDERID_PublicDesktop,
        "commondocuments" | "publicdocuments" => FOLDERID_PublicDocuments,
        "commonmusic" | "publicmusic" => FOLDERID_PublicMusic,
        "commonpictures" | "publicpictures" => FOLDERID_PublicPictures,
        "commonvideo" | "publicvideos" => FOLDERID_PublicVideos,
        "publicdownloads" => FOLDERID_PublicDownloads,
        "profile" => FOLDERID_Profile,
        "public" => FOLDERID_Public,
        "favorites" => FOLDERID_Favorites,
        "fonts" => FOLDERID_Fonts,
        "nethood" => FOLDERID_NetHood,
        "programfiles" => FOLDERID_ProgramFiles,
        "programfilesx86" => FOLDERID_ProgramFilesX86,
        "programfilescommon" => FOLDERID_ProgramFilesCommon,
        "programfilescommonx86" => FOLDERID_ProgramFilesCommonX86,
        "programs" => FOLDERID_Programs,
        "quicklaunch" => FOLDERID_QuickLaunch,
        "recent" => FOLDERID_Recent,
        "sendto" => FOLDERID_SendTo,
        "startmenu" => FOLDERID_StartMenu,
        "startup" => FOLDERID_Startup,
        "system" => FOLDERID_System,
        "systemx86" => FOLDERID_SystemX86,
        "templates" => FOLDERID_Templates,
        "windows" => FOLDERID_Windows,
        _ => return Ok(None),
    };
    let mut path = null_mut();
    // SAFETY: SHGetKnownFolderPath returns a COM-allocated NUL-terminated
    // string. Free even a non-null result returned with a failure status.
    let result = unsafe {
        let hr = SHGetKnownFolderPath(&id, 0, null_mut(), &mut path);
        let value = if hr >= 0 && !path.is_null() {
            let mut len = 0;
            while *path.add(len) != 0 {
                len += 1;
            }
            Some(OsString::from_wide(std::slice::from_raw_parts(path, len)))
        } else {
            None
        };
        CoTaskMemFree(path.cast());
        value
    };
    let text = result
        .with_context(|| format!("Windows 无法解析目录 %{name}%"))?
        .into_string()
        .ok()
        .context("Windows 用户目录名称不是有效 Unicode")?;
    ensure!(
        std::path::Path::new(&text).is_absolute(),
        "Windows 用户目录路径无效"
    );
    Ok(Some(text))
}

#[test]
fn resolves_shell_profile_and_preserves_suffix() {
    let root = folder("CSIDL_Profile").unwrap().unwrap();
    assert_eq!(
        super::resolve(r"%CsIdL_pRoFiLe%\文 档", chrono::Local::now()).unwrap(),
        std::path::Path::new(&root).join("文 档")
    );
    assert!(folder("csidl_unrecognized").unwrap().is_none());
}
