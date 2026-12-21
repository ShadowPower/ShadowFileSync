//! Sample cumulative counters and active files only on repaint.
use super::*;
use engine::Phase;
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct Meter {
    samples: VecDeque<f64>,
    item_samples: VecDeque<f64>,
    phase: Phase,
    last: Option<(Instant, u64, u64)>,
    rate: f64,
    item_rate: f64,
    pause: Option<Instant>,
    idle: Duration,
    show_issues: bool,
}

fn task_lines(task: &engine::FileTask) -> (String, Option<String>) {
    use engine::FileTask::*;
    match task {
        Check(path) => (tf("正在检查 {0}", &[&path_text(path)]), None),
        Create(path) => (tf("正在创建目录 {0}", &[&path_text(path)]), None),
        Delete(path) => (tf("正在删除 {0}", &[&path_text(path)]), None),
        Recycle(path) => (tf("正在移至回收站 {0}", &[&path_text(path)]), None),
        Commit(path) => (tf("正在提交 {0}", &[&path_text(path)]), None),
        Verify(path) => (tf("正在校验 {0}", &[&path_text(path)]), None),
        Copy(from, to) => (
            tf("从 {0}", &[&path_text(from)]),
            Some(tf("复制到 {0}", &[&path_text(to)])),
        ),
        Move(from, to) => (
            tf("从 {0}", &[&path_text(from)]),
            Some(tf("移动到 {0}", &[&path_text(to)])),
        ),
        Rename(from, to) => (
            tf("正在重命名 {0}", &[&path_text(from)]),
            Some(tf("重命名为 {0}", &[&path_text(to)])),
        ),
    }
}

// Keep both the operation and the file name visible on deep paths.
fn fit_line(line: &str, fits: impl Fn(&str) -> bool) -> std::borrow::Cow<'_, str> {
    if fits(line) {
        return line.into();
    }
    let offsets: Vec<_> = line
        .char_indices()
        .map(|(i, _)| i)
        .chain([line.len()])
        .collect();
    let mut low = 0;
    let mut high = offsets.len() - 1;
    let mut best = String::from("…");
    while low < high {
        let keep = (low + high).div_ceil(2);
        let prefix = offsets[keep / 2];
        let suffix = offsets[offsets.len() - 1 - keep.div_ceil(2)];
        let candidate = format!("{}…{}", &line[..prefix], &line[suffix..]);
        if fits(&candidate) {
            best = candidate;
            low = keep;
        } else {
            high = keep - 1;
        }
    }
    best.into()
}

#[test]
fn copy_lines_keep_both_paths_and_shorten_only_the_middle() {
    let source = "/source/目录/{0}/data.txt";
    let target = "/backup/目录/{0}/data.txt";
    let (first, second) = task_lines(&engine::FileTask::Copy(source.into(), target.into()));
    assert!(first.contains(source));
    assert!(second.unwrap().contains(target));
    let line = "复制到 /backup/很长的目录/另一个目录/data.txt";
    assert_eq!(fit_line(line, |_| true), line);
    let shown = fit_line(line, |s| s.chars().count() <= 21);
    assert!(shown.starts_with("复制到 /"));
    assert!(shown.ends_with("/data.txt"));
    assert!(shown.contains('…'));
}

