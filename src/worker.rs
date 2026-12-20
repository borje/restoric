//! Background work. The UI thread sends [`Request`]s and
//! draws from the [`Response`]s; it never touches the repository or disk.
//!
//! Each request carries a generation. When the user moves on, the UI bumps
//! the generation, and requests about what was on screen that haven't
//! started yet are skipped. [`handle`] does the work; tests call it directly.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};

use crate::diff::{self, DiffKey, FileDiff, PreviewDiff, PreviewKey};
use crate::disk::Disk;
use crate::index::find::Found;
use crate::index::fingerprint::{self, Fp};
use crate::index::folder::{Counts, Size};
use crate::index::listing::Delta;
use crate::index::listing::Entry;
use crate::index::timeline::ChangePoint;
use crate::index::versions::Run;
use crate::index::{Index, NodeRef, Version};
use crate::repo::{FileBytes, Node, SnapshotId, SnapshotInfo, TreeId};
use crate::restore::{self, Done, How, Places, Plan, PlanFor, Target};

/// Most of a file the preview reads.
pub const PREVIEW_LIMIT: u64 = 64 * 1024;

/// What the worker works with.
pub struct Ctx {
    pub index: Arc<Index>,
    pub disk: Arc<dyn Disk>,
    pub places: Places,
    /// Most of a file the preview reads (`preview_max_kb`).
    pub preview_limit: u64,
}

/// Most of a file "Show in $PAGER" reads.
pub const PAGER_LIMIT: u64 = 256 * 1024 * 1024;

#[derive(Clone, Debug)]
pub enum Request {
    /// What's at `path` in each snapshot of `set`, its change points and
    /// versions. `item` marks the selected entry's track (skippable) rather
    /// than the folder's.
    ChangePoints {
        set: Arc<Vec<SnapshotInfo>>,
        path: PathBuf,
        item: bool,
    },
    /// Counts for some of a folder's change points (indexes into its refs).
    PointCounts {
        path: PathBuf,
        refs: Arc<Vec<NodeRef>>,
        points: Vec<usize>,
    },
    /// The folder's entries at `set[snap]`, against `base` or the
    /// snapshot before.
    Listing {
        set: Arc<Vec<SnapshotInfo>>,
        snap: usize,
        base: Option<SnapshotInfo>,
        folder: PathBuf,
    },
    /// The folder's entries on disk against the newest snapshot in `set`
    /// (the `on disk` version): the rows at once, then each folder's
    /// counts, then the folder's `on disk` counts.
    DiskListing {
        set: Arc<Vec<SnapshotInfo>>,
        folder: PathBuf,
        /// Against this snapshot instead (`b`); its counts aren't the
        /// folder's `on disk` counts then, and aren't sent.
        base: Option<SnapshotInfo>,
        /// Set when the folder is left: stop counting.
        cancel: Cancel,
    },
    /// Items deleted from the folder before the newest snapshot that
    /// aren't on disk either: the `gone` rows of the `on disk` version.
    DiskDeletedEarlier {
        set: Arc<Vec<SnapshotInfo>>,
        folder: PathBuf,
    },
    /// Items deleted from the folder before `set[snap - 1]`.
    DeletedEarlier {
        set: Arc<Vec<SnapshotInfo>>,
        snap: usize,
        folder: PathBuf,
    },
    /// What changed on disk under `path` since the newest snapshot in `set`.
    Live {
        set: Arc<Vec<SnapshotInfo>>,
        path: PathBuf,
    },
    /// The start of a file in the repository.
    ReadFile { node: Node },
    /// The start of a file on disk.
    ReadDisk { path: PathBuf },
    /// What overwriting these targets would change on disk.
    Plan { targets: Vec<Target> },
    /// What's under a folder tree (`S`).
    Size { tree: TreeId },
    /// Bytes in files new or changed in `folder` at `set[snap]` against
    /// `base` or the snapshot before (`S`).
    Added {
        set: Arc<Vec<SnapshotInfo>>,
        snap: usize,
        folder: PathBuf,
        base: Option<SnapshotInfo>,
    },
    /// The nodes at `path` in some snapshots (the starts of versions).
    Nodes {
        set: Arc<Vec<SnapshotInfo>>,
        path: PathBuf,
        snaps: Vec<usize>,
    },
    /// Restore these items (writes to disk, never to the repository).
    Restore {
        targets: Vec<Target>,
        how: How,
        /// Set when the user stops the restore.
        cancel: Cancel,
    },
    /// Undo the last overwrite.
    Undo,
    /// Whether these paths exist on disk.
    Exists { paths: Vec<PathBuf> },
    /// A whole file (up to a limit), for the pager.
    ReadAll { node: Node, name: String },
    /// A whole file on disk (up to a limit), for the pager.
    ReadAllDisk { path: PathBuf, name: String },
    /// Read the snapshot list again (`:reload`, and every 5 minutes quietly).
    Reload { quiet: bool },
    /// Everything under `root` with `query` in its path, in every snapshot.
    Find {
        set: Arc<Vec<SnapshotInfo>>,
        root: PathBuf,
        query: String,
        /// Set when the user leaves the results: stop searching.
        cancel: Cancel,
    },
    /// A full-screen diff: read both sides up to `key.limit` and diff them.
    Diff {
        key: DiffKey,
        old: Box<Side>,
        new: Box<Side>,
        /// [`App::disk_epoch`](crate::app::App) when asked.
        epoch: u64,
    },
    /// The preview's diff of the starts of two files, as read.
    PreviewDiff {
        key: PreviewKey,
        old: Arc<FileBytes>,
        new: Arc<FileBytes>,
    },
    /// Lines added and removed going from a file's start (`key.0`) to the
    /// start of the file on disk (`key.1`), as read for the preview.
    DiskStat {
        key: (Fp, PathBuf),
        ours: Arc<FileBytes>,
        /// `None`: missing on disk.
        disk: Option<Arc<FileBytes>>,
    },
}

