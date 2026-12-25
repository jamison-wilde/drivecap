//! The eframe app: drive selector, snapshot age + Refresh, the three tabs,
//! and the non-data screens. All blocking work is on the
//! [`crate::session`] worker; this only draws and forwards clicks.

use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use drivecap_snap::compare::CompareTo;
use egui::RichText;

use crate::data::ViewData;
use crate::files::GroupBy;
use crate::format;
use crate::map::MapNav;
use crate::session::{Cmd, Msg, VolumeChoice};
use crate::sys::local_offset;
use crate::theme::Theme;
use crate::ui;
use crate::viewmodel::{Note, Screen};

/// How often the system theme is re-read.
const THEME_POLL: Duration = Duration::from_secs(2);
/// Repaint interval while a refresh runs (its seconds counter).
const REFRESH_TICK: Duration = Duration::from_secs(1);

/// The window's tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    /// What changed (the tab when opened from a warning).
    Changes,
    /// Treemap + size tree (the default tab).
    Map,
    /// Largest files.
    Files,
}

/// The investigate window.
pub struct App {
    cmds: Sender<Cmd>,
    msgs: Receiver<Msg>,
    volumes: Vec<VolumeChoice>,
    open: Option<VolumeChoice>,
    screen: Screen,
    data: Option<Box<ViewData>>,
    /// A refresh is running while data is shown.
    refreshing: bool,
    refresh_started: Option<Instant>,
    helper_problem: Option<String>,
    compare_to: CompareTo,
    tab: Tab,
    map: MapNav,
    group_by: GroupBy,
    theme: Theme,
    theme_checked: Instant,
    /// A forced theme (dev builds' `--theme`), else the system's.
    forced_dark: Option<bool>,
}

