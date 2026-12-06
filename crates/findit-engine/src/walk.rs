//! Background walk: syscall workers and one arrival-ordered index writer.
use crate::{
    engine::Engine,
    status::{Err, IndexState},
    volumes,
};
use findit_core::{
    ignore,
    index::{self, Index, Kind},
    score::path_basename,
    text::{fold, tokenize},
};
use findit_sys::tags::{self, RawTags};
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Full,
    Reconcile,
    Populate,
}
#[derive(Debug, Clone, Default)]
pub struct Job {
    pub mode: Mode,
    pub subtree: Option<Vec<u8>>,
}

pub const IGNORE_NAMES: &[&[u8]] = &[
    b"node_modules",
    b".git",
    b".svn",
    b".hg",
    b"DerivedData",
    b"Pods",
    b".build",
    b"__pycache__",
    b".cache",
    b"Caches",
    b".Trash",
    b".npm",
    b".cargo",
    b".rustup",
    b".gradle",
    b".yarn",
    b".pnpm-store",
];
pub const PACKAGE_SUFFIXES: &[&[u8]] = &[
    b".app",
    b".bundle",
    b".framework",
    b".xcodeproj",
    b".xcworkspace",
    b".photoslibrary",
    b".dSYM",
    b".playground",
    b".rtfd",
    b".pkg",
    b".numbers",
    b".pages",
    b".key",
    b".prefPane",
    b".kext",
    b".qlgenerator",
];
pub const HOME_PREFIXES: &[&[u8]] = &[
    b"Library/Containers",
    b"Library/Group Containers",
    b"Library/Caches",
    b"Library/Logs",
    b"Library/Developer/Xcode/DerivedData",
    b"Library/CloudStorage",
];
pub const SF_DATALESS: u32 = 0x40000000;
pub const WALK_WORKERS_DEFAULT: usize = 4;
pub const MAX_WORKERS: usize = 8;
pub const BATCH_QUEUE_CAP: usize = 64;
pub const MAX_DEPTH: u32 = 128;
const PROGRESS_EVERY: u64 = 4096;
pub const UNREADABLE: u8 = 4;

pub fn flags_from_st_flags(name: &[u8], st_flags: u32) -> u8 {
    u8::from(name.first() == Some(&b'.')) | if st_flags & SF_DATALESS != 0 { 2 } else { 0 }
}
pub fn file_extension(name: &[u8]) -> &[u8] {
    match name.iter().rposition(|&c| c == b'.') {
        Some(i) if i != 0 && i + 1 < name.len() => &name[i + 1..],
        _ => b"",
    }
}
pub fn extension_allowed(inc: &[Vec<u8>], exc: &[Vec<u8>], name: &[u8]) -> bool {
    let ext = file_extension(name);
    ext.is_empty()
        || (!exc.iter().any(|x| ext.eq_ignore_ascii_case(x))
            && (inc.is_empty() || inc.iter().any(|x| ext.eq_ignore_ascii_case(x))))
}
pub fn is_package_name(name: &[u8]) -> bool {
    PACKAGE_SUFFIXES
        .iter()
        .any(|s| name.len() > s.len() && name[name.len() - s.len()..].eq_ignore_ascii_case(s))
}
pub fn is_git_generated_dir(name: &[u8]) -> bool {
    ignore::is_git_generated_dir(name)
}
pub fn gitignore_matches(text: &[u8], rel: &[u8], is_dir: bool) -> bool {
    let mut rs = ignore::RuleSet::new();
    rs.parse(text);
    rs.is_ignored(rel, is_dir)
}
fn path(bytes: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(bytes))
}
fn child(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(dir.len() + 1 + name.len());
    p.extend_from_slice(dir);
    p.push(b'/');
    p.extend_from_slice(name);
    p
}
fn parent(p: &[u8]) -> Option<&[u8]> {
    path(p).parent().map(|p| p.as_os_str().as_bytes())
}
fn find_git_root<'a>(p: &'a [u8], root: &[u8]) -> Option<&'a [u8]> {
    let root = ignore::strip_slash(root);
    let mut cur = ignore::strip_slash(p);
    if root.is_empty() {
        return None;
    }
    loop {
        if !ignore::under_root(cur, root) {
            return None;
        }
        if std::fs::symlink_metadata(path(&child(cur, b".git"))).is_ok() {
            return Some(cur);
        }
        if cur.len() == root.len() {
            return None;
        }
        cur = parent(cur)?;
    }
}
pub fn should_index_path(e: &Engine, p: &[u8]) -> bool {
    should_index_path_kind(e, p, false)
}
pub fn should_index_path_kind(e: &Engine, p: &[u8], is_dir: bool) -> bool {
    let sh = e.shared.lock().unwrap();
    should_index_path_kind_locked(e, &sh, p, is_dir)
}
pub(crate) fn should_index_path_kind_locked(
    e: &Engine,
    sh: &crate::engine::Shared,
    p: &[u8],
    is_dir: bool,
) -> bool {
    let cfg = e.config.lock().unwrap();
    let root_len = cfg
        .roots
        .iter()
        .map(|r| ignore::strip_slash(r))
        .filter(|r| ignore::under_root(p, r))
        .map(<[u8]>::len)
        .max()
        .unwrap_or(0);
    if root_len == 0 {
        return false;
    }
    let git = find_git_root(p, &p[..root_len]);
    let mut end = root_len;
    while end < p.len() {
        let start = end + usize::from(p[end] == b'/');
        if start == p.len() {
            break;
        }
        end = p[start..]
            .iter()
            .position(|&b| b == b'/')
            .map_or(p.len(), |n| start + n);
        let comp = &p[start..end];
        let prefix = &p[..end];
        let leaf = end == p.len();
        let dir = !leaf || is_dir;
        if (comp.first() == Some(&b'.') && !cfg.index_hidden_files)
            || IGNORE_NAMES.contains(&comp)
            || cfg.exclude_names.iter().any(|n| n == comp)
            || cfg.exclude_paths.iter().any(|n| n == prefix)
        {
            return false;
        }
        if let Some(gr) = git
            && end > gr.len()
            && ignore::under_root(prefix, gr)
            && ((dir && is_git_generated_dir(comp))
                || ignore::git_path_ignored(gr, &p[gr.len() + 1..end], dir))
        {
            return false;
        }
        if !leaf && is_package_name(comp) {
            return false;
        }
        if sh.extra.ignore.is_ignored(&p[root_len + 1..end], dir)
            || e.root_ignores.is_ignored(prefix, dir)
            || e.root_ignores
                .ignored_by_nested(prefix, &p[..root_len], dir)
        {
            return false;
        }
        if leaf
            && (!is_dir || is_package_name(comp))
            && !extension_allowed(&cfg.include_exts, &cfg.exclude_exts, comp)
        {
            return false;
        }
    }
    true
}