/// Stops a long request: `:find` when the user leaves it, a restore when
/// the user stops it, counting on disk when the folder is left.
#[derive(Clone, Debug, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    /// The same request's `Cancel`.
    pub fn same(&self, other: &Cancel) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl PartialEq for Cancel {
    fn eq(&self, o: &Self) -> bool {
        Arc::ptr_eq(&self.0, &o.0)
    }
}

impl Eq for Cancel {}

/// Where a side of a diff comes from.
#[derive(Clone, Debug)]
pub enum Side {
    Repo(Node),
    Disk(PathBuf),
    Nothing,
}

impl Request {
    /// Whether the request is only about what's on screen right now, so it
    /// can be skipped once the user has moved on.
    fn skippable(&self) -> bool {
        match self {
            Request::ChangePoints { item, .. } => *item,
            Request::PointCounts { .. }
            | Request::Live { .. }
            | Request::Restore { .. }
            | Request::Undo
            | Request::ReadAll { .. }
            | Request::ReadAllDisk { .. }
            | Request::Reload { .. }
            | Request::Find { .. } => false,
            _ => true,
        }
    }
}

#[derive(Debug)]
pub enum Response {
    Progress {
        path: PathBuf,
        done: usize,
        total: usize,
    },
    ChangePoints {
        path: PathBuf,
        refs: Arc<Vec<NodeRef>>,
        points: Vec<ChangePoint>,
        runs: Vec<Run>,
    },
    PointCounts {
        path: PathBuf,
        counts: Vec<(usize, Counts)>,
    },
    Listing {
        at: Version,
        /// What it's compared with, when not the snapshot before (`b`).
        base: Option<SnapshotId>,
        folder: PathBuf,
        /// `None` when the folder doesn't exist in that version.
        entries: Option<Arc<Vec<Entry>>>,
    },
    /// An `on disk` listing, its folders still `Counting`. `walk` is the
    /// request's `cancel`: answers from a walk no longer wanted are dropped.
    DiskListing {
        base: Option<SnapshotId>,
        folder: PathBuf,
        entries: Option<Arc<Vec<Entry>>>,
        walk: Cancel,
    },
    /// What's under some folders of an `on disk` listing, by name.
    DiskCounts {
        base: Option<SnapshotId>,
        folder: PathBuf,
        walk: Cancel,
        counts: Vec<(OsString, Counts)>,
        /// Items read so far under folders still being counted.
        counting: Vec<(OsString, u64)>,
    },
    /// Counting an `on disk` listing failed; an `Error` follows.
    DiskFailed {
        base: Option<SnapshotId>,
        folder: PathBuf,
        walk: Cancel,
    },
    DeletedEarlier {
        at: Version,
        folder: PathBuf,
        entries: Arc<Vec<Entry>>,
    },
    Live {
        path: PathBuf,
        counts: Counts,
    },
    File {
        key: Fp,
        bytes: Arc<FileBytes>,
    },
    DiskFile {
        path: PathBuf,
        /// `None` when it's missing or not a file.
        bytes: Option<Arc<FileBytes>>,
    },
    Nodes {
        path: PathBuf,
        nodes: Vec<(usize, Option<Node>)>,
    },
    Plan {
        targets: PlanFor,
        plan: Plan,
    },
    Size {
        tree: TreeId,
        size: Size,
    },
    Added {
        at: SnapshotId,
        base: Option<SnapshotId>,
        folder: PathBuf,
        bytes: u64,
    },
    Diff {
        key: DiffKey,
        diff: Arc<FileDiff>,
        epoch: u64,
    },
    PreviewDiff {
        key: PreviewKey,
        /// What it was made from.
        old: Arc<FileBytes>,
        new: Arc<FileBytes>,
        diff: Arc<PreviewDiff>,
    },
    DiskStat {
        key: (Fp, PathBuf),
        /// What it was diffed against.
        disk: Option<Arc<FileBytes>>,
        /// `None` for binary.
        stat: Option<(usize, usize)>,
    },
    /// How far the running restore has got.
    RestoreProgress(restore::Progress),
    Restored {
        how: How,
        done: Vec<Done>,
        /// Stopped by the user before the end.
        stopped: bool,
        /// Old copies a stopped overwrite couldn't remove after putting
        /// them back.
        left: Vec<(PathBuf, String)>,
    },
    /// The restore failed. What it had made of the failed item is removed;
    /// the message says what stays (items before it, an old copy).
    RestoreFailed(String),
    Undone(restore::Undone),
    Exists(Vec<(PathBuf, bool)>),
    Pager {
        name: String,
        bytes: Vec<u8>,
    },
    Snapshots {
        snaps: Vec<SnapshotInfo>,
        quiet: bool,
    },
    Found {
        query: String,
        /// With whether each is on disk now.
        results: Vec<(Found, bool)>,
        /// `(done, total)` while still searching.
        progress: Option<(usize, usize)>,
    },
    Error(String),
}

