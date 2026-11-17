//! Whether the user is presenting, for "quiet while presenting": a seam
//! (ADR-0002) over `SHQueryUserNotificationState` plus a foreground
//! full-screen check, polled by the card window (1 s tick, startup, and
//! before acting on a poll or probe result) and fed to the controller as
//! `Input::Presenting`. Every change of the bit is logged with the raw
//! state, so a false "presenting" shows up in `drivecap.log`.
//!
//! Windows 11 "Do not disturb" (including its automatic turn-on while
//! duplicating a display) has no documented query API, so it is not
//! detected; full-screen apps and presentation mode are.

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::UI::Shell::{
    QUNS_ACCEPTS_NOTIFICATIONS, QUNS_APP, QUNS_BUSY, QUNS_NOT_PRESENT, QUNS_PRESENTATION_MODE,
    QUNS_QUIET_TIME, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowRect, IsZoomed};

/// The OS queries behind the presenting bit.
pub trait PresenceSource {
    /// Raw `QUERY_USER_NOTIFICATION_STATE`; `None` when the query fails.
    fn notification_state(&self) -> Option<i32>;
    /// Geometry of the foreground window; `None` when there is none or a
    /// query fails.
    fn foreground(&self) -> Option<Foreground>;
}

/// The foreground window as [`fills_monitor`] judges it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Foreground {
    /// Visible frame (`DWMWA_EXTENDED_FRAME_BOUNDS`, without the invisible
    /// resize borders), else the window rect.
    pub frame: RECT,
    /// Its monitor's full rect (`rcMonitor`).
    pub monitor: RECT,
    /// Maximized (`IsZoomed`): never full-screen, whatever its size.
    pub maximized: bool,
}

/// A true full-screen window: not maximized, visible frame exactly the
/// monitor. A maximized window with an auto-hidden taskbar can match the
/// monitor too, which is why maximized is rejected outright.
pub fn fills_monitor(fg: &Foreground) -> bool {
    !fg.maximized && fg.frame == fg.monitor
}

/// Production [`PresenceSource`].
pub struct Win32Presence;

impl PresenceSource for Win32Presence {
    fn notification_state(&self) -> Option<i32> {
        // SAFETY: no arguments; returns the state by value.
        match unsafe { SHQueryUserNotificationState() } {
            Ok(state) => Some(state.0),
            Err(e) => {
                log::debug!("presence: SHQueryUserNotificationState failed: {e}");
                None
            }
        }
    }

    fn foreground(&self) -> Option<Foreground> {
        // SAFETY: no pointers; a null result is handled below.
        let fg = unsafe { GetForegroundWindow() };
        if fg.is_invalid() {
            return None;
        }
        let mut frame = RECT::default();
        // SAFETY: `frame` is a valid out buffer of the size passed.
        let dwm = unsafe {
            DwmGetWindowAttribute(
                fg,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&raw mut frame).cast(),
                size_of::<RECT>() as u32,
            )
        };
        // SAFETY: `fg` is a window handle; `frame` is a valid out pointer.
        if dwm.is_err() && unsafe { GetWindowRect(fg, &mut frame) }.is_err() {
            return None;
        }
        // SAFETY: any window handle; NEAREST always returns a monitor.
        let mon = unsafe { MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST) };
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `mi.cbSize` is set; `mi` outlives the call.
        if !unsafe { GetMonitorInfoW(mon, &mut mi) }.as_bool() {
            return None;
        }
        Some(Foreground {
            frame,
            monitor: mi.rcMonitor,
            // SAFETY: `fg` is a window handle.
            maximized: unsafe { IsZoomed(fg) }.as_bool(),
        })
    }
}

/// Quiet-moment inputs for the daily snapshot ([`crate::snapshot_sched`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Activity {
    /// Milliseconds since the session's last keyboard or mouse input.
    pub idle_ms: u64,
    /// Windows battery saver is on.
    pub battery_saver: bool,
}

