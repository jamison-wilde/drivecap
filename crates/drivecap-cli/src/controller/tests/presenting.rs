//! Quiet-while-presenting tests: no fade-ins while the user presents, a
//! visible card (pinned too) fades out, one catch-up show afterwards.

use super::*;

const LATER: u64 = T0 + 10_000;

fn presenting(c: &mut Controller, on: bool, now: u64) -> Vec<Effect> {
    c.handle(Input::Presenting(on), now)
}

#[test]
fn presenting_suppresses_crossing() {
    let mut c = ctl();
    presenting(&mut c, true, T0);
    sample(&mut c, 14.0, T0);
    assert!(!c.visibility().is_visible());
}

#[test]
fn presenting_hides_a_visible_card() {
    let mut c = ctl();
    sample(&mut c, 14.0, T0);
    tick_through(&mut c, T0, T0 + 1_000);
    presenting(&mut c, true, T0 + 1_000);
    assert_eq!(c.visibility().phase(), Phase::FadingOut);
}

#[test]
fn presenting_hides_a_dire_card() {
    let mut c = ctl();
    sample(&mut c, 1.0, T0);
    tick_through(&mut c, T0, T0 + 1_000);
    presenting(&mut c, true, T0 + 1_000);
    tick_through(&mut c, T0 + 1_000, LATER);
    assert!(!c.visibility().is_visible());
}

#[test]
fn presenting_hides_pinned_card_and_restores_after() {
    let cfg = Config {
        pinned: true,
        ..Config::default()
    };
    let mut c = ctl_with(cfg, true);
    sample(&mut c, 50.0, T0);
    tick_through(&mut c, T0, T0 + 1_000);
    assert!(c.visibility().is_visible(), "precondition: pinned card up");
    presenting(&mut c, true, T0 + 1_000);
    tick_through(&mut c, T0 + 1_000, LATER);
    assert!(!c.visibility().is_visible());
    presenting(&mut c, false, LATER);
    assert!(c.visibility().is_visible());
}

#[test]
fn catch_up_shows_once_after_presenting() {
    let mut c = ctl();
    presenting(&mut c, true, T0);
    sample(&mut c, 14.0, T0);
    tick_through(&mut c, T0, LATER);
    presenting(&mut c, false, LATER);
    assert!(c.visibility().is_visible(), "catch-up");
    let gone = LATER + 20_000;
    tick_through(&mut c, LATER, gone);
    assert!(!c.visibility().is_visible());
    presenting(&mut c, true, gone);
    presenting(&mut c, false, gone + 100);
    assert!(!c.visibility().is_visible(), "only once");
}

#[test]
fn catch_up_skips_an_alert_that_no_longer_applies() {
    let mut c = ctl();
    presenting(&mut c, true, T0);
    sample(&mut c, 14.0, T0);
    sample(&mut c, 50.0, T0 + 1_000);
    presenting(&mut c, false, LATER);
    assert!(!c.visibility().is_visible());
}

#[test]
fn catch_up_shows_an_unreachable_drop() {
    let mut c = Controller::new(Config::default(), true, T0);
    scan(&mut c, vec![nas_info()], T0);
    presenting(&mut c, true, T0);
    let id = nas_info().id;
    c.handle(Input::Sample { id, free: None }, T0);
    assert!(!c.visibility().is_visible());
    presenting(&mut c, false, LATER);
    assert!(c.visibility().is_visible());
}

#[test]
fn tray_click_shows_while_presenting() {
    let mut c = ctl();
    sample(&mut c, 50.0, T0);
    presenting(&mut c, true, T0);
    c.handle(Input::TrayClick, T0 + 10);
    tick_through(&mut c, T0 + 10, T0 + 2_000);
    assert_eq!(c.visibility().phase(), Phase::Holding);
}

#[test]
fn quiet_option_off_ignores_presence() {
    let cfg = Config {
        quiet_when_presenting: false,
        ..Config::default()
    };
    let mut c = ctl_with(cfg, true);
    presenting(&mut c, true, T0);
    sample(&mut c, 14.0, T0);
    assert!(c.visibility().is_visible());
}

#[test]
fn dire_does_not_break_when_presenting() {
    let cfg = Config {
        dire_breaks_snooze: true,
        ..Config::default()
    };
    let mut c = ctl_with(cfg, true);
    sample(&mut c, 14.0, T0);
    let target = SnoozeTarget::Volume(c_id());
    cmd(
        &mut c,
        Command::SnoozeWith(target, SnoozeChoice::OneHour),
        T0,
    );
    tick_through(&mut c, T0, LATER);
    presenting(&mut c, true, LATER);
    sample(&mut c, 1.0, LATER);
    tick_through(&mut c, LATER, LATER + 1_000);
    assert!(!c.visibility().is_visible(), "no break while presenting");
    assert!(c.view(LATER + 1_000).rows[0].snooze_active);
}

#[test]
fn tooltip_notes_quiet_while_presenting() {
    let mut c = ctl();
    sample(&mut c, 50.0, T0);
    presenting(&mut c, true, T0);
    assert_eq!(
        c.tray_state(T0).tooltip,
        "Drivecap — all drives healthy · quiet while presenting"
    );
}

