use super::*;

impl Desktop {
    pub(super) fn name_dialog(&mut self, ui: &mut Ui<'_>, id: Option<usize>) {
        self.editing_task = id;
        let task = id.and_then(|i| self.settings.jobs.get(i));
        self.task_draft = task.map(|s| s.info.clone()).unwrap_or_default();
        self.name = task.map(|s| s.job.name.clone()).unwrap_or_default();
        ui.open_dialog("task");
    }
    pub(super) fn dialogs(&mut self, ui: &mut Ui<'_>) {
        ui.dialog("task")
            .title(if self.editing_task.is_none() {
                tr("新建同步任务")
            } else {
                tr("任务名称与提醒")
            })
            .children(|ui| {
                let enter = ui
                    .text_input(&mut self.name)
                    .placeholder(tr("输入任务名称"))
                    .autofocus()
                    .w_fill()
                    .submitted();
                tasks::edit_info(ui, &mut self.task_draft);
                let disabled = self.name.trim().is_empty();
                let label = if self.editing_task.is_some() {
                    tr("保存")
                } else {
                    tr("创建任务")
                };
                if (buttons(ui, "task", label, disabled) || enter) && !disabled {
                    let name = self.name.trim().to_owned();
                    if let Some(id) = self.editing_task {
                        if let Some(stored) = self.settings.jobs.get_mut(id) {
                            stored.job.name = name.clone();
                            // A batch may have published a newer run during editing.
                            stored.info.color = self.task_draft.color;
                            stored.info.overdue_days = self.task_draft.overdue_days;
                            if id == self.settings.selected
                                && let Some(p) = &mut self.plan
                            {
                                p.job.name = name;
                            }
                            self.changed();
                        }
                    } else {
                        self.insert_job(Job {
                            name,
                            ..self.settings.new_job()
                        });
                        self.settings.jobs[self.settings.selected].info = self.task_draft.clone();
                    }
                    ui.close_dialog("task")
                }
            });
        self.confirm_delete(ui);
        if ui.dialog_dismissed("export-ffs") {
            self.pending_ffs_job = None;
        }
        ui.dialog("export-ffs")
            .title(tr("导出到 FreeFileSync"))
            .children(|ui| {
                ui.text(&self.job().name)
                    .font_semibold()
                    .w_fill()
                    .truncate();
                ui.text(crate::migration::export::notice(self.job()))
                    .w_fill();
                help(
                    ui,
                    tr("将保留比较、同步、过滤与重试等通用设置，仅导出为新文件，不会覆盖原配置。"),
                );
                if let Some(job) = &mut self.pending_ffs_job {
                    ui.collapsible(tr("批处理导出选项（.ffs_batch）"))
                        .children(|ui| {
                            let batch = &mut job.batch;
                            ui.row().w_fill().gap(16).children(|ui| {
                                ui.switch(&mut batch.minimized, tr("最小化运行"));
                                ui.switch(&mut batch.auto_close, tr("完成后自动关闭"));
                            });
                            ui.row().w_fill().gap(14).children(|ui| {
                                ui.text(tr("遇错处理")).text_size(13);
                                ui.radio(
                                    &mut batch.error_dialog,
                                    BatchErrorDialog::Cancel,
                                    tr("直接中止"),
                                );
                                ui.radio(
                                    &mut batch.error_dialog,
                                    BatchErrorDialog::Show,
                                    tr("显示错误提示"),
                                );
                            });
                            ui.row().w_fill().gap(14).children(|ui| {
                                ui.text(tr("批处理完成后动作")).text_size(13);
                                ui.radio(&mut batch.post_action, PostSyncPower::None, tr("无"));
                                ui.radio(&mut batch.post_action, PostSyncPower::Sleep, tr("睡眠"));
                                ui.radio(
                                    &mut batch.post_action,
                                    PostSyncPower::Shutdown,
                                    tr("关机"),
                                );
                            });
                        });
                }
                line(ui);
                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    if ui.button(tr("取消")).outline().clicked() {
                        self.pending_ffs_job = None;
                        ui.close_dialog("export-ffs");
                    }
                    for (title, ext) in
                        [(tr("界面任务"), "ffs_gui"), (tr("批处理任务"), "ffs_batch")]
                    {
                        if ui.button(title).primary().clicked() {
                            ui.close_dialog("export-ffs");
                            ui.show_file_dialog(
                                "save-ffs",
                                FileDialog::save_file()
                                    .title(title)
                                    .file_name(format!("task.{ext}"))
                                    .filter(title, &[ext]),
                            );
                        }
                    }
                });
            });
        if ui.is_dialog_open("confirm-exit") && self.work.is_none() {
            ui.close_dialog("confirm-exit");
        }
        ui.dialog("confirm-exit")
            .title(tr("任务正在运行"))
            .children(|ui| {
                ui.text(tr("当前有任务正在执行，确定要取消并退出应用吗？"))
                    .w_fill();
                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    if ui.button(tr("继续运行")).outline().clicked() {
                        ui.close_dialog("confirm-exit");
                    }
                    if ui.button(tr("取消并退出")).danger().clicked() {
                        if let Some(w) = &self.work {
                            self.quit_after_cancel = true;
                            w.progress.cancel.store(true, Relaxed);
                        }
                        ui.close_dialog("confirm-exit");
                    }
                });
            });
        if ui.is_dialog_open("pending-exit") && self.bg_tasks.is_empty() {
            ui.close_dialog("pending-exit");
            if !ui.is_dialog_open("error") {
                ui.request_close();
            }
        }
        ui.dialog("pending-exit")
            .title(tr("正在等待后台任务完成"))
            .children(|ui| {
                ui.text(tr("完成后将自动退出。立即退出可能导致导出或保存失败。"))
                    .w_fill();
                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    if ui.button(tr("返回")).outline().clicked() {
                        ui.close_dialog("pending-exit");
                    }
                    if ui.button(tr("立即退出")).danger().clicked() {
                        self.bg_tasks.clear();
                        ui.close_dialog("pending-exit");
                        ui.request_close();
                    }
                });
            });
        ui.dialog("exit-unsaved")
            .title(tr("任务配置尚未保存"))
            .children(|ui| {
                ui.text(message_text(&self.exit_message))
                    .selectable()
                    .w_fill();
                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    if ui.button(tr("返回")).outline().clicked() {
                        ui.close_dialog("exit-unsaved");
                    }
                    if ui.button(tr("放弃更改并退出")).danger().clicked() {
                        let _ = self.autosave.finish();
                        #[cfg(windows)]
                        taskbar::release_cached();
                        ui.close_window();
                    }
                    if ui.button(tr("重试保存并退出")).primary().clicked() {
                        ui.close_dialog("exit-unsaved");
                        ui.request_close();
                    }
                });
            });
        ui.dialog("error").title(tr("操作未能完成")).children(|ui| {
            ui.text(message_text(&self.error)).selectable().w_fill();
            ui.row().w_fill().justify_end().children(|ui| {
                if ui.button(tr("知道了")).primary().clicked() {
                    ui.close_dialog("error")
                }
            });
        });
        ui.dialog("confirm")
            .title(tr("确认同步计划"))
            .children(|ui| {
                let s = self.results.totals;
                let t = ui.theme();
                // 1. Operation overview
                ui.text(tf(
                    "{0}   共 {1} 组文件夹",
                    &[&self.job().name, &self.job().pairs.len()],
                ))
                .muted()
                .w_fill()
                .truncate();
                ui.row()
                    .w_fill()
                    .bg(t.muted)
                    .rounded(6)
                    .px(12)
                    .py(9)
                    .children(|ui| {
                        for (icon, c, name, n) in [
                            (I::ArrowRight, t.accent, tr("向右"), s.right),
                            (I::ArrowLeft, green(t), tr("向左"), s.left),
                            (I::Replace, orange(t), tr("覆盖"), s.replace),
                            (I::Trash, t.danger, tr("删除"), s.remove),
                        ] {
                            ui.column().w_fill().center().gap(2).children(|ui| {
                                ui.row().gap(4).children(|ui| {
                                    ui.icon(icon).size(15).text_color(c);
                                    ui.text(name).text_size(13).muted();
                                });
                                ui.text(n).text_size(15).font_semibold();
                            });
                        }
                    });
                if let Some(scope) = &self.results.scoped {
                    let range = if scope.visible_only {
                        tr("当前可见的")
                    } else {
                        tr("所选范围内的")
                    };
                    ui.text(tf(
                        "仅同步{0} {1} 项，预计写入 {2}",
                        &[&range, &s.count, &bytes(s.bytes)],
                    ))
                    .w_fill()
                    .font_medium()
                    .text_color(t.accent);
                } else {
                    ui.text(tf(
                        "即将执行 {0} 项操作，预计写入 {1}",
                        &[&s.count, &bytes(s.bytes)],
                    ))
                    .w_fill();
                }

                // 2. Consolidated high-risk alert box
                let hidden = self.results.hidden_actions();
                let permanent_risk = s.remove + s.replace != 0 && self.job().any_permanent();
                let imported_hist = self.plan.as_ref().is_some_and(|plan| {
                    (0..plan.job.pairs.len()).any(|i| plan.imported_history(i))
                });
                let has_plan_issues = self.plan.as_ref().is_some_and(|plan| {
                    let issues = self.results.plan_warnings.get_or_init(|| plan.warnings());
                    !issues.recycle.is_empty() || !issues.differences.is_empty()
                });
                let has_external_writes = self.plan.as_ref().is_some_and(|plan| {
                    plan.job.allow_external_links
                        && !self
                            .results
                            .external_dirs
                            .get_or_init(|| {
                                plan.external_writes()
                                    .into_iter()
                                    .map(|path| path_text(path).into_owned())
                                    .collect()
                            })
                            .is_empty()
                });
                if permanent_risk
                    || has_plan_issues
                    || hidden > 0
                    || imported_hist
                    || has_external_writes
                {
                    let severe = permanent_risk || has_plan_issues;
                    let tone = if severe { t.danger } else { orange(t) };
                    ui.column()
                        .w_fill()
                        .p(10)
                        .gap(5)
                        .rounded(6)
                        .bg(tone.alpha(0.08))
                        .border(1, tone.alpha(0.32))
                        .children(|ui| {
                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                ui.icon(I::Warning).size(15).text_color(tone);
                                ui.text(tr("执行前请重点核对"))
                                    .font_semibold()
                                    .text_size(13)
                                    .text_color(tone);
                            });
                            if permanent_risk {
                                ui.text(tr("已启用永久删除，被删除或覆盖的文件无法恢复"))
                                    .text_color(t.danger)
                                    .font_semibold()
                                    .text_size(13)
                                    .w_fill();
                            }
                            if let Some(plan) = &self.plan {
                                let issues =
                                    self.results.plan_warnings.get_or_init(|| plan.warnings());
                                if !issues.recycle.is_empty() {
                                    ui.list(issues.recycle.len())
                                        .row_height(22)
                                        .h((issues.recycle.len().min(3) * 22) as f32)
                                        .show(|ui, i| {
                                            ui.text(&issues.recycle[i])
                                                .font_semibold()
                                                .text_color(t.danger)
                                                .text_size(12)
                                                .w_fill()
                                                .truncate()
                                                .tooltip(&issues.recycle[i]);
                                        });
                                }
                                let warnings = &issues.differences;
                                if !warnings.is_empty() {
                                    ui.text(tr("两侧目录差异较大，请先核对路径和方向"))
                                        .w_fill()
                                        .font_semibold()
                                        .text_size(13)
                                        .text_color(t.danger);
                                    ui.list(warnings.len())
                                        .row_height(22)
                                        .h((warnings.len().min(3) * 22) as f32)
                                        .show(|ui, i| {
                                            ui.text(message_text(&warnings[i]))
                                                .text_size(12)
                                                .w_fill()
                                                .truncate()
                                                .tooltip(message_text(&warnings[i]));
                                        });
                                }
                            }
                            if hidden > 0 {
                                ui.text(tf("另有 {0} 项被筛选隐藏，但仍会一并同步", &[&hidden]))
                                    .w_fill()
                                    .text_color(orange(t))
                                    .font_medium()
                                    .text_size(13);
                            }
                            if imported_hist {
                                ui.text(tr(
                                    "本次方向参考了 FreeFileSync 历史记录，请留意删除与覆盖项",
                                ))
                                .text_color(orange(t))
                                .text_size(12)
                                .w_fill();
                            }
                            if let Some(plan) = &self.plan
                                && plan.job.allow_external_links
                            {
                                let paths = self.results.external_dirs.get_or_init(|| {
                                    plan.external_writes()
                                        .into_iter()
                                        .map(|path| path_text(path).into_owned())
                                        .collect()
                                });
                                if !paths.is_empty() {
                                    ui.text(tf("将通过链接写入 {0} 个外部目录", &[&paths.len()]))
                                        .text_color(orange(t))
                                        .font_semibold()
                                        .text_size(12)
                                        .w_fill();
                                    ui.list(paths.len())
                                        .row_height(22)
                                        .h((paths.len().min(3) * 22) as f32)
                                        .show(|ui, i| {
                                            ui.text(&paths[i])
                                                .text_size(12)
                                                .w_fill()
                                                .truncate()
                                                .tooltip(&paths[i]);
                                        });
                                }
                            }
                        });
                }

                // 3. Routine execution details
                let creating = self
                    .plan
                    .as_ref()
                    .is_some_and(|p| p.new_roots().next().is_some());
                if s.remove + s.replace != 0 && !permanent_risk {
                    let job = self.job();
                    let summary = (0..job.pairs.len())
                        .map(|i| {
                            tf(
                                "第 {0} 组   {1}",
                                &[
                                    &(i + 1),
                                    &self.plan.as_ref().map_or_else(
                                        || tr(job.protection_for(i).deletion.label()).to_owned(),
                                        |plan| plan.protection_summary(i),
                                    ),
                                ],
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("    ");
                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        ui.icon(I::ShieldCheck).size(14).text_color(green(t));
                        ui.text(summary)
                            .text_size(12)
                            .muted()
                            .w_fill()
                            .truncate()
                            .tooltip(tr("可在「文件保护」或「本组规则」中调整删除策略"));
                    });
                }
                if s.conflicts != 0 {
                    ui.text(tf("将跳过 {0} 项未解决的冲突", &[&s.conflicts]))
                        .text_color(orange(t))
                        .text_size(13);
                }
                if let Some(plan) = &self.plan
                    && creating
                {
                    let paths = plan
                        .new_targets()
                        .map(|p| tf("同步目标  {0}", &[&path_text(p)]))
                        .chain(
                            plan.new_vaults()
                                .map(|p| tf("版本目录  {0}", &[&path_text(p)])),
                        )
                        .collect::<Vec<_>>();
                    ui.text(tf("将自动创建 {0} 个尚不存在的目录", &[&paths.len()]))
                        .text_color(orange(t))
                        .text_size(13)
                        .w_fill();
                    ui.scroll()
                        .w_fill()
                        .h((paths.len().min(3) * 22) as f32)
                        .children(|ui| {
                            for path in &paths {
                                ui.text(path)
                                    .text_size(12)
                                    .muted()
                                    .w_fill()
                                    .truncate()
                                    .tooltip(path);
                            }
                        });
                }
                let post = self.post();
                if post.enabled {
                    ui.text(tf("同步后按条件运行 {0}", &[&post.command]))
                        .text_color(orange(t))
                        .text_size(12)
                        .truncate()
                        .w_fill()
                        .tooltip(&post.command);
                }
                if post.mail_enabled {
                    ui.text(tf("按条件发送同步摘要至 {0}", &[&post.recipient]))
                        .text_color(orange(t))
                        .text_size(12)
                        .w_fill();
                }
                let has_extra_notes = !self.job().pairs.is_empty()
                    || s.moved != 0
                    || s.omitted > 0
                    || (self.job().portable_history && self.job().tracks_history())
                    || (self.job().metadata.permissions
                        && (creating || s.count > s.remove + s.moved));
                if has_extra_notes {
                    ui.collapsible(tr("查看涉及路径与附加说明")).children(|ui| {
                        let pairs = &self.job().pairs;
                        if !pairs.is_empty() {
                            ui.column()
                                .w_fill()
                                .p(8)
                                .gap(3)
                                .rounded(4)
                                .bg(t.muted)
                                .children(|ui| {
                                    for (i, pair) in pairs.iter().take(4).enumerate() {
                                        let line_text = tf(
                                            "第 {0} 组：{1}  ↔  {2}",
                                            &[
                                                &(i + 1),
                                                &path_label(&pair.left),
                                                &path_label(&pair.right),
                                            ],
                                        );
                                        ui.text(&line_text)
                                            .text_size(12)
                                            .muted()
                                            .w_fill()
                                            .truncate()
                                            .tooltip(&line_text);
                                    }
                                    if pairs.len() > 4 {
                                        ui.text(tf("… 共 {0} 组文件夹", &[&pairs.len()]))
                                            .text_size(12)
                                            .muted();
                                    }
                                });
                        }
                        if s.moved != 0 {
                            ui.text(tf("其中 {0} 项仅移动或改名，无需重新传输", &[&s.moved]))
                                .muted()
                                .text_size(12);
                        }
                        if s.omitted > 0 {
                            ui.text(tf("本轮已临时排除 {0} 项", &[&s.omitted]))
                                .muted()
                                .text_size(12);
                        }
                        if self.job().portable_history && self.job().tracks_history() {
                            ui.text(tr("同步后将更新两侧的 .ffs_db 双向历史"))
                                .muted()
                                .text_size(12)
                                .w_fill();
                        }
                        if self.job().metadata.permissions
                            && (creating || s.count > s.remove + s.moved)
                        {
                            ui.text(tr("将保留源文件的所有者、用户组与访问权限"))
                                .muted()
                                .text_size(12)
                                .w_fill();
                        }
                    });
                }

                let can_save_baseline = self.job().tracks_history()
                    && self.plan.as_ref().is_some_and(|p| {
                        *self.results.all_equal.get_or_init(|| {
                            p.scan_errors() == 0
                                && p.rows.iter().all(|r| r.diff == engine::Diff::Equal)
                        })
                    });
                if s.count == 0 && !creating {
                    ui.text(if can_save_baseline {
                        tr("两侧文件已一致，可保存当前状态作为后续比较基准")
                    } else {
                        tr("当前没有勾选需要执行的操作")
                    })
                    .muted()
                    .w_fill();
                }
                let disabled = !creating && s.count == 0 && !can_save_baseline;
                line(ui);
                // 4. One-shot execution options
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    ui.text(tr("完成后动作")).text_size(13).muted();
                    ui.select(
                        &mut self.sync_post_action,
                        &[
                            (crate::model::PostSyncPower::None, tr("无")),
                            (crate::model::PostSyncPower::Sleep, tr("睡眠")),
                            (crate::model::PostSyncPower::Shutdown, tr("关机")),
                            (crate::model::PostSyncPower::Exit, tr("退出")),
                        ],
                    )
                    .w(116);
                    ui.spacer();
                    ui.checkbox(&mut self.sync_minimize, tr("启动后最小化到托盘"));
                });
                let mut skip_confirm = !self.settings.confirm.sync;
                if ui
                    .checkbox(&mut skip_confirm, tr("常规同步不再显示此确认窗口"))
                    .changed()
                {
                    self.settings.confirm.sync = !skip_confirm;
                    self.changed();
                }
                if buttons(
                    ui,
                    "confirm",
                    if s.count == 0 && !creating {
                        tr("保存基准")
                    } else {
                        tr("开始同步")
                    },
                    disabled,
                ) {
                    ui.close_dialog("confirm");
                    self.start(true);
                    if self.work.is_some() && self.sync_minimize {
                        self.tray.request = true;
                        ui.waker().wake();
                    }
                }
            });
        if !ui.is_dialog_open("confirm") && self.work.is_none() {
            self.clear_sync_options();
        }
        if std::mem::take(&mut self.open_power_countdown) && self.power_countdown.is_some() {
            ui.open_dialog("power-countdown");
        }
        if !ui.is_dialog_open("power-countdown") {
            self.power_countdown = None;
        }
        ui.dialog("power-countdown")
            .title(tr("同步已完成"))
            .children(|ui| {
                if let Some((action, since)) = self.power_countdown {
                    let elapsed = since.elapsed().as_secs();
                    let remain = 30u64.saturating_sub(elapsed);
                    let label = match action {
                        crate::model::PostSyncPower::Sleep => tr("睡眠"),
                        crate::model::PostSyncPower::Shutdown => tr("关机"),
                        _ => tr("退出"),
                    };
                    ui.text(tf(
                        "同步已顺利完成，系统将在 {0} 秒后{1}。",
                        &[&remain, &label],
                    ))
                    .font_semibold()
                    .w_fill();
                    ui.progress(1.0 - remain as f64 / 30.0).w_fill();
                    ui.request_repaint_after(Duration::from_millis(250));
                    let mut execute = remain == 0;
                    ui.row().w_fill().justify_end().gap(8).children(|ui| {
                        if ui.button(tr("取消")).outline().clicked() {
                            self.power_countdown = None;
                            ui.close_dialog("power-countdown");
                            execute = false;
                            self.log(tf("已取消同步后{0}", &[&label]), RunResult::Stopped);
                        }
                        if ui.button(tf("立即{0}", &[&label])).primary().clicked() {
                            execute = true;
                        }
                    });
                    if execute {
                        self.power_countdown = None;
                        self.open_power_countdown = false;
                        ui.close_dialog("power-countdown");
                        self.execute_power_action(action);
                    }
                } else {
                    ui.close_dialog("power-countdown");
                }
            });
        self.logs(ui);
    }
}

fn buttons(ui: &mut Ui<'_>, key: &str, confirm: &str, disabled: bool) -> bool {
    ui.row().w_fill().pt(6).gap(8).justify_end().children(|ui| {
        if ui.button(tr("取消")).outline().clicked() {
            ui.close_dialog(key)
        }
        ui.button(tr_str(confirm))
            .primary()
            .disabled(disabled)
            .clicked()
    })
}

pub(super) fn help(ui: &mut Ui<'_>, label: &str) {
    ui.text(tr_str(label)).text_size(13).muted().w_fill();
}