/// `GetLastInputInfo` + `GetSystemPowerStatus`. A failed idle query reads
/// as "just active" and a failed power query as "battery saver off", so a
/// failure only delays the daily (the 36 h force still applies).
pub fn activity() -> Activity {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    use windows::Win32::System::SystemInformation::GetTickCount;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

    let mut lii = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: `lii` is a valid, sized out-pointer for the call.
    let idle_ms = if unsafe { GetLastInputInfo(&mut lii) }.as_bool() {
        // SAFETY: no arguments.
        idle_between(unsafe { GetTickCount() }, lii.dwTime)
    } else {
        0
    };
    let mut ps = SYSTEM_POWER_STATUS::default();
    // SAFETY: `ps` is a valid out-pointer for the call.
    let battery_saver =
        unsafe { GetSystemPowerStatus(&mut ps) }.is_ok() && ps.SystemStatusFlag == 1;
    Activity {
        idle_ms,
        battery_saver,
    }
}

/// Idle time from two 32-bit tick counts (wrapping every ~49.7 days).
fn idle_between(now_tick: u32, last_input_tick: u32) -> u64 {
    u64::from(now_tick.wrapping_sub(last_input_tick))
}

/// One poll: the bit and the raw state it came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PresenceSample {
    pub presenting: bool,
    /// Raw notification state; `None` when not queried or the query failed.
    pub state: Option<i32>,
}

/// Presenting: a full-screen app (`QUNS_BUSY`), a full-screen Direct3D
/// app, presentation mode, or a Store app (`QUNS_APP`) — the last only when
/// the foreground window is truly full-screen ([`fills_monitor`]), since
/// Windows also reports it for windowed and maximized packaged apps.
pub fn is_presenting(state: i32, src: &dyn PresenceSource) -> bool {
    match state {
        s if s == QUNS_BUSY.0 || s == QUNS_RUNNING_D3D_FULL_SCREEN.0 => true,
        s if s == QUNS_PRESENTATION_MODE.0 => true,
        s if s == QUNS_APP.0 => src.foreground().is_some_and(|fg| fills_monitor(&fg)),
        _ => false,
    }
}

/// One poll: queries `src` only while `quietWhenPresenting` is on, so an
/// off option costs nothing.
pub fn poll(src: &dyn PresenceSource, enabled: bool) -> PresenceSample {
    let state = enabled.then(|| src.notification_state()).flatten();
    PresenceSample {
        presenting: state.is_some_and(|s| is_presenting(s, src)),
        state,
    }
}

/// Name of a raw notification state, for the log.
fn state_name(state: i32) -> &'static str {
    match state {
        s if s == QUNS_NOT_PRESENT.0 => "QUNS_NOT_PRESENT",
        s if s == QUNS_BUSY.0 => "QUNS_BUSY",
        s if s == QUNS_RUNNING_D3D_FULL_SCREEN.0 => "QUNS_RUNNING_D3D_FULL_SCREEN",
        s if s == QUNS_PRESENTATION_MODE.0 => "QUNS_PRESENTATION_MODE",
        s if s == QUNS_ACCEPTS_NOTIFICATIONS.0 => "QUNS_ACCEPTS_NOTIFICATIONS",
        s if s == QUNS_QUIET_TIME.0 => "QUNS_QUIET_TIME",
        s if s == QUNS_APP.0 => "QUNS_APP",
        _ => "unknown",
    }
}

/// Remembers the last bit so each change is logged once.
#[derive(Debug, Default)]
pub struct PresenceLog {
    last: Option<bool>,
}

impl PresenceLog {
    /// The info line for `s` when the bit changed (or on the first poll
    /// that says presenting), else `None`.
    pub fn note(&mut self, s: &PresenceSample) -> Option<String> {
        let first_quiet = self.last.is_none() && s.presenting;
        let changed = self.last.is_some_and(|l| l != s.presenting);
        self.last = Some(s.presenting);
        if !(first_quiet || changed) {
            return None;
        }
        let state = s.state.map_or_else(
            || "not queried".to_owned(),
            |v| format!("state {v} {}", state_name(v)),
        );
        Some(if s.presenting {
            format!("presence: quiet while presenting ({state})")
        } else {
            format!("presence: not presenting ({state})")
        })
    }
}

#[cfg(test)]
pub mod test_mocks {
    use super::{Foreground, PresenceSource};
    use std::cell::Cell;

    /// Fixed answers; counts notification-state queries.
    #[derive(Default)]
    pub struct MockPresence {
        pub state: Option<i32>,
        pub foreground: Option<Foreground>,
        pub queries: Cell<usize>,
    }

    impl PresenceSource for MockPresence {
        fn notification_state(&self) -> Option<i32> {
            self.queries.set(self.queries.get() + 1);
            self.state
        }
        fn foreground(&self) -> Option<Foreground> {
            self.foreground
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_mocks::MockPresence;
    use super::*;

    const MON: RECT = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };

    fn fg(frame: RECT, maximized: bool) -> Foreground {
        Foreground {
            frame,
            monitor: MON,
            maximized,
        }
    }

    /// `full_screen`: a true full-screen foreground window, else a window.
    fn src(state: i32, full_screen: bool) -> MockPresence {
        let frame = if full_screen {
            MON
        } else {
            RECT { right: 900, ..MON }
        };
        MockPresence {
            state: Some(state),
            foreground: Some(fg(frame, false)),
            ..MockPresence::default()
        }
    }

    #[test]
    fn full_screen_and_presentation_states_count_as_presenting() {
        for s in [
            QUNS_BUSY,
            QUNS_RUNNING_D3D_FULL_SCREEN,
            QUNS_PRESENTATION_MODE,
        ] {
            assert!(poll(&src(s.0, false), true).presenting, "{s:?}");
        }
    }

    #[test]
    fn store_app_counts_only_when_it_fills_its_monitor() {
        assert!(poll(&src(QUNS_APP.0, true), true).presenting);
        assert!(!poll(&src(QUNS_APP.0, false), true).presenting);
    }

    #[test]
    fn ordinary_states_do_not() {
        for s in [
            QUNS_ACCEPTS_NOTIFICATIONS,
            QUNS_NOT_PRESENT,
            QUNS_QUIET_TIME,
        ] {
            assert!(!poll(&src(s.0, true), true).presenting, "{s:?}");
        }
    }

    #[test]
    fn a_failed_query_is_not_presenting() {
        assert!(!poll(&MockPresence::default(), true).presenting);
    }

    #[test]
    fn poll_skips_the_query_when_the_option_is_off() {
        let s = src(QUNS_BUSY.0, true);
        assert_eq!(
            poll(&s, false),
            PresenceSample {
                presenting: false,
                state: None
            }
        );
        assert_eq!(s.queries.get(), 0);
    }

    #[test]
    fn fills_monitor_needs_the_exact_monitor_rect() {
        assert!(fills_monitor(&fg(MON, false)));
        assert!(!fills_monitor(&fg(RECT { right: 1919, ..MON }, false)));
        let oversized = RECT {
            left: -8,
            top: -8,
            right: 1928,
            bottom: 1088,
        };
        assert!(
            !fills_monitor(&fg(oversized, false)),
            "window rect with borders"
        );
    }

    #[test]
    fn a_maximized_window_is_never_full_screen() {
        // Auto-hidden taskbar: the maximized frame equals the monitor.
        assert!(!fills_monitor(&fg(MON, true)));
        let maximized_store_app = MockPresence {
            state: Some(QUNS_APP.0),
            foreground: Some(fg(MON, true)),
            ..MockPresence::default()
        };
        assert!(!poll(&maximized_store_app, true).presenting);
    }

    #[test]
    fn each_change_is_logged_once_with_the_raw_state() {
        let mut log = PresenceLog::default();
        let quiet = PresenceSample {
            presenting: true,
            state: Some(QUNS_APP.0),
        };
        let calm = PresenceSample {
            presenting: false,
            state: Some(QUNS_ACCEPTS_NOTIFICATIONS.0),
        };
        assert_eq!(log.note(&calm), None, "the first calm poll is not news");
        assert_eq!(
            log.note(&quiet).as_deref(),
            Some("presence: quiet while presenting (state 7 QUNS_APP)")
        );
        assert_eq!(log.note(&quiet), None);
        assert_eq!(
            log.note(&calm).as_deref(),
            Some("presence: not presenting (state 5 QUNS_ACCEPTS_NOTIFICATIONS)")
        );
    }

    #[test]
    #[ignore = "queries the real session; run with --include-ignored"]
    fn win32_presence_answers() {
        let s = poll(&Win32Presence, true);
        eprintln!(
            "state {:?}, foreground {:?}: presenting={}",
            s.state,
            Win32Presence.foreground(),
            s.presenting
        );
    }

    #[test]
    fn idle_time_survives_the_tick_count_wrap() {
        assert_eq!(idle_between(5_000, 1_000), 4_000);
        assert_eq!(idle_between(500, u32::MAX - 499), 1_000);
        assert_eq!(idle_between(7, 7), 0);
    }
}