#[test]
fn catch_up_skips_a_crossing_that_recovered_above_its_level() {
    let mut c = ctl();
    sample(&mut c, 12.0, T0); // crosses 15
    tick_through(&mut c, T0, LATER);
    presenting(&mut c, true, LATER);
    sample(&mut c, 9.0, LATER); // crosses 10, missed
    sample(&mut c, 14.0, LATER + 1_000); // back above 10, still at risk
    presenting(&mut c, false, LATER + 2_000);
    assert!(!c.visibility().is_visible());
}

#[test]
fn catch_up_skips_a_volume_snoozed_during_the_presentation() {
    let mut c = ctl();
    presenting(&mut c, true, T0);
    sample(&mut c, 14.0, T0);
    let target = SnoozeTarget::Volume(c_id());
    cmd(
        &mut c,
        Command::SnoozeWith(target, SnoozeChoice::OneHour),
        T0 + 10,
    );
    presenting(&mut c, false, LATER);
    assert!(!c.visibility().is_visible());
}

#[test]
fn snooze_expiring_while_presenting_catches_up_once_after() {
    let mut c = ctl();
    sample(&mut c, 14.0, T0);
    let target = SnoozeTarget::Volume(c_id());
    cmd(
        &mut c,
        Command::SnoozeWith(target, SnoozeChoice::TenMin),
        T0,
    );
    tick_through(&mut c, T0, LATER);
    presenting(&mut c, true, LATER);
    sample(&mut c, 9.0, LATER); // held by the snooze
    let expiry = T0 + 600_000;
    c.handle(Input::Tick, expiry); // replay lands while presenting
    assert!(!c.visibility().is_visible());
    presenting(&mut c, false, expiry + 1_000);
    assert!(c.visibility().is_visible());
    tick_through(&mut c, expiry + 1_000, expiry + 20_000);
    assert!(!c.visibility().is_visible(), "once");
}

#[test]
fn dire_breaks_the_snooze_when_presenting_ends_with_option_on() {
    let cfg = Config {
        dire_breaks_snooze: true,
        ..Config::default()
    };
    let mut c = ctl_with(cfg, true);
    sample(&mut c, 14.0, T0);
    let target = SnoozeTarget::Volume(c_id());
    cmd(
        &mut c,
        Command::SnoozeWith(target, SnoozeChoice::OneHour),
        T0,
    );
    tick_through(&mut c, T0, LATER);
    presenting(&mut c, true, LATER);
    sample(&mut c, 1.0, LATER);
    presenting(&mut c, false, LATER + 1_000);
    assert!(c.visibility().is_visible());
    assert!(!c.visibility().click_through(), "dire pin");
}

#[test]
fn tray_showing_while_quiet_does_not_let_dire_break_the_snooze() {
    let cfg = Config {
        dire_breaks_snooze: true,
        ..Config::default()
    };
    let mut c = ctl_with(cfg, true);
    sample(&mut c, 14.0, T0);
    let target = SnoozeTarget::Volume(c_id());
    cmd(
        &mut c,
        Command::SnoozeWith(target, SnoozeChoice::OneHour),
        T0,
    );
    tick_through(&mut c, T0, LATER);
    presenting(&mut c, true, LATER);
    c.handle(Input::TrayClick, LATER);
    sample(&mut c, 1.0, LATER + 10);
    assert!(c.view(LATER + 10).rows[0].snooze_active, "still snoozed");
}

#[test]
fn quiet_closes_an_open_popup() {
    let mut c = ctl();
    sample(&mut c, 14.0, T0);
    cmd(&mut c, Command::OpenSettingsPopup, T0 + 10);
    let fx = presenting(&mut c, true, T0 + 20);
    assert!(fx.contains(&Effect::ShowPopup(None)));
    assert_eq!(c.popup(), None);
}

#[test]
fn quiet_ends_a_drag() {
    let mut c = ctl();
    sample(&mut c, 14.0, T0);
    c.handle(Input::ButtonDown, T0 + 10);
    let fx = presenting(&mut c, true, T0 + 20);
    assert!(fx.contains(&Effect::CancelDrag));
    assert_eq!(c.visibility().phase(), Phase::FadingOut);
}

#[test]
fn a_drive_already_dire_when_snoozed_is_not_woken_after_presenting() {
    let cfg = Config {
        dire_breaks_snooze: true,
        ..Config::default()
    };
    let mut c = ctl_with(cfg, true);
    sample(&mut c, 1.0, T0);
    let target = SnoozeTarget::Volume(c_id());
    cmd(
        &mut c,
        Command::SnoozeWith(target, SnoozeChoice::OneHour),
        T0,
    );
    tick_through(&mut c, T0, LATER);
    presenting(&mut c, true, LATER);
    presenting(&mut c, false, LATER + 1_000);
    tick_through(&mut c, LATER + 1_000, LATER + 2_000);
    assert!(!c.visibility().is_visible(), "the deliberate snooze holds");
    assert!(c.view(LATER + 2_000).rows[0].snooze_active);
}
