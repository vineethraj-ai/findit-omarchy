//! Platform-independent FSEvents batches and watcher value types.
use findit_core::delta::{FsEvent, FsEventOp};
use std::{collections::HashMap, path::Path};

pub const FSEVENT_LATENCY_S: f64 = 0.5;
pub const COALESCE_MS: u64 = 50;
pub const FLUSH_MS: u64 = 200;
pub const MAX_ROOTS: usize = 64;
pub const CURSOR_NAME: &str = "fsevents.cursor";
pub mod flag {
    pub const MUST_SCAN: u32 = 0x1;
    pub const USER_DROPPED: u32 = 0x2;
    pub const KERNEL_DROPPED: u32 = 0x4;
    pub const IDS_WRAPPED: u32 = 0x8;
    pub const HISTORY_DONE: u32 = 0x10;
    pub const ROOT_CHANGED: u32 = 0x20;
    pub const MOUNT: u32 = 0x40;
    pub const UNMOUNT: u32 = 0x80;
    pub const CREATED: u32 = 0x100;
    pub const REMOVED: u32 = 0x200;
    pub const RENAMED: u32 = 0x800;
    pub const MODIFIED: u32 = 0x1000 | 0x400 | 0x2000 | 0x4000 | 0x8000 | 0x400000;
    pub const IS_FILE: u32 = 0x10000;
    pub const IS_DIR: u32 = 0x20000;
    pub const IS_SYMLINK: u32 = 0x40000;
}
const SCAN: u32 = flag::MUST_SCAN
    | flag::USER_DROPPED
    | flag::KERNEL_DROPPED
    | flag::ROOT_CHANGED
    | flag::MOUNT
    | flag::UNMOUNT;

