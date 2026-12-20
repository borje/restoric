//! What changed on disk since a snapshot (the `on disk` row).
//! A file counts as changed when its kind, size, modification time or
//! permissions differ, which is how restic decides to read it again.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;

use super::folder::Counts;
use super::listing::{self, Delta, Entry};
use super::{Index, Mode, NodeRef};
use crate::disk::{Disk, DiskEntry, DiskKind};
use crate::repo::{Id, Node, NodeKind, SnapshotInfo, Tree, TreeId};

impl Index {
    /// Items added, changed and deleted on disk under `path` since `snap`.
    pub fn live(&self, disk: &dyn Disk, snap: &SnapshotInfo, path: &Path) -> Result<Counts> {
        let on_disk = disk.stat(path);
        Ok(match (self.node_ref(snap, path)?, on_disk) {
            (NodeRef::Missing, None) => Counts::default(),
            (NodeRef::Missing, Some(_)) => Counts {
                added: disk_items(disk, path, &|| false, &AtomicU64::new(0)),
                ..Counts::default()
            },
            (NodeRef::Dir(t), Some(d)) if d.kind == DiskKind::Dir => {
                self.live_tree(disk, t, path, &|| false, &AtomicU64::new(0))?
            }
            (r, None) => Counts {
                deleted: match r {
                    NodeRef::Dir(t) => self.tree_counts(None, Some(t))?.added,
                    _ => 1,
                },
                ..Counts::default()
            },
            (NodeRef::Dir(t), Some(_)) => Counts {
                deleted: self.tree_counts(None, Some(t))?.added,
                added: 1,
                changed: 0,
            },
            (NodeRef::Leaf { .. }, Some(d)) => {
                let node = self.node_at(snap, path)?;
                let changed = node.is_none_or(|n| d.differs_from(&n, self.mode() != Mode::Bytes));
                Counts {
                    changed: u64::from(changed),
                    ..Counts::default()
                }
            }
        })
    }

    /// The folder's entries on disk, compared with its tree in `newest`:
    /// the `on disk` version, whose version before is the newest snapshot.
    /// Reads only this folder: folders are [`Delta::Counting`] until
    /// [`Index::disk_counts`]. With them, the folder's tree in `newest`.
    /// `None` when the folder isn't a readable folder on disk.
    pub fn disk_listing(
        &self,
        disk: &dyn Disk,
        newest: Option<&SnapshotInfo>,
        folder: &Path,
    ) -> Result<Option<(Vec<Entry>, Arc<Tree>)>> {
        let Some(mut on_disk) = disk.read_dir(folder) else {
            return Ok(None);
        };
        on_disk.sort_by(|a, b| a.0.cmp(&b.0));
        let prev = match newest.map(|s| self.node_ref(s, folder)).transpose()? {
            Some(NodeRef::Dir(t)) => self.tree(t)?,
            _ => Arc::new(Tree::default()),
        };
        let mut out = Vec::with_capacity(on_disk.len());
        // What's in the snapshot but not on disk, or replaced by the other
        // kind of entry: `−` rows, restorable from the newest snapshot.
        let deleted = |b: &Node| Entry {
            node: b.clone(),
            delta: Delta::Deleted,
        };
        for (name, d) in &on_disk {
            let before = prev.get(name);
            let is_dir = d.kind == DiskKind::Dir;
            if let Some(b) = before.filter(|b| b.is_dir() != is_dir) {
                out.push(deleted(b));
            }
            let delta = match before {
                _ if is_dir => Delta::Counting {
                    new: !before.is_some_and(Node::is_dir),
                    seen: 0,
                },
                Some(b) if !b.is_dir() => {
                    if d.differs_from(b, self.mode() != Mode::Bytes) {
                        Delta::Changed
                    } else {
                        Delta::Same
                    }
                }
                _ => Delta::Added,
            };
            out.push(Entry {
                node: disk_node(name, d),
                delta,
            });
        }
        for b in &prev.nodes {
            if on_disk
                .binary_search_by(|(name, _)| name.cmp(&b.name))
                .is_err()
            {
                out.push(deleted(b));
            }
        }
        listing::sort(&mut out);
        Ok(Some((out, prev)))
    }

