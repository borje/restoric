//! The folder view's panes: the Versions column, the
//! listing and the preview.

use ratatui::layout::Rect;
use ratatui::style::Modifier;

use super::{Grid, TOP, fmt, icons, panes, preview};
use crate::app::{Action, App, Row, Track};
use crate::index::folder::Counts;
use crate::index::listing::Delta;
use crate::index::timeline::ChangeKind;

/// Writes `+1~3−1` (parts joined by `gap`) at (x, y), stopping before `end`.
pub fn put_counts(g: &mut Grid, x: u16, y: u16, c: &Counts, gap: &str, end: u16) -> u16 {
    let t = g.theme.clone();
    let parts = [
        (c.added, "+", t.added),
        (c.changed, "~", t.changed),
        (c.deleted, "−", t.deleted),
    ];
    let mut x = x;
    let mut first = true;
    for (n, sign, style) in parts {
        if n == 0 {
            continue;
        }
        let s = format!("{}{sign}{n}", if first { "" } else { gap });
        x = g.put_to(x, y, &s, style, end);
        first = false;
    }
    x
}

/// Width of what `put_counts` writes.
pub fn counts_width(c: &Counts, gap: &str) -> u16 {
    let parts: Vec<String> = [(c.added, "+"), (c.changed, "~"), (c.deleted, "−")]
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, s)| format!("{s}{n}"))
        .collect();
    fmt::width(&parts.join(gap)) as u16
}

enum VRow {
    /// What changed on disk since the newest snapshot.
    Now,
    /// A version: the snapshot index where the folder changed.
    Version(usize),
    /// Snapshots `from..=to` where nothing changed.
    Fold { from: usize, to: usize },
}

/// The Versions column's rows, newest first, made as they're read so a
/// draw builds only the ones on screen.
fn vrows(s: &Track) -> impl Iterator<Item = VRow> + '_ {
    let versions = s.points.iter().enumerate().rev();
    let versions = versions.filter(|(_, p)| p.kind != ChangeKind::Deleted);
    std::iter::once(VRow::Now).chain(versions.flat_map(move |(k, p)| {
        let v = p.index;
        // Up to the next change point of any kind.
        let next = s.points.get(k + 1).map_or(s.set.len(), |p| p.index);
        let fold = (next > v + 1).then_some(VRow::Fold {
            from: v + 1,
            to: next - 1,
        });
        fold.into_iter().chain(std::iter::once(VRow::Version(v)))
    }))
}

