//! Login autostart: the owner's `HKCU\…\Run\Drivecap` value.
//!
//! The per-machine MSI writes no per-user registry (ADR-0004): the app
//! writes its own Run value the first time it runs for the owner, from its
//! installed location. 0.1.0 was a per-user install whose Run value
//! pointed under `%LOCALAPPDATA%\Drivecap\`; that stale value is replaced
//! (for the owner) or removed (for anyone else). A Run value that points
//! somewhere else is the user's and left alone. Uninstall removes the
//! value when it points at the installed exe (`remove-autostart`).
//!
//! [`run_entry_action`] and [`remove_on_uninstall`] are pure; the
//! registry and the owner probe are below them.

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ, RRF_RT_REG_SZ, RegCloseKey, RegDeleteValueW,
    RegGetValueW, RegOpenKeyExW, RegSetValueExW,
};
use windows::core::HSTRING;

use crate::error::{DrivecapError, DrivecapResult};

/// `HKCU\` subkey holding per-user login autostart values.
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Drivecap's value name under [`RUN_KEY`].
pub const RUN_VALUE: &str = "Drivecap";

/// What to do with the Run value at start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEntryAction {
    /// Leave it as it is.
    Keep,
    /// Write `"<exe>" run`.
    Write(String),
    /// Delete it (a stale 0.1.0 value, seen by someone who is not the
    /// owner).
    Delete,
}

/// The Run value's command line for `exe`.
pub fn run_command(exe: &Path) -> String {
    format!("\"{}\" run", exe.display())
}

/// The exe a Run value starts: the quoted first token, else up to the
/// first space.
fn command_exe(value: &str) -> &str {
    let v = value.trim();
    match v.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or(""),
        None => v.split(' ').next().unwrap_or(""),
    }
}

fn norm(p: &str) -> String {
    p.replace('/', "\\").to_lowercase()
}

/// `true` when `exe` lies inside `dir` (case-insensitive).
fn is_under(exe: &str, dir: &Path) -> bool {
    let dir = norm(&dir.to_string_lossy());
    let dir = dir.trim_end_matches('\\');
    !dir.is_empty() && norm(exe).starts_with(&format!("{dir}\\"))
}

/// `true` when the Run value starts an exe under the 0.1.0 per-user
/// install folder, `<local_app_data>\Drivecap\` (also spelled with an
/// unexpanded `%LOCALAPPDATA%`).
pub fn is_stale_run_entry(value: &str, local_app_data: &Path) -> bool {
    let exe = command_exe(value);
    is_under(exe, &local_app_data.join("Drivecap"))
        || is_under(exe, Path::new(r"%LOCALAPPDATA%\Drivecap"))
}

/// Decide the Run value at start. `current` is the value now (`None` when
/// absent); `exe` is this process; `install_dir` the per-machine install
/// folder; `is_owner` whether this account is the store's owner.
///
/// - Only an exe running from `install_dir` writes anything (a developer
///   build never registers itself).
/// - The owner gets `"<exe>" run` when the value is absent or stale.
/// - Anyone else only loses a stale value.
pub fn run_entry_action(
    current: Option<&str>,
    exe: &Path,
    install_dir: &Path,
    local_app_data: &Path,
    is_owner: bool,
) -> RunEntryAction {
    if !is_under(&exe.to_string_lossy(), install_dir) {
        return RunEntryAction::Keep;
    }
    let stale = current.is_some_and(|v| is_stale_run_entry(v, local_app_data));
    match (current, is_owner) {
        (None, true) => RunEntryAction::Write(run_command(exe)),
        (Some(_), true) if stale => RunEntryAction::Write(run_command(exe)),
        (Some(_), false) if stale => RunEntryAction::Delete,
        _ => RunEntryAction::Keep,
    }
}

/// At uninstall: remove the Run value when it starts an exe in
/// `install_dir` or is stale.
pub fn remove_on_uninstall(current: &str, install_dir: &Path, local_app_data: &Path) -> bool {
    is_under(command_exe(current), install_dir) || is_stale_run_entry(current, local_app_data)
}

// ── Win32 ────────────────────────────────────────────────────────────────

