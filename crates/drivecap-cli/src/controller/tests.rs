//! Unit tests for the controller, in their own file so its production
//! and test code each stay under the size caps.

use super::*;
use crate::alerts::Snooze;
use crate::config::GIB;
use crate::volumes::{Bus, DRIVE_FIXED};

const T0: u64 = 1_000_000_000;

fn gb(v: f64) -> u64 {
    (v * GIB as f64) as u64
}

fn c_id() -> VolumeId {
    VolumeId(r"\\?\Volume{c}\".into())
}

fn c_info(letter: &str) -> VolumeInfo {
    VolumeInfo {
        id: c_id(),
        kind: VolumeKind::Local,
        root: format!("{letter}\\"),
        letter: letter.into(),
        label: "Windows".into(),
        removable: false,
    }
}

fn nas_info() -> VolumeInfo {
    VolumeInfo {
        id: VolumeId(r"\\nas\builds".into()),
        kind: VolumeKind::Network,
        root: r"\\nas\builds".into(),
        letter: String::new(),
        label: r"\\nas\builds".into(),
        removable: false,
    }
}

fn raw_of(i: &VolumeInfo) -> RawVolume {
    RawVolume {
        id: i.id.clone(),
        root: i.root.clone(),
        letter: i.letter.clone(),
        label: i.label.clone(),
        drive_type: DRIVE_FIXED,
        bus: Bus::Other,
    }
}

fn scan(c: &mut Controller, vols: Vec<VolumeInfo>, now: u64) -> Vec<Effect> {
    let connected = vols.iter().map(raw_of).collect();
    c.handle(
        Input::VolumesScanned {
            selected: vols,
            connected,
        },
        now,
    )
}

fn ctl_with(cfg: Config, writable: bool) -> Controller {
    let mut c = Controller::new(cfg, writable, T0);
    scan(&mut c, vec![c_info("C:")], T0);
    c
}

fn ctl() -> Controller {
    ctl_with(Config::default(), true)
}

fn sample(c: &mut Controller, free_gb: f64, now: u64) -> Vec<Effect> {
    let free = Some(gb(free_gb));
    c.handle(Input::Sample { id: c_id(), free }, now)
}

fn cmd(c: &mut Controller, cmd: Command, now: u64) -> Vec<Effect> {
    c.handle(Input::Cmd(cmd), now)
}

/// Ticks every 50 ms through `(from, to]`, collecting effects.
fn tick_through(c: &mut Controller, from: u64, to: u64) -> Vec<Effect> {
    let mut fx = Vec::new();
    let mut now = from;
    while now < to {
        now = (now + 50).min(to);
        fx.extend(c.handle(Input::Tick, now));
    }
    fx
}

fn polled_c(fx: &[Effect]) -> bool {
    fx.iter()
        .any(|e| matches!(e, Effect::PollLocal { id, .. } if *id == c_id()))
}

#[test]
fn startup_below_threshold_shows_card() {
    let mut c = ctl();
    let fx = sample(&mut c, 14.5, T0);
    assert!(c.visibility().is_visible());
    assert!(fx.contains(&Effect::Redraw));
}

#[test]
fn healthy_sample_stays_hidden() {
    let mut c = ctl();
    sample(&mut c, 50.0, T0);
    tick_through(&mut c, T0, T0 + 1_000);
    assert!(!c.visibility().is_visible());
}

#[test]
fn polls_scheduled_by_zone() {
    let mut c = ctl();
    let fx = c.handle(Input::Tick, T0);
    assert!(fx.contains(&Effect::PollLocal {
        id: c_id(),
        root: "C:\\".into()
    }));
    sample(&mut c, 50.0, T0);
    assert!(!polled_c(&c.handle(Input::Tick, T0 + 59_999)));
    let t1 = T0 + 60_000;
    assert!(polled_c(&c.handle(Input::Tick, t1)));
    sample(&mut c, 11.0, t1);
    assert!(!polled_c(&c.handle(Input::Tick, t1 + 34_999)));
    assert!(polled_c(&c.handle(Input::Tick, t1 + 35_000)));
}

#[test]
fn network_volume_polls_via_network_effect() {
    let mut c = Controller::new(Config::default(), true, T0);
    scan(&mut c, vec![nas_info()], T0);
    let fx = c.handle(Input::Tick, T0);
    assert!(fx.contains(&Effect::PollNetwork {
        id: nas_info().id,
        root: r"\\nas\builds".into()
    }));
    assert!(!fx.iter().any(|e| matches!(e, Effect::PollLocal { .. })));
}

#[test]
fn dire_pins_and_snooze_unpins() {
    let mut c = ctl();
    let fx = sample(&mut c, 1.0, T0);
    assert!(!c.visibility().click_through(), "dire card is pinned");
    assert!(fx.contains(&Effect::SetClickThrough(false)));
    let fx = cmd(&mut c, Command::SnoozeRow(0), T0 + 1_000);
    assert!(c.visibility().click_through(), "snoozed dire unpins");
    assert!(fx.contains(&Effect::SetClickThrough(true)));
    assert_eq!(
        c.vols.get(&c_id()).unwrap().alert.snooze,
        Snooze::Until {
            at_ms: T0 + 1_000 + 600_000,
            choice: SnoozeChoice::TenMin
        }
    );
}

#[test]
fn header_snooze_all_hides_a_visible_warning_card_at_once() {
    let mut c = ctl();
    sample(&mut c, 11.0, T0);
    tick_through(&mut c, T0, T0 + 1_000);
    assert_eq!(c.visibility().phase(), Phase::Holding);
    cmd(&mut c, Command::SnoozeAll, T0 + 1_000);
    assert_eq!(c.visibility().phase(), Phase::FadingOut);
}

#[test]
fn header_snooze_all_unpins_and_hides_a_dire_card() {
    let mut c = ctl();
    sample(&mut c, 1.0, T0);
    tick_through(&mut c, T0, T0 + 1_000);
    assert!(!c.visibility().click_through(), "dire card is pinned");
    cmd(&mut c, Command::SnoozeAll, T0 + 1_000);
    assert!(c.visibility().click_through(), "snoozed dire unpins");
    assert_eq!(c.visibility().phase(), Phase::FadingOut);
}

#[test]
fn header_zz_waking_all_keeps_the_card_visible() {
    let mut c = ctl();
    sample(&mut c, 11.0, T0);
    cmd(&mut c, Command::SnoozeAll, T0 + 100);
    c.handle(Input::Relaunched, T0 + 2_000);
    tick_through(&mut c, T0 + 2_000, T0 + 2_500);
    assert_eq!(c.visibility().phase(), Phase::Holding);
    cmd(&mut c, Command::SnoozeAll, T0 + 2_500);
    assert!(!c.view(T0 + 2_500).snooze_all_active, "woken");
    assert_eq!(c.visibility().phase(), Phase::Holding);
}

#[test]
fn snooze_with_all_hides_the_card() {
    let mut c = ctl();
    sample(&mut c, 11.0, T0);
    tick_through(&mut c, T0, T0 + 1_000);
    cmd(
        &mut c,
        Command::SnoozeWith(SnoozeTarget::All, SnoozeChoice::OneHour),
        T0 + 1_000,
    );
    assert_eq!(c.visibility().phase(), Phase::FadingOut);
}

#[test]
fn snooze_all_toggles() {
    let mut c = ctl();
    sample(&mut c, 11.0, T0);
    cmd(&mut c, Command::SnoozeAll, T0 + 10);
    assert!(c.view(T0 + 10).snooze_all_active);
    cmd(&mut c, Command::SnoozeAll, T0 + 20);
    assert!(!c.view(T0 + 20).snooze_all_active);
    assert!(!c.vols.get(&c_id()).unwrap().alert.is_snoozed(T0 + 20));
}

#[test]
fn snooze_with_uses_given_choice() {
    let mut c = ctl();
    sample(&mut c, 11.0, T0);
    let target = SnoozeTarget::Volume(c_id());
    cmd(
        &mut c,
        Command::SnoozeWith(target, SnoozeChoice::OneHour),
        T0,
    );
    assert_eq!(
        c.vols.get(&c_id()).unwrap().alert.snooze,
        Snooze::Until {
            at_ms: T0 + 3_600_000,
            choice: SnoozeChoice::OneHour
        }
    );
}

#[test]
fn rescan_removes_vanished_and_ignores_late_sample() {
    let mut c = ctl();
    sample(&mut c, 50.0, T0);
    let fx = scan(&mut c, Vec::new(), T0 + 10);
    assert!(fx.contains(&Effect::Relayout));
    assert!(c.view(T0 + 10).rows.is_empty());
    let fx = sample(&mut c, 1.0, T0 + 20);
    assert!(fx.is_empty(), "late sample produced {fx:?}");
    assert!(!c.visibility().is_visible());
}

#[test]
fn rescan_keeps_alert_state_for_reappearing_id() {
    let mut c = ctl();
    sample(&mut c, 14.5, T0);
    tick_through(&mut c, T0, T0 + 10_000);
    assert!(!c.visibility().is_visible());
    scan(&mut c, vec![c_info("E:")], T0 + 10_000);
    sample(&mut c, 14.5, T0 + 11_000);
    assert!(!c.visibility().is_visible(), "same level re-warned");
    assert_eq!(c.view(T0 + 11_000).rows[0].letter, "E:");
}

#[test]
fn hide_row_disables_and_saves() {
    let mut c = ctl();
    sample(&mut c, 50.0, T0);
    let fx = cmd(&mut c, Command::HideRow(0), T0 + 10);
    assert_eq!(c.config().entry_enabled(&c_id()), Some(false));
    assert_eq!(c.config().volumes[0].label, "C: Windows");
    assert!(fx.contains(&Effect::SaveConfig));
    assert!(c.view(T0 + 10).rows.is_empty());
}

#[test]
fn row_commands_out_of_range_are_noops() {
    let mut c = ctl();
    sample(&mut c, 11.0, T0);
    assert!(cmd(&mut c, Command::HideRow(5), T0).is_empty());
    assert!(cmd(&mut c, Command::SnoozeRow(5), T0).is_empty());
    assert!(c.config().volumes.is_empty());
}

#[test]
fn toggle_volume_flips_watch_and_rescans() {
    let mut c = ctl();
    let (id, label, watched) = c.connected_volumes().remove(0);
    assert_eq!((label.as_str(), watched), ("C: Windows", true));
    let fx = cmd(&mut c, Command::ToggleVolume { id, label }, T0);
    assert_eq!(c.config().entry_enabled(&c_id()), Some(false));
    assert!(fx.contains(&Effect::SaveConfig) && fx.contains(&Effect::Rescan));
}

#[test]
fn not_writable_never_emits_save() {
    let mut c = ctl_with(Config::default(), false);
    sample(&mut c, 50.0, T0);
    let cmds = [
        Command::ToggleMode,
        Command::SetSnoozeChoice(SnoozeChoice::OneHour),
        Command::CommitOpacity(80),
        Command::FontChosen(FontSpec::default()),
        Command::ToggleVolume {
            id: c_id(),
            label: "C: Windows".into(),
        },
        Command::HideRow(0),
    ];
    for k in cmds {
        let fx = cmd(&mut c, k.clone(), T0 + 10);
        assert!(!fx.contains(&Effect::SaveConfig), "{k:?} saved");
    }
}

#[test]
fn tray_click_forces_expanded_then_reverts() {
    let cfg = Config {
        mode: Mode::Minimized,
        ..Config::default()
    };
    let mut c = ctl_with(cfg, true);
    sample(&mut c, 50.0, T0);
    assert!(
        c.view(T0).rows.is_empty(),
        "healthy row hidden when minimized"
    );
    let fx = c.handle(Input::TrayClick, T0 + 10);
    assert_eq!(c.view(T0 + 10).mode, Mode::Expanded);
    assert_eq!(c.view(T0 + 10).rows.len(), 1);
    assert!(fx.contains(&Effect::Relayout));
    let fx = tick_through(&mut c, T0 + 10, T0 + 10_000);
    assert!(!c.visibility().is_visible());
    assert_eq!(c.view(T0 + 10_000).mode, Mode::Minimized);
    assert!(fx.contains(&Effect::Relayout));
}

#[test]
fn chevron_on_tray_shown_card_minimizes_it() {
    let mut c = ctl();
    sample(&mut c, 50.0, T0);
    c.handle(Input::TrayClick, T0 + 10);
    assert_eq!(c.view(T0 + 10).mode, Mode::Expanded);
    let fx = cmd(&mut c, Command::ToggleMode, T0 + 300);
    assert_eq!(c.view(T0 + 300).mode, Mode::Minimized);
    assert_eq!(c.config().mode, Mode::Minimized);
    assert!(fx.contains(&Effect::SaveConfig) && fx.contains(&Effect::Relayout));
    cmd(&mut c, Command::ToggleMode, T0 + 400);
    assert_eq!(c.view(T0 + 400).mode, Mode::Expanded);
    assert_eq!(c.config().mode, Mode::Expanded);
}

#[test]
fn chevron_on_tray_forced_minimized_config_keeps_expanded_as_shown() {
    // Config minimized, tray forces expanded: the user sees expanded,
    // so one press must minimize (not flip config to expanded).
    let cfg = Config {
        mode: Mode::Minimized,
        ..Config::default()
    };
    let mut c = ctl_with(cfg, true);
    sample(&mut c, 50.0, T0);
    c.handle(Input::TrayClick, T0 + 10);
    cmd(&mut c, Command::ToggleMode, T0 + 300);
    assert_eq!(c.view(T0 + 300).mode, Mode::Minimized);
    assert_eq!(c.config().mode, Mode::Minimized);
}

#[test]
fn force_expanded_clears_at_hidden_and_returns_on_next_tray_show() {
    let cfg = Config {
        mode: Mode::Minimized,
        ..Config::default()
    };
    let mut c = ctl_with(cfg, true);
    sample(&mut c, 50.0, T0);
    c.handle(Input::TrayClick, T0 + 10);
    cmd(&mut c, Command::ToggleMode, T0 + 300);
    cmd(&mut c, Command::ToggleMode, T0 + 400);
    assert_eq!(c.config().mode, Mode::Expanded);
    cmd(&mut c, Command::ToggleMode, T0 + 500);
    assert_eq!(c.config().mode, Mode::Minimized);
    tick_through(&mut c, T0 + 500, T0 + 20_000);
    assert!(!c.visibility().is_visible());
    assert_eq!(c.view(T0 + 20_000).mode, Mode::Minimized);
    c.handle(Input::TrayClick, T0 + 20_010);
    assert_eq!(c.view(T0 + 20_010).mode, Mode::Expanded);
}

#[test]
fn tray_click_while_visible_hides() {
    let mut c = ctl();
    c.handle(Input::TrayClick, T0);
    tick_through(&mut c, T0, T0 + 300);
    assert_eq!(c.visibility().phase(), Phase::Holding);
    c.handle(Input::TrayClick, T0 + 300);
    assert_eq!(c.visibility().phase(), Phase::FadingOut);
    tick_through(&mut c, T0 + 300, T0 + 1_000);
    assert!(!c.visibility().is_visible());
}

#[test]
fn relaunch_while_visible_stays_visible_and_re_holds() {
    let mut c = ctl();
    c.handle(Input::TrayClick, T0);
    tick_through(&mut c, T0, T0 + 5_000);
    assert_eq!(c.visibility().phase(), Phase::Holding);
    c.handle(Input::Relaunched, T0 + 5_000);
    // The first hold (200 ms fade + 6 s) would end at 6.2 s; the
    // relaunch re-holds 6 s from 5 s.
    tick_through(&mut c, T0 + 5_000, T0 + 10_000);
    assert_eq!(c.visibility().phase(), Phase::Holding);
    assert_eq!(c.alpha(T0 + 10_000), 255);
}

#[test]
fn relaunch_while_hidden_shows_forced_expanded() {
    let mut c = ctl();
    assert!(!c.visibility().is_visible());
    c.handle(Input::Relaunched, T0);
    assert!(c.visibility().is_visible());
    assert!(c.visibility().tray_forced());
    tick_through(&mut c, T0, T0 + 300);
    assert_eq!(c.alpha(T0 + 300), 255);
}

#[test]
fn relaunch_while_fading_out_shows_again() {
    let mut c = ctl();
    c.handle(Input::TrayClick, T0);
    tick_through(&mut c, T0, T0 + 300);
    c.handle(Input::TrayClick, T0 + 300);
    assert_eq!(c.visibility().phase(), Phase::FadingOut);
    c.handle(Input::Relaunched, T0 + 400);
    assert_eq!(c.visibility().phase(), Phase::FadingIn);
}

#[test]
fn opacity_preview_and_commit() {
    let mut c = ctl();
    sample(&mut c, 14.5, T0);
    tick_through(&mut c, T0, T0 + 300);
    assert_eq!(c.alpha(T0 + 300), 127, "idle 50 %");
    let fx = cmd(&mut c, Command::OpenOpacityPopup, T0 + 300);
    assert_eq!(c.popup(), Some(Popup::Opacity));
    assert!(fx.contains(&Effect::ShowPopup(Some(Popup::Opacity))));
    cmd(&mut c, Command::SetOpacityPreview(80), T0 + 400);
    assert_eq!(c.alpha(T0 + 400), 204, "preview 80 %");
    assert_eq!(c.config().idle_opacity_pct, 50, "preview does not commit");
    let fx = cmd(&mut c, Command::CommitOpacity(80), T0 + 500);
    assert_eq!(c.config().idle_opacity_pct, 80);
    assert!(fx.contains(&Effect::SaveConfig));
    assert!(fx.contains(&Effect::ShowPopup(None)));
    assert_eq!(c.popup(), None);
}

#[test]
fn close_popups_discards_preview_without_saving() {
    let mut c = ctl();
    cmd(&mut c, Command::OpenOpacityPopup, T0);
    cmd(&mut c, Command::SetOpacityPreview(90), T0);
    let fx = cmd(&mut c, Command::ClosePopups, T0 + 10);
    assert_eq!(c.popup(), None);
    assert_eq!(c.config().idle_opacity_pct, 50);
    assert!(fx.contains(&Effect::ShowPopup(None)));
    assert!(!fx.contains(&Effect::SaveConfig));
}

#[test]
fn commit_opacity_rounds_and_clamps() {
    let mut c = ctl();
    cmd(&mut c, Command::CommitOpacity(83), T0);
    assert_eq!(c.config().idle_opacity_pct, 85);
    cmd(&mut c, Command::CommitOpacity(3), T0);
    assert_eq!(c.config().idle_opacity_pct, 20);
    cmd(&mut c, Command::CommitOpacity(250), T0);
    assert_eq!(c.config().idle_opacity_pct, 100);
}

#[test]
fn config_reload_reapplies_rules() {
    let mut c = ctl();
    sample(&mut c, 50.0, T0);
    let mut cfg = Config::default();
    cfg.defaults.threshold_gb = 100.0;
    let fx = c.handle(Input::ConfigReloaded(cfg), T0 + 10);
    assert!(fx.contains(&Effect::Rescan) && fx.contains(&Effect::Relayout));
    sample(&mut c, 50.0, T0 + 20);
    assert_eq!(c.vols.get(&c_id()).unwrap().alert.zone, Zone::Warning);
}

#[test]
fn config_reload_makes_unwritable_config_writable() {
    let mut c = ctl_with(Config::default(), false);
    c.handle(Input::ConfigReloaded(Config::default()), T0);
    let fx = cmd(&mut c, Command::ToggleMode, T0);
    assert!(fx.contains(&Effect::SaveConfig));
}

#[test]
fn tooltip_text_variants() {
    let mut c = ctl();
    let s = c.tray_state(T0);
    assert_eq!(s.tooltip, "Drivecap — all drives healthy");
    assert_eq!((s.dot, s.all_snoozed), (Dot::Muted, false));
    let fx = sample(&mut c, 14.8, T0);
    assert!(fx.contains(&Effect::UpdateTray));
    let s = c.tray_state(T0);
    assert_eq!(s.tooltip, "Drivecap — C: 14.8 GB free");
    assert_eq!(s.dot, Dot::Warning);
    cmd(&mut c, Command::SnoozeAll, T0);
    let s = c.tray_state(T0);
    assert_eq!(s.tooltip, "Drivecap — snoozed");
    assert!(s.all_snoozed);
}

#[test]
fn tooltip_uses_label_for_letterless_volume() {
    let mut c = Controller::new(Config::default(), true, T0);
    scan(&mut c, vec![nas_info()], T0);
    let free = Some(gb(1.0));
    c.handle(
        Input::Sample {
            id: nas_info().id,
            free,
        },
        T0,
    );
    let s = c.tray_state(T0);
    assert_eq!(s.tooltip, r"Drivecap — \\nas\builds 1.0 GB free");
    assert_eq!(s.dot, Dot::DireAccent);
}

#[test]
fn anim_rate_off_when_hidden() {
    let mut c = ctl();
    let fx = sample(&mut c, 14.5, T0);
    assert!(fx.contains(&Effect::SetAnim(AnimRate::Fast16)));
    let fx = tick_through(&mut c, T0, T0 + 1_000);
    assert!(fx.contains(&Effect::SetAnim(AnimRate::Slow50)));
    let fx = tick_through(&mut c, T0 + 1_000, T0 + 10_000);
    assert!(!c.visibility().is_visible());
    assert!(fx.contains(&Effect::SetAnim(AnimRate::Off)));
    assert_eq!(c.anim_rate(T0 + 10_000), AnimRate::Off);
}

#[test]
fn tick_requests_rescan_every_five_minutes() {
    let mut c = ctl();
    assert!(
        !c.handle(Input::Tick, T0 + 299_999)
            .contains(&Effect::Rescan)
    );
    assert!(
        c.handle(Input::Tick, T0 + 300_000)
            .contains(&Effect::Rescan)
    );
    assert!(
        !c.handle(Input::Tick, T0 + 300_050)
            .contains(&Effect::Rescan)
    );
}

#[test]
fn simple_commands_map_to_effects() {
    let mut c = ctl();
    assert_eq!(
        cmd(&mut c, Command::ChangeFont, T0),
        [Effect::ShowFontDialog]
    );
    assert_eq!(cmd(&mut c, Command::EditConfig, T0), [Effect::OpenConfig]);
    assert_eq!(cmd(&mut c, Command::Quit, T0), [Effect::Quit]);
    let fx = cmd(&mut c, Command::ToggleMode, T0);
    assert_eq!(c.config().mode, Mode::Minimized);
    assert!(fx.contains(&Effect::SaveConfig) && fx.contains(&Effect::Relayout));
}
#[test]
fn hidden_row_shows_unwatched_and_toggle_re_enables() {
    let mut c = ctl();
    sample(&mut c, 50.0, T0);
    cmd(&mut c, Command::HideRow(0), T0);
    let (id, label, watched) = c.connected_volumes().remove(0);
    assert!(!watched, "hidden volume still checked in Volumes ▸");
    cmd(&mut c, Command::ToggleVolume { id, label }, T0);
    assert_eq!(c.config().entry_enabled(&c_id()), Some(true));
}

#[test]
fn rescan_selecting_volume_marks_it_watched() {
    let mut c = Controller::new(Config::default(), true, T0);
    let raw = raw_of(&c_info("C:"));
    c.handle(
        Input::VolumesScanned {
            selected: Vec::new(),
            connected: vec![raw],
        },
        T0,
    );
    assert!(!c.connected_volumes()[0].2);
    scan(&mut c, vec![c_info("C:")], T0 + 10);
    assert!(c.connected_volumes()[0].2);
}

#[test]
fn folder_mounted_volume_is_named_by_its_path_in_the_volumes_menu() {
    let mut c = Controller::new(Config::default(), true, T0);
    let dev = VolumeInfo {
        id: VolumeId(r"\\?\Volume{d}\".into()),
        root: r"C:\dev\".into(),
        letter: String::new(),
        label: r"C:\dev".into(),
        ..c_info("C:")
    };
    scan(&mut c, vec![c_info("C:"), dev], T0);
    let labels: Vec<String> = c.connected_volumes().into_iter().map(|v| v.1).collect();
    assert_eq!(labels, ["C: Windows", r"C:\dev"]);
}

#[test]
fn toggle_volume_enables_connected_but_unselected() {
    let mut c = Controller::new(Config::default(), true, T0);
    let raw = raw_of(&c_info("C:"));
    c.handle(
        Input::VolumesScanned {
            selected: Vec::new(),
            connected: vec![raw],
        },
        T0,
    );
    let (id, label, watched) = c.connected_volumes().remove(0);
    assert!(!watched);
    let fx = cmd(&mut c, Command::ToggleVolume { id, label }, T0);
    assert_eq!(c.config().entry_enabled(&c_id()), Some(true));
    assert!(fx.contains(&Effect::SaveConfig) && fx.contains(&Effect::Rescan));
}

#[test]
fn config_reload_polls_on_next_tick() {
    let mut c = ctl();
    c.handle(Input::Tick, T0);
    sample(&mut c, 50.0, T0);
    c.handle(Input::ConfigReloaded(Config::default()), T0 + 10);
    assert!(polled_c(&c.handle(Input::Tick, T0 + 20)));
}

#[test]
fn tooltip_names_unreachable_volume() {
    let mut c = Controller::new(Config::default(), true, T0);
    scan(&mut c, vec![nas_info()], T0);
    c.handle(
        Input::Sample {
            id: nas_info().id,
            free: None,
        },
        T0,
    );
    let s = c.tray_state(T0);
    assert_eq!(s.tooltip, r"Drivecap — \\nas\builds unreachable");
    assert_eq!((s.dot, s.all_snoozed), (Dot::Muted, false));
}

#[test]
fn became_unreachable_shows_card() {
    let mut c = Controller::new(Config::default(), true, T0);
    scan(&mut c, vec![nas_info()], T0);
    let id = nas_info().id;
    c.handle(Input::Sample { id, free: None }, T0);
    assert!(c.visibility().is_visible());
}

#[test]
fn dire_snooze_expiry_re_pins_and_shows() {
    let mut c = ctl();
    sample(&mut c, 1.0, T0);
    cmd(&mut c, Command::SnoozeRow(0), T0);
    tick_through(&mut c, T0, T0 + 20_000);
    assert!(!c.visibility().is_visible());
    c.handle(Input::Tick, T0 + 600_000);
    assert!(c.visibility().is_visible());
    assert!(!c.visibility().click_through(), "re-pinned");
}

#[test]
fn repeat_input_does_not_re_emit_state_effects() {
    let mut c = ctl();
    sample(&mut c, 1.0, T0);
    let fx = sample(&mut c, 1.0, T0);
    assert!(!fx.iter().any(|e| matches!(e, Effect::SetClickThrough(_))));
    assert!(!fx.contains(&Effect::UpdateTray));
}

#[test]
fn dire_halo_animates_at_33ms_once_the_fade_in_ends() {
    let mut c = ctl();
    let fx = sample(&mut c, 1.0, T0);
    assert!(
        fx.contains(&Effect::SetAnim(AnimRate::Fast16)),
        "fade-in ramp"
    );
    let fx = tick_through(&mut c, T0, T0 + 1_000);
    assert!(fx.contains(&Effect::SetAnim(AnimRate::Halo33)));
    assert_eq!(c.anim_rate(T0 + 1_000), AnimRate::Halo33);
}

#[test]
fn config_reload_refreshes_the_tray() {
    let mut c = ctl();
    sample(&mut c, 50.0, T0);
    let fx = c.handle(Input::ConfigReloaded(Config::default()), T0 + 10);
    assert!(
        fx.contains(&Effect::UpdateTray),
        "colour overrides may have changed"
    );
}

fn pinned_cfg() -> Config {
    Config {
        pinned: true,
        ..Config::default()
    }
}

#[test]
fn toggle_pin_flips_config_and_saves() {
    let mut c = ctl();
    let fx = cmd(&mut c, Command::TogglePin, T0 + 10);
    assert!(c.config().pinned && c.view(T0 + 10).pinned);
    assert!(fx.contains(&Effect::SaveConfig) && fx.contains(&Effect::Redraw));
    cmd(&mut c, Command::TogglePin, T0 + 20);
    assert!(!c.config().pinned && !c.view(T0 + 20).pinned);
}

#[test]
fn toggle_pin_keeps_a_showing_card_up() {
    let mut c = ctl();
    sample(&mut c, 11.0, T0);
    cmd(&mut c, Command::TogglePin, T0 + 1_000);
    tick_through(&mut c, T0 + 1_000, T0 + 60_000);
    assert_eq!(c.visibility().phase(), Phase::Holding);
}

#[test]
fn startup_pinned_shows_the_card() {
    let c = ctl_with(pinned_cfg(), true);
    assert!(c.visibility().is_visible() && c.visibility().user_pinned());
}

#[test]
fn snooze_all_does_not_hide_a_pinned_card() {
    let mut c = ctl_with(pinned_cfg(), true);
    sample(&mut c, 11.0, T0);
    tick_through(&mut c, T0, T0 + 1_000);
    cmd(&mut c, Command::SnoozeAll, T0 + 1_000);
    assert_eq!(c.visibility().phase(), Phase::Holding);
}

#[test]
fn tray_click_on_pinned_card_shows_forced_expanded() {
    let cfg = Config {
        mode: Mode::Minimized,
        ..pinned_cfg()
    };
    let mut c = ctl_with(cfg, true);
    tick_through(&mut c, T0, T0 + 1_000);
    c.handle(Input::TrayClick, T0 + 1_000);
    assert_eq!(c.visibility().phase(), Phase::Holding);
    assert!(c.visibility().tray_forced());
    assert_eq!(c.view(T0 + 1_000).mode, Mode::Expanded);
}

#[test]
fn config_reload_unpins() {
    let mut c = ctl_with(pinned_cfg(), true);
    tick_through(&mut c, T0, T0 + 1_000);
    c.handle(Input::ConfigReloaded(Config::default()), T0 + 1_000);
    assert!(!c.visibility().user_pinned());
    tick_through(&mut c, T0 + 1_000, T0 + 10_000);
    assert!(!c.visibility().is_visible());
}

#[test]
fn tray_expansion_on_pinned_card_ends_with_the_hold() {
    let cfg = Config {
        mode: Mode::Minimized,
        ..pinned_cfg()
    };
    let mut c = ctl_with(cfg, true);
    tick_through(&mut c, T0, T0 + 1_000);
    c.handle(Input::TrayClick, T0 + 1_000);
    tick_through(&mut c, T0 + 1_000, T0 + 6_900);
    assert_eq!(c.view(T0 + 6_900).mode, Mode::Expanded);
    let fx = tick_through(&mut c, T0 + 6_900, T0 + 7_500);
    assert_eq!(c.view(T0 + 7_500).mode, Mode::Minimized);
    assert!(fx.contains(&Effect::Relayout));
}

#[test]
fn tray_expansion_on_pinned_card_waits_for_the_cursor_to_leave() {
    let cfg = Config {
        mode: Mode::Minimized,
        ..pinned_cfg()
    };
    let mut c = ctl_with(cfg, true);
    tick_through(&mut c, T0, T0 + 1_000);
    c.handle(Input::TrayClick, T0 + 1_000);
    c.handle(Input::Cursor { inside: true }, T0 + 6_000);
    c.handle(Input::Cursor { inside: true }, T0 + 6_200);
    tick_through(&mut c, T0 + 6_200, T0 + 9_000);
    assert_eq!(c.view(T0 + 9_000).mode, Mode::Expanded, "hovered");
    c.handle(Input::Cursor { inside: false }, T0 + 9_000);
    tick_through(&mut c, T0 + 9_000, T0 + 11_900);
    assert_eq!(c.view(T0 + 11_900).mode, Mode::Expanded, "lingering");
    tick_through(&mut c, T0 + 11_900, T0 + 12_500);
    assert_eq!(c.view(T0 + 12_500).mode, Mode::Minimized);
}

#[test]
fn tray_expansion_on_pinned_card_holds_while_the_cursor_is_arriving() {
    let cfg = Config {
        mode: Mode::Minimized,
        ..pinned_cfg()
    };
    let mut c = ctl_with(cfg, true);
    tick_through(&mut c, T0, T0 + 1_000);
    c.handle(Input::TrayClick, T0 + 1_000);
    tick_through(&mut c, T0 + 1_000, T0 + 6_950);
    // Cursor lands just before the hold ends (T0 + 7_000); not yet rested.
    c.handle(Input::Cursor { inside: true }, T0 + 6_950);
    tick_through(&mut c, T0 + 6_950, T0 + 7_050);
    assert_eq!(c.view(T0 + 7_050).mode, Mode::Expanded);
}

#[test]
fn pinned_card_at_rest_polls_at_100ms() {
    let mut c = ctl_with(pinned_cfg(), true);
    let fx = tick_through(&mut c, T0, T0 + 1_000);
    assert!(fx.contains(&Effect::SetAnim(AnimRate::Rest100)));
    assert_eq!(c.anim_rate(T0 + 1_000), AnimRate::Rest100);
}

#[test]
fn pinned_card_polls_at_50ms_while_the_cursor_is_on_it() {
    let mut c = ctl_with(pinned_cfg(), true);
    tick_through(&mut c, T0, T0 + 1_000);
    let fx = c.handle(Input::Cursor { inside: true }, T0 + 1_000);
    assert!(fx.contains(&Effect::SetAnim(AnimRate::Slow50)));
}

#[test]
fn unpinned_holding_card_keeps_50ms() {
    let mut c = ctl();
    sample(&mut c, 11.0, T0);
    tick_through(&mut c, T0, T0 + 1_000);
    assert_eq!(c.anim_rate(T0 + 1_000), AnimRate::Slow50);
}

#[test]
fn snooze_all_on_dire_pinned_card_keeps_it_at_rest() {
    let mut c = ctl_with(pinned_cfg(), true);
    sample(&mut c, 1.0, T0);
    tick_through(&mut c, T0, T0 + 1_000);
    assert!(!c.visibility().click_through(), "dire pin");
    cmd(&mut c, Command::SnoozeAll, T0 + 1_000);
    tick_through(&mut c, T0 + 1_000, T0 + 10_000);
    assert_eq!(c.visibility().phase(), Phase::Holding);
    assert!(c.visibility().click_through());
    assert_eq!(c.alpha(T0 + 10_000), 127);
}

#[test]
fn unpin_during_fade_in_still_hides() {
    let mut c = ctl();
    c.handle(Input::ConfigReloaded(pinned_cfg()), T0 + 10);
    assert_eq!(c.visibility().phase(), Phase::FadingIn);
    c.handle(Input::ConfigReloaded(Config::default()), T0 + 100);
    tick_through(&mut c, T0 + 100, T0 + 10_000);
    assert!(!c.visibility().is_visible());
}

#[test]
fn config_reload_pins() {
    let mut c = ctl();
    c.handle(Input::ConfigReloaded(pinned_cfg()), T0 + 10);
    assert!(c.visibility().is_visible() && c.visibility().user_pinned());
}

/// C: and the NAS, both sampled healthy at `t` (next checks at `t + 60 s`).
fn ctl_with_nas(t: u64) -> Controller {
    let mut c = Controller::new(Config::default(), true, T0);
    scan(&mut c, vec![c_info("C:"), nas_info()], T0);
    c.handle(Input::Tick, T0);
    for id in [c_id(), nas_info().id] {
        c.handle(
            Input::Sample {
                id,
                free: Some(gb(50.0)),
            },
            t,
        );
    }
    c
}

#[test]
fn countdown_shows_the_soonest_check_including_network() {
    let mut c = ctl_with_nas(T0);
    sample(&mut c, 50.0, T0 + 20_000); // C: next at T0 + 80 s; NAS stays T0 + 60 s.
    c.handle(Input::Relaunched, T0 + 20_000);
    assert_eq!(c.view(T0 + 20_000).countdown.as_deref(), Some("40s"));
}

#[test]
fn countdown_is_absent_while_the_card_is_hidden() {
    let mut c = ctl();
    sample(&mut c, 50.0, T0);
    assert!(!c.visibility().is_visible());
    assert_eq!(c.view(T0).countdown, None);
}

#[test]
fn check_now_polls_every_volume_at_once() {
    let mut c = ctl_with_nas(T0);
    let fx = cmd(&mut c, Command::CheckNow, T0 + 1_000);
    assert!(polled_c(&fx));
    assert!(fx.contains(&Effect::PollNetwork {
        id: nas_info().id,
        root: r"\\nas\builds".into()
    }));
}

#[test]
fn check_now_restarts_the_countdown_from_the_new_samples() {
    let mut c = ctl_with_nas(T0);
    c.handle(Input::Relaunched, T0);
    cmd(&mut c, Command::CheckNow, T0 + 30_000);
    sample(&mut c, 50.0, T0 + 30_000);
    let nas = Input::Sample {
        id: nas_info().id,
        free: Some(gb(50.0)),
    };
    c.handle(nas, T0 + 30_000);
    assert_eq!(c.view(T0 + 30_000).countdown.as_deref(), Some("1m"));
}

#[test]
fn countdown_redraws_only_when_its_second_changes() {
    let mut c = ctl();
    sample(&mut c, 50.0, T0);
    c.handle(Input::Relaunched, T0);
    tick_through(&mut c, T0, T0 + 1_000); // fade-in done, holding
    let fx = tick_through(&mut c, T0 + 1_000, T0 + 1_950);
    assert!(!fx.contains(&Effect::Redraw), "{fx:?}");
    let fx = c.handle(Input::Tick, T0 + 2_000);
    assert!(fx.contains(&Effect::Redraw));
}