struct Queue<T> {
    state: Mutex<(VecDeque<T>, bool)>,
    not_empty: Condvar,
    not_full: Condvar,
    cap: usize,
}
impl<T> Queue<T> {
    fn new(cap: usize) -> Self {
        Self {
            state: Mutex::new((VecDeque::new(), false)),
            not_empty: Condvar::new(),
            not_full: Condvar::new(),
            cap,
        }
    }
    fn push(&self, item: T) -> bool {
        let mut s = self.state.lock().unwrap();
        while !s.1 && s.0.len() >= self.cap {
            s = self.not_full.wait(s).unwrap();
        }
        if s.1 {
            return false;
        }
        s.0.push_back(item);
        self.not_empty.notify_one();
        true
    }
    fn pop(&self) -> Option<T> {
        let mut s = self.state.lock().unwrap();
        while !s.1 && s.0.is_empty() {
            s = self.not_empty.wait(s).unwrap();
        }
        let v = s.0.pop_front();
        self.not_full.notify_one();
        v
    }
    fn close(&self) {
        self.state.lock().unwrap().1 = true;
        self.not_empty.notify_all();
        self.not_full.notify_all();
    }
    fn drain(&self) {
        self.state.lock().unwrap().0.clear();
    }
}
struct IgnoreNode {
    dir: Vec<u8>,
    rules: ignore::RuleSet,
    next: Option<Arc<IgnoreNode>>,
}
fn chain_ignores(mut n: Option<&IgnoreNode>, p: &[u8], dir: bool) -> bool {
    while let Some(node) = n {
        if p.len() > node.dir.len() + 1
            && ignore::under_root(p, &node.dir)
            && node.rules.is_ignored(&p[node.dir.len() + 1..], dir)
        {
            return true;
        }
        n = node.next.as_deref();
    }
    false
}
fn read_ignore(dir: &[u8], next: Option<Arc<IgnoreNode>>) -> Option<Arc<IgnoreNode>> {
    let p = child(dir, b".finditignore");
    std::fs::symlink_metadata(path(&p)).ok()?;
    let body = read_small(&p)?;
    let mut rules = ignore::RuleSet::new();
    rules.parse(&body);
    (!rules.is_empty()).then(|| {
        Arc::new(IgnoreNode {
            dir: dir.to_vec(),
            rules,
            next,
        })
    })
}
fn read_small(p: &[u8]) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut body = Vec::new();
    std::fs::File::open(path(p))
        .ok()?
        .take((1 << 20) + 1)
        .read_to_end(&mut body)
        .ok()?;
    (body.len() <= 1 << 20).then_some(body)
}
struct DirTask {
    path: Vec<u8>,
    id: u32,
    depth: u32,
    tri: Vec<u32>,
    bi: Vec<u16>,
    root_len: usize,
    repo_id: u32,
    git_root: Vec<u8>,
    ignores: Option<Arc<IgnoreNode>>,
}
struct Entry {
    name_off: u32,
    name_len: u32,
    kind: Kind,
    flags: u8,
    size: u64,
    mtime_ns: i64,
    inode: u64,
    hash: u64,
    tri_off: u32,
    tri_len: u32,
    bi_off: u32,
    bi_len: u32,
    tags: RawTags,
    child_tri: Vec<u32>,
    child_bi: Vec<u16>,
}
struct Listed {
    off: u32,
    len: u32,
    dir: bool,
    file: bool,
    symlink: bool,
}
struct Batch {
    task: DirTask,
    entries: Vec<Entry>,
    /// All entry names, packed. Offsets in `Entry` and `Listed` point here.
    names: Vec<u8>,
    tri: Vec<u32>,
    bi: Vec<u16>,
    open_failed: bool,
    has_git: bool,
    extra: Option<Arc<IgnoreNode>>,
}
struct Shared<'a> {
    e: &'a Engine,
    tasks: Queue<DirTask>,
    batches: Queue<Batch>,
    outstanding: AtomicUsize,
}
struct WalkState {
    mode: Mode,
    seen: Vec<bool>,
    start_count: u32,
    seeds: Vec<u32>,
    changed: u64,
    added: u64,
    /// Folders listed but not descended (depth limit) in this walk.
    depth_limited: u32,
}
/// `fstatat(dirfd, name, AT_SYMLINK_NOFOLLOW)` like `walk.zig:451`: relative to
/// the open directory, so the kernel does not re-resolve the full path for
/// every entry. `(size, mtime_ns, inode, flags)`.
fn metadata_at(dir: &impl std::os::fd::AsFd, name: &[u8]) -> Option<(u64, i64, u64, u8)> {
    let st = rustix::fs::statat(
        dir,
        std::ffi::OsStr::from_bytes(name),
        rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
    )
    .ok()?;
    #[cfg(target_os = "macos")]
    let flags = st.st_flags;
    #[cfg(not(target_os = "macos"))]
    let flags = 0;
    #[allow(clippy::unnecessary_cast)]
    let (size, sec, nsec, ino) = (
        st.st_size.max(0) as u64,
        st.st_mtime as i64,
        st.st_mtime_nsec as i64,
        st.st_ino as u64,
    );
    Some((
        size,
        sec.wrapping_mul(1_000_000_000).wrapping_add(nsec),
        ino,
        flags_from_st_flags(name, flags),
    ))
}
fn worker(sh: &Shared<'_>) {
    while let Some(task) = sh.tasks.pop() {
        let batch = process(sh, task);
        if !sh.batches.push(batch) {
            sh.outstanding.fetch_sub(1, Ordering::AcqRel);
        }
    }
}
/// Longest path handed to one `openat` (macOS `PATH_MAX` is 1024 bytes).
pub(crate) const OPEN_CHUNK: usize = 1000;

