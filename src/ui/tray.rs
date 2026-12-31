//! Hidden windows receive App::update but no paint callbacks. Keep draining
//! the bounded worker channel, even when the operation waits for user input.
use super::*;
use cpui::{AppControl, Window};

#[derive(Default)]
pub(super) struct Controller {
    pub request: bool,
    active: Option<Active>,
    pub error: Option<String>,
}
impl Controller {
    pub(super) fn is_active(&self) -> bool {
        self.active.is_some()
    }
    #[cfg(windows)]
    pub(super) fn is_hidden(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.hidden_window == Some(true))
    }
}
struct Active {
    icon: platform::Icon,
    last: State,
    /// `None` until the update turn after `hide_window` executes; `Some(true)`
    /// when the platform actually hid the window, `Some(false)` when hiding is
    /// unsupported (Wayland) and we fell back to minimizing instead.
    hidden_window: Option<bool>,
    /// On Wayland (`hidden_window == Some(false)`), track once the window actually
    /// reports minimized so a subsequent un-minimize from the dock/taskbar tears
    /// down the tray icon cleanly.
    saw_minimized: bool,
}

fn check_visible_restored(
    hidden_window: &mut Option<bool>,
    saw_minimized: &mut bool,
    is_visible: bool,
    is_minimized: bool,
) -> bool {
    if hidden_window.is_none() {
        *hidden_window = Some(!is_visible);
    }
    match *hidden_window {
        Some(true) => is_visible,
        Some(false) => {
            if is_minimized {
                *saw_minimized = true;
                false
            } else {
                *saw_minimized
            }
        }
        None => false,
    }
}
#[derive(Clone, PartialEq)]
struct State {
    tip: String,
    paused: bool,
    percent: Option<u8>,
    can_pause: bool,
}
#[derive(Clone, Copy)]
enum Command {
    Open,
    Toggle,
    Cancel,
}
impl Desktop {
    fn tray_state(&self, w: &Work) -> State {
        let p = &w.progress;
        let paused = p.paused();
        let done = p.done.load(Relaxed);
        let total = self.results.totals;
        let mut percent = None;
        let status = if paused {
            tr("已暂停").to_string()
        } else if p.lock_wait.lock_ok().is_some() {
            tr("正在等待目录锁释放").into()
        } else if p.offline.lock_ok().is_some() {
            tr("等待目录恢复").into()
        } else if p.phase() == engine::Phase::Transferring {
            if !w.live && total.count > 0 {
                percent = Some(
                    (meter::fraction(total, p.bytes.load(Relaxed), done) * 100.).round() as u8,
                );
            }
            tf(
                "已完成 {0} 项，{1}",
                &[&done, &bytes(p.bytes.load(Relaxed))],
            )
        } else if w.live {
            message_text(&self.status).into_owned()
        } else {
            let scanned = p
                .scanned
                .load(Relaxed)
                .max(p.side_scanned(0).saturating_add(p.side_scanned(1)));
            tf("已扫描 {0} 项", &[&scanned])
        };
        let name: String = if self.has_job() {
            self.job().name.chars().take(32).collect()
        } else {
            tr("命令监视").into()
        };
        State {
            tip: format!("ShadowFileSync - {name}\n{status}"),
            paused,
            percent,
            can_pause: true,
        }
    }
    fn peer_tray_state(&self, st: &crate::peer::server::ServerLiveStatus) -> State {
        State {
            tip: format!(
                "ShadowFileSync - {}\n{}",
                tf("被控中：{0}", &[&st.controller_name]),
                peer::translate_peer_activity(&st.current_activity)
            ),
            paused: false,
            percent: None,
            can_pause: false,
        }
    }
    pub(super) fn update_tray(&mut self, app: &mut AppControl<'_>) {
        let request = std::mem::take(&mut self.tray.request);
        if request && self.tray.active.is_none() {
            let initial = if let Some(w) = &self.work {
                Some(self.tray_state(w))
            } else {
                self.peer
                    .serving_status()
                    .map(|st| self.peer_tray_state(&st))
            };
            if let Some(state) = initial {
                match Active::new(state) {
                    Ok(active) => {
                        self.tray.active = Some(active);
                        app.hide_window(Window::MAIN);
                        // On Wayland `hide_window` is ignored once shown; `minimize_window`
                        // skips already-hidden windows, so it cleanly falls back to minimize
                        // on Wayland without affecting platforms where `hide_window` works.
                        app.minimize_window(Window::MAIN);
                        app.waker().wake();
                    }
                    Err(e) => {
                        self.tray.error = Some(tf("无法使用系统托盘，任务继续运行。{0}", &[&e]))
                    }
                }
                return;
            }
        }
        let Some(active) = self.tray.active.as_mut() else {
            return;
        };
        let visible_restored = check_visible_restored(
            &mut active.hidden_window,
            &mut active.saw_minimized,
            app.is_window_visible(Window::MAIN),
            app.is_window_minimized(Window::MAIN),
        );
        let action = self.tray_tick(app);
        if app.reopened() || visible_restored || action == BgAction::Focus {
            self.tray.active = None;
            app.focus_window(Window::MAIN);
        } else if action == BgAction::Closing {
            self.tray.active = None;
        }
    }
    fn tray_tick(&mut self, app: &mut AppControl<'_>) -> BgAction {
        let Some(w) = &self.work else {
            // Support minimizing Controlled Peer ("被控中") to tray while no local sync is running.
            let _ = self.peer.poll();
            let (bg_done, bg_error) = self.drain_bg_tasks_headless();
            if bg_done {
                self.autosave.save_soon();
            }
            if self.exit_error.is_none()
                && let Err(e) = self.autosave.poll(&self.settings, &self.data)
            {
                self.tray.error = Some(tf("保存失败：{0}", &[&e]));
                return BgAction::Focus;
            }
            if bg_error || self.peer.incoming_prompt_fresh || self.peer.pending_incoming.is_some() {
                return BgAction::Focus;
            }
            let Some(st) = self.peer.serving_status() else {
                return BgAction::Focus;
            };
            let state = self.peer_tray_state(&st);
            let active = self.tray.active.as_mut().unwrap();
            match active.icon.command() {
                Some(Command::Open) => return BgAction::Focus,
                Some(Command::Cancel) => {
                    self.peer.disconnect_serving();
                    return BgAction::Focus;
                }
                _ => {}
            }
            if state != active.last {
                if !active.icon.set(&state) {
                    return BgAction::Focus;
                }
                active.last = state;
            }
            return BgAction::Stay;
        };
        let state = self.tray_state(w);
        let active = self.tray.active.as_mut().unwrap();
        let p = &w.progress;
        if p.cancel.load(Relaxed) || p.file_issue().is_some() {
            if let Some(issue) = p.file_issue()
                && !self.pending_alert.ptr_eq(&Arc::downgrade(&issue))
            {
                notifications::play(&self.settings.sounds[2]);
                self.pending_alert = Arc::downgrade(&issue);
            }
            return BgAction::Focus;
        }
        match active.icon.command() {
            Some(Command::Open) => return BgAction::Focus,
            Some(Command::Cancel) => {
                p.cancel.store(true, Relaxed);
                return BgAction::Focus;
            }
            Some(Command::Toggle) if p.phase() != engine::Phase::Saving || p.paused() => {
                p.toggle_pause()
            }
            _ => {}
        }
        if state != active.last {
            if !active.icon.set(&state) {
                return BgAction::Focus;
            }
            active.last = state;
        }
        self.background_tick(app, true)
    }
}
impl Active {
    fn new(last: State) -> Result<Self> {
        let icon = platform::Icon::new(&last)?;
        Ok(Self {
            icon,
            last,
            hidden_window: None,
            saw_minimized: false,
        })
    }
}
impl State {
    fn toggle(&self) -> &'static str {
        if self.paused {
            tr("继续")
        } else {
            tr("暂停")
        }
    }
    fn rgba(&self) -> Vec<u8> {
        static ICON: std::sync::LazyLock<cpui::Bitmap> =
            std::sync::LazyLock::new(|| cpui::Bitmap::from_png(cpui_icons::TRAY).unwrap());
        static PAUSED: std::sync::LazyLock<cpui::Bitmap> =
            std::sync::LazyLock::new(|| cpui::Bitmap::from_png(cpui_icons::PAUSED).unwrap());
        if self.paused {
            return PAUSED.rgba().to_vec();
        }
        let mut buf = ICON.rgba().to_vec();
        let pixels = buf.len() / 4;
        let side = (pixels as f64).sqrt() as usize;
        if let Some(percent) = self.percent
            && side >= 4
            && side * side * 4 == buf.len()
        {
            let start_row = side - 4;
            for (i, pixel) in buf[start_row * side * 4..]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .enumerate()
            {
                pixel.copy_from_slice(if (i % side) * 100 < percent as usize * side {
                    &[50, 220, 115, 255]
                } else {
                    &[30, 44, 58, 255]
                });
            }
        }
        buf
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use ksni::blocking::{Handle, TrayMethods};
    struct Item(State, mpsc::Sender<Command>);
    impl ksni::Tray for Item {
        fn id(&self) -> String {
            "shadowfilesync".into()
        }
        fn title(&self) -> String {
            self.0.tip.clone()
        }
        fn tool_tip(&self) -> ksni::ToolTip {
            ksni::ToolTip {
                title: self.title(),
                ..Default::default()
            }
        }
        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            let mut data = self.0.rgba();
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel.rotate_right(1);
            }
            vec![ksni::Icon {
                width: 32,
                height: 32,
                data,
            }]
        }
        fn activate(&mut self, _: i32, _: i32) {
            let _ = self.1.send(Command::Open);
        }
        fn watcher_offline(&self, _: ksni::OfflineReason) -> bool {
            let _ = self.1.send(Command::Open);
            false
        }
        fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
            let mut entries = vec![(tr("恢复窗口"), Command::Open)];
            if self.0.can_pause {
                entries.push((self.0.toggle(), Command::Toggle));
            }
            entries.push((
                if self.0.can_pause {
                    tr("停止任务")
                } else {
                    tr("立即断开")
                },
                Command::Cancel,
            ));
            entries
                .into_iter()
                .map(|(label, cmd)| {
                    ksni::menu::StandardItem {
                        label: label.into(),
                        activate: Box::new(move |item: &mut Self| {
                            let _ = item.1.send(cmd);
                        }),
                        ..Default::default()
                    }
                    .into()
                })
                .collect()
        }
    }
    pub(super) struct Icon(Handle<Item>, mpsc::Receiver<Command>);
    impl Icon {
        pub fn new(state: &State) -> Result<Self> {
            let (tx, rx) = mpsc::channel();
            Ok(Self(Item(state.clone(), tx).spawn()?, rx))
        }
        pub fn command(&self) -> Option<Command> {
            if self.0.is_closed() {
                Some(Command::Open)
            } else {
                self.1.try_recv().ok()
            }
        }
        pub fn set(&self, s: &State) -> bool {
            self.0.update(|i| i.0 = s.clone()).is_some()
        }
    }
    impl Drop for Icon {
        fn drop(&mut self) {
            self.0.shutdown();
        }
    }
}