/// Does one request, sending responses as they're ready.
pub fn handle(ctx: &Ctx, req: Request, send: &mut dyn FnMut(Response)) {
    let index = &ctx.index;
    let res = (|| -> anyhow::Result<()> {
        match req {
            Request::ChangePoints { set, path, .. } => {
                let mut progress = |done: usize, total: usize| {
                    if done.is_multiple_of(64) && done < total {
                        send(Response::Progress {
                            path: path.clone(),
                            done,
                            total,
                        });
                    }
                };
                let refs = index.refs(&set, &path, &mut progress)?;
                let points = index.change_points(&refs)?;
                let runs = index.runs(&refs)?;
                send(Response::ChangePoints {
                    path,
                    refs: Arc::new(refs),
                    points,
                    runs,
                });
            }
            Request::PointCounts { path, refs, points } => {
                let mut counts = Vec::with_capacity(points.len());
                for i in points {
                    let prev = i
                        .checked_sub(1)
                        .map(|p| refs[p])
                        .unwrap_or(NodeRef::Missing);
                    counts.push((i, index.ref_counts(&prev, &refs[i])?));
                }
                send(Response::PointCounts { path, counts });
            }
            Request::Listing {
                set,
                snap,
                folder,
                base,
            } => {
                let entries = index.listing(&set, snap, &folder, base.as_ref())?;
                send(Response::Listing {
                    at: Version::Snapshot(set[snap].id),
                    base: base.map(|b| b.id),
                    folder,
                    entries: entries.map(Arc::new),
                });
            }
            Request::DeletedEarlier { set, snap, folder } => {
                let entries = index.deleted_earlier(&set, snap, &folder)?;
                send(Response::DeletedEarlier {
                    at: Version::Snapshot(set[snap].id),
                    folder,
                    entries: Arc::new(entries),
                });
            }
            Request::DiskListing {
                set,
                folder,
                base,
                cancel,
            } => {
                let disk = ctx.disk.as_ref();
                let against = base.as_ref().or(set.last());
                let id = base.as_ref().map(|b| b.id);
                let listed = index.disk_listing(disk, against, &folder)?;
                if cancel.cancelled() {
                    return Ok(());
                }
                send(Response::DiskListing {
                    base: id,
                    folder: folder.clone(),
                    entries: listed.as_ref().map(|(e, _)| Arc::new(e.clone())),
                    walk: cancel.clone(),
                });
                let total = match listed {
                    Some((entries, prev)) => {
                        match count_rows(ctx, &prev, &folder, &entries, id, &cancel, send) {
                            Ok(Some(total)) => total,
                            Ok(None) => return Ok(()),
                            Err(err) => {
                                send(Response::DiskFailed {
                                    base: id,
                                    folder,
                                    walk: cancel,
                                });
                                return Err(err);
                            }
                        }
                    }
                    None => match set.last() {
                        Some(s) if base.is_none() => index.live(disk, s, &folder)?,
                        _ => Counts::default(),
                    },
                };
                if base.is_none() {
                    send(Response::Live {
                        path: folder,
                        counts: total,
                    });
                }
            }
            Request::DiskDeletedEarlier { set, folder } => {
                let gone = index.disk_deleted_earlier(ctx.disk.as_ref(), &set, &folder)?;
                send(Response::DeletedEarlier {
                    at: Version::Disk,
                    folder,
                    entries: Arc::new(gone),
                });
            }
            Request::Live { set, path } => {
                let counts = match set.last() {
                    Some(newest) => index.live(ctx.disk.as_ref(), newest, &path)?,
                    None => Counts::default(),
                };
                send(Response::Live { path, counts });
            }
            Request::ReadFile { node } => {
                let bytes = index.repo().read_file(&node, ctx.preview_limit)?;
                send(Response::File {
                    key: fingerprint::content(&node),
                    bytes: Arc::new(bytes),
                });
            }
            Request::ReadDisk { path } => {
                let stat = ctx.disk.stat(&path);
                let (size, mode) = stat.map_or((0, None), |d| (d.size, d.mode));
                let bytes = ctx
                    .disk
                    .read(&path, ctx.preview_limit)
                    .map(|data| Arc::new(FileBytes { data, size, mode }));
                send(Response::DiskFile { path, bytes });
            }
            Request::Nodes { set, path, snaps } => {
                let mut nodes = Vec::with_capacity(snaps.len());
                for i in snaps {
                    nodes.push((i, index.node_at(&set[i], &path)?));
                }
                send(Response::Nodes { path, nodes });
            }
            Request::Plan { targets } => {
                let mut plan = Plan::default();
                for t in &targets {
                    plan.differs += index.live(ctx.disk.as_ref(), &t.snapshot, &t.path)?;
                    let size = match index.node_ref(&t.snapshot, &t.path)? {
                        NodeRef::Dir(tree) => index.tree_size(tree)?,
                        _ => Size {
                            bytes: t.node.size,
                            files: 1,
                        },
                    };
                    plan.files += size.files;
                    plan.bytes += size.bytes;
                }
                let targets = targets.iter().map(|t| (t.snapshot.id, t.path.clone()));
                send(Response::Plan {
                    targets: targets.collect(),
                    plan,
                });
            }
            Request::Size { tree } => {
                let size = index.tree_size(tree)?;
                send(Response::Size { tree, size });
            }
            Request::Added {
                set,
                snap,
                folder,
                base,
            } => {
                let tree = |s: &SnapshotInfo| -> anyhow::Result<Option<TreeId>> {
                    Ok(match index.node_ref(s, &folder)? {
                        NodeRef::Dir(t) => Some(t),
                        _ => None,
                    })
                };
                let prev = base
                    .as_ref()
                    .or_else(|| snap.checked_sub(1).map(|p| &set[p]));
                let prev = prev.map(tree).transpose()?.flatten();
                let bytes = index.added_bytes(prev, tree(&set[snap])?)?;
                send(Response::Added {
                    at: set[snap].id,
                    base: base.map(|b| b.id),
                    folder,
                    bytes,
                });
            }
            Request::Restore {
                targets,
                how,
                cancel,
            } => {
                let res = restore::run(
                    index.repo().as_ref(),
                    &targets,
                    &how,
                    &ctx.places,
                    &mut |p| send(Response::RestoreProgress(p)),
                    &cancel,
                );
                match res {
                    Ok(o) => send(Response::Restored {
                        how,
                        done: o.done,
                        stopped: o.stopped,
                        left: o.left,
                    }),
                    Err(e) => {
                        tracing::warn!("restore: {e:#}");
                        send(Response::RestoreFailed(format!("{e:#}")));
                    }
                }
            }
            Request::Undo => match restore::undo(&ctx.places) {
                Ok(undone) => send(Response::Undone(undone)),
                Err(e) => send(Response::Error(format!("{e:#}"))),
            },
            Request::Exists { paths } => {
                let found = paths
                    .into_iter()
                    .map(|p| {
                        let e = ctx.disk.stat(&p).is_some();
                        (p, e)
                    })
                    .collect();
                send(Response::Exists(found));
            }
            Request::ReadAll { node, name } => {
                let bytes = index.repo().read_at(&node, 0, PAGER_LIMIT)?;
                send(Response::Pager { name, bytes });
            }
            Request::ReadAllDisk { path, name } => match ctx.disk.read(&path, PAGER_LIMIT) {
                Some(bytes) => send(Response::Pager { name, bytes }),
                None => send(Response::Error(format!("Can't read {name} on disk."))),
            },
            Request::Reload { quiet } => send(Response::Snapshots {
                snaps: index.repo().snapshots()?,
                quiet,
            }),
            Request::Find {
                set,
                root,
                query,
                cancel,
            } => {
                let on_disk = |f: Vec<Found>| -> Vec<(Found, bool)> {
                    f.into_iter()
                        .map(|f| {
                            let e = ctx.disk.stat(&root.join(&f.path)).is_some();
                            (f, e)
                        })
                        .collect()
                };
                let found = index.find(&set, &root, &query, &mut |done, total, partial| {
                    if cancel.cancelled() {
                        return false;
                    }
                    send(Response::Found {
                        query: query.clone(),
                        results: on_disk(partial),
                        progress: Some((done, total)),
                    });
                    true
                })?;
                if cancel.cancelled() {
                    return Ok(());
                }
                send(Response::Found {
                    query,
                    results: on_disk(found),
                    progress: None,
                });
            }
            Request::Diff {
                key,
                old,
                new,
                epoch,
            } => {
                let diff = file_diff(ctx, &old, &new, key.limit)?;
                send(Response::Diff {
                    key,
                    diff: Arc::new(diff),
                    epoch,
                });
            }
            Request::PreviewDiff { key, old, new } => {
                // A binary side shows no diff; the preview says it's binary.
                let diff = match (diff::text(&old.data), diff::text(&new.data)) {
                    (Some(a), Some(b)) => PreviewDiff::new(&a, &b),
                    _ => PreviewDiff::default(),
                };
                send(Response::PreviewDiff {
                    key,
                    old,
                    new,
                    diff: Arc::new(diff),
                });
            }
            Request::DiskStat { key, ours, disk } => {
                let stat = match &disk {
                    None => diff::text(&ours.data).map(|t| (0, diff::lines(&t).len())),
                    Some(d) => match (diff::text(&ours.data), diff::text(&d.data)) {
                        (Some(a), Some(b)) => {
                            let d = diff::diff(&a, &b);
                            Some((d.added, d.removed))
                        }
                        _ => None,
                    },
                };
                send(Response::DiskStat { key, disk, stat });
            }
        }
        index.flush()?;
        Ok(())
    })();
    if let Err(e) = res {
        tracing::warn!("worker: {e:#}");
        send(Response::Error(format!("{e:#}")));
    }
}