/// Opens directory `path` for listing, refusing a symlink in its last
/// component. Paths at or over `PATH_MAX` (legal on APFS, reachable only
/// relatively) are opened one `openat` per chunk of components, so deep
/// trees are listed instead of failing with `ENAMETOOLONG` (M2-108).
pub(crate) fn open_dir(path: &[u8]) -> rustix::io::Result<rustix::fd::OwnedFd> {
    use rustix::fs::{CWD, Mode, OFlags, openat};
    let last = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    if path.len() < OPEN_CHUNK {
        return openat(CWD, std::ffi::OsStr::from_bytes(path), last, Mode::empty());
    }
    let mid = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let mut fd: Option<rustix::fd::OwnedFd> = None;
    let mut rest = path;
    while !rest.is_empty() {
        // Cut at the last '/' that keeps this chunk under OPEN_CHUNK.
        let (chunk, tail) = if rest.len() < OPEN_CHUNK {
            (rest, &b""[..])
        } else {
            let cut = rest[..OPEN_CHUNK]
                .iter()
                .rposition(|&c| c == b'/')
                .filter(|&i| i > 0)
                .ok_or(rustix::io::Errno::NAMETOOLONG)?;
            (&rest[..cut], &rest[cut + 1..])
        };
        let flags = if tail.is_empty() { last } else { mid };
        let name = std::ffi::OsStr::from_bytes(chunk);
        let next = match &fd {
            None => openat(CWD, name, flags, Mode::empty())?,
            Some(dir) => openat(dir, name, flags, Mode::empty())?,
        };
        fd = Some(next);
        rest = tail;
    }
    fd.ok_or(rustix::io::Errno::NOENT)
}

