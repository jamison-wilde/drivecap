//! Quiet while presenting: the presence bit the adapter feeds, the alerts
//! held back while it is on, and the one catch-up show when it ends.
//! Pure; the [`Controller`](super::Controller) asks [`Quiet::active`] before
//! showing and unpins / hides the card while it is.

use crate::alerts::{AlertEvent, Zone};
use crate::config::VolumeId;
use crate::polling::Volumes;
use crate::visibility::ShowReason;

#[derive(Clone, Debug, Default)]
pub(super) struct Quiet {
    /// The user is presenting (adapter's presence poll).
    pub(super) presenting: bool,
    /// The card was shown on request (tray click / relaunch) while quiet,
    /// so it is not faded out again until it hides by itself.
    pub(super) shown_on_request: bool,
    /// Alerts suppressed while quiet, for the catch-up show.
    missed: Vec<(VolumeId, AlertEvent)>,
}

impl Quiet {
    /// Quiet is in effect: presenting with `quietWhenPresenting` on.
    pub(super) fn active(&self, enabled: bool) -> bool {
        enabled && self.presenting
    }

    /// Notes an alert the card did not show. Reminders are not caught up:
    /// the next one comes on its own schedule.
    pub(super) fn missed(&mut self, id: &VolumeId, ev: AlertEvent) {
        let entry = (id.clone(), ev);
        if ev != AlertEvent::Reminder && !self.missed.contains(&entry) {
            self.missed.push(entry);
        }
    }

    /// The single show owed once quiet ends: a crossing or dire entry that
    /// still applies (as a crossing), else an unreachable drop that still
    /// applies, skipping snoozed volumes and, for unreachable drops, an
    /// active snooze-all. Clears the record either way.
    pub(super) fn catch_up(&mut self, vols: &Volumes, now: u64) -> Option<ShowReason> {
        let mut reason = None;
        for (id, ev) in std::mem::take(&mut self.missed) {
            let Some(v) = vols.get(&id).filter(|v| !v.alert.is_snoozed(now)) else {
                continue;
            };
            let a = &v.alert;
            match ev {
                AlertEvent::Crossing if a.is_at_risk() => return Some(ShowReason::Crossing),
                AlertEvent::EnteredDire if a.zone == Zone::Dire => {
                    return Some(ShowReason::Crossing);
                }
                AlertEvent::BecameUnreachable
                    if a.zone == Zone::Unreachable && !vols.all_at_risk_snoozed(now) =>
                {
                    reason = Some(ShowReason::Unreachable);
                }
                _ => {}
            }
        }
        reason
    }
}
