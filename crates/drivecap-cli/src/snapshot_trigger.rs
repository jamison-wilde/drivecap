//! Asking the elevated helper for a snapshot, off the UI thread (Win32
//! adapter for [`crate::controller::Effect::RequestSnapshot`]).
//!
//! [`SnapshotTrigger`] owns one worker thread. Per attempt it keeps only
//! the volumes the helper itself accepts ([`crate::helper::ntfs_volumes`]:
//! NTFS on a fixed, non-USB disk), writes one request file into
//! `requests\` ([`write_request_file`]), and starts the task
//! ([`HelperLauncher::run_snapshot`], one blocking COM session; the worker
//! joins the MTA for it). Results come back over a channel and `notify`
//! wakes the UI thread, which drains them with [`SnapshotTrigger::drain`]
//! (also on every tick, in case a wake-up post was lost).
//!
//! **Busy helper.** The task is `IgnoreNew`: a `Run` while an instance
//! runs would be dropped silently. `run_snapshot` reports that instead,
//! and [`RetryState`] keeps the trigger pending: it re-tries the start at
//! most every [`RETRY_INTERVAL_MS`] (from [`SnapshotTrigger::tick`]) until
//! a run is accepted, and jobs that arrive meanwhile are merged
//! ([`merge_jobs`]) into one request file written with the next try.
//!
//! **Survey.** At start (and on [`SnapshotTrigger::survey`]) the worker
//! lists the NTFS volumes and each one's newest stored snapshot of any
//! reason (file names only, no file opened) for the controller's
//! eligibility and daily schedule ([`TriggerEvent::Survey`]). It always
//! reports, even when the enumeration or the listing panics.

use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};

use drivecap_snap::snapshot::{Reason, SnapMeta};

use crate::config::VolumeId;
use crate::error::DrivecapError;
use crate::helper_task::{HelperLauncher, RunStart};
use crate::snapshot_requests::{reason_rank, write_request_file};
use crate::snapshot_sched::{HelperOutcome, classify_last_result};

/// A busy helper is re-tried at most this often.
pub const RETRY_INTERVAL_MS: u64 = 30_000;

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
/// A volume's stored snapshots (production: `FsStore::list`; empty when
/// the store cannot be listed).
pub type ListSnapshots = Box<dyn Fn(&VolumeId) -> Vec<SnapMeta> + Send>;

/// What the UI thread gets back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TriggerEvent {
    /// How a trigger went.
    Outcome(HelperOutcome),
    /// The snapshottable volumes (`None`: the enumeration failed) and each
    /// one's newest stored snapshot of any reason (unix ms; volumes with
    /// none, or an unreadable store, are left out).
    Survey {
        ntfs: Option<Vec<VolumeId>>,
        newest: Vec<(VolumeId, u64)>,
    },
}

/// Work for the worker thread.
enum Work {
    /// Write `job` (if any) and start the helper. `retry`: start it even
    /// when nothing new is written (an earlier file is waiting).
    Attempt {
        job: Option<TriggerJob>,
        retry: bool,
    },
    Survey,
}

/// A worker report.
#[derive(Debug, PartialEq, Eq)]
enum Report {
    Event(TriggerEvent),
    /// An instance was running; nothing was started.
    Busy,
}

/// `b` merged into `a`: the union of their volumes (first-seen order),
/// the stronger reason ([`reason_rank`]), the later time.
pub fn merge_jobs(a: TriggerJob, b: TriggerJob) -> TriggerJob {
    let mut volumes = a.volumes;
    for v in b.volumes {
        if !volumes.iter().any(|w| w.0.eq_ignore_ascii_case(&v.0)) {
            volumes.push(v);
        }
    }
    let reason = if reason_rank(b.reason) > reason_rank(a.reason) {
        b.reason
    } else {
        a.reason
    };
    TriggerJob {
        volumes,
        reason,
        unix_ms: a.unix_ms.max(b.unix_ms),
    }
}

/// An attempt to send: the job to write (if any), and whether it is a
/// retry of a busy start.
pub type Attempt = (Option<TriggerJob>, bool);

/// The busy-helper bookkeeping (pure).
#[derive(Debug, Default)]
pub struct RetryState {
    pending: Option<Pending>,
}

#[derive(Debug)]
struct Pending {
    /// Jobs merged while busy, written with the next try.
    held: Option<TriggerJob>,
    last_try: u64,
}

impl RetryState {
    /// A new job: send it now, or (while pending) hold it for the retry.
    pub fn on_request(&mut self, job: TriggerJob) -> Option<Attempt> {
        match self.pending.as_mut() {
            Some(p) => {
                p.held = Some(match p.held.take() {
                    Some(h) => merge_jobs(h, job),
                    None => job,
                });
                None
            }
            None => Some((Some(job), false)),
        }
    }