fn process(sh: &Shared<'_>, task: DirTask) -> Batch {
    let mut b = Batch {
        task,
        entries: Vec::new(),
        names: Vec::new(),
        tri: Vec::new(),
        bi: Vec::new(),
        open_failed: false,
        has_git: false,
        extra: None,
    };
    // One syscall opens the directory and refuses a symlink that replaced it
    // after it was queued (`O_NOFOLLOW | O_DIRECTORY`); `fstatat` for every
    // entry and the listing both use this handle, like `walk.zig`'s `openDir`.
    let dirfd = open_dir(&b.task.path).ok().map(std::fs::File::from);
    #[cfg(target_os = "macos")]
    let listing = dirfd.and_then(|d| findit_sys::directory::DirectoryReader::new(d).ok());
    #[cfg(not(target_os = "macos"))]
    let listing = dirfd
        .as_ref()
        .and_then(|d| rustix::fs::Dir::read_from(d).ok());
    let Some(mut listing) = listing else {
        b.open_failed = true;
        return b;
    };
    let mut listed = Vec::new();
    let mut has_findit = false;
    let mut has_gitignore = false;
    loop {
        #[cfg(target_os = "macos")]
        let next = listing.next_entry().transpose();
        #[cfg(not(target_os = "macos"))]
        let next = listing.next();
        let Some(item) = next else { break };
        if sh.e.stopping() {
            break;
        }
        let item = match item {
            Ok(v) => v,
            Err(err) => {
                crate::log_warn!(
                    "iterate failed under {}: {err}",
                    String::from_utf8_lossy(&b.task.path)
                );
                break;
            }
        };
        let name = item.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        let off = b.names.len() as u32;
        b.names.extend_from_slice(name);
        #[cfg(target_os = "macos")]
        let (dir, file, symlink) = (item.is_dir(), item.is_file(), item.is_symlink());
        #[cfg(not(target_os = "macos"))]
        let (dir, file, symlink) = {
            let ty = item.file_type();
            (ty.is_dir(), ty.is_file(), ty.is_symlink())
        };
        b.has_git |= name == b".git";
        has_findit |= name == b".finditignore";
        has_gitignore |= name == b".gitignore";
        listed.push(Listed {
            off,
            len: name.len() as u32,
            dir,
            file,
            symlink,
        });
    }
    #[cfg(target_os = "macos")]
    let dirfd = Some(&listing);
    let git = if b.has_git {
        &b.task.path
    } else {
        &b.task.git_root
    };
    if b.has_git {
        let body = if has_gitignore {
            read_small(&child(&b.task.path, b".gitignore")).unwrap_or_default()
        } else {
            Vec::new()
        };
        ignore::note_git_repo(&b.task.path, &body);
    }
    if b.task.path.len() == b.task.root_len {
        if !has_findit {
            ignore::hint_absent(&child(ignore::strip_slash(&b.task.path), b".finditignore"));
        }
        sh.e.root_ignores.reload(&b.task.path);
    } else if has_findit {
        b.extra = read_ignore(&b.task.path, b.task.ignores.clone());
    }
    let nodes = b.extra.as_deref().or(b.task.ignores.as_deref());
    let cfg = sh.e.config.lock().unwrap().clone();
    // Snapshot per directory, without competing with the index writer while
    // the global ignore policy has always been empty.
    let global_ignore = sh.e.global_ignore_snapshot();
    let mut path_buf = [0u8; 8192];
    for item in listed {
        if sh.e.stopping() {
            break;
        }
        let name = &b.names[item.off as usize..item.off as usize + item.len as usize];
        sh.e.files_seen.fetch_add(1, Ordering::Relaxed);
        let dir = item.dir;
        if (name.first() == Some(&b'.') && !cfg.index_hidden_files)
            || IGNORE_NAMES.contains(&name)
            || cfg.exclude_names.iter().any(|n| n.as_slice() == name)
        {
            continue;
        }
        let n = b.task.path.len() + 1 + name.len();
        let mut owned = Vec::new();
        let use_owned = n > path_buf.len();
        if use_owned {
            owned = child(&b.task.path, name);
        } else {
            path_buf[..b.task.path.len()].copy_from_slice(&b.task.path);
            path_buf[b.task.path.len()] = b'/';
            path_buf[b.task.path.len() + 1..n].copy_from_slice(name);
        }
        let full: &[u8] = if use_owned { &owned } else { &path_buf[..n] };
        if !git.is_empty()
            && ((dir && is_git_generated_dir(name))
                || (ignore::under_root(full, git)
                    && ignore::git_path_ignored(git, &full[git.len() + 1..], dir)))
        {
            continue;
        }
        let root_len = b.task.root_len.min(b.task.path.len());
        if full.len() > root_len + 1
            && ((!global_ignore.is_empty() && global_ignore.is_ignored(&full[root_len + 1..], dir))
                || sh
                    .e
                    .root_ignores
                    .is_ignored_at_root(full, &full[..root_len], dir)
                || chain_ignores(nodes, full, dir))
        {
            continue;
        }
        let mut kind = if dir {
            Kind::Dir
        } else if item.file {
            Kind::File
        } else if item.symlink {
            Kind::Symlink
        } else {
            continue;
        };
        if kind == Kind::Dir {
            if is_package_name(name) {
                kind = Kind::Package;
            } else if cfg.exclude_paths.iter().any(|p| p.as_slice() == full) {
                continue;
            }
        }
        if matches!(kind, Kind::File | Kind::Package)
            && !extension_allowed(&cfg.include_exts, &cfg.exclude_exts, name)
        {
            continue;
        }
        let (size, mtime_ns, inode, flags) = dirfd
            .as_ref()
            .and_then(|d| metadata_at(d, name))
            .unwrap_or((0, 0, 0, flags_from_st_flags(name, 0) | UNREADABLE));
        let tags = if cfg.index_tags {
            tags::read(full)
        } else {
            RawTags::default()
        };
        let tri_off = b.tri.len() as u32;
        let bi_off = b.bi.len() as u32;
        let mut fold_buf = [0; 1024];
        tokenize::emit_keys(fold::fold(&mut fold_buf, name), true, &mut b.tri, &mut b.bi);
        let mut tokens = tokenize::TokenIter::init(name);
        let mut token_buf = [0; 512];
        while let Some(token) = tokens.next_token() {
            let folded = fold::fold(&mut token_buf, token);
            tokenize::emit_keys(folded, folded.len() == 2, &mut b.tri, &mut b.bi);
        }
        tokenize::emit_acronym_keys(&mut b.tri, name);
        dedup_tail(&mut b.tri, tri_off as usize);
        dedup_tail(&mut b.bi, bi_off as usize);
        let (child_tri, child_bi) = if kind == Kind::Dir {
            owned_child_keys(&b.task.tri, &b.task.bi, name)
        } else {
            (Vec::new(), Vec::new())
        };
        b.entries.push(Entry {
            hash: index::child_path_hash(&b.task.path, name),
            name_off: item.off,
            name_len: item.len,
            kind,
            flags,
            size,
            mtime_ns,
            inode,
            tri_off,
            tri_len: b.tri.len() as u32 - tri_off,
            bi_off,
            bi_len: b.bi.len() as u32 - bi_off,
            tags,
            child_tri,
            child_bi,
        });
    }
    b
}
fn dedup_tail<T: Copy + Ord>(v: &mut Vec<T>, start: usize) {
    v[start..].sort_unstable();
    let mut w = start;
    for r in start..v.len() {
        if w == start || v[r] != v[w - 1] {
            v[w] = v[r];
            w += 1;
        }
    }
    v.truncate(w);
}

