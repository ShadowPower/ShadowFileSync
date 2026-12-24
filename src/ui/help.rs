//! Keep the common actions short. Provide a concise, user-facing offline manual.
use super::*;

#[derive(Default)]
pub(super) struct Guide {
    tab: u8,
    section: usize,
    query: String,
}
struct Chapter {
    title: &'static str,
    lines: &'static [&'static str],
}

const CHAPTERS: &[Chapter] = &[
    Chapter {
        title: "快速开始：三步完成同步",
        lines: &[
            "1. 选择左右目录：直接拖入两个文件夹，或点击输入框右侧「浏览」选择本地目录，也可展开旁边下拉箭头连接局域网设备、FTP/SFTP、Google Drive 或 MTP 手机。",
            "2. 比较差异（F5）：点击「开始比较」或按 F5。比较过程只读不写，完成后会列出待同步项目，可逐行改方向或取消勾选跳过。",
            "3. 确认并同步（F9）：核对列表后点击「同步」或按 F9，在确认窗口核对操作统计与删除策略后再执行写入。",
            "单侧浏览模式：只选一侧目录时按 F5 可浏览该目录的文件，支持搜索、批量改名（F2）和复制到其他目录（Ctrl+T）。",
            "多文件夹对：一个任务可点击「添加文件夹对」同时管理多组目录，所有组会按顺序一并比较与同步。",
        ],
    },
    Chapter {
        title: "同步模式与方向选择",
        lines: &[
            "双向同步\t两侧的新增、修改与删除互相传播；两边同时修改同一文件时标记为冲突，由你决定保留哪一侧。",
            "向右镜像\t让右侧与左侧完全一致：覆盖右侧差异文件，并删除右侧多余的项目。",
            "向左镜像\t让左侧与右侧完全一致：覆盖左侧差异文件，并删除左侧多余的项目。",
            "向右更新\t把左侧的新增和修改复制到右侧，保留右侧已有文件，不执行删除。",
            "按文件差异自定义\t按仅左侧、仅右侧、左侧较新、右侧较新分别指定同步方向。",
            "按历史变更自定义\t依据上次同步记录，分别指定各侧新增、修改和删除的处理方式。",
            "快捷切换：在路径栏上方直接点击当前同步模式或比较方式即可下拉切换，常用调整无需打开设置窗口。",
        ],
    },
    Chapter {
        title: "文件过滤与忽略规则",
        lines: &[
            "内置预设：在「过滤规则」（F7）中可直接勾选系统临时文件、应用缓存、Web/Node.js、Python 环境、编译输出、版本控制和编辑器配置。",
            "CACHEDIR.TAG 标记：勾选后自动跳过包含标准 CACHEDIR.TAG 缓存标记的目录，两侧均受保护。",
            "项目忽略文件：支持逐层读取 .gitignore、.ignore、.rgignore、.dockerignore、.npmignore、.prettierignore、.eslintignore，任一侧命中的路径在两侧都会跳过。",
            "自定义匹配：支持 *、**、? 和 ! 反选语法，每行一条；包含规则留空表示匹配全部文件。",
            "查看已排除项：比较完成后，可点击底栏「查看排除项」或结果栏右侧工具菜单查看每个文件被排除的原因，因大小或日期被排除的文件可临时勾选纳入本次比较。",
            "临时跳过 vs 本次忽略：取消行首勾选会在本次跳过该文件；右键「本次忽略」会将其从本次统计中隐藏，重新比较后恢复；右键「永久排除到任务规则」会写入任务配置。",
        ],
    },
    Chapter {
        title: "局域网联机、远程服务器与手机",
        lines: &[
            "局域网设备联机：在两台电脑上都打开「设备联机」即可自动发现。首次配对核对两端相同的 6 位数字和颜色后允许连接，之后即可直接在一台电脑上浏览另一台电脑的目录并同步。",
            "跨网段直连：如果使用 Tailscale、ZeroTier 或跨网段局域网，复制对方本机卡片上的地址，在「通过地址连接」中粘贴直连。",
            "FTP / SFTP 服务器：从路径栏来源下拉选择「FTP / SFTP 服务器」，SFTP 支持密码、私钥文件和 SSH Agent，并按多通道并发加速。",
            "Google Drive 云盘：输入账号邮箱后点击「浏览器授权」，授权后点击「选择位置」可切换我的云端硬盘或共享云端硬盘，可选同步 Google 在线文档。",
            "MTP 手机同步：用数据线连接手机并切换为「文件传输」模式，打开「手机 / MTP 设备」会自动扫描，点击存储空间即可浏览手机目录。",
        ],
    },
    Chapter {
        title: "文件保护与历史版本恢复",
        lines: &[
            "移到系统回收站（默认）：被覆盖或删除的旧文件移入系统回收站；若目标磁盘或远程存储不支持回收站，同步前会明确提示。",
            "保留历史版本：被覆盖或删除的旧文件会自动备份到历史版本目录，支持按时间或份数保留，不会丢失。",
            "永久删除：直接移除文件且无法恢复，执行前会在确认窗口以红色警示提醒。",
            "恢复旧版本：启用「保留历史版本」后，点击任务顶栏「历史版本」即可按文件名或时间批次筛选，支持单个文件、勾选多文件或整个目录一键恢复，同名文件自动另存副本不覆盖现有文件。",
        ],
    },
    Chapter {
        title: "实时监视、外部编辑与命令行",
        lines: &[
            "实时监视：点击任务顶栏「实时监视」，监听目录变动并在静默等待后自动刷新预览或自动执行同步；遇到冲突或目录差异过大时自动暂停保护。",
            "目录变动触发命令：在「实时监视」抽屉右上角可切到「监视并运行命令」（兼容 FreeFileSync 的 .ffs_real 配置）。",
            "远程文件外部编辑：选中远程文件按 Ctrl+E，使用如 code --wait %local_paths% 打开并勾选「编辑完成后自动上传修改」，保存关闭编辑器后自动核验并回写远端（旧版本自动保留）。",
            "常用命令行：命令行默认只做只读比较预览，确认后加上 --apply 才会写入。常用参数示例：",
            "shadowfilesync /data/work /mnt/backup --mode mirror --details",
            "shadowfilesync /data/work /mnt/backup --mode mirror --apply --verify --exclude-caches --exclude-cache-tag --ignore-file .gitignore",
            "shadowfilesync --task \"项目资料备份\" --apply --task-log",
            "shadowfilesync /data/work /mnt/backup --mode mirror --realtime 5 --apply",
        ],
    },
];