#[cfg(any(windows, target_os = "macos"))]
mod platform {
    use super::*;
    use tray_icon::{
        MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
        menu::{Menu, MenuEvent, MenuItem},
    };
    pub(super) struct Icon {
        icon: TrayIcon,
        items: [MenuItem; 3],
    }
    impl Icon {
        pub fn new(s: &State) -> Result<Self> {
            // Drain stale events from previous tray icon lifetimes.
            while TrayIconEvent::receiver().try_recv().is_ok() {}
            while MenuEvent::receiver().try_recv().is_ok() {}
            let items = [
                MenuItem::new(tr("恢复窗口"), true, None),
                MenuItem::new(s.toggle(), s.can_pause, None),
                MenuItem::new(
                    if s.can_pause {
                        tr("停止任务")
                    } else {
                        tr("立即断开")
                    },
                    true,
                    None,
                ),
            ];
            let menu = Menu::new();
            menu.append(&items[0])?;
            if s.can_pause {
                menu.append(&items[1])?;
            }
            menu.append(&items[2])?;
            let icon = TrayIconBuilder::new()
                .with_icon(tray_icon::Icon::from_rgba(s.rgba(), 32, 32)?)
                .with_tooltip(&s.tip)
                .with_menu(Box::new(menu))
                .with_menu_on_left_click(false)
                .build()?;
            Ok(Self { icon, items })
        }
        pub fn set(&self, s: &State) -> bool {
            self.items[1].set_text(s.toggle());
            self.items[1].set_enabled(s.can_pause);
            self.items[2].set_text(if s.can_pause {
                tr("停止任务")
            } else {
                tr("立即断开")
            });
            self.icon.set_tooltip(Some(&s.tip)).is_ok()
                && tray_icon::Icon::from_rgba(s.rgba(), 32, 32)
                    .is_ok_and(|i| self.icon.set_icon(Some(i)).is_ok())
        }
        pub fn command(&self) -> Option<Command> {
            let mut chosen = None;
            while let Ok(e) = TrayIconEvent::receiver().try_recv() {
                if matches!(e,TrayIconEvent::Click{id,button:MouseButton::Left,button_state:MouseButtonState::Up,..} if id==self.icon.id())
                {
                    chosen = Some(Command::Open);
                }
            }
            while let Ok(e) = MenuEvent::receiver().try_recv() {
                if let Some(i) = self.items.iter().position(|item| item.id() == &e.id) {
                    chosen = Some(match i {
                        0 => Command::Open,
                        1 => Command::Toggle,
                        _ => Command::Cancel,
                    });
                }
            }
            chosen
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_visible_restored_tracks_wayland_minimize_and_dock_restore() {
        let mut hidden = None;
        let mut saw_min = false;
        // Wayland: hide_window ignored so window stays visible; minimize not yet applied.
        assert!(!check_visible_restored(
            &mut hidden,
            &mut saw_min,
            true,
            false
        ));
        assert_eq!(hidden, Some(false));
        assert!(!saw_min);
        // Compositor applies minimize: tray stays active and records saw_minimized.
        assert!(!check_visible_restored(
            &mut hidden,
            &mut saw_min,
            true,
            true
        ));
        assert!(saw_min);
        // User restores window from dock/taskbar: minimized becomes false -> tear down tray.
        assert!(check_visible_restored(
            &mut hidden,
            &mut saw_min,
            true,
            false
        ));
    }

    #[test]
    fn tray_visible_restored_tracks_hidden_window_platforms() {
        let mut hidden = None;
        let mut saw_min = false;
        assert!(!check_visible_restored(
            &mut hidden,
            &mut saw_min,
            false,
            false
        ));
        assert_eq!(hidden, Some(true));
        assert!(!check_visible_restored(
            &mut hidden,
            &mut saw_min,
            false,
            false
        ));
        assert!(check_visible_restored(
            &mut hidden,
            &mut saw_min,
            true,
            false
        ));
    }
}