/// Folders of a listing counted at once.
const COUNTERS: usize = 4;

/// Counts the rows of an `on disk` listing, a few at a time so one big
/// folder doesn't hold up the rest. About every 50ms it sends the rows
/// counted since (only `Counting` ones) and how far the others have got.
/// `None` when stopped.
fn count_rows(
    ctx: &Ctx,
    prev: &crate::repo::Tree,
    folder: &std::path::Path,
    entries: &[Entry],
    base: Option<SnapshotId>,
    cancel: &Cancel,
    send: &mut dyn FnMut(Response),
) -> anyhow::Result<Option<Counts>> {
    let failed = AtomicBool::new(false);
    let stop = || cancel.cancelled() || failed.load(Ordering::Relaxed);
    let next = AtomicUsize::new(0);
    let seen: Vec<AtomicU64> = entries.iter().map(|_| AtomicU64::new(0)).collect();
    let (tx, rx) = crossbeam_channel::unbounded();
    std::thread::scope(|s| {
        for _ in 0..COUNTERS.min(entries.len()) {
            let tx = tx.clone();
            let (next, seen, stop, failed) = (&next, &seen, &stop, &failed);
            s.spawn(move || {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= entries.len() || stop() {
                        return;
                    }
                    let r = ctx.index.disk_counts(
                        ctx.disk.as_ref(),
                        prev,
                        folder,
                        &entries[i],
                        stop,
                        &seen[i],
                    );
                    if r.is_err() {
                        failed.store(true, Ordering::Relaxed);
                    }
                    let _ = tx.send((i, r));
                }
            });
        }
        drop(tx);
        let mut total = Counts::default();
        let mut done = vec![false; entries.len()];
        let mut batch = Vec::new();
        let mut err = None;
        let tick = Duration::from_millis(50);
        let mut last = Instant::now();
        loop {
            let open = match rx.recv_timeout(tick.saturating_sub(last.elapsed())) {
                Ok((i, Ok(c))) => {
                    done[i] = true;
                    total += c;
                    if matches!(entries[i].delta, Delta::Counting { .. }) {
                        batch.push((entries[i].node.name.clone(), c));
                    }
                    true
                }
                Ok((_, Err(e))) => {
                    err.get_or_insert(e);
                    true
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => true,
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => false,
            };
            // Once stopped, only wait for the counters to return.
            if (!open || last.elapsed() >= tick) && !stop() {
                let counting: Vec<_> = (0..entries.len())
                    .filter(|&i| !done[i])
                    .filter_map(|i| {
                        let n = seen[i].load(Ordering::Relaxed);
                        (n > 0).then(|| (entries[i].node.name.clone(), n))
                    })
                    .collect();
                if !batch.is_empty() || !counting.is_empty() {
                    send(Response::DiskCounts {
                        base,
                        folder: folder.to_path_buf(),
                        walk: cancel.clone(),
                        counts: std::mem::take(&mut batch),
                        counting,
                    });
                }
            }
            if last.elapsed() >= tick {
                last = Instant::now();
            }
            if !open {
                break;
            }
        }
        if let Some(e) = err {
            return Err(e);
        }
        Ok((!cancel.cancelled()).then_some(total))
    })
}

