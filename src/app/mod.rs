//! App state: what's on screen and what's loaded. The UI
//! draws from this; repository and disk work goes out as [`Request`]s in
//! `outbox` and comes back through [`App::apply`].

pub mod cmdline;
pub mod keys;
pub mod selection;

use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jiff::tz::TimeZone;

use crate::diff::{
    self, DIFF_LIMIT, DiffKey, FORCED_LIMIT, FileDiff, HunkLine, PreviewDiff, PreviewKey, SideKey,
};
use crate::index::NodeRef;
use crate::index::find::Found;
use crate::index::fingerprint::{self, Fp};
use crate::index::folder::{Counts, Size};
use crate::index::listing::{self, Delta, Entry};
use crate::index::timeline::{ChangeKind, ChangePoint};
use crate::index::timeline::{Filter, covers, explain_empty};
use crate::index::versions::{Run, run_at};
use crate::index::{Mode, ModeSwitch, Version, fold};
use crate::repo::{FileBytes, Node, NodeKind, SnapshotId, SnapshotInfo, TreeId};
use crate::restore::{self, How, Places, Plan, PlanFor, Target};
use crate::ui::fmt;
use crate::worker::{Cancel, Request, Response, Side};
use cmdline::{Input, InputKind};
use ratatui::crossterm::event::{KeyCode, KeyModifiers};
pub use selection::Restoring;
use selection::{Confirm, Dialog};

/// Things the event loop does outside the app: they need the terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    Clipboard(String),
    /// Show a file in `$PAGER`.
    Pager {
        name: String,
        bytes: Vec<u8>,
    },
}

/// What's known about one path over time: the current folder, or the
/// selected entry (its "item track").
#[derive(Debug)]
pub struct Track {
    /// The timeline set: this machine's snapshots that cover the path.
    pub set: Arc<Vec<SnapshotInfo>>,
    /// What's at the path in each snapshot; `None` while indexing.
    pub refs: Option<Arc<Vec<NodeRef>>>,
    pub points: Vec<ChangePoint>,
    /// Versions and missing periods, oldest first.
    pub runs: Vec<Run>,
    /// Counts at change points, by snapshot index (folders only).
    pub counts: HashMap<usize, Counts>,
    pub progress: Option<(usize, usize)>,
}

impl Track {
    fn new(set: Arc<Vec<SnapshotInfo>>) -> Self {
        Track {
            set,
            refs: None,
            points: Vec::new(),
            runs: Vec::new(),
            counts: HashMap::new(),
            progress: None,
        }
    }

    pub fn loaded(&self) -> bool {
        self.refs.is_some()
    }

    /// Whether the path exists at `set[i]` (assumed while indexing).
    pub fn exists(&self, i: usize) -> bool {
        self.refs
            .as_ref()
            .is_none_or(|r| r.get(i).is_some_and(|r| r.exists()))
    }

    pub fn is_change(&self, i: usize) -> bool {
        self.points.iter().any(|p| p.index == i)
    }

    /// Change points where the path exists: its versions, oldest first.
    pub fn versions(&self) -> Vec<usize> {
        self.points
            .iter()
            .filter(|p| p.kind != ChangeKind::Deleted)
            .map(|p| p.index)
            .collect()
    }

    /// The version `i` belongs to: the last version at or before it.
    pub fn version_at(&self, i: usize) -> Option<usize> {
        self.versions().into_iter().rev().find(|&v| v <= i)
    }

    /// Index of a snapshot in this track's set.
    pub fn index_of(&self, id: SnapshotId) -> Option<usize> {
        self.set.iter().position(|s| s.id == id)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    /// `..`
    Up,
    Entry(usize),
    /// An item deleted earlier, shown with `.`.
    Ghost(usize),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PreviewMode {
    #[default]
    Content,
    /// An inline diff against the file on disk.
    Disk,
}

/// The versions of one file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionsView {
    pub path: PathBuf,
    /// Index into the runs, newest first.
    pub sel: usize,
    /// The `on disk` row is selected: the file on disk, the version after
    /// the newest one. `sel` is then 0.
    pub disk: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffMode {
    /// The selected version → the file on disk (`c`).
    Disk,
    /// The version before → the selected version (`p`).
    Previous,
    /// The version in the pinned base snapshot → the selected version (`b`).
    Base,
}

/// The full-screen diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffView {
    pub path: PathBuf,
    /// Index into the runs, newest first; always a version that exists.
    pub run: usize,
    pub mode: DiffMode,
    /// The version shown is the file on disk, and `run` (the newest
    /// version that exists) is the one before it: the diff is `run` →
    /// disk whatever the mode.
    pub disk: bool,
    pub scroll: usize,
    /// Read past the size limit (asked for with ⏎).
    pub force: bool,
    /// Back to the versions view rather than the folder.
    pub from_versions: bool,
}

/// `:find` results.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FindView {
    pub query: String,
    /// Where it searched from, and the snapshots it searched.
    pub root: PathBuf,
    pub set: Arc<Vec<SnapshotInfo>>,
    /// Each with whether it's on disk now.
    pub results: Vec<(Found, bool)>,
    /// `(done, total)` while still searching.
    pub progress: Option<(usize, usize)>,
    pub sel: usize,
    /// Stops the search when the view is left.
    pub cancel: Cancel,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum View {
    #[default]
    Folder,
    Versions(VersionsView),
    Diff(DiffView),
    Find(FindView),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Down(usize),
    Up(usize),
    Top,
    Bottom,
    HalfDown,
    HalfUp,
    Parent,
    Open,
    Root,
    OlderChange,
    NewerChange,
    OlderSnapshot,
    NewerSnapshot,
    OldestChange,
    NewestChange,
    OlderItemChange,
    NewerItemChange,
    GoSnapshot(usize),
    /// The `on disk` row: view the files on disk.
    GoDisk,
    GoFolder(PathBuf),
    /// A click on a listing row: select it, or open it if it's selected.
    ClickRow(usize),
    /// A click on a row of the versions view.
    ClickVersion(usize),
    TogglePreview,
    /// Scroll the preview by this many lines.
    Scroll(isize),
    ToggleDeleted,
    /// Hide / show files and folders not in the newest snapshot, on disk (`zn`).
    HideNew,
    /// Hide / show what didn't change (`zc`).
    ChangesOnly,
    /// Show / hide folder sizes (`S`).
    Sizes,
    /// Pin / unpin this snapshot as the base to compare with (`b`); in
    /// the diff, compare with the base.
    Base,
    /// Full-screen diff against disk (`d`; `⏎` in the versions view).
    Diff,
    /// Full-screen diff against the previous version (`p` in versions and diff).
    DiffPrevious,
    NextHunk,
    PrevHunk,
    Back,
    ToggleMark,
    Visual,
    Yank,
    Paste,
    PasteOver,
    RestoreDialog,
    /// `cc` `cd` `cf`
    Copy(char),
    CommandLine,
    /// `esc`: leave visual mode, then clear the selection.
    Escape,
    /// `/`, `f`, `s`
    Search,
    FilterInput,
    Find,
    NextMatch,
    PrevMatch,
    /// A click on a find result: select it, or go there if selected.
    ClickFound(usize),
    /// A click on a restore dialog option: select it, or restore if selected.
    DialogOption(usize),
    /// `o`: show the file in `$PAGER`.
    Pager,
    DialogRestore,
    DialogCancel,
    ConfirmYes,
    ConfirmNo,
    Help,
    /// `i`: details of the snapshot on screen.
    Info,
    Prefix(char),
    /// `q`: back one level; from the folder view, to the picker or out.
    Leave,
    Quit,
}

impl Action {
    /// Motions that take a count (`3H`, `5j`, `2J`).
    pub fn repeats(&self) -> bool {
        matches!(
            self,
            Action::Down(_)
                | Action::Up(_)
                | Action::HalfDown
                | Action::HalfUp
                | Action::OlderChange
                | Action::NewerChange
                | Action::OlderSnapshot
                | Action::NewerSnapshot
                | Action::OlderItemChange
                | Action::NewerItemChange
                | Action::Scroll(_)
                | Action::NextHunk
                | Action::PrevHunk
                | Action::NextMatch
                | Action::PrevMatch
        )
    }
}

/// A listing by version, the base it's compared with (`b`) and folder.
pub type ListingKey = (Version, Option<SnapshotId>, PathBuf);

/// The preview's diff, by its sides and the bytes it was made from.
type PreviewEntry = (PreviewKey, Arc<FileBytes>, Arc<FileBytes>, Arc<PreviewDiff>);

/// Lines added and removed going to the file on disk; `None` for binary.
pub type DiskStat = Option<(usize, usize)>;

/// Requests in flight, so each is sent once.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Pending {
    Track(PathBuf),
    Listing(Version, Option<SnapshotId>, PathBuf),
    Deleted(Version, PathBuf),
    Live(PathBuf),
    File(Fp),
    Disk(PathBuf),
    Node(PathBuf, usize),
    /// Asked once per folder; never forgotten.
    Counts(PathBuf),
    Diff(DiffKey),
    DiskStat(Fp, PathBuf),
    PreviewDiff(PreviewKey),
    Size(TreeId),
    Added(SnapshotId, Option<SnapshotId>, PathBuf),
}

impl Pending {
    /// Kept when the view moves on: their requests are never skipped.
    fn kept(&self, folder: &Path) -> bool {
        match self {
            Pending::Track(p) | Pending::Live(p) => p == folder,
            Pending::Counts(_) => true,
            _ => false,
        }
    }
}

