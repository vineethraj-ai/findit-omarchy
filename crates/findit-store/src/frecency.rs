//! Frecency store (`<app_support_dir>/frecency.db`, WAL, `engine/src/frecency.zig`).

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use findit_core::index::Index;
use rusqlite::{Connection, OpenFlags, params};

use crate::SqlText;
use crate::wyhash::wyhash;

pub const HOT_CAP: usize = 10_000;
pub const BLEND_WEIGHT: f32 = 1.6;
pub const DB_NAME: &str = "frecency.db";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub path: Vec<u8>,
    pub id: u32,
    pub opens: u32,
    pub last_open_ms: i64,
    pub last_mtime_ms: i64,
    pub seq: u64,
}

#[derive(Debug, Clone)]
pub struct Ranked {
    pub row: Row,
    pub norm: f32,
}

#[inline]
pub fn path_hash(path: &[u8]) -> u64 {
    wyhash(0x6672_6563, path)
}

#[inline]
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// DESIGN.md formula: recency half-life ~24 h, `freq = log2(1 + opens)`, `tanh` blend.
#[inline]
pub fn frecency_norm(opens: u32, last_open_ms: i64, now_ms: i64) -> f32 {
    if opens == 0 {
        return 0.0;
    }
    let age_h = ((now_ms - last_open_ms).max(0) as f64) / 3_600_000.0;
    let recency = 1.0 / (1.0 + age_h / 24.0).powf(1.25);
    let freq = (1.0 + f64::from(opens)).log2();
    (0.55 * freq * recency + 0.45 * recency).tanh() as f32
}

#[derive(Debug)]
pub enum FrecencyError {
    NoAppSupportDir,
    Sqlite(rusqlite::Error),
    Io(std::io::Error),
}

impl From<rusqlite::Error> for FrecencyError {
    fn from(e: rusqlite::Error) -> Self {
        FrecencyError::Sqlite(e)
    }
}

impl From<std::io::Error> for FrecencyError {
    fn from(e: std::io::Error) -> Self {
        FrecencyError::Io(e)
    }
}

pub struct Store {
    pub conn: Connection,
    pub rows: HashMap<u64, Row>,
    pub generation: u64,
    pub seq: u64,
    pub now_ms: i64,
    pub in_memory: bool,
}

impl Store {
    /// Checkpoint the writer after its work becomes idle.
    pub fn checkpoint_idle(&self) -> rusqlite::Result<()> {
        crate::checkpoint_idle(&self.conn)
    }

    pub fn open(app_support_dir: Option<&Path>, persist: bool) -> Result<Self, FrecencyError> {
        let mut conn_opt: Option<Connection> = None;
        let mut in_memory = true;
        if persist
            && let Some(dir) = app_support_dir
            && let Ok(c) = Self::open_file_conn(dir)
        {
            conn_opt = Some(c);
            in_memory = false;
        }
        let conn = match conn_opt {
            Some(c) => c,
            None => {
                let c = Connection::open_in_memory()?;
                Self::init_schema(&c)?;
                c
            }
        };
        let mut store = Self {
            conn,
            rows: HashMap::new(),
            generation: 1,
            seq: 0,
            now_ms: now_ms(),
            in_memory,
        };
        store.load_hot()?;
        Ok(store)
    }

    pub fn open_read_only(app_support_dir: Option<&Path>) -> Result<Self, FrecencyError> {
        let dir = app_support_dir.ok_or(FrecencyError::NoAppSupportDir)?;
        let path = dir.join(DB_NAME);
        let conn = crate::ro::open(&path)?; // L-01: no -wal/-shm sidecars
        let mut store = Self {
            conn,
            rows: HashMap::new(),
            generation: 1,
            seq: 0,
            now_ms: now_ms(),
            in_memory: false,
        };
        store.load_hot()?;
        Ok(store)
    }

