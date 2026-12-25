//! Junction, symlink and mount-point resolution for extra paths, done by
//! reading each link's own reparse data so a link's target is never
//! opened on the UI thread (a link to a dead share would stall it).

use super::*;

/// What a path's own reparse data says ([`VolumeApi::read_link`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Link {
    /// Not a junction, symlink or mount point (or missing).
    None,
    /// Absolute target: `C:\x`, `\\srv\share\x`, `\\?\Volume{…}\x`.
    To(String),
    /// A link whose reparse data cannot be read.
    Unreadable,
}

/// Junctions and volume mount points.
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
/// `SYMLINK_FLAG_RELATIVE` in a symlink's reparse data.
const SYMLINK_FLAG_RELATIVE: u32 = 1;
/// Links followed before an extra path is treated as a loop.
const MAX_LINK_HOPS: usize = 8;

/// Where [`follow_links`] ended up.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Walk {
    /// A local path with no links left in it.
    Local(String),
    /// A link led to a share or a mapped network drive (not opened).
    Network,
    /// A loop or an unreadable link: use the path's own volume.
    Unresolved,
}

/// Resolves the junctions, symlinks and mount points in `path` one
/// component at a time by reading reparse data, never opening a link's
/// target, so a link to a dead share cannot stall the caller. Stops at a
/// network target (UNC or mapped letter), after [`MAX_LINK_HOPS`] links,
/// or at a link it cannot read.
pub(super) fn follow_links(api: &dyn VolumeApi, path: &str) -> Walk {
    let mut cur = path.to_string();
    for _ in 0..=MAX_LINK_HOPS {
        let hit = component_prefixes(&cur)
            .into_iter()
            .find_map(|p| match api.read_link(p) {
                Link::None => None,
                link => Some((p.len(), link)),
            });
        let Some((len, link)) = hit else {
            return Walk::Local(cur);
        };
        let Link::To(target) = link else {
            log::warn!("volumes: cannot read the link in {cur}; using its own volume");
            return Walk::Unresolved;
        };
        let next = format!("{}{}", target.trim_end_matches('\\'), &cur[len..]);
        let remote_letter = drive_letter_prefix(&next)
            .is_some_and(|l| api.drive_type(&format!("{l}:\\")) == DRIVE_REMOTE);
        if network_path(&next).is_some() || remote_letter {
            return Walk::Network;
        }
        cur = next;
    }
    log::warn!("volumes: more than {MAX_LINK_HOPS} links in {path}; using its own volume");
    Walk::Unresolved
}

/// Length of the root of `path`: `C:\` (3) or `\\?\Volume{…}\` (through
/// the `\` after `}`, or the whole path without it); 0 otherwise.
fn root_len(path: &str) -> usize {
    if let Some(end) = path.strip_prefix(r"\\?\Volume{").and_then(|r| r.find('}')) {
        let close = r"\\?\Volume{".len() + end + 1;
        return (close + 1).min(path.len());
    }
    if drive_letter_prefix(path).is_some() && path.as_bytes().get(2) == Some(&b'\\') {
        return 3;
    }
    0
}

/// `path`'s prefixes ending at each component below the root, shortest
/// first: `C:\a\b` → `C:\a`, `C:\a\b`.
fn component_prefixes(path: &str) -> Vec<&str> {
    let root = root_len(path);
    let path = path.trim_end_matches('\\');
    if root >= path.len() {
        return Vec::new();
    }
    let mut out: Vec<&str> = path[root..]
        .match_indices('\\')
        .map(|(i, _)| &path[..root + i])
        .filter(|p| p.len() > root)
        .collect();
    out.push(path);
    out
}

/// The `\\?\Volume{…}\` prefix of a GUID path, with its trailing `\`.
pub(super) fn volume_guid_prefix(path: &str) -> Option<String> {
    path.starts_with(r"\\?\Volume{").then(|| {
        let root = &path[..root_len(path)];
        format!("{}\\", root.trim_end_matches('\\'))
    })
}

