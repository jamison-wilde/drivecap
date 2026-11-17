//! Snooze-all as a quiet window: every alert is muted for its duration,
//! including drives that were healthy when Zz was pressed, and one
//! catch-up show follows when it ends.

use super::*;

const LATER: u64 = T0 + 10_000;

fn d_id() -> VolumeId {
    VolumeId(r"\\?\Volume{d}\".into())
}

fn sample_d(c: &mut Controller, free_gb: f64, now: u64) {
    let free = Some(gb(free_gb));
    c.handle(Input::Sample { id: d_id(), free }, now);
}

/// C: warning (14 GB) and D: healthy (50 GB); Zz pressed at `T0`, card
/// faded out by `LATER`.
fn snoozed_all(cfg: Config) -> Controller {
    let mut c = Controller::new(cfg, true, T0);
    let d = VolumeInfo {
        id: d_id(),
        ..c_info("D:")
    };
    scan(&mut c, vec![c_info("C:"), d], T0);
    sample(&mut c, 14.0, T0);
    sample_d(&mut c, 50.0, T0);
    cmd(&mut c, Command::SnoozeAll, T0);
    tick_through(&mut c, T0, LATER);
    assert!(!c.visibility().is_visible(), "precondition: hidden");
    c
}

#[test]
fn snooze_all_silences_a_new_crossing_on_a_healthy_drive() {
    let mut c = snoozed_all(Config::default());
    sample_d(&mut c, 19.0, LATER);
    assert!(!c.visibility().is_visible());
    let v = c.view(LATER);
    assert!(v.snooze_all_active);
    assert_eq!(v.title, "Snoozed");
}

#[test]
fn snooze_all_expiry_catches_up_once() {
    let mut c = snoozed_all(Config::default());
    sample(&mut c, 50.0, LATER); // C: recovers: only D:'s crossing is owed
    sample_d(&mut c, 19.0, LATER);
    let end = T0 + 600_000;
    tick_through(&mut c, LATER, end);
    assert!(c.visibility().is_visible(), "catch-up at expiry");
    assert!(!c.view(end).snooze_all_active);
    tick_through(&mut c, end, end + 20_000);
    assert!(!c.visibility().is_visible(), "shown once");
}

#[test]
fn snooze_all_catch_up_skips_what_recovered() {
    let mut c = snoozed_all(Config::default());
    sample_d(&mut c, 19.0, LATER);
    sample_d(&mut c, 50.0, LATER + 1_000);
    // C:'s own snooze expires too and replays its reminder; mute that by
    // letting C: recover as well.
    sample(&mut c, 50.0, LATER + 1_000);
    tick_through(&mut c, LATER + 1_000, T0 + 600_000);
    assert!(!c.visibility().is_visible());
}

#[test]
fn waking_all_ends_the_window() {
    let mut c = snoozed_all(Config::default());
    cmd(&mut c, Command::SnoozeAll, LATER);
    assert!(!c.view(LATER).snooze_all_active);
    tick_through(&mut c, LATER, LATER + 20_000);
    sample_d(&mut c, 19.0, LATER + 20_000);
    assert!(c.visibility().is_visible());
}

#[test]
fn next_threshold_window_ends_at_the_next_crossing() {
    let cfg = Config {
        snooze: SnoozeChoice::NextLevel,
        ..Config::default()
    };
    let mut c = snoozed_all(cfg);
    sample_d(&mut c, 19.0, LATER);
    assert!(c.visibility().is_visible());
    assert!(!c.view(LATER).snooze_all_active);
}

#[test]
fn dire_breaks_the_window_when_option_on() {
    let cfg = Config {
        dire_breaks_snooze: true,
        ..Config::default()
    };
    let mut c = snoozed_all(cfg);
    sample_d(&mut c, 1.0, LATER);
    assert!(c.visibility().is_visible());
}

#[test]
fn zz_with_nothing_at_risk_still_snoozes() {
    let mut c = ctl();
    sample(&mut c, 50.0, T0);
    cmd(&mut c, Command::SnoozeAll, T0);
    assert_eq!(c.view(T0).title, "Snoozed");
    sample(&mut c, 14.0, T0 + 1_000);
    assert!(!c.visibility().is_visible());
}

#[test]
fn snooze_all_keeps_a_new_dire_drive_quiet() {
    let mut c = snoozed_all(Config::default());
    sample_d(&mut c, 1.0, LATER);
    tick_through(&mut c, LATER, LATER + 1_000);
    assert!(!c.visibility().is_visible(), "no dire pin in the window");
    assert_eq!(c.tray_state(LATER + 1_000).dot, Dot::DireAccent);
}

#[test]
fn dire_break_during_the_window_pins_the_card() {
    let cfg = Config {
        dire_breaks_snooze: true,
        ..Config::default()
    };
    let mut c = snoozed_all(cfg);
    sample_d(&mut c, 1.0, LATER);
    tick_through(&mut c, LATER, LATER + 1_000);
    assert!(c.visibility().is_visible());
    assert!(!c.visibility().click_through(), "dire pin");
}

#[test]
fn next_threshold_window_closed_by_a_crossing_while_presenting_catches_up_after() {
    let cfg = Config {
        snooze: SnoozeChoice::NextLevel,
        ..Config::default()
    };
    let mut c = snoozed_all(cfg);
    c.handle(Input::Presenting(true), LATER);
    sample_d(&mut c, 19.0, LATER);
    assert!(!c.visibility().is_visible());
    c.handle(Input::Presenting(false), LATER + 1_000);
    assert!(
        c.visibility().is_visible(),
        "caught up once presenting ends"
    );
    assert!(!c.view(LATER + 1_000).snooze_all_active);
}

#[test]
fn next_threshold_window_with_nothing_at_risk_is_capped_at_an_hour() {
    let cfg = Config {
        snooze: SnoozeChoice::NextLevel,
        ..Config::default()
    };
    let mut c = ctl_with(cfg, true);
    sample(&mut c, 50.0, T0);
    cmd(&mut c, Command::SnoozeAll, T0);
    c.handle(Input::Tick, T0 + 3_599_999);
    assert!(c.view(T0 + 3_599_999).snooze_all_active);
    c.handle(Input::Tick, T0 + 3_600_000);
    assert!(!c.view(T0 + 3_600_000).snooze_all_active);
}

fn dire_breaks() -> Config {
    Config {
        dire_breaks_snooze: true,
        ..Config::default()
    }
}

#[test]
fn zz_then_dire_while_presenting_breaks_through_when_presenting_ends() {
    let mut c = snoozed_all(dire_breaks());
    c.handle(Input::Presenting(true), LATER);
    sample(&mut c, 1.0, LATER); // C: was snoozed by Zz
    c.handle(Input::Presenting(false), LATER + 1_000);
    assert!(c.visibility().is_visible());
    assert!(!c.visibility().click_through(), "dire pin");
    assert!(!c.view(LATER + 1_000).snooze_all_active, "window closed");
}

#[test]
fn zz_then_dire_on_a_drive_healthy_at_zz_breaks_through_when_presenting_ends() {
    let mut c = snoozed_all(dire_breaks());
    c.handle(Input::Presenting(true), LATER);
    sample_d(&mut c, 1.0, LATER);
    c.handle(Input::Presenting(false), LATER + 1_000);
    assert!(c.visibility().is_visible());
    assert!(!c.visibility().click_through(), "dire pin");
    assert!(!c.view(LATER + 1_000).snooze_all_active, "window closed");
}

#[test]
fn zz_then_dire_while_presenting_stays_quiet_with_the_option_off() {
    let mut c = snoozed_all(Config::default());
    c.handle(Input::Presenting(true), LATER);
    sample_d(&mut c, 1.0, LATER);
    c.handle(Input::Presenting(false), LATER + 1_000);
    tick_through(&mut c, LATER + 1_000, LATER + 2_000);
    assert!(!c.visibility().is_visible());
    assert!(c.view(LATER + 2_000).snooze_all_active);
}
