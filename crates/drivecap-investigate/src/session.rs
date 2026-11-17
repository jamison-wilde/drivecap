//! The worker thread behind the window: opens a volume per the
//! [`crate::viewmodel`] plan, asks the helper for snapshots, watches the
//! store while a refresh runs, and sends the UI what to show. Blocking
//! work (store reads, Task Scheduler COM, free-space queries) happens
//! here, never on the UI thread.
//!
//! The OS sits behind [`Env`] (ADR-0002): [`crate::sys::Win32Env`] in
//! production, a mock in the tests.

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use drivecap_cli::helper_task::RunStart;
use drivecap_snap::snapshot::SnapMeta;
use drivecap_snap::store::SnapStore;

use crate::data::{ViewData, load_view};
use crate::viewmodel::{
    HelperState, Note, Open, POLL_MS, Plan, Poll, RefreshWatch, Screen, plan_open, plan_refresh,
    screen_for, timeout_message,
};

/// A volume the window can show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeChoice {
    /// Its GUID path.
    pub id: String,
    /// Where it is mounted (`C:\`).
    pub mount: String,
}

/// The OS, as the worker sees it.
pub trait Env {
    /// The snapshot store (read only).
    fn store(&self) -> &dyn SnapStore;
    /// The helper's state, from its task's last result.
    fn helper_state(&self) -> HelperState;
    /// Write a request for `volume` and start the helper.
    fn start_helper(&self, volume: &str) -> Result<RunStart, String>;
    /// Start the helper again, without a new request (one is queued).
    fn rerun_helper(&self) -> Result<RunStart, String>;
    /// The volumes the helper snapshots.
    fn supported(&self) -> Vec<VolumeChoice>;
    /// Where an unsupported `volume` is mounted, for its message.
    fn mount_of(&self, volume: &str) -> String;
    /// Free bytes on `volume` now.
    fn live_free(&self, volume: &str) -> Option<u64>;
    /// Wall clock, Unix seconds.
    fn now_unix(&self) -> i64;
    /// The helper's log, named in error states (administrators only).
    fn helper_log(&self) -> String;
}

/// What the UI asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    /// Show `volume`; `from_warning` = the crossing's time.
    Open {
        /// GUID path.
        volume: String,
        /// `--from-warning`.
        from_warning: Option<i64>,
    },
    /// Take a new snapshot of the open volume.
    Refresh,
}

/// What the worker tells the UI.
#[derive(Debug)]
pub enum Msg {
    /// The volume list.
    Volumes(Vec<VolumeChoice>),
    /// The volume now open (canonical id) and its mount.
    Opened(VolumeChoice),
    /// The helper's problem, if any (shown as a banner).
    Helper(Option<String>),
    /// What to show while nothing (new) is loaded.
    Screen(Screen),
    /// A loaded snapshot.
    Loaded(Box<ViewData>),
}

struct Watch {
    watch: RefreshWatch,
    since: Instant,
    fallback: Option<SnapMeta>,
    /// The request was queued behind a helper already running: if that
    /// run ends without this volume's snapshot (it was past its last
    /// re-scan), start the helper once more (review M-4).
    rerun_when_idle: bool,
}

/// Run until `cmds` disconnects, sending results through `out`.
pub fn run(env: &dyn Env, cmds: &Receiver<Cmd>, out: &dyn Fn(Msg)) {
    let volumes = env.supported();
    out(Msg::Volumes(volumes.clone()));
    let mut w = Worker {
        env,
        out,
        volumes,
        open: None,
        watch: None,
    };
    loop {
        let cmd = if w.watch.is_some() {
            match cmds.recv_timeout(Duration::from_millis(POLL_MS)) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match cmds.recv() {
                Ok(c) => Some(c),
                Err(_) => return,
            }
        };
        match cmd {
            Some(Cmd::Open {
                volume,
                from_warning,
            }) => w.open(&volume, from_warning),
            Some(Cmd::Refresh) => w.refresh(),
            None => w.poll(),
        }
    }
}

struct Worker<'a> {
    env: &'a dyn Env,
    out: &'a dyn Fn(Msg),
    volumes: Vec<VolumeChoice>,
    open: Option<VolumeChoice>,
    watch: Option<Watch>,
}

