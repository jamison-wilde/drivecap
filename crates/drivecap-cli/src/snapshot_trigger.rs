//! Asking the elevated helper for a snapshot, off the UI thread (Win32
//! adapter for [`crate::controller::Effect::RequestSnapshot`]).
//!
//! [`SnapshotTrigger`] owns one worker thread. Per job it keeps only the
//! volumes the helper itself accepts ([`crate::helper::ntfs_volumes`]:
//! NTFS on a fixed, non-USB disk), writes one request file into
//! `requests\` ([`write_request_file`]), reads the task's previous result
//! and starts the task ([`HelperLauncher`], blocking COM; the worker joins
//! the MTA per call). The [`HelperOutcome`] comes back over a channel and
//! `notify` wakes the UI thread, which feeds it to the controller as
//! [`crate::controller::Input::HelperResult`].

use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};

use drivecap_snap::snapshot::Reason;

use crate::config::VolumeId;
use crate::error::DrivecapError;
use crate::helper_task::HelperLauncher;
use crate::snapshot_requests::write_request_file;
use crate::snapshot_sched::{HelperOutcome, classify_last_result};

/// One snapshot request for the worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TriggerJob {
    pub volumes: Vec<VolumeId>,
    pub reason: Reason,
    /// Wall-clock time, for the request file's name.
    pub unix_ms: u64,
}

/// The volumes the helper snapshots (production: [`crate::helper::ntfs_volumes`]).
pub type KnownVolumes = Box<dyn Fn() -> Vec<VolumeId> + Send>;

/// Long-lived trigger worker.
pub struct SnapshotTrigger {
    tx: Sender<TriggerJob>,
    rx: Receiver<HelperOutcome>,
}

impl SnapshotTrigger {
    /// Starts the worker; `notify` runs on it after each queued outcome
    /// (production: post a message to the card window). Dropping the
    /// trigger ends the thread after its current job.
    pub fn spawn(
        launcher: Box<dyn HelperLauncher>,
        requests_dir: PathBuf,
        known: KnownVolumes,
        notify: Box<dyn Fn() + Send>,
    ) -> Self {
        let (tx, jobs) = mpsc::channel::<TriggerJob>();
        let (out, rx) = mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(job) = jobs.recv() {
                let ran = std::panic::catch_unwind(AssertUnwindSafe(|| {
                    run_job(job, &requests_dir, launcher.as_ref(), &known())
                }));
                let outcome = match ran {
                    Ok(o) => o,
                    Err(_) => Some(HelperOutcome::Failed("trigger worker panicked".into())),
                };
                let Some(outcome) = outcome else { continue };
                if out.send(outcome).is_err() {
                    return;
                }
                notify();
            }
        });
        Self { tx, rx }
    }

    /// Queues a job; logged and dropped if the worker is gone.
    pub fn request(&self, job: TriggerJob) {
        if self.tx.send(job).is_err() {
            log::error!("snapshot: trigger worker is gone; request dropped");
        }
    }

    /// Every outcome reported since the last drain.
    pub fn drain(&self) -> Vec<HelperOutcome> {
        self.rx.try_iter().collect()
    }
}

/// One job, synchronously: `None` when no requested volume is one the
/// helper accepts (nothing to ask).
pub fn run_job(
    job: TriggerJob,
    requests_dir: &Path,
    launcher: &dyn HelperLauncher,
    known: &[VolumeId],
) -> Option<HelperOutcome> {
    let volumes: Vec<VolumeId> = job
        .volumes
        .iter()
        .filter_map(|v| known.iter().find(|k| k.0.eq_ignore_ascii_case(&v.0)))
        .cloned()
        .collect();
    let reason = job.reason.as_str();
    if volumes.is_empty() {
        log::debug!("snapshot: {reason}: no requested volume is snapshottable");
        return None;
    }
    match write_request_file(requests_dir, &volumes, job.reason, job.unix_ms) {
        Ok(path) => log::info!(
            "snapshot: {reason} request for {} volume(s): {}",
            volumes.len(),
            path.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Some(HelperOutcome::Unavailable(format!(
                "no {} folder",
                requests_dir.display()
            )));
        }
        Err(e) => {
            return Some(HelperOutcome::Failed(format!(
                "cannot write a request: {e}"
            )));
        }
    }
    let last_run = match launcher.last_result() {
        Ok(code) => classify_last_result(code),
        Err(e) => return Some(launch_failure(e)),
    };
    Some(match launcher.run_snapshot() {
        Ok(()) => HelperOutcome::Started { last_run },
        Err(e) => launch_failure(e),
    })
}

