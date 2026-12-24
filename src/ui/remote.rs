use super::*;
use engine::remote::{Address, Auth, Protocol};

#[derive(Clone, Copy)]
pub(super) enum Archive {
    Task,
    Group,
    Legacy,
}
#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Resume {
    #[default]
    None,
    Compare,
    Monitor,
}
#[derive(Default)]
pub(super) struct Editor {
    left: bool,
    archive: Option<Archive>,
    copy_to: bool,
    resume: Resume,
    show: bool,
    address: Address,
    password: String,
    persist_google: bool,
    persist_secret: bool,
    pending: Option<mpsc::Receiver<Result<Vec<String>>>>,
    mtp_scan: Option<mpsc::Receiver<Result<Vec<engine::remote::mtp::DeviceInfo>>>>,
    mtp_devices: Vec<engine::remote::mtp::DeviceInfo>,
    login: Option<(Arc<()>, mpsc::Receiver<Result<()>>)>,
    folders: Vec<String>,
    locations: bool,
    message: String,
    failed: bool,
}
impl Editor {
    pub fn prompt(job: &Job) -> Option<(usize, Self)> {
        Self::prompt_with(job, Resume::Compare)
    }
    pub fn prompt_monitor(job: &Job) -> Option<(usize, Self)> {
        Self::prompt_with(job, Resume::Monitor)
    }
    fn prompt_with(job: &Job, resume: Resume) -> Option<(usize, Self)> {
        for (i, pair) in job.pairs.iter().enumerate() {
            let rule = job.protection_for(i);
            for (left, archive, raw) in [
                (true, false, &pair.left),
                (false, false, &pair.right),
                (false, true, &rule.folder),
            ] {
                if archive && rule.deletion != crate::model::Deletion::Versions {
                    continue;
                }
                if engine::remote::is_remote(raw)
                    && let Ok(address) = Address::parse(raw)
                    && address.needs_password()
                {
                    return Some((
                        i,
                        Self {
                            left,
                            archive: archive.then_some(if pair.local.protection.is_some() {
                                Archive::Group
                            } else {
                                Archive::Task
                            }),
                            address,
                            show: true,
                            resume,
                            ..Default::default()
                        },
                    ));
                }
            }
        }
        None
    }
    fn start_mtp_scan(&mut self) {
        if self.mtp_scan.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.mtp_scan = Some(rx);
        self.message = tr("正在扫描 USB MTP 设备…").into();
        self.failed = false;
        std::thread::spawn(move || {
            let _ = tx.send(engine::remote::mtp::list_devices());
        });
    }
    pub fn open(&mut self, ui: &mut Ui<'_>, left: bool, raw: &str) {
        let parsed = Address::parse(raw)
            .ok()
            .filter(|a| a.protocol != Protocol::Peer)
            .unwrap_or_default();
        let is_mtp = parsed.protocol == Protocol::Mtp;
        *self = Self {
            left,
            address: parsed,
            ..Default::default()
        };
        if is_mtp {
            self.start_mtp_scan();
        }
        ui.open_dialog("remote");
    }
    pub fn open_protocol(&mut self, ui: &mut Ui<'_>, left: bool, raw: &str, protocol: Protocol) {
        let parsed = Address::parse(raw)
            .ok()
            .filter(|a| {
                a.protocol == protocol
                    || (protocol == Protocol::Sftp
                        && matches!(a.protocol, Protocol::Ftp | Protocol::Sftp))
            })
            .unwrap_or_else(|| {
                let mut a = Address {
                    protocol,
                    port: if protocol == Protocol::Sftp { 22 } else { 21 },
                    tls: protocol == Protocol::Ftp,
                    folder: "/".into(),
                    ..Default::default()
                };
                a.user.clear();
                a.host.clear();
                a
            });
        let is_mtp = parsed.protocol == Protocol::Mtp;
        *self = Self {
            left,
            address: parsed,
            ..Default::default()
        };
        if is_mtp {
            self.start_mtp_scan();
        }
        ui.open_dialog("remote");
    }
    pub(super) fn copy_destination(&mut self, ui: &mut Ui<'_>, text: &str) {
        self.open(ui, false, text);
        self.copy_to = true;
    }
    pub(super) fn archive(&mut self, ui: &mut Ui<'_>, source: Archive, raw: &str) {
        self.open(ui, false, raw);
        self.archive = Some(source);
    }
    fn clear(&mut self) {
        self.login = None;
        self.pending = None;
        self.mtp_scan = None;
        self.folders.clear();
        self.locations = false;
        self.message.clear();
        self.failed = false;
    }
    fn normalized(&self) -> Result<Address> {
        let addr = &self.address;
        anyhow::ensure!(
            !addr.host.contains(['/', '\\', '@', '|'])
                && !addr.user.contains(['/', '\\', '|'])
                && !addr.folder.contains('|')
                && !addr.key_file.contains('|'),
            tr("请分别填写主机、用户名和目录")
        );
        let mut addr = addr.clone();
        addr.host = if matches!(addr.protocol, Protocol::Ftp | Protocol::Sftp) {
            addr.host.trim().trim_matches(['[', ']']).to_owned()
        } else {
            addr.host.trim().to_owned()
        };
        addr.folder = format!("/{}", addr.folder.trim_matches('/'));
        Address::parse(&addr.phrase())
    }
    fn browse(&mut self, locations: bool) -> Result<()> {
        self.clear();
        self.locations = locations;
        let address = self.normalized()?;
        let password = self.password.clone();
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(if locations {
                address.google_locations(password)
            } else {
                address.browse(password)
            });
        });
        Ok(())
    }
    fn poll(&mut self, ui: &mut Ui<'_>) {
        if let Some(rx) = &self.mtp_scan {
            match rx.try_recv() {
                Ok(Ok(devices)) => {
                    self.failed = false;
                    self.message = if devices.is_empty() {
                        tr("未检测到 MTP 设备，请解锁手机并切换为「文件传输」模式").into()
                    } else {
                        tf("发现 {0} 台设备", &[&devices.len()])
                    };
                    self.mtp_devices = devices;
                    self.mtp_scan = None;
                }
                Ok(Err(e)) => {
                    self.failed = true;
                    self.message = format!("{e:#}");
                    self.mtp_scan = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.failed = true;
                    self.message = tr("扫描 MTP 设备已中断").into();
                    self.mtp_scan = None;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ui.request_repaint_after(Duration::from_millis(80));
                }
            }
        }
        if let Some((_, rx)) = &self.login {
            match rx.try_recv() {
                Ok(Ok(())) => {
                    self.password.clear();
                    self.login = None;
                    if self.browse(true).is_ok() {
                        self.message = tr("Google 授权成功，正在读取云端位置…").into();
                        ui.request_repaint_after(Duration::from_millis(60));
                    } else {
                        self.message = tr("Google 授权成功，可以读取目录。").into();
                    }
                    return;
                }
                Ok(Err(err)) => {
                    self.failed = true;
                    self.message = format!("{err:#}");
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ui.request_repaint_after(Duration::from_millis(100));
                    return;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.failed = true;
                    self.message = tr("授权已中断").into();
                }
            }
            self.login = None;
        }
        let Some(rx) = &self.pending else { return };
        match rx.try_recv() {
            Ok(Ok(list)) => {
                self.message = if self.locations {
                    tr("请选择要访问的云端位置（重名项已自动隐藏）").into()
                } else {
                    tf("连接成功，当前目录下有 {0} 个文件夹", &[&list.len()])
                };
                self.folders = list;
            }
            Ok(Err(e)) => {
                self.message = format!("{e:#}");
                self.failed = true;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.message = tr("连接已中断").into();
                self.failed = true;
            }
            Err(mpsc::TryRecvError::Empty) => {
                ui.request_repaint_after(Duration::from_millis(60));
                return;
            }
        }
        self.pending = None;
    }
}