pub struct App {
    pub tz: TimeZone,
    /// The home folder, shown as `~`.
    pub home: Option<PathBuf>,
    /// Every snapshot in the repository.
    everything: Vec<SnapshotInfo>,
    /// Which of them are this machine's; `:host`, `:tag`.
    pub filter: Filter,
    /// This machine's hosts. A filter host outside them is a foreign host
    ///: restores ask for a directory and `P` is off.
    pub mine: Vec<String>,
    /// The host picked in the picker, for the title bar.
    pub shown_host: Option<String>,
    /// The repository, credentials hidden, for the title bar.
    pub location: Option<String>,
    /// The session started in the picker: `q` in the folder view goes back to it.
    pub from_picker: bool,
    /// Set with `quit`: go back to the picker instead of quitting.
    pub to_picker: bool,
    /// The folder restoric started in: the default restore directory on a
    /// foreign host.
    pub start_dir: PathBuf,
    /// The last directory a foreign-host restore went to this session.
    pub last_dir: Option<PathBuf>,
    /// What the `restore to:` prompt will restore.
    pub(crate) pending_targets: Option<Vec<Target>>,
    /// The snapshots that pass the filter.
    all: Vec<SnapshotInfo>,
    /// Switches the worker's change detection (`:set strict`, `:set bytes`).
    pub mode_switch: Option<ModeSwitch>,
    /// What counts as a change.
    pub mode: Mode,
    /// "Today", for `:yesterday`; the clock when `None` (tests set it).
    pub now: Option<jiff::Timestamp>,
    /// `/`: matches are highlighted, `n` `N` step through them.
    pub search: String,
    /// `f`: only names containing it are listed.
    pub name_filter: String,
    /// Keys from the config's `[keys]`, before the built-in ones.
    pub keymap: HashMap<(KeyCode, KeyModifiers), Action>,
    /// Nerd Font icons (or the plain set).
    pub icons: bool,
    /// Files larger than this are diffed only on request.
    pub diff_limit: u64,
    /// `--at DATE`: where to start instead of the newest change.
    pub start_at: Option<String>,
    /// The backup root: `h` stops here.
    pub root: PathBuf,
    pub folder: PathBuf,
    /// The version being viewed: a snapshot, or the files on disk.
    pub snap: Version,
    pub view: View,
    pub tracks: HashMap<PathBuf, Track>,
    pub listings: HashMap<ListingKey, Option<Arc<Vec<Entry>>>>,
    /// Items deleted before the version before, by version and folder.
    pub deleted: HashMap<(Version, PathBuf), Arc<Vec<Entry>>>,
    /// What changed on disk since the newest snapshot, by path.
    pub live: HashMap<PathBuf, Counts>,
    /// `on disk` listings asked for, to stop their counting.
    walks: HashMap<(Option<SnapshotId>, PathBuf), Cancel>,
    /// File contents from the repository, by content.
    pub files: HashMap<Fp, Arc<FileBytes>>,
    /// File contents on disk (`None`: missing or not a file).
    pub disk_files: HashMap<PathBuf, Option<Arc<FileBytes>>>,
    /// Lines added and removed against disk, by (content, path).
    pub disk_stats: HashMap<(Fp, PathBuf), DiskStat>,
    /// Nodes at (path, snapshot index in the path's set).
    pub nodes: HashMap<(PathBuf, usize), Option<Node>>,
    /// Full-screen diffs.
    pub diffs: HashMap<DiffKey, Arc<FileDiff>>,
    /// Bumped when what was read from disk is forgotten, so diffs against
    /// disk asked for before are dropped.
    disk_epoch: u64,
    /// The preview's diff and the bytes it's of: only the latest is kept.
    preview_diff: Option<PreviewEntry>,
    pending: HashSet<Pending>,
    /// Show items deleted earlier (`.`).
    pub ghosts: bool,
    /// Hide files and folders not in the newest snapshot on the on disk
    /// version (`zn`).
    pub hide_new: bool,
    /// Hide what didn't change (`zc`).
    pub changes_only: bool,
    /// Show folder sizes (`S`).
    pub sizes: bool,
    /// The snapshot listings and `d` compare with instead of the one
    /// before (`b`).
    pub base: Option<SnapshotId>,
    /// What's under folder trees, once asked for with `S`.
    pub tree_sizes: HashMap<TreeId, Size>,
    /// What the overwrite being confirmed would change: for which
    /// targets, and the plan once the worker has it.
    pub plan: Option<(PlanFor, Option<Plan>)>,
    /// Bytes in files new or changed in a folder at a snapshot, against
    /// the base (`b`) or the snapshot before.
    pub added: HashMap<(SnapshotId, Option<SnapshotId>, PathBuf), u64>,
    pub preview: PreviewMode,
    /// Preview scroll; `None` until the preview picks its first line.
    pub scroll: Option<usize>,
    /// The first line the preview showed at the last draw.
    pub scroll_base: Cell<usize>,
    scroll_key: String,
    /// Index into [`App::rows`].
    pub sel: usize,
    sel_name: Option<OsString>,
    /// Digits typed before a motion.
    pub count: String,
    /// A prefix key waiting for the next key (`g`, `z`).
    pub prefix: Option<char>,
    pub help: bool,
    /// `i`: the details popup, of whichever snapshot is on screen.
    pub info: bool,
    /// A `c` pressed in the details popup: a second one copies the id.
    pub info_c: bool,
    pub message: Option<String>,
    /// Set once the user moves in time, so the start-up jump doesn't override it.
    moved: bool,
    pub quit: bool,
    pub outbox: Vec<Request>,
    /// Set when what's on screen changed, so stale requests can be skipped.
    pub bumped: bool,
    /// Rows in the listing pane, from the last draw (for half-page moves).
    pub page: usize,
    /// Selected names in the current folder (`Space`, `v`).
    pub marks: HashSet<OsString>,
    /// Visual mode's anchor row.
    pub visual: Option<usize>,
    /// What `y` yanked, for `p` and `P`.
    pub yanked: Option<Vec<Target>>,
    pub dialog: Option<Dialog>,
    pub confirm: Option<Confirm>,
    /// The restore that's running.
    pub restoring: Option<Restoring>,
    /// The `:` line being typed.
    pub input: Option<Input>,
    pub effects: Vec<Effect>,
    pub places: Places,
    /// Whether paths exist on disk (for the restore dialog).
    pub exists: HashMap<PathBuf, bool>,
}

/// What to add to a message when old copies an undo put back couldn't be
/// removed afterwards: the user's files are back, and the copies are
/// still taking up room in the undo folder, which only they can see to.
/// Empty when none are left.
fn copies_left(left: &[(PathBuf, String)], home: Option<&Path>) -> String {
    match left {
        [] => String::new(),
        [(p, why)] => format!(
            " The old copy couldn't be removed and stays at {}: {why}",
            fmt::path(p, home)
        ),
        [(p, why), ..] => format!(
            " {} old copies couldn't be removed and stay under {}: {why}",
            left.len(),
            fmt::path(restore::step_of(p), home)
        ),
    }
}

impl App {
    /// `everything` is every snapshot, of which `filter` picks this
    /// machine's; `folder` must be in some of those.
    pub fn new(
        everything: Vec<SnapshotInfo>,
        filter: Filter,
        folder: PathBuf,
        tz: TimeZone,
        home: Option<PathBuf>,
    ) -> Self {
        let all: Vec<SnapshotInfo> = everything
            .iter()
            .filter(|s| filter.matches(s))
            .cloned()
            .collect();
        let root = all
            .iter()
            .flat_map(|s| &s.paths)
            .filter(|p| folder.starts_with(p))
            .min_by_key(|p| p.components().count())
            .cloned()
            .unwrap_or_else(|| folder.clone());
        let mut app = App {
            tz: tz.clone(),
            home,
            everything,
            filter,
            mine: Vec::new(),
            shown_host: None,
            location: None,
            from_picker: false,
            to_picker: false,
            start_dir: folder.clone(),
            last_dir: None,
            pending_targets: None,
            all,
            mode_switch: None,
            mode: Mode::Content,
            now: None,
            search: String::new(),
            name_filter: String::new(),
            keymap: HashMap::new(),
            icons: false,
            diff_limit: DIFF_LIMIT,
            start_at: None,
            root,
            folder: folder.clone(),
            snap: Version::Snapshot(SnapshotId::default()),
            view: View::Folder,
            tracks: HashMap::new(),
            listings: HashMap::new(),
            deleted: HashMap::new(),
            live: HashMap::new(),
            walks: HashMap::new(),
            files: HashMap::new(),
            disk_files: HashMap::new(),
            disk_stats: HashMap::new(),
            nodes: HashMap::new(),
            diffs: HashMap::new(),
            disk_epoch: 0,
            preview_diff: None,
            pending: HashSet::new(),
            ghosts: false,
            hide_new: false,
            changes_only: false,
            sizes: false,
            plan: None,
            base: None,
            tree_sizes: HashMap::new(),
            added: HashMap::new(),
            preview: PreviewMode::Content,
            scroll: None,
            scroll_base: Cell::new(0),
            scroll_key: String::new(),
            sel: 0,
            sel_name: None,
            count: String::new(),
            prefix: None,
            help: false,
            info: false,
            info_c: false,
            message: None,
            moved: false,
            quit: false,
            outbox: Vec::new(),
            bumped: false,
            page: 20,
            marks: HashSet::new(),
            visual: None,
            yanked: None,
            dialog: None,
            confirm: None,
            restoring: None,
            input: None,
            effects: Vec::new(),
            places: Places::default_for(tz.clone()),
            exists: HashMap::new(),
        };
        let set = app.set_for(&folder);
        if let Some(last) = set.last() {
            app.snap = Version::Snapshot(last.id);
        }
        app.sel = usize::from(app.folder != app.root);
        app.ensure();
        app
    }

    pub fn set_for(&self, path: &Path) -> Arc<Vec<SnapshotInfo>> {
        if let Some(t) = self.tracks.get(path) {
            return t.set.clone();
        }
        let mut set: Vec<SnapshotInfo> = self
            .all
            .iter()
            .filter(|s| covers(s, path))
            .cloned()
            .collect();
        set.sort_by_key(|s| s.time);
        Arc::new(set)
    }

    /// The current folder's track.
    pub fn state(&self) -> Option<&Track> {
        self.tracks.get(&self.folder)
    }

    pub fn set(&self) -> Arc<Vec<SnapshotInfo>> {
        self.set_for(&self.folder)
    }

    /// Index of the viewed version in the folder's timeline set. On disk
    /// it's one past the newest snapshot.
    pub fn idx(&self) -> usize {
        let set = self.set();
        match self.snap {
            Version::Disk => set.len(),
            Version::Snapshot(id) => set
                .iter()
                .position(|s| s.id == id)
                .unwrap_or(set.len().saturating_sub(1)),
        }
    }

    /// Whether the files on disk are the version being viewed.
    pub fn on_disk(&self) -> bool {
        self.snap == Version::Disk
    }

    /// Index of the newest snapshot in the folder's set: what the files on
    /// disk are compared with.
    pub fn newest(&self) -> Option<usize> {
        self.set().len().checked_sub(1)
    }

    pub fn listing(&self) -> Option<&Option<Arc<Vec<Entry>>>> {
        self.listing_at(self.snap, &self.folder)
    }

    /// A folder's listing at a version, compared with the base if one is
    /// pinned.
    pub fn listing_at(&self, at: Version, folder: &Path) -> Option<&Option<Arc<Vec<Entry>>>> {
        self.listings.get(&(at, self.base, folder.to_path_buf()))
    }

    /// The pinned base snapshot (`b`).
    fn base_info(&self) -> Option<SnapshotInfo> {
        self.snapshot(self.base?).cloned()
    }

    /// Items deleted before the version before; none against a base,
    /// where the `−` rows already say what's gone since it.
    fn ghost_entries(&self) -> Option<&Arc<Vec<Entry>>> {
        if self.base.is_some() {
            return None;
        }
        self.deleted.get(&(self.snap, self.folder.clone()))
    }

    /// The name filter, as `name_passes` wants it.
    fn filter_key(&self) -> String {
        fold(&self.name_filter)
    }

    /// Whether the entry passes the name filter (`f`), given as `filter_key`.
    fn name_passes(e: &Entry, filter: &str) -> bool {
        filter.is_empty() || fold(&e.node.name.to_string_lossy()).contains(filter)
    }

    /// How many items deleted earlier are hidden, among those the name
    /// filter would show.
    pub fn hidden(&self) -> usize {
        if self.ghosts {
            return 0;
        }
        let filter = self.filter_key();
        self.ghost_entries().map_or(0, |g| {
            g.iter().filter(|e| Self::name_passes(e, &filter)).count()
        })
    }

    /// Hidden by `zn`: a file or folder not in the newest snapshot, on the
    /// on disk version.
    fn hidden_new(&self, e: &Entry) -> bool {
        self.hide_new
            && self.on_disk()
            && matches!(
                e.delta,
                Delta::Added | Delta::New(_) | Delta::Counting { new: true, .. }
            )
    }

    /// Hidden by `zc`: unchanged since the snapshot before (or, on disk,
    /// since the newest snapshot).
    fn hidden_same(&self, e: &Entry) -> bool {
        self.changes_only
            && match &e.delta {
                Delta::Same => true,
                Delta::Counts(c) => c.is_empty(),
                _ => false,
            }
    }

    /// How many listing rows `hides` hides, among those the name filter
    /// would show.
    fn count_hidden(&self, hides: impl Fn(&Entry) -> bool) -> usize {
        let filter = self.filter_key();
        match self.listing() {
            Some(Some(entries)) => entries
                .iter()
                .filter(|e| hides(e) && Self::name_passes(e, &filter))
                .count(),
            _ => 0,
        }
    }

    /// How many rows not in the backup `zn` hides.
    pub fn new_hidden(&self) -> usize {
        self.count_hidden(|e| self.hidden_new(e))
    }

    /// How many unchanged rows `zc` hides.
    pub fn same_hidden(&self) -> usize {
        self.count_hidden(|e| self.hidden_same(e))
    }

