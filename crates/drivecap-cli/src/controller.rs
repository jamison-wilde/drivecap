//! The app controller: a pure state machine that turns [`Input`]s (timer
//! ticks, poll results, mouse and tray events, menu commands) into
//! [`Effect`]s for the Win32 adapter to execute (ADR-0001). It owns the
//! config, per-volume alert state, the card's [`Visibility`] and the open
//! popup, and wires them together:
//!
//! - **Polling:** each watched volume carries a `next_poll_at`; `Tick`
//!   emits [`Effect::PollLocal`] / [`Effect::PollNetwork`] for due ones and
//!   a `Sample` reschedules on the volume's zone cadence. While the card
//!   shows, the header counts down to the soonest one; [`Command::CheckNow`]
//!   makes every volume due at once. The countdown is part of the view, so
//!   the 1 s tick redraws exactly when its text changes.
//! - **Showing:** any crossing, dire entry, reminder or unreachable drop
//!   shows the card, and every warning volume's reminder is pushed a full
//!   interval out so a reminder never trails a showing.
//! - **Pinning:** the card is pinned while any non-snoozed volume is dire,
//!   and held on screen (without the dire pin's full alpha) while the
//!   header pin (`config.pinned`) is on.
//! - **Change detection:** the controller remembers the last view, alpha,
//!   click-through, tray state and animation rate it reported and emits
//!   [`Effect::Relayout`], [`Effect::Redraw`], [`Effect::SetClickThrough`],
//!   [`Effect::UpdateTray`] and [`Effect::SetAnim`] only on change.
//! - **Snapshots:** warning crossings and quiet moments emit
//!   [`Effect::RequestSnapshot`] (`controller/snapshots.rs`,
//!   [`crate::snapshot_sched`]); "Where did the space go?" emits
//!   [`Effect::OpenInvestigate`].
//! - **Saving:** [`Effect::SaveConfig`] is never emitted while the config
//!   is not writable (malformed file on disk — builder's call: never
//!   overwrite it until it parses again).

use crate::alerts::{AlertEvent, Sample, Zone};
use crate::config::{Config, FontSpec, Mode, SnoozeChoice, VolumeId};
use crate::model::{Dot, RowInput, SurfaceView, build_view, format_countdown, format_free};
use crate::polling::Volumes;
use crate::snapshot_sched::{HelperOutcome, HelperStatus, SnapshotScheduler};
use crate::visibility::{Phase, ShowReason, Visibility};
use crate::volumes::{RawVolume, VolumeInfo, VolumeKind};
use drivecap_snap::snapshot::Reason;

mod quiet;
mod snapshots;
use quiet::Quiet;

/// Periodic volume rescan interval.
pub const RESCAN_INTERVAL_MS: u64 = 300_000;

/// What a snooze command applies to.
#[derive(Clone, Debug, PartialEq)]
pub enum SnoozeTarget {
    /// Every at-risk volume.
    All,
    Volume(VolumeId),
}

/// A user command from a menu, header button or popup.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Toggle the snooze of the `i`th row of [`Controller::view`].
    SnoozeRow(usize),
    /// Header Zz: snooze every at-risk volume, or wake them all if all are snoozed.
    SnoozeAll,
    /// Header pin: keep the card on screen until unpinned (persisted).
    TogglePin,
    /// Header countdown: poll every watched volume now (local polls and
    /// network probes), then resume the normal schedule.
    CheckNow,
    SnoozeWith(SnoozeTarget, SnoozeChoice),
    ToggleMode,
    SetSnoozeChoice(SnoozeChoice),
    /// Volumes ▸ checkbox: watch or stop watching a connected volume.
    ToggleVolume {
        id: VolumeId,
        label: String,
    },
    /// "Hide this volume" on the `i`th row.
    HideRow(usize),
    OpenOpacityPopup,
    OpenSettingsPopup,
    ClosePopups,
    SetOpacityPreview(u8),
    CommitOpacity(u8),
    ChangeFont,
    FontChosen(FontSpec),
    EditConfig,
    /// "Where did the space go?" for a volume, or (`None`) the worst one.
    Investigate(Option<VolumeId>),
    /// Double-click on the `i`th row: "Where did the space go?" for it.
    InvestigateRow(usize),
    Quit,
}