/// A link's absolute target from its reparse substitute name: NT forms
/// (`\??\D:\t`, `\??\UNC\srv\s`, `\??\Volume{…}\`) become Win32 paths, and
/// a relative symlink resolves against the link's folder, or its drive root
/// for a root-relative `\x` (`.`/`..` folded).
fn link_target(link: &str, sub: &str, relative: bool) -> String {
    if relative {
        let parent = link
            .trim_end_matches('\\')
            .rsplit_once('\\')
            .map_or("", |p| p.0);
        // `\x` is relative to the link's drive root, not its folder.
        if sub.starts_with('\\') {
            let root = parent[..root_len(parent)].trim_end_matches('\\');
            return fold_dots(&format!("{root}{sub}"));
        }
        return fold_dots(&format!("{parent}\\{sub}"));
    }
    match sub.strip_prefix(r"\??\") {
        Some(rest) if rest.len() >= 4 && rest[..4].eq_ignore_ascii_case(r"UNC\") => {
            format!(r"\\{}", &rest[4..])
        }
        Some(rest) if rest.starts_with("Volume{") => format!(r"\\?\{rest}"),
        Some(rest) => rest.to_string(),
        None => sub.to_string(),
    }
}

/// Folds `.` and `..` components of an absolute path (never above its root).
fn fold_dots(path: &str) -> String {
    let root = root_len(path);
    let mut parts: Vec<&str> = Vec::new();
    for c in path[root..].split('\\') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }
    format!("{}{}", &path[..root], parts.join("\\"))
}

