//! Whether the user is presenting, for "quiet while presenting": a seam
//! (ADR-0002) over `SHQueryUserNotificationState`, polled by the card
//! window on its 1 s tick and fed to the controller as
//! `Input::Presenting`.
//!
//! Windows 11 "Do not disturb" (including its automatic turn-on while
//! duplicating a display) has no documented query API, so it is not
//! detected; full-screen apps and presentation mode are.

use windows::Win32::UI::Shell::{
    QUERY_USER_NOTIFICATION_STATE, QUNS_APP, QUNS_BUSY, QUNS_PRESENTATION_MODE,
    QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};

/// Source of the presenting bit.
pub trait PresenceSource {
    fn presenting(&self) -> bool;
}

/// Production [`PresenceSource`].
pub struct Win32Presence;

impl PresenceSource for Win32Presence {
    fn presenting(&self) -> bool {
        // SAFETY: no arguments; returns the state by value.
        match unsafe { SHQueryUserNotificationState() } {
            Ok(state) => is_presenting(state),
            Err(e) => {
                log::debug!("presence: SHQueryUserNotificationState failed: {e}");
                false
            }
        }
    }
}

/// Notification states that mean "the user is presenting": a full-screen
/// app, a full-screen Direct3D app, presentation mode, or a full-screen
/// Store app.
pub fn is_presenting(state: QUERY_USER_NOTIFICATION_STATE) -> bool {
    matches!(
        state,
        QUNS_BUSY | QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE | QUNS_APP
    )
}

/// The bit for one poll: queries `src` only while `quietWhenPresenting`
/// is on, so an off option costs nothing.
pub fn poll(src: &dyn PresenceSource, enabled: bool) -> bool {
    enabled && src.presenting()
}

#[cfg(test)]
pub mod test_mocks {
    use super::PresenceSource;
    use std::cell::Cell;

    /// Fixed answer; counts queries.
    #[derive(Default)]
    pub struct MockPresence {
        pub presenting: bool,
        pub queries: Cell<usize>,
    }

    impl PresenceSource for MockPresence {
        fn presenting(&self) -> bool {
            self.queries.set(self.queries.get() + 1);
            self.presenting
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_mocks::MockPresence;
    use super::*;
    use windows::Win32::UI::Shell::{
        QUNS_ACCEPTS_NOTIFICATIONS, QUNS_NOT_PRESENT, QUNS_QUIET_TIME,
    };

    #[test]
    fn full_screen_and_presentation_states_count_as_presenting() {
        for s in [
            QUNS_BUSY,
            QUNS_RUNNING_D3D_FULL_SCREEN,
            QUNS_PRESENTATION_MODE,
            QUNS_APP,
        ] {
            assert!(is_presenting(s), "{s:?}");
        }
    }

    #[test]
    fn ordinary_states_do_not() {
        for s in [
            QUNS_ACCEPTS_NOTIFICATIONS,
            QUNS_NOT_PRESENT,
            QUNS_QUIET_TIME,
        ] {
            assert!(!is_presenting(s), "{s:?}");
        }
    }

    #[test]
    fn poll_reports_the_source_when_enabled() {
        let src = MockPresence {
            presenting: true,
            ..MockPresence::default()
        };
        assert!(poll(&src, true));
    }

    #[test]
    #[ignore = "queries the real session; run with --include-ignored"]
    fn win32_presence_answers() {
        // SAFETY: as in `Win32Presence::presenting`.
        let state = unsafe { SHQueryUserNotificationState() }.expect("query");
        eprintln!(
            "notification state {state:?}: presenting={}",
            is_presenting(state)
        );
    }

    #[test]
    fn poll_skips_the_query_when_the_option_is_off() {
        let src = MockPresence {
            presenting: true,
            ..MockPresence::default()
        };
        assert!(!poll(&src, false));
        assert_eq!(src.queries.get(), 0);
    }
}