    /// What one row of [`Index::disk_listing`] adds to the folder's `on
    /// disk` counts; for a folder, what's under it. Walks the whole subtree,
    /// giving up (with partial counts) once `stop` says so. `seen` counts
    /// the items read on disk, to show how far it has got.
    pub fn disk_counts(
        &self,
        disk: &dyn Disk,
        prev: &Tree,
        folder: &Path,
        e: &Entry,
        stop: &dyn Fn() -> bool,
        seen: &AtomicU64,
    ) -> Result<Counts> {
        let path = folder.join(&e.node.name);
        let mut c = Counts::default();
        match e.delta {
            Delta::Added => c.added = 1,
            Delta::Changed => c.changed = 1,
            Delta::Deleted => c.deleted = self.node_items(&e.node)?,
            Delta::Counting { new: true, .. } => c.added = disk_items(disk, &path, stop, seen),
            Delta::Counting { new: false, .. } => {
                if let Some(t) = prev.get(&e.node.name).and_then(|b| b.subtree) {
                    c = self.live_tree(disk, t, &path, stop, seen)?;
                }
            }
            _ => {}
        }
        Ok(c)
    }

    /// Items deleted from `folder` before the newest snapshot of `set`
    /// that aren't on disk either: the `gone` rows of the `on disk` version.
    pub fn disk_deleted_earlier(
        &self,
        disk: &dyn Disk,
        set: &[SnapshotInfo],
        folder: &Path,
    ) -> Result<Vec<Entry>> {
        let Some(n) = set.len().checked_sub(1) else {
            return Ok(Vec::new());
        };
        let mut now = self.names_at(&set[n], folder)?;
        now.extend(
            disk.read_dir(folder)
                .unwrap_or_default()
                .into_iter()
                .map(|(name, _)| name),
        );
        self.deleted_before(set, n, &now, folder)
    }

    /// Items a node stands for: those under a folder, else one.
    fn node_items(&self, n: &Node) -> Result<u64> {
        Ok(match n.subtree {
            Some(t) if n.is_dir() => self.tree_counts(None, Some(t))?.added,
            _ => 1,
        })
    }

    fn live_tree(
        &self,
        disk: &dyn Disk,
        tree: TreeId,
        path: &Path,
        stop: &dyn Fn() -> bool,
        seen: &AtomicU64,
    ) -> Result<Counts> {
        if stop() {
            return Ok(Counts::default());
        }
        let tree = self.tree(tree)?;
        let mut on_disk = disk.read_dir(path).unwrap_or_default();
        on_disk.sort_by(|a, b| a.0.cmp(&b.0));
        seen.fetch_add(on_disk.len() as u64, Ordering::Relaxed);
        let mut c = Counts::default();
        for (name, d) in &on_disk {
            let child = path.join(name);
            match tree.get(name) {
                None => c.added += disk_items(disk, &child, stop, seen),
                Some(n) => match (n.is_dir(), d.kind == DiskKind::Dir, n.subtree) {
                    (true, true, Some(t)) => c += self.live_tree(disk, t, &child, stop, seen)?,
                    (false, false, _) => {
                        c.changed += u64::from(d.differs_from(n, self.mode() != Mode::Bytes))
                    }
                    _ => {
                        c.deleted += self.node_items(n)?;
                        c.added += disk_items(disk, &child, stop, seen);
                    }
                },
            }
        }
        for n in &tree.nodes {
            if on_disk
                .binary_search_by(|(name, _)| name.cmp(&n.name))
                .is_err()
            {
                c.deleted += self.node_items(n)?;
            }
        }
        Ok(c)
    }
}

/// A node for an entry on disk, for the listing: what the UI shows and
/// nothing more. It has no content, so it must never be read from the
/// repository; the `on disk` version reads its files from disk.
fn disk_node(name: &OsStr, d: &DiskEntry) -> Node {
    Node {
        name: name.to_os_string(),
        kind: match d.kind {
            DiskKind::File => NodeKind::File,
            DiskKind::Dir => NodeKind::Dir,
            DiskKind::Symlink => NodeKind::Symlink {
                target: OsString::new(),
            },
            DiskKind::Other => NodeKind::Other(String::new()),
        },
        size: d.size,
        mode: d.mode,
        uid: None,
        gid: None,
        mtime: d.mtime,
        content: Vec::new(),
        subtree: None,
        raw: Id::default(),
    }
}

/// Items under a path on disk (an empty folder is one item).
fn disk_items(disk: &dyn Disk, path: &Path, stop: &dyn Fn() -> bool, seen: &AtomicU64) -> u64 {
    if stop() {
        return 0;
    }
    match disk.stat(path) {
        Some(d) if d.kind == DiskKind::Dir => {
            let children = disk.read_dir(path).unwrap_or_default();
            seen.fetch_add(children.len() as u64, Ordering::Relaxed);
            let n: u64 = children
                .iter()
                .map(|(name, _)| disk_items(disk, &path.join(name), stop, seen))
                .sum();
            n.max(1)
        }
        Some(_) => 1,
        None => 0,
    }
}
