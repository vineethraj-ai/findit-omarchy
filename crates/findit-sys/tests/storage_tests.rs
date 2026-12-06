//! Port of `engine/src/snapshot_test.zig`, `engine/tests/snapshot_test.zig`,
//! `engine/tests/snapshot_compat_test.zig`, `engine/tests/oneshot_compression_test.zig`,
//! and `engine/tests/paths_test.zig` (S2 storage / index / snapshot / delta / mmap level).

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use findit_core::delta::{Delta, NewRecord};
use findit_core::r#gen::Table as GenTable;
use findit_core::index::{Index, Kind, trigram_key};
use findit_core::snapshot::{self, SnapshotError};
use findit_core::text::fold;
use findit_sys::mmap;

fn seed_index(root: &str, files: &[&str]) -> (Index, Delta) {
    let mut idx = Index::new();
    let mut delta = Delta::new();
    let root_id = idx.add_record(0, root.as_bytes(), Kind::Dir, 0, 0, 0);
    idx.clear_scratch();
    idx.emit_own_keys(findit_core::score::path_basename(root.as_bytes()));
    idx.flush_scratch(root_id);

    for &rel in files {
        let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty()).collect();
        let mut cur_path = root.to_string();
        for (i, part) in parts.iter().enumerate() {
            let is_last = i + 1 == parts.len();
            if !is_last {
                let next_path = format!("{cur_path}/{part}");
                if idx.lookup_path(next_path.as_bytes()).is_none() {
                    delta
                        .insert(
                            &mut idx,
                            NewRecord {
                                parent_path: cur_path.as_bytes(),
                                name: part.as_bytes(),
                                kind: Kind::Dir,
                                flags: u8::from(part.starts_with('.')),
                                size: 0,
                                mtime_ns: 10,
                                inode: 0,
                                volume_id: 0,
                            },
                        )
                        .unwrap();
                }
                cur_path = next_path;
            } else {
                delta
                    .insert(
                        &mut idx,
                        NewRecord {
                            parent_path: cur_path.as_bytes(),
                            name: part.as_bytes(),
                            kind: Kind::File,
                            flags: u8::from(part.starts_with('.')),
                            size: 1,
                            mtime_ns: 100 + (i as i64),
                            inode: 0,
                            volume_id: 0,
                        },
                    )
                    .unwrap();
            }
        }
    }
    (idx, delta)
}