/// "Task not installed" is unavailable; anything else a failed start.
fn launch_failure(e: DrivecapError) -> HelperOutcome {
    match e {
        DrivecapError::Config(msg) if msg == "helper task not installed" => {
            HelperOutcome::Unavailable(msg)
        }
        e => HelperOutcome::Failed(format!("cannot start the helper: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::helper_task::test_mocks::MockLauncher;
    use crate::snapshot_requests::validate_request;
    use crate::snapshot_sched::LastRun;

    const C: &str = r"\\?\Volume{c}\";
    const NAS: &str = r"\\nas\builds";

    fn vol(s: &str) -> VolumeId {
        VolumeId(s.into())
    }

    fn job(vols: &[&str]) -> TriggerJob {
        TriggerJob {
            volumes: vols.iter().map(|v| vol(v)).collect(),
            reason: Reason::Warning,
            unix_ms: 42,
        }
    }

    #[test]
    fn writes_the_request_then_starts_the_task() {
        let dir = tempfile::tempdir().unwrap();
        let m = MockLauncher::new();
        m.set_last_result(0x4443_0001);
        let out = run_job(job(&[NAS, C]), dir.path(), &m, &[vol(C)]);
        assert_eq!(
            out,
            Some(HelperOutcome::Started {
                last_run: LastRun::StoreInsecure
            })
        );
        assert_eq!(m.calls(), 1);
        let text = std::fs::read_to_string(dir.path().join("42.json")).unwrap();
        let req = validate_request(&text, &[vol(C)]).unwrap();
        assert_eq!(req.volumes, [vol(C)], "only snapshottable volumes");
    }

    #[test]
    fn nothing_snapshottable_asks_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let m = MockLauncher::new();
        assert_eq!(run_job(job(&[NAS]), dir.path(), &m, &[vol(C)]), None);
        assert_eq!(m.calls(), 0);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn missing_task_or_store_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let m = MockLauncher::new();
        m.fail_with(Some("helper task not installed"));
        let out = run_job(job(&[C]), dir.path(), &m, &[vol(C)]);
        assert_eq!(
            out,
            Some(HelperOutcome::Unavailable(
                "helper task not installed".into()
            ))
        );
        let m = MockLauncher::new();
        let gone = dir.path().join("requests");
        let out = run_job(job(&[C]), &gone, &m, &[vol(C)]);
        assert!(
            matches!(out, Some(HelperOutcome::Unavailable(_))),
            "{out:?}"
        );
        assert_eq!(m.calls(), 0, "no request, no run");
    }

    #[test]
    fn other_launch_errors_are_failures() {
        let dir = tempfile::tempdir().unwrap();
        let m = MockLauncher::new();
        m.fail_with(Some("access denied"));
        let out = run_job(job(&[C]), dir.path(), &m, &[vol(C)]);
        assert!(matches!(out, Some(HelperOutcome::Failed(_))), "{out:?}");
    }

    #[test]
    fn worker_reports_outcomes_and_notifies() {
        let dir = tempfile::tempdir().unwrap();
        let (ping, pinged) = mpsc::channel();
        let t = SnapshotTrigger::spawn(
            Box::new(MockLauncher::new()),
            dir.path().to_path_buf(),
            Box::new(|| vec![vol(C)]),
            Box::new(move || {
                let _ = ping.send(());
            }),
        );
        t.request(job(&[C]));
        pinged
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            t.drain(),
            [HelperOutcome::Started {
                last_run: LastRun::Ok
            }]
        );
    }
}
