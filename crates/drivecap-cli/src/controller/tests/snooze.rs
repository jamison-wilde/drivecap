//! Snooze-holds tests: timed snoozes outlast crossings and dire entry,
//! snooze-all silences unreachable drops, and the `direBreaksSnooze` option.

use super::*;

const LATER: u64 = T0 + 10_000;

/// C: warning at 14 GB, snoozed with `choice`, card faded out by `LATER`.
fn snoozed_with(cfg: Config, choice: SnoozeChoice) -> Controller {
    let mut c = ctl_with(cfg, true);
    sample(&mut c, 14.0, T0);
    let target = SnoozeTarget::Volume(c_id());
    cmd(&mut c, Command::SnoozeWith(target, choice), T0);
    tick_through(&mut c, T0, LATER);
    assert!(!c.visibility().is_visible(), "precondition: hidden");
    c
}

fn snoozed(choice: SnoozeChoice) -> Controller {
    snoozed_with(Config::default(), choice)
}

#[test]
fn timed_snooze_survives_crossing() {
    let mut c = snoozed(SnoozeChoice::TenMin);
    sample(&mut c, 9.0, LATER);
    assert!(!c.visibility().is_visible());
}

#[test]
fn timed_snooze_survives_dire_entry() {
    let mut c = snoozed(SnoozeChoice::OneHour);
    sample(&mut c, 1.0, LATER);
    tick_through(&mut c, LATER, LATER + 1_000);
    assert!(!c.visibility().is_visible(), "no show, no dire pin");
}

#[test]
fn crossing_during_snooze_shows_when_snooze_ends() {
    let mut c = snoozed(SnoozeChoice::TenMin);
    sample(&mut c, 9.0, LATER);
    c.handle(Input::Tick, T0 + 600_000);
    assert!(c.visibility().is_visible());
}

#[test]
fn next_threshold_snooze_still_wakes_on_crossing() {
    let mut c = snoozed(SnoozeChoice::NextLevel);
    sample(&mut c, 9.0, LATER);
    assert!(c.visibility().is_visible());
}

#[test]
fn snooze_all_silences_unreachable() {
    let mut c = Controller::new(Config::default(), true, T0);
    scan(&mut c, vec![c_info("C:"), nas_info()], T0);
    sample(&mut c, 14.0, T0);
    let nas = |free| Input::Sample {
        id: nas_info().id,
        free,
    };
    c.handle(nas(Some(gb(50.0))), T0);
    cmd(&mut c, Command::SnoozeAll, T0);
    tick_through(&mut c, T0, LATER);
    c.handle(nas(None), LATER);
    assert!(!c.visibility().is_visible());
}

#[test]
fn dire_does_not_break_a_snooze_by_default() {
    let mut c = snoozed(SnoozeChoice::OneHour);
    sample(&mut c, 1.0, LATER);
    assert!(!c.visibility().is_visible());
}

#[test]
fn dire_breaks_manual_snooze_when_option_on_and_not_presenting() {
    let cfg = Config {
        dire_breaks_snooze: true,
        ..Config::default()
    };
    let mut c = snoozed_with(cfg, SnoozeChoice::OneHour);
    sample(&mut c, 1.0, LATER);
    assert!(c.visibility().is_visible());
    assert!(!c.visibility().click_through(), "dire pin");
}
