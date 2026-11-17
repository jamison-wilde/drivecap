//! When the card stays quiet, and what it owes afterwards. Two sources:
//!
//! - **Presenting:** the presence bit the adapter feeds, honoured while
//!   `quietWhenPresenting` is on.
//! - **Snooze-all:** the window Zz (or Snooze ▸ all) opens — until its
//!   time runs out, or for "until next threshold" until any volume's next
//!   crossing — or until the user wakes all.
//!
//! Alerts suppressed by either are recorded; when the card stops being
//! silenced, [`Quiet::catch_up`] owes at most one show, for alerts that
//! still apply. Pure; the [`Controller`](super::Controller) decides when.

use crate::alerts::{AlertEvent, Held, VolumeAlert, Zone};
use crate::config::{SnoozeChoice, VolumeId};
use crate::polling::Volumes;
use crate::visibility::ShowReason;

/// The snooze-all window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AllWindow {
    /// Timed: ends at this unix ms.
    Until(u64),
    /// Ends at any volume's next crossing or dire entry.
    NextThreshold,
}

/// One suppressed alert, as it is replayed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Missed {
    Held(Held),
    Reminder,
    Unreachable,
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

    /// Opens the snooze-all window for `choice` at `now`.
    pub(super) fn start_all(&mut self, choice: SnoozeChoice, now: u64) {
        self.all = Some(match choice.duration_ms() {
            Some(d) => AllWindow::Until(now.saturating_add(d)),
            None => AllWindow::NextThreshold,
        });
    }

    /// Closes a timed snooze-all window whose time ran out.
    pub(super) fn expire_all(&mut self, now: u64) {
        if let Some(AllWindow::Until(t)) = self.all
            && now >= t
        {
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
        let entry = (id.clone(), missed);
        if !self.missed.contains(&entry) {
            self.missed.push(entry);
        }
    }

    /// The single show owed once the card is no longer silenced. With
    /// `dire_breaks` on, a dire volume under a manual snooze is woken and
    /// counts. Otherwise snoozed volumes are skipped; a crossing or dire
    /// entry counts while it [still applies](VolumeAlert::still_applies)
    /// (shown as a crossing), a reminder while the volume is still in
    /// warning, an unreachable drop while it is still unreachable.
    /// Clears the record either way.
    pub(super) fn catch_up(
        &mut self,
        vols: &mut Volumes,
        dire_breaks: bool,
        now: u64,
    ) -> Option<ShowReason> {
        let mut reason = None;
        if dire_breaks && vols.wake_snoozed_dire(now) {
            reason = Some(ShowReason::Crossing);
        }
        for (id, missed) in std::mem::take(&mut self.missed) {
            let Some(v) = vols.get(&id).filter(|v| !v.alert.is_snoozed(now)) else {
                continue;
            };
            let a = &v.alert;
            let owed = match missed {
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