#[test]
fn w3_a_streamed_snapshot_is_byte_identical_to_the_heap_build() {
    let tmp = tempfile::tempdir().unwrap();
    let (idx, _) = seed_index(
        "/tmp/fx/root",
        &[
            "alpha_one.txt",
            "sub/beta_two.txt",
            "sub/deep/gamma_three.md",
        ],
    );
    let heap = snapshot::build(&idx, 7, b"cursor", b"", b"");
    let n =
        snapshot::write_stream(tmp.path(), "stream.fndt", &idx, 7, b"cursor", b"", b"").unwrap();
    assert_eq!(heap.len() as u64, n);
    let streamed = fs::read(tmp.path().join("stream.fndt")).unwrap();
    assert_eq!(&heap[..32], &streamed[..32]);
    assert_eq!(&heap[40..], &streamed[40..]);

    let loaded = mmap::map_verified(&tmp.path().join("stream.fndt")).unwrap();
    assert_eq!(idx.count(), loaded.count());
    assert_eq!(7, loaded.r#gen);
}

#[test]
fn w3_a_writes_during_a_compact_land_in_the_fresh_delta_and_survive_publish() {
    let (mut idx, mut delta) = seed_index(
        "/tmp/fx/root",
        &[
            "alpha_one.txt",
            "sub/beta_two.txt",
            "sub/deep/gamma_three.md",
        ],
    );
    let gens = GenTable::new();

    let before = idx.count();
    let beta_id = idx.lookup_path(b"/tmp/fx/root/sub/beta_two.txt").unwrap();
    idx.freeze();
    assert!(idx.frozen.is_some());
    assert_eq!(before, idx.count());
    assert_eq!(0, idx.records.len());

    assert_eq!(
        Some(beta_id),
        idx.lookup_path(b"/tmp/fx/root/sub/beta_two.txt")
    );
    assert_eq!(b"beta_two.txt", idx.name_of(beta_id));

    let new_id = delta
        .insert(
            &mut idx,
            NewRecord {
                parent_path: b"/tmp/fx/root",
                name: b"delta_four.txt",
                kind: Kind::File,
                flags: 0,
                size: 3,
                mtime_ns: 99,
                inode: 0,
                volume_id: 0,
            },
        )
        .unwrap();
    assert_eq!(before + 1, new_id);
    assert!(delta.remove(&mut idx, b"/tmp/fx/root/alpha_one.txt"));
    assert!(delta.rename(&mut idx, b"/tmp/fx/root/sub", b"/tmp/fx/root/subx"));
    assert!(delta.update_meta(&mut idx, b"/tmp/fx/root/subx/beta_two.txt", 77, 1234));

    let buf = {
        let frozen_ref = idx.frozen.as_ref().unwrap();
        snapshot::build(frozen_ref, 3, b"", b"", b"")
    };
    let view = snapshot::parse_slice(&buf).unwrap();
    assert_eq!(before, view.count());
    let g = gens.create(3, view.clone());
    idx.publish_snapshot(view);
    gens.publish(g);

    assert!(idx.frozen.is_none());
    assert_eq!(before + 1, idx.count());
    assert_eq!(1, idx.delta_count());
    assert!(idx.get(new_id).is_some());
    assert_eq!(b"delta_four.txt", idx.name_of(new_id));
    assert!(idx.lookup_path(b"/tmp/fx/root/alpha_one.txt").is_none());
    assert!(idx.lookup_path(b"/tmp/fx/root/sub").is_none());
    let beta_now = idx.lookup_path(b"/tmp/fx/root/subx/beta_two.txt").unwrap();
    assert_eq!(beta_id, beta_now);
    assert_eq!(77, idx.get(beta_id).unwrap().size);
    assert_eq!(b"beta_two.txt", idx.name_of(beta_id));
}

#[test]
fn w3_a_unfreeze_merges_the_fresh_delta_back_after_a_failed_compact() {
    let (mut idx, mut delta) = seed_index("/tmp/fx/root", &["alpha_one.txt", "sub/beta_two.txt"]);
    let gens = GenTable::new();
    let before = idx.count();
    idx.freeze();
    let new_id = delta
        .insert(
            &mut idx,
            NewRecord {
                parent_path: b"/tmp/fx/root",
                name: b"delta_four.txt",
                kind: Kind::File,
                flags: 0,
                size: 3,
                mtime_ns: 99,
                inode: 0,
                volume_id: 0,
            },
        )
        .unwrap();
    assert!(delta.remove(&mut idx, b"/tmp/fx/root/alpha_one.txt"));
    idx.unfreeze();
    assert!(idx.frozen.is_none());
    assert_eq!(before + 1, idx.count());
    assert!(idx.get(new_id).is_some());
    assert_eq!(b"delta_four.txt", idx.name_of(new_id));
    assert!(idx.lookup_path(b"/tmp/fx/root/alpha_one.txt").is_none());
    assert!(idx.lookup_path(b"/tmp/fx/root/sub/beta_two.txt").is_some());
    let l = idx.tri_list(trigram_key(b'd', b'e', b'l'));
    assert!(l.contains(&new_id));

    idx.freeze();
    let buf = {
        let f2 = idx.frozen.as_ref().unwrap();
        snapshot::build(f2, 2, b"", b"", b"")
    };
    let view = snapshot::parse_slice(&buf).unwrap();
    let g = gens.create(2, view.clone());
    idx.publish_snapshot(view);
    gens.publish(g);
    assert!(idx.frozen.is_none());
    assert_eq!(0, idx.delta_count());
    assert!(idx.get(new_id).is_some());
}

#[test]
fn delta_insert_visible_tombstone_hidden_identical_after_compact_ids_stable() {
    let (mut idx, mut delta) = seed_index(
        "/tmp/fx/root",
        &["keep_one.txt", "drop_two.txt", "sub/keep_three.txt"],
    );
    delta.stats.ops_since_compact = 0;

    let new_id = delta
        .insert(
            &mut idx,
            NewRecord {
                parent_path: b"/tmp/fx/root",
                name: b"zeta_new.txt",
                kind: Kind::File,
                flags: 0,
                size: 0,
                mtime_ns: 42,
                inode: 0,
                volume_id: 0,
            },
        )
        .unwrap();
    assert!(delta.remove(&mut idx, b"/tmp/fx/root/drop_two.txt"));
    assert!(!delta.remove(&mut idx, b"/tmp/fx/root/drop_two.txt"));
    assert_eq!(2, delta.ops_since_compact());

    let keep_id = idx.lookup_path(b"/tmp/fx/root/sub/keep_three.txt").unwrap();
    assert!(idx.lookup_path(b"/tmp/fx/root/drop_two.txt").is_none());

    let buf = snapshot::build(&idx, 1, b"", b"", b"");
    let view = snapshot::parse_slice(&buf).unwrap();
    idx.publish_snapshot(view);
    assert_eq!(0, idx.delta_count());

    assert_eq!(Some(new_id), idx.lookup_path(b"/tmp/fx/root/zeta_new.txt"));
    assert_eq!(
        Some(keep_id),
        idx.lookup_path(b"/tmp/fx/root/sub/keep_three.txt")
    );
    assert!(idx.lookup_path(b"/tmp/fx/root/drop_two.txt").is_none());
    assert!(idx.get(new_id).is_some());
}

// ---------------------------------------------------------------------------
// snapshot_compat_test.zig ports (v1 header, flipped checksum, flipped payload, .bak fallback)

fn patch_byte(path: &Path, off: u64, f: impl FnOnce(u8) -> u8) {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    file.seek(SeekFrom::Start(off)).unwrap();
    let mut b = [0u8; 1];
    file.read_exact(&mut b).unwrap();
    b[0] = f(b[0]);
    file.seek(SeekFrom::Start(off)).unwrap();
    file.write_all(&b).unwrap();
}

#[test]
fn snapshot_compat_v1_header_and_corrupt_bytes_and_bak_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (idx, _) = seed_index(
        "/tmp/fx/data",
        &[
            "alpha.txt",
            "sub/beta.txt",
            "gamma.md",
            "sub/delta_test.txt",
        ],
    );
    let buf = snapshot::build(&idx, 1, b"", b"", b"");
    snapshot::write_file(dir, &buf).unwrap();

    // 1. Valid v5 snapshot loads
    let loaded = mmap::load(dir).unwrap();
    assert!(!loaded.from_backup);
    assert_eq!(1, loaded.view.r#gen);

    // 2. Version 1 header is rejected
    patch_byte(&dir.join(snapshot::FILE_NAME), 4, |_| 1);
    assert!(matches!(
        mmap::map_verified(&dir.join(snapshot::FILE_NAME)),
        Err(SnapshotError::CorruptSnapshot)
    ));
    assert!(matches!(
        mmap::load(dir),
        Err(SnapshotError::CorruptSnapshot)
    ));
    assert!(!dir.join(snapshot::FILE_NAME).exists());

    // 3. Flipped checksum byte is rejected
    snapshot::write_file(dir, &buf).unwrap();
    let _ = fs::remove_file(dir.join(snapshot::BAK_NAME));
    patch_byte(&dir.join(snapshot::FILE_NAME), 24 + 3, |b| b ^ 0xff);
    assert!(matches!(
        mmap::load(dir),
        Err(SnapshotError::CorruptSnapshot)
    ));

    // 4. Flipped payload byte is rejected
    snapshot::write_file(dir, &buf).unwrap();
    let _ = fs::remove_file(dir.join(snapshot::BAK_NAME));
    patch_byte(
        &dir.join(snapshot::FILE_NAME),
        (snapshot::HEADER_SIZE + 5) as u64,
        |b| b ^ 0xff,
    );
    assert!(matches!(
        mmap::load(dir),
        Err(SnapshotError::CorruptSnapshot)
    ));

    // 5. Corrupt main with valid .bak falls back to .bak and deletes corrupt main
    snapshot::write_file(dir, &buf).unwrap(); // gen 1
    let buf2 = snapshot::build(&idx, 2, b"", b"", b"");
    snapshot::write_file(dir, &buf2).unwrap(); // gen 2 in main, gen 1 in .bak
    patch_byte(
        &dir.join(snapshot::FILE_NAME),
        (snapshot::HEADER_SIZE + 9) as u64,
        |b| b ^ 0xff,
    );
    let fallback = mmap::load(dir).unwrap();
    assert!(fallback.from_backup);
    assert_eq!(1, fallback.view.r#gen);
    assert!(fallback.view.count() > 0);
    assert!(!dir.join(snapshot::FILE_NAME).exists());

    // 6. Both main and .bak corrupt -> CorruptSnapshot
    fs::copy(dir.join(snapshot::BAK_NAME), dir.join(snapshot::FILE_NAME)).unwrap();
    patch_byte(
        &dir.join(snapshot::FILE_NAME),
        (snapshot::HEADER_SIZE + 9) as u64,
        |b| b ^ 0xff,
    );
    patch_byte(
        &dir.join(snapshot::BAK_NAME),
        (snapshot::HEADER_SIZE + 9) as u64,
        |b| b ^ 0xff,
    );
    assert!(matches!(
        mmap::load(dir),
        Err(SnapshotError::CorruptSnapshot)
    ));
}

// ---------------------------------------------------------------------------
// oneshot_compression_test.zig ports

#[test]
fn compression_posting_sections_are_much_smaller_than_four_bytes_per_posting_and_v3_rejected() {
    let mut files = Vec::new();
    for d in 0..8 {
        for f in 0..40 {
            files.push(format!("project_{d}/component_report_{f}.txt"));
        }
    }
    let file_refs: Vec<&str> = files.iter().map(String::as_str).collect();
    let (idx, _) = seed_index("/tmp/fx/tree", &file_refs);

    let bytes = snapshot::build(&idx, 1, b"", b"", b"");
    let view = snapshot::parse_slice(&bytes).unwrap();
    assert!(view.tri_postings > 0);

    let uncompressed = ((view.tri_postings + view.bi_postings) as usize) * 4;
    let compressed = view.tri_ids().len() + view.bi_ids().len();
    assert!(compressed * 2 < uncompressed);

    // Stamp version to 3 -> rejected with CorruptSnapshot
    let mut doctored = bytes.clone();
    doctored[4..8].copy_from_slice(&3u32.to_le_bytes());
    assert!(matches!(
        snapshot::parse_slice(&doctored),
        Err(SnapshotError::CorruptSnapshot)
    ));
}

// ---------------------------------------------------------------------------
// paths_test.zig ports (hostile file names round-trip byte-exact in Index & Snapshot)

#[test]
fn paths_hostile_names_round_trip_byte_exact_and_finditignore_matches() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path())
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let long_name = format!("{}.txt", "a".repeat(251));
    let mut deep_rel = String::new();
    for i in 1..=60 {
        deep_rel.push_str(&format!("lvl{i:02}/"));
    }
    deep_rel.push_str("deep leaf.txt");

    let rel_paths = [
        "spaces/file with spaces.txt",
        "spaces/ leading space.md",
        long_name.as_str(),
        deep_rel.as_str(),
        "nfc/caf\u{00e9}.txt",
        "nfd/cafe\u{0301}.txt",
        "emoji/🚀 launch 🎉.txt",
        "emoji/👨\u{200d}👩\u{200d}👧\u{200d}👦 family.md",
        "dots/trailing...",
        "dots/ends.with.dot.",
        "dash/-dash-first.txt",
        "dash/--double-dash.md",
        "dash/-",
        "bang/!not-negated.txt",
    ];

    let mut abs_paths = Vec::new();
    for &rel in &rel_paths {
        let full = tmp.path().join(rel);
        if let Some(p) = full.parent() {
            fs::create_dir_all(p).unwrap();
        }
        File::create(&full).unwrap();
        let dir_path = full.parent().unwrap();
        let want = full.file_name().unwrap().as_encoded_bytes();
        let mut found_name: Option<Vec<u8>> = None;
        for ent in fs::read_dir(dir_path).unwrap() {
            let ent = ent.unwrap();
            let nm = ent.file_name().into_encoded_bytes();
            if nm == want {
                found_name = Some(nm);
                break;
            }
            let mut fa = [0u8; 1024];
            let mut fb = [0u8; 1024];
            if fold::fold(&mut fa, &nm) == fold::fold(&mut fb, want) {
                found_name = Some(nm);
            }
        }
        let name = String::from_utf8(found_name.unwrap()).unwrap();
        let rel_dir = Path::new(rel).parent().unwrap().to_string_lossy();
        let full_str = if rel_dir.is_empty() {
            format!("{root}/{name}")
        } else {
            format!("{root}/{rel_dir}/{name}")
        };
        abs_paths.push(full_str);
    }

    let (mut idx, _) = seed_index(&root, &rel_paths);
    for p in &abs_paths {
        let id = idx
            .lookup_path(p.as_bytes())
            .unwrap_or_else(|| panic!("lookup_path missed {p}"));
        assert_ne!(0, id);
        let got = idx.path_alloc(id).unwrap();
        assert_eq!(p.as_bytes(), got.as_slice());
    }

    // Also round-trip through snapshot build + parse
    let snap_bytes = snapshot::build(&idx, 1, b"", b"", b"");
    let view = snapshot::parse_slice(&snap_bytes).unwrap();
    idx.publish_snapshot(view);
    for p in &abs_paths {
        let id = idx.lookup_path(p.as_bytes()).unwrap();
        let got = idx.path_alloc(id).unwrap();
        assert_eq!(p.as_bytes(), got.as_slice());
    }

    // NFC and NFD siblings have distinct record IDs
    let nfc_id = idx.lookup_path(abs_paths[4].as_bytes()).unwrap();
    let nfd_id = idx.lookup_path(abs_paths[5].as_bytes()).unwrap();
    assert_ne!(nfc_id, nfd_id);

    // Off-by-one paths are not found
    assert!(
        idx.lookup_path(format!("{root}/dash/-dash-first.tx").as_bytes())
            .is_none()
    );
    assert!(
        idx.lookup_path(format!("{root}/spaces/file with  spaces.txt").as_bytes())
            .is_none()
    );

    // Hostile .finditignore rules
    let mut rs = findit_core::ignore::RuleSet::new();
    rs.parse(
        b"# hostile names in ignore rules\n\
          ignore me.log\n\
          !keep me.log\n\
          \xf0\x9f\x9a\x80 ignored.txt\n\
          -dash-ignored.txt\n\
          trailing.ignored...\n\
          deep ignored dir/\n\
          *.ignored255\n",
    );
    assert!(rs.is_ignored(b"ignore me.log", false));
    assert!(!rs.is_ignored(b"keep me.log", false));
    assert!(rs.is_ignored("🚀 ignored.txt".as_bytes(), false));
    assert!(!rs.is_ignored("🚀 kept.txt".as_bytes(), false));
    assert!(rs.is_ignored(b"-dash-ignored.txt", false));
    assert!(!rs.is_ignored(b"-dash-kept.txt", false));
    assert!(rs.is_ignored(b"trailing.ignored...", false));
    assert!(rs.is_ignored(b"sub/deep ignored dir", true));
    assert!(!rs.is_ignored(b"sub/deep kept dir", true));
    let long_ign = format!("{}.ignored255", "b".repeat(244));
    assert!(rs.is_ignored(long_ign.as_bytes(), false));
}

