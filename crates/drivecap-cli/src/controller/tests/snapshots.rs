//! Snapshot triggers and the "Where did the space go?" entry point:
//! warning crossings and quiet moments request snapshots (never silenced
//! by quiet / snooze-all), the menu opens the investigate window, and
//! helper results become a status.

use super::*;
use crate::snapshot_sched::{HelperOutcome, HelperStatus, LastRun, QUIET_IDLE_MS};
use drivecap_snap::snapshot::Reason;

fn d_info() -> VolumeInfo {
    VolumeInfo {
        id: VolumeId(r"\\?\Volume{d}\".into()),
        kind: VolumeKind::Local,
        root: r"D:\".into(),
        letter: "D:".into(),
        label: "Data".into(),
        removable: false,
    }
}

fn usb_info() -> VolumeInfo {
    VolumeInfo {
        id: VolumeId(r"\\?\Volume{u}\".into()),
        removable: true,
        ..d_info()
    }
}

fn requests(fx: &[Effect]) -> Vec<(Vec<VolumeId>, Reason)> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::RequestSnapshot { volumes, reason } => Some((volumes.clone(), *reason)),
            _ => None,
        })
        .collect()
}

fn idle(c: &mut Controller, idle_ms: u64, battery_saver: bool, now: u64) -> Vec<Effect> {
    c.handle(
        Input::Activity {
            idle_ms,
            battery_saver,
            presenting: false,
        },
        now,
    )
}

/// The trigger worker's survey: the NTFS volumes and each one's newest
/// stored snapshot (any reason).
fn survey(c: &mut Controller, ntfs: &[VolumeId], newest: &[(VolumeId, u64)], now: u64) {
    c.handle(
        Input::SnapshotSurvey {
            ntfs: Some(ntfs.to_vec()),
            newest: newest.to_vec(),
        },
        now,
    );
}

/// `now` (unix ms) as the unix seconds `--from-warning` carries.
fn secs(now: u64) -> Option<u64> {
    Some(now / 1000)
}

#[test]
fn a_survey_without_a_volume_list_still_seeds_the_daily() {
    // The worker could not enumerate (or list the store): no NTFS list,
    // no stamps. The daily must still be possible, the 36 h force too.
    let mut c = ctl();
    c.handle(
        Input::SnapshotSurvey {
            ntfs: None,
            newest: Vec::new(),
        },
        T0,
    );
    let forced = T0 + crate::snapshot_sched::DAILY_FORCE_MS;
    let fx = idle(&mut c, 0, false, forced);
    assert_eq!(requests(&fx), [(vec![c_id()], Reason::Daily)]);
}

#[test]
fn crossing_requests_a_warning_snapshot_once() {
    let mut c = ctl();
    assert!(requests(&sample(&mut c, 50.0, T0)).is_empty());
    let fx = sample(&mut c, 14.0, T0 + 1_000);
    assert_eq!(requests(&fx), [(vec![c_id()], Reason::Warning)]);
    assert!(requests(&sample(&mut c, 13.9, T0 + 2_000)).is_empty());
}

#[test]
fn crossing_while_presenting_or_snoozed_all_still_requests() {
    let mut c = ctl();
    c.handle(Input::Presenting(true), T0);
    let fx = sample(&mut c, 14.0, T0);
    assert!(!c.visibility().is_visible());
    assert_eq!(requests(&fx), [(vec![c_id()], Reason::Warning)]);

    let mut c = ctl();
    sample(&mut c, 14.0, T0);
    cmd(&mut c, Command::SnoozeAll, T0 + 1_000);
    // The next level down, past the per-volume minimum interval.
    let later = T0 + crate::snapshot_sched::CROSSING_MIN_INTERVAL_MS;
    let fx = sample(&mut c, 9.0, later);
    assert_eq!(requests(&fx), [(vec![c_id()], Reason::Warning)]);
}

#[test]
fn only_local_fixed_volumes_are_requested() {
    let mut c = Controller::new(Config::default(), true, T0);
    scan(&mut c, vec![nas_info(), usb_info(), c_info("C:")], T0);
    for id in [nas_info().id, usb_info().id] {
        let fx = c.handle(Input::Sample { id, free: Some(1) }, T0);
        assert!(requests(&fx).is_empty());
    }
    let all = [nas_info().id, usb_info().id, c_id()];
    survey(&mut c, &all, &[], T0);
    let fx = idle(&mut c, QUIET_IDLE_MS, false, T0 + 1_000);
    assert_eq!(requests(&fx), [(vec![c_id()], Reason::Daily)]);
}

