//! Open in Explorer and Copy path, for every row and treemap box. Nothing
//! here (or anywhere in the window) deletes.

use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{SHOpenFolderAndSelectItems, SHParseDisplayName};
use windows::core::HSTRING;

/// Open Explorer on `path`'s folder with the item itself selected
/// (`SHOpenFolderAndSelectItems`). Runs on its own short-lived STA thread
/// (the shell call can block); failures and panics are logged.
pub fn open_in_explorer(path: &str) {
    let path = path.to_string();
    let spawned = std::thread::Builder::new()
        .name("explorer".into())
        .spawn(move || {
            let r = std::panic::catch_unwind(|| select_in_explorer(&path));
            match r {
                Ok(Ok(())) => log::info!("investigate: opened Explorer on {path}"),
                Ok(Err(e)) => log::warn!("investigate: cannot open Explorer on {path}: {e}"),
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
