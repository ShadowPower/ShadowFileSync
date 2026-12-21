use super::*;
use cpui::{Action as _, KeyCode, Keymap, Shortcut};
use std::collections::{BTreeMap, HashSet};

// Stable action IDs and CPUI's portable key notation are independent of the UI language.
macro_rules! commands {
    ($($group:literal => { $($cmd:ident : $id:literal, $name:literal, $key:literal;)+ })+) => {
        cpui::actions! {
            pub(super) enum Cmd { $($($cmd = $id,)+)+ }
        }
        impl Cmd {
            pub(super) fn label(self) -> &'static str {
                match self { $($(Self::$cmd => tr($name),)+)+ }
            }
            fn default_key(self) -> &'static str {
                match self { $($(Self::$cmd => $key,)+)+ }
            }
        }
        pub(super) const GROUPS: &[(&str, &[Cmd])] = &[
            $(($group, &[$(Cmd::$cmd,)+]),)+
        ];
    }
}

commands! {
    "比较与同步" => {
        Compare: "compare", "开始比较", "f5";
        Sync: "sync", "查看同步计划", "f9";
        Selected: "sync-selected", "只确认所选范围", "enter";
        Exclude: "exclude", "跳过或恢复所选项目", "space";
        Left: "left", "向左", "alt-left";
        Right: "right", "向右", "alt-right";
        Skip: "skip", "跳过", "alt-up";
        SkipAlt: "skip-alt", "跳过（备用）", "alt-down";
        Toggle: "toggle-view", "切换差异与操作视图", "f11";
    }
    "任务与设置" => {
        New: "new", "新建任务", "mod-n";
        Import: "import", "导入任务", "mod-o";
        Save: "save", "保存任务", "mod-s";
        Preferences: "preferences", "偏好设置", "mod-,";
        Comparison: "comparison", "比较方式", "f6";
        Filters: "filters", "过滤规则", "f7";
        Direction: "direction", "同步方向", "f8";
        Execution: "execution", "执行选项", "f10";
        PairUp: "pair-up", "上移当前组", "alt-pageup";
        PairDown: "pair-down", "下移当前组", "alt-pagedown";
    }
    "文件与查找" => {
        Find: "find", "查找", "mod-f";
        Next: "next", "下一项", "f3";
        Previous: "previous", "上一项", "shift-f3";
        Tree: "tree", "目录概览", "mod-g";
        All: "select-all", "选中可见行", "mod-a";
        Copy: "copy-path", "复制相对路径", "mod-c";
        CopyTo: "copy-to", "复制到其他目录", "mod-t";
        OpenWith: "open-with", "打开方式", "mod-e";
        Properties: "properties", "文件属性", "alt-enter";
        Rename: "rename", "重命名或批量改名", "f2";
        Recycle: "recycle", "移到回收站", "delete";
        Remove: "remove", "永久删除", "shift-delete";
    }
    "帮助与记录" => {
        Logs: "logs", "运行日志", "f4";
        Help: "help", "离线帮助", "f1";
        About: "about", "关于 ShadowFileSync", "shift-f1";
    }
}

impl Cmd {
    pub(super) fn key(self, ui: &Ui<'_>) -> String {
        ui.key_for(self).map(|k| k.to_string()).unwrap_or_default()
    }
    pub(super) fn hint(self, ui: &Ui<'_>, label: &'static str) -> String {
        let label = tr(label);
        match ui.key_for(self) {
            Some(key) => format!("{label}   {key}"),
            None => label.into(),
        }
    }
    pub(super) fn button(self, ui: &Ui<'_>, label: &'static str) -> String {
        let limit = if ui.window_size().0 >= 1180. { 12 } else { 5 };
        if self.key(ui).chars().count() <= limit {
            self.hint(ui, label)
        } else {
            tr(label).into()
        }
    }
}

fn allowed(key: Shortcut) -> bool {
    let modified = key.mods.ctrl || key.mods.cmd || key.mods.alt;
    match key.key {
        KeyCode::Named(Key::Escape | Key::Tab) => false,
        KeyCode::Named(
            Key::Left
            | Key::Right
            | Key::Up
            | Key::Down
            | Key::Home
            | Key::End
            | Key::PageUp
            | Key::PageDown
            | Key::Backspace,
        ) => modified,
        KeyCode::Char(c) if c != ' ' => modified,
        _ => key.to_text().is_some(),
    }
}

