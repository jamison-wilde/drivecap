//! Shell integration for the card: the tray icon (created after the
//! window, refreshed on `UpdateTray` / theme / DPI change, re-added on
//! `TaskbarCreated`, callbacks routed to the controller), the card and
//! tray right-click menus, the font dialog, and launching the investigate
//! window.
//!
//! `TrackPopupMenu` and `ChooseFontW` run modal loops, so both are
//! [`ShellOp`]s run after the state borrow ends; their result comes back
//! as an `Input::Cmd` through a fresh `with_state`.

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};

use super::{AppState, WinOp, effects, with_state};
use crate::config::{FontSpec, VolumeId};
use crate::controller::{Command, Effect, Input};
use crate::menu::{self, MenuNode, RowRef};
use crate::palette::Palette;
use crate::tray::{self, Tray, TrayAction};
use crate::{contextmenu, font, theme};

/// The font dialog's modal loop: at most one at a time, and a quit
/// requested meanwhile (tray menu) waits until it closes rather than
/// destroying the dialog's owner under it.
#[derive(Debug, Default)]
pub(super) struct ModalState {
    font_open: bool,
    quit_pending: bool,
}

impl ModalState {
    /// `true` (and marks it open) unless a font dialog is already up.
    pub(super) fn begin_font_dialog(&mut self) -> bool {
        !std::mem::replace(&mut self.font_open, true)
    }

    /// Marks the dialog closed; `true` if a quit was deferred meanwhile.
    pub(super) fn end_font_dialog(&mut self) -> bool {
        self.font_open = false;
        std::mem::take(&mut self.quit_pending)
    }

    /// `true` to quit now; while the dialog is open, defers it instead.
    pub(super) fn request_quit(&mut self) -> bool {
        self.quit_pending |= self.font_open;
        !self.font_open
    }
}

/// A right-click menu to show: what it shows and what its ids refer to.
#[derive(Debug, PartialEq)]
pub(super) struct MenuOp {
    pt: POINT,
    nodes: Vec<MenuNode>,
    row: Option<RowRef>,
    connected: Vec<(VolumeId, String, bool)>,
}

/// Modal shell calls deferred until the state borrow ends.
#[derive(Debug, PartialEq)]
pub(super) enum ShellOp {
    Menu(MenuOp),
    /// `ChooseFontW` seeded with the current font.
    FontDialog(Option<FontSpec>),
}

/// Queues the right-click menu at screen `pt`: the card menu over row
/// `row`, or the row-less menu (card background, tray).
pub(super) fn queue_menu(st: &mut AppState, pt: POINT, row: Option<usize>) {
    let view = st.ctl.view(st.clock.now_unix_ms());
    let row = row.and_then(|index| {
        let id = view.rows.get(index)?.id.clone();
        Some(RowRef { index, id })
    });
    let snooze = menu::snooze_spec(&view, row.as_ref().map(|r| r.index));
    let connected = st.ctl.connected_volumes();
    let worst_ok = st.ctl.can_investigate_worst();
    let nodes = match &row {
        Some(r) => menu::card_menu(Some(r), &connected, snooze, worst_ok),
        None => menu::tray_menu(&connected, snooze, worst_ok),
    };
    st.deferred.push(WinOp::Shell(ShellOp::Menu(MenuOp {
        pt,
        nodes,
        row,
        connected,
    })));
}

/// A menu command against the rows as they are now: `HideRow` follows its
/// volume if the rows moved while the menu was open, and is dropped if the
/// volume is gone.
fn current_command(cmd: Command, row: Option<&RowRef>, ids: &[&VolumeId]) -> Option<Command> {
    match (cmd, row) {
        (Command::HideRow(_), Some(r)) => {
            let i = ids.iter().position(|id| **id == r.id)?;
            Some(Command::HideRow(i))
        }
        (cmd, _) => Some(cmd),
    }
}

/// Executes a deferred [`ShellOp`]; the state is not borrowed here.
pub(super) fn run(hwnd: HWND, op: ShellOp) {
    match op {
        ShellOp::Menu(m) => {
            let id = contextmenu::show(hwnd, m.pt, &m.nodes);
            let Some(cmd) = menu::command_for(id, m.row.as_ref(), &m.connected) else {
                return;
            };
            with_state(hwnd, |st| {
                let view = st.ctl.view(st.clock.now_unix_ms());
                let ids: Vec<_> = view.rows.iter().map(|r| &r.id).collect();
                if let Some(cmd) = current_command(cmd, m.row.as_ref(), &ids) {
                    effects::send(hwnd, st, Input::Cmd(cmd));
                }
            });
        }
        ShellOp::FontDialog(current) => {
            let chosen = font::choose_font(hwnd, current.as_ref());
            with_state(hwnd, |st| {
                let quit = st.modal.end_font_dialog();
                let mut fx = Vec::new();
                if let Some(spec) = chosen {
                    fx = effects::feed(st, Input::Cmd(Command::FontChosen(spec)));
                }
                if quit {
                    log::info!("running the quit deferred by the font dialog");
                    fx.push(Effect::Quit);
                }
                effects::apply_effects(hwnd, st, fx);
            });
        }
    }
}

/// File name of the investigate window, installed next to `drivecap.exe`.
const INVESTIGATE_EXE: &str = "drivecap-investigate.exe";