/// Reads both sides (unless one is over `limit`) and diffs them.
fn file_diff(ctx: &Ctx, old: &Side, new: &Side, limit: u64) -> anyhow::Result<FileDiff> {
    let size = |s: &Side| -> Option<u64> {
        match s {
            Side::Repo(n) => Some(n.size),
            Side::Disk(p) => ctx.disk.stat(p).map(|d| d.size),
            Side::Nothing => Some(0),
        }
    };
    let (Some(old_size), Some(new_size)) = (size(old), size(new)) else {
        return Ok(FileDiff::Missing);
    };
    if old_size.max(new_size) > limit {
        return Ok(FileDiff::TooBig(old_size.max(new_size)));
    }
    let read = |s: &Side| -> anyhow::Result<Option<Vec<u8>>> {
        Ok(match s {
            Side::Repo(n) => Some(ctx.index.repo().read_file(n, limit)?.data),
            Side::Disk(p) => ctx.disk.read(p, limit),
            Side::Nothing => Some(Vec::new()),
        })
    };
    let (Some(a), Some(b)) = (read(old)?, read(new)?) else {
        return Ok(FileDiff::Missing);
    };
    Ok(match (diff::text(&a), diff::text(&b)) {
        (Some(a), Some(b)) => FileDiff::text(&a, &b),
        _ => FileDiff::Binary {
            old: old_size,
            new: new_size,
        },
    })
}

