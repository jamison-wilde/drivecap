//! On-demand launch of the elevated snapshot helper (ADR-0004).
//!
//! The helper needs admin rights (raw volume reads) while the tray app
//! stays unelevated. The installer registers a scheduled task,
//! `\Drivecap\Snapshot`, that runs `drivecap.exe helper` as SYSTEM with
//! highest privileges and has no triggers; its security descriptor grants
//! the owner read + execute, so the tray app starts it through
//! `ITaskService` with no UAC prompt.

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::TaskScheduler::{
    IRegisteredTask, ITaskService, TASK_STATE_RUNNING, TaskScheduler,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BSTR, HRESULT};

use crate::error::{DrivecapError, DrivecapResult};

/// Task Scheduler folder holding drivecap's task.
pub const TASK_FOLDER: &str = r"\Drivecap";
/// Name of the snapshot-helper task inside [`TASK_FOLDER`].
pub const TASK_NAME: &str = "Snapshot";

/// Trait seam: start one run of the elevated snapshot helper.
pub trait HelperLauncher: Send + Sync {
    /// Ask the helper to run once, in one COM session: reads the task's
    /// state and `LastTaskResult`, and starts it unless an instance is
    /// already running (the task is `IgnoreNew`, so a `Run` then would be
    /// silently dropped). Returns as soon as the run is requested; it does
    /// not wait for the helper to finish. Blocking COM (Task Scheduler
    /// service round trip): call it from a worker thread, never the UI
    /// thread.
    fn run_snapshot(&self) -> DrivecapResult<RunStart>;

    /// The task's `LastTaskResult`: how its previous run ended (the
    /// helper's exit code, or a Task Scheduler status such as
    /// `SCHED_S_TASK_HAS_NOT_RUN`). Blocking COM, like
    /// [`Self::run_snapshot`]; errors map the same way.
    fn last_result(&self) -> DrivecapResult<i32>;
}

/// What [`HelperLauncher::run_snapshot`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunStart {
    /// A run was started; `last_result` is how the previous one ended.
    Started { last_result: i32 },
    /// An instance is running now; nothing was started.
    AlreadyRunning,
}

/// Task Scheduler's `SCHED_S_TASK_RUNNING` (`LastTaskResult` while a run
/// is in progress).
pub const SCHED_S_TASK_RUNNING: i32 = 0x0004_1301;

/// Production launcher: runs the `\Drivecap\Snapshot` scheduled task.
#[derive(Default)]
pub struct Win32TaskLauncher;

impl HelperLauncher for Win32TaskLauncher {
    fn run_snapshot(&self) -> DrivecapResult<RunStart> {
        let none = VARIANT::default();
        // SAFETY: COM calls on a task we own; `none` outlives them.
        let start = with_task(|task| unsafe {
            let last_result = task.LastTaskResult()?;
            if task.State()? == TASK_STATE_RUNNING || last_result == SCHED_S_TASK_RUNNING {
                return Ok(RunStart::AlreadyRunning);
            }
            task.Run(&none)?;
            Ok(RunStart::Started { last_result })
        })?;
        match start {
            RunStart::Started { .. } => {
                log::info!(r"helper: started task {TASK_FOLDER}\{TASK_NAME}");
            }
            RunStart::AlreadyRunning => {
                log::info!(r"helper: task {TASK_FOLDER}\{TASK_NAME} is already running");
            }
        }
        Ok(start)
    }

    fn last_result(&self) -> DrivecapResult<i32> {
        // SAFETY: a COM property read on a task we own.
        with_task(|task| unsafe { task.LastTaskResult() })
    }
}

/// Looks the task up and runs `f` on it, inside a COM scope for this
/// thread; failures map as in [`launch`].
fn with_task<R>(f: impl FnOnce(IRegisteredTask) -> windows::core::Result<R>) -> DrivecapResult<R> {
    // Declared first so it drops last, after every COM object below.
    let _com = ComScope::enter();
    let none = VARIANT::default();
    // SAFETY: plain COM calls on interfaces we own; every argument
    // outlives its call.
    unsafe {
        let svc: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
        svc.Connect(&none, &none, &none, &none)?;
        let lookup = svc
            .GetFolder(&BSTR::from(TASK_FOLDER))
            .and_then(|folder| folder.GetTask(&BSTR::from(TASK_NAME)));
        launch(lookup, f)
    }
}

/// Run a looked-up task. Not-found from the lookup means "not installed";
/// any failure of `run` itself (the task exists but would not start)
/// stays a `Win32` error, whatever its code.
fn launch<T, R>(
    lookup: windows::core::Result<T>,
    run: impl FnOnce(T) -> windows::core::Result<R>,
) -> DrivecapResult<R> {
    let task = lookup.map_err(map_task_error)?;
    run(task).map_err(DrivecapError::Win32)
}

/// Map a folder/task lookup failure: a missing folder or task becomes
/// `Config("helper task not installed")`; anything else stays `Win32`.
fn map_task_error(e: windows::core::Error) -> DrivecapError {
    let code = e.code();
    if code == HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0)
        || code == HRESULT::from_win32(ERROR_PATH_NOT_FOUND.0)
    {
        DrivecapError::Config("helper task not installed".into())
    } else {
        DrivecapError::Win32(e)
    }
}