/// The investigate window's exe (next to `current_exe`) and its argv:
/// `--volume <volume GUID path> [--from-warning <unix seconds>]`, the
/// second when the volume is at risk, with the time of its latest
/// crossing (the window shows the newest snapshot taken at or after it).
fn investigate_command(
    current_exe: &Path,
    volume: &VolumeId,
    from_warning: Option<u64>,
) -> (PathBuf, Vec<String>) {
    let exe = current_exe.with_file_name(INVESTIGATE_EXE);
    let mut args = vec!["--volume".to_owned(), volume.0.clone()];
    if let Some(secs) = from_warning {
        args.extend(["--from-warning".to_owned(), secs.to_string()]);
    }
    (exe, args)
}

/// `Effect::OpenInvestigate`: starts `drivecap-investigate.exe` as its own
/// process (never waited for). A missing exe is logged, nothing more.
pub(super) fn open_investigate(volume: &VolumeId, from_warning: Option<u64>) {
    let current = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            log::warn!("investigate: cannot find drivecap.exe's own path: {e}");
            return;
        }
    };
    let (exe, args) = investigate_command(&current, volume, from_warning);
    if !exe.is_file() {
        log::warn!("investigate: {} is not installed", exe.display());
        return;
    }
    match std::process::Command::new(&exe).args(&args).spawn() {
        Ok(child) => log::info!(
            "investigate: started {} (pid {}) for {}",
            exe.display(),
            child.id(),
            volume.0
        ),
        Err(e) => log::warn!("investigate: cannot start {}: {e}", exe.display()),
    }
}

/// The tray glyph is drawn for the taskbar's (Windows) theme, which can
/// differ from the apps theme the card follows.
fn taskbar_palette(st: &AppState) -> Palette {
    Palette::new(theme::read_taskbar_dark_mode(), &st.ctl.config().colors)
}

/// After the card window exists: add the tray icon.
pub(super) fn create_tray(hwnd: HWND, st: &mut AppState) {
    let state = st.ctl.tray_state(st.clock.now_unix_ms());
    match Tray::add(hwnd, &state, &taskbar_palette(st), tray::taskbar_dpi()) {
        Ok(t) => st.tray = Some(t),
        Err(e) => log::error!("tray: cannot create the icon: {e}"),
    }
}

/// `Effect::UpdateTray` (also theme and DPI changes): redraws the icon
/// when its colour, mark, size or tooltip changed.
pub(super) fn update_tray(st: &mut AppState) {
    let state = st.ctl.tray_state(st.clock.now_unix_ms());
    let pal = taskbar_palette(st);
    if let Some(t) = st.tray.as_mut() {
        t.update(&state, &pal, tray::taskbar_dpi());
    }
}

/// `TaskbarCreated`: Explorer restarted — add the icon again.
pub(super) fn readd_tray(st: &mut AppState) {
    if let Some(t) = st.tray.as_mut() {
        log::info!("tray: TaskbarCreated; re-adding the icon");
        t.readd();
    }
}

/// `WM_APP_TRAY`: left click → `Input::TrayClick`; context menu → the
/// tray menu at the anchor.
pub(super) fn on_tray(hwnd: HWND, wp: WPARAM, lp: LPARAM) {
    with_state(hwnd, |st| {
        let now = st.clock.now_unix_ms();
        let Some(action) = st
            .tray
            .as_mut()
            .and_then(|t| t.on_callback(wp.0, lp.0, now))
        else {
            return;
        };
        match action {
            TrayAction::Click => effects::send(hwnd, st, Input::TrayClick),
            TrayAction::Menu(pt) => queue_menu(st, pt, None),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids() -> Vec<VolumeId> {
        ["c", "d", "e"].map(|s| VolumeId(s.into())).into()
    }

    #[test]
    fn hide_follows_its_volume_when_rows_moved() {
        let row = RowRef {
            index: 0,
            id: VolumeId("e".into()),
        };
        let ids = ids();
        let now: Vec<_> = ids.iter().collect();
        assert_eq!(
            current_command(Command::HideRow(0), Some(&row), &now),
            Some(Command::HideRow(2))
        );
        assert_eq!(
            current_command(Command::HideRow(0), Some(&row), &now[..2]),
            None
        );
    }

    #[test]
    fn font_dialog_is_single_and_quit_waits_for_it() {
        let mut m = ModalState::default();
        assert!(m.begin_font_dialog());
        assert!(!m.begin_font_dialog(), "a second dialog is refused");
        assert!(!m.request_quit(), "quit waits for the dialog");
        assert!(m.end_font_dialog(), "closing it runs the deferred quit");
        assert!(m.begin_font_dialog());
        assert!(!m.end_font_dialog());
        assert!(m.request_quit(), "no dialog: quit at once");
    }

    #[test]
    fn investigate_runs_next_to_the_current_exe() {
        let exe = Path::new(r"C:\Program Files\Drivecap\drivecap.exe");
        let v = VolumeId(r"\\?\Volume{c}\".into());
        let (path, args) = investigate_command(exe, &v, Some(1_800_000_123));
        assert_eq!(
            path,
            Path::new(r"C:\Program Files\Drivecap\drivecap-investigate.exe")
        );
        assert_eq!(
            args,
            [
                "--volume",
                r"\\?\Volume{c}\",
                "--from-warning",
                "1800000123"
            ]
        );
        let (_, args) = investigate_command(exe, &v, None);
        assert_eq!(args, ["--volume", r"\\?\Volume{c}\"]);
    }

    #[test]
    fn other_menu_commands_pass_through() {
        let ids = ids();
        let now: Vec<_> = ids.iter().collect();
        assert_eq!(
            current_command(Command::Quit, None, &now),
            Some(Command::Quit)
        );
    }
}
