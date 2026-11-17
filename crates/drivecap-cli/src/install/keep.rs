//! Whether an existing `%ProgramData%\Drivecap\` store may be kept across
//! install, repair and upgrade, so snapshot history survives (ADR-0005).
//!
//! The installer observes the existing tree without following links
//! (`store::observe`) and keeps it only when every entry is exactly what
//! the helper itself creates, with the protection it gives it:
//!
//! - the root and `snapshots\`: real directories, owner SYSTEM or
//!   Administrators, protected DACL; the root grants nobody else
//!   anything, `snapshots\` at most read;
//! - `snapshots\<volume>\` and the snapshot files in it, `owner.json`,
//!   `attempts.json` (and their save temp files): owner SYSTEM or
//!   Administrators, nobody else may write, and anything granted to
//!   anyone else is inherited (so resetting `snapshots\` controls it);
//!   files are plain files with one link, directories are not junctions.
//!
//! `requests\` (user-written), `helper.log` and `helper.lock` (the
//! helper's run lock) are not judged: the installer always deletes them,
//! and they are recreated (`requests\` by the installer, the other two by
//! the next helper run). Anything else (an
//! unknown name, a reparse point, a deeper folder, a user owner, an
//! explicit ACE) means the tree is not the helper's: it is deleted and
//! recreated, and its history is lost.

use crate::helper_store::{AceInfo, STORE_POLICY, check_acl};
use drivecap_snap::store::{is_store_file_name, is_volume_dir_name};

/// What an entry is, as seen on its no-follow handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A directory that is not a reparse point.
    Dir,
    /// A file that is not a reparse point.
    File,
    /// Any reparse point (junction, symlink, mount point, other).
    Reparse,
}

/// One entry of the existing store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observed {
    /// Path components below the store root (empty for the root).
    pub path: Vec<String>,
    /// What it is.
    pub kind: Kind,
    /// Owner SID.
    pub owner: String,
    /// `SE_DACL_PROTECTED`.
    pub protected: bool,
    /// DACL entries.
    pub aces: Vec<AceInfo>,
    /// Hard links (files).
    pub links: u32,
}

/// The installer's choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Keep the tree (and its snapshot history).
    Keep,
    /// Delete it and start empty, for this reason.
    Recreate(String),
}

/// Never judged: always deleted and recreated by the installer.
pub const ALWAYS_RECREATED: [&str; 3] = ["requests", "helper.log", "helper.lock"];

/// Rights anyone but SYSTEM and Administrators may hold anywhere in a
/// kept tree: read (FILE_GENERIC_READ, or GENERIC_READ unmapped).
const READ_ONLY: u32 = 0x0012_0089 | 0x8000_0000;
const ALLOWED_ACE: u8 = 0;
const DENIED_ACE: u8 = 1;
const INHERITED_ACE: u8 = 0x10;

/// The roles an entry can have, by its path.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Root,
    Snapshots,
    /// `snapshots\<volume>\`.
    VolumeDir,
    /// A snapshot (or its temp) in a volume dir, `owner.json`,
    /// `attempts.json` (or their temps).
    StoreFile,
    /// `requests\…`, `helper.log`, `helper.lock`: recreated regardless.
    Ignored,
}

fn role(path: &[String]) -> Option<Role> {
    let p: Vec<&str> = path.iter().map(String::as_str).collect();
    let root_file = |n: &str| {
        let n = n
            .strip_suffix(drivecap_snap::store::TEMP_SUFFIX)
            .unwrap_or(n);
        n == "owner.json" || n == "attempts.json"
    };
    match p.as_slice() {
        [] => Some(Role::Root),
        [first, ..] if ALWAYS_RECREATED.contains(first) => Some(Role::Ignored),
        ["snapshots"] => Some(Role::Snapshots),
        [n] if root_file(n) => Some(Role::StoreFile),
        ["snapshots", v] if is_volume_dir_name(v) => Some(Role::VolumeDir),
        ["snapshots", v, f] if is_volume_dir_name(v) && is_store_file_name(f) => {
            Some(Role::StoreFile)
        }
        _ => None,
    }
}

fn trusted(sid: &str) -> bool {
    STORE_POLICY.trusted.contains(&sid)
}

/// Why `e` (in `role`) is not what the helper creates, if it is not.
fn judge(e: &Observed, role: Role) -> Result<(), String> {
    let want = match role {
        Role::Root | Role::Snapshots | Role::VolumeDir => Kind::Dir,
        Role::StoreFile => Kind::File,
        Role::Ignored => return Ok(()),
    };
    if e.kind != want {
        return Err(format!("is {:?}, expected {want:?}", e.kind));
    }
    if want == Kind::File && e.links != 1 {
        return Err(format!("has {} hard links", e.links));
    }
    check_acl(&e.owner, &e.aces, &STORE_POLICY)?;
    if matches!(role, Role::Root | Role::Snapshots) && !e.protected {
        return Err("DACL is not protected".into());
    }
    for a in &e.aces {
        if a.ace_type == DENIED_ACE || trusted(&a.sid) {
            continue;
        }
        if a.ace_type != ALLOWED_ACE || a.mask & !READ_ONLY != 0 {
            return Err(format!("{} holds {:#x}", a.sid, a.mask));
        }
        let ok = match role {
            Role::Root => false,
            Role::Snapshots => true,
            _ => a.flags & INHERITED_ACE != 0,
        };
        if !ok {
            return Err(format!("grants {} an explicit {:#x}", a.sid, a.mask));
        }
    }
    Ok(())
}