    /// The helper was running: pending from `now`.
    pub fn on_busy(&mut self, now: u64) {
        match self.pending.as_mut() {
            Some(p) => p.last_try = now,
            None => {
                self.pending = Some(Pending {
                    held: None,
                    last_try: now,
                })
            }
        }
    }

    /// An attempt ended (started, or failed for good): no longer pending.
    /// Jobs held meanwhile go out now after a start, and are dropped
    /// after a failure (the next trigger tries again).
    pub fn on_done(&mut self, started: bool) -> Option<Attempt> {
        let held = self.pending.take()?.held?;
        started.then_some((Some(held), false))
    }

    /// The periodic check: a retry when pending and due.
    pub fn on_tick(&mut self, now: u64) -> Option<Attempt> {
        let p = self.pending.as_mut()?;
        if p.last_try > now {
            p.last_try = now;
        }
        if now - p.last_try < RETRY_INTERVAL_MS {
            return None;
        }
        p.last_try = now;
        Some((p.held.take(), true))
    }
}

/// Long-lived trigger worker.
pub struct SnapshotTrigger {
    tx: Sender<Work>,
    rx: Receiver<Report>,
    retry: RetryState,
}

impl SnapshotTrigger {
    /// Starts the worker and queues the first survey; `notify` runs on
    /// the worker after each report (production: post a message to the
    /// card window). Dropping the trigger ends the thread after its
    /// current job.
    pub fn spawn(
        launcher: Box<dyn HelperLauncher>,
        requests_dir: PathBuf,
        known: KnownVolumes,
        list: ListSnapshots,
        notify: Box<dyn Fn() + Send>,
    ) -> Self {
        let (tx, jobs) = mpsc::channel::<Work>();
        let (out, rx) = mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(work) = jobs.recv() {
                let ran = std::panic::catch_unwind(AssertUnwindSafe(|| match work {
                    Work::Attempt { job, retry } => {
                        run_attempt(job, retry, &requests_dir, launcher.as_ref(), &known)
                    }
                    Work::Survey => Some(Report::Event(survey(&known, &list))),
                }));
                let report = match ran {
                    Ok(r) => r,
                    Err(_) => Some(Report::Event(TriggerEvent::Outcome(HelperOutcome::Failed(
                        "trigger worker panicked".into(),
                    )))),
                };
                let Some(report) = report else { continue };
                if out.send(report).is_err() {
                    return;
                }
                notify();
            }
        });
        let t = Self {
            tx,
            rx,
            retry: RetryState::default(),
        };
        t.survey();
        t
    }

    /// Queues a job (held and merged while a busy start is pending).
    pub fn request(&mut self, job: TriggerJob) {
        if let Some(a) = self.retry.on_request(job) {
            self.send_attempt(a);
        }
    }

    /// Re-surveys the volumes and the store (after a rescan).
    pub fn survey(&self) {
        self.send(Work::Survey);
    }

    /// Re-tries a busy start when due.
    pub fn tick(&mut self, now: u64) {
        if let Some(a) = self.retry.on_tick(now) {
            self.send_attempt(a);
        }
    }

    /// Every event reported since the last drain; busy reports are kept
    /// here as the pending retry.
    pub fn drain(&mut self, now: u64) -> Vec<TriggerEvent> {
        let reports: Vec<Report> = self.rx.try_iter().collect();
        let mut events = Vec::new();
        for r in reports {
            match r {
                Report::Busy => {
                    log::info!("snapshot: the helper is running; will retry");
                    self.retry.on_busy(now);
                }
                Report::Event(e) => {
                    if let TriggerEvent::Outcome(o) = &e {
                        let started = matches!(o, HelperOutcome::Started { .. });
                        if let Some(a) = self.retry.on_done(started) {
                            self.send_attempt(a);
                        }
                    }
                    events.push(e);
                }
            }
        }
        events
    }

    fn send_attempt(&self, (job, retry): Attempt) {
        self.send(Work::Attempt { job, retry });
    }

    fn send(&self, work: Work) {
        if self.tx.send(work).is_err() {
            log::error!("snapshot: trigger worker is gone; request dropped");
        }
    }
}

