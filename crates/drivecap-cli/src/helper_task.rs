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
use windows::Win32::System::TaskScheduler::{ITaskService, TaskScheduler};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BSTR, HRESULT};

use crate::error::{DrivecapError, DrivecapResult};

/// Task Scheduler folder holding drivecap's task.
pub const TASK_FOLDER: &str = r"\Drivecap";
/// Name of the snapshot-helper task inside [`TASK_FOLDER`].
pub const TASK_NAME: &str = "Snapshot";

/// Trait seam: start one run of the elevated snapshot helper.
pub trait HelperLauncher: Send + Sync {
    /// Ask the helper to run once. Returns as soon as the run is
    /// requested; it does not wait for the helper to finish.
    fn run_snapshot(&self) -> DrivecapResult<()>;
}

/// Production launcher: runs the `\Drivecap\Snapshot` scheduled task.
#[derive(Default)]
pub struct Win32TaskLauncher;

impl HelperLauncher for Win32TaskLauncher {
    fn run_snapshot(&self) -> DrivecapResult<()> {
        // Declared first so it drops last, after every COM object below.
        let _com = ComScope::enter();
        let none = VARIANT::default();
        // SAFETY: plain COM calls on interfaces we own; every argument
        // outlives its call.
        unsafe {
            let svc: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
            svc.Connect(&none, &none, &none, &none)?;
            let folder = svc
                .GetFolder(&BSTR::from(TASK_FOLDER))
                .map_err(map_task_error)?;
            let task = folder
                .GetTask(&BSTR::from(TASK_NAME))
                .map_err(map_task_error)?;
            task.Run(&none).map_err(map_task_error)?;
        }
        log::info!(r"helper: started task {TASK_FOLDER}\{TASK_NAME}");
        Ok(())
    }
}

/// Map a Task Scheduler failure: a missing folder or task becomes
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
struct ComScope {
    owns_init: bool,
}

impl ComScope {
    fn enter() -> Self {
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
    }

    impl HelperLauncher for MockLauncher {
        fn run_snapshot(&self) -> DrivecapResult<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self.failure.lock().expect("mock lock").as_deref() {
                Some(msg) => Err(DrivecapError::Config(msg.to_string())),
                None => Ok(()),
            }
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