fn duration(total: Duration) -> String {
    let sec = total.as_secs();
    if sec >= 3600 {
        format!("{}:{:02}:{:02}", sec / 3600, sec / 60 % 60, sec % 60)
    } else {
        format!("{:02}:{:02}", sec / 60, sec % 60)
    }
}
// ui/progress_indicator.cpp counts both bytes and items so renames,
// empty files and deletion-only jobs advance the same progress bar.
pub(super) fn fraction(total: Totals, bytes: u64, done: u64) -> f64 {
    let sum = total.bytes as u128 + total.count as u128;
    if sum == 0 {
        return 0.;
    }
    let current = bytes.min(total.bytes) as u128 + done.min(total.count as u64) as u128;
    current as f64 / sum as f64
}
impl Meter {
    fn sample(&mut self, now: Instant, phase: Phase, n: u64, items: u64, paused: bool) {
        if phase != self.phase {
            self.samples.clear();
            self.item_samples.clear();
            self.phase = phase;
            self.rate = 0.;
            self.item_rate = 0.;
            self.last = None;
        }
        if paused {
            self.pause.get_or_insert(now);
            return;
        }
        if let Some(at) = self.pause.take() {
            self.idle += now - at;
            self.last = None;
        }
        let (time, prev, prev_items) = *self.last.get_or_insert((now, n, items));
        let delta = (now - time).as_secs_f64();
        if delta >= 0.25 {
            let current = n.saturating_sub(prev) as f64 / delta;
            let cur_items = items.saturating_sub(prev_items) as f64 / delta;
            self.rate = if self.samples.is_empty() {
                current
            } else {
                0.4 * current + 0.6 * self.rate
            };
            self.item_rate = if self.item_samples.is_empty() {
                cur_items
            } else {
                0.4 * cur_items + 0.6 * self.item_rate
            };
            self.samples.push_back(current);
            self.item_samples.push_back(cur_items);
            if self.samples.len() > 90 {
                self.samples.pop_front();
                self.item_samples.pop_front();
            }
            self.last = Some((now, n, items));
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        ui: &mut Ui<'_>,
        p: &Progress,
        total: Totals,
        start: Instant,
        status: &str,
        syncing: bool,
        post_action: &mut crate::model::PostSyncPower,
    ) {
        let t = ui.theme();
        let phase = p.phase();
        let transfer = phase == Phase::Transferring;
        let amount = if transfer {
            p.bytes.load(Relaxed)
        } else {
            p.read.load(Relaxed)
        };
        let done = p.done.load(Relaxed);
        let scanned = p.scanned.load(Relaxed);
        let items_counter = if transfer { done } else { scanned };
        let verified = p.verified.load(Relaxed);
        let paused = p.paused();
        let waiting = p.waiting.load(Relaxed);
        let now = Instant::now();
        let issue = p.file_issue();
        self.sample(now, phase, amount, items_counter, paused || issue.is_some());
        if let Some(issue) = issue
            && !p.cancel.load(Relaxed)
        {
            file_question(ui, &issue, done, syncing);
            return;
        }
        let elapsed = (self.pause.unwrap_or(now) - start).saturating_sub(self.idle);
        let compact = ui.window_size().1 < 620.;
        let lock_wait = p.lock_wait.lock_ok().clone();
        let checking_root = p.checking_root.lock_ok().clone();
        let current = p.current_file();
        let errors = p.file_errors.lock_ok().len();
        let warnings = p.cleanup_warnings.lock_ok().len();
        let headline = if p.cancel.load(Relaxed) {
            tr("正在停止")
        } else if p.offline.lock_ok().is_some() {
            tr("正在等待原目录恢复")
        } else if paused {
            tr("暂停中")
        } else if lock_wait.is_some() {
            tr("正在等待目录锁释放")
        } else if checking_root.is_some() {
            tr("正在检查目录")
        } else if waiting > 0 {
            tr("等待重试")
        } else {
            match phase {
                Phase::Scanning => status,
                Phase::Preflight => tr("检查文件与可用空间"),
                Phase::Transferring
                    if total.bytes > 0 && amount >= total.bytes && done < total.count as u64 =>
                {
                    tr("核验与提交")
                }
                Phase::Transferring => status,
                Phase::Saving => tr("保存历史与清理版本"),
                Phase::Rechecking => tr("重新比较文件夹"),
            }
        };
        let pct = fraction(total, amount, done);
        let has_byte_curve = self.samples.iter().any(|v| *v > 0.);
        let has_item_curve = self.item_samples.iter().any(|v| *v > 0.);
        ui.column().fill().center().children(|ui| {
            ui.column().w(492).gap(8).children(|ui| {
                ui.row().w_fill().gap(10).children(|ui| {
                    if paused {
                        ui.icon(I::Pause).size(18).text_color(orange(t));
                    } else {
                        ui.spinner();
                    }
                    ui.text(message_text(&tr_str(headline)))
                        .font_semibold()
                        .text_size(17);
                    ui.spacer();
                    if let Some((_, count)) = &current
                        && *count > 1
                    {
                        ui.text(tf("{0} 项并行", &[count])).text_size(12).muted();
                    }
                    ui.text(duration(elapsed)).text_size(13).muted();
                });
                if let Some(path) = lock_wait.as_ref().or(checking_root.as_ref()) {
                    let shown = message_text(path);
                    ui.text(&shown)
                        .w_fill()
                        .truncate()
                        .muted()
                        .text_size(12)
                        .tooltip(shown);
                } else if let Some((task, _)) = current {
                    let (first, second) = task_lines(&task);
                    ui.column().w_fill().gap(2).children(|ui| {
                        for line in [Some(first), second].into_iter().flatten() {
                            let shown = fit_line(&line, |text| {
                                ui.font_system().measure(cpui::Font::ui(12.), text) <= 490.
                            });
                            ui.text(shown.as_ref())
                                .w_fill()
                                .truncate()
                                .muted()
                                .text_size(12)
                                .tooltip(&line);
                        }
                    });
                }
                if transfer {
                    ui.progress(pct).w_fill();
                }
                if !compact && self.samples.len() > 1 && (has_byte_curve || has_item_curve) {
                    self.chart(ui, has_byte_curve, has_item_curve);
                }
                ui.row().w_fill().gap(12).children(|ui| {
                    if transfer {
                        ui.text(tf("{0} / {1} 项", &[&done, &total.count]));
                        ui.text(format!("{} / {}", bytes(amount), bytes(total.bytes)))
                            .muted();
                    } else {
                        ui.text(tf("已扫描 {0} 项", &[&scanned]));
                        if amount > 0 {
                            ui.text(tf("已读 {0}", &[&bytes(amount)])).muted();
                        }
                    }
                    ui.spacer();
                    if transfer {
                        let shown_pct = if total.count > 0 && done < total.count as u64 {
                            ((pct * 100.).floor() as u64).min(99)
                        } else {
                            (pct * 100.).round() as u64
                        };
                        ui.text(format!("{shown_pct}%"))
                            .font_semibold()
                            .text_color(t.accent);
                    }
                });
                ui.row().w_fill().gap(8).children(|ui| {
                    if paused {
                        ui.text(tr("已暂停")).muted().text_size(13);
                    } else if waiting > 0 {
                        ui.text(tf("临时读写错误，{0} 项等待重试", &[&waiting]))
                            .text_color(orange(t));
                    } else if transfer && amount >= total.bytes && verified > 0 {
                        ui.text(tf("已逐字节核对 {0}", &[&bytes(verified)]))
                            .text_color(green(t));
                    } else {
                        if amount > 0 && self.rate > 1. {
                            ui.text(format!("{}/s", bytes(self.rate as u64)))
                                .font_medium()
                                .text_color(green(t));
                        }
                        if self.item_rate >= 1. {
                            ui.text(tf("{0} 项/秒", &[&format_args!("{:.0}", self.item_rate)]))
                                .text_color(t.accent)
                                .text_size(13);
                        } else if transfer && done > 0 {
                            ui.text(tf(
                                "{0} 项/秒",
                                &[&(format_args!(
                                    "{:.0}",
                                    done as f64 / elapsed.as_secs_f64().max(0.01)
                                ))],
                            ))
                            .muted()
                            .text_size(13);
                        }
                        ui.spacer();
                        if transfer && total.bytes > amount && self.rate > 1. {
                            let seconds = (total.bytes - amount) as f64 / self.rate;
                            ui.text(tf(
                                "预计剩余 {0}",
                                &[&(duration(Duration::from_secs(seconds.ceil() as u64)))],
                            ))
                            .muted()
                            .text_size(13);
                        }
                    }
                });
                if syncing {
                    ui.row()
                        .w_fill()
                        .p(8)
                        .gap(10)
                        .rounded(4)
                        .bg(t.muted)
                        .children(|ui| {
                            ui.text(tr("完成后")).muted().text_size(12);
                            for (act, label) in [
                                (crate::model::PostSyncPower::None, tr("无")),
                                (crate::model::PostSyncPower::Sleep, tr("睡眠")),
                                (crate::model::PostSyncPower::Shutdown, tr("关机")),
                                (crate::model::PostSyncPower::Exit, tr("退出")),
                            ] {
                                ui.radio(post_action, act, label);
                            }
                        });
                }
                if errors + warnings > 0 {
                    ui.row().w_fill().gap(8).children(|ui| {
                        ui.icon(I::Warning).size(14).text_color(orange(t));
                        ui.text(tf("{0} 项错误，{1} 项警告", &[&errors, &warnings]))
                            .text_size(12)
                            .text_color(orange(t));
                        ui.spacer();
                        if ui
                            .button(tr(if self.show_issues {
                                "收起日志"
                            } else {
                                "查看实时日志"
                            }))
                            .small()
                            .ghost()
                            .clicked()
                        {
                            self.show_issues = !self.show_issues;
                        }
                    });
                    if self.show_issues {
                        ui.scroll()
                            .w_fill()
                            .h(108.)
                            .p(8)
                            .rounded(4)
                            .bg(t.muted)
                            .gap(4)
                            .children(|ui| {
                                for line in &issue_lines(p) {
                                    let shown = message_text(line);
                                    ui.text(&shown)
                                        .text_size(12)
                                        .w_fill()
                                        .truncate()
                                        .tooltip(shown);
                                }
                            });
                    }
                }
            });
        });
    }
    fn chart(&self, ui: &mut Ui<'_>, show_bytes: bool, show_items: bool) {
        let t = ui.theme();
        let byte_peak = self.samples.iter().copied().fold(0f64, f64::max);
        let item_peak = self.item_samples.iter().copied().fold(0f64, f64::max);
        ui.row().w_fill().gap(10).children(|ui| {
            if show_bytes {
                ui.text(tf("字节峰值 {0}/s", &[&(bytes(byte_peak as u64))]))
                    .text_size(11)
                    .text_color(green(t));
            }
            if show_items {
                ui.text(tf(
                    "项目峰值 {0} 项/秒",
                    &[&format_args!("{:.0}", item_peak)],
                ))
                .text_size(11)
                .text_color(t.accent);
            }
            ui.spacer();
            ui.text(tf(
                "最近 {0} 秒",
                &[&((self.samples.len() as f32 * 0.25).round() as u32)],
            ))
            .text_size(11)
            .muted();
        });
        ui.canvas(492, 76).paint(|p| {
            let t = *p.theme();
            for y in [10., 39., 68.] {
                p.line((0., y), (492., y), 1., t.border);
            }
            let spacing = 486. / (self.samples.len() - 1).max(1) as f32;
            let mut draw_series = |data: &VecDeque<f64>, peak: f64, color: Color, fill: bool| {
                if peak <= 0. {
                    return;
                }
                let mut area = cpui::Path::default();
                area.move_to(3., 68.);
                let mut previous = None;
                for (i, n) in data.iter().enumerate() {
                    let x = 3. + i as f32 * spacing;
                    let y = 68. - (n / peak) as f32 * 56.;
                    area.line_to(x, y);
                    if let Some(last) = previous {
                        p.line(last, (x, y), 2., color);
                    }
                    previous = Some((x, y));
                }
                if fill {
                    area.line_to(489., 68.).close();
                    p.fill_path_gradient(
                        &area,
                        cpui::FillRule::NonZero,
                        cpui::GradientShape::Linear(180.),
                        &[
                            cpui::ColorStop::new(color.alpha(0.18), 0.),
                            cpui::ColorStop::new(color.alpha(0.015), 1.),
                        ],
                        cpui::Rect::new(3., 10., 486., 58.),
                    );
                }
                if let Some((x, y)) = previous {
                    p.rounded(cpui::Rect::new(x - 3., y - 3., 6., 6.), 3., color);
                }
            };
            if show_bytes {
                draw_series(&self.samples, byte_peak.max(1.), green(t), true);
            }
            if show_items {
                draw_series(&self.item_samples, item_peak.max(1.), t.accent, !show_bytes);
            }
        });
    }
}

fn file_question(ui: &mut Ui<'_>, issue: &engine::FileIssue, done: u64, syncing: bool) {
    use engine::Decision;
    let t = ui.theme();
    let path = path_text(&issue.path);
    ui.column().fill().center().children(|ui| {
        ui.column().w(552).gap(9).children(|ui| {
            ui.row().w_fill().gap(9).children(|ui| {
                ui.row()
                    .w(30)
                    .h(30)
                    .rounded(4)
                    .center()
                    .bg(orange(t).alpha(0.11))
                    .children(|ui| {
                        ui.icon(I::Warning).size(19).text_color(orange(t));
                    });
                ui.text(if issue.scanning {
                    tr("比较遇到问题")
                } else if syncing {
                    tr("同步遇到问题")
                } else {
                    tr("操作遇到问题")
                })
                .font_semibold()
                .text_size(17);
                ui.spacer();
                ui.text(tf("已完成 {0} 项", &[&done])).text_size(13).muted();
            });
            ui.column()
                .w_fill()
                .p(9)
                .gap(7)
                .rounded(4)
                .bg(t.muted)
                .children(|ui| {
                    ui.row().w_fill().gap(8).children(|ui| {
                        ui.text(tf(
                            "第 {0} 组   {1}",
                            &[&(issue.pair + 1), &tr(issue.action)],
                        ))
                        .text_size(12)
                        .text_color(t.accent)
                        .font_medium();
                        ui.text(&path)
                            .w_fill()
                            .truncate()
                            .font_medium()
                            .tooltip(&path);
                        if icon_btn(ui, I::Copy, "复制错误详情").clicked() {
                            ui.copy_text(format!("{path}\n{}", message_text(&issue.reason)));
                            ui.toast(tr("已复制错误详情"));
                        }
                    });
                    ui.scroll().w_fill().h(52).pr(5).children(|ui| {
                        ui.text(message_text(&issue.reason))
                            .text_size(13)
                            .w_fill()
                            .muted();
                    });
                });
            ui.text(if issue.scanning {
                tr("跳过将忽略此路径及子项，并暂停本轮删除与目录更名。")
            } else if issue.kind == engine::IssueKind::CreateVersionFolder {
                tr("跳过将保留相关旧文件并暂停删除与更名，其余新增文件仍可复制。")
            } else if !issue.retryable {
                tr("该项无法直接重试；跳过后仅继续其余独立复制，暂停删除与更名。")
            } else {
                tr("可重试当前项，或跳过以继续其余独立复制（本轮将暂停删除与更名）。")
            })
            .text_size(13)
            .muted()
            .w_fill();
            ui.row().w_fill().gap(7).children(|ui| {
                if ui
                    .button(if issue.scanning {
                        tr("取消比较")
                    } else if syncing {
                        tr("取消同步")
                    } else {
                        tr("取消操作")
                    })
                    .ghost()
                    .clicked()
                    || ui.key_pressed(Key::Escape)
                {
                    issue.answer(Decision::Cancel);
                }
                ui.spacer();
                if ui
                    .button(tr("跳过后续错误"))
                    .outline()
                    .tooltip(tr("跳过此项和本轮后续可单独处理的错误"))
                    .clicked()
                {
                    issue.answer(Decision::SkipAll);
                }
                if ui.button(tr("跳过此项")).outline().clicked() {
                    issue.answer(Decision::Skip);
                }
                if issue.retryable && ui.button(tr("重试")).primary().icon(I::Sync).clicked() {
                    issue.answer(Decision::Retry);
                }
            });
        });
    });
}

#[test]
fn progress_combines_items_and_data_without_overflow() {
    let mut t = Totals {
        count: 4,
        ..Default::default()
    };
    assert_eq!(fraction(t, 0, 1), 0.25);
    t.bytes = 4;
    assert_eq!(fraction(t, 4, 2), 0.75);
    assert_eq!(fraction(t, 10, 2), 0.75);
    t.bytes = u64::MAX;
    assert_eq!(fraction(t, u64::MAX, 4), 1.);
    assert_eq!(fraction(Totals::default(), 42, 2), 0.);
}

fn issue_lines(p: &Progress) -> Vec<String> {
    const LIMIT: usize = 50;
    let errors: Vec<_> = p
        .file_errors
        .lock_ok()
        .iter()
        .take(LIMIT)
        .map(|((_, path), msg)| (path.clone(), msg.clone()))
        .collect();
    let warnings: Vec<_> = p
        .cleanup_warnings
        .lock_ok()
        .iter()
        .take(LIMIT - errors.len())
        .cloned()
        .collect();
    errors
        .iter()
        .map(|(path, msg)| tf("错误：{0} — {1}", &[&path.display(), &msg]))
        .chain(warnings.iter().map(|w| tf("警告：{0}", &[&w])))
        .collect()
}

#[test]
fn live_log_bounds_combined_errors_and_warnings() {
    let p = Progress::default();
    p.file_errors
        .lock_ok()
        .insert((0, "file".into()), "sample error".into());
    p.cleanup_warnings
        .lock_ok()
        .extend((0..100).map(|i| format!("warning-{i}")));
    let lines = issue_lines(&p);
    assert_eq!(lines.len(), 50);
    assert!(lines[0].contains("sample error"));
    assert!(lines[49].contains("warning-48"));
    assert_eq!(p.cleanup_warnings.lock_ok().len(), 100);
}