    /// Rows of the listing: `..` (below the root), then entries, with the
    /// items deleted earlier among them when shown.
    pub fn rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        if self.folder != self.root {
            rows.push(Row::Up);
        }
        let Some(Some(entries)) = self.listing() else {
            return rows;
        };
        let filter = self.filter_key();
        let shown = |e: &Entry| {
            !self.hidden_new(e) && !self.hidden_same(e) && Self::name_passes(e, &filter)
        };
        let ghosts: &[Entry] = match (self.ghosts, self.ghost_entries()) {
            (true, Some(g)) => g,
            _ => &[],
        };
        let (mut i, mut j) = (0, 0);
        while i < entries.len() || j < ghosts.len() {
            let take_entry = match (entries.get(i), ghosts.get(j)) {
                (Some(e), Some(g)) => listing::cmp(e, g) != Ordering::Greater,
                (Some(_), None) => true,
                _ => false,
            };
            if take_entry {
                if shown(&entries[i]) {
                    rows.push(Row::Entry(i));
                }
                i += 1;
            } else {
                if shown(&ghosts[j]) {
                    rows.push(Row::Ghost(j));
                }
                j += 1;
            }
        }
        rows
    }

    pub fn entry(&self, row: Row) -> Option<&Entry> {
        match row {
            Row::Up => None,
            Row::Entry(i) => self.listing()?.as_ref()?.get(i),
            Row::Ghost(i) => self.ghost_entries()?.get(i),
        }
    }

    pub fn selected(&self) -> Option<&Entry> {
        self.rows().get(self.sel).and_then(|r| self.entry(*r))
    }

    pub fn selected_path(&self) -> Option<PathBuf> {
        self.selected().map(|e| self.folder.join(&e.node.name))
    }

    /// The snapshot (index in the folder's set) where the selected entry is
    /// shown: this one, or the last one that had it if it's gone.
    pub fn entry_snapshot(&self, e: &Entry) -> usize {
        let i = self.idx();
        match e.delta {
            Delta::Deleted => i.saturating_sub(1),
            Delta::Gone(last) => last,
            // On disk, the newest snapshot: what the entry is compared with.
            _ => i.min(self.newest().unwrap_or(0)),
        }
    }

    /// Any snapshot in the repository, by id.
    pub fn snapshot(&self, id: SnapshotId) -> Option<&SnapshotInfo> {
        self.everything.iter().find(|s| s.id == id)
    }

    /// `i`: open the details popup on a snapshot. Moves in time keep it
    /// open (see `keys.rs`), so it follows [`App::info_snapshot`].
    fn show_info(&mut self) -> bool {
        match &self.view {
            View::Folder | View::Versions(_) if self.info_snapshot().is_none() => {
                self.message = Some("The files on disk aren't a snapshot.".into());
                false
            }
            View::Folder | View::Versions(_) => {
                self.info = true;
                true
            }
            _ => false,
        }
    }

    /// The snapshot on screen, or the selected version's, with its place
    /// among the snapshots (from 1, oldest first) and how many there are.
    /// `None` on disk.
    pub fn info_snapshot(&self) -> Option<(SnapshotInfo, usize, usize)> {
        let (set, i) = match &self.view {
            View::Folder if !self.on_disk() => (self.set(), self.idx()),
            View::Versions(v) if !v.disk => {
                let (r, _) = self.version_node(v)?;
                (self.tracks.get(&v.path)?.set.clone(), r.from)
            }
            _ => return None,
        };
        Some((set.get(i)?.clone(), i + 1, set.len()))
    }

    /// The file node shown in the preview of the versions view.
    pub fn version_node(&self, v: &VersionsView) -> Option<(Run, Option<&Node>)> {
        let t = self.tracks.get(&v.path)?;
        let run = *t.runs.iter().rev().nth(v.sel)?;
        let node = self
            .nodes
            .get(&(v.path.clone(), run.from))
            .and_then(Option::as_ref);
        Some((run, node))
    }

    /// The newest version of `path` in the snapshots: what the file on
    /// disk is compared with. `None` while the track loads, `Some(None)`
    /// when no snapshot has the file.
    pub fn latest_run(&self, path: &Path) -> Option<Option<usize>> {
        let t = self.tracks.get(path).filter(|t| t.loaded())?;
        Some(t.runs.iter().rev().find(|r| r.exists).map(|r| r.from))
    }

    /// The node of [`App::latest_run`], once known.
    pub fn latest_version(&self, path: &Path) -> Option<Option<&Node>> {
        match self.latest_run(path)? {
            None => Some(None),
            Some(s) => self.nodes.get(&(path.to_path_buf(), s)).map(Option::as_ref),
        }
    }

    fn request(&mut self, p: Pending, r: Request) {
        if self.pending.insert(p) {
            self.outbox.push(r);
        }
    }

    fn want_track(&mut self, path: &Path, item: bool) {
        if !self.tracks.contains_key(path) {
            let set = self.set_for(path);
            self.tracks
                .insert(path.to_path_buf(), Track::new(set.clone()));
            self.request(
                Pending::Track(path.to_path_buf()),
                Request::ChangePoints {
                    set,
                    path: path.to_path_buf(),
                    item,
                },
            );
        }
    }

    /// Counts at the folder's change points, newest first, in batches so
    /// the top of the Versions column fills first.
    fn want_counts(&mut self, folder: &Path) {
        let Some(t) = self.tracks.get(folder).filter(|t| t.loaded()) else {
            return;
        };
        let refs = t.refs.clone().unwrap_or_default();
        if !refs.iter().any(|r| matches!(r, NodeRef::Dir(_)))
            || !self.pending.insert(Pending::Counts(folder.to_path_buf()))
        {
            return;
        }
        let newest_first: Vec<usize> = t.points.iter().rev().map(|p| p.index).collect();
        for chunk in newest_first.chunks(64) {
            self.outbox.push(Request::PointCounts {
                path: folder.to_path_buf(),
                refs: refs.clone(),
                points: chunk.to_vec(),
            });
        }
    }

    fn want_live(&mut self, path: &Path) {
        // A disk listing on its way brings the counts with it.
        let listing = Pending::Listing(Version::Disk, None, path.to_path_buf());
        if !self.live.contains_key(path) && !self.pending.contains(&listing) {
            let set = self.set_for(path);
            self.request(
                Pending::Live(path.to_path_buf()),
                Request::Live {
                    set,
                    path: path.to_path_buf(),
                },
            );
        }
    }

    fn want_listing(&mut self, folder: &Path, at: Version) {
        if self.listing_at(at, folder).is_some() {
            return;
        }
        let Version::Snapshot(snap) = at else {
            return self.want_disk_listing(folder);
        };
        let set = self.set_for(folder);
        if let Some(i) = set.iter().position(|s| s.id == snap) {
            self.request(
                Pending::Listing(at, self.base, folder.to_path_buf()),
                Request::Listing {
                    set,
                    snap: i,
                    folder: folder.to_path_buf(),
                    base: self.base_info(),
                },
            );
        }
    }

    /// The folder on disk against the newest snapshot. Its `on disk`
    /// counts and the items deleted earlier come with it.
    fn want_disk_listing(&mut self, folder: &Path) {
        if self.listing_at(Version::Disk, folder).is_some() {
            return;
        }
        let pending = Pending::Listing(Version::Disk, self.base, folder.to_path_buf());
        if self.pending.contains(&pending) {
            return;
        }
        let set = self.set_for(folder);
        let cancel = Cancel::default();
        let key = (self.base, folder.to_path_buf());
        if let Some(old) = self.walks.insert(key, cancel.clone()) {
            old.cancel();
        }
        self.request(
            pending,
            Request::DiskListing {
                set,
                folder: folder.to_path_buf(),
                base: self.base_info(),
                cancel,
            },
        );
    }

    fn want_file(&mut self, node: &Node) {
        let key = fingerprint::content(node);
        if !self.files.contains_key(&key) {
            self.request(Pending::File(key), Request::ReadFile { node: node.clone() });
        }
    }

    fn want_disk(&mut self, path: &Path) {
        if !self.disk_files.contains_key(path) {
            self.request(
                Pending::Disk(path.to_path_buf()),
                Request::ReadDisk {
                    path: path.to_path_buf(),
                },
            );
        }
    }

    fn want_node(&mut self, path: &Path, i: usize) {
        if !self.nodes.contains_key(&(path.to_path_buf(), i)) {
            let set = self.set_for(path);
            self.request(
                Pending::Node(path.to_path_buf(), i),
                Request::Nodes {
                    set,
                    path: path.to_path_buf(),
                    snaps: vec![i],
                },
            );
        }
    }

    /// The node of the version before the one holding `s` (an index into
    /// the path's own set), once known.
    pub fn previous_version(&self, path: &Path, s: usize) -> Option<Option<&Node>> {
        let t = self.tracks.get(path).filter(|t| t.loaded())?;
        let (k, _) = run_at(&t.runs, s)?;
        let prev = t.runs[..k].iter().rev().find(|r| r.exists);
        match prev {
            None => Some(None),
            Some(r) => self
                .nodes
                .get(&(path.to_path_buf(), r.from))
                .map(Option::as_ref),
        }
    }

    /// Sends the requests for what's on screen and not yet loaded.
    fn ensure(&mut self) {
        let folder = self.folder.clone();
        self.want_track(&folder, false);
        // Before the counts: a disk listing brings them with it.
        self.want_listing(&folder, self.snap);
        self.want_live(&folder);
        self.want_counts(&folder);
        if self.set().is_empty() {
            return;
        }
        if self.sizes {
            self.want_sizes();
        }
        let key = (self.snap, folder.clone());
        if self.base.is_none() && !self.deleted.contains_key(&key) {
            let set = self.set();
            let req = match self.snap {
                Version::Disk => Request::DiskDeletedEarlier {
                    set,
                    folder: folder.clone(),
                },
                Version::Snapshot(_) => Request::DeletedEarlier {
                    set,
                    snap: self.idx(),
                    folder: folder.clone(),
                },
            };
            self.request(Pending::Deleted(self.snap, folder.clone()), req);
        }

        match self.view.clone() {
            View::Folder => self.ensure_selected(),
            View::Versions(v) => self.ensure_versions(&v),
            View::Diff(d) => self.ensure_diff(&d),
            View::Find(_) => {}
        }
        self.want_preview_diff();

        let key = self.preview_key();
        if key != self.scroll_key {
            self.scroll_key = key;
            self.scroll = None;
        }
    }

    /// The panes' size changed at the last draw (the terminal was
    /// resized): asks for what fits now.
    pub fn page_changed(&mut self) {
        self.ensure();
    }

    /// `S`: the size of every folder in the listing, and what this
    /// snapshot added to the folder. Snapshots only: disk has no trees.
    fn want_sizes(&mut self) {
        let Version::Snapshot(id) = self.snap else {
            return;
        };
        let trees: Vec<TreeId> = match self.listing() {
            Some(Some(entries)) => entries
                .iter()
                .filter(|e| e.is_dir())
                .filter_map(|e| e.node.subtree)
                .filter(|t| !self.tree_sizes.contains_key(t))
                .collect(),
            _ => return,
        };
        for tree in trees {
            self.request(Pending::Size(tree), Request::Size { tree });
        }
        let folder = self.folder.clone();
        if !self.added.contains_key(&(id, self.base, folder.clone())) {
            let (set, snap, base) = (self.set(), self.idx(), self.base_info());
            self.request(
                Pending::Added(id, self.base, folder.clone()),
                Request::Added {
                    set,
                    snap,
                    folder,
                    base,
                },
            );
        }
    }

    /// The listing's total, once every folder in it has its size: what
    /// `S` shows for the folder in the status bar.
    pub fn folder_size(&self) -> Option<u64> {
        let Some(Some(entries)) = self.listing() else {
            return None;
        };
        let mut total = 0;
        for e in entries.iter().filter(|e| e.delta != Delta::Deleted) {
            total += match e.node.subtree.filter(|_| e.is_dir()) {
                Some(t) => self.tree_sizes.get(&t)?.bytes,
                None => e.node.size,
            };
        }
        Some(total)
    }

    fn ensure_selected(&mut self) {
        let Some(e) = self.selected().cloned() else {
            return;
        };
        let path = self.folder.join(&e.node.name);
        self.want_track(&path, true);
        if self.on_disk() && !e.is_gone() {
            // An entry on disk: a folder's listing from disk; a file's bytes
            // from disk, and the newest snapshot's version for the margin
            // marks and `vs latest`. The entry's node is only what the
            // listing shows and is never read from the repository.
            if e.is_dir() {
                self.want_disk_listing(&path);
            }
            if e.is_dir() || e.node.kind != NodeKind::File {
                return;
            }
            self.want_disk(&path);
            if let Some(Some(s)) = self.latest_run(&path) {
                self.want_node(&path, s);
                if let Some(Some(node)) = self.nodes.get(&(path.clone(), s)).cloned() {
                    self.want_file(&node);
                }
            }
            return;
        }
        let s = self.entry_snapshot(&e);
        let snap_id = self.set().get(s).map(|x| x.id);
        if e.is_dir() {
            if let Some(id) = snap_id {
                self.want_listing(&path, Version::Snapshot(id));
            }
            return;
        }
        if e.node.kind != NodeKind::File {
            return;
        }
        match self.preview {
            PreviewMode::Content => {
                self.want_file(&e.node);
                // The version before, for the margin marks.
                let t = self.tracks.get(&path).filter(|t| t.loaded());
                let prev = t.and_then(|t| {
                    let s = t.index_of(snap_id?)?;
                    let (k, _) = run_at(&t.runs, s)?;
                    t.runs[..k].iter().rev().find(|r| r.exists).map(|r| r.from)
                });
                if let Some(p) = prev {
                    self.want_node(&path, p);
                    if let Some(Some(n)) = self.nodes.get(&(path.clone(), p)).cloned() {
                        self.want_file(&n);
                    }
                }
            }
            PreviewMode::Disk => {
                self.want_file(&e.node);
                self.want_disk(&path);
            }
        }
    }

    fn ensure_versions(&mut self, v: &VersionsView) {
        let path = v.path.clone();
        self.want_track(&path, false);
        self.want_disk(&path);
        let Some(t) = self.tracks.get(&path).filter(|t| t.loaded()) else {
            return;
        };
        let runs: Vec<Run> = t.runs.iter().rev().copied().collect();
        let starts: Vec<usize> = t
            .runs
            .iter()
            .rev()
            .filter(|r| r.exists)
            .map(|r| r.from)
            .take(200)
            .collect();
        for s in starts {
            self.want_node(&path, s);
            if let Some(Some(n)) = self.nodes.get(&(path.clone(), s)).cloned() {
                self.want_file(&n);
            }
        }
        let node = |s: usize| self.nodes.get(&(path.clone(), s)).cloned().flatten();
        let latest = runs.iter().find(|r| r.exists).and_then(|r| node(r.from));
        // VS DISK for the rows that can be on screen, and the newest
        // version (the `on disk` row's subtitle).
        let rows = runs
            .iter()
            .enumerate()
            .skip(v.sel.saturating_sub(self.page))
            .take(2 * self.page + 1)
            .filter(|(_, r)| r.exists)
            .filter_map(|(_, r)| node(r.from));
        let nodes: Vec<Node> = latest.into_iter().chain(rows).collect();
        for n in nodes {
            self.want_disk_stat(&n, &path);
        }
    }

    /// The two files the preview diffs, and the file's path: from a
    /// version in the repository to the one after (margin marks), or to
    /// the file on disk (`None`: `vs disk`; for the file on disk, its
    /// margin marks and `vs latest` against the newest version).
    pub fn preview_sides(&self) -> Option<(&Node, Option<&Node>, PathBuf)> {
        match &self.view {
            View::Folder => {
                let e = self.selected()?;
                if e.is_dir() || e.node.kind != NodeKind::File {
                    return None;
                }
                let path = self.folder.join(&e.node.name);
                if self.on_disk() && !e.is_gone() {
                    return Some((self.latest_version(&path)??, None, path));
                }
                if self.preview == PreviewMode::Disk {
                    return Some((&e.node, None, path));
                }
                let snap = self.set().get(self.entry_snapshot(e))?.id;
                let t = self.tracks.get(&path).filter(|t| t.loaded())?;
                let prev = self.previous_version(&path, t.index_of(snap)?)??;
                Some((prev, Some(&e.node), path))
            }
            View::Versions(v) => {
                let t = self.tracks.get(&v.path).filter(|t| t.loaded())?;
                let node = |r: &Run| self.nodes.get(&(v.path.clone(), r.from))?.as_ref();
                let mut runs = t.runs.iter().rev();
                if v.disk {
                    return Some((node(runs.find(|r| r.exists)?)?, None, v.path.clone()));
                }
                let n = node(runs.nth(v.sel).filter(|r| r.exists)?)?;
                if self.preview == PreviewMode::Disk {
                    return Some((n, None, v.path.clone()));
                }
                Some((node(runs.find(|r| r.exists)?)?, Some(n), v.path.clone()))
            }
            _ => None,
        }
    }

    /// [`App::preview_sides`] and the starts of both files, once read.
    fn preview_bytes(&self) -> Option<(PreviewKey, Arc<FileBytes>, Arc<FileBytes>)> {
        let (old, new, path) = self.preview_sides()?;
        let repo = |n: &Node| {
            let fp = fingerprint::content(n);
            Some((SideKey::Content(fp), self.files.get(&fp)?.clone()))
        };
        let (ok, ob) = repo(old)?;
        let (nk, nb) = match new {
            Some(n) => repo(n)?,
            None => (
                SideKey::Disk(path.clone()),
                self.disk_files.get(&path)?.clone()?,
            ),
        };
        Some(((ok, nk), ob, nb))
    }

    /// The preview's diff, if the worker made it from the bytes still held.
    pub fn preview_diff(&self) -> Option<&PreviewDiff> {
        let (key, old, new) = self.preview_bytes()?;
        let (k, o, n, d) = self.preview_diff.as_ref()?;
        (*k == key && Arc::ptr_eq(o, &old) && Arc::ptr_eq(n, &new)).then_some(d.as_ref())
    }

    /// Whether the preview's diff is on its way, its bytes all read.
    pub fn awaiting_preview_diff(&self) -> bool {
        self.preview_diff().is_none() && self.preview_bytes().is_some()
    }

    fn want_preview_diff(&mut self) {
        if self.preview_diff().is_some() {
            return;
        }
        if let Some((key, old, new)) = self.preview_bytes() {
            self.request(
                Pending::PreviewDiff(key.clone()),
                Request::PreviewDiff { key, old, new },
            );
        }
    }

    /// Lines added and removed from `node` to the file on disk, once both
    /// are read.
    fn want_disk_stat(&mut self, node: &Node, path: &Path) {
        let fp = fingerprint::content(node);
        let key = (fp, path.to_path_buf());
        if self.disk_stats.contains_key(&key) {
            return;
        }
        let (Some(ours), Some(disk)) = (self.files.get(&fp), self.disk_files.get(path)) else {
            return;
        };
        let (ours, disk) = (ours.clone(), disk.clone());
        self.request(
            Pending::DiskStat(fp, path.to_path_buf()),
            Request::DiskStat { key, ours, disk },
        );
    }

    /// The two sides of a diff and their labels, once their nodes are known.
    pub fn diff_sides(&self, d: &DiffView) -> Option<(DiffKey, Side, Side, String, String)> {
        let t = self.tracks.get(&d.path).filter(|t| t.loaded())?;
        let runs: Vec<Run> = t.runs.iter().rev().copied().collect();
        let r0 = runs.get(d.run)?;
        let node = |r: &Run| -> Option<Node> { self.nodes.get(&(d.path.clone(), r.from))?.clone() };
        let label = |r: &Run| fmt::time(t.set[r.from].time, &self.tz, self.clock());
        let repo_side = |n: Node| (SideKey::Content(fingerprint::content(&n)), Side::Repo(n));
        // On the disk version it's the newest version → the file on disk,
        // whatever the mode.
        let to_disk = d.disk || d.mode == DiffMode::Disk;
        let disk_side = || {
            (
                SideKey::Disk(d.path.clone()),
                Side::Disk(d.path.clone()),
                "on disk".to_string(),
            )
        };
        let ((ok, os, ol), (nk, ns, nl)) = match d.mode {
            DiffMode::Base => {
                // The version that was there at the base, if it was there.
                let at = self.base.and_then(|b| t.index_of(b));
                let old = match at.and_then(|b| runs.iter().find(|r| r.contains(b) && r.exists)) {
                    Some(r) => {
                        let (k, s) = repo_side(node(r)?);
                        (
                            k,
                            s,
                            format!(
                                "base {}",
                                fmt::time(t.set[at?].time, &self.tz, self.clock())
                            ),
                        )
                    }
                    None => (SideKey::Nothing, Side::Nothing, "(nothing)".to_string()),
                };
                let new = if d.disk {
                    disk_side()
                } else {
                    let (k, s) = repo_side(node(r0)?);
                    (k, s, label(r0))
                };
                (old, new)
            }
            _ if to_disk => {
                let (k, s) = repo_side(node(r0)?);
                ((k, s, label(r0)), disk_side())
            }
            _ => {
                let older = runs[d.run + 1..].iter().find(|r| r.exists);
                let old = match older {
                    Some(r) => {
                        let (k, s) = repo_side(node(r)?);
                        (k, s, label(r))
                    }
                    None => (SideKey::Nothing, Side::Nothing, "(nothing)".to_string()),
                };
                let (k, s) = repo_side(node(r0)?);
                (old, (k, s, label(r0)))
            }
        };
        let limit = if d.force {
            FORCED_LIMIT
        } else {
            self.diff_limit
        };
        let key = DiffKey {
            old: ok,
            new: nk,
            limit,
        };
        Some((key, os, ns, ol, nl))
    }

    /// The mode, owner and group changes between a diff's two sides. The
    /// disk side has only its mode, once read.
    pub fn diff_meta(&self, old: &Side, new: &Side) -> Vec<String> {
        match (old, new) {
            (Side::Repo(a), Side::Repo(b)) => diff::meta(a, b),
            (Side::Repo(a), Side::Disk(p)) => {
                let mode = self.disk_files.get(p).and_then(|b| b.as_ref()?.mode);
                diff::meta(
                    a,
                    &Node {
                        mode,
                        uid: None,
                        gid: None,
                        ..a.clone()
                    },
                )
            }
            _ => Vec::new(),
        }
    }

    fn ensure_diff(&mut self, d: &DiffView) {
        let path = d.path.clone();
        self.want_track(&path, false);
        let Some(t) = self.tracks.get(&path).filter(|t| t.loaded()) else {
            return;
        };
        let runs: Vec<Run> = t.runs.iter().rev().copied().collect();
        let mut wanted = Vec::new();
        if let Some(r0) = runs.get(d.run) {
            wanted.push(r0.from);
        }
        if let Some(r) = runs
            .get(d.run + 1..)
            .and_then(|r| r.iter().find(|r| r.exists))
        {
            wanted.push(r.from);
        }
        if d.mode == DiffMode::Base
            && let Some(b) = self.base.and_then(|b| t.index_of(b))
            && let Some(r) = runs.iter().find(|r| r.contains(b) && r.exists)
        {
            wanted.push(r.from);
        }
        for s in wanted {
            self.want_node(&path, s);
        }
        if d.disk || d.mode == DiffMode::Disk {
            self.want_disk(&path);
        }
        if let Some((key, old, new, _, _)) = self.diff_sides(d)
            && !self.diffs.contains_key(&key)
        {
            let (old, new) = (Box::new(old), Box::new(new));
            let epoch = self.disk_epoch;
            let req = Request::Diff {
                key: key.clone(),
                old,
                new,
                epoch,
            };
            self.request(Pending::Diff(key), req);
        }
    }

    /// Opens the full-screen diff at the version `run` (newest first) or
    /// the next older one that exists; with `disk`, the diff from there to
    /// the file on disk, as the `on disk` version.
    fn open_diff(
        &mut self,
        path: PathBuf,
        run: usize,
        mode: DiffMode,
        from_versions: bool,
        disk: bool,
    ) -> bool {
        let runs: Vec<Run> = self
            .tracks
            .get(&path)
            .map(|t| t.runs.iter().rev().copied().collect())
            .unwrap_or_default();
        let Some(k) = (run..runs.len()).find(|&k| runs[k].exists) else {
            self.message = Some("No saved version of this file to compare.".into());
            return false;
        };
        // Look at the file on disk afresh.
        let side = SideKey::Disk(path.clone());
        self.diffs
            .retain(|key, _| key.old != side && key.new != side);
        self.disk_epoch += 1;
        self.disk_files.remove(&path);
        self.disk_stats.retain(|(_, p), _| *p != path);
        self.view = View::Diff(DiffView {
            path,
            run: k,
            mode,
            disk,
            scroll: 0,
            force: false,
            from_versions,
        });
        self.moved_on();
        true
    }

    fn preview_key(&self) -> String {
        match &self.view {
            View::Find(_) => "find".into(),
            View::Folder => format!(
                "f|{}|{:?}|{:?}|{:?}",
                self.folder.display(),
                self.sel_name,
                self.snap,
                self.preview
            ),
            View::Versions(v) => format!(
                "v|{}|{}|{}|{:?}",
                v.path.display(),
                v.sel,
                v.disk,
                self.preview
            ),
            View::Diff(d) => format!("d|{}|{}|{}|{:?}", d.path.display(), d.run, d.disk, d.mode),
        }
    }

    /// The view moved: older on-screen requests may be skipped by the
    /// worker, so forget them and ask again for what's needed now.
    fn moved_on(&mut self) {
        self.bumped = true;
        let folder = self.folder.clone();
        self.pending.retain(|p| p.kept(&folder));
        // Item tracks that were skipped are asked for again.
        self.tracks.retain(|p, t| t.loaded() || *p == folder);
        self.stop_walks();
        self.ensure();
    }

    /// Answers from the walk counting this listing now.
    fn is_walk(&self, base: Option<SnapshotId>, folder: &Path, walk: &Cancel) -> bool {
        self.walks
            .get(&(base, folder.to_path_buf()))
            .is_some_and(|w| w.same(walk))
    }

    /// Stops counting in folders no longer on screen. A listing left
    /// half-counted is forgotten, so it's read again when next shown.
    fn stop_walks(&mut self) {
        let selected = self.selected_path();
        let (on_disk, base, folder) = (self.on_disk(), self.base, &self.folder);
        let (listings, pending) = (&mut self.listings, &mut self.pending);
        self.walks.retain(|(b, p), cancel| {
            let keep = on_disk && *b == base && (p == folder || selected.as_ref() == Some(p));
            if !keep {
                cancel.cancel();
                // Its `on disk` counts won't come now.
                if b.is_none() {
                    pending.remove(&Pending::Live(p.clone()));
                }
                let key = (Version::Disk, *b, p.clone());
                if let Some(Some(entries)) = listings.get(&key)
                    && entries
                        .iter()
                        .any(|e| matches!(e.delta, Delta::Counting { .. }))
                {
                    listings.remove(&key);
                }
            }
            keep
        });
    }

    pub fn apply(&mut self, r: Response) {
        match r {
            Response::Progress { path, done, total } => {
                if let Some(t) = self.tracks.get_mut(&path) {
                    t.progress = Some((done, total));
                }
            }
            Response::ChangePoints {
                path,
                refs,
                points,
                runs,
            } => {
                self.pending.remove(&Pending::Track(path.clone()));
                let Some(t) = self.tracks.get_mut(&path) else {
                    return;
                };
                t.refs = Some(refs.clone());
                t.points = points;
                t.runs = runs;
                t.progress = None;
                // Start at the newest snapshot that changed the folder,
                // or at `--at`.
                if path == self.folder && !self.moved {
                    if let Some(at) = self.start_at.take() {
                        self.run_command(&at);
                    } else {
                        let t = &self.tracks[&path];
                        if let Some(&v) = t.versions().last() {
                            let id = t.set[v].id;
                            self.go_snapshot_id(id);
                            self.moved = false;
                        }
                    }
                }
                self.ensure();
            }
            Response::PointCounts { path, counts } => {
                if let Some(t) = self.tracks.get_mut(&path) {
                    t.counts.extend(counts);
                }
            }
            Response::Listing {
                at,
                base,
                folder,
                entries,
            } => {
                self.pending
                    .remove(&Pending::Listing(at, base, folder.clone()));
                self.listings.insert((at, base, folder), entries);
                self.restore_selection();
                self.ensure();
            }
            Response::DiskListing {
                base,
                folder,
                entries,
                walk,
            } => {
                if !self.is_walk(base, &folder, &walk) {
                    return;
                }
                // The folder's counts are still on the way (`want_live`).
                if base.is_none() && !self.live.contains_key(&folder) {
                    self.pending.insert(Pending::Live(folder.clone()));
                }
                self.apply(Response::Listing {
                    at: Version::Disk,
                    base,
                    folder,
                    entries,
                });
            }
            Response::DiskCounts {
                base,
                folder,
                walk,
                counts,
                counting,
            } => {
                if !self.is_walk(base, &folder, &walk) {
                    return;
                }
                let anchor = self.visual_anchor();
                let shown = base == self.base && folder == self.folder;
                let key = (Version::Disk, base, folder);
                let Some(Some(entries)) = self.listings.get_mut(&key) else {
                    return;
                };
                let counts: HashMap<_, _> = counts.into_iter().collect();
                let counting: HashMap<_, _> = counting.into_iter().collect();
                for e in Arc::make_mut(entries).iter_mut() {
                    let Delta::Counting { new, seen } = &mut e.delta else {
                        continue;
                    };
                    if let Some(&c) = counts.get(&e.node.name) {
                        e.delta = if *new {
                            Delta::New(c)
                        } else {
                            Delta::Counts(c)
                        };
                    } else if let Some(&n) = counting.get(&e.node.name) {
                        *seen = n;
                    }
                }
                if shown {
                    // `zc` hides folders found unchanged.
                    self.keep_rows(anchor);
                    self.select(self.sel);
                }
                self.ensure();
            }
            Response::DiskFailed { base, folder, walk } => {
                if !self.is_walk(base, &folder, &walk) {
                    return;
                }
                // Read again on the next move, as when the listing fails.
                self.walks.remove(&(base, folder.clone()));
                self.listings.remove(&(Version::Disk, base, folder.clone()));
                self.pending.remove(&Pending::Live(folder.clone()));
                self.pending
                    .insert(Pending::Listing(Version::Disk, base, folder));
            }
            Response::DeletedEarlier {
                at,
                folder,
                entries,
            } => {
                self.pending.remove(&Pending::Deleted(at, folder.clone()));
                self.deleted.insert((at, folder), entries);
                self.restore_selection();
            }
            Response::Live { path, counts } => {
                self.pending.remove(&Pending::Live(path.clone()));
                self.live.insert(path, counts);
            }
            Response::File { key, bytes } => {
                self.pending.remove(&Pending::File(key));
                self.files.insert(key, bytes);
                self.ensure();
            }
            Response::DiskFile { path, bytes } => {
                self.pending.remove(&Pending::Disk(path.clone()));
                self.disk_stats.retain(|(_, p), _| *p != path);
                self.disk_files.insert(path, bytes);
                self.ensure();
            }
            Response::PreviewDiff {
                key,
                old,
                new,
                diff,
            } => {
                self.pending.remove(&Pending::PreviewDiff(key.clone()));
                // Made from what the preview still shows; else ask again.
                let fresh = self.preview_bytes().is_some_and(|(k, o, n)| {
                    k == key && Arc::ptr_eq(&o, &old) && Arc::ptr_eq(&n, &new)
                });
                if fresh {
                    self.preview_diff = Some((key, old, new, diff));
                } else {
                    self.ensure();
                }
            }
            Response::DiskStat { key, disk, stat } => {
                let (fp, path) = key.clone();
                self.pending.remove(&Pending::DiskStat(fp, path.clone()));
                // Against the file on disk as it's still known; else ask again.
                let same = match (self.disk_files.get(&path), &disk) {
                    (Some(Some(a)), Some(b)) => Arc::ptr_eq(a, b),
                    (Some(None), None) => true,
                    _ => false,
                };
                if same {
                    self.disk_stats.insert(key, stat);
                } else {
                    self.ensure();
                }
            }
            Response::Plan { targets, plan } => {
                if let Some((t, p)) = &mut self.plan
                    && *t == targets
                {
                    *p = Some(plan);
                }
            }
            Response::Size { tree, size } => {
                self.pending.remove(&Pending::Size(tree));
                self.tree_sizes.insert(tree, size);
            }
            Response::Added {
                at,
                base,
                folder,
                bytes,
            } => {
                self.pending
                    .remove(&Pending::Added(at, base, folder.clone()));
                self.added.insert((at, base, folder), bytes);
            }
            Response::Nodes { path, nodes } => {
                for (i, n) in nodes {
                    self.pending.remove(&Pending::Node(path.clone(), i));
                    self.nodes.insert((path.clone(), i), n);
                }
                self.ensure();
            }
            Response::Diff { key, diff, epoch } => {
                self.pending.remove(&Pending::Diff(key.clone()));
                let disk = |k: &SideKey| matches!(k, SideKey::Disk(_));
                if epoch != self.disk_epoch && (disk(&key.old) || disk(&key.new)) {
                    // The disk was forgotten since: ask again.
                    self.ensure();
                } else {
                    self.diffs.insert(key, diff);
                }
            }
            Response::RestoreProgress(p) => {
                if let Some(r) = &mut self.restoring {
                    r.progress = Some(p);
                }
            }
            Response::RestoreFailed(e) => {
                self.restore_ended();
                self.message = Some(e);
                self.disk_changed();
            }
            Response::Restored {
                how,
                done,
                stopped: true,
                left,
            } => {
                let items = self.restore_ended().map_or(done.len(), |r| r.items);
                let mut msg = match (&how, done.len()) {
                    (How::Overwrite, _) => "Stopped · nothing was overwritten".to_string(),
                    (_, 0) => "Stopped · nothing was restored".to_string(),
                    (_, n) => format!("Stopped · restored {n} of {items}"),
                };
                if !left.is_empty() {
                    msg.push('.');
                    msg.push_str(&copies_left(&left, self.home.as_deref()));
                }
                self.message = Some(msg);
                self.disk_changed();
            }
            Response::Restored { how, done, .. } => {
                self.restore_ended();
                let home = self.home.clone();
                let show = |p: &Path| fmt::path(p, home.as_deref());
                let base = |p: &Path| {
                    p.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                };
                self.message = Some(match (&how, done.as_slice()) {
                    (How::Overwrite, [d]) => {
                        format!(
                            "Overwrote {}. :undo puts the old version back.",
                            base(&d.target)
                        )
                    }
                    (How::Overwrite, ds) => {
                        format!(
                            "Overwrote {} items. :undo puts the old versions back.",
                            ds.len()
                        )
                    }
                    (How::NextTo, [d]) if d.dest == d.target => {
                        format!("Restored {} to {}", base(&d.target), show(&d.target))
                    }
                    (How::NextTo, [d]) => format!("Restored as {}", base(&d.dest)),
                    (How::NextTo, ds) => {
                        format!("Restored {} items next to the originals", ds.len())
                    }
                    (How::RestoreDir | How::Into(_), [d]) => {
                        format!("Restored to {}", show(&d.dest))
                    }
                    (How::RestoreDir | How::Into(_), ds) => format!(
                        "Restored {} items to {}",
                        ds.len(),
                        show(ds[0].dest.parent().unwrap_or(&ds[0].dest))
                    ),
                    (How::Tar, ds) => {
                        let names: Vec<String> = ds.iter().map(|d| base(&d.dest)).collect();
                        format!("Wrote {}", names.join(", "))
                    }
                });
                self.disk_changed();
            }
            Response::Undone(undone) => {
                let mut msg = match undone.back.as_slice() {
                    [] => "Nothing was left to put back.".to_string(),
                    [p] => format!(
                        "Put back {}.",
                        p.file_name()
                            .map(|n| n.to_string_lossy())
                            .unwrap_or_default()
                    ),
                    ps => format!("Put back {} items.", ps.len()),
                };
                msg.push_str(&copies_left(&undone.left, self.home.as_deref()));
                self.message = Some(msg);
                self.disk_changed();
            }
            Response::Exists(found) => {
                self.exists.extend(found);
                // The dialog's default depends on it.
                if let Some(d) = &mut self.dialog
                    && self.exists.get(&d.target.path) == Some(&false)
                    && d.sel == 1
                {
                    d.sel = 0;
                }
            }
            Response::Pager { name, bytes } => self.effects.push(Effect::Pager { name, bytes }),
            Response::Snapshots { snaps, quiet } => {
                let ids = |v: &[SnapshotInfo]| v.iter().map(|s| s.id).collect::<HashSet<_>>();
                if quiet && ids(&snaps) == ids(&self.everything) {
                    return;
                }
                let before = self.all.len();
                self.everything = snaps;
                let f = self.filter.clone();
                self.apply_filter(f);
                let n = self.all.len();
                self.message = Some(match n.cmp(&before) {
                    Ordering::Greater => format!("{} new snapshots.", n - before),
                    Ordering::Less => format!("{} snapshots were removed.", before - n),
                    Ordering::Equal => "No new snapshots.".into(),
                });
            }
            Response::Found {
                query,
                results,
                progress,
            } => {
                if let View::Find(f) = &mut self.view
                    && f.query == query
                {
                    f.results = results;
                    f.progress = progress;
                }
            }
            Response::Error(e) => self.message = Some(e),
        }
    }

    /// Selects an entry by name once the listing is there (`--select`).
    pub fn select_name(&mut self, name: OsString) {
        self.sel_name = Some(name);
        self.restore_selection();
        self.ensure();
    }

    /// Keeps the same name selected when the listing changes.
    /// The name the visual anchor is on, to find it again when the rows
    /// change.
    fn visual_anchor(&self) -> Option<OsString> {
        let k = self.visual?;
        let row = *self.rows().get(k)?;
        self.entry(row).map(|e| e.node.name.clone())
    }

    /// After a toggle that hides or shows rows: keep the selection and the
    /// visual anchor on their entries. Visual mode ends if its anchor is
    /// hidden.
    fn rows_changed(&mut self, anchor: Option<OsString>) {
        self.keep_rows(anchor);
        self.moved_on();
    }

    fn keep_rows(&mut self, anchor: Option<OsString>) {
        self.restore_selection();
        if self.visual.is_some() {
            let rows = self.rows();
            self.visual = anchor.and_then(|name| {
                rows.iter()
                    .position(|r| self.entry(*r).is_some_and(|e| e.node.name == name))
            });
        }
    }

    fn restore_selection(&mut self) {
        // Keep the place until the listing is there.
        if !matches!(self.listing(), Some(Some(_))) {
            return;
        }
        let rows = self.rows();
        if let Some(name) = &self.sel_name
            && let Some(i) = rows
                .iter()
                .position(|r| self.entry(*r).is_some_and(|e| &e.node.name == name))
        {
            self.sel = i;
            return;
        }
        self.sel = self.sel.min(rows.len().saturating_sub(1));
    }

    fn select(&mut self, i: usize) {
        let rows = self.rows();
        let before = self.sel_name.clone();
        self.sel = i.min(rows.len().saturating_sub(1));
        self.sel_name = rows
            .get(self.sel)
            .and_then(|r| self.entry(*r))
            .map(|e| e.node.name.clone());
        if self.sel_name != before {
            self.moved_on();
        }
    }

    fn go_snapshot_id(&mut self, id: SnapshotId) {
        if Version::Snapshot(id) != self.snap {
            self.snap = Version::Snapshot(id);
            self.moved = true;
            self.restore_selection();
            self.moved_on();
        }
    }

    fn go_index(&mut self, i: usize) {
        let set = self.set();
        if let Some(s) = set.get(i) {
            self.go_snapshot_id(s.id);
        }
    }

    fn go_folder(&mut self, folder: PathBuf, select: Option<OsString>) {
        let time = self.set().get(self.idx()).map(|s| s.time);
        self.folder = folder;
        if self.on_disk() {
            self.forget_disk_folder();
        }
        let set = self.set_for(&self.folder);
        // Same snapshot if the new folder's set has it, else the last one
        // before. On disk, stay on disk.
        if let Version::Snapshot(id) = self.snap
            && !set.iter().any(|s| s.id == id)
            && let Some(t) = time
            && let Some(s) = set.iter().rev().find(|s| s.time <= t).or(set.first())
        {
            self.snap = Version::Snapshot(s.id);
        }
        self.sel_name = select;
        self.sel = usize::from(self.folder != self.root);
        self.marks.clear();
        self.visual = None;
        self.name_filter.clear();
        self.restore_selection();
        self.moved_on();
    }

    fn display(&self, p: &Path) -> String {
        fmt::path(p, self.home.as_deref())
    }

    fn time(&self, i: usize) -> String {
        fmt::time(self.set()[i].time, &self.tz, self.clock())
    }

    /// Whether the snapshots shown are another machine's.
    pub fn foreign(&self) -> bool {
        !self.filter.hosts.is_empty() && self.filter.hosts.iter().any(|h| !self.mine.contains(h))
    }

    /// Why the `on disk` version can't be shown, if it can't: for another
    /// machine's snapshots it would be this machine's files.
    fn disk_refusal(&self) -> Option<String> {
        self.foreign().then(|| {
            format!(
                "on disk is this machine. The snapshots are {}'s.",
                self.filter.hosts.join(", ")
            )
        })
    }

    /// Steps onto the `on disk` version, reading the folder from disk afresh.
    fn go_disk(&mut self) -> bool {
        if let Some(why) = self.disk_refusal() {
            self.message = Some(why);
            return false;
        }
        if !self.on_disk() {
            self.snap = Version::Disk;
            self.moved = true;
        }
        let folder = self.folder.clone();
        self.forget_disk(Some(&folder));
        self.restore_selection();
        self.moved_on();
        true
    }

    /// Forgets the current folder's own disk listing and counts, so they're
    /// read again on entering it on the disk version; what's known about
    /// its subfolders and files is kept.
    /// Entering a folder on disk reads it again: its listing and live
    /// counts, and what was read of the files in it, so the preview and
    /// diffs agree with the rows.
    fn forget_disk_folder(&mut self) {
        let f = self.folder.clone();
        self.listings
            .retain(|(v, _, p), _| *v != Version::Disk || *p != f);
        self.deleted.remove(&(Version::Disk, f.clone()));
        self.live.remove(&f);
        let inside = |p: &Path| p.parent() == Some(f.as_path());
        self.disk_files.retain(|p, _| !inside(p));
        self.disk_stats.retain(|(_, p), _| !inside(p));
        self.exists.retain(|p, _| !inside(p));
        let disk_side = |k: &SideKey| matches!(k, SideKey::Disk(p) if inside(p));
        self.diffs
            .retain(|k, _| !disk_side(&k.old) && !disk_side(&k.new));
        self.disk_epoch += 1;
        self.pending.retain(|p| match p {
            Pending::Live(q)
            | Pending::Listing(Version::Disk, _, q)
            | Pending::Deleted(Version::Disk, q) => *q != f,
            Pending::Disk(q) => !inside(q),
            _ => true,
        });
    }

    /// Forgets what was read from disk under a path (everything for
    /// `None`), so it's read again: on stepping onto `on disk`, and after
    /// a restore or undo.
    pub(crate) fn forget_disk(&mut self, under: Option<&Path>) {
        let within = |p: &Path| under.is_none_or(|u| p.starts_with(u));
        self.listings
            .retain(|(v, _, p), _| *v != Version::Disk || !within(p));
        self.deleted
            .retain(|(v, p), _| *v != Version::Disk || !within(p));
        self.live.retain(|p, _| !within(p));
        self.disk_files.retain(|p, _| !within(p));
        self.disk_stats.retain(|(_, p), _| !within(p));
        self.exists.retain(|p, _| !within(p));
        let disk_side = |k: &SideKey| matches!(k, SideKey::Disk(p) if within(p));
        self.diffs
            .retain(|k, _| !disk_side(&k.old) && !disk_side(&k.new));
        self.disk_epoch += 1;
        self.pending.retain(|p| match p {
            Pending::Live(q)
            | Pending::Disk(q)
            | Pending::Listing(Version::Disk, _, q)
            | Pending::Deleted(Version::Disk, q) => !within(q),
            _ => true,
        });
    }

    fn not_there(&self) -> String {
        format!(
            "{}/ did not exist then. Go up a folder and try again.",
            self.display(&self.folder)
        )
    }

    /// Does an action. Returns false if it stopped at a boundary (with a message).
    pub fn act(&mut self, a: Action) -> bool {
        match a {
            Action::Leave if self.view != View::Folder => return self.act(Action::Back),
            Action::Quit | Action::Leave => {
                self.to_picker = a == Action::Leave && self.from_picker;
                if self.restoring.is_some() {
                    self.confirm = Some(Confirm::QuitRestore);
                } else {
                    self.quit = true;
                }
                return true;
            }
            Action::Yank => return self.yank(),
            Action::Paste => return self.paste(false),
            Action::PasteOver => return self.paste(true),
            Action::RestoreDialog => return self.open_dialog(),
            Action::Pager => return self.pager(),
            Action::Info => return self.show_info(),
            Action::Copy(c) => return self.copy(c),
            Action::CommandLine => {
                self.start_input(InputKind::Command, "");
                return true;
            }
            Action::Find => {
                self.start_input(InputKind::Command, "find ");
                return true;
            }
            Action::DialogOption(k) => {
                if let Some(d) = &mut self.dialog {
                    if d.sel == k {
                        self.dialog_enter();
                    } else {
                        d.sel = k;
                        d.confirm = false;
                    }
                }
                return true;
            }
            Action::DialogRestore => {
                self.dialog_enter();
                return true;
            }
            Action::DialogCancel => {
                self.dialog = None;
                return true;
            }
            Action::ConfirmYes => {
                match self.confirm.take() {
                    Some(Confirm::Overwrite { targets, .. }) => {
                        if !self.restore_busy() {
                            self.start_restore(targets, How::Overwrite);
                        }
                    }
                    Some(Confirm::StopRestore) => self.stop_restore(false),
                    Some(Confirm::QuitRestore) => self.stop_restore(true),
                    None => {}
                }
                return true;
            }
            Action::ConfirmNo => {
                self.confirm = None;
                return true;
            }
            _ => {}
        }
        match self.view.clone() {
            View::Versions(v) => return self.act_versions(v, a),
            View::Diff(d) => return self.act_diff(d, a),
            View::Find(f) => return self.act_find(f, a),
            View::Folder => {}
        }
        let rows = self.rows().len();
        let i = self.idx();
        let set = self.set();
        let state = self.state();
        let loaded = state.is_some_and(|s| s.loaded());
        let versions = state.map(|s| s.versions()).unwrap_or_default();
        let fail = |app: &mut App, msg: String| {
            app.message = Some(msg);
            false
        };
        match a {
            Action::Down(n) => self.select(self.sel + n),
            Action::Up(n) => self.select(self.sel.saturating_sub(n)),
            Action::Top => self.select(0),
            Action::Bottom => self.select(rows.saturating_sub(1)),
            Action::HalfDown => self.select(self.sel + (self.page / 2).max(1)),
            Action::HalfUp => self.select(self.sel.saturating_sub((self.page / 2).max(1))),
            Action::Parent => {
                if self.folder == self.root {
                    return fail(self, "Already at the top of the backup.".into());
                }
                let from = self.folder.file_name().map(|n| n.to_os_string());
                let parent = self.folder.parent().unwrap_or(&self.root).to_path_buf();
                self.go_folder(parent, from);
            }
            Action::Root => {
                if self.folder != self.root {
                    self.go_folder(self.root.clone(), None);
                }
            }
            Action::Open => match self.rows().get(self.sel).copied() {
                Some(Row::Up) => return self.act(Action::Parent),
                Some(row) => {
                    let Some(e) = self.entry(row).cloned() else {
                        return true;
                    };
                    let path = self.folder.join(&e.node.name);
                    if e.is_dir() {
                        if e.is_gone() {
                            let last = self.entry_snapshot(&e);
                            self.go_index(last);
                            let name = e.node.name.to_string_lossy();
                            self.message = Some(format!(
                                "Jumped to {}, the last snapshot that has {name}/",
                                self.time(last)
                            ));
                        }
                        self.go_folder(path, None);
                    } else if self.on_disk() && !e.is_gone() {
                        self.want_track(&path, false);
                        self.view = View::Versions(VersionsView {
                            path,
                            sel: 0,
                            disk: true,
                        });
                        self.moved_on();
                    } else {
                        let s = self.entry_snapshot(&e);
                        let id = self.set()[s].id;
                        self.want_track(&path, false);
                        let sel = self
                            .tracks
                            .get(&path)
                            .filter(|t| t.loaded())
                            .and_then(|t| {
                                let k = run_at(&t.runs, t.index_of(id)?)?.0;
                                Some(t.runs.len() - 1 - k)
                            })
                            .unwrap_or(0);
                        self.view = View::Versions(VersionsView {
                            path,
                            sel,
                            disk: false,
                        });
                        self.moved_on();
                    }
                }
                None => {}
            },
            Action::ClickRow(r) => {
                if r == self.sel {
                    return self.act(Action::Open);
                }
                self.select(r);
            }
            Action::ClickVersion(_) | Action::Back => {}
            Action::OlderChange => {
                if !loaded {
                    return true;
                }
                match versions.iter().rev().find(|&&v| v < i) {
                    Some(&v) => self.go_index(v),
                    None => {
                        return fail(self, "This is the oldest version of this folder.".into());
                    }
                }
            }
            Action::NewerChange => {
                if !loaded {
                    return true;
                }
                match versions.iter().find(|&&v| v > i) {
                    Some(&v) => self.go_index(v),
                    None if i + 1 < set.len()
                        && self.state().is_some_and(|s| s.exists(set.len() - 1)) =>
                    {
                        self.go_index(set.len() - 1)
                    }
                    None if !self.on_disk() => return self.go_disk(),
                    None => return fail(self, "This is the version on disk.".into()),
                }
            }
            Action::OlderSnapshot => {
                // From disk, the version before is the newest snapshot that
                // has the folder; from a snapshot, one step.
                let target = match self.state() {
                    Some(s) if self.on_disk() => (0..i).rev().find(|&j| s.exists(j)),
                    Some(s) if i > 0 && s.exists(i - 1) => Some(i - 1),
                    _ => None,
                };
                match target {
                    Some(j) => self.go_index(j),
                    None => return fail(self, "No older snapshot of this folder.".into()),
                }
            }
            Action::NewerSnapshot => {
                if self.on_disk() {
                    return fail(self, "This is the version on disk.".into());
                }
                if i + 1 >= set.len() {
                    return self.go_disk();
                }
                if !self.state().is_some_and(|s| s.exists(i + 1)) {
                    let msg = self.not_there();
                    return fail(self, msg);
                }
                self.go_index(i + 1);
            }
            Action::OldestChange => {
                if let Some(&v) = versions.first() {
                    self.go_index(v);
                }
            }
            Action::NewestChange => {
                if let Some(&v) = versions.last() {
                    self.go_index(v);
                }
            }
            Action::OlderItemChange | Action::NewerItemChange => {
                // By name: mid-count, the next listing may not be loaded yet.
                let Some(n) = self
                    .selected()
                    .map(|e| e.node.name.clone())
                    .or(self.sel_name.clone())
                else {
                    return fail(self, "Select a file or folder first.".into());
                };
                let path = self.folder.join(&n);
                let mut name = n.to_string_lossy().into_owned();
                if self
                    .tracks
                    .get(&path)
                    .and_then(|t| t.refs.as_ref())
                    .is_some_and(|r| r.iter().any(|r| matches!(r, NodeRef::Dir(_))))
                {
                    name.push('/');
                }
                let Some(t) = self.tracks.get(&path).filter(|t| t.loaded()) else {
                    return true;
                };
                let older = a == Action::OlderItemChange;
                let folder = self.state();
                // Snapshots of the folder's set where the item changed.
                let changed = |j: usize| {
                    t.index_of(set[j].id).is_some_and(|k| t.is_change(k))
                        && folder.is_some_and(|f| f.exists(j))
                };
                let target = if older {
                    (0..i).rev().find(|&j| changed(j))
                } else {
                    (i + 1..set.len()).find(|&j| changed(j))
                };
                match target {
                    Some(j) => self.go_index(j),
                    None => {
                        let which = if older { "older" } else { "newer" };
                        return fail(self, format!("No {which} change to {name}."));
                    }
                }
            }
            Action::GoSnapshot(j) => {
                if self.state().is_some_and(|s| s.exists(j)) {
                    self.go_index(j);
                } else {
                    let msg = self.not_there();
                    return fail(self, msg);
                }
            }
            Action::GoDisk => return self.go_disk(),
            Action::GoFolder(p) => {
                if p != self.folder {
                    self.go_folder(p, None);
                }
            }
            Action::ToggleDeleted => {
                let anchor = self.visual_anchor();
                self.ghosts = !self.ghosts;
                self.rows_changed(anchor);
            }
            Action::HideNew => {
                if !self.on_disk() {
                    return fail(self, "Only for the files on disk.".into());
                }
                let anchor = self.visual_anchor();
                self.hide_new = !self.hide_new;
                self.rows_changed(anchor);
            }
            Action::ChangesOnly => {
                let anchor = self.visual_anchor();
                self.changes_only = !self.changes_only;
                self.rows_changed(anchor);
            }
            Action::Sizes => {
                self.sizes = !self.sizes;
                if self.sizes && self.on_disk() {
                    self.message = Some("Folder sizes show on snapshots, not on disk.".into());
                }
                self.ensure();
            }
            Action::Diff => {
                let Some(e) = self.selected().cloned().filter(|e| !e.is_dir()) else {
                    return fail(self, "Select a file to diff.".into());
                };
                let path = self.folder.join(&e.node.name);
                self.want_track(&path, false);
                let Some(t) = self.tracks.get(&path).filter(|t| t.loaded()) else {
                    return true;
                };
                let base = self.base.map(|_| DiffMode::Base);
                if self.on_disk() && !e.is_gone() {
                    let mode = base.unwrap_or(DiffMode::Previous);
                    return self.open_diff(path, 0, mode, false, true);
                }
                let Some(id) = self.set().get(self.entry_snapshot(&e)).map(|s| s.id) else {
                    return true;
                };
                let run = t
                    .index_of(id)
                    .and_then(|s| run_at(&t.runs, s))
                    .map_or(0, |(k, _)| t.runs.len() - 1 - k);
                let mode = base.unwrap_or(DiffMode::Disk);
                return self.open_diff(path, run, mode, false, false);
            }
            Action::Base => {
                let Version::Snapshot(id) = self.snap else {
                    return fail(
                        self,
                        "Pin a snapshot as the base, not the files on disk.".into(),
                    );
                };
                self.base = (self.base != Some(id)).then_some(id);
                self.message = Some(match self.base {
                    Some(_) => format!(
                        "Comparing with {}. Press b on it again to stop.",
                        self.time(i)
                    ),
                    None => "Comparing with the snapshot before again.".into(),
                });
                self.ensure();
            }
            Action::DiffPrevious | Action::NextHunk | Action::PrevHunk => {}
            Action::ToggleMark => self.toggle_mark(),
            Action::Visual => self.toggle_visual(),
            Action::Escape => {
                if self.visual.take().is_some() {
                } else if !self.marks.is_empty() {
                    self.marks.clear();
                } else if self.search.is_empty()
                    && self.name_filter.is_empty()
                    && self.restoring.as_ref().is_some_and(|r| !r.stopping)
                {
                    self.confirm = Some(Confirm::StopRestore);
                } else {
                    self.search.clear();
                    self.name_filter.clear();
                    self.restore_selection();
                }
            }
            Action::Search => self.start_input(InputKind::Search, ""),
            Action::FilterInput => {
                let f = self.name_filter.clone();
                self.start_input(InputKind::Filter, &f);
            }
            Action::NextMatch => return self.search_step(true),
            Action::PrevMatch => return self.search_step(false),
            Action::ClickFound(_) => {}
            Action::Yank
            | Action::Paste
            | Action::PasteOver
            | Action::RestoreDialog
            | Action::Pager
            | Action::Copy(_)
            | Action::Info
            | Action::CommandLine
            | Action::DialogOption(_)
            | Action::DialogRestore
            | Action::DialogCancel
            | Action::ConfirmYes
            | Action::ConfirmNo
            | Action::Find
            | Action::Leave => unreachable!("handled above"),
            Action::TogglePreview => self.toggle_preview(),
            Action::Scroll(n) => self.scroll_by(n),
            Action::Help => self.help = true,
            Action::Prefix(c) => self.prefix = Some(c),
            Action::Quit => self.quit = true,
        }
        true
    }

    fn toggle_preview(&mut self) {
        self.preview = match self.preview {
            PreviewMode::Content => PreviewMode::Disk,
            PreviewMode::Disk => PreviewMode::Content,
        };
        self.moved_on();
    }

    fn scroll_by(&mut self, n: isize) {
        let s = self.scroll.unwrap_or(self.scroll_base.get()) as isize + n;
        self.scroll = Some(s.max(0) as usize);
    }

    fn act_versions(&mut self, v: VersionsView, a: Action) -> bool {
        let runs = self.tracks.get(&v.path).map_or(0, |t| t.runs.len());
        let fail = |app: &mut App, msg: &str| {
            app.message = Some(msg.into());
            false
        };
        let (mut sel, mut disk) = (v.sel, v.disk);
        // Up from the newest version is the `on disk` row, if it can be shown.
        let refusal = self.disk_refusal();
        let up = |app: &mut App, disk: &mut bool| -> bool {
            match &refusal {
                Some(why) => fail(app, why),
                None => {
                    *disk = true;
                    true
                }
            }
        };
        // Down from `on disk` is the newest version, if there is one.
        let only_disk = "Not in any backup.";
        match a {
            Action::Down(n) => {
                if disk && runs == 0 {
                    return fail(self, only_disk);
                } else if disk {
                    disk = false;
                } else if sel + 1 >= runs {
                    return fail(self, "This is the oldest version.");
                } else {
                    sel = (sel + n).min(runs - 1);
                }
            }
            Action::OlderChange | Action::OlderItemChange => {
                if disk && runs == 0 {
                    return fail(self, only_disk);
                } else if disk {
                    disk = false;
                } else if sel + 1 >= runs {
                    return fail(self, "This is the oldest version.");
                } else {
                    sel += 1;
                }
            }
            Action::Up(n) => {
                if disk {
                    return fail(self, "This is the version on disk.");
                } else if sel == 0 {
                    if !up(self, &mut disk) {
                        return false;
                    }
                } else {
                    sel = sel.saturating_sub(n);
                }
            }
            Action::NewerChange | Action::NewerItemChange => {
                if disk {
                    return fail(self, "This is the version on disk.");
                } else if sel == 0 {
                    if !up(self, &mut disk) {
                        return false;
                    }
                } else {
                    sel -= 1;
                }
            }
            Action::Top => {
                // The top row is `on disk`; where it can't be shown, the
                // newest version.
                sel = 0;
                if refusal.is_none() {
                    disk = true;
                } else if v.sel == 0 && !up(self, &mut disk) {
                    return false;
                }
            }
            Action::Bottom | Action::HalfDown if runs == 0 => return fail(self, only_disk),
            Action::Bottom => {
                disk = false;
                sel = runs - 1;
            }
            Action::HalfDown => {
                disk = false;
                sel = (sel + 10).min(runs - 1);
            }
            Action::HalfUp => sel = sel.saturating_sub(10),
            Action::ClickVersion(_) if runs == 0 => return fail(self, only_disk),
            Action::ClickVersion(k) => {
                if k == sel && !disk {
                    return self.open_diff(v.path, sel, DiffMode::Disk, true, false);
                }
                disk = false;
                sel = k.min(runs - 1);
            }
            Action::GoDisk => {
                if disk {
                    return self.open_diff(v.path, 0, DiffMode::Previous, true, true);
                }
                if !up(self, &mut disk) {
                    return false;
                }
            }
            Action::Open | Action::Diff | Action::DiffPrevious if disk => {
                return self.open_diff(v.path, 0, DiffMode::Previous, true, true);
            }
            Action::Open | Action::Diff => {
                return self.open_diff(v.path, sel, DiffMode::Disk, true, false);
            }
            Action::DiffPrevious => {
                return self.open_diff(v.path, sel, DiffMode::Previous, true, false);
            }
            Action::Back | Action::Parent | Action::Escape => {
                self.view = View::Folder;
                self.moved_on();
                return true;
            }
            Action::TogglePreview => self.toggle_preview(),
            Action::Scroll(n) => self.scroll_by(n),
            Action::Help => self.help = true,
            Action::Prefix(c) => self.prefix = Some(c),
            _ => {}
        }
        if sel != v.sel || disk != v.disk {
            self.view = View::Versions(VersionsView { sel, disk, ..v });
            self.moved_on();
        }
        true
    }

    /// Lines in the diff being shown, and where its hunks start.
    fn diff_lines(&self, d: &DiffView) -> Option<(usize, Vec<usize>)> {
        let (key, ..) = self.diff_sides(d)?;
        match self.diffs.get(&key)?.as_ref() {
            FileDiff::Text { lines, .. } => Some((
                lines.len(),
                lines
                    .iter()
                    .enumerate()
                    .filter(|(_, l)| matches!(l, HunkLine::Header(_)))
                    .map(|(i, _)| i)
                    .collect(),
            )),
            _ => Some((0, Vec::new())),
        }
    }

    fn act_diff(&mut self, d: DiffView, a: Action) -> bool {
        let (len, headers) = self.diff_lines(&d).unwrap_or_default();
        let page = self.page.max(2);
        let max = len.saturating_sub(page);
        let runs: Vec<Run> = self
            .tracks
            .get(&d.path)
            .map(|t| t.runs.iter().rev().copied().collect())
            .unwrap_or_default();
        let fail = |app: &mut App, msg: &str| {
            app.message = Some(msg.into());
            false
        };
        let mut next = d.clone();
        match a {
            Action::Down(n) => next.scroll = (d.scroll + n).min(max),
            Action::Up(n) => next.scroll = d.scroll.saturating_sub(n),
            Action::HalfDown => next.scroll = (d.scroll + 15).min(max),
            Action::HalfUp => next.scroll = d.scroll.saturating_sub(15),
            Action::Top => next.scroll = 0,
            Action::Bottom => next.scroll = max,
            // A hunk that's already on screen below can't be scrolled to.
            Action::NextHunk => match headers.iter().find(|&&h| h > d.scroll && d.scroll < max) {
                Some(&h) => next.scroll = h.min(max),
                None => return fail(self, "No more changes below."),
            },
            Action::PrevHunk => match headers.iter().rev().find(|&&h| h < d.scroll) {
                Some(&h) => next.scroll = h,
                None => return fail(self, "No more changes above."),
            },
            Action::OlderChange | Action::OlderItemChange if d.disk => {
                next.disk = false;
                next.scroll = 0;
            }
            Action::OlderChange | Action::OlderItemChange => {
                match (d.run + 1..runs.len()).find(|&k| runs[k].exists) {
                    Some(k) => {
                        next.run = k;
                        next.scroll = 0;
                    }
                    None => return fail(self, "This is the oldest version."),
                }
            }
            Action::NewerChange | Action::NewerItemChange if d.disk => {
                return fail(self, "This is the version on disk.");
            }
            Action::NewerChange | Action::NewerItemChange => {
                match (0..d.run).rev().find(|&k| runs[k].exists) {
                    Some(k) => {
                        next.run = k;
                        next.scroll = 0;
                    }
                    None => match self.disk_refusal() {
                        Some(why) => return fail(self, &why),
                        None => {
                            next.disk = true;
                            next.scroll = 0;
                        }
                    },
                }
            }
            Action::Diff if d.disk => return fail(self, "Already the version on disk."),
            Action::Diff => {
                next.mode = DiffMode::Disk;
                next.scroll = 0;
            }
            Action::DiffPrevious if d.disk => {}
            Action::DiffPrevious => {
                next.mode = DiffMode::Previous;
                next.scroll = 0;
            }
            Action::Base if self.base.is_none() => {
                return fail(self, "No base: pin one with b in the folder view.");
            }
            Action::Base => {
                next.mode = DiffMode::Base;
                next.scroll = 0;
            }
            Action::Open => next.force = true,
            Action::Back | Action::Parent | Action::Escape => {
                self.view = if d.from_versions {
                    View::Versions(VersionsView {
                        path: d.path,
                        sel: d.run,
                        disk: d.disk,
                    })
                } else {
                    View::Folder
                };
                self.moved_on();
                return true;
            }
            Action::Help => self.help = true,
            Action::Prefix(c) => self.prefix = Some(c),
            _ => {}
        }
        if next != d {
            let reload = next.run != d.run
                || next.mode != d.mode
                || next.force != d.force
                || next.disk != d.disk;
            self.view = View::Diff(next);
            if reload {
                self.moved_on();
            }
        }
        true
    }

    /// Whether a row matches the search.
    pub fn matches(&self, row: Row) -> bool {
        !self.search.is_empty()
            && self
                .entry(row)
                .is_some_and(|e| fold(&e.node.name.to_string_lossy()).contains(&fold(&self.search)))
    }

    fn select_row(&mut self, k: usize) {
        self.select(k);
    }

    /// The first entry (below `..`).
    fn select_first(&mut self) {
        self.select(usize::from(self.folder != self.root));
    }

    /// `:host`, `:tag`: a new filter, unless it leaves this folder with no snapshots.
    fn set_filter(&mut self, f: Filter) {
        let mine: Vec<SnapshotInfo> = self
            .everything
            .iter()
            .filter(|s| f.matches(s))
            .cloned()
            .collect();
        if !mine.iter().any(|s| covers(s, &self.folder)) {
            self.message = Some(explain_empty(&self.everything, &f, &self.folder));
            return;
        }
        self.apply_filter(f);
        let hosts = if self.filter.hosts.is_empty() {
            "any host".to_string()
        } else {
            self.filter.hosts.join(", ")
        };
        let tag = self
            .filter
            .tag
            .as_ref()
            .map(|t| format!(", tag {t}"))
            .unwrap_or_default();
        self.message = Some(format!("Showing snapshots from {hosts}{tag}."));
    }

    /// Recomputes everything that depends on which snapshots are shown.
    fn apply_filter(&mut self, f: Filter) {
        let time = self.set().get(self.idx()).map(|s| s.time);
        self.filter = f;
        self.all = self
            .everything
            .iter()
            .filter(|s| self.filter.matches(s))
            .cloned()
            .collect();
        self.forget_history();
        // The disk is compared with the newest snapshot shown.
        self.forget_disk(None);
        let set = self.set_for(&self.folder);
        // Another host's snapshots have no version on disk here.
        if self.on_disk()
            && self.disk_refusal().is_some()
            && let Some(s) = set.last()
        {
            self.snap = Version::Snapshot(s.id);
        }
        if let Version::Snapshot(id) = self.snap
            && !set.iter().any(|s| s.id == id)
            && let Some(s) = time
                .and_then(|t| set.iter().rev().find(|s| s.time <= t))
                .or(set.last())
        {
            self.snap = Version::Snapshot(s.id);
        }
        self.moved_on();
    }

    /// Forgets what was computed over the snapshots, to compute it again.
    fn forget_history(&mut self) {
        self.tracks.clear();
        self.listings.clear();
        self.deleted.clear();
        self.live.clear();
        self.nodes.clear();
        self.pending.clear();
    }

    /// `:set strict` / `:set bytes` / `:set nostrict` / `:set nobytes`.
    fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
        if let Some(m) = &self.mode_switch {
            m.set(mode);
        }
        self.forget_history();
        self.moved_on();
        self.message = Some(
            match mode {
                Mode::Strict => "Counting every change restic stored (strict).",
                Mode::Bytes => "Counting changes to content only, not permissions or owner.",
                Mode::Content => "Counting changes to content, permissions and owner.",
            }
            .into(),
        );
    }

    /// `:find NAME`: search every snapshot from the backup root.
    pub(super) fn open_find(&mut self, query: &str) {
        let root = self.root.clone();
        let set = self.set_for(&root);
        let cancel = Cancel::default();
        self.outbox.push(Request::Find {
            set: set.clone(),
            root: root.clone(),
            query: query.to_string(),
            cancel: cancel.clone(),
        });
        self.view = View::Find(FindView {
            query: query.to_string(),
            root,
            set,
            results: Vec::new(),
            progress: Some((0, 0)),
            sel: 0,
            cancel,
        });
    }

    fn act_find(&mut self, f: FindView, a: Action) -> bool {
        let n = f.results.len();
        let mut sel = f.sel;
        match a {
            Action::Down(k) => sel = (sel + k).min(n.saturating_sub(1)),
            Action::Up(k) => sel = sel.saturating_sub(k),
            Action::Top => sel = 0,
            Action::Bottom => sel = n.saturating_sub(1),
            Action::HalfDown => sel = (sel + 10).min(n.saturating_sub(1)),
            Action::HalfUp => sel = sel.saturating_sub(10),
            Action::ClickFound(k) if k != sel => sel = k.min(n.saturating_sub(1)),
            Action::Open | Action::ClickFound(_) => {
                if let Some((found, _)) = f.results.get(sel).cloned() {
                    f.cancel.cancel();
                    self.go_found(&f, &found);
                }
                return true;
            }
            Action::Back | Action::Parent | Action::Escape => {
                f.cancel.cancel();
                self.view = View::Folder;
                self.moved_on();
                return true;
            }
            Action::Help => self.help = true,
            Action::Prefix(c) => self.prefix = Some(c),
            _ => {}
        }
        self.view = View::Find(FindView { sel, ..f });
        true
    }

    /// Opens a find result's folder at the last snapshot that had it, with it selected.
    fn go_found(&mut self, f: &FindView, found: &Found) {
        let path = f.root.join(&found.path);
        let parent = path.parent().unwrap_or(&f.root).to_path_buf();
        let snap = f.set[found.last].clone();
        self.view = View::Folder;
        self.snap = Version::Snapshot(snap.id);
        self.moved = true;
        let name = path.file_name().map(|n| n.to_os_string());
        self.go_folder(parent, name.clone());
        let mut shown = name
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if found.is_dir {
            shown.push('/');
        }
        self.message = Some(if found.last + 1 == f.set.len() {
            format!("Showing {shown} in the latest snapshot.")
        } else {
            format!(
                "Jumped to {}, the last snapshot that has {shown}",
                fmt::time(snap.time, &self.tz, self.clock())
            )
        });
    }

    /// Does an action `n` times, stopping at the first boundary message.
    pub fn act_n(&mut self, a: Action, n: usize) {
        let n = if a.repeats() { n.max(1) } else { 1 };
        for _ in 0..n {
            if !self.act(a.clone()) {
                break;
            }
        }
    }
}