    fn open_file_conn(dir: &Path) -> Result<Connection, FrecencyError> {
        fs::create_dir_all(dir)?;
        let path = dir.join(DB_NAME);
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&path, flags)?;
        Self::init_schema(&conn)?;
        Ok(conn)
    }

    fn init_schema(conn: &Connection) -> Result<(), FrecencyError> {
        conn.execute_batch(concat!(
            "PRAGMA journal_mode=WAL;\n",
            "PRAGMA journal_size_limit=67108864;\n",
            "PRAGMA synchronous=NORMAL;\n",
            "CREATE TABLE IF NOT EXISTS frecency (\n",
            "  path TEXT PRIMARY KEY,\n",
            "  file_id INTEGER,\n",
            "  opens INTEGER NOT NULL DEFAULT 0,\n",
            "  last_open_ms INTEGER NOT NULL,\n",
            "  last_mtime_ms INTEGER NOT NULL\n",
            ");\n",
            "CREATE INDEX IF NOT EXISTS frecency_last_open ON frecency(last_open_ms DESC);",
        ))?;
        Ok(())
    }

    fn load_hot(&mut self) -> Result<(), FrecencyError> {
        let sql = format!(
            "SELECT path, opens, last_open_ms, last_mtime_ms FROM frecency ORDER BY last_open_ms DESC LIMIT {HOT_CAP}"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let path_bytes = r.get_ref(0)?.as_bytes().map_err(rusqlite::Error::from)?;
            if path_bytes.is_empty() {
                continue;
            }
            let opens_i64: i64 = r.get(1)?;
            let last_open_ms: i64 = r.get(2)?;
            let last_mtime_ms: i64 = r.get(3)?;
            let h = path_hash(path_bytes);
            self.rows.entry(h).or_insert(Row {
                path: path_bytes.to_vec(),
                id: 0,
                opens: opens_i64.max(0) as u32,
                last_open_ms,
                last_mtime_ms,
                seq: 0,
            });
        }
        Ok(())
    }

    #[inline]
    pub fn tick(&mut self) {
        self.now_ms = now_ms();
    }

    pub fn record_open_at(
        &mut self,
        path: &[u8],
        id: u32,
        mtime_ms: i64,
        now_ms_in: i64,
    ) -> Result<(), FrecencyError> {
        {
            let mut stmt = self.conn.prepare_cached(
                "INSERT INTO frecency(path, file_id, opens, last_open_ms, last_mtime_ms)
                 VALUES (?1, ?2, 1, ?3, ?4)
                 ON CONFLICT(path) DO UPDATE SET
                   file_id = excluded.file_id,
                   opens = opens + 1,
                   last_open_ms = excluded.last_open_ms,
                   last_mtime_ms = excluded.last_mtime_ms",
            )?;
            stmt.execute(params![SqlText(path), i64::from(id), now_ms_in, mtime_ms])?;
        }

        self.seq += 1;
        self.generation += 1;
        let h = path_hash(path);
        if let Some(r) = self.rows.get_mut(&h) {
            r.opens = r.opens.saturating_add(1);
            r.last_open_ms = now_ms_in;
            r.last_mtime_ms = mtime_ms;
            r.seq = self.seq;
            if id != 0 {
                r.id = id;
            }
            return Ok(());
        }
        self.rows.insert(
            h,
            Row {
                path: path.to_vec(),
                id,
                opens: 1,
                last_open_ms: now_ms_in,
                last_mtime_ms: mtime_ms,
                seq: self.seq,
            },
        );
        if self.rows.len() > HOT_CAP {
            self.evict_oldest();
        }
        Ok(())
    }

    pub fn record_open(
        &mut self,
        path: &[u8],
        id: u32,
        mtime_ms: i64,
    ) -> Result<(), FrecencyError> {
        self.tick();
        self.record_open_at(path, id, mtime_ms, self.now_ms)
    }

    fn evict_oldest(&mut self) {
        if let Some((&oldest_key, _)) = self.rows.iter().min_by_key(|(_, r)| r.last_open_ms) {
            self.rows.remove(&oldest_key);
        }
    }

    #[inline]
    pub fn norm_of(&self, ph: u64) -> f32 {
        let Some(row) = self.rows.get(&ph) else {
            return 0.0;
        };
        frecency_norm(row.opens, row.last_open_ms, self.now_ms)
    }

    #[inline]
    pub fn boost(&self, ph: u64) -> f32 {
        BLEND_WEIGHT * self.norm_of(ph)
    }

    /// Same stable ranking as `ranked`, cloning only the requested prefix.
    /// Scores still inspect the hot set (at most HOT_CAP), independent of index size.
    pub fn ranked_prefix(&self, limit: usize) -> Vec<Ranked> {
        let mut candidates: Vec<_> = self
            .rows
            .values()
            .enumerate()
            .map(|(position, row)| {
                (
                    position,
                    row,
                    frecency_norm(row.opens, row.last_open_ms, self.now_ms),
                )
            })
            .collect();
        let compare = |a: &(usize, &Row, f32), b: &(usize, &Row, f32)| {
            b.2.total_cmp(&a.2)
                .then_with(|| b.1.last_open_ms.cmp(&a.1.last_open_ms))
                .then_with(|| b.1.seq.cmp(&a.1.seq))
                // ranked() is stable: retain HashMap iteration order for exact ties.
                .then_with(|| a.0.cmp(&b.0))
        };
        if candidates.len() > limit {
            candidates.select_nth_unstable_by(limit, compare);
            candidates.truncate(limit);
        }
        candidates.sort_unstable_by(compare);
        candidates
            .into_iter()
            .map(|(_, row, norm)| Ranked {
                row: row.clone(),
                norm,
            })
            .collect()
    }

    pub fn ranked(&self) -> Vec<Ranked> {
        let mut out: Vec<Ranked> = self
            .rows
            .values()
            .map(|r| Ranked {
                row: r.clone(),
                norm: frecency_norm(r.opens, r.last_open_ms, self.now_ms),
            })
            .collect();
        out.sort_by(|a, b| {
            b.norm
                .total_cmp(&a.norm)
                .then_with(|| b.row.last_open_ms.cmp(&a.row.last_open_ms))
                .then_with(|| b.row.seq.cmp(&a.row.seq))
        });
        out
    }

    pub fn resolve(idx: &Index, row: &mut Row) {
        if row.id != 0 && idx.get(row.id).is_none() {
            row.id = 0;
        }
        if row.id == 0 {
            row.id = idx.lookup_path(&row.path).unwrap_or(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_top_120_can_miss_time_promoted_candidate() {
        let mut store = Store::open(None, false).unwrap();
        let now = 1_726_000_000_000;
        let ratio = (0.55 * 3.0_f64.log2() + 0.45).powf(1.0 / 1.25);
        let age = ((ratio - 1.0) * (86_400_000.0 + 30_000.0)).round() as i64;
        for i in 0..121 {
            let path = format!("/fixture/candidate-{i}").into_bytes();
            store.rows.insert(
                path_hash(&path),
                Row {
                    path,
                    id: i + 1,
                    opens: if i < 119 {
                        100
                    } else if i == 119 {
                        1
                    } else {
                        2
                    },
                    last_open_ms: if i == 120 { now - age } else { now },
                    last_mtime_ms: 0,
                    seq: 0,
                },
            );
        }
        store.now_ms = now;
        let cached: Vec<_> = store
            .ranked()
            .into_iter()
            .take(120)
            .map(|r| r.row.id)
            .collect();
        assert!(cached.contains(&120));
        assert!(!cached.contains(&121));
        store.now_ms += 60_000;
        let current: Vec<_> = store
            .ranked()
            .into_iter()
            .take(120)
            .map(|r| r.row.id)
            .collect();
        assert!(!current.contains(&120));
        assert!(current.contains(&121));
        assert_ne!(
            cached, current,
            "count-triggered clock advance can change even the candidate boundary"
        );
    }

    #[test]
    fn bounded_rank_prefix_matches_full_stable_sort_at_every_clock() {
        let mut store = Store::open(None, false).unwrap();
        let now = 1_726_000_000_000;
        for i in 0..HOT_CAP {
            let path = format!("/fixture/ranked-{i}").into_bytes();
            store.rows.insert(
                path_hash(&path),
                Row {
                    path,
                    id: i as u32 + 1,
                    opens: (i % 13) as u32,
                    last_open_ms: now - (i % 97) as i64 * 1_000_000,
                    last_mtime_ms: 0,
                    seq: (i % 11) as u64,
                },
            );
        }
        for elapsed in [0, 1, 30_000, 59_999, 60_001, 3_600_000] {
            store.now_ms = now + elapsed;
            let full = store.ranked();
            for limit in [0, 1, 30, 120, HOT_CAP, HOT_CAP + 1] {
                let bounded = store.ranked_prefix(limit);
                assert_eq!(bounded.len(), limit.min(full.len()));
                for (actual, expected) in bounded.iter().zip(&full) {
                    assert_eq!(actual.row, expected.row);
                    assert_eq!(actual.norm.to_bits(), expected.norm.to_bits());
                }
            }
        }
    }

    #[test]
    fn frecency_norm_decays_and_grows_with_opens() {
        let now: i64 = 1_726_000_000_000;
        let today = frecency_norm(1, now, now);
        let month = frecency_norm(1, now - 30 * 24 * 3_600_000, now);
        assert!(today > month);
        assert!(frecency_norm(2, now, now) > today);
        assert_eq!(0.0, frecency_norm(0, now, now));
        assert!(frecency_norm(10, now - 30 * 24 * 3_600_000, now) < today);
        assert!(today <= 1.0 && today > 0.5);
    }

    #[test]
    fn in_memory_store_upsert_hot_set_ranking_ties() {
        let mut st = Store::open(None, false).unwrap();
        assert!(st.in_memory);
        let now: i64 = 1_726_000_000_000;
        st.record_open_at(b"/a/old.txt", 0, 0, now - 30 * 24 * 3_600_000)
            .unwrap();
        st.record_open_at(b"/a/twice.txt", 0, 0, now).unwrap();
        st.record_open_at(b"/a/twice.txt", 7, 0, now).unwrap();
        st.record_open_at(b"/a/once.txt", 0, 0, now).unwrap();
        st.record_open_at(b"/a/later.txt", 0, 0, now).unwrap();
        assert_eq!(4, st.rows.len());
        assert_eq!(2, st.rows.get(&path_hash(b"/a/twice.txt")).unwrap().opens);
        assert_eq!(7, st.rows.get(&path_hash(b"/a/twice.txt")).unwrap().id);
        st.now_ms = now;
        let r = st.ranked();
        assert_eq!(b"/a/twice.txt", r[0].row.path.as_slice());
        assert_eq!(b"/a/later.txt", r[1].row.path.as_slice());
        assert_eq!(b"/a/once.txt", r[2].row.path.as_slice());
        assert_eq!(b"/a/old.txt", r[3].row.path.as_slice());
        assert!(st.norm_of(path_hash(b"/a/twice.txt")) > st.norm_of(path_hash(b"/a/once.txt")));
        assert_eq!(0.0, st.norm_of(path_hash(b"/nope")));
    }

    #[test]
    fn persistent_store_survives_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("Findit");
        {
            let mut st = Store::open(Some(&sub), true).unwrap();
            assert!(!st.in_memory);
            st.record_open(b"/x/one.txt", 0, 5).unwrap();
            st.record_open(b"/x/one.txt", 0, 5).unwrap();
            st.record_open(b"/x/two.txt", 0, 6).unwrap();
        }
        let st = Store::open(Some(&sub), true).unwrap();
        assert_eq!(2, st.rows.len());
        let one = st.rows.get(&path_hash(b"/x/one.txt")).unwrap();
        assert_eq!(2, one.opens);
        assert_eq!(5, one.last_mtime_ms);
        assert_eq!(0, one.id);
        assert!(sub.join("frecency.db").exists());
    }

    #[test]
    fn hot_set_eviction_keeps_hot_cap_newest() {
        let mut st = Store::open(None, false).unwrap();
        for i in 0..(HOT_CAP + 5) {
            let p = format!("/e/{i}");
            st.record_open_at(p.as_bytes(), 0, 0, i as i64).unwrap();
        }
        assert_eq!(HOT_CAP, st.rows.len());
        assert!(!st.rows.contains_key(&path_hash(b"/e/0")));
        assert!(!st.rows.contains_key(&path_hash(b"/e/4")));
        assert!(st.rows.contains_key(&path_hash(b"/e/5")));
    }

    #[test]
    fn raw_non_utf8_paths_round_trip_through_sqlite() {
        let tmp = tempfile::tempdir().unwrap();
        let raw = b"/tmp/nonutf8-\xff\xfe/doc.txt";
        {
            let mut st = Store::open(Some(tmp.path()), true).unwrap();
            st.record_open_at(raw, 7, 12, 1_726_000_000_000).unwrap();
            st.record_open_at(raw, 7, 12, 1_726_000_000_001).unwrap();
        }
        let reopened = Store::open(Some(tmp.path()), true).unwrap();
        let row = reopened.rows.get(&path_hash(raw)).unwrap();
        assert_eq!(row.path.as_slice(), raw);
        assert_eq!(row.opens, 2);
    }
}