/// Everything the adapter feeds the controller.
#[derive(Clone, Debug, PartialEq)]
#[expect(
    clippy::large_enum_variant,
    reason = "one short-lived Input per message; keeps the planned ConfigReloaded(Config) interface"
)]
pub enum Input {
    /// Animation / poll timer.
    Tick,
    /// Result of a volume enumeration: the watched set and every connected volume.
    VolumesScanned {
        selected: Vec<VolumeInfo>,
        connected: Vec<RawVolume>,
    },
    /// A poll result; `None` = query failed / unreachable.
    Sample {
        id: VolumeId,
        free: Option<u64>,
    },
    /// Polled cursor position relative to the card.
    Cursor {
        inside: bool,
    },
    ButtonDown,
    DragEnd,
    TrayClick,
    /// A second instance was launched: always shows the card as a tray
    /// click on a hidden card would (forced expanded, full opacity, 6 s
    /// hold); never hides it.
    Relaunched,
    /// The user is presenting (full-screen app, presentation mode); fed
    /// by the adapter from its presence poll.
    Presenting(bool),
    /// Quiet-moment inputs for the daily snapshot: time since the user's
    /// last input, whether battery saver is on, and whether the user is
    /// presenting (polled whatever `quietWhenPresenting` says).
    Activity {
        idle_ms: u64,
        battery_saver: bool,
        presenting: bool,
    },
    /// How a [`Effect::RequestSnapshot`] went (from the trigger worker).
    HelperResult(HelperOutcome),
    /// The trigger worker's survey: the NTFS volumes (`None`: unknown,
    /// keep the last list), and each one's newest stored snapshot of any
    /// reason (unix ms).
    SnapshotSurvey {
        ntfs: Option<Vec<VolumeId>>,
        newest: Vec<(VolumeId, u64)>,
    },
    ConfigReloaded(Config),
    Cmd(Command),
}

/// Open popup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Popup {
    Opacity,
    Settings,
}

/// Animation timer rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnimRate {
    Off,
    /// 50 ms: visible, nothing ramping.
    Slow50,
    /// 100 ms: a user-pinned card at rest with the cursor elsewhere. Still
    /// polls the cursor; once it lands on the card the rate returns to 50 ms
    /// for the hover rest, so the rest is detected at most ~100 ms late.
    Rest100,
    /// 16 ms: an alpha ramp is animating.
    Fast16,
    /// 33 ms (~30 fps): only the dire halo / border pulse animates. The
    /// adapter skips frames during the halo rest phase.
    Halo33,
}

/// Work for the adapter.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    /// Query a local volume on the UI thread and send back a `Sample`.
    PollLocal {
        id: VolumeId,
        root: String,
    },
    /// Hand a network folder to the probe worker.
    PollNetwork {
        id: VolumeId,
        root: String,
    },
    /// Re-enumerate volumes and send back `VolumesScanned`.
    Rescan,
    /// Repaint with the current view and alpha. The adapter re-runs
    /// `layout::compute` on every paint, so value, title and alpha changes
    /// need nothing more.
    Redraw,
    /// The window size or position may change: the row count, mode or font
    /// changed (including the header-only card with no rows). The adapter
    /// resizes and re-anchors the window, then repaints.
    Relayout,
    SetClickThrough(bool),
    SetAnim(AnimRate),
    UpdateTray,
    SaveConfig,
    OpenConfig,
    ShowFontDialog,
    ShowPopup(Option<Popup>),
    /// Abandon a press or manual drag in progress (the card is going
    /// away under it): drop it and release the mouse capture.
    CancelDrag,
    /// Write a snapshot request for `volumes` and start the helper, off
    /// the UI thread; the result comes back as [`Input::HelperResult`].
    RequestSnapshot {
        volumes: Vec<VolumeId>,
        reason: Reason,
    },
    /// Launch the investigate window for `volume`; `from_warning` (unix
    /// seconds of its latest crossing) when the volume is at risk: the
    /// window shows the newest snapshot taken at or after it.
    OpenInvestigate {
        volume: VolumeId,
        from_warning: Option<u64>,
    },
    Quit,
}

