//! Header countdown and check-now tests.

use super::*;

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