const STEPS: [(&str, &str, Option<Cmd>); 3] = [
    (
        "选择左右文件夹",
        "直接拖入两个文件夹，或分别点击「浏览」选择路径。",
        None,
    ),
    (
        "预览文件差异",
        "点击「比较」查看差异，按需调整同步方向或取消勾选。",
        Some(Cmd::Compare),
    ),
    (
        "确认并同步",
        "点击「同步」，确认写入清单后开始执行。",
        Some(Cmd::Sync),
    ),
];

const QUESTIONS: &[(&str, &str)] = &[
    (
        "为什么「同步」按钮是灰色的？",
        "先选好左右两个文件夹并比较。仅选择一侧时处于单侧浏览模式，无法同步。",
    ),
    (
        "双向同步、镜像和更新有什么区别？",
        "两侧都会修改时选双向同步；让目标与来源完全一致选镜像；只想补充新增和修改、不删目标文件选向右更新。",
    ),
    (
        "两台电脑如何联机同步？",
        "两端都打开左侧「设备联机」。发起联机后，核对两端的六位数字和颜色，再允许连接。之后在一台电脑上直接选好远程文件夹，按 F5 比较并核对同步方向即可。",
    ),
    (
        "如何导入或导出任务？",
        "点击左侧任务栏顶部的导入图标可读取 JSON 或 FreeFileSync 配置。点击顶部「管理任务」即可导出任务（JSON）或导出到 FreeFileSync。",
    ),
    (
        "怎样跳过缓存目录或特定文件？",
        "打开过滤规则，勾选「应用缓存」或「CACHEDIR.TAG 标记」，命中的目录在两侧都会跳过。临时跳过个别文件直接取消勾选即可。",
    ),
    (
        "怎样使用项目自带的忽略文件？",
        "在「读取忽略文件」中勾选所需格式。每种文件按对应语法解析，比较后可在「查看排除项」中核对命中的规则。",
    ),
    (
        "两侧文件都修改过，出现冲突怎么办？",
        "在比较列表中手动指定覆盖方向；暂不确定时取消勾选，本次同步将自动跳过。",
    ),
    (
        "如何恢复被覆盖或删除的文件？",
        "启用版本保护时，可在任务顶栏「历史版本」中一键找回；启用回收站时可在系统回收站恢复。永久删除无法撤销。",
    ),
    (
        "怎样连接远程服务器或手机？",
        "点击路径框右侧「浏览」旁边的下拉箭头，选择 FTP/SFTP、Google Drive 或 MTP 手机设备，选好目录即可直接同步。",
    ),
    (
        "同步失败后在哪里查看原因？",
        "打开运行日志并筛选「错误」。处理路径、权限或网络问题后重新比较即可。",
    ),
];