#[test]
fn quiet_moment_requests_the_daily_snapshot() {
    let mut c = Controller::new(Config::default(), true, T0);
    scan(&mut c, vec![c_info("C:"), d_info()], T0);
    assert!(
        requests(&idle(&mut c, QUIET_IDLE_MS, false, T0)).is_empty(),
        "not before the store was read"
    );
    survey(&mut c, &[c_id(), d_info().id], &[], T0);
    assert!(requests(&idle(&mut c, 0, false, T0)).is_empty());
    assert!(requests(&idle(&mut c, QUIET_IDLE_MS, true, T0)).is_empty());
    let fx = idle(&mut c, QUIET_IDLE_MS, false, T0);
    assert_eq!(requests(&fx), [(vec![c_id(), d_info().id], Reason::Daily)]);
}

#[test]
fn daily_never_starts_while_presenting() {
    let mut c = ctl();
    survey(&mut c, &[c_id()], &[], T0);
    c.handle(Input::Presenting(true), T0);
    let forced = T0 + crate::snapshot_sched::DAILY_FORCE_MS;
    assert!(requests(&idle(&mut c, QUIET_IDLE_MS, false, forced)).is_empty());
    c.handle(Input::Presenting(false), forced);
    // quietWhenPresenting off: the adapter still reports presenting.
    let presenting = Input::Activity {
        idle_ms: QUIET_IDLE_MS,
        battery_saver: false,
        presenting: true,
    };
    assert!(requests(&c.handle(presenting, forced + 1_000)).is_empty());
    let fx = idle(&mut c, QUIET_IDLE_MS, false, forced + 2_000);
    assert_eq!(requests(&fx), [(vec![c_id()], Reason::Daily)]);
}

#[test]
fn daily_after_restart_waits_for_the_stored_daily() {
    let mut c = ctl();
    let seed = T0 - 2 * 3_600_000;
    survey(&mut c, &[c_id()], &[(c_id(), seed)], T0);
    assert!(requests(&idle(&mut c, QUIET_IDLE_MS, false, T0 + 60_000)).is_empty());
    let due = seed + crate::snapshot_sched::DAILY_INTERVAL_MS;
    let fx = idle(&mut c, QUIET_IDLE_MS, false, due);
    assert_eq!(requests(&fx), [(vec![c_id()], Reason::Daily)]);
}

#[test]
fn non_ntfs_volumes_get_no_snapshot() {
    let mut c = Controller::new(Config::default(), true, T0);
    scan(&mut c, vec![c_info("C:"), d_info()], T0);
    survey(&mut c, &[c_id()], &[], T0);
    let d = d_info().id;
    let fx = c.handle(
        Input::Sample {
            id: d,
            free: Some(1),
        },
        T0,
    );
    assert!(requests(&fx).is_empty(), "D: is not NTFS");
    let fx = idle(&mut c, QUIET_IDLE_MS, false, T0);
    assert_eq!(requests(&fx), [(vec![c_id()], Reason::Daily)]);
}

#[test]
fn worst_volume_is_the_worst_snapshottable_one() {
    let mut c = Controller::new(Config::default(), true, T0);
    scan(&mut c, vec![nas_info(), c_info("C:")], T0);
    survey(&mut c, &[c_id()], &[], T0);
    let nas = nas_info().id;
    c.handle(
        Input::Sample {
            id: nas,
            free: Some(gb(1.0)),
        },
        T0,
    );
    sample(&mut c, 14.0, T0);
    assert!(c.can_investigate_worst());
    let fx = cmd(&mut c, Command::Investigate(None), T0);
    assert!(fx.contains(&Effect::OpenInvestigate {
        volume: c_id(),
        from_warning: secs(T0)
    }));
    // Only a network folder watched: the entry is disabled, nothing opens.
    let mut c = Controller::new(Config::default(), true, T0);
    scan(&mut c, vec![nas_info()], T0);
    assert!(!c.can_investigate_worst());
    let fx = cmd(&mut c, Command::Investigate(None), T0);
    assert!(
        !fx.iter()
            .any(|e| matches!(e, Effect::OpenInvestigate { .. }))
    );
}

#[test]
fn investigate_opens_the_row_volume_from_its_warning() {
    let mut c = ctl();
    sample(&mut c, 50.0, T0);
    let fx = cmd(&mut c, Command::Investigate(Some(c_id())), T0);
    assert!(fx.contains(&Effect::OpenInvestigate {
        volume: c_id(),
        from_warning: None
    }));
    sample(&mut c, 14.0, T0 + 1_000);
    // A deeper level later: the warning time is the latest crossing.
    sample(&mut c, 9.0, T0 + 5_000);
    let fx = cmd(&mut c, Command::Investigate(Some(c_id())), T0 + 6_000);
    assert!(fx.contains(&Effect::OpenInvestigate {
        volume: c_id(),
        from_warning: secs(T0 + 5_000)
    }));
}