impl App {
    /// The app talking to a worker through `cmds` / `msgs`.
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        cmds: Sender<Cmd>,
        msgs: Receiver<Msg>,
        from_warning: bool,
        tab: Tab,
        forced_dark: Option<bool>,
    ) -> Self {
        let theme = forced_dark.map_or_else(Theme::current, Theme::new);
        cc.egui_ctx.set_visuals(theme.visuals());
        App {
            cmds,
            msgs,
            volumes: Vec::new(),
            open: None,
            screen: Screen::Loading,
            data: None,
            refreshing: false,
            refresh_started: None,
            helper_problem: None,
            compare_to: if from_warning {
                CompareTo::LastWarning
            } else {
                CompareTo::Yesterday
            },
            tab,
            map: MapNav::default(),
            group_by: GroupBy::None,
            theme,
            theme_checked: Instant::now(),
            forced_dark,
        }
    }

    fn send(&self, c: Cmd) {
        if self.cmds.send(c).is_err() {
            log::warn!("investigate: the worker has stopped");
        }
    }

    fn drain(&mut self) {
        while let Ok(m) = self.msgs.try_recv() {
            match m {
                Msg::Volumes(v) => self.volumes = v,
                Msg::Opened(v) => {
                    if self.open.as_ref().is_some_and(|o| o.id != v.id) {
                        self.data = None;
                    }
                    self.open = Some(v);
                }
                Msg::Helper(p) => self.helper_problem = p,
                Msg::Screen(s) => self.on_screen(s),
                Msg::Loaded(d) => {
                    self.map = MapNav::default();
                    self.data = Some(d);
                    self.screen = Screen::Ready;
                    self.refreshing = false;
                    self.refresh_started = None;
                }
            }
        }
    }

    fn on_screen(&mut self, s: Screen) {
        match (&s, self.data.is_some()) {
            // Keep showing the data while a refresh runs.
            (Screen::Refreshing { .. }, true) => {
                self.refreshing = true;
                self.refresh_started = Some(Instant::now());
            }
            (Screen::Loading, true) => {}
            (Screen::Refreshing { .. }, false) => {
                self.refresh_started = Some(Instant::now());
                self.screen = s;
            }
            _ => {
                self.refreshing = false;
                self.screen = s;
            }
        }
    }

    fn refresh(&mut self) {
        self.send(Cmd::Refresh);
    }

    fn top_bar(&mut self, ui: &mut egui::Ui, now: i64) {
        ui.horizontal(|ui| {
            let current = self.open.as_ref().map_or("\u{2014}".to_string(), |o| {
                format::mount_name(&o.mount).to_string()
            });
            let mut picked: Option<String> = None;
            egui::ComboBox::from_id_salt("drive")
                .selected_text(RichText::new(current).strong())
                .show_ui(ui, |ui| {
                    for v in &self.volumes {
                        let on = self.open.as_ref().is_some_and(|o| o.id == v.id);
                        if ui
                            .selectable_label(on, format::mount_name(&v.mount))
                            .clicked()
                        {
                            picked = Some(v.id.clone());
                        }
                    }
                });
            if let Some(id) = picked
                && self.open.as_ref().is_none_or(|o| o.id != id)
            {
                self.data = None;
                self.screen = Screen::Loading;
                self.send(Cmd::Open {
                    volume: id,
                    from_warning: None,
                });
            }
            if let Some(d) = &self.data {
                let t = d.meta.taken_unix;
                let when = format::when(t, local_offset(t), now, local_offset(now));
                ui.label(
                    RichText::new(format!("snapshot {} ({when})", format::ago(t, now)))
                        .color(self.theme.secondary),
                );
            }
            let can_refresh = self.helper_problem.is_none()
                && !matches!(
                    self.screen,
                    Screen::Unsupported(_) | Screen::Refreshing { .. }
                )
                && !self.refreshing;
            if self.refreshing {
                ui.spinner();
                ui.label(
                    RichText::new("taking a new snapshot\u{2026}").color(self.theme.secondary),
                );
            }
            if ui
                .add_enabled(can_refresh, egui::Button::new("Refresh"))
                .on_hover_text("Take a new snapshot now")
                .clicked()
            {
                self.refresh();
            }
        });
    }

    /// Warnings under the top bar: the helper's problem, the snapshot's
    /// note, a failed Explorer open, the drive-health note.
    fn banners(&self, ui: &mut egui::Ui, now: i64) {
        if let Some(n) = crate::explorer::notice() {
            ui.label(RichText::new(n).color(self.theme.warning));
        }
        // A stale-snapshot note already carries the helper's problem.
        let noted = self
            .data
            .as_ref()
            .is_some_and(|d| matches!(d.note, Some(Note::Stale { .. })));
        if let Some(p) = self.helper_problem.as_ref().filter(|_| !noted) {
            ui.label(RichText::new(p).color(self.theme.warning));
        }
        if let Some(d) = &self.data {
            if let Some(n) = &d.note {
                ui.label(RichText::new(n.text(now)).color(self.theme.warning));
            }
            let bad = d.snap.tree.bad_cluster_bytes;
            if bad > 0 {
                ui.label(
                    RichText::new(format!(
                        "Drive health: {} KB marked bad \u{2014} check the drive with chkdsk",
                        bad.div_ceil(1024)
                    ))
                    .color(self.theme.warning),
                );
            }
        }
    }

    fn tabs(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            for (t, name) in [
                (Tab::Map, "Map"),
                (Tab::Changes, "Changes"),
                (Tab::Files, "Files"),
            ] {
                let text = RichText::new(name).size(14.0);
                ui.selectable_value(&mut self.tab, t, text);
            }
        });
        ui.separator();
    }

    fn screen(&mut self, ui: &mut egui::Ui) {
        let t = &self.theme;
        ui.add_space(40.0);
        ui.vertical_centered(|ui| match &self.screen {
            Screen::Loading => {
                ui.spinner();
                ui.label("Reading snapshots\u{2026}");
            }
            Screen::Refreshing { first } => {
                ui.spinner();
                let mount = self
                    .open
                    .as_ref()
                    .map_or("the drive", |o| format::mount_name(&o.mount));
                let what = if *first {
                    format!("No snapshot of {mount} yet \u{2014} taking the first one")
                } else {
                    format!("Taking a new snapshot of {mount}")
                };
                ui.label(RichText::new(what).size(16.0));
                let secs = self.refresh_started.map_or(0, |s| s.elapsed().as_secs());
                ui.label(
                    RichText::new(format!("usually a few seconds \u{b7} {secs} s"))
                        .color(t.secondary),
                );
            }
            Screen::HelperUnavailable(why) => {
                ui.label(RichText::new("No snapshots to show").size(16.0));
                ui.label(RichText::new(why).color(t.warning));
            }
            Screen::Unsupported(why) => {
                ui.label(RichText::new("Not supported").size(16.0));
                ui.label(RichText::new(why).color(t.secondary));
            }
            Screen::Failed { message, log } => {
                ui.label(RichText::new("Couldn't get a snapshot").size(16.0));
                ui.label(RichText::new(message).color(t.warning));
                ui.label(
                    RichText::new(format!(
                        "Helper log (readable by administrators only): {log}"
                    ))
                    .color(t.secondary),
                );
            }
            Screen::Ready => {}
        });
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain();
        if self.forced_dark.is_none() && self.theme_checked.elapsed() >= THEME_POLL {
            self.theme_checked = Instant::now();
            let now_theme = Theme::current();
            if now_theme.dark != self.theme.dark {
                ctx.set_visuals(now_theme.visuals());
                self.theme = now_theme;
            }
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        egui::TopBottomPanel::top("top")
            .frame(
                egui::Frame::new()
                    .fill(self.theme.surface)
                    .inner_margin(10.0),
            )
            .show(ctx, |ui| {
                self.top_bar(ui, now);
                self.banners(ui, now);
                ui.add_space(4.0);
                self.tabs(ui);
            });
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(self.theme.surface)
                    .inner_margin(10.0),
            )
            .show(ctx, |ui| match (&self.screen, &self.data) {
                (Screen::Ready, Some(d)) => match self.tab {
                    Tab::Changes => {
                        ui::changes::show(ui, &self.theme, d, &mut self.compare_to, now)
                    }
                    Tab::Map => ui::map::show(ui, &self.theme, d, &mut self.map),
                    Tab::Files => {
                        ui::files::show(ui, &self.theme, d, &mut self.group_by, now);
                    }
                },
                _ => self.screen(ui),
            });
        // The worker wakes the UI when it sends and spinners ask for their
        // own frames; only the refresh's seconds counter needs a tick, and
        // otherwise the theme check every THEME_POLL.
        let busy = self.refreshing || matches!(self.screen, Screen::Refreshing { .. });
        ctx.request_repaint_after(if busy { REFRESH_TICK } else { THEME_POLL });
    }
}