fn keycap(ui: &mut Ui<'_>, key: &str) {
    let t = ui.theme();
    ui.row()
        .px(8)
        .py(3)
        .rounded(5)
        .bg(t.muted)
        .border(1, t.border)
        .children(|ui| {
            ui.text(key).text_size(13).font_medium();
        });
}

pub(super) fn shortcuts(ui: &mut Ui<'_>, query: &str) -> bool {
    let mut found = false;
    let accent = ui.theme().accent;
    for &(section, commands) in shortcuts::GROUPS {
        if query.is_empty() {
            ui.text(tr(section)).font_semibold().text_color(accent);
        }
        for &cmd in commands {
            let name = cmd.label();
            let key = cmd.key(ui);
            if query.is_empty() || matches_query(name, &key, query) {
                found = true;
                ui.row().w_fill().gap(8).children(|ui| {
                    ui.text(name).w_fill();
                    keycap(
                        ui,
                        if key.is_empty() {
                            tr("未绑定")
                        } else {
                            &key
                        },
                    );
                });
            }
        }
    }
    found
}

fn matches_query(title: &str, body: &str, query: &str) -> bool {
    title.to_lowercase().contains(query) || body.to_lowercase().contains(query)
}

fn start(ui: &mut Ui<'_>) {
    let t = ui.theme();
    ui.text(tr("第一次同步")).font_semibold().text_size(16);
    for (i, (title, body, key)) in STEPS.iter().enumerate() {
        ui.row().w_fill().gap(9).py(3).children(|ui| {
            ui.row()
                .size(22, 22)
                .rounded(4)
                .bg(t.accent.alpha(0.11))
                .center()
                .children(|ui| {
                    ui.text(i + 1).text_color(t.accent).font_semibold();
                });
            ui.column().w_fill().gap(5).children(|ui| {
                ui.row().w_fill().gap(9).children(|ui| {
                    ui.text(tr(title)).font_semibold();
                    if let Some(key) = key.and_then(|cmd| ui.key_for(cmd)) {
                        keycap(ui, &key.to_string());
                    }
                });
                ui.text(tr(body)).muted().text_size(13).w_fill();
            });
        });
    }
    ui.row()
        .w_fill()
        .p(12)
        .gap(10)
        .rounded(4)
        .bg(t.muted)
        .children(|ui| {
            ui.icon(I::ShieldCheck).size(18).text_color(green(t));
            ui.text(tr(
                "使用镜像模式时，目标端多余的文件会被删除，执行前请留意确认清单。",
            ))
            .text_size(13)
            .w_fill();
        });
}

fn reference(ui: &mut Ui<'_>, section: usize, query: &str) {
    let accent = ui.theme().accent;
    let mut found = false;
    for (i, chapter) in CHAPTERS.iter().enumerate() {
        if query.is_empty() && i != section {
            continue;
        }
        let mut title = false;
        let all = chapter.title.to_lowercase().contains(query);
        for &line in chapter.lines {
            if !all && !line.to_lowercase().contains(query) {
                continue;
            }
            if !title {
                found = true;
                title = true;
                if !query.is_empty() {
                    ui.text(chapter.title).font_semibold().text_color(accent);
                }
            }
            if let Some((label, value)) = line.split_once('\t') {
                let value = value.replace('\t', "    ");
                ui.row().w_fill().gap(12).children(|ui| {
                    ui.text(label)
                        .w(172)
                        .text_size(13)
                        .font_medium()
                        .selectable();
                    ui.text(value).w_fill().text_size(13).selectable();
                });
            } else {
                ui.text(line).w_fill().selectable();
            }
        }
    }
    if !found {
        ui.text(tr("没有找到相关内容，请尝试其他关键词。")).muted();
    }
}