/// Substitute name and relative flag from a `REPARSE_DATA_BUFFER`, for
/// symlinks and junctions / mount points only; `None` for other tags and
/// malformed data.
fn parse_reparse(buf: &[u8]) -> Option<(String, bool)> {
    let u16_at = |i: usize| buf.get(i..i + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let u32_at = |i: usize| {
        buf.get(i..i + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let tag = u32_at(0)?;
    let (names, flags) = match tag {
        IO_REPARSE_TAG_SYMLINK => (20, u32_at(16)?),
        IO_REPARSE_TAG_MOUNT_POINT => (16, 0),
        _ => return None,
    };
    let off = names + usize::from(u16_at(8)?);
    let len = usize::from(u16_at(10)?);
    let units: Vec<u16> = buf
        .get(off..off + len)?
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .collect();
    Some((
        String::from_utf16_lossy(&units),
        flags & SYMLINK_FLAG_RELATIVE != 0,
    ))
}

/// [`VolumeApi::read_link`]: the attributes say whether `path` is a
/// reparse point at all; if so it is opened *as the link*
/// (`FILE_FLAG_OPEN_REPARSE_POINT`, no access rights) and its reparse
/// data read with `FSCTL_GET_REPARSE_POINT`, so the target is never
/// touched. Reparse tags that do not redirect (cloud files, dedup) read
/// as [`Link::None`].
pub(super) fn read_link(path: &str) -> Link {
    let w = wide(path);
    // SAFETY: `w` is NUL-terminated and outlives the call.
    let attrs = unsafe { GetFileAttributesW(PCWSTR(w.as_ptr())) };
    if attrs == INVALID_FILE_ATTRIBUTES || attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 {
        return Link::None;
    }
    // SAFETY: `w` is NUL-terminated; the handle is closed below.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(w.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    };
    let handle = match handle {
        Ok(h) => h,
        Err(e) => {
            log::debug!("volumes: open link {path} failed: {e}");
            return Link::Unreadable;
        }
    };
    let mut buf = vec![0u8; MAXIMUM_REPARSE_DATA_BUFFER_SIZE as usize];
    let mut returned = 0u32;
    // SAFETY: `handle` is live; the output pointer and size describe `buf`.
    let res = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_GET_REPARSE_POINT,
            None,
            0,
            Some(buf.as_mut_ptr().cast()),
            buf.len() as u32,
            Some(&mut returned),
            None,
        )
    };
    // SAFETY: `handle` came from a successful CreateFileW and is closed once.
    if let Err(e) = unsafe { CloseHandle(handle) } {
        log::debug!("volumes: close {path} failed: {e}");
    }
    if let Err(e) = res {
        log::debug!("volumes: reparse data of {path} unreadable: {e}");
        return Link::Unreadable;
    }
    buf.truncate(returned as usize);
    let tag = buf
        .get(..4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    match parse_reparse(&buf) {
        Some((sub, relative)) => Link::To(link_target(path, &sub, relative)),
        None if matches!(
            tag,
            Some(IO_REPARSE_TAG_SYMLINK | IO_REPARSE_TAG_MOUNT_POINT)
        ) =>
        {
            Link::Unreadable
        }
        None => Link::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn component_prefixes_skip_the_root() {
        assert_eq!(component_prefixes(r"C:\a\b"), [r"C:\a", r"C:\a\b"]);
        assert_eq!(component_prefixes(r"C:\a\"), [r"C:\a"]);
        assert!(component_prefixes(r"C:\").is_empty());
        let g = r"\\?\Volume{x}\data\y";
        assert_eq!(
            component_prefixes(g),
            [r"\\?\Volume{x}\data", r"\\?\Volume{x}\data\y"]
        );
        assert!(component_prefixes(r"\\?\Volume{x}").is_empty());
    }

    #[test]
    fn link_target_normalizes_nt_and_relative_forms() {
        let t = |sub, rel| link_target(r"C:\a\link", sub, rel);
        assert_eq!(t(r"\??\D:\t", false), r"D:\t");
        assert_eq!(t(r"\??\UNC\nas\s", false), r"\\nas\s");
        assert_eq!(t(r"\??\Volume{x}\", false), r"\\?\Volume{x}\");
        assert_eq!(t(r"..\b\.\c", true), r"C:\b\c");
        assert_eq!(t(r"sib", true), r"C:\a\sib");
    }

    #[test]
    fn root_relative_symlink_resolves_against_the_drive_root() {
        assert_eq!(link_target(r"C:\a\link", r"\x", true), r"C:\x");
        let g = r"\\?\Volume{x}\a\link";
        assert_eq!(link_target(g, r"\y\z", true), r"\\?\Volume{x}\y\z");
    }

    #[test]
    fn reparse_data_yields_symlink_and_junction_targets() {
        let sym = reparse_bytes(IO_REPARSE_TAG_SYMLINK, r"..\x", true);
        assert_eq!(parse_reparse(&sym), Some((r"..\x".to_string(), true)));
        let jun = reparse_bytes(IO_REPARSE_TAG_MOUNT_POINT, r"\??\D:\t", false);
        assert_eq!(parse_reparse(&jun), Some((r"\??\D:\t".to_string(), false)));
        assert_eq!(parse_reparse(&sym[..10]), None, "truncated");
        let other = reparse_bytes(0x8000_0017, "x", false);
        assert_eq!(parse_reparse(&other), None, "not a redirecting tag");
    }

    /// A `REPARSE_DATA_BUFFER` with `sub` as both substitute and print name.
    fn reparse_bytes(tag: u32, sub: &str, relative: bool) -> Vec<u8> {
        let name: Vec<u8> = sub.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let n = name.len() as u16;
        let mut body = Vec::new();
        for v in [0u16, n, n, n] {
            body.extend_from_slice(&v.to_le_bytes());
        }
        if tag == IO_REPARSE_TAG_SYMLINK {
            body.extend_from_slice(&u32::from(relative).to_le_bytes());
        }
        body.extend_from_slice(&name);
        body.extend_from_slice(&name);
        let mut out = tag.to_le_bytes().to_vec();
        out.extend_from_slice(&(body.len() as u16).to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&body);
        out
    }
}