/// Tray icon state.
#[derive(Clone, Debug, PartialEq)]
pub struct TrayState {
    pub dot: Dot,
    /// Every at-risk volume is snoozed ("Zz" mark).
    pub all_snoozed: bool,
    pub tooltip: String,
}

/// The pure app controller.
pub struct Controller {
    cfg: Config,
    writable: bool,
    vols: Volumes,
    /// Connected volumes (id, Volumes ▸ label) from the latest scan.
    connected: Vec<(VolumeId, String)>,
    vis: Visibility,
    popup: Option<Popup>,
    /// A tray click / relaunch shows the card expanded whatever the
    /// configured mode, until the chevron is used or the card hides.
    force_expanded: bool,
    last_rescan: u64,
    // Last state reported to the adapter, for change detection.
    last_view: SurfaceView,
    last_alpha: u8,
    last_click_through: bool,
    last_tray: TrayState,
    last_anim: AnimRate,
    quiet: Quiet,
    snap: SnapshotScheduler,
    /// Volumes whose warning crossing this input wants a snapshot of.
    snap_crossed: Vec<VolumeId>,
    helper_status: Option<HelperStatus>,
    /// NTFS volumes per the trigger worker's survey (`None` until it
    /// arrives).
    ntfs: Option<Vec<VolumeId>>,
    /// Per volume, when it last crossed a warning level (unix ms).
    crossed_at: std::collections::HashMap<VolumeId, u64>,
}

impl Controller {
    /// A controller with no volumes yet; emits nothing. The adapter sends
    /// `Input::VolumesScanned` first.
    pub fn new(cfg: Config, writable: bool, now: u64) -> Self {
        let mut c = Controller {
            cfg,
            writable,
            vols: Volumes::default(),
            connected: Vec::new(),
            vis: Visibility::new(),
            popup: None,
            force_expanded: false,
            last_rescan: now,
            last_view: SurfaceView {
                title: String::new(),
                dot: Dot::Muted,
                snooze_all_active: false,
                pinned: false,
                rows: Vec::new(),
                halo: false,
                mode: Mode::Expanded,
                countdown: None,
            },
            last_alpha: 0,
            last_click_through: true,
            last_tray: TrayState {
                dot: Dot::Muted,
                all_snoozed: false,
                tooltip: String::new(),
            },
            last_anim: AnimRate::Off,
            quiet: Quiet::default(),
            snap: SnapshotScheduler::new(now),
            snap_crossed: Vec::new(),
            helper_status: None,
            ntfs: None,
            crossed_at: std::collections::HashMap::new(),
        };
        c.last_view = c.view(now);
        c.last_alpha = c.alpha(now);
        c.last_click_through = c.vis.click_through();
        c.last_tray = c.tray_state(now);
        c
    }