fn local_app_data() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").map_or_else(PathBuf::new, PathBuf::from)
}

/// Whether this account is the store's owner: it alone (besides an
/// elevated admin) may add files to `%ProgramData%\Drivecap\requests\`
/// (ADR-0005). `owner.json` itself is admin-only.
fn is_owner() -> bool {
    const FILE_ADD_FILE: u32 = 0x2;
    let dir = crate::paths::requests_dir();
    // SAFETY: the path string outlives the call; the handle is closed below.
    let h = unsafe {
        CreateFileW(
            &HSTRING::from(dir.as_path()),
            FILE_ADD_FILE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    };
    match h {
        Ok(h) => {
            // SAFETY: closes the handle opened above, exactly once.
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(h) };
            true
        }
        Err(_) => false,
    }
}

/// The current Run value, `None` when absent or not a string.
fn read_run_value() -> Option<String> {
    let mut buf = vec![0u16; 2048];
    let mut bytes = (buf.len() * 2) as u32;
    // SAFETY: `buf` is writable for `bytes` bytes; the strings outlive the call.
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(RUN_KEY),
            &HSTRING::from(RUN_VALUE),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if rc != ERROR_SUCCESS {
        return None;
    }
    let len = (bytes as usize / 2).min(buf.len());
    Some(
        String::from_utf16_lossy(&buf[..len])
            .trim_end_matches('\0')
            .to_string(),
    )
}

fn with_run_key<R>(f: impl FnOnce(HKEY) -> DrivecapResult<R>) -> DrivecapResult<R> {
    let mut key = HKEY::default();
    // SAFETY: `key` is a writable out-param, closed below.
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(RUN_KEY),
            Some(0),
            KEY_SET_VALUE,
            &mut key,
        )
    };
    if rc != ERROR_SUCCESS {
        return Err(windows::core::Error::from(rc.to_hresult()).into());
    }
    let out = f(key);
    // SAFETY: closes the key opened above, exactly once.
    let _ = unsafe { RegCloseKey(key) };
    out
}

fn write_run_value(command: &str) -> DrivecapResult<()> {
    let wide: Vec<u16> = command.encode_utf16().chain(Some(0)).collect();
    // SAFETY: `wide` outlives the call; the byte view covers exactly it.
    let bytes = unsafe { std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * 2) };
    with_run_key(|key| {
        // SAFETY: valid open key; the name and data outlive the call.
        let rc =
            unsafe { RegSetValueExW(key, &HSTRING::from(RUN_VALUE), None, REG_SZ, Some(bytes)) };
        if rc == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(windows::core::Error::from(rc.to_hresult()).into())
        }
    })
}

fn delete_run_value() -> DrivecapResult<()> {
    with_run_key(|key| {
        // SAFETY: valid open key; the name outlives the call.
        let rc = unsafe { RegDeleteValueW(key, &HSTRING::from(RUN_VALUE)) };
        if rc == ERROR_SUCCESS || rc == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(windows::core::Error::from(rc.to_hresult()).into())
        }
    })
}

/// At tray start: apply [`run_entry_action`]. Failures are logged; they
/// never stop the app.
pub fn on_start() {
    let Some(dir) = crate::install::installed_dir() else {
        log::warn!("autostart: Program Files folder unknown; Run value untouched");
        return;
    };
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            log::warn!("autostart: own path unknown ({e}); Run value untouched");
            return;
        }
    };
    let current = read_run_value();
    let action = run_entry_action(
        current.as_deref(),
        &exe,
        &dir,
        &local_app_data(),
        is_owner(),
    );
    let result = match &action {
        RunEntryAction::Keep => return,
        RunEntryAction::Write(cmd) => write_run_value(cmd),
        RunEntryAction::Delete => delete_run_value(),
    };
    match result {
        Ok(()) => log::info!("autostart: {action:?} (was {current:?})"),
        Err(e) => log::warn!("autostart: {action:?} failed: {e}"),
    }
}

