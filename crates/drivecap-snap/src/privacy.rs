//! Privacy filter: which directories are another account's profile.
//!
//! Drivecap is single-user: the owner (the account that installed it) sees
//! their own profile in full, but every other account's profile tree is
//! folded into one "Other users" total — no names, no folders, no files.
//! A profile is any `<volume root>\Users\<name>` directory, on any volume
//! (the owner's own profile may live on another volume, or carry a renamed
//! account's old name), except the shared `Public` / `Default` /
//! `All Users` / `Default User` entries. An old profile left by a Windows
//! upgrade, `<volume root>\Windows.old*\Users\<name>`, is a profile too; the
//! owner's own old profile is aggregated as well (fails closed).
//!
//! In `$Recycle.Bin`, each account's bin is a folder named by its SID; a
//! `S-1-5-21-…` bin other than the owner's SID is another user's
//! ([`is_other_user_recycle_bin`]).
//!
//! Known limit: the rule is path-shaped. A profile relocated outside
//! `Users` (`ProfileImagePath` set to, say, `D:\Profiles\bob`) is not
//! recognised and shows as ordinary folders.

/// `Users` children that are shared, not an account's profile.
const SHARED_PROFILES: [&str; 4] = ["public", "default", "all users", "default user"];

/// Trim trailing separators and lowercase, for case-insensitive comparison
/// (NTFS names are case-insensitive).
fn normalize(path: &str) -> String {
    path.trim_end_matches(['\\', '/']).to_lowercase()
}

/// The volume-root prefix of a full path: `X:` or `\\?\Volume{…}`
/// (without the trailing separator); `None` for any other shape.
fn volume_root(path: &str) -> Option<&str> {
    let b = path.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return Some(&path[..2]);
    }
    let rest = path.strip_prefix(r"\\?\")?;
    let end = rest.find('\\').unwrap_or(rest.len());
    let guid = &rest[..end];
    (guid.len() > 6 && guid[..6].eq_ignore_ascii_case("volume")).then(|| &path[..4 + end])
}

/// Whether a `$Recycle.Bin` child named `name` is another account's bin:
/// a `S-1-5-21-…` (local or domain account) SID other than `owner_sid`
/// (case-insensitive). With no known owner every account's bin is.
pub fn is_other_user_recycle_bin(name: &str, owner_sid: Option<&str>) -> bool {
    let is_account_sid = name
        .get(..9)
        .is_some_and(|p| p.eq_ignore_ascii_case("s-1-5-21-"));
    is_account_sid && owner_sid.is_none_or(|o| !o.eq_ignore_ascii_case(name))
}

/// Whether `path` is another account's profile directory, relative to the
/// volume whose root is shown as `root` (a mount label such as `C:\` or a
/// folder mount such as `C:\dev\`).
///
/// `path` must be exactly `<root>\Users\<name>` or
/// `<root>\Windows.old*\Users\<name>` (case-insensitive); with no known
/// owner every non-shared profile is treated as another user's. An old
/// profile under `Windows.old*` never matches the owner.
pub fn is_other_user_profile_under(root: &str, path: &str, owner_profile: Option<&str>) -> bool {
    let root = normalize(root);
    let p = normalize(path);
    let Some(rest) = p.strip_prefix(&root) else {
        return false;
    };
    let Some(rest) = rest.strip_prefix('\\') else {
        return false;
    };
    let parts: Vec<&str> = rest.split('\\').collect();
    let (old, users, name) = match parts.as_slice() {
        [users, name] => (false, *users, *name),
        [top, users, name] if top.starts_with("windows.old") => (true, *users, *name),
        _ => return false,
    };
    if users != "users" || name.is_empty() || SHARED_PROFILES.contains(&name) {
        return false;
    }
    old || owner_profile.is_none_or(|o| normalize(o) != p)
}

/// Whether `path` (a full path whose root is a drive letter `X:\…` or a
/// volume GUID path `\\?\Volume{…}\…`) is another account's profile
/// directory: `<root>\Users\<name>` or `<root>\Windows.old*\Users\<name>`,
/// case-insensitive, not the owner's and
/// not `Public` / `Default` / `All Users` / `Default User`.
///
/// `owner_profile` is the owner's full profile path (e.g. `D:\Users\me`);
/// with `None` every non-shared profile counts as another user's.
pub fn is_other_user_profile(path: &str, owner_profile: Option<&str>) -> bool {
    volume_root(path).is_some_and(|root| is_other_user_profile_under(root, path, owner_profile))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn other_profile_on_any_drive_is_other() {
        let owner = Some(r"D:\Users\me");
        assert!(is_other_user_profile(r"C:\Users\bob", owner));
        assert!(is_other_user_profile(r"d:\users\BOB\", owner));
        assert!(
            is_other_user_profile(r"C:\Users\me", owner),
            "same name, other drive"
        );
    }

    #[test]
    fn owner_profile_is_not_other_case_insensitive() {
        assert!(!is_other_user_profile(
            r"d:\USERS\Me\",
            Some(r"D:\Users\me")
        ));
    }

    #[test]
    fn shared_profiles_are_not_other() {
        for name in ["Public", "Default", "All Users", "default user"] {
            assert!(!is_other_user_profile(&format!(r"C:\Users\{name}"), None));
        }
    }

    #[test]
    fn only_profile_depth_matches() {
        assert!(!is_other_user_profile(r"C:\Users", None));
        assert!(!is_other_user_profile(r"C:\Users\bob\Documents", None));
        assert!(!is_other_user_profile(r"C:\dev\Users\bob", None));
        assert!(!is_other_user_profile(r"relative\Users\bob", None));
    }

    #[test]
    fn no_owner_means_every_profile_is_other() {
        assert!(is_other_user_profile(r"C:\Users\me", None));
    }

    #[test]
    fn windows_old_profiles_are_other() {
        let owner = Some(r"C:\Users\me");
        assert!(is_other_user_profile(r"C:\Windows.old\Users\bob", owner));
        assert!(is_other_user_profile(
            r"C:\WINDOWS.OLD.000\Users\bob",
            owner
        ));
        assert!(
            is_other_user_profile(r"C:\Windows.old\Users\me", owner),
            "the owner's old profile fails closed"
        );
        assert!(!is_other_user_profile(
            r"C:\Windows.old\Users\Public",
            owner
        ));
        assert!(!is_other_user_profile(r"C:\Other\Users\bob", owner));
        assert!(!is_other_user_profile(r"C:\Windows.old\Users", owner));
    }

    #[test]
    fn recycle_bin_sids_of_other_users() {
        let me = Some("S-1-5-21-111-222-333-1000");
        assert!(is_other_user_recycle_bin("S-1-5-21-111-222-333-1001", me));
        assert!(!is_other_user_recycle_bin("s-1-5-21-111-222-333-1000", me));
        assert!(
            is_other_user_recycle_bin("S-1-5-21-111-222-333-1000", None),
            "no owner: fail closed"
        );
        assert!(!is_other_user_recycle_bin("S-1-5-18", me));
        assert!(!is_other_user_recycle_bin("desktop.ini", None));
    }

    #[test]
    fn volume_guid_and_folder_mount_roots() {
        let g = r"\\?\Volume{0b1c2d3e-0000-0000-0000-000000000000}";
        assert!(is_other_user_profile(&format!(r"{g}\Users\bob"), None));
        assert!(is_other_user_profile_under(
            r"C:\dev\",
            r"C:\dev\Users\bob",
            Some(r"C:\Users\me")
        ));
        assert!(!is_other_user_profile_under(
            r"C:\dev\",
            r"C:\Users\bob",
            None
        ));
    }
}
