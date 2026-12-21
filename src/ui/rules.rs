//! Build literal Git-style globs from a selection. Always show the generated
//! rules before adding them to a task, including both names of a moved file.
use super::*;
use anyhow::{Context, ensure};
use std::collections::{BTreeSet, HashSet};

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum MatchBy {
    #[default]
    Path,
    Name,
    Extension,
}

fn literal(text: &str) -> Result<String> {
    ensure!(
        !text.contains(['\r', '\n']),
        tr("名称包含换行，无法写成单行规则")
    );
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(
            ch,
            '*' | '?' | '[' | ']' | '{' | '}' | '\\' | '!' | '#' | ' '
        ) {
            escaped.push('\\')
        }
        escaped.push(ch)
    }
    Ok(escaped)
}

fn pattern(path: &Path, dir: bool, by: MatchBy) -> Result<Option<String>> {
    let mut rule = String::new();
    match by {
        MatchBy::Path => {
            for component in path {
                rule.push('/');
                rule.push_str(&literal(&component.to_string_lossy())?);
            }
        }
        MatchBy::Name => {
            let name = path
                .file_name()
                .context(tr("无法获取文件或目录名称"))?
                .to_string_lossy();
            rule = literal(&name)?;
        }
        MatchBy::Extension => {
            let Some(ext) = path.extension().filter(|e| !e.is_empty() && !dir) else {
                return Ok(None);
            };
            rule.push_str("*.");
            rule.push_str(&literal(&ext.to_string_lossy())?);
        }
    }
    if dir {
        ensure!(
            !rule.ends_with('\\'),
            tr("目录名称以反斜杠结尾，无法生成目录规则")
        );
        rule.push('/');
    }
    Ok(Some(rule))
}

#[derive(Default)]
pub(super) struct Builder {
    by: MatchBy,
    include: bool,
    rules: String,
    error: String,
}
impl Builder {
    pub fn open(&mut self, ui: &mut Ui<'_>, plan: &Plan, ids: &HashSet<usize>) {
        *self = Self::default();
        self.rebuild(plan, ids);
        ui.open_dialog("append-rules");
    }
    fn rebuild(&mut self, plan: &Plan, ids: &HashSet<usize>) {
        const MAX_GENERATED_RULES: usize = 2000;
        self.error.clear();
        self.rules.clear();
        let mut rules = BTreeSet::new();
        for &id in ids {
            let row = &plan.rows[id];
            for side in 0..2 {
                let Some(stamp) = &row.sides[side] else {
                    continue;
                };
                match pattern(row.path(side), stamp.dir, self.by) {
                    Ok(Some(rule)) => {
                        rules.insert(rule);
                        if rules.len() > MAX_GENERATED_RULES {
                            self.error = tf(
                                "生成的规则数超过上限（{0} 条），请缩小选择范围或改按扩展名匹配",
                                &[&MAX_GENERATED_RULES],
                            );
                            return;
                        }
                    }
                    Ok(None) => (),
                    Err(err) => {
                        self.error = err.to_string();
                        return;
                    }
                }
            }
        }
        self.rules = rules.into_iter().collect::<Vec<_>>().join("\n");
    }
    fn append(&self, prior: &Filters) -> Result<Filters> {
        let mut filters = prior.clone();
        let target = if self.include {
            &mut filters.include
        } else {
            &mut filters.exclude
        };
        let mut seen: HashSet<String> = target.lines().map(str::to_owned).collect();
        for line in self.rules.lines().filter(|line| !line.trim().is_empty()) {
            if seen.insert(line.to_owned()) {
                if !target.is_empty() && !target.ends_with('\n') {
                    target.push('\n');
                }
                target.push_str(line);
            }
        }
        ensure!(filters != *prior, tr("没有可追加的新规则"));
        engine::validate_filters(&filters)?;
        Ok(filters)
    }
}