/// `drivecap remove-autostart` (the MSI, at uninstall, as the user):
/// delete the Run value if [`remove_on_uninstall`] says so.
pub fn remove() -> DrivecapResult<()> {
    let Some(current) = read_run_value() else {
        return Ok(());
    };
    let dir = crate::install::installed_dir()
        .ok_or_else(|| DrivecapError::Config("Program Files folder unknown".into()))?;
    if remove_on_uninstall(&current, &dir, &local_app_data()) {
        delete_run_value()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAD: &str = r"C:\Users\me\AppData\Local";
    const DIR: &str = r"C:\Program Files\Drivecap";
    const EXE: &str = r"C:\Program Files\Drivecap\drivecap.exe";

    fn act(current: Option<&str>, exe: &str, owner: bool) -> RunEntryAction {
        run_entry_action(
            current,
            Path::new(exe),
            Path::new(DIR),
            Path::new(LAD),
            owner,
        )
    }

    #[test]
    fn stale_run_entry_detected() {
        let lad = Path::new(LAD);
        for stale in [
            r#""C:\Users\me\AppData\Local\Drivecap\drivecap.exe" run"#,
            r"C:\Users\me\AppData\Local\Drivecap\drivecap.exe run",
            r#""c:\users\ME\appdata\local\drivecap\drivecap.exe""#,
            r#""%LOCALAPPDATA%\Drivecap\drivecap.exe" run"#,
        ] {
            assert!(is_stale_run_entry(stale, lad), "{stale}");
        }
        for not_stale in [
            r#""C:\Program Files\Drivecap\drivecap.exe" run"#,
            r#""C:\Users\me\AppData\Local\DrivecapDev\drivecap.exe" run"#,
            r#""C:\Users\me\AppData\Local\Other\x.exe" C:\Users\me\AppData\Local\Drivecap\y"#,
            "",
        ] {
            assert!(!is_stale_run_entry(not_stale, lad), "{not_stale}");
        }
    }

    #[test]
    fn owner_gets_a_run_value_when_absent_or_stale() {
        let ours = RunEntryAction::Write(format!("\"{EXE}\" run"));
        assert_eq!(act(None, EXE, true), ours);
        let stale = r#""C:\Users\me\AppData\Local\Drivecap\drivecap.exe" run"#;
        assert_eq!(act(Some(stale), EXE, true), ours);
    }

    #[test]
    fn a_users_own_run_value_is_kept() {
        assert_eq!(
            act(Some(&format!("\"{EXE}\" run")), EXE, true),
            RunEntryAction::Keep
        );
        let custom = r#""C:\Program Files\Drivecap\drivecap.exe" --log-level debug run"#;
        assert_eq!(act(Some(custom), EXE, true), RunEntryAction::Keep);
        assert_eq!(
            act(Some(r"D:\tools\other.exe"), EXE, true),
            RunEntryAction::Keep
        );
    }

    #[test]
    fn non_owner_only_loses_a_stale_value() {
        assert_eq!(act(None, EXE, false), RunEntryAction::Keep);
        let stale = r#""C:\Users\me\AppData\Local\Drivecap\drivecap.exe" run"#;
        assert_eq!(act(Some(stale), EXE, false), RunEntryAction::Delete);
    }

    #[test]
    fn a_build_outside_the_install_folder_never_writes() {
        let dev = r"C:\dev\claude\drivecap\target\release\drivecap.exe";
        assert_eq!(act(None, dev, true), RunEntryAction::Keep);
        let stale = r#""C:\Users\me\AppData\Local\Drivecap\drivecap.exe" run"#;
        assert_eq!(act(Some(stale), dev, true), RunEntryAction::Keep);
    }

    #[test]
    fn uninstall_removes_only_our_or_stale_values() {
        let (dir, lad) = (Path::new(DIR), Path::new(LAD));
        assert!(remove_on_uninstall(&format!("\"{EXE}\" run"), dir, lad));
        assert!(remove_on_uninstall(
            r"C:\Users\me\AppData\Local\Drivecap\drivecap.exe run",
            dir,
            lad
        ));
        assert!(!remove_on_uninstall(
            r#""D:\tools\drivecap.exe" run"#,
            dir,
            lad
        ));
    }
}
