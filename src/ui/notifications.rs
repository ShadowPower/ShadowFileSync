//! Play local WAV files off the UI thread. A missing player or unavailable
//! audio device must never change a completed synchronization's result.
use super::*;

pub(super) fn play(path: &str) {
    if path.is_empty() {
        return;
    }
    let path = PathBuf::from(path);
    let _ = std::thread::Builder::new()
        .name("notification".into())
        .spawn(move || {
            if path.is_absolute()
                && !crate::safety::is_windows_unc_or_device(&path)
                && path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("wav"))
                && path.is_file()
            {
                play_file(&path);
            }
        });
}

#[cfg(windows)]
fn play_file(path: &Path) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_FILENAME, SND_NODEFAULT};
    let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    // Synchronous playback keeps the NUL-terminated buffer alive for the call.
    unsafe {
        PlaySoundW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            SND_FILENAME | SND_NODEFAULT,
        );
    }
}
#[cfg(not(windows))]
fn play_file(path: &Path) {
    use std::process::{Command, Stdio};
    let players: &[&str] = if cfg!(target_os = "macos") {
        &["/usr/bin/afplay"]
    } else {
        &["/usr/bin/pw-play", "/usr/bin/paplay", "/usr/bin/aplay"]
    };
    for player in players {
        let mut cmd = Command::new(player);
        crate::safety::scrub_sfs_env(&mut cmd);
        if cmd
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        {
            break;
        }
    }
}
fn synthesize_chime_wav(notes: &[(f32, f32)]) -> Vec<u8> {
    let sample_rate: u32 = 22050;
    let mut samples = Vec::<i16>::new();
    for &(freq, secs) in notes {
        let count = (sample_rate as f32 * secs) as usize;
        for i in 0..count {
            let t = i as f32 / sample_rate as f32;
            let attack = (t / 0.01).min(1.0);
            let decay = (-4.5 * t / secs.max(0.05)).exp();
            let env = attack * decay * 0.35;
            let wave = (2.0 * std::f32::consts::PI * freq * t).sin();
            samples.push((wave * env * i16::MAX as f32) as i16);
        }
    }
    let data_bytes = (samples.len() * 2) as u32;
    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // Mono
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    for s in samples {
        wav.extend_from_slice(&s.to_le_bytes());
    }
    wav
}

fn ensure_builtin_sounds(data: &Path) -> Result<[String; 3]> {
    let dir = data.join("sounds");
    std::fs::create_dir_all(&dir)?;
    let specs: [(&str, &[(f32, f32)]); 3] = [
        ("compare-done.wav", &[(659.25, 0.14), (880.0, 0.22)]),
        (
            "sync-done.wav",
            &[(523.25, 0.14), (659.25, 0.14), (783.99, 0.28)],
        ),
        ("alert.wav", &[(440.0, 0.16), (349.23, 0.26)]),
    ];
    let mut out: [String; 3] = Default::default();
    for (i, (name, notes)) in specs.into_iter().enumerate() {
        let path = dir.join(name);
        if !path.is_file() {
            std::fs::write(&path, synthesize_chime_wav(notes))?;
        }
        out[i] = path.to_string_lossy().into_owned();
    }
    Ok(out)
}

impl Desktop {
    pub(super) fn sounds(&mut self, ui: &mut Ui<'_>) {
        ui.row().w_fill().gap(8).children(|ui| {
            ui.text(tr("提示音")).font_semibold();
            ui.spacer();
            if ui
                .button(tr("使用内置默认音效"))
                .small()
                .outline()
                .clicked()
            {
                match ensure_builtin_sounds(&self.data) {
                    Ok(paths) => {
                        self.settings.sounds = paths;
                        self.changed();
                        ui.toast(tr("已启用内置默认提示音")).success();
                    }
                    Err(e) => {
                        ui.toast(tf("生成内置提示音失败：{0}", &[&format_args!("{:#}", e)]))
                            .danger();
                    }
                }
            }
            if ui.button(tr("全部静音")).small().ghost().clicked() {
                self.settings.sounds = Default::default();
                self.changed();
            }
        });
        ui.text(tr("支持本地 WAV 文件，留空表示静音。"))
            .muted()
            .text_size(12);
        let mut changed = false;
        for (i, (key, label)) in [
            ("compare-sound", tr("比较完成")),
            ("sync-sound", tr("同步完成")),
            ("alert-sound", tr("等待处理")),
        ]
        .into_iter()
        .enumerate()
        {
            let path = &mut self.settings.sounds[i];
            if let Some(file) = ui
                .file_dialog_result(key)
                .and_then(|paths| paths.first())
                .and_then(|p| p.to_str())
            {
                *path = file.into();
                changed = true;
            }
            ui.row().w_fill().gap(6).children(|ui| {
                ui.text(tr(label)).text_size(13);
                let before = path.clone();
                ui.text_input(path)
                    .w_fill()
                    .placeholder(tr("静音"))
                    .clearable();
                changed |= before != *path;
                if icon_btn(ui, I::FolderOpen, "选择 WAV 文件").clicked() {
                    ui.show_file_dialog(
                        key,
                        FileDialog::open_file()
                            .title(tr("选择提示音"))
                            .filter("WAV", &["wav"]),
                    );
                }
                if ui
                    .button(tr("试听"))
                    .small()
                    .outline()
                    .disabled(path.is_empty())
                    .clicked()
                {
                    play(path);
                }
            });
        }
        if changed {
            self.changed();
        }
    }
}