#[test]
fn investigate_row_opens_that_rows_volume() {
    let mut c = ctl();
    sample(&mut c, 50.0, T0);
    let fx = cmd(&mut c, Command::InvestigateRow(0), T0);
    assert!(fx.contains(&Effect::OpenInvestigate {
        volume: c_id(),
        from_warning: None
    }));
    let fx = cmd(&mut c, Command::InvestigateRow(5), T0);
    assert!(
        !fx.iter()
            .any(|e| matches!(e, Effect::OpenInvestigate { .. })),
        "no such row"
    );
}

#[test]
fn investigate_without_a_row_opens_the_worst_volume() {
    let mut c = Controller::new(Config::default(), true, T0);
    scan(&mut c, vec![c_info("C:"), d_info()], T0);
    sample(&mut c, 50.0, T0);
    let d = d_info().id;
    c.handle(
        Input::Sample {
            id: d.clone(),
            free: Some(gb(12.0)),
        },
        T0,
    );
    let fx = cmd(&mut c, Command::Investigate(None), T0);
    assert!(fx.contains(&Effect::OpenInvestigate {
        volume: d,
        from_warning: secs(T0)
    }));
    // Nothing watched: nothing to open.
    let mut empty = Controller::new(Config::default(), true, T0);
    let fx = cmd(&mut empty, Command::Investigate(None), T0);
    assert!(
        !fx.iter()
            .any(|e| matches!(e, Effect::OpenInvestigate { .. }))
    );
}

#[test]
fn helper_results_set_the_status() {
    let mut c = ctl();
    assert_eq!(c.helper_status(), None);
    let result = |c: &mut Controller, o: HelperOutcome| c.handle(Input::HelperResult(o), T0);
    result(
        &mut c,
        HelperOutcome::Unavailable("helper task not installed".into()),
    );
    assert_eq!(
        c.helper_status(),
        Some(&HelperStatus::Unavailable(
            "helper task not installed".into()
        ))
    );
    let insecure = LastRun::StoreInsecure;
    result(&mut c, HelperOutcome::Started { last_run: insecure });
    assert_eq!(c.helper_status(), Some(&HelperStatus::StoreInsecure));
    // The run lock could not be taken: persistent, like an insecure store.
    let lock = LastRun::StoreLockUnavailable;
    result(&mut c, HelperOutcome::Started { last_run: lock });
    assert_eq!(c.helper_status(), Some(&HelperStatus::StoreLockUnavailable));
    // A good run clears it.
    let ok = LastRun::Ok;
    result(&mut c, HelperOutcome::Started { last_run: ok });
    assert_eq!(c.helper_status(), None);
}

#[test]
fn tray_tooltip_carries_the_helper_problem() {
    let mut c = ctl();
    let result = |c: &mut Controller, o: HelperOutcome| c.handle(Input::HelperResult(o), T0);
    let healthy = c.tray_state(T0).tooltip;
    let insecure = LastRun::StoreInsecure;
    result(&mut c, HelperOutcome::Started { last_run: insecure });
    assert_eq!(
        c.tray_state(T0).tooltip,
        format!("{healthy} · snapshots: repair the install")
    );
    result(
        &mut c,
        HelperOutcome::Unavailable("helper task not installed".into()),
    );
    assert_eq!(
        c.tray_state(T0).tooltip,
        format!("{healthy} · snapshot helper not installed")
    );
    let ok = LastRun::Ok;
    result(&mut c, HelperOutcome::Started { last_run: ok });
    assert_eq!(c.tray_state(T0).tooltip, healthy);
}

#[test]
fn helper_note_survives_a_tooltip_at_its_length_limit() {
    let long = format!(r"\nas\{}", "b".repeat(150));
    let info = VolumeInfo {
        id: VolumeId(long.clone()),
        root: long.clone(),
        label: long,
        ..nas_info()
    };
    let mut c = Controller::new(Config::default(), true, T0);
    scan(&mut c, vec![info.clone()], T0);
    let free = Some(gb(1.0));
    c.handle(Input::Sample { id: info.id, free }, T0);
    let insecure = LastRun::StoreInsecure;
    c.handle(
        Input::HelperResult(HelperOutcome::Started { last_run: insecure }),
        T0,
    );
    let tip = c.tray_state(T0).tooltip;
    assert_eq!(tip.encode_utf16().count(), crate::tray::TIP_MAX, "{tip}");
    assert!(
        tip.ends_with("\u{2026} \u{b7} snapshots: repair the install"),
        "{tip}"
    );
    assert!(tip.starts_with(r"Drivecap — \nas\bbb"), "{tip}");
}