pub fn draw(app: &App, g: &mut Grid) {
    let t = g.theme.clone();
    let p = panes(g.cols());
    let bottom = g.rows() - 2;
    let height = (bottom - TOP + 1) as usize;
    let i = app.idx();

    // Versions column.
    if let Some((v0, v1)) = p.versions {
        g.vline(v1 + 1, TOP, bottom);
        g.hits.versions = Some(Rect::new(
            g.area.x + v0,
            g.area.y + TOP,
            v1 - v0 + 1,
            height as u16,
        ));
        match app.state() {
            Some(s) if s.loaded() => {
                let on = |r: &VRow| match r {
                    VRow::Now => app.on_disk(),
                    VRow::Version(v) => *v == i,
                    VRow::Fold { from, to } => (*from..=*to).contains(&i),
                };
                let noted = |v: usize| {
                    let n = &s.set[v];
                    !n.label.is_empty() || n.description.is_some()
                };
                // ponytail: finding the selected row still walks every version
                // (no allocation); cache row positions in Track if that shows.
                let sr = vrows(s).position(|r| on(&r)).unwrap_or(0);
                let off = sr
                    .saturating_sub(height / 2)
                    .min(vrows(s).count().saturating_sub(height));
                // Where the counts start: after the date and a gap.
                let counts_at = if p.compact { 9 } else { 14 };
                for (k, row) in vrows(s).skip(off).take(height).enumerate() {
                    let row = &row;
                    let y = TOP + k as u16;
                    let here = on(row);
                    match row {
                        VRow::Now => {
                            if here {
                                g.fill(y, v0, v1, t.selected);
                                g.put(v0, y, "▶", t.accent);
                            }
                            let style = if here { t.live.patch(t.bold) } else { t.live };
                            let label = if p.compact { "on disk " } else { "on disk  " };
                            let c = g.put(v0 + 1, y, label, style);
                            match app.live.get(&app.folder) {
                                Some(lc) if !lc.is_empty() => {
                                    put_counts(g, c, y, lc, "", v1 + 1);
                                }
                                Some(_) => {
                                    let same = if p.compact { "=" } else { "= latest" };
                                    g.put_to(c, y, same, t.dim, v1 + 1);
                                }
                                None => {
                                    g.put(c, y, "…", t.dim);
                                }
                            }
                            g.hit(v0, v1 + 1, y, Action::GoDisk);
                        }
                        VRow::Fold { from, to } => {
                            let n = to - from + 1;
                            if here {
                                // The snapshot the cursor is on, unchanged
                                // from the version below: `Oct 02 12:21  = ·2`.
                                g.fill(y, v0, v1, t.selected);
                                g.put(v0, y, "▶", t.accent);
                                let date = match p.compact {
                                    true => fmt::short(s.set[i].time, &app.tz, app.clock()),
                                    false => fmt::time(s.set[i].time, &app.tz, app.clock()),
                                };
                                g.put(v0 + 1, y, &date, t.bold);
                                g.put_to(v0 + counts_at, y, &format!("= ·{n}"), t.dim, v1);
                            } else {
                                // How many, and for how long nothing changed:
                                // from the version below to the last of them.
                                let quiet =
                                    fmt::span(s.set[*to].time.duration_since(s.set[from - 1].time));
                                let one = if n == 1 { "snapshot" } else { "snapshots" };
                                let long = format!("┄ {n} {one} · {quiet}");
                                let label = if p.compact {
                                    format!("┄ {n} · {quiet}")
                                } else if fmt::width(&long) <= (v1 - v0 - 2) as usize {
                                    long
                                } else {
                                    format!("┄ {n} snaps · {quiet}")
                                };
                                g.put_to(v0 + 2, y, &label, t.dim2, v1);
                            }
                            // A click goes to the newest labelled snapshot, if any.
                            let labelled = (*from..=*to).rev().find(|&j| noted(j));
                            if labelled.is_some() {
                                g.put(v1, y, "▵", t.dim);
                            }
                            g.hit(v0, v1 + 1, y, Action::GoSnapshot(labelled.unwrap_or(*to)));
                        }
                        VRow::Version(v) => {
                            if here {
                                g.fill(y, v0, v1, t.selected);
                                g.put(v0, y, "▶", t.accent);
                            }
                            let date = match p.compact {
                                true => fmt::short(s.set[*v].time, &app.tz, app.clock()),
                                false => fmt::time(s.set[*v].time, &app.tz, app.clock()),
                            };
                            g.put(v0 + 1, y, &date, if here { t.bold } else { t.text });
                            if let Some(c) = s.counts.get(v) {
                                let end = if noted(*v) { v1 } else { v1 + 1 };
                                put_counts(g, v0 + counts_at, y, c, "", end);
                            }
                            if noted(*v) {
                                g.put(v1, y, "▵", t.dim);
                            }
                            g.hit(v0, v1 + 1, y, Action::GoSnapshot(*v));
                        }
                    }
                }
            }
            _ => {
                g.put(v0 + 1, TOP, "indexing…", t.dim);
            }
        }
    }

    // Listing.
    let (l0, l1) = p.listing;
    g.hits.listing = Some(Rect::new(
        g.area.x + l0,
        g.area.y + TOP,
        l1 - l0 + 1,
        height as u16,
    ));
    let rows = app.rows();
    let off = app
        .sel
        .saturating_sub(height / 2)
        .min(rows.len().saturating_sub(height));
    // The Δ column is as wide as its widest visible entry, one cell from the divider.
    let dw = rows
        .iter()
        .skip(off)
        .take(height)
        .filter_map(|r| app.entry(*r))
        .map(|e| match &e.delta {
            Delta::Same => 0,
            Delta::Gone(_) => 4,
            Delta::Counting { seen, .. } => fmt::counting(*seen).chars().count() as u16,
            Delta::Counts(c) | Delta::New(c) => counts_width(c, ""),
            _ => 1,
        })
        .max()
        .unwrap_or(0);
    let dx = l1 - dw;
    let se = if dw > 0 { dx - 2 } else { l1 };
    let nw = se.saturating_sub(6 + l0 + 3) as usize;
    let ghost = t.dim.add_modifier(Modifier::ITALIC);
    for (k, row) in rows.iter().enumerate().skip(off).take(height) {
        let y = TOP + (k - off) as u16;
        if k == app.sel {
            g.fill(y, l0, l1, t.selected);
        }
        g.hit(l0, l1 + 1, y, Action::ClickRow(k));
        if app.is_marked(k, *row) {
            g.put(l0, y, "┃", t.accent.patch(t.bold));
        }
        let Some(e) = app.entry(*row) else {
            if *row == Row::Up {
                g.put(l0 + 3, y, "..", t.dir);
            }
            continue;
        };
        let (icon, icon_style) = icons::icon(&e.node, &t, app.icons, k == app.sel);
        // The space is written too: kitty draws a Nerd Font icon two cells wide only
        // when a real space follows, and a never-written cell is not one.
        // ponytail: the icon's color is what gets the space sent; with colors off
        // it still isn't, force a full first redraw if that matters.
        g.put(l0 + 1, y, &format!("{icon} "), icon_style);
        let mut name = e.node.name.to_string_lossy().into_owned();
        if e.is_dir() {
            name.push('/');
        }
        let mut style = match e.delta {
            Delta::Deleted => t.deleted.add_modifier(t.strike),
            Delta::Gone(_) => ghost,
            _ if e.is_dir() => t.dir,
            _ => t.text,
        };
        if app.matches(*row) {
            style = style.patch(t.accent).add_modifier(Modifier::UNDERLINED);
        }
        g.put(l0 + 3, y, &fmt::fit(&name, nw), style);
        if !e.is_dir() {
            let s = fmt::size(e.node.size);
            let size_style = if e.is_gone() { t.dim } else { t.text };
            g.put(se - fmt::width(&s) as u16, y, &s, size_style);
        } else if app.sizes
            && !app.on_disk()
            && let Some(tree) = e.node.subtree
        {
            let s = app
                .tree_sizes
                .get(&tree)
                .map_or("…".to_string(), |s| fmt::size(s.bytes));
            g.put(se - fmt::width(&s) as u16, y, &s, t.dim);
        }
        match &e.delta {
            Delta::Deleted => {
                g.put(dx, y, "−", t.deleted);
            }
            Delta::Gone(_) => {
                g.put_to(dx, y, "gone", ghost, l1 + 1);
            }
            Delta::Added => {
                g.put(dx, y, "+", t.added);
            }
            Delta::Changed => {
                g.put(dx, y, "~", t.changed);
            }
            Delta::Counts(c) | Delta::New(c) => {
                put_counts(g, dx, y, c, "", l1 + 1);
            }
            Delta::Counting { seen, .. } => {
                g.put(dx, y, &fmt::counting(*seen), t.dim);
            }
            Delta::Same => {}
        }
    }
    let y = TOP + (rows.len() - off).min(height) as u16;
    // ".." alone is a listing with no entries.
    let empty = rows.iter().all(|r| *r == Row::Up);
    match app.listing() {
        Some(Some(_)) if empty && y <= bottom => {
            g.put(l0 + 3, y, "empty", t.dim);
        }
        None if y <= bottom => {
            g.put(l0 + 3, y, "loading…", t.dim);
        }
        Some(None) if y <= bottom => {
            let what = if app.on_disk() {
                "not on disk"
            } else {
                "not in this snapshot"
            };
            g.put(l0 + 3, y, what, t.dim);
        }
        _ => {}
    }
    // Hints about hidden rows, bottom up, where the listing leaves room.
    let mut hints: Vec<(String, Action)> = Vec::new();
    let hidden = app.hidden();
    if hidden > 0 {
        hints.push((
            format!("{hidden} deleted · . to show"),
            Action::ToggleDeleted,
        ));
    }
    let new_hidden = app.new_hidden();
    if new_hidden > 0 {
        hints.push((
            format!("{new_hidden} not backed up · zn to show"),
            Action::HideNew,
        ));
    }
    let same_hidden = app.same_hidden();
    if same_hidden > 0 {
        hints.push((
            format!("{same_hidden} unchanged · zc to show"),
            Action::ChangesOnly,
        ));
    }
    for (n, (label, a)) in hints.into_iter().enumerate() {
        if rows.len() + n < height {
            g.put_act(l0 + 3, bottom - n as u16, &label, t.dim2, a);
        }
    }

    if let Some((p0, p1)) = p.preview {
        g.vline(p0 - 1, TOP, bottom);
        // Scrollbar thumb over the divider when the listing overflows.
        if rows.len() > height && height > 0 {
            let len = (height * height / rows.len()).max(1);
            let pos = off * (height - len) / (rows.len() - height);
            for i in 0..len {
                g.put(p0 - 1, TOP + (pos + i) as u16, "┃", t.dim);
            }
        }
        preview::folder_view(app, g, p0 + 1, p1, TOP, bottom);
    }
}
