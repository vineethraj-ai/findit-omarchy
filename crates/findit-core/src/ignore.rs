//! `.finditignore` and `.gitignore` rule parser/matcher (`engine/src/ignorefile.zig`)
//! and per-root `.finditignore` cache (`engine/src/rootignore.zig`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

use crate::score::{path_basename, path_dirname};

pub const FILE_NAME: &str = ".finditignore";

thread_local! {
    static ABSENT_HINT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

pub fn hint_absent(path: &[u8]) {
    ABSENT_HINT.with(|h| {
        let mut buf = h.borrow_mut();
        buf.clear();
        buf.extend_from_slice(path);
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub pattern: Vec<u8>,
    pub negate: bool,
    pub dir_only: bool,
    pub anchored: bool,
}

#[derive(Debug, Clone, Default)]
pub struct RuleSet {
    pub rules: Vec<Rule>,
}

impl RuleSet {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Appends the rules of `text`.
    pub fn parse(&mut self, text: &[u8]) {
        for line0 in text.split(|&b| b == b'\n') {
            let mut line = line0;
            while line.last() == Some(&b'\r') {
                line = &line[..line.len() - 1];
            }
            // Trailing spaces are ignored unless escaped with a backslash.
            while !line.is_empty()
                && line[line.len() - 1] == b' '
                && !(line.len() >= 2 && line[line.len() - 2] == b'\\')
            {
                line = &line[..line.len() - 1];
            }
            if line.is_empty() || line[0] == b'#' {
                continue;
            }
            let mut negate = false;
            if line[0] == b'!' {
                negate = true;
                line = &line[1..];
            } else if line.len() >= 2 && line[0] == b'\\' && (line[1] == b'#' || line[1] == b'!') {
                line = &line[1..];
            }
            if line.is_empty() {
                continue;
            }
            let mut dir_only = false;
            if line[line.len() - 1] == b'/' {
                dir_only = true;
                while line.last() == Some(&b'/') {
                    line = &line[..line.len() - 1];
                }
                if line.is_empty() {
                    continue;
                }
            }
            let mut anchored = false;
            if line[0] == b'/' {
                anchored = true;
                line = &line[1..];
                if line.is_empty() {
                    continue;
                }
            }
            if line.contains(&b'/') {
                anchored = true;
            }
            if let Some(rest) = line.strip_prefix(b"**/")
                && !rest.contains(&b'/')
            {
                line = rest;
                anchored = false;
            }
            self.rules.push(Rule {
                pattern: line.to_vec(),
                negate,
                dir_only,
                anchored,
            });
        }
    }

    /// Loads `path` if it exists (missing file / not dir / access denied -> no rules, no error).
    pub fn load_file(&mut self, path: &Path) -> io::Result<()> {
        let raw_bytes = path.as_os_str().as_encoded_bytes();
        let skip = ABSENT_HINT.with(|h| {
            let mut hint = h.borrow_mut();
            if !hint.is_empty() {
                let matched = hint.as_slice() == raw_bytes;
                hint.clear();
                matched
            } else {
                false
            }
        });
        if skip {
            return Ok(());
        }
        let mut f = match fs::File::open(path) {
            Ok(f) => f,
            Err(e) => match e.kind() {
                io::ErrorKind::NotFound
                | io::ErrorKind::NotADirectory
                | io::ErrorKind::PermissionDenied => return Ok(()),
                _ => return Err(e),
            },
        };
        let mut text = Vec::new();
        if let Err(e) = (&mut f).take(1 << 20).read_to_end(&mut text) {
            if e.kind() == io::ErrorKind::IsADirectory {
                return Ok(());
            }
            return Err(e);
        }
        self.parse(&text);
        Ok(())
    }

    /// `rel` is the path relative to the ignore root, no leading slash.
    pub fn is_ignored(&self, rel: &[u8], is_dir: bool) -> bool {
        if rel.is_empty() {
            return false;
        }
        let base = match rel.iter().rposition(|&b| b == b'/') {
            Some(i) => &rel[i + 1..],
            None => rel,
        };
        let mut ignored = false;
        for r in &self.rules {
            if r.dir_only && !is_dir {
                continue;
            }
            let hit = if r.anchored {
                match_glob(&r.pattern, rel)
            } else {
                match_glob(&r.pattern, base)
            };
            if hit {
                ignored = !r.negate;
            }
        }
        ignored
    }
}

/// Glob match. `*` and `?` never cross `/`; `**` does.
pub fn match_glob(pat: &[u8], s: &[u8]) -> bool {
    let mut steps = 100_000usize;
    match_glob_budget(pat, s, &mut steps, 0)
}

fn match_glob_budget(pat: &[u8], s: &[u8], steps: &mut usize, depth: usize) -> bool {
    if depth >= 128 {
        *steps = 0;
    }
    if *steps == 0 {
        return false;
    }
    *steps -= 1;
    let mut p = 0usize;
    let mut i = 0usize;
    while p < pat.len() {
        if *steps == 0 {
            return false;
        }
        *steps -= 1;
        let pc = pat[p];
        if pc == b'*' {
            if p + 1 < pat.len() && pat[p + 1] == b'*' {
                let mut q = p + 2;
                while q < pat.len() && pat[q] == b'*' {
                    q += 1;
                }
                if q == pat.len() {
                    return true;
                }
                if pat[q] == b'/' {
                    let mut k = i;
                    loop {
                        if *steps == 0 {
                            return false;
                        }
                        if match_glob_budget(&pat[q + 1..], &s[k..], steps, depth + 1) {
                            return true;
                        }
                        let Some(rel_slash) = s[k..].iter().position(|&b| b == b'/') else {
                            return false;
                        };
                        k += rel_slash + 1;
                    }
                }
                let mut k = i;
                while k <= s.len() {
                    if *steps == 0 {
                        return false;
                    }
                    if match_glob_budget(&pat[q..], &s[k..], steps, depth + 1) {
                        return true;
                    }
                    k += 1;
                }
                return false;
            }
            let mut k = i;
            loop {
                if *steps == 0 {
                    return false;
                }
                if match_glob_budget(&pat[p + 1..], &s[k..], steps, depth + 1) {
                    return true;
                }
                if k >= s.len() || s[k] == b'/' {
                    return false;
                }
                k += 1;
            }
        }
        if i >= s.len() {
            return false;
        }
        if pc == b'?' {
            if s[i] == b'/' {
                return false;
            }
            p += 1;
            i += 1;
            continue;
        }
        if pc == b'[' {
            if let Some(consumed) = match_class(&pat[p..], s[i]) {
                p += consumed;
                i += 1;
                continue;
            }
            return false;
        }
        if pc == b'\\' && p + 1 < pat.len() {
            if pat[p + 1] != s[i] {
                return false;
            }
            p += 2;
            i += 1;
            continue;
        }
        if pc != s[i] {
            return false;
        }
        p += 1;
        i += 1;
    }
    i == s.len()
}

fn match_class(pat: &[u8], c: u8) -> Option<usize> {
    let mut p = 1usize;
    let mut negate = false;
    if p < pat.len() && (pat[p] == b'!' || pat[p] == b'^') {
        negate = true;
        p += 1;
    }
    let mut matched = false;
    let mut first = true;
    while p < pat.len() && (pat[p] != b']' || first) {
        first = false;
        let mut lo = pat[p];
        if lo == b'\\' && p + 1 < pat.len() {
            p += 1;
            lo = pat[p];
        }
        let mut hi = lo;
        if p + 2 < pat.len() && pat[p + 1] == b'-' && pat[p + 2] != b']' {
            hi = pat[p + 2];
            p += 2;
        }
        if c >= lo && c <= hi {
            matched = true;
        }
        p += 1;
    }
    if p >= pat.len() {
        return None;
    }
    if c == b'/' {
        return None;
    }
    if matched != negate { Some(p + 1) } else { None }
}

pub const GIT_GENERATED_DIRS: &[&[u8]] = &[b".venv", b"venv", b"dist", b".next", b"coverage"];

pub fn is_git_generated_dir(name: &[u8]) -> bool {
    GIT_GENERATED_DIRS.contains(&name)
}

static GIT_CACHE: LazyLock<Mutex<HashMap<Vec<u8>, RuleSet>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn note_git_repo(repo_root: &[u8], body: &[u8]) {
    let mut rs = RuleSet::new();
    rs.parse(body);
    if let Ok(mut cache) = GIT_CACHE.lock() {
        cache.insert(repo_root.to_vec(), rs);
    }
}

pub fn invalidate_git(repo_root: &[u8]) {
    if let Ok(mut cache) = GIT_CACHE.lock() {
        cache.remove(repo_root);
    }
}

pub fn git_path_ignored(repo_root: &[u8], rel: &[u8], is_dir: bool) -> bool {
    if repo_root.is_empty() || rel.is_empty() {
        return false;
    }
    let Ok(mut cache) = GIT_CACHE.lock() else {
        return false;
    };
    if !cache.contains_key(repo_root) {
        let mut rs = RuleSet::new();
        if let Ok(root_str) = std::str::from_utf8(repo_root) {
            let path = Path::new(root_str).join(".gitignore");
            let _ = rs.load_file(&path);
        }
        cache.insert(repo_root.to_vec(), rs);
    }
    cache
        .get(repo_root)
        .is_some_and(|rs| rs.is_ignored(rel, is_dir))
}

// ---------------------------------------------------------------------------
// Per-root `.finditignore` cache (`engine/src/rootignore.zig`)

#[inline]
pub fn strip_slash(mut s: &[u8]) -> &[u8] {
    while s.len() > 1 && s[s.len() - 1] == b'/' {
        s = &s[..s.len() - 1];
    }
    s
}

#[inline]
pub fn under_root(path: &[u8], root: &[u8]) -> bool {
    path.starts_with(root) && (path.len() == root.len() || path.get(root.len()) == Some(&b'/'))
}

#[derive(Debug, Clone)]
struct RootEntry {
    root: Vec<u8>,
    rules: RuleSet,
}

#[derive(Default)]
struct CacheInner {
    entries: Vec<RootEntry>,
    nested: HashMap<Vec<u8>, Option<RuleSet>>,
}

#[derive(Default)]
pub struct RootIgnoreCache {
    inner: Mutex<CacheInner>,
    // Monotonic read-lock gate, enabled before the first nonempty update.
    // False guarantees that no root rule set has been installed.
    root_rules_possible: AtomicBool,
}

impl RootIgnoreCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Re-reads `<root>/.finditignore`. Returns `false` for an absent or empty file.
    /// Also drops cached nested files under `root`.
    pub fn reload(&self, root: &[u8]) -> bool {
        let abs = strip_slash(root);
        self.drop_nested_under(abs);
        let mut rs = RuleSet::new();
        if let Ok(s) = std::str::from_utf8(abs) {
            let ipath = Path::new(s).join(FILE_NAME);
            let _ = rs.load_file(&ipath);
        }
        if rs.is_empty() {
            self.drop_root(abs);
            return false;
        }
        self.root_rules_possible.store(true, Ordering::Release);
        let mut guard = self.inner.lock().unwrap();
        for en in &mut guard.entries {
            if en.root == abs {
                en.rules = rs;
                return true;
            }
        }
        guard.entries.push(RootEntry {
            root: abs.to_vec(),
            rules: rs,
        });
        true
    }

    fn drop_root(&self, abs: &[u8]) {
        let mut guard = self.inner.lock().unwrap();
        if let Some(pos) = guard.entries.iter().position(|e| e.root == abs) {
            guard.entries.swap_remove(pos);
        }
    }

    pub fn is_ignored(&self, path: &[u8], is_dir: bool) -> bool {
        if !self.root_rules_possible.load(Ordering::Acquire) {
            return false;
        }
        let guard = self.inner.lock().unwrap();
        let mut best: Option<&RootEntry> = None;
        for en in &guard.entries {
            if !under_root(path, &en.root) {
                continue;
            }
            if best.is_none_or(|b| en.root.len() > b.root.len()) {
                best = Some(en);
            }
        }
        let Some(b) = best else {
            return false;
        };
        if path.len() <= b.root.len() + 1 {
            return false;
        }
        b.rules.is_ignored(&path[b.root.len() + 1..], is_dir)
    }

    pub fn is_ignored_at_root(&self, path: &[u8], root: &[u8], is_dir: bool) -> bool {
        if !self.root_rules_possible.load(Ordering::Acquire) {
            return false;
        }
        let guard = self.inner.lock().unwrap();
        if path.len() <= root.len() + 1 || !under_root(path, root) {
            return false;
        }
        for en in &guard.entries {
            if en.root == root {
                return en.rules.is_ignored(&path[root.len() + 1..], is_dir);
            }
        }
        false
    }

    fn is_ignored_in_dir(&self, dir: &[u8], rel: &[u8], is_dir: bool) -> bool {
        let abs = strip_slash(dir);
        let mut guard = self.inner.lock().unwrap();
        if let Some(cached) = guard.nested.get(abs) {
            return cached.as_ref().is_some_and(|rs| rs.is_ignored(rel, is_dir));
        }
        let mut rs = RuleSet::new();
        if let Ok(s) = std::str::from_utf8(abs) {
            let ipath = Path::new(s).join(FILE_NAME);
            let _ = rs.load_file(&ipath);
        }
        if rs.is_empty() {
            guard.nested.insert(abs.to_vec(), None);
            return false;
        }
        let res = rs.is_ignored(rel, is_dir);
        guard.nested.insert(abs.to_vec(), Some(rs));
        res
    }

    /// True when any `.finditignore` in a directory strictly below `root` down
    /// to the parent of `abs_child` ignores it.
    pub fn ignored_by_nested(&self, abs_child: &[u8], root: &[u8], is_dir: bool) -> bool {
        if abs_child.len() <= root.len() + 1 || !under_root(abs_child, root) {
            return false;
        }
        let Some(parent) = path_dirname(abs_child) else {
            return false;
        };
        if parent.len() <= root.len() {
            return false;
        }
        let mut end = root.len() + 1;
        loop {
            let slash = parent[end..]
                .iter()
                .position(|&b| b == b'/')
                .map(|rel| end + rel);
            let dir = &parent[..slash.unwrap_or(parent.len())];
            if self.is_ignored_in_dir(dir, &abs_child[dir.len() + 1..], is_dir) {
                return true;
            }
            let Some(s) = slash else {
                break;
            };
            end = s + 1;
        }
        false
    }

    pub fn note_path_changed(&self, path: &[u8]) {
        let abs = strip_slash(path);
        if path_basename(abs) != FILE_NAME.as_bytes() {
            return;
        }
        if let Some(parent) = path_dirname(abs) {
            self.invalidate_dir(parent);
        }
    }

    pub fn invalidate_dir(&self, dir: &[u8]) {
        let abs = strip_slash(dir);
        let mut guard = self.inner.lock().unwrap();
        guard.nested.remove(abs);
    }

    fn drop_nested_under(&self, abs: &[u8]) {
        let mut guard = self.inner.lock().unwrap();
        guard.nested.retain(|dir, _| !under_root(dir, abs));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Instant;

    #[test]
    fn glob_basics() {
        assert!(match_glob(b"*.log", b"a.log"));
        assert!(!match_glob(b"*.log", b"dir/a.log"));
        assert!(match_glob(b"**/a.log", b"x/y/a.log"));
        assert!(match_glob(b"**/a.log", b"a.log"));
        assert!(match_glob(b"doc/*.txt", b"doc/a.txt"));
        assert!(!match_glob(b"doc/*.txt", b"doc/sub/a.txt"));
        assert!(match_glob(b"doc/**", b"doc/sub/a.txt"));
        assert!(match_glob(b"a/**/b", b"a/b"));
        assert!(match_glob(b"a/**/b", b"a/x/y/b"));
        assert!(match_glob(b"f?o", b"foo"));
        assert!(!match_glob(b"f?o", b"f/o"));
        assert!(match_glob(b"[abc].txt", b"b.txt"));
        assert!(!match_glob(b"[!abc].txt", b"b.txt"));
        assert!(match_glob(b"[a-z]*.rs", b"main.rs"));
        assert!(match_glob(b"\\#note", b"#note"));
        assert!(match_glob(b"*", b"anything"));
        assert!(!match_glob(b"", b"x"));
    }

    #[test]
    fn ruleset_build_log_keep_log() {
        let mut rs = RuleSet::new();
        rs.parse(b"# comment\nbuild/\n*.log\n!keep.log\n/root-only.txt\ndocs/*.md\n\\#literal\n");
        assert!(rs.is_ignored(b"build", true));
        assert!(rs.is_ignored(b"src/build", true));
        assert!(!rs.is_ignored(b"build", false));
        assert!(rs.is_ignored(b"x.log", false));
        assert!(rs.is_ignored(b"deep/x.log", false));
        assert!(!rs.is_ignored(b"keep.log", false));
        assert!(!rs.is_ignored(b"deep/keep.log", false));
        assert!(rs.is_ignored(b"root-only.txt", false));
        assert!(!rs.is_ignored(b"sub/root-only.txt", false));
        assert!(rs.is_ignored(b"docs/a.md", false));
        assert!(!rs.is_ignored(b"docs/sub/a.md", false));
        assert!(rs.is_ignored(b"#literal", false));
        assert!(!rs.is_ignored(b"other.txt", false));
    }

    #[test]
    fn glob_pathological_backtracking_and_deep_recursion_exhaust_budget() {
        let mut pat = b"*a".repeat(40);
        pat.extend_from_slice(b"*b");
        let s = vec![b'a'; 80];
        let t0 = Instant::now();
        assert!(!match_glob(&pat, &s));
        assert!(t0.elapsed().as_secs() < 1);
        let pat256 = b"*a".repeat(256);
        let s256 = vec![b'a'; 256];
        assert!(!match_glob(&pat256, &s256));
    }

    #[test]
    fn cache_root_rules_can_appear_disappear_and_reappear() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let root = root.to_str().unwrap().as_bytes();
        let log = [root, b"/secret.log"].concat();
        let text = [root, b"/note.txt"].concat();
        let cache = RootIgnoreCache::new();
        assert!(!cache.reload(root));
        assert!(!cache.is_ignored(&log, false));
        assert!(!cache.is_ignored_at_root(&log, root, false));

        fs::write(tmp.path().join(FILE_NAME), b"*.log\n").unwrap();
        assert!(cache.reload(root));
        assert!(cache.is_ignored(&log, false));
        assert!(cache.is_ignored_at_root(&log, root, false));

        fs::remove_file(tmp.path().join(FILE_NAME)).unwrap();
        assert!(!cache.reload(root));
        assert!(!cache.is_ignored(&log, false));
        assert!(!cache.is_ignored_at_root(&log, root, false));

        fs::write(tmp.path().join(FILE_NAME), b"*.txt\n").unwrap();
        assert!(cache.reload(root));
        assert!(cache.is_ignored(&text, false));
        assert!(cache.is_ignored_at_root(&text, root, false));
        assert!(!cache.is_ignored(&log, false));
        assert!(!cache.is_ignored_at_root(&log, root, false));
    }

    #[test]
    fn cache_reload_lookup_by_path_deepest_root_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let outer_dir = tmp.path().join("outer");
        let inner_dir = outer_dir.join("inner");
        fs::create_dir_all(&inner_dir).unwrap();
        fs::write(outer_dir.join(FILE_NAME), b"*.log\n").unwrap();
        fs::write(inner_dir.join(FILE_NAME), b"build/\n").unwrap();
        let outer = fs::canonicalize(&outer_dir)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let inner = fs::canonicalize(&inner_dir)
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let c = RootIgnoreCache::new();
        assert!(c.reload(outer.as_bytes()));
        assert!(c.reload(inner.as_bytes()));

        let p1 = format!("{outer}/a.log");
        assert!(c.is_ignored(p1.as_bytes(), false));

        let p2 = format!("{inner}/b.log");
        assert!(!c.is_ignored(p2.as_bytes(), false));
        let p3 = format!("{inner}/build");
        assert!(c.is_ignored(p3.as_bytes(), true));

        fs::write(outer_dir.join(FILE_NAME), b"\n").unwrap();
        assert!(!c.reload(outer.as_bytes()));
        assert!(!c.is_ignored(p1.as_bytes(), false));
        assert!(c.is_ignored(p3.as_bytes(), true));
        assert!(!c.is_ignored(inner.as_bytes(), true));
    }

    #[test]
    fn cache_nested_finditignore_is_relative_to_its_own_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_src = tmp.path().join("repo/src");
        fs::create_dir_all(&repo_src).unwrap();
        let ignore_file = tmp.path().join("repo").join(FILE_NAME);
        fs::write(&ignore_file, b"*.log\nbuild/\n").unwrap();
        let root = fs::canonicalize(tmp.path())
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let ignore_path = format!("{root}/repo/{FILE_NAME}");

        let c = RootIgnoreCache::new();
        let t = format!("{root}/repo/src/trace.log");
        let d = format!("{root}/repo/debug.log");
        let b = format!("{root}/repo/build");
        let o = format!("{root}/repo/src/ok.ts");
        let k = format!("{root}/keep.log");

        assert!(c.ignored_by_nested(t.as_bytes(), root.as_bytes(), false));
        assert!(c.ignored_by_nested(d.as_bytes(), root.as_bytes(), false));
        assert!(c.ignored_by_nested(b.as_bytes(), root.as_bytes(), true));
        assert!(!c.ignored_by_nested(b.as_bytes(), root.as_bytes(), false));
        assert!(!c.ignored_by_nested(o.as_bytes(), root.as_bytes(), false));
        assert!(!c.ignored_by_nested(k.as_bytes(), root.as_bytes(), false));

        fs::remove_file(&ignore_file).unwrap();
        assert!(c.ignored_by_nested(t.as_bytes(), root.as_bytes(), false));
        c.note_path_changed(t.as_bytes());
        assert!(c.ignored_by_nested(t.as_bytes(), root.as_bytes(), false));
        c.note_path_changed(ignore_path.as_bytes());
        assert!(!c.ignored_by_nested(t.as_bytes(), root.as_bytes(), false));

        fs::write(&ignore_file, b"*.log\nbuild/\n").unwrap();
        assert!(!c.ignored_by_nested(t.as_bytes(), root.as_bytes(), false));
        c.note_path_changed(ignore_path.as_bytes());
        assert!(c.ignored_by_nested(t.as_bytes(), root.as_bytes(), false));

        fs::remove_file(&ignore_file).unwrap();
        let _ = c.reload(root.as_bytes());
        assert!(!c.ignored_by_nested(t.as_bytes(), root.as_bytes(), false));
    }

    #[test]
    fn cache_concurrent_readers_survive_reload_and_nested_invalidation() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir_all(&repo_dir).unwrap();
        fs::write(tmp.path().join(FILE_NAME), b"*.log\n").unwrap();
        fs::write(repo_dir.join(FILE_NAME), b"*.log\n").unwrap();
        let root = fs::canonicalize(tmp.path())
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let path = format!("{root}/repo/a.log");
        let dir = format!("{root}/repo");

        let cache = Arc::new(RootIgnoreCache::new());
        assert!(cache.reload(root.as_bytes()));
        let failed = Arc::new(AtomicBool::new(false));

        let c_reader = Arc::clone(&cache);
        let f_reader = Arc::clone(&failed);
        let r_clone = root.clone();
        let p_clone = path.clone();
        let handle = thread::spawn(move || {
            for _ in 0..1000 {
                if !c_reader.is_ignored(p_clone.as_bytes(), false)
                    || !c_reader.ignored_by_nested(p_clone.as_bytes(), r_clone.as_bytes(), false)
                {
                    f_reader.store(true, Ordering::Release);
                }
            }
        });

        for _ in 0..1000 {
            let _ = cache.reload(root.as_bytes());
            cache.invalidate_dir(dir.as_bytes());
        }
        handle.join().unwrap();
        assert!(!failed.load(Ordering::Acquire));
    }
}