    /// Applies one input and returns the effects it produces.
    pub fn handle(&mut self, input: Input, now: u64) -> Vec<Effect> {
        let mut fx = Vec::new();
        let (was_quiet, was_silenced) = (self.is_quiet(), self.silenced());
        match input {
            Input::Tick => self.tick(now, &mut fx),
            Input::VolumesScanned {
                selected,
                connected,
            } => {
                self.scanned(selected, connected, now);
            }
            Input::Sample { id, free } => self.sample(&id, free, now),
            Input::Cursor { inside } => self.vis.cursor(inside, now, &self.cfg.timings),
            Input::ButtonDown => self.vis.button_down(now),
            Input::DragEnd => self.vis.drag_end(now, &self.cfg.timings),
            Input::TrayClick => self.tray_click(now),
            Input::Presenting(on) => self.quiet.presenting = on,
            Input::Activity {
                idle_ms,
                battery_saver,
                presenting,
            } => {
                let presenting = presenting || self.quiet.presenting;
                self.activity(idle_ms, battery_saver, presenting, now, &mut fx);
            }
            Input::HelperResult(outcome) => self.helper_result(outcome, now),
            Input::SnapshotSurvey { ntfs, newest } => self.survey(ntfs, &newest, now),
            // A second launch always means "show me": never hides.
            Input::Relaunched => self.show(ShowReason::Tray, now),
            Input::ConfigReloaded(cfg) => {
                self.cfg = cfg;
                self.writable = true;
                self.vols.apply_rules(&self.cfg, now);
                // UpdateTray: colour overrides may have changed the glyph.
                fx.extend([Effect::Rescan, Effect::Relayout, Effect::UpdateTray]);
            }
            Input::Cmd(cmd) => self.command(cmd, now, &mut fx),
        }
        // Presenting ended with a dire entry from it still owed and
        // direBreaksSnooze on: that breaks snooze-all, as it would have live.
        if was_quiet
            && !self.is_quiet()
            && self.cfg.dire_breaks_snooze
            && self.quiet.owes_dire_break(&self.vols, now)
        {
            self.quiet.all = None;
        }
        // Presenting and snooze-all both over (or the option switched
        // off): one catch-up for what still applies.
        if was_silenced
            && !self.silenced()
            && let Some(reason) = self.quiet.catch_up(&mut self.vols, now)
        {
            self.show(reason, now);
        }
        self.flush_crossing_snapshots(&mut fx);
        self.finish(now, &mut fx);
        fx
    }

    /// The card's view model. Tray-forced showings are always expanded.
    pub fn view(&self, now: u64) -> SurfaceView {
        let rows: Vec<RowInput> = self
            .vols
            .iter()
            .map(|v| RowInput {
                id: &v.info.id,
                letter: &v.info.letter,
                label: &v.info.label,
                rule: v.rule,
                alert: &v.alert,
            })
            .collect();
        let mode = self.display_mode();
        let mut view = build_view(&rows, mode, self.cfg.level_gaps, now, &self.cfg.timings);
        view.pinned = self.cfg.pinned;
        if self.quiet.all.is_some() {
            view.snooze_all_active = true;
            view.title = "Snoozed".to_owned();
        }
        // Only while visible: a hidden card must not redraw every second.
        if self.vis.is_visible() {
            view.countdown = self
                .vols
                .next_due()
                .map(|t| format_countdown(t.saturating_sub(now)));
        }
        view
    }

    /// Card window alpha (0–255).
    pub fn alpha(&self, now: u64) -> u8 {
        self.vis
            .alpha(now, &self.cfg.timings, self.cfg.idle_opacity_pct)
    }