// An empty override explicitly unbinds the command. Ignore malformed or duplicate
// bindings in hand-edited files so a key can never dispatch two commands.
pub(super) fn keymap(overrides: &BTreeMap<String, String>) -> Keymap {
    let mut map = Keymap::new();
    let mut used = HashSet::new();
    for &cmd in Cmd::all() {
        let text = overrides
            .get(cmd.name())
            .map_or(cmd.default_key(), String::as_str);
        if let Some(key) = Shortcut::parse(text).filter(|k| allowed(*k))
            && used.insert(key)
        {
            map = map.bind(text, cmd);
        }
    }
    map
}

#[derive(Default)]
pub(super) struct Editor {
    query: String,
    recording: Option<Cmd>,
    error: String,
}

impl Desktop {
    fn save_bindings(&mut self, ui: &mut Ui<'_>) {
        ui.set_keymap(keymap(&self.settings.shortcuts));
        self.changed();
    }

    fn bind(&mut self, ui: &mut Ui<'_>, cmd: Cmd, key: Option<Shortcut>) -> bool {
        if let Some(key) = key {
            if !allowed(key) {
                self.key_editor.error = tr("该按键用于界面导航").into();
                return false;
            }
            if let Some(other) = Cmd::all()
                .iter()
                .find(|&&c| c != cmd && ui.key_for(c) == Some(key))
            {
                self.key_editor.error = tf("{0} 已用于「{1}」", &[&key, &other.label()]);
                return false;
            }
        }
        if key == Shortcut::parse(cmd.default_key()) {
            self.settings.shortcuts.remove(cmd.name());
        } else {
            self.settings.shortcuts.insert(
                cmd.name().into(),
                key.and_then(Shortcut::to_text).unwrap_or_default(),
            );
        }
        self.save_bindings(ui);
        true
    }

    pub(super) fn shortcut_search(&mut self, ui: &mut Ui<'_>) {
        ui.row().w_fill().gap(8).children(|ui| {
            ui.text_input(&mut self.key_editor.query)
                .icon(I::Search)
                .placeholder(tr("搜索操作或快捷键"))
                .clearable()
                .w_fill();
            if ui
                .button(tr("全部恢复默认"))
                .outline()
                .disabled(self.settings.shortcuts.is_empty())
                .clicked()
            {
                ui.open_dialog("reset-keys");
            }
        });
    }
    pub(super) fn shortcut_page(&mut self, ui: &mut Ui<'_>) {
        let accent = ui.theme().accent;
        let query = self.key_editor.query.trim().to_lowercase();
        let mut found = false;
        for &(group, commands) in GROUPS {
            let mut first = true;
            for &cmd in commands {
                let label = cmd.label();
                let key = cmd.key(ui);
                if !query.is_empty()
                    && !label.to_lowercase().contains(&query)
                    && !key.to_lowercase().contains(&query)
                {
                    continue;
                }
                if first {
                    first = false;
                    found = true;
                    ui.row().h(28).children(|ui| {
                        ui.text(tr(group))
                            .text_color(accent)
                            .font_semibold()
                            .text_size(13);
                    });
                }
                ui.key(cmd, |ui| {
                    ui.row().w_fill().h(32).gap(6).children(|ui| {
                        ui.text(label).text_size(13).w_fill();
                        if ui
                            .button(if key.is_empty() {
                                tr("未绑定")
                            } else {
                                &key
                            })
                            .w(182)
                            .small()
                            .outline()
                            .clicked()
                        {
                            self.key_editor.recording = Some(cmd);
                            self.key_editor.error.clear();
                            ui.clear_focus();
                            ui.open_dialog("record-key");
                        }
                        if ui
                            .button(tr("清除快捷键"))
                            .icon(I::Close)
                            .icon_only()
                            .ghost()
                            .small()
                            .disabled(key.is_empty())
                            .tooltip(tr("清除快捷键"))
                            .clicked()
                        {
                            self.bind(ui, cmd, None);
                        }
                        if ui
                            .button(tr("恢复默认"))
                            .icon(I::Undo)
                            .icon_only()
                            .ghost()
                            .small()
                            .disabled(!self.settings.shortcuts.contains_key(cmd.name()))
                            .tooltip(tr("恢复默认"))
                            .clicked()
                            && !self.bind(ui, cmd, Shortcut::parse(cmd.default_key()))
                        {
                            ui.toast(&self.key_editor.error).warning();
                        }
                    });
                });
            }
        }
        if !found {
            ui.text(tr("没有找到相关内容，请尝试其他关键词。")).muted();
        }
    }

