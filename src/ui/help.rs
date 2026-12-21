//! Keep the common actions short. Load the bundled reference only on demand.
use super::*;
use std::sync::LazyLock;

#[derive(Default)]
pub(super) struct Guide {
    tab: u8,
    section: usize,
    query: String,
}
struct Chapter {
    title: &'static str,
    lines: Vec<String>,
}
// Stop before developer-only validation sections and prioritize the quick-reference
// chapter without relying on hardcoded ad-hoc string checks inside UI logic.
const DEV_SECTION_STOP: &[&str] = &["开发与验证", "开发验证", "Development", "Verification"];
const PRIMARY_SECTION: &[&str] = &[
    "从源码编译运行",
    "快速开始",
    "常用操作",
    "Common Operations",
];

static CHAPTERS: LazyLock<Vec<Chapter>> = LazyLock::new(|| {
    let link = regex::Regex::new(r"\[([^\]]+)\]\([^)]+\)").unwrap();
    let mut sections: Vec<Chapter> = Vec::new();
    for line in include_str!("../../README.md").lines() {
        if line.starts_with("## ") || line.starts_with("### ") {
            let title = line.trim_start_matches('#').trim();
            if DEV_SECTION_STOP.contains(&title) {
                break;
            }
            sections.push(Chapter {
                title,
                lines: vec![],
            });
        } else if let Some(section) = sections.last_mut() {
            let trimmed = line.trim();
            if trimmed.is_empty()
                || trimmed.starts_with("| ---")
                || trimmed.starts_with("```")
                || trimmed.starts_with("![")
                || trimmed.contains("![")
                || trimmed.starts_with('<')
                || trimmed == "---"
            {
                continue;
            }
            let line = link
                .replace_all(line, "$1")
                .replace('`', "")
                .replace("**", "");
            let text = if line.starts_with('|') {
                line.trim_matches('|')
                    .split(" | ")
                    .map(str::trim)
                    .collect::<Vec<_>>()
                    .join("\t")
            } else {
                line
            };
            section.lines.push(text);
        }
    }
    sections.retain(|c| !c.lines.is_empty());
    sections.sort_by_key(|c| usize::from(!PRIMARY_SECTION.contains(&c.title)));
    sections
});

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
        "两端都打开「联机」。发起联机后，核对两端的六位数字和颜色，再允许连接。选择远程文件夹放在左侧或右侧，按 F5 比较并核对同步方向。",
    ),
    (
        "如何导入或导出任务？",
        "点击左侧「导入任务」可读取 JSON 或 FreeFileSync 配置。点击顶部「管理任务」即可导出任务（JSON）或导出到 FreeFileSync。",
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
        "启用版本保护时，可在左侧「历史版本」中一键找回；启用回收站时可在系统回收站恢复。永久删除无法撤销。",
    ),
    (
        "怎样连接远程服务器或手机？",
        "点击路径上方的「远程」，支持 FTP、SFTP、Google Drive 和 MTP 设备。填好信息后点击「读取目录」选择目标路径。",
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
        for line in &chapter.lines {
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
    assert_eq!(CHAPTERS[0].title, "从源码编译运行");
    assert!(CHAPTERS[0].lines.iter().any(|s| s.contains("F9")));
    assert!(
        CHAPTERS
            .iter()
            .flat_map(|c| &c.lines)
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
            .flat_map(|c| &c.lines)
            .any(|line| line.contains("--exclude-cache-tag"))
    );
}
