//! Refcounted snapshot generations (`engine/src/gen.zig`).
//!
//! Uses `Arc<Generation>` plus a retiring list so readers can pin the current
//! generation and at most 2 generations are ever mapped.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::snapshot::View;

pub const MAX_MAPPED: usize = 2;

pub struct Generation {
    pub r#gen: u64,
    pub view: View,
    refs: AtomicU32,
    retired: AtomicBool,
}

impl Generation {
    pub fn new(r#gen: u64, view: View) -> Self {
        Self {
            r#gen,
            view,
            refs: AtomicU32::new(0),
            retired: AtomicBool::new(false),
        }
    }

    #[inline]
    pub fn ref_count(&self) -> u32 {
        self.refs.load(Ordering::Acquire)
    }
}

#[derive(Default)]
struct TableInner {
    current: Option<std::sync::Arc<Generation>>,
    retiring: Vec<std::sync::Arc<Generation>>,
}

#[derive(Default)]
pub struct Table {
    inner: Mutex<TableInner>,
}

impl Table {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn create(&self, r#gen: u64, view: View) -> std::sync::Arc<Generation> {
        std::sync::Arc::new(Generation::new(r#gen, view))
    }

    /// Makes `g` current; retires the previous generation and drops it if unpinned.
    /// Returns the retired generation's refcount at the time.
    pub fn publish(&self, g: std::sync::Arc<Generation>) -> u32 {
        let mut guard = self.inner.lock().unwrap();
        let mut refs = 0;
        if let Some(old) = guard.current.take() {
            old.retired.store(true, Ordering::Release);
            refs = old.refs.load(Ordering::Acquire);
            if refs > 0 {
                guard.retiring.push(old);
            }
        }
        guard.current = Some(g);
        refs
    }

    pub fn pin(&self) -> Option<std::sync::Arc<Generation>> {
        let guard = self.inner.lock().unwrap();
        let g = guard.current.as_ref()?.clone();
        g.refs.fetch_add(1, Ordering::AcqRel);
        Some(g)
    }

    pub fn unpin(&self, g: &std::sync::Arc<Generation>) {
        let mut guard = self.inner.lock().unwrap();
        let prev = g.refs.fetch_sub(1, Ordering::AcqRel);
        if prev == 1
            && g.retired.load(Ordering::Acquire)
            && let Some(pos) = guard
                .retiring
                .iter()
                .position(|r| std::sync::Arc::ptr_eq(r, g))
        {
            guard.retiring.swap_remove(pos);
        }
    }

    pub fn mapped_count(&self) -> u32 {
        let guard = self.inner.lock().unwrap();
        let cur = u32::from(guard.current.is_some());
        cur + (guard.retiring.len() as u32)
    }

    pub fn pinned_count(&self) -> u32 {
        let guard = self.inner.lock().unwrap();
        let mut n = 0;
        if let Some(g) = &guard.current {
            n += g.refs.load(Ordering::Acquire);
        }
        for g in &guard.retiring {
            n += g.refs.load(Ordering::Acquire);
        }
        n
    }

    pub fn current_gen(&self) -> u64 {
        let guard = self.inner.lock().unwrap();
        guard.current.as_ref().map_or(0, |g| g.r#gen)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn publish_retires_and_releases_when_unpinned() {
        let t = Table::new();
        let a = t.create(1, View::empty());
        assert_eq!(0, t.publish(Arc::clone(&a)));
        let p = t.pin().unwrap();
        assert!(Arc::ptr_eq(&p, &a));
        let b = t.create(2, View::empty());
        assert_eq!(1, t.publish(b));
        assert_eq!(2, t.mapped_count());
        t.unpin(&p);
        assert_eq!(1, t.mapped_count());
        assert_eq!(2, t.current_gen());
    }
}