    pub(super) fn shortcut_dialogs(&mut self, ui: &mut Ui<'_>) {
        if let Some(cmd) = self.key_editor.recording {
            ui.dialog("record-key").title(cmd.label()).children(|ui| {
                ui.row().w_fill().h(52).center().gap(8).children(|ui| {
                    ui.icon(I::Keyboard).size(20);
                    ui.text(tr("按下新的快捷键")).font_medium();
                });
                if let Some(&key) = ui.input().shortcuts.first()
                    && key.key != KeyCode::Named(Key::Escape)
                    && self.bind(ui, cmd, Some(key))
                {
                    ui.close_dialog("record-key");
                }
                if !self.key_editor.error.is_empty() {
                    let danger = ui.theme().danger;
                    ui.text(&self.key_editor.error).text_color(danger).w_fill();
                }
                if ui.button(tr("取消")).outline().w_fill().clicked() {
                    ui.close_dialog("record-key");
                }
            });
        }
        ui.dialog("reset-keys")
            .title(tr("恢复全部默认快捷键？"))
            .children(|ui| {
                ui.row().w_fill().gap(8).children(|ui| {
                    ui.spacer();
                    if ui.button(tr("取消")).outline().clicked() {
                        ui.close_dialog("reset-keys");
                    }
                    if ui.button(tr("恢复默认")).primary().clicked() {
                        self.settings.shortcuts.clear();
                        self.save_bindings(ui);
                        ui.close_dialog("reset-keys");
                    }
                });
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_unique_and_available_in_every_group() {
        let map = keymap(&BTreeMap::new());
        let mut ids = HashSet::new();
        let mut keys = HashSet::new();
        for &cmd in Cmd::all() {
            assert!(ids.insert(cmd.name()));
            let key = Shortcut::parse(cmd.default_key()).unwrap();
            assert!(keys.insert(key));
            assert_eq!(map.keys(cmd).collect::<Vec<_>>(), vec![key]);
        }
    }

    #[test]
    fn custom_and_disabled_keys_survive_settings_round_trip() {
        let mut settings: Settings = serde_json::from_str("{}").unwrap();
        assert!(settings.shortcuts.is_empty());
        settings
            .shortcuts
            .insert("compare".into(), "mod-shift-k".into());
        settings.shortcuts.insert("sync".into(), String::new());
        let saved = serde_json::to_string(&settings).unwrap();
        let restored: Settings = serde_json::from_str(&saved).unwrap();
        let map = keymap(&restored.shortcuts);
        assert_eq!(
            map.keys(Cmd::Compare).collect::<Vec<_>>(),
            vec![Shortcut::command('k').shift()]
        );
        assert_eq!(map.keys(Cmd::Sync).count(), 0);
        assert_eq!(
            map.keys(Cmd::Remove).next(),
            Some(Shortcut::new(Key::Delete).shift())
        );
    }

    #[test]
    fn malformed_and_duplicate_overrides_cannot_dispatch_a_second_command() {
        let map = keymap(&BTreeMap::from([
            ("sync".into(), "F5".into()),
            ("remove".into(), "not-a-shortcut".into()),
            ("rename".into(), "shift-down".into()),
        ]));
        assert_eq!(map.keys(Cmd::Compare).next(), Some(Shortcut::new(Key::F5)));
        for cmd in [Cmd::Sync, Cmd::Remove, Cmd::Rename] {
            assert_eq!(map.keys(cmd).count(), 0);
        }
    }
}