impl Desktop {
    pub(super) fn remote_dialog(&mut self, ui: &mut Ui<'_>) {
        let focus = std::mem::take(&mut self.connection.show);
        if focus {
            ui.open_dialog("remote");
        }
        if !ui.is_dialog_open("remote") {
            self.connection.password.clear();
            self.connection.pending = None;
            self.connection.mtp_scan = None;
            self.connection.login = None;
            return;
        }
        let editor = &mut self.connection;
        let mut apply = None;
        let mut forgotten = false;
        let mut keyring_rx = None;
        sheet(
            ui,
            "remote",
            if editor.copy_to {
                "远程复制目标"
            } else if editor.archive.is_some() {
                "存档远程连接"
            } else if editor.left {
                "左侧远程连接"
            } else {
                "右侧远程连接"
            },
            476,
            |ui| {
                let t = ui.theme();
                let height = ui.window_size().1;
                let drive = ui.scroll().fill().pr(12).gap(12).children(|ui| {
                    let a = &mut editor.address;
                    let before = a.phrase();
                    let identity = a.key();
                    let old = a.protocol;
                    ui.segmented(&mut a.protocol)
                        .w_fill()
                        .aria_label(tr("远程协议"))
                        .children(|group| {
                            group.item(Protocol::Ftp, "FTP / FTPS");
                            group.item(Protocol::Sftp, "SFTP");
                            group.item(Protocol::Drive, "Google Drive");
                            group.item(Protocol::Mtp, "MTP");
                        });
                    let mut reload = false;
                    let mut locations = false;
                    let mut rescan_mtp = false;
                    if old != a.protocol {
                        let protocol = a.protocol;
                        *a = Address::default();
                        a.protocol = protocol;
                        a.port = if a.protocol == Protocol::Sftp { 22 } else { 21 };
                        a.tls = a.protocol == Protocol::Ftp;
                        a.user.clear();
                        a.host.clear();
                        a.folder = "/".into();
                        editor.mtp_devices.clear();
                        editor.clear();
                        if protocol == Protocol::Mtp {
                            rescan_mtp = true;
                        }
                    }
                    let a = &mut editor.address;
                    let drive = a.protocol == Protocol::Drive;
                    let mtp = a.protocol == Protocol::Mtp;
                    if mtp {
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            let avail = engine::remote::mtp::is_available();
                            ui.text(engine::remote::mtp::backend_hint())
                                .text_size(12)
                                .text_color(if avail { t.muted_foreground } else { orange(t) })
                                .w_fill();
                            if ui
                                .button(tr("重新扫描"))
                                .icon(I::Sync)
                                .small()
                                .outline()
                                .disabled(editor.mtp_scan.is_some())
                                .clicked()
                            {
                                rescan_mtp = true;
                            }
                        });
                        let a = &mut editor.address;
                        if !editor.mtp_devices.is_empty() {
                            ui.column()
                                .w_fill()
                                .p(8)
                                .gap(6)
                                .rounded(6)
                                .bg(t.muted)
                                .children(|ui| {
                                    for dev in &editor.mtp_devices {
                                        let title = if dev.serial.is_empty() {
                                            format!("{} ({})", dev.name, dev.model)
                                        } else {
                                            format!("{} ({}, {})", dev.name, dev.model, dev.serial)
                                        };
                                        ui.text(&title).font_semibold().text_size(12);
                                        if dev.storages.is_empty() {
                                            if ui
                                                .button(tf("选择设备：{0}", &[&dev.name]))
                                                .small()
                                                .ghost()
                                                .clicked()
                                            {
                                                a.host = dev
                                                    .selection_name(&editor.mtp_devices)
                                                    .to_owned();
                                                a.user.clear();
                                                a.folder = "/".into();
                                                reload = true;
                                            }
                                        } else {
                                            for st in &dev.storages {
                                                let label = tf(
                                                    "{0}   可用 {1} / {2}",
                                                    &[
                                                        &st.name,
                                                        &bytes(st.free_bytes),
                                                        &bytes(st.total_bytes),
                                                    ],
                                                );
                                                if ui
                                                    .button(label)
                                                    .icon(I::HardDrive)
                                                    .small()
                                                    .ghost()
                                                    .w_fill()
                                                    .clicked()
                                                {
                                                    a.host = dev
                                                        .selection_name(&editor.mtp_devices)
                                                        .to_owned();
                                                    a.user = st.name.clone();
                                                    a.folder = "/".into();
                                                    reload = true;
                                                }
                                            }
                                        }
                                    }
                                });
                        }
                        ui.collapsible(tr("手动指定设备与存储")).children(|ui| {
                            ui.row().w_fill().gap(8).children(|ui| {
                                ui.column().w_fill().gap(6).children(|ui| {
                                    ui.text(tr("设备名称")).font_medium();
                                    ui.text_input(&mut a.host)
                                        .w_fill()
                                        .placeholder(tr("如 Pixel 8 / 设备型号 / 序列号"));
                                });
                                ui.column().w_fill().gap(6).children(|ui| {
                                    ui.text(tr("存储位置")).font_medium();
                                    ui.text_input(&mut a.user)
                                        .w_fill()
                                        .placeholder(tr("留空默认首个存储"));
                                });
                            });
                        });
                    }
                    let a = &mut editor.address;
                    let mut authorize = false;
                    if drive {
                        ui.column().w_fill().gap(6).children(|ui| {
                            ui.text(tr("Google 账号邮箱")).font_medium();
                            ui.row().w_fill().gap(8).children(|ui| {
                                ui.text_input(&mut a.user)
                                    .w_fill()
                                    .placeholder("user@example.com");
                                authorize = ui
                                    .button(tr("浏览器授权"))
                                    .icon(I::ExternalLink)
                                    .primary()
                                    .disabled(editor.login.is_some())
                                    .clicked();
                            });
                        });
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.switch(&mut editor.persist_google, tr("保存到系统凭据库"));
                            ui.spacer();
                            ui.text(tr("超时（秒）")).muted().text_size(13);
                            ui.number_input(&mut a.timeout, 1..=600).w(66);
                        });
                        if editor.archive.is_none() && !editor.copy_to {
                            ui.switch(&mut a.shortcuts, tr("跟随快捷方式（仅作只读来源）"));
                        }
                        if !matches!(editor.archive, Some(Archive::Legacy)) {
                            ui.switch(
                                &mut a.documents,
                                tr("包含 Google 在线文档（需同账号双侧启用）"),
                            );
                        }
                        // Keep the same input (and focus) for the entire credential prompt.
                        // Switching widgets on the first character drops subsequent keystrokes.
                        if editor.resume != Resume::None {
                            ui.column().w_fill().gap(4).children(|ui| {
                                ui.text(tr("OAuth 访问令牌")).font_medium();
                                let input = ui
                                    .text_input(&mut editor.password)
                                    .password()
                                    .w_fill()
                                    .placeholder(tr("仅本次使用，留空请点击上方浏览器授权"))
                                    .response();
                                if focus {
                                    ui.focus(&input);
                                }
                            });
                        } else {
                            ui.collapsible(tr("高级：手动输入 OAuth 访问令牌"))
                                .children(|ui| {
                                    ui.text_input(&mut editor.password)
                                        .password()
                                        .w_fill()
                                        .placeholder(tr("手动输入的令牌仅本次有效"));
                                });
                        }
                    }
                    if a.protocol == Protocol::Sftp {
                        ui.row().w_fill().gap(8).children(|ui| {
                            ui.radio(&mut a.auth, Auth::Password, tr("密码"));
                            ui.radio(&mut a.auth, Auth::Key, tr("密钥文件"));
                            ui.radio(&mut a.auth, Auth::Agent, "SSH Agent");
                            ui.spacer();
                            ui.switch(&mut a.compress, tr("压缩"));
                        });
                        if a.auth == Auth::Key {
                            path_input(ui, &mut a.key_file, tr("本机私钥文件绝对路径"));
                        }
                    }
                    if !drive && !mtp {
                        ui.row().w_fill().gap(8).children(|ui| {
                            ui.column().w_fill().gap(6).children(|ui| {
                                ui.text(tr("服务器")).font_medium();
                                ui.text_input(&mut a.host)
                                    .w_fill()
                                    .placeholder(tr("主机名或 IP 地址"));
                            });
                            ui.column().w(144).gap(6).children(|ui| {
                                ui.text(tr("端口")).font_medium();
                                ui.number_input(&mut a.port, 1..=65535).w_fill();
                            });
                        });
                        ui.row().w_fill().gap(8).children(|ui| {
                            ui.column().w_fill().gap(6).children(|ui| {
                                ui.text(tr("用户名")).font_medium();
                                ui.text_input(&mut a.user)
                                    .w_fill()
                                    .placeholder(tr("用户名"));
                            });
                            if a.auth != Auth::Agent {
                                ui.column().w_fill().gap(6).children(|ui| {
                                    ui.text(if a.auth == Auth::Key {
                                        tr("密钥口令（可留空）")
                                    } else {
                                        tr("密码")
                                    })
                                    .font_medium();
                                    let placeholder = if a.has_cached_credential() {
                                        tr("已保存凭据，留空沿用")
                                    } else if editor.persist_secret {
                                        tr("将保存到系统凭据库")
                                    } else {
                                        tr("仅本次使用")
                                    };
                                    let input = ui
                                        .text_input(&mut editor.password)
                                        .password()
                                        .w_fill()
                                        .placeholder(placeholder)
                                        .response();
                                    if focus {
                                        ui.focus(&input);
                                    }
                                });
                            }
                        });
                        if a.auth != Auth::Agent {
                            ui.row().w_fill().gap(8).children(|ui| {
                                ui.switch(&mut editor.persist_secret, tr("保存到系统凭据库"));
                            });
                        }
                        ui.row().w_fill().gap(5).children(|ui| {
                            if a.protocol == Protocol::Ftp {
                                ui.switch(&mut a.tls, tr("显式 TLS 加密"));
                            }
                            if a.protocol == Protocol::Sftp {
                                let mut n =
                                    a.channels.unwrap_or(engine::remote::DEFAULT_SFTP_CHANNELS);
                                ui.text(tr("遍历通道")).muted().text_size(13);
                                if ui.number_input(&mut n, 1..=32).w(62).changed() {
                                    a.channels = Some(n);
                                }
                            }
                            ui.spacer();
                            ui.text(tr("超时（秒）")).muted().text_size(13);
                            ui.number_input(&mut a.timeout, 1..=600).w(66);
                        });
                        ui.text(if a.protocol == Protocol::Sftp {
                            tr("连接时校验 ~/.ssh/known_hosts 主机密钥。")
                        } else if a.tls {
                            tr("已开启证书校验；未保存凭据时，密码仅在本次会话有效。")
                        } else {
                            tr("普通 FTP 为明文传输，建议开启 TLS 或仅在可信内网使用。")
                        })
                        .text_color(if a.tls || a.protocol != Protocol::Ftp {
                            t.muted_foreground
                        } else {
                            orange(t)
                        })
                        .text_size(13)
                        .w_fill();
                    }
                    line(ui);
                    ui.text(tr("远程目录")).font_medium();
                    ui.row().w_fill().gap(6).children(|ui| {
                        if drive
                            && ui
                                .button(tr("选择位置"))
                                .outline()
                                .disabled(editor.pending.is_some() || editor.login.is_some())
                                .clicked()
                        {
                            locations = true;
                        }
                        if icon_btn(ui, I::ArrowUp, "返回上级目录").clicked()
                            && let Some((parent, _)) =
                                a.folder.trim_end_matches('/').rsplit_once('/')
                        {
                            a.folder = if parent.is_empty() {
                                "/".to_owned()
                            } else {
                                parent.to_owned()
                            };
                            reload = true;
                        }
                        ui.text_input(&mut a.folder)
                            .w_fill()
                            .placeholder("/")
                            .clearable();
                        if ui
                            .button(if drive || mtp {
                                tr("读取目录")
                            } else {
                                tr("连接并读取")
                            })
                            .outline()
                            .disabled(editor.pending.is_some() || editor.login.is_some())
                            .clicked()
                        {
                            reload = true;
                        }
                    });
                    if identity != a.key() {
                        editor.password.clear();
                    }
                    if a.phrase() != before {
                        editor.clear();
                    }
                    if rescan_mtp {
                        editor.start_mtp_scan();
                    }
                    if authorize {
                        editor.clear();
                        match editor.normalized() {
                            Ok(address) => {
                                let (tx, rx) = mpsc::channel();
                                let active = Arc::new(());
                                let weak = Arc::downgrade(&active);
                                let persist = editor.persist_google;
                                editor.login = Some((active, rx));
                                std::thread::spawn(move || {
                                    let res = address
                                        .google_login(weak)
                                        .and_then(|grant| grant.remember(persist, &address));
                                    let _ = tx.send(res);
                                });
                            }
                            Err(e) => {
                                editor.failed = true;
                                editor.message = format!("{e:#}");
                            }
                        }
                    }
                    editor.poll(ui);
                    if editor.login.is_some() {
                        ui.text(tr("请在浏览器完成 Google 授权…")).muted();
                    } else if editor.pending.is_some() {
                        ui.text(tr("正在连接服务器…")).muted();
                    } else if !editor.message.is_empty() {
                        ui.text(message_text(&editor.message))
                            .w_fill()
                            .text_size(13)
                            .text_color(if editor.failed { t.danger } else { green(t) });
                    }
                    if editor.folders.is_empty() {
                        ui.column()
                            .w_fill()
                            .h((height - 550.).clamp(72., 210.))
                            .center()
                            .gap(8)
                            .children(|ui| {
                                ui.icon(I::FolderOpen)
                                    .size(34)
                                    .text_color(t.muted_foreground);
                                ui.text(if mtp {
                                    tr("点击上方手机存储后将自动列出文件夹")
                                } else if drive {
                                    tr("完成授权后点击「选择位置」或「读取目录」")
                                } else {
                                    tr("填好连接信息后点击「连接并读取」浏览远程文件夹")
                                })
                                .muted()
                                .text_size(13);
                            });
                    } else {
                        ui.list(editor.folders.len())
                            .row_height(34)
                            .fill()
                            .h((height - 530.).max(136.))
                            .show(|ui, i| {
                                let name = &editor.folders[i];
                                let label = if name.is_empty() {
                                    tr("我的云端硬盘")
                                } else {
                                    name
                                };
                                if ui.button(label).icon(I::Folder).ghost().w_fill().clicked() {
                                    if editor.locations {
                                        let email = editor.address.user.split(':').next().unwrap();
                                        editor.address.user = if name.is_empty() {
                                            email.to_owned()
                                        } else {
                                            format!("{email}:{name}")
                                        };
                                        editor.address.folder = "/".into();
                                    } else {
                                        editor.address.folder = format!(
                                            "{}/{}",
                                            editor.address.folder.trim_end_matches('/'),
                                            name
                                        );
                                    }
                                    reload = true;
                                }
                            });
                    }
                    if (reload || locations)
                        && let Err(e) = editor.browse(locations)
                    {
                        editor.failed = true;
                        editor.message = format!("{e:#}");
                    }
                    drive
                });
                line(ui);
                ui.row().w_fill().gap(8).children(|ui| {
                    if editor.address.protocol != Protocol::Mtp
                        && ui
                            .button(if drive {
                                tr("清除账号授权")
                            } else {
                                tr("清除凭据")
                            })
                            .ghost()
                            .clicked()
                    {
                        if let Ok(addr) = editor.normalized() {
                            // Clear in-memory cache synchronously and only delete
                            // persisted OS keyring entries asynchronously so a new
                            // password saved right after cannot be wiped in memory.
                            addr.forget_memory();
                            crate::engine::remote::enqueue_keyring(move || {
                                let _ = addr.forget_persisted();
                            });
                            forgotten = true;
                        }
                        editor.password.clear();
                        editor.clear();
                        ui.toast(if drive {
                            tr("已清除本机账号授权与凭据")
                        } else {
                            tr("已清除此连接的凭据")
                        })
                        .success();
                    }
                    ui.spacer();
                    if ui.button(tr("取消")).outline().clicked() {
                        ui.close_dialog("remote");
                    }
                    if ui
                        .button(tr(match editor.resume {
                            Resume::Compare => "继续比较",
                            Resume::Monitor => "继续监视",
                            Resume::None => "使用此目录",
                        }))
                        .primary()
                        .disabled(editor.login.is_some())
                        .clicked()
                    {
                        match editor.normalized() {
                            Ok(addr)
                                if editor.resume != Resume::None
                                    && editor.password.is_empty()
                                    && addr.auth == Auth::Password
                                    && addr.needs_password() =>
                            {
                                ui.toast(tr("请输入密码或访问令牌")).danger();
                            }
                            Ok(addr) => {
                                if !editor.password.is_empty()
                                    || addr.auth != Auth::Password && addr.needs_password()
                                {
                                    let secret = std::mem::take(&mut editor.password);
                                    if editor.persist_secret
                                        && !matches!(
                                            addr.protocol,
                                            Protocol::Drive | Protocol::Mtp | Protocol::Peer
                                        )
                                        && (!secret.is_empty() || addr.auth != Auth::Password)
                                    {
                                        let save_addr = addr.clone();
                                        let save_secret = secret.clone();
                                        let (tx, rx) = mpsc::channel();
                                        keyring_rx = Some(rx);
                                        crate::engine::remote::enqueue_keyring(move || {
                                            let result = save_addr
                                                .save_secret_to_keyring(&save_secret)
                                                .map(|()| String::new())
                                                .map_err(|e| {
                                                    anyhow::anyhow!(tf(
                                                        "保存到系统凭据库失败：{0}",
                                                        &[&format_args!("{e:#}")],
                                                    ))
                                                });
                                            let _ = tx.send(result);
                                        });
                                    }
                                    addr.remember(secret);
                                }
                                apply = Some((editor.left, addr.phrase()));
                                ui.close_dialog("remote");
                            }
                            Err(err) => {
                                ui.toast(message_text(&format!("{err:#}"))).danger();
                            }
                        }
                    }
                });
            },
        );
        let copy_to = editor.copy_to;
        let archive = editor.archive;
        let resume = editor.resume;
        if let Some(rx) = keyring_rx {
            self.bg_tasks.push(rx);
        }
        if forgotten
            && !copy_to
            && !matches!(archive, Some(Archive::Legacy))
            && (archive.is_none() || resume != Resume::None)
        {
            self.reset();
        }
        if let Some((left, phrase)) = apply {
            if copy_to {
                self.results.copy_to.set_destination(phrase);
                return;
            }
            let index = self.pair;
            if let Some(archive) = archive {
                if matches!(archive, Archive::Legacy) {
                    self.history.set_archive(phrase);
                    return;
                }
                let job = if resume != Resume::None {
                    self.edit()
                } else {
                    &mut self.draft
                };
                match archive {
                    Archive::Task => job.protection.folder = phrase,
                    Archive::Group => {
                        job.pairs[index]
                            .local
                            .protection
                            .get_or_insert_default()
                            .folder = phrase
                    }
                    Archive::Legacy => unreachable!(),
                }
                if resume == Resume::None {
                    return;
                }
            } else {
                let pair = &mut self.edit().pairs[index];
                if left {
                    pair.left = phrase
                } else {
                    pair.right = phrase
                }
            }
            self.reset();
            self.changed();
            match resume {
                Resume::None => (),
                Resume::Compare => {
                    self.start(false);
                    ui.request_repaint();
                }
                Resume::Monitor => {
                    self.start_monitor(ui);
                    ui.request_repaint();
                }
            }
        }
    }
}