/// A request and the generation it was sent in.
type Job = (u64, Request);

/// The worker pool.
pub struct Worker {
    tx: Sender<Job>,
    generation: Arc<AtomicU64>,
}

impl Worker {
    pub fn start(ctx: Arc<Ctx>, threads: usize, out: Sender<Response>) -> Self {
        let (tx, rx): (Sender<Job>, Receiver<Job>) = crossbeam_channel::unbounded();
        let generation = Arc::new(AtomicU64::new(0));
        for _ in 0..threads.max(2) {
            let (rx, out, ctx, generation) =
                (rx.clone(), out.clone(), ctx.clone(), generation.clone());
            std::thread::spawn(move || {
                for (g, req) in rx {
                    if req.skippable() && g < generation.load(Ordering::Relaxed) {
                        continue;
                    }
                    handle(&ctx, req, &mut |r| {
                        let _ = out.send(r);
                    });
                }
            });
        }
        Self { tx, generation }
    }

    /// Skippable requests from before this call that haven't started are skipped.
    pub fn bump(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn send(&self, req: Request) {
        let g = self.generation.load(Ordering::Relaxed);
        let _ = self.tx.send((g, req));
    }
}

/// Once the folder view is gone (back to the picker), its queued
/// on-screen work is skipped; what fills the shared cache still runs.
impl Drop for Worker {
    fn drop(&mut self) {
        self.bump();
    }
}
