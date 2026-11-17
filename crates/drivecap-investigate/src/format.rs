//! Pure text formatting: sizes, signed changes, ages and local dates.
//!
//! Local times take the UTC offset as an argument (the Win32 side,
//! [`crate::sys::local_offset`], supplies it per timestamp, so DST is
//! right for old dates too).

use drivecap_cli::model::format_free;

const DAY: i64 = 86_400;

/// A size: `"412 KB"` below 1 MB, else as the card shows free space
/// (`"850 MB"`, `"14.8 GB"`, `"245 GB"`, `"1.2 TB"`, binary units).
pub fn size(bytes: u64) -> String {
    if bytes < 1 << 20 {
        format!("{} KB", bytes.div_ceil(1024))
    } else {
        format_free(bytes)
    }
}

/// A signed change: `"+8.1 GB"`, `"−2.2 GB"` (a real minus sign), `"0 KB"`.
pub fn signed(delta: i64) -> String {
    let s = size(delta.unsigned_abs());
    match delta.signum() {
        1 => format!("+{s}"),
        -1 => format!("\u{2212}{s}"),
        _ => s,
    }
}

/// How long ago: `"just now"`, `"12 min ago"`, `"2 h ago"`, `"3 d ago"`.
pub fn ago(then_unix: i64, now_unix: i64) -> String {
    let secs = (now_unix - then_unix).max(0);
    match secs {
        s if s < 60 => "just now".into(),
        s if s < 3_600 => format!("{} min ago", s / 60),
        s if s < 2 * DAY => format!("{} h ago", s / 3_600),
        s => format!("{} d ago", s / DAY),
    }
}

/// `(year, month 1-12, day 1-31)` of a day count since 1970-01-01
/// (Howard Hinnant's civil-from-days).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// A local date and time, as short as it can be read unambiguously from
/// `now`: `"Tue 18:46"` within the last 6 days, `"12 Nov 18:46"` this
/// year, else `"12 Nov 2025"`. `offset` is the local UTC offset in
/// seconds at `unix` (and at `now`, `now_offset`).
pub fn when(unix: i64, offset: i64, now_unix: i64, now_offset: i64) -> String {
    let local = unix + offset;
    let day = local.div_euclid(DAY);
    let secs = local.rem_euclid(DAY);
    let (h, min) = (secs / 3_600, (secs % 3_600) / 60);
    let today = (now_unix + now_offset).div_euclid(DAY);
    let (y, m, d) = civil(day);
    let month = MONTHS[(m - 1) as usize];
    if (0..7).contains(&(today - day)) {
        let wd = WEEKDAYS[day.rem_euclid(7) as usize];
        format!("{wd} {h:02}:{min:02}")
    } else if civil(today).0 == y {
        format!("{d} {month} {h:02}:{min:02}")
    } else {
        format!("{d} {month} {y}")
    }
}

/// The mount as a short name: `"C:"` for `C:\`, `"C:\dev"` for a folder
/// mount.
pub fn mount_name(mount: &str) -> &str {
    mount.trim_end_matches('\\')
}

/// `path` shortened to at most `max_chars` characters by dropping whole
/// leading components (`"…\wsl\ext4.vhdx"`); the last component is kept
/// even when it alone is longer.
pub fn elide_start(path: &str, max_chars: usize) -> String {
    if path.chars().count() <= max_chars {
        return path.to_string();
    }
    let parts: Vec<&str> = path.split('\\').collect();
    let mut kept: Vec<&str> = Vec::new();
    let mut len = 1; // the ellipsis
    for p in parts.iter().rev() {
        let add = p.chars().count() + 1;
        if !kept.is_empty() && len + add > max_chars {
            break;
        }
        kept.push(p);
        len += add;
    }
    kept.reverse();
    format!("\u{2026}\\{}", kept.join("\\"))
}

/// The first of `candidates` (longest first, e.g. `"name size"` then
/// `"name"`) that `fits`; failing all, the last one cut short with `…`
/// (at least one character kept); `None` when even that does not fit.
pub fn fit_label(candidates: &[String], fits: impl Fn(&str) -> bool) -> Option<String> {
    if let Some(c) = candidates.iter().find(|c| fits(c)) {
        return Some(c.clone());
    }
    let last: Vec<char> = candidates.last()?.chars().collect();
    (1..last.len())
        .rev()
        .map(|k| format!("{}\u{2026}", last[..k].iter().collect::<String>()))
        .find(|s| fits(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_fit_whole_then_shorter_then_elided_or_not_at_all() {
        let c = vec![
            "System Volume 7.0 GB".to_string(),
            "System Volume".to_string(),
        ];
        let within = |n: usize| move |s: &str| s.chars().count() <= n;
        assert_eq!(
            fit_label(&c, within(30)).as_deref(),
            Some("System Volume 7.0 GB")
        );
        assert_eq!(fit_label(&c, within(14)).as_deref(), Some("System Volume"));
        assert_eq!(fit_label(&c, within(8)).as_deref(), Some("System \u{2026}"));
        assert_eq!(fit_label(&c, within(1)), None);
        assert_eq!(fit_label(&[], within(10)), None);
    }

    const GIB: u64 = 1 << 30;
    const NOW: i64 = 1_794_936_421; // Tue 2026-11-17 17:27:01 UTC

    #[test]
    fn sizes_and_signs() {
        assert_eq!(size(1500), "2 KB");
        assert_eq!(size(850 << 20), "850 MB");
        assert_eq!(signed((81 * GIB as i64) / 10), "+8.1 GB");
        assert_eq!(signed(-(22 * GIB as i64) / 10), "\u{2212}2.2 GB");
        assert_eq!(signed(0), "0 KB");
    }

    #[test]
    fn ago_text() {
        assert_eq!(ago(NOW - 5, NOW), "just now");
        assert_eq!(ago(NOW - 12 * 60, NOW), "12 min ago");
        assert_eq!(ago(NOW - 2 * 3_600, NOW), "2 h ago");
        assert_eq!(ago(NOW - 3 * DAY, NOW), "3 d ago");
    }

    #[test]
    fn when_text() {
        assert_eq!(when(NOW, 0, NOW, 0), "Tue 17:27");
        assert_eq!(when(NOW - DAY, 3_600, NOW, 3_600), "Mon 18:27", "offset");
        assert_eq!(when(NOW - 10 * DAY, 0, NOW, 0), "7 Nov 17:27");
        assert_eq!(when(NOW - 400 * DAY, 0, NOW, 0), "13 Oct 2025");
    }

    #[test]
    fn mount_and_elide() {
        assert_eq!(mount_name(r"C:\"), "C:");
        assert_eq!(mount_name(r"C:\dev\"), r"C:\dev");
        assert_eq!(elide_start(r"C:\a\b", 20), r"C:\a\b");
        assert_eq!(
            elide_start(r"C:\Users\slain\AppData\Local\wsl\ext4.vhdx", 16),
            "\u{2026}\\wsl\\ext4.vhdx"
        );
        assert_eq!(
            elide_start(r"C:\x\verylongfilename.bin", 5),
            "\u{2026}\\verylongfilename.bin"
        );
    }
}