#[derive(Clone, Debug)]
pub struct Raw {
    pub path: String,
    pub flags: u32,
    pub id: u64,
    pub root: u32,
    pub inode: u64,
}
#[derive(Clone, Debug)]
pub struct OwnedEvent {
    pub root_id: u32,
    pub op: FsEventOp,
    pub path: String,
    pub event_id: u64,
    pub inode: u64,
    pub volume_id: u32,
    pub is_dir: bool,
    pub refresh_source: bool,
}
impl OwnedEvent {
    pub fn event(&self) -> FsEvent<'_> {
        FsEvent {
            root_id: self.root_id,
            op: self.op,
            path: self.path.as_bytes(),
            event_id: self.event_id,
            inode: self.inode,
            volume_id: self.volume_id,
            is_dir: self.is_dir,
            refresh_source: self.refresh_source,
        }
    }
}
pub fn events(owned: &[OwnedEvent]) -> Vec<FsEvent<'_>> {
    owned.iter().map(OwnedEvent::event).collect()
}
/// Missing map entry means absent. None means order-based classification.
#[derive(Default)]
pub struct BuildOptions<'a> {
    pub observed: Option<&'a HashMap<String, Observation>>,
    pub prior: Option<&'a HashMap<String, u64>>,
}
#[derive(Clone, Copy, Debug)]
pub struct Observation {
    pub inode: u64,
    pub exact_name: bool,
}
#[derive(Clone, Copy, PartialEq)]
enum Class {
    Skip,
    Created,
    Removed,
    Modified,
    DirChanged,
    Rescan,
    From,
    To,
}
struct Merged {
    raw: Raw,
    class: Class,
    partner: Option<usize>,
    emitted: bool,
}
fn strip(s: &str) -> &str {
    if s == "/" { s } else { s.trim_end_matches('/') }
}
fn covers(a: &str, b: &str) -> bool {
    !a.is_empty()
        && b.len() > a.len()
        && b.starts_with(a)
        && (a == "/" || b.as_bytes()[a.len()] == b'/')
}
fn make(m: &Merged, op: FsEventOp, is_dir: bool) -> OwnedEvent {
    OwnedEvent {
        root_id: m.raw.root,
        op,
        path: m.raw.path.clone(),
        event_id: m.raw.id,
        inode: m.raw.inode,
        volume_id: 0,
        is_dir,
        refresh_source: true,
    }
}
fn rename(out: &mut Vec<OwnedEvent>, from: &Merged, to: &Merged, inode: u64) {
    let mut a = make(from, FsEventOp::RenamedFrom, false);
    let mut b = make(to, FsEventOp::RenamedTo, false);
    a.inode = inode;
    b.inode = inode;
    b.refresh_source = false;
    out.extend([a, b]);
}
/// Coalesces by path, preserving encounter order and adjacent rename pairs.
/// HistoryDone alone only advances the cursor; with a scan flag it rescans.
/// rescan_roots is used for missing/stale replay cursors, not HistoryDone alone.
pub fn build_batch(
    raws: &[Raw],
    roots: &[String],
    rescan_roots: &[bool],
    opts: BuildOptions<'_>,
) -> Vec<OwnedEvent> {
    assert!(roots.len() <= MAX_ROOTS);
    let mut root_rescan = [false; MAX_ROOTS];
    let mut max_id = [0; MAX_ROOTS];
    for (i, r) in rescan_roots.iter().take(roots.len()).enumerate() {
        root_rescan[i] = *r;
    }
    let mut merged: Vec<Merged> = Vec::new();
    let mut by_path: HashMap<&str, usize> = HashMap::new();
    for r in raws {
        let root = r.root as usize;
        if root >= roots.len() {
            continue;
        }
        max_id[root] = max_id[root].max(r.id);
        if r.flags & flag::IDS_WRAPPED != 0 {
            root_rescan[root] = true;
        }
        let named_scan = r.flags & SCAN != 0;
        if r.flags & flag::HISTORY_DONE != 0 && !named_scan {
            continue;
        }
        let path = strip(&r.path);
        if path.is_empty() {
            root_rescan[root] |= named_scan;
            continue;
        }
        if let Some(&i) = by_path.get(path) {
            let m = &mut merged[i].raw;
            m.flags |= r.flags;
            m.id = m.id.max(r.id);
            if r.inode != 0 {
                m.inode = r.inode;
            }
        } else {
            by_path.insert(path, merged.len());
            let mut raw = r.clone();
            raw.path = path.to_owned();
            merged.push(Merged {
                raw,
                class: Class::Skip,
                partner: None,
                emitted: false,
            });
        }
    }
    for m in &mut merged {
        let f = m.raw.flags;
        if f & SCAN != 0 {
            m.class = Class::Rescan;
            continue;
        }
        if f & (flag::CREATED | flag::REMOVED | flag::RENAMED | flag::MODIFIED) == 0 {
            continue;
        }
        let obs = opts.observed.and_then(|s| s.get(&m.raw.path));
        if f & flag::RENAMED != 0 {
            m.class = if let Some(o) = obs {
                if o.exact_name {
                    if o.inode != 0 {
                        m.raw.inode = o.inode;
                    }
                    Class::To
                } else {
                    Class::From
                }
            } else {
                Class::From
            };
            continue;
        }
        m.class = if (opts.observed.is_some() && obs.is_none())
            || (opts.observed.is_none() && f & flag::REMOVED != 0 && f & flag::CREATED == 0)
        {
            Class::Removed
        } else if f & flag::CREATED != 0 {
            Class::Created
        } else if f & flag::IS_DIR != 0
            && f & (flag::CREATED | flag::REMOVED | flag::RENAMED | SCAN) != 0
        {
            Class::DirChanged
        } else {
            Class::Modified
        };
    }
    let drop: Vec<bool> = merged
        .iter()
        .enumerate()
        .map(|(i, m)| {
            m.class == Class::Rescan
                && ((root_rescan[m.raw.root as usize] && {
                    let rp = strip(&roots[m.raw.root as usize]);
                    rp == m.raw.path || covers(rp, &m.raw.path)
                }) || merged.iter().enumerate().any(|(j, o)| {
                    i != j
                        && o.class == Class::Rescan
                        && o.raw.root == m.raw.root
                        && covers(&o.raw.path, &m.raw.path)
                }))
        })
        .collect();
    for (m, d) in merged.iter_mut().zip(drop) {
        if d {
            m.class = Class::Skip;
        }
    }
    let mut out = Vec::new();
    if let (Some(_), Some(prior)) = (opts.observed, opts.prior) {
        let mut originals = HashMap::new();
        for (i, m) in merged.iter().enumerate() {
            if m.class == Class::To
                && let Some(&ino) = prior.get(&m.raw.path)
                && ino != 0
            {
                originals.insert((m.raw.root, ino), i);
            }
        }
        for i in 0..merged.len() {
            let left = &merged[i];
            if left.emitted || left.class != Class::To {
                continue;
            }
            let Some(&j) = originals.get(&(left.raw.root, left.raw.inode)) else {
                continue;
            };
            if i == j {
                continue;
            }
            let right = &merged[j];
            let Some(&old_left) = prior.get(&left.raw.path) else {
                continue;
            };
            if right.emitted || right.raw.inode != old_left || old_left == left.raw.inode {
                continue;
            }
            let parent = Path::new(&left.raw.path).parent();
            if parent.is_none() || parent != Path::new(&right.raw.path).parent() {
                continue;
            }
            let temp = merged.iter().position(|t| {
                !t.emitted
                    && t.class == Class::From
                    && t.raw.root == left.raw.root
                    && (t.raw.inode == old_left || t.raw.inode == left.raw.inode)
                    && Path::new(&t.raw.path).parent() == parent
            });
            if let Some(k) = temp {
                let (first, second) = if merged[k].raw.inode == old_left {
                    (i, j)
                } else {
                    (j, i)
                };
                let a = prior[&merged[first].raw.path];
                let b = prior[&merged[second].raw.path];
                rename(&mut out, &merged[first], &merged[k], a);
                rename(&mut out, &merged[second], &merged[first], b);
                rename(&mut out, &merged[k], &merged[second], a);
                merged[i].emitted = true;
                merged[j].emitted = true;
                merged[k].emitted = true;
            }
        }
    }
    let mut open = HashMap::new();
    for i in 0..merged.len() {
        if merged[i].emitted
            || !matches!(merged[i].class, Class::From | Class::To)
            || merged[i].raw.inode == 0
        {
            continue;
        }
        let inode = merged[i].raw.inode;
        let partner = if opts.observed.is_none() {
            if let Some(j) = open.remove(&inode) {
                merged[i].class = Class::To;
                Some(j)
            } else {
                open.insert(inode, i);
                None
            }
        } else if merged[i].class == Class::From {
            open.entry(inode).or_insert(i);
            None
        } else {
            open.remove(&inode).or_else(|| {
                ((i + 1)..merged.len()).find(|&k| {
                    let o = &merged[k];
                    !o.emitted
                        && o.class == Class::From
                        && o.raw.inode == inode
                        && o.partner.is_none()
                })
            })
        };
        if let Some(j) = partner {
            merged[i].partner = Some(j);
            merged[j].partner = Some(i);
        }
    }
    for (i, root) in roots.iter().enumerate() {
        if root_rescan[i] {
            out.push(OwnedEvent {
                root_id: i as u32,
                op: FsEventOp::MustRescan,
                path: strip(root).to_owned(),
                event_id: max_id[i],
                inode: 0,
                volume_id: 0,
                is_dir: true,
                refresh_source: true,
            });
        }
    }
    for i in 0..merged.len() {
        if merged[i].emitted {
            continue;
        }
        merged[i].emitted = true;
        let m = &merged[i];
        let dir = m.raw.flags & flag::IS_DIR != 0;
        let op = match m.class {
            Class::Skip => continue,
            Class::Created => FsEventOp::Created,
            Class::Removed => FsEventOp::Removed,
            Class::Modified => FsEventOp::Modified,
            Class::DirChanged => FsEventOp::DirChanged,
            Class::Rescan => FsEventOp::MustRescan,
            Class::From | Class::To => {
                if let Some(j) = m.partner {
                    let (a, b) = if m.class == Class::From {
                        (i, j)
                    } else {
                        (j, i)
                    };
                    let dir = (merged[a].raw.flags | merged[b].raw.flags) & flag::IS_DIR != 0;
                    out.push(make(&merged[a], FsEventOp::RenamedFrom, dir));
                    out.push(make(&merged[b], FsEventOp::RenamedTo, dir));
                    merged[a].emitted = true;
                    merged[b].emitted = true;
                    continue;
                }
                if m.class == Class::From {
                    FsEventOp::Removed
                } else {
                    FsEventOp::Created
                }
            }
        };
        let dir = match m.class {
            Class::Modified => false,
            Class::Rescan | Class::DirChanged => true,
            _ => dir,
        };
        out.push(make(m, op, dir));
    }
    out
}