/// Decide over every observed entry (root included).
pub fn decide(entries: &[Observed]) -> Decision {
    if !entries.iter().any(|e| e.path.is_empty()) {
        return Decision::Recreate("no store root".into());
    }
    for e in entries {
        let name = e.path.join("\\");
        let Some(role) = role(&e.path) else {
            return Decision::Recreate(format!("unexpected entry {name:?}"));
        };
        if let Err(why) = judge(e, role) {
            return Decision::Recreate(format!("{name:?} {why}"));
        }
    }
    Decision::Keep
}

/// [`decide`], and then keep only for the same owner: the kept snapshots
/// name the previous owner's own files (only *other* profiles are
/// aggregated), so a store recorded for another account is dropped
/// ("owner changed"). `stored_owner` reads the trusted `owner.json`'s SID;
/// it is called only once the tree has passed [`decide`], and `None`
/// (missing, unreadable, untrusted) also recreates.
pub fn decide_for_owner(
    entries: &[Observed],
    owner_sid: &str,
    stored_owner: &dyn Fn() -> Option<String>,
) -> Decision {
    match decide(entries) {
        Decision::Keep => match stored_owner() {
            Some(sid) if sid == owner_sid => Decision::Keep,
            Some(_) => Decision::Recreate("owner changed".into()),
            None => Decision::Recreate("owner.json missing or unreadable".into()),
        },
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::helper_store::{SID_ADMINS, SID_SYSTEM};

    const OWNER: &str = "S-1-5-21-1-2-3-1001";
    const VOL: &str = "0123456789abcdef0123456789abcdef";
    const FA: u32 = 0x001F_01FF;
    const FR: u32 = 0x0012_0089;
    const INHERITED: u8 = 0x10;
    const OICI: u8 = 0x03;

    fn ace(sid: &str, mask: u32, flags: u8) -> AceInfo {
        AceInfo {
            ace_type: 0,
            flags,
            mask,
            sid: sid.into(),
        }
    }

    fn entry(path: &[&str], kind: Kind, protected: bool, aces: Vec<AceInfo>) -> Observed {
        Observed {
            path: path.iter().map(|s| s.to_string()).collect(),
            kind,
            owner: SID_SYSTEM.into(),
            protected,
            aces,
            links: 1,
        }
    }

    fn admins(flags: u8) -> Vec<AceInfo> {
        vec![ace(SID_SYSTEM, FA, flags), ace(SID_ADMINS, FA, flags)]
    }

    fn with_owner_read(mut v: Vec<AceInfo>, flags: u8) -> Vec<AceInfo> {
        v.push(ace(OWNER, FR, flags));
        v
    }

    /// A store as the helper and installer leave it.
    fn healthy() -> Vec<Observed> {
        vec![
            entry(&[], Kind::Dir, true, admins(OICI)),
            entry(&["owner.json"], Kind::File, false, admins(INHERITED)),
            entry(&["attempts.json"], Kind::File, false, admins(INHERITED)),
            entry(&["helper.log"], Kind::File, false, admins(INHERITED)),
            entry(&["requests"], Kind::Dir, true, admins(OICI)),
            entry(
                &["snapshots"],
                Kind::Dir,
                true,
                with_owner_read(admins(OICI), OICI),
            ),
            entry(
                &["snapshots", VOL],
                Kind::Dir,
                false,
                with_owner_read(admins(INHERITED | OICI), INHERITED | OICI),
            ),
            entry(
                &["snapshots", VOL, "1800000000-daily.json"],
                Kind::File,
                false,
                with_owner_read(admins(INHERITED), INHERITED),
            ),
            entry(
                &["snapshots", VOL, "1800003600-warning.json.tmp"],
                Kind::File,
                false,
                with_owner_read(admins(INHERITED), INHERITED),
            ),
        ]
    }

    fn recreates(entries: &[Observed]) -> bool {
        matches!(decide(entries), Decision::Recreate(_))
    }

    #[test]
    fn a_store_as_the_helper_left_it_is_kept() {
        assert_eq!(decide(&healthy()), Decision::Keep);
    }

    #[test]
    fn a_previous_owners_inherited_read_is_kept() {
        // A new owner installs: the old owner's read is reset afterwards.
        let mut t = healthy();
        t[5].aces.push(ace("S-1-5-21-9-9-9-1002", FR, OICI));
        t[7].aces.push(ace("S-1-5-21-9-9-9-1002", FR, INHERITED));
        assert_eq!(decide(&t), Decision::Keep);
    }

    #[test]
    fn requests_helper_log_and_helper_lock_are_not_judged() {
        let mut t = healthy();
        t[3].owner = OWNER.into();
        t[3].links = 2;
        t[4].kind = Kind::Reparse;
        t.push(entry(&["requests", "x.json"], Kind::File, false, vec![]));
        // A lock someone could open (a read ACE, a user owner, a link):
        // deleted, and recreated by the next helper, never kept as is.
        let mut lock = entry(&["helper.lock"], Kind::File, false, vec![ace(OWNER, FR, 0)]);
        lock.owner = OWNER.into();
        lock.links = 2;
        t.push(lock);
        assert_eq!(decide(&t), Decision::Keep);
        assert!(ALWAYS_RECREATED.contains(&"helper.lock"));
    }

    #[test]
    fn no_root_or_a_bad_root_recreates() {
        assert!(recreates(&[]));
        let mut t = healthy();
        t.remove(0);
        assert!(recreates(&t), "no root entry");
        for f in [
            |o: &mut Observed| o.kind = Kind::Reparse,
            |o: &mut Observed| o.owner = OWNER.into(),
            |o: &mut Observed| o.protected = false,
            |o: &mut Observed| o.aces.push(ace(OWNER, FR, 0)),
            |o: &mut Observed| o.aces.push(ace("S-1-5-11", 0x4, 0x0B)),
        ] {
            let mut t = healthy();
            f(&mut t[0]);
            assert!(recreates(&t), "{:?}", t[0]);
        }
    }

    #[test]
    fn a_bad_snapshots_folder_recreates() {
        for f in [
            |o: &mut Observed| o.kind = Kind::Reparse,
            |o: &mut Observed| o.kind = Kind::File,
            |o: &mut Observed| o.owner = OWNER.into(),
            |o: &mut Observed| o.protected = false,
            |o: &mut Observed| o.aces.push(ace(OWNER, 0x2, OICI)),
            |o: &mut Observed| o.aces.push(ace("S-1-1-0", 0x1000_0000, 0x0B)),
        ] {
            let mut t = healthy();
            f(&mut t[5]);
            assert!(recreates(&t), "{:?}", t[5]);
        }
    }

    #[test]
    fn a_bad_volume_folder_or_snapshot_file_recreates() {
        for i in [6, 7, 1, 2] {
            for f in [
                |o: &mut Observed| o.kind = Kind::Reparse,
                |o: &mut Observed| o.owner = OWNER.into(),
                |o: &mut Observed| o.aces.push(ace(OWNER, FR, 0)),
                |o: &mut Observed| o.aces.push(ace(OWNER, 0x4, INHERITED)),
            ] {
                let mut t = healthy();
                f(&mut t[i]);
                assert!(recreates(&t), "{:?}", t[i]);
            }
        }
        let mut t = healthy();
        t[7].links = 2;
        assert!(recreates(&t), "hard-linked snapshot");
        let mut t = healthy();
        t[6].kind = Kind::File;
        assert!(recreates(&t), "volume entry is a file");
        let mut t = healthy();
        t[7].kind = Kind::Dir;
        assert!(recreates(&t), "snapshot entry is a folder");
    }

    #[test]
    fn unknown_names_recreate() {
        let admins_inh = || admins(INHERITED);
        for path in [
            &["proof.txt"][..],
            &["snapshots", "not-a-volume"],
            &["snapshots", VOL, "notes.txt"],
            &["snapshots", VOL, "1800000000-daily.json", "deeper"],
            &["snapshots", "1800000000-daily.json"],
            &["Snapshots"],
        ] {
            let mut t = healthy();
            t.push(entry(path, Kind::File, false, admins_inh()));
            assert!(recreates(&t), "{path:?}");
        }
    }
    #[test]
    fn a_store_recorded_for_another_owner_is_recreated() {
        let same = || Some(OWNER.to_string());
        assert_eq!(decide_for_owner(&healthy(), OWNER, &same), Decision::Keep);
        let other = || Some("S-1-5-21-9-9-9-1002".to_string());
        assert_eq!(
            decide_for_owner(&healthy(), OWNER, &other),
            Decision::Recreate("owner changed".into())
        );
        let missing = || None;
        assert!(matches!(
            decide_for_owner(&healthy(), OWNER, &missing),
            Decision::Recreate(_)
        ));
    }

    #[test]
    fn the_stored_owner_is_read_only_for_a_trusted_tree() {
        let mut t = healthy();
        t[0].protected = false;
        let read = std::cell::Cell::new(false);
        let probe = || {
            read.set(true);
            Some(OWNER.to_string())
        };
        assert!(matches!(
            decide_for_owner(&t, OWNER, &probe),
            Decision::Recreate(_)
        ));
        assert!(!read.get(), "owner.json read in an untrusted tree");
    }
}
