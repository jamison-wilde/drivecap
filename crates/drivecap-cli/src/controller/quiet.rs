//! When the card stays quiet, and what it owes afterwards. Two sources:
//!
//! - **Presenting:** the presence bit the adapter feeds, honoured while
//!   `quietWhenPresenting` is on.
//! - **Snooze-all:** the window Zz (or Snooze ▸ all) opens — until its
//!   time runs out, or for "until next threshold" until any volume's next
//!   crossing (capped at [`NEXT_THRESHOLD_CAP_MS`] when nothing was at risk
//!   to cross) — or until the user wakes all.
//!
//! Alerts suppressed by either are recorded; when the card stops being
//! silenced, [`Quiet::catch_up`] owes at most one show, for alerts that
//! still apply. Pure; the [`Controller`](super::Controller) decides when.

use crate::alerts::{AlertEvent, Held, VolumeAlert, Zone};
use crate::config::{SnoozeChoice, VolumeId};
use crate::polling::Volumes;
use crate::visibility::ShowReason;

/// A "next threshold" snooze-all opened with nothing at risk ends after
/// this long if no crossing ends it first (it would otherwise never end).
pub(super) const NEXT_THRESHOLD_CAP_MS: u64 = 60 * 60_000;

/// The snooze-all window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AllWindow {
    /// Timed: ends at this unix ms.
    Until(u64),
    /// Ends at any volume's next crossing or dire entry, or at `cap`.
    NextThreshold { cap: Option<u64> },
}

/// One suppressed alert, as it is replayed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Missed {
    Held(Held),
    Reminder,
    Unreachable,
    /// A snoozed volume entered dire while quiet, with `direBreaksSnooze`
    /// on: its snooze breaks once the card may speak.
    DireBreak,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Quiet {
    /// The user is presenting (adapter's presence poll).
    pub(super) presenting: bool,
    /// The card was shown on request (tray click / relaunch) while
    /// presenting, so it is not faded out again until it hides by itself.
    pub(super) shown_on_request: bool,
    /// Open snooze-all window.
    pub(super) all: Option<AllWindow>,
    missed: Vec<(VolumeId, Missed)>,
}

impl Quiet {
    /// Presenting with `quietWhenPresenting` on.
    pub(super) fn presenting_quiet(&self, enabled: bool) -> bool {
        enabled && self.presenting
    }

    /// Anything is silencing the card.
    pub(super) fn silenced(&self, enabled: bool) -> bool {
        self.presenting_quiet(enabled) || self.all.is_some()
    }

    /// Opens the snooze-all window for `choice` at `now`. `any_at_risk`
    /// says whether a crossing can end a "next threshold" window soon.
    pub(super) fn start_all(&mut self, choice: SnoozeChoice, any_at_risk: bool, now: u64) {
        self.all = Some(match choice.duration_ms() {
            Some(d) => AllWindow::Until(now.saturating_add(d)),
            None => AllWindow::NextThreshold {
                cap: (!any_at_risk).then(|| now.saturating_add(NEXT_THRESHOLD_CAP_MS)),
            },
        });
    }

    /// Closes a snooze-all window whose time (or cap) ran out.
    pub(super) fn expire_all(&mut self, now: u64) {
        let end = match self.all {
            Some(AllWindow::Until(t)) => Some(t),
            Some(AllWindow::NextThreshold { cap }) => cap,
            None => None,
        };
        if end.is_some_and(|t| now >= t) {
            self.all = None;
        }
    }

    /// A crossing or dire entry from an awake volume ends a "next
    /// threshold" window — whether or not the card may show it now.
    pub(super) fn crossing_ends_next_threshold(&mut self) {
        if matches!(self.all, Some(AllWindow::NextThreshold { .. })) {
            self.all = None;
        }
    }

    /// Records an alert the card did not show. Presenting never records
    /// reminders (the next one comes on its own); snooze-all does.
    pub(super) fn record(&mut self, id: &VolumeId, alert: &VolumeAlert, ev: AlertEvent) {
        let missed = match ev {
            AlertEvent::Reminder => Missed::Reminder,
            AlertEvent::BecameUnreachable => Missed::Unreachable,
            ev => match alert.mark(ev) {
                Some(h) => Missed::Held(h),
                None => return,
            },
        };
        self.push(id, missed);
    }

    /// Records that snoozed volume `id` entered dire while quiet
    /// (`direBreaksSnooze` on): only such a volume is woken by the catch-up,
    /// never one the user snoozed while it was already dire.
    pub(super) fn record_dire_break(&mut self, id: &VolumeId) {
        self.push(id, Missed::DireBreak);
    }

    /// A dire entry recorded while presenting still applies: a snoozed
    /// drive's dire break (still snoozed and dire), or an awake drive's
    /// dire entry (still dire). With `direBreaksSnooze` on this ends a
    /// snooze-all window once presenting ends, as a live dire entry would.
    pub(super) fn owes_dire_break(&self, vols: &Volumes, now: u64) -> bool {
        self.missed.iter().any(|(id, missed)| {
            let Some(a) = vols.get(id).map(|v| &v.alert) else {
                return false;
            };
            match missed {
                Missed::DireBreak => a.is_snoozed(now) && a.zone == Zone::Dire,
                Missed::Held(h @ Held::EnteredDire) => !a.is_snoozed(now) && a.still_applies(*h),
                _ => false,
            }
        })
    }

    fn push(&mut self, id: &VolumeId, missed: Missed) {
        let entry = (id.clone(), missed);
        if !self.missed.contains(&entry) {
            self.missed.push(entry);
        }
    }

    /// The single show owed once the card is no longer silenced. A
    /// recorded dire break wakes its volume if it is still dire and
    /// snoozed. Otherwise snoozed volumes are skipped; a crossing or dire
    /// entry counts while it [still applies](VolumeAlert::still_applies)
    /// (shown as a crossing), a reminder while the volume is still in
    /// warning, an unreachable drop while it is still unreachable.
    /// Clears the record either way.
    pub(super) fn catch_up(&mut self, vols: &mut Volumes, now: u64) -> Option<ShowReason> {
        let mut reason = None;
        for (id, missed) in std::mem::take(&mut self.missed) {
            let Some(v) = vols.get(&id) else {
                continue;
            };
            let (a, snoozed) = (&v.alert, v.alert.is_snoozed(now));
            let owed = match missed {
                Missed::DireBreak if snoozed && a.zone == Zone::Dire => {
                    vols.wake(&id, now);
                    ShowReason::Crossing
                }
                _ if snoozed => continue,
                Missed::Held(h) if a.still_applies(h) => ShowReason::Crossing,
                Missed::Reminder if a.zone == Zone::Warning => ShowReason::Reminder,
                Missed::Unreachable if a.zone == Zone::Unreachable => ShowReason::Unreachable,
                _ => continue,
            };
            reason = Some(match (reason, owed) {
                (Some(ShowReason::Crossing), _) | (_, ShowReason::Crossing) => ShowReason::Crossing,
                (Some(r), _) => r,
                (None, r) => r,
            });
        }
        reason
    }
}