impl Desktop {
    pub(super) fn append_rules_dialog(&mut self, ui: &mut Ui<'_>) {
        let mut updated = None;
        ui.dialog("append-rules")
            .title(tr("添加到任务过滤规则"))
            .children(|ui| {
                let Some(plan) = &self.plan else { return };
                let draft = &mut self.results.builder;
                let t = ui.theme();
                ui.text(tf(
                    "将应用于任务「{0}」的全部 {1} 组文件夹",
                    &[&plan.job.name, &plan.job.pairs.len()],
                ))
                .text_size(13)
                .w_fill()
                .truncate()
                .muted();
                ui.row().w_fill().gap(20).children(|ui| {
                    ui.radio(&mut draft.include, false, tr("排除"));
                    ui.radio(&mut draft.include, true, tr("包含"));
                });
                let old = draft.by;
                ui.row().w_fill().gap(16).children(|ui| {
                    ui.radio(&mut draft.by, MatchBy::Path, tr("相对路径"));
                    ui.radio(&mut draft.by, MatchBy::Name, tr("名称"));
                    ui.radio(&mut draft.by, MatchBy::Extension, tr("扩展名"));
                });
                if draft.by != old {
                    draft.rebuild(plan, &self.results.marked);
                }
                if !draft.error.is_empty() {
                    ui.text(&draft.error).text_color(t.danger).w_fill();
                } else {
                    ui.textarea(&mut draft.rules)
                        .placeholder(tr("每行一条规则"))
                        .h(115)
                        .w_fill();
                }
                if draft.include {
                    ui.text(tr("仅同步命中包含规则的文件，排除规则优先级更高。"))
                        .text_color(orange(t))
                        .text_size(13)
                        .w_fill();
                } else {
                    ui.text(tr("匹配项在两侧均不参与同步。"))
                        .muted()
                        .text_size(13)
                        .w_fill();
                }
                line(ui);
                ui.row().w_fill().justify_end().gap(8).children(|ui| {
                    if ui.button(tr("取消")).outline().clicked() {
                        ui.close_dialog("append-rules");
                    }
                    if ui
                        .button(tr("添加并重新比较"))
                        .primary()
                        .disabled(!draft.error.is_empty() || draft.rules.trim().is_empty())
                        .clicked()
                    {
                        match draft.append(&plan.job.filters) {
                            Ok(filters) => {
                                updated = Some(filters);
                                ui.close_dialog("append-rules");
                            }
                            Err(e) => {
                                ui.toast(e.to_string()).danger();
                            }
                        }
                    }
                });
            });
        if let Some(filters) = updated {
            self.edit().filters = filters;
            self.changed();
            self.reset();
            self.start(false);
        } else if !ui.is_dialog_open("append-rules") && !self.results.builder.rules.is_empty() {
            self.results.builder = Default::default();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ignore::gitignore::GitignoreBuilder;
    fn matches(pattern: &str, candidate: &str, dir: bool) -> bool {
        let mut builder = GitignoreBuilder::new(".");
        builder.add_line(None, pattern).unwrap();
        builder
            .build()
            .unwrap()
            .matched(Path::new(candidate), dir)
            .is_ignore()
    }
    #[test]
    fn paths_are_rooted_and_glob_syntax_stays_literal() {
        let path = Path::new("a b/!draft[1]{v}.png");
        let exact = pattern(path, false, MatchBy::Path).unwrap().unwrap();
        assert!(matches(&exact, "a b/!draft[1]{v}.png", false));
        assert!(!matches(&exact, "a b/!draft1v.png", false));
        assert!(!matches(&exact, "sub/a b/!draft[1]{v}.png", false));
        let name = pattern(path, false, MatchBy::Name).unwrap().unwrap();
        assert!(matches(&name, "other/!draft[1]{v}.png", false));
        assert_eq!(
            pattern(path, false, MatchBy::Extension).unwrap().unwrap(),
            "*.png"
        );
        assert!(literal("bad\n*.txt").is_err());
        let dir = pattern(Path::new("#tmp"), true, MatchBy::Name)
            .unwrap()
            .unwrap();
        assert!(matches(&dir, "sub/#tmp", true));
        assert!(!matches(&dir, "sub/#tmp", false));
    }
}