fn owned_child_keys(tri: &[u32], bi: &[u16], name: &[u8]) -> (Vec<u32>, Vec<u16>) {
    let mut tri_out = tri.to_vec();
    let mut bi_out = bi.to_vec();
    tokenize::emit_token_keys(name, &mut tri_out, &mut bi_out);
    tri_out.sort_unstable();
    tri_out.dedup();
    bi_out.sort_unstable();
    bi_out.dedup();
    (tri_out, bi_out)
}

fn child_keys(idx: &mut Index, tri: &[u32], bi: &[u16], name: &[u8]) -> (Vec<u32>, Vec<u16>) {
    idx.clear_scratch();
    idx.tri_scratch.extend_from_slice(tri);
    idx.bi_scratch.extend_from_slice(bi);
    idx.emit_token_keys(name);
    idx.tri_scratch.sort_unstable();
    idx.tri_scratch.dedup();
    idx.bi_scratch.sort_unstable();
    idx.bi_scratch.dedup();
    let out = (idx.tri_scratch.clone(), idx.bi_scratch.clone());
    idx.clear_scratch();
    out
}
fn seed_root(sh: &Shared<'_>, w: &mut WalkState, root: &[u8]) -> bool {
    if let Err(err) = std::fs::read_dir(path(root)) {
        if volumes::root_unavailable(sh.e, root) {
            return false;
        }
        sh.e.set_error(Err::Io);
        sh.e.set_message(&format!(
            "cannot open root {}: {}",
            String::from_utf8_lossy(root),
            zig_io_error(&err)
        ));
        return false;
    }
    let abs = std::fs::canonicalize(path(root))
        .map(|p| p.as_os_str().as_bytes().to_vec())
        .unwrap_or_else(|_| root.to_vec());
    volumes::note_root(sh.e, root);
    let mut s = sh.e.shared.lock().unwrap();
    let idx = &mut s.index;
    let id = if let Some(id) = idx.lookup_path(&abs) {
        if id <= w.start_count {
            w.seen[id as usize] = true;
        }
        id
    } else {
        // `dir.stat()` in walk.zig:940 follows the root (it is an open dir).
        let (size, mtime) = std::fs::metadata(path(root))
            .map(|m| {
                (
                    m.size(),
                    m.mtime()
                        .wrapping_mul(1_000_000_000)
                        .wrapping_add(m.mtime_nsec()),
                )
            })
            .unwrap_or((0, 0));
        idx.add_record(0, &abs, Kind::Dir, 0, size, mtime)
    };
    w.seeds.push(id);
    sh.e.record_count.store(idx.live_count(), Ordering::Release);
    let (tri, bi) = child_keys(idx, &[], &[], path_basename(&abs));
    drop(s);
    sh.outstanding.fetch_add(1, Ordering::AcqRel);
    sh.tasks.push(DirTask {
        root_len: abs.len(),
        path: abs,
        id,
        depth: 0,
        tri,
        bi,
        repo_id: 0,
        git_root: Vec::new(),
        ignores: None,
    })
}
fn zig_io_error(err: &std::io::Error) -> &'static str {
    match err.kind() {
        std::io::ErrorKind::NotFound => "FileNotFound",
        std::io::ErrorKind::PermissionDenied => "AccessDenied",
        std::io::ErrorKind::NotADirectory => "NotDir",
        _ => "Unexpected",
    }
}
fn seed_subtree(sh: &Shared<'_>, w: &mut WalkState, p: &[u8]) -> bool {
    if volumes::is_offline_path(sh.e, p) {
        return false;
    }
    let mut s = sh.e.shared.lock().unwrap();
    let idx = &mut s.index;
    let Some(id) = idx.lookup_path(p) else {
        return false;
    };
    let Some(r) = idx.get(id) else {
        return false;
    };
    if r.kind != Kind::Dir {
        return false;
    }
    if id <= w.start_count {
        w.seen[id as usize] = true;
    }
    w.seeds.push(id);
    idx.clear_scratch();
    idx.emit_ancestor_token_keys(id);
    idx.tri_scratch.sort_unstable();
    idx.tri_scratch.dedup();
    idx.bi_scratch.sort_unstable();
    idx.bi_scratch.dedup();
    let tri = idx.tri_scratch.clone();
    let bi = idx.bi_scratch.clone();
    idx.clear_scratch();
    let mut root = id;
    while let Some(r) = idx.get_raw(root) {
        if r.parent_id == 0 {
            break;
        }
        root = r.parent_id;
    }
    let root = idx.path_alloc(root).unwrap_or_default();
    drop(s);
    if !root.is_empty() {
        sh.e.root_ignores.reload(&root);
    }
    let p = ignore::strip_slash(p);
    let git_root = find_git_root(p, &root).unwrap_or(b"").to_vec();
    let mut ignores = None;
    let mut cur = parent(p);
    while let Some(dir) = cur {
        if dir.len() <= root.len() || !ignore::under_root(dir, &root) {
            break;
        }
        if let Some(n) = read_ignore(dir, ignores.clone()) {
            ignores = Some(n);
        }
        cur = parent(dir);
    }
    sh.outstanding.fetch_add(1, Ordering::AcqRel);
    sh.tasks.push(DirTask {
        path: p.to_vec(),
        id,
        depth: 0,
        tri,
        bi,
        root_len: root.len(),
        repo_id: r.repo_id,
        git_root,
        ignores,
    })
}
struct Progress {
    since: u64,
    last: Option<Instant>,
    dirs: u64,
}
impl Progress {
    /// `walk.zig:585-591` cadence check: every `PROGRESS_EVERY` entries and
    /// at most once per 200 ms. Split from `fire` so the indexer only releases
    /// `Engine.shared` when a callback is actually due (`fill_status` takes it).
    fn due(&mut self, force: bool) -> bool {
        self.since += 1;
        if !force && self.since < PROGRESS_EVERY {
            return false;
        }
        self.since = 0;
        if !force && self.last.is_some_and(|t| t.elapsed().as_millis() < 200) {
            return false;
        }
        self.last = Some(Instant::now());
        true
    }