/// The NTFS volumes and each one's newest stored snapshot of any reason
/// (unix ms). Always reports, so the daily can run whatever fails: an
/// enumeration that panics gives `ntfs: None` (the controller keeps what
/// it had), a listing that panics or fails gives no stamps.
fn survey(
    known: &dyn Fn() -> Vec<VolumeId>,
    list: &dyn Fn(&VolumeId) -> Vec<SnapMeta>,
) -> TriggerEvent {
    let ntfs = std::panic::catch_unwind(AssertUnwindSafe(known)).ok();
    if ntfs.is_none() {
        log::error!("snapshot: volume enumeration panicked");
    }
    let newest = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let vols = ntfs.as_deref().unwrap_or_default();
        vols.iter()
            .filter_map(|v| {
                let t = list(v).iter().map(|m| m.taken_unix).max()?;
                Some((
                    v.clone(),
                    u64::try_from(t).unwrap_or(0).saturating_mul(1000),
                ))
            })
            .collect()
    }))
    .unwrap_or_else(|_| {
        log::error!("snapshot: store listing panicked");
        Vec::new()
    });
    TriggerEvent::Survey { ntfs, newest }
}

/// One attempt, synchronously. `None` when there is nothing to ask: no
/// requested volume is one the helper accepts, and this is not a retry.
fn run_attempt(
    job: Option<TriggerJob>,
    retry: bool,
    requests_dir: &Path,
    launcher: &dyn HelperLauncher,
    known: &dyn Fn() -> Vec<VolumeId>,
) -> Option<Report> {
    let outcome = |o| Some(Report::Event(TriggerEvent::Outcome(o)));
    let wrote = match job {
        Some(job) => match write_job(job, requests_dir, &known()) {
            Ok(wrote) => wrote,
            Err(o) => return outcome(o),
        },
        None => false,
    };
    if !wrote && !retry {
        return None;
    }
    match launcher.run_snapshot() {
        Ok(RunStart::AlreadyRunning) => Some(Report::Busy),
        Ok(RunStart::Started { last_result }) => outcome(HelperOutcome::Started {
            last_run: classify_last_result(last_result),
        }),
        Err(e) => outcome(launch_failure(e)),
    }
}