// ---------------------------------------------------------------------------
// CP2 review M4: read-only loading never deletes.
// CP2 review M5: roots.scope (`engine.zig:prepareSnapshotRoots`).

fn dir_bytes(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out: Vec<(String, Vec<u8>)> = fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                fs::read(e.path()).unwrap(),
            )
        })
        .collect();
    out.sort();
    out
}

#[test]
fn read_only_load_of_corrupt_primary_leaves_every_file_byte_identical() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (idx, _) = seed_index("/tmp/ro", &["a.txt", "sub/b.txt"]);
    let good = snapshot::build(&idx, 3, b"", b"", b"");
    // Good `.bak`, corrupt primary, and a stray `.tmp` that a deleting loader would remove.
    fs::write(dir.join(snapshot::BAK_NAME), &good).unwrap();
    let mut bad = good.clone();
    bad[snapshot::HEADER_SIZE + 4] ^= 0x5a;
    fs::write(dir.join(snapshot::FILE_NAME), &bad).unwrap();
    fs::write(dir.join(snapshot::TMP_NAME), b"partial").unwrap();
    let before = dir_bytes(dir);

    let loaded = mmap::load_read_only(dir).unwrap();
    assert!(loaded.from_backup);
    assert_eq!(3, loaded.view.r#gen);
    assert_eq!(
        before,
        dir_bytes(dir),
        "read-only load must not touch the directory"
    );

    // Both corrupt → CorruptSnapshot, still nothing deleted.
    fs::write(dir.join(snapshot::BAK_NAME), &bad).unwrap();
    let before2 = dir_bytes(dir);
    assert_eq!(
        Err(SnapshotError::CorruptSnapshot),
        mmap::load_read_only(dir).map(|_| ())
    );
    assert_eq!(before2, dir_bytes(dir));

    // Nothing present → NotFound.
    let empty = tempfile::tempdir().unwrap();
    assert_eq!(
        Err(SnapshotError::NotFound),
        mmap::load_read_only(empty.path()).map(|_| ())
    );

    // The read-write loader is the one that deletes (contrast).
    let loaded_rw = mmap::load(dir);
    assert_eq!(Err(SnapshotError::CorruptSnapshot), loaded_rw.map(|_| ()));
    assert!(!dir.join(snapshot::FILE_NAME).exists());
    assert!(!dir.join(snapshot::TMP_NAME).exists());
}