    fn fire(&self, e: &Engine) {
        if let Some(cb) = &e.status_cb {
            cb(&e.status());
        }
    }

    fn notify(&mut self, e: &Engine, force: bool) {
        if self.due(force) {
            self.fire(e);
        }
    }
}
fn index_batch(
    sh: &Shared<'_>,
    w: &mut WalkState,
    mut b: Batch,
    progress: &mut Progress,
) -> Vec<DirTask> {
    progress.dirs += 1;
    let mut children = Vec::new();
    let index_tags = sh.e.config.lock().unwrap().index_tags;
    let mut s = sh.e.shared.lock().unwrap();
    let task = b.task;
    if b.open_failed {
        if let Some(r) = s.index.get(task.id) {
            // Counted once per directory while flagged, not once per visit.
            if r.flags & UNREADABLE == 0 {
                s.delta.touch();
                sh.e.dirs_unreadable.fetch_add(1, Ordering::Relaxed);
            }
            if let Some(r) = s.index.get_mut(task.id) {
                r.flags |= UNREADABLE;
            }
        }
        return children;
    }
    if s.index
        .get(task.id)
        .is_some_and(|r| r.flags & UNREADABLE != 0)
    {
        s.index.get_mut(task.id).unwrap().flags &= !UNREADABLE;
        s.delta.touch();
        // Writers hold `shared` here; the root-walk recount fixes any drift.
        if sh.e.dirs_unreadable.load(Ordering::Acquire) > 0 {
            sh.e.dirs_unreadable.fetch_sub(1, Ordering::AcqRel);
        }
    }
    let mut rid = if b.has_git {
        s.repo.register(task.id)
    } else {
        task.repo_id
    };
    if rid != task.repo_id
        && let Some(r) = s.index.get_mut(task.id)
    {
        r.repo_id = rid;
    }
    let mut path_buf = [0u8; 8192];
    for i in 0..b.entries.len() {
        if i != 0 && i.is_multiple_of(512) {
            s = sh.e.yield_to_search(s);
            // A search changes no records, but another writer may also get
            // the released lock. Never attach children using a retired path.
            let Some(parent) = s.index.get(task.id) else {
                break;
            };
            let current_path = s.index.path_alloc(task.id).ok();
            if current_path.as_deref() != Some(task.path.as_slice()) {
                if let Some(path) = current_path {
                    sh.e.enqueue_rescan(&mut s, &path);
                }
                break;
            }
            rid = parent.repo_id;
        }
        let (
            name_off,
            name_len,
            tri_off,
            tri_len,
            bi_off,
            bi_len,
            kind,
            flags,
            size,
            mtime_ns,
            inode,
            hash,
            tags,
            pre_tri,
            pre_bi,
        ) = {
            let en = &mut b.entries[i];
            (
                en.name_off as usize,
                en.name_len as usize,
                en.tri_off as usize,
                en.tri_len as usize,
                en.bi_off as usize,
                en.bi_len as usize,
                en.kind,
                en.flags,
                en.size,
                en.mtime_ns,
                en.inode,
                en.hash,
                en.tags,
                std::mem::take(&mut en.child_tri),
                std::mem::take(&mut en.child_bi),
            )
        };
        let name = &b.names[name_off..name_off + name_len];
        let tri = &b.tri[tri_off..tri_off + tri_len];
        let bi = &b.bi[bi_off..bi_off + bi_len];
        let n = task.path.len() + 1 + name.len();
        let mut owned = Vec::new();
        let use_owned = n > path_buf.len();
        if use_owned {
            owned = child(&task.path, name);
        } else {
            path_buf[..task.path.len()].copy_from_slice(&task.path);
            path_buf[task.path.len()] = b'/';
            path_buf[task.path.len() + 1..n].copy_from_slice(name);
        }
        let full: &[u8] = if use_owned { &owned } else { &path_buf[..n] };
        let mut id = 0;
        if let Some(existing) = s.index.lookup_hashed(hash, full)
            && let Some(r) = s.index.get(existing)
        {
            if r.kind != kind {
                s.index.tombstone(existing);
                w.changed += 1;
            } else {
                if existing <= w.start_count {
                    w.seen[existing as usize] = true;
                }
                if r.size != size || r.mtime_ns != mtime_ns || r.flags != flags || r.inode != inode
                {
                    let r = s.index.get_mut(existing).unwrap();
                    r.size = size;
                    r.mtime_ns = mtime_ns;
                    r.flags = flags;
                    r.inode = inode;
                    if matches!(kind, Kind::File | Kind::Package) {
                        s.index.push_recent(existing, mtime_ns);
                    }
                    w.changed += 1;
                    s.delta.stats.updates += 1;
                    s.delta.touch();
                }
                if r.repo_id != rid {
                    s.index.get_mut(existing).unwrap().repo_id = rid;
                    s.delta.touch();
                }
                id = existing;
            }
        }
        if id == 0 {
            id = s
                .index
                .add_record_full(task.id, name, kind, flags, size, mtime_ns, inode, hash);
            s.index
                .add_postings_merged(id, &task.tri, tri, &task.bi, bi);
            if s.index.token_set.is_some() {
                s.index.track_tokens(name);
            }
            if rid != 0 {
                s.index.get_mut(id).unwrap().repo_id = rid;
            }
            w.added += 1;
            if w.mode != Mode::Full {
                w.changed += 1;
                s.delta.stats.inserts += 1;
                s.delta.touch();
            }
        }
        if index_tags {
            s.tags.put(id, &tags);
        }
        if rid != 0 && kind == Kind::File {
            s.repo.note_mtime(rid, mtime_ns);
        }
        sh.e.record_count
            .store(s.index.live_count(), Ordering::Release);
        sh.e.files_indexed.fetch_add(1, Ordering::Relaxed);
        // `fill_status` takes `shared`; release it only when a callback is due.
        if progress.due(false) {
            drop(s);
            progress.fire(sh.e);
            s = sh.e.shared.lock().unwrap();
        }
        if kind == Kind::Dir && task.depth < MAX_DEPTH {
            let (child_tri, child_bi) = (pre_tri, pre_bi);
            children.push(DirTask {
                path: full.to_vec(),
                id,
                depth: task.depth + 1,
                tri: child_tri,
                bi: child_bi,
                root_len: task.root_len,
                repo_id: rid,
                git_root: if b.has_git {
                    task.path.clone()
                } else {
                    task.git_root.clone()
                },
                ignores: b.extra.clone().or_else(|| task.ignores.clone()),
            });
        } else if kind == Kind::Dir {
            // Listed but not descended: reported, never silent (M2-108).
            w.depth_limited += 1;
        }
    }
    children
}
fn sweep_unseen(sh: &Shared<'_>, w: &WalkState) -> u32 {
    #[cfg(test)]
    sh.e.sweep_unseen_calls.fetch_add(1, Ordering::Relaxed);
    let seeds: Vec<_> = w
        .seeds
        .iter()
        .copied()
        .filter(|&id| {
            let p =
                sh.e.shared
                    .lock()
                    .unwrap()
                    .index
                    .path_alloc(id)
                    .unwrap_or_default();
            p.is_empty() || !volumes::is_offline_path(sh.e, &p)
        })
        .collect();
    let mut s = sh.e.shared.lock().unwrap();
    let mut removed = 0;
    for id in 1..=w.start_count {
        if id > 1 && (id - 1).is_multiple_of(4096) {
            s = sh.e.yield_to_search(s);
        }
        if !w.seen[id as usize]
            && s.index.get(id).is_some()
            && seeds.iter().any(|&seed| s.index.is_descendant(id, seed))
        {
            s.index.tombstone(id);
            removed += 1;
        }
    }
    if removed > 0 {
        s.delta.stats.tombstones += removed;
        s.delta.touch();
        s.delta.stats.ops_since_compact += removed - 1;
        sh.e.record_count
            .store(s.index.live_count(), Ordering::Release);
    }
    removed
}
pub fn run(e: Arc<Engine>) {
    {
        let job = e.walk_lock.lock().unwrap();
        run_job(&e, &job);
    }
    e.walk_active.fetch_sub(1, Ordering::AcqRel);
}
pub fn run_job(e: &Arc<Engine>, job: &Job) {
    crate::overlap::begin(e, job.subtree.as_deref(), job.mode == Mode::Full);
    e.walk_settled.store(false, Ordering::Release);
    let timer = Instant::now();
    let prev = e.get_state();
    e.set_state(if job.mode == Mode::Full {
        IndexState::Walking
    } else {
        IndexState::Refreshing
    });
    e.set_message(if job.mode == Mode::Full {
        "walking"
    } else {
        "reconciling"
    });
    let sh = Shared {
        e,
        tasks: Queue::new(usize::MAX),
        batches: Queue::new(BATCH_QUEUE_CAP),
        outstanding: AtomicUsize::new(0),
    };
    let start_count = if job.mode == Mode::Reconcile {
        e.shared.lock().unwrap().index.count()
    } else {
        0
    };
    let mut w = WalkState {
        mode: job.mode,
        seen: if job.mode == Mode::Populate {
            Vec::new()
        } else {
            vec![false; start_count as usize + 1]
        },
        start_count,
        seeds: Vec::new(),
        changed: 0,
        added: 0,
        depth_limited: 0,
    };
    let any_ok = if let Some(p) = &job.subtree {
        seed_subtree(&sh, &mut w, p)
    } else {
        let mut ok = false;
        for root in e.roots() {
            ok |= seed_root(&sh, &mut w, &root);
        }
        ok
    };
    let mut progress = Progress {
        since: 0,
        last: None,
        dirs: 0,
    };
    let mut n_workers = 0;
    std::thread::scope(|scope| {
        let mut threads = Vec::new();
        if any_ok {
            let detected = WALK_WORKERS_DEFAULT.min(
                std::thread::available_parallelism()
                    .map_or(4, usize::from)
                    .max(2),
            );
            let want = crate::env::walk_workers_override()
                .unwrap_or(detected)
                .min(MAX_WORKERS);
            for _ in 0..want {
                let shared = &sh;
                match std::thread::Builder::new()
                    .stack_size(1 << 20)
                    .spawn_scoped(scope, move || worker(shared))
                {
                    Ok(t) => threads.push(t),
                    Err(_) => break,
                }
            }
        }
        n_workers = threads.len();
        if n_workers > 0 {
            while sh.outstanding.load(Ordering::Acquire) > 0 && !e.stopping() {
                let Some(b) = sh.batches.pop() else { break };
                let children = index_batch(&sh, &mut w, b, &mut progress);
                sh.outstanding.fetch_add(children.len(), Ordering::AcqRel);
                for t in children {
                    if !sh.tasks.push(t) {
                        sh.outstanding.fetch_sub(1, Ordering::AcqRel);
                    }
                }
                if sh.outstanding.fetch_sub(1, Ordering::AcqRel) == 1 {
                    break;
                }
            }
        }
        sh.tasks.close();
        sh.batches.close();
        for t in threads {
            let _ = t.join();
        }
    });
    sh.tasks.drain();
    sh.batches.drain();
    let ns = timer.elapsed().as_nanos() as u64;
    e.walk_ns.store(ns, Ordering::Release);
    let removed = if job.mode == Mode::Reconcile && any_ok && !e.stopping() {
        sweep_unseen(&sh, &w)
    } else {
        0
    };
    // rfrust L4: the count is per scan, not cumulative over the process: a
    // completed root walk sets it exactly; a subtree rescan cannot see the
    // rest of the tree, so it only raises it.
    if !e.stopping() && any_ok {
        if job.subtree.is_none() {
            e.dirs_depth_limited
                .store(w.depth_limited, Ordering::Release);
        } else {
            e.dirs_depth_limited
                .fetch_max(w.depth_limited, Ordering::AcqRel);
        }
    }
    // L-09: re-check every path a live event touched while this walk ran.
    crate::overlap::finish(e, any_ok && !e.stopping(), job.subtree.is_none());
    {
        let mut s = e.shared.lock().unwrap();
        e.resolve_opened(&mut s);
        if !e.stopping() && (job.mode != Mode::Populate || w.added > 10_000) {
            for p in s.index.tri.values_mut() {
                p.shrink_to_fit();
            }
            for p in s.index.bi.values_mut() {
                p.shrink_to_fit();
            }
        }
        if !e.stopping() {
            s.index.clear_scratch();
        }
    }
    if e.stopping() {
        e.set_message("walk stopped");
        e.set_state(if any_ok {
            IndexState::Ready
        } else {
            IndexState::Error
        });
    } else if any_ok {
        // `walk.zig:1203` then `:1211`: READY and the walk-done message, then compact.
        e.set_state(IndexState::Ready);
        let count = e.record_count.load(Ordering::Acquire);
        // M2-104 bug 4: unreadable folders are counted exactly after a root
        // walk and reported, never skipped silently.
        let unreadable = if job.subtree.is_none() {
            let (n, sample) = e.unreadable_dirs(3);
            e.dirs_unreadable.store(n, Ordering::Release);
            if n > 0 {
                let shown: Vec<String> = sample
                    .iter()
                    .map(|p| String::from_utf8_lossy(p).into_owned())
                    .collect();
                crate::log_warn!(
                    "walk: {n} folder(s) could not be read (permission denied); their contents are not indexed: {}{}",
                    shown.join(", "),
                    if n as usize > shown.len() {
                        ", …"
                    } else {
                        ""
                    }
                );
            }
            n
        } else {
            e.dirs_unreadable.load(Ordering::Acquire)
        };
        let deep = e.dirs_depth_limited.load(Ordering::Acquire);
        if deep > 0 {
            crate::log_warn!(
                "walk: {deep} folder(s) are deeper than {MAX_DEPTH} levels; they are listed but their contents are not indexed"
            );
        }
        let skipped = if unreadable > 0 {
            format!("; {unreadable} unreadable folders skipped")
        } else {
            String::new()
        };
        if job.mode == Mode::Full {
            e.set_message(&format!(
                "indexed {count} entries ({} dirs) in {} ms{skipped}",
                progress.dirs,
                ns / 1_000_000
            ));
            crate::log_info!(
                "walk done: {count} entries, {} dirs, {} ms, {n_workers} workers",
                progress.dirs,
                ns / 1_000_000
            );
        } else {
            e.set_message(&format!(
                "reconciled {count} entries: {} changed, {removed} removed in {} ms{skipped}",
                w.changed,
                ns / 1_000_000
            ));
            crate::log_info!(
                "reconcile done: {} dirs, {} changed, {removed} removed, {} ms",
                progress.dirs,
                w.changed,
                ns / 1_000_000
            );
        }
        e.on_walk_done(job);
        progress.notify(e, true);
    } else if job.mode != Mode::Full && job.subtree.is_some() {
        e.set_state(prev);
    } else {
        e.set_state(IndexState::Error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn extension_policy() {
        assert_eq!(file_extension(b".gitignore"), b"");
        assert_eq!(file_extension(b"a.tar.gz"), b"gz");
        assert!(extension_allowed(&[b"rs".to_vec()], &[], b"README"));
        assert!(!extension_allowed(&[], &[b"RS".to_vec()], b"a.rs"));
    }
    #[test]
    fn packages_and_flags() {
        assert!(is_package_name(b"Foo.APP"));
        assert!(!is_package_name(b".app"));
        assert_eq!(flags_from_st_flags(b".foo", SF_DATALESS), 3);
    }
    #[test]
    fn queue_close_drains() {
        let q = Queue::new(2);
        assert!(q.push(1));
        q.close();
        assert!(!q.push(2));
        assert_eq!(q.pop(), Some(1));
        assert_eq!(q.pop(), None);
        q.drain();
    }
    #[test]
    fn gitignore_last_match_wins() {
        assert!(!gitignore_matches(
            b"*.txt\n!keep.txt\n",
            b"keep.txt",
            false
        ));
        assert!(gitignore_matches(b"*.txt\n", b"other.txt", false));
    }
}