/// COM for the current thread. The UI thread already runs an STA, so
/// `CoInitializeEx` reports `RPC_E_CHANGED_MODE` there and the existing
/// apartment is used as is; any other thread joins the MTA for the
/// scope's lifetime.
pub(crate) struct ComScope {
    owns_init: bool,
}

impl ComScope {
    pub(crate) fn enter() -> Self {
        // SAFETY: no pointers; balanced in Drop on the same thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            owns_init: hr.is_ok(),
        }
    }
}

impl Drop for ComScope {
    fn drop(&mut self) {
        if self.owns_init {
            // SAFETY: balances the successful CoInitializeEx in enter().
            unsafe { CoUninitialize() };
        }
    }
}

#[cfg(test)]
pub(crate) mod test_mocks {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Mock launcher: counts calls and replays a configured outcome.
    /// `fail_with(Some(msg))` makes every call return `Config(msg)`.
    #[derive(Default)]
    pub struct MockLauncher {
        calls: AtomicUsize,
        failure: Mutex<Option<String>>,
        last_result: Mutex<i32>,
    }

    impl MockLauncher {
        pub fn new() -> Self {
            Self::default()
        }
        pub fn fail_with(&self, msg: Option<&str>) {
            *self.failure.lock().expect("mock lock") = msg.map(str::to_string);
        }
        pub fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
        /// The code `last_result` reports (default 0).
        pub fn set_last_result(&self, code: i32) {
            *self.last_result.lock().expect("mock lock") = code;
        }
        fn outcome<T>(&self, ok: T) -> DrivecapResult<T> {
            match self.failure.lock().expect("mock lock").as_deref() {
                Some(msg) => Err(DrivecapError::Config(msg.to_string())),
                None => Ok(ok),
            }
        }
    }

    impl HelperLauncher for MockLauncher {
        /// A last result of `SCHED_S_TASK_RUNNING` stands for "an instance
        /// is running": nothing is started.
        fn run_snapshot(&self) -> DrivecapResult<RunStart> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let last_result = *self.last_result.lock().expect("mock lock");
            self.outcome(if last_result == SCHED_S_TASK_RUNNING {
                RunStart::AlreadyRunning
            } else {
                RunStart::Started { last_result }
            })
        }

        fn last_result(&self) -> DrivecapResult<i32> {
            self.outcome(*self.last_result.lock().expect("mock lock"))
        }
    }

    impl HelperLauncher for std::sync::Arc<MockLauncher> {
        fn run_snapshot(&self) -> DrivecapResult<RunStart> {
            self.as_ref().run_snapshot()
        }
        fn last_result(&self) -> DrivecapResult<i32> {
            self.as_ref().last_result()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::HRESULT;

    fn win_err(code: u32) -> windows::core::Error {
        windows::core::Error::from(HRESULT(code as i32))
    }

    #[test]
    fn missing_task_maps_to_not_installed() {
        // HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND): GetTask on a missing task.
        let e = map_task_error(win_err(0x8007_0002));
        assert!(
            matches!(&e, DrivecapError::Config(m) if m == "helper task not installed"),
            "got: {e}"
        );
    }

    #[test]
    fn missing_folder_maps_to_not_installed() {
        // HRESULT_FROM_WIN32(ERROR_PATH_NOT_FOUND): GetFolder on a missing folder.
        let e = map_task_error(win_err(0x8007_0003));
        assert!(
            matches!(&e, DrivecapError::Config(m) if m == "helper task not installed"),
            "got: {e}"
        );
    }

    #[test]
    fn not_found_from_run_is_not_reported_as_missing_task() {
        // The task exists (lookup Ok) but Run fails, e.g. the action's exe
        // is gone: that is "start failed", not "not installed".
        let e = launch(Ok(()), |()| Err::<(), _>(win_err(0x8007_0002))).unwrap_err();
        assert!(matches!(e, DrivecapError::Win32(_)), "got: {e}");
    }

    #[test]
    fn missing_task_at_lookup_is_not_installed_and_run_is_skipped() {
        let mut ran = false;
        let e = launch(Err::<(), _>(win_err(0x8007_0002)), |()| {
            ran = true;
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(e, DrivecapError::Config(_)), "got: {e}");
        assert!(!ran);
    }

    #[test]
    fn access_denied_stays_a_win32_error() {
        let e = map_task_error(win_err(0x8007_0005));
        assert!(matches!(e, DrivecapError::Win32(_)), "got: {e}");
    }

    #[test]
    fn mock_launcher_counts_and_replays_failure() {
        let m = test_mocks::MockLauncher::new();
        assert!(m.run_snapshot().is_ok());
        m.fail_with(Some("helper task not installed"));
        let err = m.run_snapshot().unwrap_err();
        assert!(matches!(err, DrivecapError::Config(_)));
        assert_eq!(m.calls(), 2);
    }
}
