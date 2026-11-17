//! Open in Explorer and Copy path, for every row and treemap box. Nothing
//! here (or anywhere in the window) deletes.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{SHOpenFolderAndSelectItems, SHParseDisplayName};
use windows::core::HSTRING;

/// How long a failed open's message stays up.
const NOTICE_FOR: Duration = Duration::from_secs(6);

/// The last failed open's message and when it was posted.
static NOTICE: Mutex<Option<(String, Instant)>> = Mutex::new(None);

/// The message for a failed open of `path`: gone since the snapshot, or
/// the shell refused.
pub fn failure_text(path: &str, exists: bool) -> String {
    if exists {
        format!("couldn't open Explorer on {path}")
    } else {
        format!("{path} no longer exists")
    }
}

/// The current failed-open message, while it is recent.
pub fn notice() -> Option<String> {
    let guard = NOTICE.lock().ok()?;
    let (text, at) = guard.as_ref()?;
    (at.elapsed() < NOTICE_FOR).then(|| text.clone())
}

fn post(ctx: &egui::Context, text: String) {
    if let Ok(mut n) = NOTICE.lock() {
        *n = Some((text, Instant::now()));
    }
    ctx.request_repaint();
    ctx.request_repaint_after(NOTICE_FOR);
}

/// Open Explorer on `path`'s folder with the item itself selected
/// (`SHOpenFolderAndSelectItems`). Runs on its own short-lived STA thread
/// (the shell call can block). A missing item or a refusal posts a brief
/// [`notice`]; panics are caught and logged.
pub fn open_in_explorer(ctx: &egui::Context, path: &str) {
    let path = path.to_string();
    let ctx = ctx.clone();
    let spawned = std::thread::Builder::new()
        .name("explorer".into())
        .spawn(move || {
            let exists = std::path::Path::new(&path).exists();
            let r = if exists {
                std::panic::catch_unwind(|| select_in_explorer(&path))
            } else {
                Ok(Err(windows::core::Error::empty()))
            };
            match r {
                Ok(Ok(())) => log::info!("investigate: opened Explorer on {path}"),
                Ok(Err(e)) => {
                    log::warn!("investigate: cannot open Explorer on {path}: {e}");
                    post(&ctx, failure_text(&path, exists));
                }
                Err(_) => log::error!("investigate: panic opening Explorer on {path}"),
            }
        });
    if let Err(e) = spawned {
        log::warn!("investigate: cannot start the Explorer thread: {e}");
    }
}

fn select_in_explorer(path: &str) -> windows::core::Result<()> {
    // SAFETY: COM is initialised for this thread and balanced below; the
    // PIDL is freed with CoTaskMemFree after its last use.
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        let parsed = SHParseDisplayName(&HSTRING::from(path), None, &mut pidl, 0, None);
        let result = parsed.and_then(|()| SHOpenFolderAndSelectItems(pidl, None, 0));
        if !pidl.is_null() {
            CoTaskMemFree(Some(pidl as *const _));
        }
        if init.is_ok() {
            CoUninitialize();
        }
        result
    }
}

/// Put `path` on the clipboard.
pub fn copy_path(ctx: &egui::Context, path: &str) {
    ctx.copy_text(path.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_item_says_it_no_longer_exists() {
        assert_eq!(failure_text(r"C:\gone", false), r"C:\gone no longer exists");
        assert_eq!(
            failure_text(r"C:\x", true),
            r"couldn't open Explorer on C:\x"
        );
    }
}