#[test]
fn roots_scope_match_keeps_snapshot_and_mismatch_or_missing_deletes_it() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (idx, _) = seed_index("/tmp/scope", &["a.txt"]);
    let snap = snapshot::build(&idx, 1, b"", b"", b"");
    let roots: [&[u8]; 2] = [b"/tmp/scope", b"/Volumes/Other"];
    let encoded = snapshot::encode_roots_scope(&roots);
    assert_eq!(b"/tmp/scope\x00/Volumes/Other".to_vec(), encoded);

    // Missing roots.scope → snapshot and cursor are invalidated, scope written.
    fs::write(dir.join(snapshot::FILE_NAME), &snap).unwrap();
    fs::write(dir.join(snapshot::BAK_NAME), &snap).unwrap();
    fs::write(dir.join(snapshot::TMP_NAME), b"x").unwrap();
    fs::write(
        dir.join(snapshot::FSEVENTS_CURSOR_NAME),
        b"1 2 /tmp/scope\n",
    )
    .unwrap();
    assert!(!snapshot::prepare_roots_scope(dir, &roots).unwrap());
    for name in [
        snapshot::FILE_NAME,
        snapshot::BAK_NAME,
        snapshot::TMP_NAME,
        snapshot::FSEVENTS_CURSOR_NAME,
    ] {
        assert!(!dir.join(name).exists(), "{name} must be deleted");
    }
    assert_eq!(
        encoded,
        fs::read(dir.join(snapshot::ROOTS_SCOPE_NAME)).unwrap()
    );
    assert!(!dir.join("roots.scope.tmp").exists());

    // Match → nothing touched.
    fs::write(dir.join(snapshot::FILE_NAME), &snap).unwrap();
    assert!(snapshot::prepare_roots_scope(dir, &roots).unwrap());
    assert_eq!(snap, fs::read(dir.join(snapshot::FILE_NAME)).unwrap());

    // Mismatch (reordered roots) → deleted again.
    let swapped: [&[u8]; 2] = [b"/Volumes/Other", b"/tmp/scope"];
    assert!(!snapshot::prepare_roots_scope(dir, &swapped).unwrap());
    assert!(!dir.join(snapshot::FILE_NAME).exists());
    assert_eq!(
        snapshot::encode_roots_scope(&swapped),
        fs::read(dir.join(snapshot::ROOTS_SCOPE_NAME)).unwrap()
    );

    // Longer previous scope than current (Zig's FileTooBig path) → mismatch.
    fs::write(dir.join(snapshot::FILE_NAME), &snap).unwrap();
    let one: [&[u8]; 1] = [b"/tmp/scope"];
    assert!(!snapshot::prepare_roots_scope(dir, &one).unwrap());
    assert!(!dir.join(snapshot::FILE_NAME).exists());
}