/// Writes `job`'s snapshottable volumes as one request file: `Ok(false)`
/// when none of them is one the helper accepts.
fn write_job(
    job: TriggerJob,
    requests_dir: &Path,
    known: &[VolumeId],
) -> Result<bool, HelperOutcome> {
    let volumes: Vec<VolumeId> = job
        .volumes
        .iter()
        .filter_map(|v| known.iter().find(|k| k.0.eq_ignore_ascii_case(&v.0)))
        .cloned()
        .collect();
    let reason = job.reason.as_str();
    if volumes.is_empty() {
        log::debug!("snapshot: {reason}: no requested volume is snapshottable");
        return Ok(false);
    }
    match write_request_file(requests_dir, &volumes, job.reason, job.unix_ms) {
        Ok(path) => {
            log::info!(
                "snapshot: {reason} request for {} volume(s): {}",
                volumes.len(),
                path.display()
            );
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(HelperOutcome::Unavailable(
            format!("no {} folder", requests_dir.display()),
        )),
        Err(e) => Err(HelperOutcome::Failed(format!(
            "cannot write a request: {e}"
        ))),
    }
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
    use crate::helper_task::SCHED_S_TASK_RUNNING;
    use crate::helper_task::test_mocks::MockLauncher;
    use crate::snapshot_requests::validate_request;
    use crate::snapshot_sched::LastRun;
    use std::sync::Arc;
    use std::time::Duration;

    const C: &str = r"\\?\Volume{c}\";
    const D: &str = r"\\?\Volume{d}\";
    const NAS: &str = r"\\nas\builds";

    fn vol(s: &str) -> VolumeId {
        VolumeId(s.into())
    }

    fn job_of(vols: &[&str], reason: Reason, unix_ms: u64) -> TriggerJob {
        TriggerJob {
            volumes: vols.iter().map(|v| vol(v)).collect(),
            reason,
            unix_ms,
        }
    }

    fn job(vols: &[&str]) -> TriggerJob {
        job_of(vols, Reason::Warning, 42)
    }

    fn only_c() -> Vec<VolumeId> {
        vec![vol(C)]
    }

    fn attempt(j: TriggerJob, dir: &Path, m: &MockLauncher) -> Option<Report> {
        run_attempt(Some(j), false, dir, m, &only_c)
    }

    fn outcome(o: HelperOutcome) -> Option<Report> {
        Some(Report::Event(TriggerEvent::Outcome(o)))
    }

    #[test]
    fn writes_the_request_then_starts_the_task() {
        let dir = tempfile::tempdir().unwrap();
        let m = MockLauncher::new();
        m.set_last_result(0x4443_0001);
        let out = attempt(job(&[NAS, C]), dir.path(), &m);
        assert_eq!(
            out,
            outcome(HelperOutcome::Started {
                last_run: LastRun::StoreInsecure
            })
        );
        assert_eq!(m.calls(), 1);
        let text = std::fs::read_to_string(dir.path().join("42.json")).unwrap();
        let req = validate_request(&text, &only_c()).unwrap();
        assert_eq!(req.volumes, [vol(C)], "only snapshottable volumes");
    }

    #[test]
    fn nothing_snapshottable_asks_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let m = MockLauncher::new();
        assert_eq!(attempt(job(&[NAS]), dir.path(), &m), None);
        assert_eq!(m.calls(), 0);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn missing_task_or_store_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let m = MockLauncher::new();
        m.fail_with(Some("helper task not installed"));
        let out = attempt(job(&[C]), dir.path(), &m);
        assert_eq!(
            out,
            outcome(HelperOutcome::Unavailable(
                "helper task not installed".into()
            ))
        );
        let m = MockLauncher::new();
        let gone = dir.path().join("requests");
        let out = attempt(job(&[C]), &gone, &m);
        assert!(
            matches!(
                out,
                Some(Report::Event(TriggerEvent::Outcome(
                    HelperOutcome::Unavailable(_)
                )))
            ),
            "{out:?}"
        );
        assert_eq!(m.calls(), 0, "no request, no run");
    }

    #[test]
    fn other_launch_errors_are_failures() {
        let dir = tempfile::tempdir().unwrap();
        let m = MockLauncher::new();
        m.fail_with(Some("access denied"));
        let out = attempt(job(&[C]), dir.path(), &m);
        assert!(
            matches!(
                out,
                Some(Report::Event(TriggerEvent::Outcome(HelperOutcome::Failed(
                    _
                ))))
            ),
            "{out:?}"
        );
    }

    #[test]
    fn a_running_helper_is_reported_busy() {
        let dir = tempfile::tempdir().unwrap();
        let m = MockLauncher::new();
        m.set_last_result(SCHED_S_TASK_RUNNING);
        assert_eq!(attempt(job(&[C]), dir.path(), &m), Some(Report::Busy));
        assert!(dir.path().join("42.json").exists(), "the file waits");
        // A retry with nothing new to write still starts the task.
        m.set_last_result(0);
        let out = run_attempt(None, true, dir.path(), &m, &only_c);
        assert_eq!(
            out,
            outcome(HelperOutcome::Started {
                last_run: LastRun::Ok
            })
        );
    }

    #[test]
    fn merged_jobs_union_volumes_and_keep_the_stronger_reason() {
        let a = job_of(&[C], Reason::Daily, 1);
        let b = job_of(&[D, C], Reason::Warning, 5);
        assert_eq!(merge_jobs(a, b), job_of(&[C, D], Reason::Warning, 5));
        let a = job_of(&[C], Reason::Warning, 9);
        let b = job_of(&[C], Reason::Request, 5);
        assert_eq!(merge_jobs(a, b), job_of(&[C], Reason::Warning, 9));
    }

    #[test]
    fn busy_start_is_retried_every_30s_until_accepted() {
        let mut r = RetryState::default();
        let t0 = 1_000_000;
        assert_eq!(r.on_request(job(&[C])), Some((Some(job(&[C])), false)));
        r.on_busy(t0);
        // Pending: a retry falls due 30 s later.
        assert_eq!(r.on_tick(t0 + RETRY_INTERVAL_MS - 1), None);
        assert_eq!(r.on_tick(t0 + RETRY_INTERVAL_MS), Some((None, true)));
        assert_eq!(r.on_tick(t0 + RETRY_INTERVAL_MS + 1), None, "30 s apart");
        r.on_busy(t0 + RETRY_INTERVAL_MS);
        assert_eq!(r.on_done(true), None);
        // No longer pending: no retry ever falls due.
        assert_eq!(r.on_tick(t0 + 10 * RETRY_INTERVAL_MS), None);
    }

    #[test]
    fn jobs_queued_while_busy_merge_into_one_request() {
        let mut r = RetryState::default();
        let t0 = 1_000_000;
        r.on_request(job_of(&[C], Reason::Daily, 1));
        r.on_busy(t0);
        assert_eq!(r.on_request(job_of(&[D], Reason::Request, 2)), None);
        assert_eq!(r.on_request(job_of(&[C], Reason::Warning, 3)), None);
        let merged = job_of(&[D, C], Reason::Warning, 3);
        assert_eq!(
            r.on_tick(t0 + RETRY_INTERVAL_MS),
            Some((Some(merged.clone()), true))
        );
        // Held jobs arriving after the retry went out are sent once a run
        // is accepted, and dropped if the trigger failed for good.
        r.on_request(job(&[C]));
        assert_eq!(r.on_done(true), Some((Some(job(&[C])), false)));
        r.on_busy(t0);
        r.on_request(job(&[C]));
        assert_eq!(r.on_done(false), None);
        assert_eq!(r.on_tick(t0 + 10 * RETRY_INTERVAL_MS), None, "not pending");
        assert_eq!(
            r.on_request(job(&[D])),
            Some((Some(job(&[D])), false)),
            "a new job goes straight out"
        );
    }

    #[test]
    fn survey_finds_each_volumes_newest_snapshot_of_any_reason() {
        let meta = |v: &str, t: i64, reason| SnapMeta {
            volume_id: v.into(),
            taken_unix: t,
            reason,
            bytes: 1,
        };
        let list = |v: &VolumeId| match v.0.as_str() {
            C => vec![meta(C, 100, Reason::Daily), meta(C, 900, Reason::Warning)],
            D => vec![meta(D, 300, Reason::Daily)],
            _ => Vec::new(),
        };
        assert_eq!(
            survey(&|| vec![vol(C), vol(D)], &list),
            TriggerEvent::Survey {
                ntfs: Some(vec![vol(C), vol(D)]),
                newest: vec![(vol(C), 900_000), (vol(D), 300_000)]
            }
        );
        // Unreadable store (lists nothing): no stamps.
        assert_eq!(
            survey(&only_c, &|_: &VolumeId| Vec::new()),
            TriggerEvent::Survey {
                ntfs: Some(only_c()),
                newest: Vec::new()
            }
        );
    }

    #[test]
    fn a_panicking_survey_still_reports_one() {
        let boom = |_: &VolumeId| -> Vec<SnapMeta> { panic!("store listing failed") };
        assert_eq!(
            survey(&only_c, &boom),
            TriggerEvent::Survey {
                ntfs: Some(only_c()),
                newest: Vec::new()
            }
        );
        let no_volumes = || -> Vec<VolumeId> { panic!("enumeration failed") };
        assert_eq!(
            survey(&no_volumes, &|_: &VolumeId| Vec::new()),
            TriggerEvent::Survey {
                ntfs: None,
                newest: Vec::new()
            }
        );
    }

    /// Spawns a trigger with a shared mock; returns it and a wake-up rx.
    fn spawned(m: &Arc<MockLauncher>, dir: &Path) -> (SnapshotTrigger, Receiver<()>) {
        let (ping, pinged) = mpsc::channel();
        let t = SnapshotTrigger::spawn(
            Box::new(Arc::clone(m)),
            dir.to_path_buf(),
            Box::new(only_c),
            Box::new(|_: &VolumeId| Vec::new()),
            Box::new(move || {
                let _ = ping.send(());
            }),
        );
        (t, pinged)
    }

    fn wait(rx: &Receiver<()>) {
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn worker_surveys_then_reports_outcomes() {
        let dir = tempfile::tempdir().unwrap();
        let m = Arc::new(MockLauncher::new());
        let (mut t, pinged) = spawned(&m, dir.path());
        t.request(job(&[C]));
        wait(&pinged);
        wait(&pinged);
        assert_eq!(
            t.drain(0),
            [
                TriggerEvent::Survey {
                    ntfs: Some(only_c()),
                    newest: Vec::new()
                },
                TriggerEvent::Outcome(HelperOutcome::Started {
                    last_run: LastRun::Ok
                })
            ]
        );
    }

    #[test]
    fn worker_retries_a_busy_helper_once_it_is_free() {
        let dir = tempfile::tempdir().unwrap();
        let m = Arc::new(MockLauncher::new());
        m.set_last_result(SCHED_S_TASK_RUNNING);
        let (mut t, pinged) = spawned(&m, dir.path());
        t.request(job(&[C]));
        wait(&pinged);
        wait(&pinged);
        let t0 = 1_000_000;
        let events = t.drain(t0);
        assert_eq!(events.len(), 1, "only the survey: {events:?}");
        t.request(job_of(&[C], Reason::Daily, 43));
        m.set_last_result(0);
        t.tick(t0 + RETRY_INTERVAL_MS);
        wait(&pinged);
        assert_eq!(
            t.drain(t0 + RETRY_INTERVAL_MS),
            [TriggerEvent::Outcome(HelperOutcome::Started {
                last_run: LastRun::Ok
            })]
        );
        assert_eq!(m.calls(), 2, "busy, then accepted");
        // The job held while busy was written by the retry.
        assert!(dir.path().join("43.json").exists());
    }
}
