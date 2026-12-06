//! S2 proptest targets (`briefs/RUST-REWRITE-AGENT-S2.md` Task 2.6):
//! snapshot loader never panics on arbitrary bytes (returns CorruptSnapshot),
//! history log reader never panics, ignore-file parser never panics.

use findit_core::history::History;
use findit_core::ignore::RuleSet;
use findit_core::snapshot::{self, SnapshotError};
use proptest::prelude::*;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn prop_snapshot_parse_never_panics(
        bytes in proptest::collection::vec(any::<u8>(), 0..8192)
    ) {
        match snapshot::parse_slice(&bytes) {
            Ok(_) | Err(SnapshotError::CorruptSnapshot) | Err(SnapshotError::NotFound) | Err(SnapshotError::Io) => {}
            Err(SnapshotError::NewerVersion) => {
                prop_assert!(bytes.len() >= 8);
                prop_assert_eq!(&bytes[..4], &snapshot::MAGIC);
                prop_assert!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()) > snapshot::VERSION);
            }
        }
    }

    #[test]
    fn prop_history_parse_never_panics(
        bytes in proptest::collection::vec(any::<u8>(), 0..4096)
    ) {
        let (entries, good) = History::parse_log_bytes(&bytes);
        prop_assert!(good <= bytes.len());
        prop_assert!(entries.len() <= bytes.len());
    }

    #[test]
    fn prop_ignore_parse_never_panics(
        text in proptest::collection::vec(any::<u8>(), 0..2048)
    ) {
        let mut rs = RuleSet::new();
        rs.parse(&text);
        let _ = rs.is_ignored(b"src/foo.rs", false);
        let _ = rs.is_ignored(b"build/", true);
        let _ = rs.is_empty();
    }
}