impl Worker<'_> {
    fn open(&mut self, volume: &str, from_warning: Option<i64>) {
        self.watch = None;
        // No volume given: the first supported one (as --help says).
        let volume = match (volume.is_empty(), self.volumes.first()) {
            (true, Some(first)) => first.id.clone(),
            _ => volume.to_string(),
        };
        let volume = volume.as_str();
        let known = self
            .volumes
            .iter()
            .find(|v| v.id.eq_ignore_ascii_case(volume))
            .cloned();
        let choice = known.clone().unwrap_or_else(|| VolumeChoice {
            id: volume.to_string(),
            mount: self.env.mount_of(volume),
        });
        log::info!("investigate: open {} ({})", choice.mount, choice.id);
        (self.out)(Msg::Opened(choice.clone()));
        self.open = Some(choice.clone());
        let helper = self.helper();
        let metas = self.env.store().list(&choice.id);
        let plan = plan_open(
            Open {
                metas: &metas,
                now_unix: self.env.now_unix(),
                from_warning,
                supported: known.is_some(),
            },
            &helper,
        );
        self.execute(plan, &metas);
    }

    fn refresh(&mut self) {
        let Some(open) = self.open.clone() else {
            return;
        };
        if self.watch.is_some() {
            return;
        }
        if !self.volumes.contains(&open) {
            return;
        }
        let helper = self.helper();
        let metas = self.env.store().list(&open.id);
        let plan = plan_refresh(&metas, self.env.now_unix(), &helper);
        self.execute(plan, &metas);
    }

    /// The helper's state, also sent to the UI's banner.
    fn helper(&self) -> HelperState {
        let h = self.env.helper_state();
        (self.out)(Msg::Helper(h.problem()));
        h
    }

    fn execute(&mut self, plan: Plan, metas: &[SnapMeta]) {
        let Some(open) = self.open.clone() else {
            return;
        };
        (self.out)(Msg::Screen(screen_for(&plan, &open.mount)));
        match plan {
            Plan::Show { meta, note } => self.load(&meta, note),
            Plan::Refresh { start, fallback } => {
                let started = if start {
                    match self.env.start_helper(&open.id) {
                        Ok(s) => Some(s),
                        Err(e) => {
                            log::warn!("investigate: refresh of {} failed: {e}", open.mount);
                            self.fail(e, fallback);
                            return;
                        }
                    }
                } else {
                    None
                };
                self.watch = Some(Watch {
                    watch: RefreshWatch::new(metas),
                    since: Instant::now(),
                    fallback,
                    rerun_when_idle: matches!(started, Some(RunStart::AlreadyRunning)),
                });
            }
            Plan::Unsupported | Plan::HelperUnavailable(_) => {}
        }
    }

    fn poll(&mut self) {
        let (Some(open), Some(w)) = (self.open.clone(), self.watch.as_ref()) else {
            return;
        };
        let metas = self.env.store().list(&open.id);
        let elapsed = u64::try_from(w.since.elapsed().as_millis()).unwrap_or(u64::MAX);
        match w.watch.poll(&metas, elapsed) {
            Poll::Waiting => self.rerun_if_idle(&open),
            Poll::Arrived(meta) => {
                self.watch = None;
                log::info!("investigate: new snapshot of {} arrived", open.mount);
                self.load(&meta, None);
            }
            Poll::TimedOut => {
                let fallback = self.watch.take().and_then(|w| w.fallback);
                let helper = self.env.helper_state();
                let message = timeout_message(&helper);
                log::warn!("investigate: refresh of {} failed: {message}", open.mount);
                self.fail(message, fallback);
            }
        }
    }

    /// A request queued behind a running helper: once that run has ended
    /// with no new snapshot, start the helper once more for it.
    fn rerun_if_idle(&mut self, open: &VolumeChoice) {
        let Some(w) = self.watch.as_mut().filter(|w| w.rerun_when_idle) else {
            return;
        };
        if self.env.helper_state() == HelperState::Running {
            return;
        }
        w.rerun_when_idle = false;
        log::info!(
            "investigate: the running helper ended without {}; starting it again",
            open.mount
        );
        if let Err(e) = self.env.rerun_helper() {
            let fallback = self.watch.take().and_then(|w| w.fallback);
            log::warn!("investigate: refresh of {} failed: {e}", open.mount);
            self.fail(e, fallback);
        }
    }

    /// A refresh failed: show the fallback, labelled, or the error.
    fn fail(&mut self, message: String, fallback: Option<SnapMeta>) {
        match fallback {
            Some(meta) => self.load(&meta, Some(Note::RefreshFailed { message })),
            None => (self.out)(Msg::Screen(Screen::Failed {
                message,
                log: self.env.helper_log(),
            })),
        }
    }

    /// Load `meta`; when it cannot be read, the newest older snapshot
    /// that can, labelled [`Note::Unreadable`]; Failed only when none can.
    fn load(&mut self, meta: &SnapMeta, note: Option<Note>) {
        let live = self.env.live_free(&meta.volume_id);
        let now = self.env.now_unix();
        let first_err = match load_view(self.env.store(), meta, live, note, now) {
            Ok(v) => return (self.out)(Msg::Loaded(Box::new(v))),
            Err(e) => e,
        };
        log::warn!(
            "investigate: snapshot {} unreadable: {first_err}",
            meta.taken_unix
        );
        let mut older = self.env.store().list(&meta.volume_id);
        older.retain(|m| m.taken_unix < meta.taken_unix);
        for m in older.iter().rev() {
            let label = Note::Unreadable {
                taken_unix: meta.taken_unix,
            };
            match load_view(self.env.store(), m, live, Some(label), now) {
                Ok(v) => return (self.out)(Msg::Loaded(Box::new(v))),
                Err(e) => log::warn!("investigate: snapshot {} unreadable: {e}", m.taken_unix),
            }
        }
        (self.out)(Msg::Screen(Screen::Failed {
            message: format!("cannot read the snapshot ({first_err})"),
            log: self.env.helper_log(),
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::testdata::{VOL, snap};
    use drivecap_snap::snapshot::{Reason, SnapError};
    use drivecap_snap::store::test_mocks::MemStore;
    use std::cell::RefCell;
    use std::sync::mpsc::channel;

    const NOW: i64 = 1_800_000_000;

    /// A [`MemStore`] whose snapshot taken at `broken` fails to load.
    #[derive(Default)]
    struct FlakyStore {
        inner: MemStore,
        broken: Option<i64>,
    }

    impl SnapStore for FlakyStore {
        fn list(&self, v: &str) -> Vec<SnapMeta> {
            self.inner.list(v)
        }
        fn load(&self, m: &SnapMeta) -> Result<drivecap_snap::snapshot::Snapshot, SnapError> {
            if Some(m.taken_unix) == self.broken {
                return Err(SnapError::UnsupportedVersion(99));
            }
            self.inner.load(m)
        }
        fn save(&self, s: &drivecap_snap::snapshot::Snapshot) -> Result<(), SnapError> {
            self.inner.save(s)
        }
        fn prune(&self, now: i64) -> drivecap_snap::store::PruneOutcome {
            self.inner.prune(now)
        }
    }

    struct MockEnv {
        store: FlakyStore,
        helper: HelperState,
        /// Once set, the helper's state from then on.
        later: RefCell<Option<HelperState>>,
        start: Result<RunStart, String>,
        starts: RefCell<usize>,
        reruns: RefCell<usize>,
    }

    impl MockEnv {
        fn new() -> Self {
            MockEnv {
                store: FlakyStore::default(),
                helper: HelperState::Ready,
                later: RefCell::new(None),
                start: Ok(RunStart::Started { last_result: 0 }),
                starts: RefCell::new(0),
                reruns: RefCell::new(0),
            }
        }
    }

    impl Env for MockEnv {
        fn store(&self) -> &dyn SnapStore {
            &self.store
        }
        fn helper_state(&self) -> HelperState {
            self.later
                .borrow()
                .clone()
                .unwrap_or_else(|| self.helper.clone())
        }
        fn start_helper(&self, _: &str) -> Result<RunStart, String> {
            *self.starts.borrow_mut() += 1;
            self.start.clone()
        }
        fn rerun_helper(&self) -> Result<RunStart, String> {
            *self.reruns.borrow_mut() += 1;
            Ok(RunStart::Started { last_result: 0 })
        }
        fn supported(&self) -> Vec<VolumeChoice> {
            vec![VolumeChoice {
                id: VOL.into(),
                mount: r"C:\".into(),
            }]
        }
        fn mount_of(&self, _: &str) -> String {
            r"E:\".into()
        }
        fn live_free(&self, _: &str) -> Option<u64> {
            Some(800)
        }
        fn now_unix(&self) -> i64 {
            NOW
        }
        fn helper_log(&self) -> String {
            r"C:\ProgramData\Drivecap\helper.log".into()
        }
    }

    /// Run `cmds` to completion; the messages sent.
    fn drive(env: &MockEnv, cmds: Vec<Cmd>) -> Vec<Msg> {
        let (tx, rx) = channel();
        for c in cmds {
            tx.send(c).unwrap();
        }
        drop(tx);
        let got = RefCell::new(Vec::new());
        run(env, &rx, &|m| got.borrow_mut().push(m));
        got.into_inner()
    }

    fn open_cmd(volume: &str) -> Cmd {
        Cmd::Open {
            volume: volume.into(),
            from_warning: None,
        }
    }

    #[test]
    fn opening_a_fresh_snapshot_loads_it_without_the_helper() {
        let env = MockEnv::new();
        let s = snap(NOW - 60, Reason::Daily, 900, &[("C:\\", None, 100)], &[]);
        env.store.save(&s).unwrap();
        let msgs = drive(&env, vec![open_cmd(&VOL.to_uppercase())]);
        assert_eq!(*env.starts.borrow(), 0);
        let loaded = msgs.iter().find_map(|m| match m {
            Msg::Loaded(v) => Some(v),
            _ => None,
        });
        assert_eq!(loaded.map(|v| v.live_free), Some(Some(800)));
        assert!(
            msgs.iter()
                .any(|m| matches!(m, Msg::Opened(v) if v.id == VOL)),
            "canonical id"
        );
    }

    #[test]
    fn a_failed_start_falls_back_to_the_stale_snapshot() {
        let mut env = MockEnv::new();
        env.start = Err("requests folder missing".into());
        let s = snap(NOW - 7_200, Reason::Daily, 900, &[("C:\\", None, 100)], &[]);
        env.store.save(&s).unwrap();
        let msgs = drive(&env, vec![open_cmd(VOL)]);
        assert_eq!(*env.starts.borrow(), 1);
        let note = msgs.iter().find_map(|m| match m {
            Msg::Loaded(v) => v.note.clone(),
            _ => None,
        });
        assert_eq!(
            note,
            Some(Note::RefreshFailed {
                message: "requests folder missing".into()
            })
        );
    }

    #[test]
    fn an_unknown_volume_is_unsupported_and_never_sent_to_the_helper() {
        let env = MockEnv::new();
        let msgs = drive(&env, vec![open_cmd(r"\\?\Volume{0000}\"), Cmd::Refresh]);
        assert_eq!(*env.starts.borrow(), 0);
        assert!(msgs.iter().any(
            |m| matches!(m, Msg::Screen(Screen::Unsupported(t)) if t.starts_with("E: is not supported"))
        ));
    }

    #[test]
    fn an_empty_store_with_no_helper_says_so() {
        let mut env = MockEnv::new();
        env.helper = HelperState::Unavailable("helper task not installed".into());
        let msgs = drive(&env, vec![open_cmd(VOL)]);
        assert!(
            msgs.iter()
                .any(|m| matches!(m, Msg::Screen(Screen::HelperUnavailable(_))))
        );
        assert!(msgs.iter().any(|m| matches!(m, Msg::Helper(Some(_)))));
    }

    fn loaded_note(msgs: &[Msg]) -> Option<Option<Note>> {
        msgs.iter().find_map(|m| match m {
            Msg::Loaded(v) => Some(v.note.clone()),
            _ => None,
        })
    }

    #[test]
    fn refresh_while_the_helper_runs_still_queues_a_request() {
        let mut env = MockEnv::new();
        env.helper = HelperState::Running;
        env.start = Ok(RunStart::AlreadyRunning);
        let s = snap(NOW - 1_800, Reason::Daily, 900, &[("C:\\", None, 100)], &[]);
        env.store.save(&s).unwrap();
        drive(&env, vec![open_cmd(VOL), Cmd::Refresh]);
        assert_eq!(*env.starts.borrow(), 1, "request written, run asked for");
    }

    #[test]
    fn a_stale_open_while_the_helper_runs_still_queues_a_request() {
        let mut env = MockEnv::new();
        env.helper = HelperState::Running;
        env.start = Ok(RunStart::AlreadyRunning);
        let s = snap(NOW - 7_200, Reason::Daily, 900, &[("C:\\", None, 100)], &[]);
        env.store.save(&s).unwrap();
        drive(&env, vec![open_cmd(VOL)]);
        assert_eq!(*env.starts.borrow(), 1);
    }

    #[test]
    fn no_volume_opens_the_first_supported_one() {
        let env = MockEnv::new();
        let msgs = drive(&env, vec![open_cmd("")]);
        assert!(
            msgs.iter()
                .any(|m| matches!(m, Msg::Opened(v) if v.id == VOL))
        );
        assert!(
            !msgs
                .iter()
                .any(|m| matches!(m, Msg::Screen(Screen::Unsupported(_))))
        );
    }

    #[test]
    fn an_unreadable_newest_snapshot_falls_back_to_an_older_one() {
        let mut env = MockEnv::new();
        let dirs = [("C:\\", None, 100)];
        env.store
            .save(&snap(NOW - 600, Reason::Daily, 900, &dirs, &[]))
            .unwrap();
        env.store
            .save(&snap(NOW - 60, Reason::Request, 900, &dirs, &[]))
            .unwrap();
        env.store.broken = Some(NOW - 60);
        let msgs = drive(&env, vec![open_cmd(VOL)]);
        assert_eq!(
            loaded_note(&msgs),
            Some(Some(Note::Unreadable {
                taken_unix: NOW - 60
            }))
        );
        assert!(
            !msgs
                .iter()
                .any(|m| matches!(m, Msg::Screen(Screen::Failed { .. })))
        );
    }

    /// A worker driven by hand (no thread, no real poll interval).
    fn worker<'a>(env: &'a MockEnv, out: &'a dyn Fn(Msg)) -> Worker<'a> {
        Worker {
            env,
            out,
            volumes: env.supported(),
            open: None,
            watch: None,
        }
    }

    #[test]
    fn a_refresh_behind_a_finishing_helper_asks_once_more() {
        let mut env = MockEnv::new();
        env.helper = HelperState::Running;
        env.start = Ok(RunStart::AlreadyRunning);
        let s = snap(NOW - 7_200, Reason::Daily, 900, &[("C:\\", None, 100)], &[]);
        env.store.save(&s).unwrap();
        let out = |_: Msg| {};
        let mut w = worker(&env, &out);
        w.open(VOL, None);
        assert_eq!(
            *env.starts.borrow(),
            1,
            "request queued behind the running helper"
        );
        w.poll();
        assert_eq!(*env.reruns.borrow(), 0, "still running: keep watching");
        // It ended without a new snapshot of this drive: the request is
        // still queued, so start one more run, once.
        *env.later.borrow_mut() = Some(HelperState::Ready);
        w.poll();
        w.poll();
        assert_eq!(*env.reruns.borrow(), 1);
        assert_eq!(*env.starts.borrow(), 1, "no second request file");
        assert!(w.watch.is_some(), "still watching for the snapshot");
    }

    #[test]
    fn a_refresh_that_started_the_helper_never_reruns_it() {
        let mut env = MockEnv::new();
        let s = snap(NOW - 7_200, Reason::Daily, 900, &[("C:\\", None, 100)], &[]);
        env.store.save(&s).unwrap();
        env.helper = HelperState::Ready;
        let out = |_: Msg| {};
        let mut w = worker(&env, &out);
        w.open(VOL, None);
        w.poll();
        assert_eq!(*env.reruns.borrow(), 0);
    }

    #[test]
    fn a_timed_out_refresh_names_the_helpers_last_result_and_admin_only_log() {
        let env = MockEnv::new();
        let msgs = RefCell::new(Vec::new());
        let out = |m: Msg| msgs.borrow_mut().push(m);
        let mut w = worker(&env, &out);
        w.open(VOL, None);
        *env.later.borrow_mut() = Some(HelperState::LastFailed(1));
        let since = Instant::now() - Duration::from_millis(crate::viewmodel::REFRESH_TIMEOUT_MS);
        w.watch.as_mut().unwrap().since = since;
        w.poll();
        assert!(w.watch.is_none());
        let failed = msgs.borrow().iter().find_map(|m| match m {
            Msg::Screen(Screen::Failed { message, log }) => Some((message.clone(), log.clone())),
            _ => None,
        });
        assert_eq!(
            failed,
            Some((
                "no new snapshot after 60 s; the helper's last run exited 0x00000001".into(),
                r"C:\ProgramData\Drivecap\helper.log".into()
            ))
        );
    }
}
