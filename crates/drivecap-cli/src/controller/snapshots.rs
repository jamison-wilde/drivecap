//! The controller's snapshot side (spec §5.2, §5.5): which volumes get
//! snapshots and when, helper results, and the investigate entry point.
//!
//! Only local, fixed (non-removable) watched volumes are requested; the
//! adapter further keeps only those the helper accepts (NTFS, not USB).
//! Snapshot triggers are silent background work, so quiet while
//! presenting and snooze-all never suppress them; but a daily snapshot
//! does not start while the user is presenting (not a quiet moment).

use super::{Controller, Effect};
use crate::alerts::AlertEvent;
use crate::config::VolumeId;
use crate::snapshot_sched::{HelperOutcome, HelperStatus, LastRun};
use crate::volumes::VolumeKind;
use drivecap_snap::snapshot::Reason;

impl Controller {
    /// The last helper problem worth showing, if any (cleared by the next
    /// successful start).
    pub fn helper_status(&self) -> Option<&HelperStatus> {
        self.helper_status.as_ref()
    }

    /// The watched volumes a snapshot may cover.
    pub(super) fn snapshot_volumes(&self) -> Vec<VolumeId> {
        self.vols
            .iter()
            .filter(|v| v.info.kind == VolumeKind::Local && !v.info.removable)
            .map(|v| v.info.id.clone())
            .collect()
    }

    /// A warning-level crossing (or dire entry) queues that volume's
    /// warning snapshot, whatever silences the card.
    pub(super) fn snapshot_on_event(&mut self, id: &VolumeId, ev: AlertEvent, now: u64) {
        let crossing = matches!(ev, AlertEvent::Crossing | AlertEvent::EnteredDire);
        if crossing
            && self.snapshot_volumes().contains(id)
            && !self.snap_crossed.contains(id)
            && self.snap.on_crossing(id, now)
        {
            self.snap_crossed.push(id.clone());
        }
    }

    /// One request for every crossing this input produced.
    pub(super) fn flush_crossing_snapshots(&mut self, fx: &mut Vec<Effect>) {
        if !self.snap_crossed.is_empty() {
            fx.push(Effect::RequestSnapshot {
                volumes: std::mem::take(&mut self.snap_crossed),
                reason: Reason::Warning,
            });
        }
    }

    /// Quiet-moment check for the daily snapshot; presenting is never one.
    pub(super) fn activity(
        &mut self,
        idle_ms: u64,
        battery_saver: bool,
        presenting: bool,
        now: u64,
        fx: &mut Vec<Effect>,
    ) {
        if presenting {
            return;
        }
        if let Some(volumes) = self.snap.on_tick(now, idle_ms, battery_saver) {
            fx.push(Effect::RequestSnapshot {
                volumes,
                reason: Reason::Daily,
            });
        }
    }

    /// Records how a trigger went; failures are logged at most once an
    /// hour.
    pub(super) fn helper_result(&mut self, outcome: HelperOutcome, now: u64) {
        let (status, problem) = match outcome {
            HelperOutcome::Started { last_run } => match last_run {
                LastRun::Ok => (None, None),
                LastRun::InstanceBusy => {
                    log::debug!("snapshot: the previous helper run found another instance");
                    (None, None)
                }
                LastRun::StoreInsecure => {
                    let s = HelperStatus::StoreInsecure;
                    let msg = s.message();
                    (Some(s), Some(msg))
                }
                LastRun::Other(code) => (
                    None,
                    Some(format!("previous helper run exited {:#010x}", code as u32)),
                ),
            },
            HelperOutcome::Unavailable(why) => {
                let s = HelperStatus::Unavailable(why);
                let msg = s.message();
                (Some(s), Some(msg))
            }
            HelperOutcome::Failed(e) => (self.helper_status.clone(), Some(e)),
        };
        self.helper_status = status;
        if let Some(msg) = problem
            && self.snap.on_failure(now)
        {
            log::warn!("snapshot: {msg} (logged at most once an hour)");
        }
    }

    /// "Where did the space go?": the named volume if still watched, else
    /// (`None`) the worst one; `from_warning` when it is at risk.
    pub(super) fn investigate(&self, target: Option<VolumeId>, fx: &mut Vec<Effect>) {
        let vol = match &target {
            Some(id) => self.vols.get(id),
            None => self.vols.iter().min_by_key(|v| {
                let rank = v.alert.zone.severity_rank();
                (rank, v.alert.free.unwrap_or(u64::MAX))
            }),
        };
        if let Some(v) = vol {
            fx.push(Effect::OpenInvestigate {
                volume: v.info.id.clone(),
                from_warning: v.alert.is_at_risk(),
            });
        }
    }
}