/// L-02: whether the filesystem is already *ahead* of the delivered events.
///
/// Each raw event carries the inode (`fileID`) of the item it is about. For a
/// renamed path the last such inode is either still at the path (it arrived)
/// or gone (it left); a *different* inode at the path means a later event for
/// that path exists but has not been delivered yet. FSEvents can split one
/// burst over two callbacks (`NoDefer` delivers the first events at once and
/// the rest a latency later), and `build_batch` classifies with observations
/// taken *now*, so applying the first part alone pairs renames against a
/// future state: in a temp swap (`a`→`t`, `b`→`a`, `t`→`b`) delivered as
/// `[a]` + the rest, `a` looked like a create, `t` was never indexed, and the
/// file now at `b` lost the `a`→`t` hop of its lineage (1 rename, not 2).
/// The watcher holds such a batch (bounded) until the remaining events arrive.
pub fn ahead_of_events(raws: &[Raw], observed: &HashMap<String, Observation>) -> bool {
    let mut last: HashMap<&str, (u64, bool)> = HashMap::new();
    for r in raws {
        let entry = last.entry(strip(&r.path)).or_insert((0, false));
        if r.inode != 0 {
            entry.0 = r.inode;
        }
        entry.1 |= r.flags & flag::RENAMED != 0;
    }
    last.iter().any(|(path, &(inode, renamed))| {
        renamed
            && inode != 0
            && observed
                .get(*path)
                .is_some_and(|o| o.exact_name && o.inode != 0 && o.inode != inode)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Cursor {
    pub root_id: u32,
    pub dev: i32,
    pub last_id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    pub events_received: u64,
    pub filtered: u64,
    pub batches_applied: u64,
    pub events_applied: u64,
    pub coalesced: u64,
    pub renames_paired: u64,
    pub overflow_rescans: u64,
    pub apply_errors: u64,
    pub fake_applies: u64,
    pub dropped: u64,
    /// L-02: flushes deferred because the filesystem was ahead of the events.
    pub held: u64,
}

#[derive(Clone, Debug)]
pub enum HistoryEntry {
    Create(String),
    Delete(String),
    Rename(String, String),
}

pub type Apply = Box<dyn for<'a> FnMut(&[FsEvent<'a>]) -> bool + Send>;

/// Publishes committed cursor advances to the owning engine's snapshot table.
pub type CursorSink = std::sync::Arc<dyn Fn(Cursor) + Send + Sync>;

/// Retain raw events until the owner can apply them, without advancing cursors.
pub enum BatchPreparation {
    Ready(HashMap<String, u64>),
    Wait,
    Drop,
}

/// Engine-owned pre-batch filtering and indexed identities for rename pairing.
pub type PrepareBatch =
    std::sync::Arc<dyn Fn(&mut Vec<Raw>, &[String]) -> BatchPreparation + Send + Sync>;
