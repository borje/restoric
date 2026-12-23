//! Text formats shared by the UI and messages.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use unicode_width::UnicodeWidthStr;

/// Within about six months of `now`, where a date without its year is
/// unambiguous; `ls -l` draws the same line.
fn recent(t: Timestamp, now: Timestamp) -> bool {
    now.duration_since(t).abs() < SignedDuration::from_hours(24 * 182)
}

/// `Sep 06 18:03` in local time, or `Sep 06  2024` when it isn't recent:
/// the year instead of the time of day, as `ls -l` does. Both are 12
/// columns wide.
pub fn time(t: Timestamp, tz: &TimeZone, now: Timestamp) -> String {
    let f = if recent(t, now) {
        "%b %d %H:%M"
    } else {
        "%b %d  %Y"
    };
    t.to_zoned(tz.clone()).strftime(f).to_string()
}

/// `Sep 06`, or `Sep 06 2024` when it isn't recent.
pub fn day(t: Timestamp, tz: &TimeZone, now: Timestamp) -> String {
    let f = if recent(t, now) { "%b %d" } else { "%b %d %Y" };
    t.to_zoned(tz.clone()).strftime(f).to_string()
}

/// `Sep 06`, or `Sep '24` when it isn't recent: always 6 or 7 cells,
/// for the short Versions column.
pub fn short(t: Timestamp, tz: &TimeZone, now: Timestamp) -> String {
    let f = if recent(t, now) { "%b %d" } else { "%b '%y" };
    t.to_zoned(tz.clone()).strftime(f).to_string()
}

/// `737 B`, `1.3K`, `4.0M`, `2.1G`
pub fn size(n: u64) -> String {
    const K: f64 = 1024.0;
    let f = n as f64;
    if n < 1024 {
        format!("{n} B")
    } else if f < K * K {
        format!("{:.1}K", f / K)
    } else if f < K * K * K {
        format!("{:.1}M", f / (K * K))
    } else {
        format!("{:.1}G", f / (K * K * K))
    }
}

/// A folder still being counted, with the items read so far: `…`,
/// `…740`, `…3.2k`, `…68k`, `…1.2M`.
pub fn counting(seen: u64) -> String {
    let f = seen as f64;
    match seen {
        0 => "…".into(),
        1..1_000 => format!("…{seen}"),
        1_000..10_000 => format!("…{:.1}k", f / 1e3),
        10_000..1_000_000 => format!("…{}k", seen / 1_000),
        _ => format!("…{:.1}M", f / 1e6),
    }
}

/// The path with the home folder as `~`.
pub fn path(p: &Path, home: Option<&Path>) -> String {
    if let Some(h) = home
        && let Ok(rest) = p.strip_prefix(h)
    {
        return if rest.as_os_str().is_empty() {
            "~".to_string()
        } else {
            format!("~/{}", rest.display())
        };
    }
    p.display().to_string()
}

/// `just now`, `5 min ago`, `3 h ago`, `2 d ago`
pub fn ago(d: SignedDuration) -> String {
    let s = d.as_secs().max(0);
    if s < 60 {
        "just now".to_string()
    } else if s < 3600 {
        format!("{} min ago", s / 60)
    } else if s < 86_400 {
        format!("{} h ago", s / 3600)
    } else {
        format!("{} d ago", s / 86_400)
    }
}

/// A length of time in at most 4 cells: `45m`, `6h`, `7d`, `3w`, `5mo`, `2y`.
pub fn span(d: SignedDuration) -> String {
    let m = d.as_secs().max(0) / 60;
    let (h, days) = (m / 60, m / 1440);
    match days {
        _ if m < 60 => format!("{m}m"),
        0 => format!("{h}h"),
        1..14 => format!("{days}d"),
        14..60 => format!("{}w", days / 7),
        60..730 => format!("{}mo", days / 30),
        _ => format!("{}y", days / 365),
    }
}

/// Whether `p` is `~` or under it: a path only a home folder can expand.
fn in_home(p: &str) -> bool {
    p == "~" || p.starts_with("~/")
}

/// `p` with a leading `~` replaced by `home`. A `~` path without a home
/// folder to expand it with is an error that names it: never a folder
/// called `~` wherever restoric was started.
pub fn expand_home(p: &str, home: Option<&Path>) -> Result<PathBuf> {
    if !in_home(p) {
        return Ok(PathBuf::from(p));
    }
    let h = home.with_context(|| format!("{p} needs HOME set to expand its ~"))?;
    Ok(match p.get(2..) {
        Some(rest) => h.join(rest),
        None => h.to_path_buf(),
    })
}