    pub fn visibility(&self) -> &Visibility {
        &self.vis
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn popup(&self) -> Option<Popup> {
        self.popup
    }

    /// Connected volumes for the Volumes ▸ menu: id, `"E: SanDisk 64GB"`
    /// label, and whether it is watched right now (live, so a row hidden
    /// since the last scan reads unchecked).
    pub fn connected_volumes(&self) -> Vec<(VolumeId, String, bool)> {
        self.connected
            .iter()
            .map(|(id, label)| (id.clone(), label.clone(), self.vols.contains(id)))
            .collect()
    }

    /// Tray glyph colour, snoozed mark and tooltip: the worst awake at-risk
    /// volume, else "snoozed", else the first unreachable one, else healthy.
    pub fn tray_state(&self, now: u64) -> TrayState {
        let at_risk: Vec<_> = self.vols.iter().filter(|v| v.alert.is_at_risk()).collect();
        let worst = at_risk
            .iter()
            .filter(|v| !v.alert.is_snoozed(now))
            .min_by_key(|v| (v.alert.zone, v.alert.free.unwrap_or(u64::MAX)));
        let all_snoozed = (!at_risk.is_empty() && worst.is_none()) || self.quiet.all.is_some();
        let (dot, tooltip) = match worst {
            Some(v) => {
                let name = short_name(&v.info);
                let free = format_free(v.alert.free.unwrap_or(0));
                let dot = if v.alert.zone == Zone::Dire {
                    Dot::DireAccent
                } else {
                    Dot::Warning
                };
                (dot, format!("Drivecap — {name} {free} free"))
            }
            None if all_snoozed => (Dot::Muted, "Drivecap — snoozed".to_owned()),
            None => match self.vols.iter().find(|v| v.alert.zone == Zone::Unreachable) {
                Some(v) => (
                    Dot::Muted,
                    format!("Drivecap — {} unreachable", short_name(&v.info)),
                ),
                None => (Dot::Muted, "Drivecap — all drives healthy".to_owned()),
            },
        };
        let tooltip = if self.is_quiet() {
            format!("{tooltip} · quiet while presenting")
        } else {
            tooltip
        };
        TrayState {
            dot,
            all_snoozed,
            tooltip: self.with_helper_note(tooltip),
        }
    }

    fn tick(&mut self, now: u64, fx: &mut Vec<Effect>) {
        self.quiet.expire_all(now);
        self.poll_due(now, fx);
        let events = self.vols.tick_alerts(&self.cfg.timings, now);
        for (id, ev) in events {
            self.on_event(&id, ev, now);
        }
        self.vis.tick(now, &self.cfg.timings);
        if now.saturating_sub(self.last_rescan) >= RESCAN_INTERVAL_MS {
            // Also stamped here so a slow scan is not re-requested every tick.
            self.last_rescan = now;
            fx.push(Effect::Rescan);
        }
    }

    /// Emits a poll for every due volume (each is provisionally
    /// rescheduled by [`Volumes::take_due`]).
    fn poll_due(&mut self, now: u64, fx: &mut Vec<Effect>) {
        for info in self.vols.take_due(&self.cfg, now) {
            let (id, root) = (info.id, info.root);
            fx.push(match info.kind {
                VolumeKind::Local => Effect::PollLocal { id, root },
                VolumeKind::Network => Effect::PollNetwork { id, root },
            });
        }
    }

    fn scanned(&mut self, selected: Vec<VolumeInfo>, connected: Vec<RawVolume>, now: u64) {
        self.vols.reconcile(selected, &self.cfg, now);
        self.connected = connected
            .into_iter()
            .map(|r| {
                let label = format!("{} {}", r.letter, r.label).trim().to_owned();
                (r.id, label)
            })
            .collect();
        self.last_rescan = now;
        self.snap.set_volumes(self.snapshot_volumes());
    }

    fn sample(&mut self, id: &VolumeId, free: Option<u64>, now: u64) {
        let s = free.map_or(Sample::Unreachable, Sample::Free);
        // Samples for volumes dropped by a rescan are ignored.
        if let Some(ev) = self.vols.observe(id, s, &self.cfg, now) {
            self.on_event(id, ev, now);
        }
    }

    /// Shows the card for volume `id`'s alert unless something silences
    /// it, in this order: presenting (recorded for the catch-up unless the
    /// volume is snoozed); the volume's own snooze (a timed one holds the
    /// alert until it ends; `direBreaksSnooze` lets dire entry wake it);
    /// the snooze-all window (recorded; dire with `direBreaksSnooze` gets
    /// through, and a crossing ends an "until next threshold" window).
    fn on_event(&mut self, id: &VolumeId, ev: AlertEvent, now: u64) {
        // Before any silencing: a snapshot is silent background work.
        self.snapshot_on_event(id, ev, now);
        let snoozed = self.vols.is_snoozed(id, now);
        let dire_breaks = ev == AlertEvent::EnteredDire && self.cfg.dire_breaks_snooze;
        if matches!(ev, AlertEvent::Crossing | AlertEvent::EnteredDire) && !snoozed {
            self.quiet.crossing_ends_next_threshold();
        }
        if self.is_quiet() {
            if !snoozed {
                self.record_missed(id, ev);
            } else if dire_breaks {
                self.quiet.record_dire_break(id);
            }
            return;
        }
        if snoozed {
            if !dire_breaks {
                return;
            }
            self.vols.wake(id, now);
        }
        if self.quiet.all.is_some() {
            if !dire_breaks {
                self.record_missed(id, ev);
                return;
            }
            // The user let dire break their snooze: snooze-all ends too.
            self.quiet.all = None;
        }
        let reason = match ev {
            AlertEvent::Crossing | AlertEvent::EnteredDire => ShowReason::Crossing,
            AlertEvent::Reminder => ShowReason::Reminder,
            AlertEvent::BecameUnreachable => ShowReason::Unreachable,
        };
        self.show(reason, now);
    }

    fn record_missed(&mut self, id: &VolumeId, ev: AlertEvent) {
        if let Some(v) = self.vols.get(id) {
            self.quiet.record(id, &v.alert, ev);
        }
    }

    /// Quiet while presenting is in effect.
    fn is_quiet(&self) -> bool {
        self.quiet.presenting_quiet(self.cfg.quiet_when_presenting)
    }

    /// Presenting or a snooze-all window keeps the card silent.
    fn silenced(&self) -> bool {
        self.quiet.silenced(self.cfg.quiet_when_presenting)
    }

    /// The mode the card is drawn in: forced expanded for a tray /
    /// relaunch showing, else the configured mode.
    fn display_mode(&self) -> Mode {
        if self.force_expanded {
            Mode::Expanded
        } else {
            self.cfg.mode
        }
    }

    fn show(&mut self, reason: ShowReason, now: u64) {
        if reason == ShowReason::Tray {
            self.force_expanded = true;
            self.quiet.shown_on_request = self.is_quiet();
        }
        self.vis.show(reason, now, &self.cfg.timings);
        self.vols.reminders_shown(&self.cfg.timings, now);
    }

    /// Snooze-all: every at-risk volume snoozes with `choice`, the window
    /// opens (muting every other alert too), and the card goes away.
    fn snooze_all(&mut self, choice: SnoozeChoice, now: u64) {
        self.vols.snooze_all(choice, now);
        let any_at_risk = self.vols.iter().any(|v| v.alert.is_at_risk());
        self.quiet.start_all(choice, any_at_risk, now);
        self.hide_after_snooze(now);
    }

    /// Snoozing everything dismisses the card at once: re-pin first (the
    /// snooze released any dire pin, and `hide` is a no-op while pinned),
    /// then start the fade-out.
    fn hide_after_snooze(&mut self, now: u64) {
        let pinned = self.vols.any_awake_dire(now);
        self.vis.set_pinned(pinned, now, &self.cfg.timings);
        self.vis.hide(now);
    }

    /// Tray left-click: hide a showing card, else force-show it. A pinned
    /// card is never hidden, so it is force-shown instead.
    fn tray_click(&mut self, now: u64) {
        let showing = self.vis.is_visible() && self.vis.phase() != Phase::FadingOut;
        if showing && !self.cfg.pinned {
            self.vis.hide(now);
        } else {
            self.show(ShowReason::Tray, now);
        }
    }

    fn command(&mut self, cmd: Command, now: u64, fx: &mut Vec<Effect>) {
        match cmd {
            Command::SnoozeRow(i) => {
                if let Some(id) = self.row_id(i, now) {
                    self.vols.toggle_snooze(&id, self.cfg.snooze, now);
                }
            }
            // Header Zz: wake everything if snoozed-all is showing, else
            // snooze every at-risk volume and open the snooze-all window.
            Command::SnoozeAll if self.view(now).snooze_all_active => {
                self.vols.wake_all(now);
                self.quiet.all = None;
            }
            Command::SnoozeAll => self.snooze_all(self.cfg.snooze, now),
            Command::TogglePin => {
                self.cfg.pinned = !self.cfg.pinned;
                fx.extend([Effect::SaveConfig, Effect::Redraw]);
            }
            Command::CheckNow => {
                self.vols.check_all_now(now);
                self.poll_due(now, fx);
            }
            Command::SnoozeWith(SnoozeTarget::All, choice) => self.snooze_all(choice, now),
            Command::SnoozeWith(SnoozeTarget::Volume(id), choice) => {
                self.vols.snooze(&id, choice, now);
            }
            Command::ToggleMode => {
                // Toggle what the user sees: a forced-expanded card
                // minimizes on the first press.
                self.cfg.mode = match self.display_mode() {
                    Mode::Expanded => Mode::Minimized,
                    Mode::Minimized => Mode::Expanded,
                };
                self.force_expanded = false;
                fx.extend([Effect::SaveConfig, Effect::Relayout]);
            }
            Command::SetSnoozeChoice(choice) => {
                self.cfg.snooze = choice;
                fx.extend([Effect::SaveConfig, Effect::Redraw]);
            }
            Command::ToggleVolume { id, label } => {
                let watched = self.vols.contains(&id);
                self.cfg.set_enabled(&id, &label, !watched);
                fx.extend([Effect::SaveConfig, Effect::Rescan]);
            }
            Command::HideRow(i) => {
                if let Some(id) = self.row_id(i, now) {
                    let label = self.entry_label(&id);
                    self.cfg.set_enabled(&id, &label, false);
                    self.vols.remove(&id);
                    fx.extend([Effect::SaveConfig, Effect::Relayout]);
                }
            }
            Command::ChangeFont => fx.push(Effect::ShowFontDialog),
            Command::FontChosen(spec) => {
                self.cfg.font = Some(spec);
                fx.extend([Effect::SaveConfig, Effect::Relayout]);
            }
            Command::EditConfig => fx.push(Effect::OpenConfig),
            Command::Investigate(target) => self.investigate(target, fx),
            Command::InvestigateRow(i) => {
                if let Some(id) = self.row_id(i, now) {
                    self.investigate(Some(id), fx);
                }
            }
            Command::Quit => fx.push(Effect::Quit),
            popup_cmd => self.popup_command(popup_cmd, now, fx),
        }
    }

    fn popup_command(&mut self, cmd: Command, now: u64, fx: &mut Vec<Effect>) {
        let t = &self.cfg.timings;
        match cmd {
            Command::OpenOpacityPopup => {
                self.popup = Some(Popup::Opacity);
                self.vis
                    .set_preview_opacity(Some(self.cfg.idle_opacity_pct), now, t);
                fx.push(Effect::ShowPopup(self.popup));
            }
            Command::OpenSettingsPopup => {
                self.popup = Some(Popup::Settings);
                self.vis.set_preview_opacity(None, now, t);
                fx.push(Effect::ShowPopup(self.popup));
            }
            Command::SetOpacityPreview(v) => {
                self.vis.set_preview_opacity(Some(opacity_pct(v)), now, t);
            }
            Command::CommitOpacity(v) => {
                self.cfg.idle_opacity_pct = opacity_pct(v);
                self.close_popup(now, fx);
                fx.push(Effect::SaveConfig);
            }
            Command::ClosePopups => self.close_popup(now, fx),
            _ => {}
        }
    }

    fn close_popup(&mut self, now: u64, fx: &mut Vec<Effect>) {
        self.popup = None;
        self.vis.set_preview_opacity(None, now, &self.cfg.timings);
        fx.push(Effect::ShowPopup(None));
    }

    /// Id of the `i`th row of the current view.
    fn row_id(&self, i: usize, now: u64) -> Option<VolumeId> {
        self.view(now).rows.get(i).map(|r| r.id.clone())
    }

    /// Human label for a config entry: the Volumes ▸ label, else letter + label.
    fn entry_label(&self, id: &VolumeId) -> String {
        if let Some((_, label)) = self.connected.iter().find(|(c, _)| c == id) {
            return label.clone();
        }
        self.vols
            .get(id)
            .map(|v| {
                format!("{} {}", v.info.letter, v.info.label)
                    .trim()
                    .to_owned()
            })
            .unwrap_or_default()
    }

    /// Brings the card's visibility in line with the new state, then
    /// reports what changed.
    fn finish(&mut self, now: u64, fx: &mut Vec<Effect>) {
        self.apply_visibility_rules(now, fx);
        self.report_changes(now, fx);
    }

    /// The standing visibility rules, re-applied after every input: the
    /// header pin and the dire pin (neither while presenting; the dire pin
    /// not during snooze-all either), quiet while presenting fading the
    /// card (and ending a drag or popup with it), and the end of a tray
    /// showing's forced expansion.
    fn apply_visibility_rules(&mut self, now: u64, fx: &mut Vec<Effect>) {
        if !self.vis.is_visible() {
            // The forced-expanded showing is over; the next one forces again.
            self.force_expanded = false;
        }
        // Quiet while presenting: no pins, and the card fades out unless
        // the user asked for it (tray click / relaunch) this showing.
        let (quiet, silenced) = (self.is_quiet(), self.silenced());
        if !quiet || !self.vis.is_visible() {
            self.quiet.shown_on_request = false;
        }
        let t = &self.cfg.timings;
        self.vis.set_user_pinned(self.cfg.pinned && !quiet, now, t);
        let pinned = self.vols.any_awake_dire(now);
        self.vis.set_pinned(pinned && !silenced, now, t);
        let showing = self.vis.is_visible() && self.vis.phase() != Phase::FadingOut;
        if quiet && !self.quiet.shown_on_request && showing {
            // Nothing may outlive the card: a press / drag or a popup.
            if self.vis.pressed() {
                fx.push(Effect::CancelDrag);
            }
            if self.popup.is_some() {
                self.close_popup(now, fx);
            }
            self.vis.hide(now);
        }
        // A pinned card never hides, so a tray showing's forced expansion
        // ends once it is back at rest (hold over, cursor gone, linger over).
        // A cursor still arriving (not yet rested) also keeps it, so the
        // rows being aimed at never vanish under it.
        if self.force_expanded
            && self.vis.user_pinned()
            && self.vis.at_rest()
            && !self.vis.cursor_on_card()
        {
            self.force_expanded = false;
        }
    }

    /// Emits only what changed since the last report: relayout, redraw,
    /// click-through, tray and animation rate; drops saves while the
    /// config is not writable.
    fn report_changes(&mut self, now: u64, fx: &mut Vec<Effect>) {
        let view = self.view(now);
        let relayout = view.mode != self.last_view.mode
            || view.rows.len() != self.last_view.rows.len()
            || view
                .rows
                .iter()
                .zip(&self.last_view.rows)
                .any(|(a, b)| a.id != b.id);
        if relayout {
            push_once(fx, Effect::Relayout);
        }
        let alpha = self.alpha(now);
        if relayout || view != self.last_view || alpha != self.last_alpha {
            push_once(fx, Effect::Redraw);
        }
        self.last_view = view;
        self.last_alpha = alpha;

        let ct = self.vis.click_through();
        if ct != self.last_click_through {
            self.last_click_through = ct;
            fx.push(Effect::SetClickThrough(ct));
        }
        let tray = self.tray_state(now);
        if tray != self.last_tray {
            self.last_tray = tray;
            fx.push(Effect::UpdateTray);
        }
        let anim = self.anim_rate(now);
        if anim != self.last_anim {
            self.last_anim = anim;
            fx.push(Effect::SetAnim(anim));
        }
        if !self.writable {
            fx.retain(|e| *e != Effect::SaveConfig);
        }
    }

    fn anim_rate(&self, now: u64) -> AnimRate {
        if self.vis.needs_fast_anim(now, &self.cfg.timings) {
            AnimRate::Fast16
        } else if self.last_view.halo {
            AnimRate::Halo33
        } else if self.popup.is_none()
            && self.vis.user_pinned()
            && self.vis.at_rest()
            && !self.vis.cursor_on_card()
        {
            AnimRate::Rest100
        } else if self.vis.is_visible() || self.popup.is_some() {
            AnimRate::Slow50
        } else {
            AnimRate::Off
        }
    }
}

/// Tray/tooltip name: the drive letter, or the label for mounts and shares.
fn short_name(info: &VolumeInfo) -> &str {
    if info.letter.is_empty() {
        &info.label
    } else {
        &info.letter
    }
}

/// Idle opacity as stored: rounded to a multiple of 5, clamped 20–100.
fn opacity_pct(v: u8) -> u8 {
    let rounded = (u16::from(v) + 2) / 5 * 5;
    rounded.clamp(20, 100) as u8
}

fn push_once(fx: &mut Vec<Effect>, e: Effect) {
    if !fx.contains(&e) {
        fx.push(e);
    }
}

#[cfg(test)]
mod tests;