impl Guide {
    pub(super) fn show(&mut self, ui: &mut Ui<'_>) {
        ui.dialog("about")
            .title(tr("关于 ShadowFileSync"))
            .children(|ui| {
                ui.text(APP_TITLE)
                    .w_fill()
                    .font_semibold()
                    .text_size(20)
                    .selectable();
                ui.text(format!(
                    "{}  {}",
                    std::env::consts::OS,
                    std::env::consts::ARCH
                ))
                .muted();
                if ui.button(tr("关闭")).w_fill().clicked() {
                    ui.close_dialog("about")
                }
            });
        sheet(ui, "guide", "帮助", 566, |ui| {
            ui.text_input(&mut self.query)
                .icon(I::Search)
                .placeholder(tr("搜索操作、快捷键或命令行参数"))
                .w_fill()
                .clearable();
            let query = self.query.trim().to_lowercase();
            if query.is_empty() {
                ui.segmented(&mut self.tab)
                    .aria_label(tr("帮助主题"))
                    .w_fill()
                    .children(|group| {
                        group.item(0, tr("快速入门"));
                        group.item(1, tr("常见问题"));
                        group.item(2, tr("快捷键"));
                        group.item(3, tr("详细手册"));
                    });
                if self.tab == 3 {
                    let topics = CHAPTERS
                        .iter()
                        .enumerate()
                        .map(|(i, c)| (i, c.title))
                        .collect::<Vec<_>>();
                    ui.select(&mut self.section, &topics).w_fill();
                }
            }
            ui.key((self.tab, self.section, &query), |ui| {
                ui.scroll().fill().pr(12).gap(11).children(|ui| {
                    if !query.is_empty() {
                        let mut simple = false;
                        for &(question, answer) in QUESTIONS {
                            let (question, answer) = (tr(question), tr(answer));
                            if matches_query(question, answer, &query) {
                                simple = true;
                                ui.text(question).font_semibold().w_fill();
                                ui.text(answer).muted().selectable().w_fill();
                            }
                        }
                        if shortcuts(ui, &query) || simple {
                            ui.collapsible(tr("查看详细手册中的匹配内容"))
                                .children(|ui| reference(ui, self.section, &query));
                        } else {
                            reference(ui, self.section, &query);
                        }
                        return;
                    }
                    match self.tab {
                        0 => start(ui),
                        1 => {
                            ui.accordion().default_open(0).children(|a| {
                                for &(q, answer) in QUESTIONS {
                                    a.item(tr(q)).children(|ui| {
                                        ui.text(tr(answer)).muted().selectable().w_fill();
                                    });
                                }
                            });
                        }
                        2 => {
                            shortcuts(ui, "");
                        }
                        _ => reference(ui, self.section, ""),
                    }
                });
            });
            line(ui);
            ui.row().w_fill().children(|ui| {
                ui.text(APP_TITLE)
                    .w_fill()
                    .truncate()
                    .muted()
                    .text_size(12)
                    .selectable();
                if ui.button(tr("完成")).primary().clicked() {
                    ui.close_dialog("guide");
                }
            });
        });
    }
}

#[test]
fn offline_help_contains_shortcuts_and_native_options() {
    assert_eq!(CHAPTERS[0].title, "快速开始：三步完成同步");
    assert!(CHAPTERS[0].lines.iter().any(|s| s.contains("F9")));
    assert!(
        CHAPTERS
            .iter()
            .flat_map(|c| c.lines)
            .any(|s| s.contains("--apply"))
    );
    assert!(CHAPTERS.iter().all(|c| !c.lines.is_empty()));
    assert!(
        QUESTIONS
            .iter()
            .any(|(q, a)| matches_query(q, a, "导出任务"))
    );
    assert!(
        QUESTIONS
            .iter()
            .any(|(q, a)| matches_query(q, a, "cachedir.tag"))
    );
    assert!(
        CHAPTERS
            .iter()
            .flat_map(|c| c.lines)
            .any(|line| line.contains("--exclude-cache-tag"))
    );
}