pub fn width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// `s` cut to `w` columns, ending in `…` when cut.
pub fn fit(s: &str, w: usize) -> String {
    if width(s) <= w {
        return s.to_string();
    }
    if w == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if used + cw > w - 1 {
            break;
        }
        out.push(c);
        used += cw;
    }
    out.push('…');
    out
}

/// `s` cut to `w` columns in the middle, with `…` there when cut: the ends
/// of a path or URL say more than its middle.
pub fn fit_middle(s: &str, w: usize) -> String {
    if width(s) <= w {
        return s.to_string();
    }
    let mut tail = Vec::new();
    let mut used = 0;
    for c in s.chars().rev() {
        let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if used + cw > w.saturating_sub(1) / 2 {
            break;
        }
        tail.push(c);
        used += cw;
    }
    let head = fit(s, w - used);
    head + &tail.iter().rev().collect::<String>()
}

/// Words wrapped to `w` columns.
pub fn wrap(text: &str, w: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut line = String::new();
    // The line's width so far, kept up rather than measured again for
    // every character of a long path.
    let mut used = 0;
    for word in text.split(' ') {
        if !line.is_empty() && used + 1 + width(word) > w {
            out.push(std::mem::take(&mut line));
            used = 0;
        }
        if !line.is_empty() {
            line.push(' ');
            used += 1;
        }
        // A word wider than a line (a path) is broken where the line ends.
        for c in word.chars() {
            let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
            if !line.is_empty() && used + cw > w {
                out.push(std::mem::take(&mut line));
                used = 0;
            }
            line.push(c);
            used += cw;
        }
    }
    if !line.is_empty() {
        out.push(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(size(737), "737 B");
        assert_eq!(size(1331), "1.3K");
        assert_eq!(size(5 << 20), "5.0M");
    }

    #[test]
    fn fits_and_wraps() {
        assert_eq!(fit("config.go", 20), "config.go");
        assert_eq!(fit("a-very-long-name.go", 8), "a-very-…");
        let url = "sftp:nas:/a/very/long/backup/path";
        assert_eq!(fit_middle(url, 40), url);
        assert_eq!(fit_middle(url, 16), "sftp:nas…up/path");
        assert_eq!(width(&fit_middle(url, 17)), 17);
        assert_eq!(fit_middle(url, 1), "…");
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
        assert_eq!(
            wrap("at /a/long/path done", 7),
            ["at", "/a/long", "/path", "done"]
        );
        assert_eq!(wrap("x åäöåäö", 4), ["x", "åäöå", "äö"]);
        assert_eq!(wrap("ab cdef gh", 4), ["ab", "cdef", "gh"]);
        assert_eq!(wrap("/a/b/c/d/e", 3), ["/a/", "b/c", "/d/", "e"]);
    }

    #[test]
    fn paths() {
        let home = Path::new("/home/bege");
        assert_eq!(path(Path::new("/home/bege/dev"), Some(home)), "~/dev");
        assert_eq!(path(Path::new("/etc"), Some(home)), "/etc");
        let expand = |p, home| expand_home(p, home).unwrap();
        assert_eq!(expand("~/x", Some(home)), PathBuf::from("/home/bege/x"));
        assert_eq!(expand("/x", Some(home)), PathBuf::from("/x"));
        assert_eq!(expand("~", Some(home)), home);
        assert_eq!(expand("~x", Some(home)), PathBuf::from("~x"));
        assert_eq!(expand("~x", None), PathBuf::from("~x"));
        // Without a home folder `~` names nothing: an error that says so.
        for p in ["~", "~/x"] {
            let err = expand_home(p, None).unwrap_err().to_string();
            assert!(err.contains(p) && err.contains("HOME"), "{err}");
        }
        assert!(in_home("~") && in_home("~/x") && !in_home("~x"));
    }

    #[test]
    fn ages() {
        assert_eq!(ago(SignedDuration::from_secs(5)), "just now");
        assert_eq!(ago(SignedDuration::from_mins(7)), "7 min ago");
        assert_eq!(ago(SignedDuration::from_hours(3)), "3 h ago");
        assert_eq!(ago(SignedDuration::from_hours(50)), "2 d ago");
    }

    #[test]
    fn span_fits_four_cells() {
        let h = |n: i64| SignedDuration::from_hours(n);
        assert_eq!(span(SignedDuration::from_mins(45)), "45m");
        assert_eq!(span(h(6)), "6h");
        assert_eq!(span(h(24 * 7)), "7d");
        assert_eq!(span(h(24 * 21)), "3w");
        assert_eq!(span(h(24 * 150)), "5mo");
        assert_eq!(span(h(24 * 365 * 3)), "3y");
    }
}
