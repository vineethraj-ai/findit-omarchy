//! Groundwork 1.2: renamed ancestor tokens reach mutable and frozen descendants.
use findit_core::{delta::NewRecord, index::Kind};
use findit_engine::{Engine, Options};
use std::sync::Arc;

struct Running(Arc<Engine>);
impl Drop for Running {
    fn drop(&mut self) {
        self.0.destroy();
    }
}

fn renamed_ancestor(kind: Kind, nested: bool, frozen: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let root = root.as_os_str().as_encoded_bytes().to_vec();
    let engine = Running(Engine::create(Options::new(vec![root.clone()])).unwrap());
    engine.0.wait_idle();
    engine.0.watcher.stop();
    let path = |suffix: &str| {
        let mut p = root.clone();
        p.extend_from_slice(suffix.as_bytes());
        p
    };
    let (old, new, old_name) = if kind == Kind::Package {
        (
            path("/alpha.app"),
            path("/bravo.app"),
            b"alpha.app".as_slice(),
        )
    } else {
        (path("/alpha"), path("/bravo"), b"alpha".as_slice())
    };
    {
        let mut sh = engine.0.shared.lock().unwrap();
        let findit_engine::engine::Shared { index, delta, .. } = &mut *sh;
        let mut insert = |parent: &[u8], name: &[u8], kind| {
            delta
                .insert(
                    index,
                    NewRecord {
                        parent_path: parent,
                        name,
                        kind,
                        flags: 0,
                        size: 1,
                        mtime_ns: 0,
                        inode: 0,
                        volume_id: 0,
                    },
                )
                .unwrap()
        };
        insert(&root, old_name, kind);
        let parent = if nested {
            insert(&old, b"inner", Kind::Dir);
            [old.as_slice(), b"/inner"].concat()
        } else {
            old.clone()
        };
        insert(&parent, b"report.txt", Kind::File);
        if frozen {
            index.freeze();
        }
        assert!(delta.rename(index, &old, &new));
    }
    let result = engine.0.query(b"bravo report");
    assert_eq!(
        result.items.len(),
        1,
        "new ancestor must produce the descendant candidate"
    );
    let h = &result.items[0];
    let expected = [
        new.as_slice(),
        if nested {
            b"/inner/report.txt".as_slice()
        } else {
            b"/report.txt".as_slice()
        },
    ]
    .concat();
    assert_eq!(
        &result.path_blob[h.path_off as usize..(h.path_off + h.path_len) as usize],
        expected
    );
    assert!(engine.0.query(b"alpha report").items.is_empty());
}

#[test]
fn directory_rename_refreshes_descendant_tokens() {
    for frozen in [false, true] {
        renamed_ancestor(Kind::Dir, false, frozen);
    }
}
#[test]
fn package_rename_refreshes_descendant_tokens() {
    for frozen in [false, true] {
        renamed_ancestor(Kind::Package, false, frozen);
    }
}
#[test]
fn grandparent_rename_refreshes_descendant_tokens() {
    for frozen in [false, true] {
        renamed_ancestor(Kind::Dir, true, frozen);
    }
}
