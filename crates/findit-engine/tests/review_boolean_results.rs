//! Review regressions: Boolean clauses are committed once, grouped regex
//! filters compose with OR, and `sort:` orders matches before truncation.

use findit_engine::{Engine, Options};
use std::fs::{File, FileTimes};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

struct Fixture {
    engine: Arc<Engine>,
    _tmp: tempfile::TempDir,
}

impl Fixture {
    fn new(files: &[(&str, &str, u64)]) -> Self {
        Self::with_limit(files, 50)
    }

    fn with_limit(files: &[(&str, &str, u64)], max_results: u32) -> Self {
        Self::with_options(files, max_results, 0)
    }

    /// `shortlist` replaces the relevance shortlist size (0 keeps the default).
    fn with_options(files: &[(&str, &str, u64)], max_results: u32, shortlist: u32) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        for (name, body, mtime) in files {
            let path = tmp.path().join(name);
            std::fs::write(&path, body).unwrap();
            let stamp = UNIX_EPOCH + Duration::from_secs(*mtime);
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(FileTimes::new().set_modified(stamp))
                .unwrap();
        }
        let root = tmp.path().canonicalize().unwrap();
        let path = root.as_os_str().as_encoded_bytes().to_vec();
        let mut options = Options::new(vec![path]);
        options.max_results = max_results;
        if shortlist != 0 {
            options.shortlist_max = shortlist;
        }
        let engine = Engine::create(options).unwrap();
        engine.wait_idle();
        engine.watcher.stop();
        Self { engine, _tmp: tmp }
    }

    /// Names in the engine's returned order, with the error offset.
    fn ordered(&self, query: &str) -> (Vec<String>, u32) {
        let result = self.engine.query(query.as_bytes());
        let names = (0..result.items.len())
            .map(|i| String::from_utf8(result.basename(i).to_vec()).unwrap())
            .collect::<Vec<_>>();
        (names, result.filter_error)
    }

    fn names(&self, query: &str) -> (Vec<String>, u32) {
        let result = self.engine.query(query.as_bytes());
        let mut names = (0..result.items.len())
            .map(|i| String::from_utf8(result.basename(i).to_vec()).unwrap())
            .collect::<Vec<_>>();
        names.sort();
        (names, result.filter_error)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.engine.destroy();
    }
}

#[test]
fn five_or_terms_do_not_lose_matches() {
    let fixture = Fixture::new(&[
        ("alpha.txt", "a", 10),
        ("beta.txt", "b", 10),
        ("gamma.txt", "c", 10),
        ("delta.txt", "d", 10),
        ("epsilon.txt", "e", 10),
    ]);
    let (names, error) = fixture.names("alpha OR beta OR gamma OR delta OR epsilon");
    assert_eq!(error, 0);
    assert_eq!(
        names,
        [
            "alpha.txt",
            "beta.txt",
            "delta.txt",
            "epsilon.txt",
            "gamma.txt"
        ]
    );
}

#[test]
fn distributed_nested_groups_return_their_combinations() {
    let fixture = Fixture::new(&[
        ("alpha gamma.txt", "1", 10),
        ("alpha delta.txt", "2", 10),
        ("beta gamma.txt", "3", 10),
        ("beta delta.txt", "4", 10),
        ("unrelated.txt", "5", 10),
    ]);
    let (names, error) = fixture.names("(alpha OR beta) (gamma OR delta)");
    assert_eq!(error, 0);
    assert_eq!(
        names,
        [
            "alpha delta.txt",
            "alpha gamma.txt",
            "beta delta.txt",
            "beta gamma.txt"
        ]
    );
}

#[test]
fn branch_exclusions_are_not_dropped() {
    let fixture = Fixture::new(&[
        ("report.txt", "1", 10),
        ("report draft.txt", "2", 10),
        ("invoice.txt", "3", 10),
        ("invoice secret.txt", "4", 10),
    ]);
    let (names, error) = fixture.names("report !draft OR invoice !secret");
    assert_eq!(error, 0);
    assert_eq!(names, ["invoice.txt", "report.txt"]);
}

#[test]
fn grouped_regex_filters_apply_to_every_boolean_branch() {
    let fixture = Fixture::new(&[
        ("report.txt", "1", 10),
        ("report draft.txt", "2", 10),
        ("invoice.txt", "3", 10),
        ("invoice final.txt", "4", 10),
    ]);
    let (names, error) = fixture.names("report OR invoice re:(draft|final)");
    assert_eq!(error, 0);
    assert_eq!(names, ["invoice final.txt", "report draft.txt"]);
}

#[test]
fn flag_regex_filters_compose_with_or() {
    let fixture = Fixture::new(&[("INVOICE.txt", "1", 10)]);
    let (names, error) = fixture.names("invoice re:(?i)^invoice\\.txt$");
    assert_eq!(error, 0);
    assert_eq!(names, ["INVOICE.txt"]);
}

#[test]
fn aggregate_overflow_reports_an_error_instead_of_partial_rows() {
    let fixture = Fixture::new(&[("a.txt", "1", 10), ("b.txt", "2", 10)]);
    let (_, error) = fixture.names("a b c d e OR f g h i j");
    assert_ne!(error, 0);
}

#[test]
fn sort_orders_all_matches_before_the_result_limit() {
    let fixture = Fixture::new(&[
        ("beta.txt", "bbb", 300),
        ("alpha.txt", "a", 100),
        ("delta.txt", "dd", 200),
    ]);
    let names = |query: &str| {
        let result = fixture.engine.query(query.as_bytes());
        (0..result.items.len())
            .map(|i| String::from_utf8(result.basename(i).to_vec()).unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names("alpha OR beta OR delta sort:name"),
        ["alpha.txt", "beta.txt", "delta.txt"]
    );
    assert_eq!(
        names("alpha OR beta OR delta sort:modified"),
        ["beta.txt", "delta.txt", "alpha.txt"]
    );
    assert_eq!(
        names("alpha OR beta OR delta sort:size"),
        ["beta.txt", "delta.txt", "alpha.txt"]
    );
}

/// `sort:name` counts digit runs numerically, so the truncated window keeps
/// `file2` instead of `file10`. A byte order would return file1/file10 here,
/// which is exactly the mismatch the review found against the app's
/// `localizedStandardCompare` ordering.
#[test]
fn natural_name_order_decides_the_truncated_window() {
    let fixture = Fixture::with_limit(
        &[
            ("file1.txt", "1", 10),
            ("file2.txt", "2", 10),
            ("file10.txt", "10", 10),
            ("File3.txt", "3", 10),
        ],
        3,
    );
    let names = |query: &str| {
        let result = fixture.engine.query(query.as_bytes());
        (0..result.items.len())
            .map(|i| String::from_utf8(result.basename(i).to_vec()).unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names("file sort:name"),
        ["file1.txt", "file2.txt", "File3.txt"],
        "numeric runs order naturally and case is not significant"
    );
}

/// Re-review R3: a filter-only query is a normal File-types + Sort workflow, so
/// `ext:txt sort:name` must order every match before the limit picks a window
/// instead of returning the newest five in mtime order.
#[test]
fn filter_only_sort_orders_every_match_before_the_limit() {
    let mixed = [
        ("file1.txt", "small", 100),
        ("file2.txt", "small", 200),
        ("file10.txt", "small", 300),
        ("File3.txt", "small", 400),
        ("file-2.txt", "small", 500),
        ("file 2.txt", "small", 600),
        ("file.2.txt", "small", 700),
        ("file_2.txt", "small", 800),
        ("file007.txt", "small", 900),
        ("file7.txt", "largest-body-here", 1000),
        ("file0007.txt", "largest-body-here-too", 1100),
        ("fileé.txt", "small", 1200),
        ("fíle0.txt", "small", 1300),
        ("notes.md", "small", 1400),
    ];
    let fixture = Fixture::with_limit(&mixed, 5);
    let (names, error) = fixture.ordered("ext:txt sort:name");
    assert_eq!(error, 0);
    assert_eq!(
        names,
        [
            "file 2.txt",
            "file-2.txt",
            "file.2.txt",
            "file1.txt",
            "file2.txt"
        ],
        "the five lexically first matches, not the five newest"
    );

    let (names, error) = fixture.ordered("ext:txt sort:size");
    assert_eq!(error, 0);
    assert_eq!(names.len(), 5);
    assert_eq!(
        &names[..2],
        ["file0007.txt", "file7.txt"],
        "the two largest bodies come first; five-byte files keep insert-id order"
    );
}

/// The default relevance shortlist must not discard the requested order's
/// winners: with a tiny shortlist every `aaaa-` name would lose to relevance.
#[test]
fn explicit_sort_chooses_its_own_window_past_the_shortlist() {
    let mut files: Vec<(String, String, u64)> = Vec::new();
    for index in 0..40 {
        files.push((
            format!("zzz-file{index:02}.txt"),
            "body".into(),
            100 + index,
        ));
    }
    for index in 0..5 {
        files.push((
            format!("aaaa-file{index:02}.txt"),
            "body".into(),
            900 + index,
        ));
    }
    let borrowed: Vec<(&str, &str, u64)> = files
        .iter()
        .map(|(name, body, mtime)| (name.as_str(), body.as_str(), *mtime))
        .collect();
    let fixture = Fixture::with_options(&borrowed, 3, 6);
    let (names, error) = fixture.ordered("file sort:name");
    assert_eq!(error, 0);
    assert_eq!(
        names,
        ["aaaa-file00.txt", "aaaa-file01.txt", "aaaa-file02.txt"]
    );
}

/// The same rule at the real 8,000-candidate default shortlist.
#[test]
fn explicit_sort_survives_the_default_shortlist() {
    let mut files: Vec<(String, String, u64)> = Vec::new();
    for index in 0..8_004 {
        files.push((format!("m-file{index:05}.txt"), "body".into(), 100));
    }
    files.push(("aaaa-file.txt".into(), "body".into(), 200));
    let borrowed: Vec<(&str, &str, u64)> = files
        .iter()
        .map(|(name, body, mtime)| (name.as_str(), body.as_str(), *mtime))
        .collect();
    let fixture = Fixture::with_limit(&borrowed, 3);
    let result = fixture.engine.query(b"file sort:name");
    let names: Vec<String> = (0..result.items.len())
        .map(|i| String::from_utf8(result.basename(i).to_vec()).unwrap())
        .collect();
    assert_eq!(result.filter_error, 0);
    assert!(
        result.candidates > 8_000,
        "candidates={}",
        result.candidates
    );
    assert_eq!(
        names,
        ["aaaa-file.txt", "m-file00000.txt", "m-file00001.txt"],
        "the lexically first match survives the default shortlist"
    );
}

/// Re-review R7: a dangling OR after a filter-only term is an error, not a
/// silent filter scan.
#[test]
fn dangling_or_after_a_filter_is_an_error() {
    let fixture = Fixture::new(&[("invoice.pdf", "x", 10), ("notes.txt", "x", 10)]);
    let (_, error) = fixture.names("ext:pdf OR");
    assert_ne!(error, 0);
}

/// Re-review R7: the documented refusal of `!(...)` must reach the engine's
/// error field instead of falling back to the legacy parser.
#[test]
fn negated_group_reports_the_refusal() {
    let fixture = Fixture::new(&[("report.txt", "x", 10), ("notes.txt", "x", 10)]);
    let (_, error) = fixture.names("!(report)");
    assert_ne!(error, 0);
}

/// The `!` guard must not steal a filename that contains `!(`.
#[test]
fn a_bang_parenthesis_in_a_name_stays_one_atom() {
    let fixture = Fixture::new(&[("a!(b).txt", "x", 10), ("other.txt", "x", 10)]);
    let (names, error) = fixture.names("a!(b)");
    assert_eq!(error, 0);
    assert_eq!(names, ["a!(b).txt"]);
}

// ---------------------------------------------------------------------------
// S1: an explicit `sort:` window is chosen from *matches*, not from candidates.
// A candidate that a negative atom, an exact atom or a Boolean branch rejects
// must never consume one of the requested result slots.
// ---------------------------------------------------------------------------

use std::path::Path;

/// An engine over an existing fixture root, so the same fixture can be queried
/// at two different shortlist sizes.
fn engine_over(root: &Path, max_results: u32, shortlist: u32) -> Arc<Engine> {
    let path = root
        .canonicalize()
        .unwrap()
        .as_os_str()
        .as_encoded_bytes()
        .to_vec();
    let mut options = Options::new(vec![path]);
    options.max_results = max_results;
    if shortlist != 0 {
        options.shortlist_max = shortlist;
    }
    let engine = Engine::create(options).unwrap();
    engine.wait_idle();
    engine.watcher.stop();
    engine
}

fn ordered_names(engine: &Engine, query: &str) -> (Vec<String>, u32) {
    let result = engine.query(query.as_bytes());
    let names = (0..result.items.len())
        .map(|i| String::from_utf8(result.basename(i).to_vec()).unwrap())
        .collect::<Vec<_>>();
    (names, result.filter_error)
}

fn write_fixture(root: &Path, files: &[(String, String, u64)]) {
    for (name, body, mtime) in files {
        let path = root.join(name);
        std::fs::write(&path, body).unwrap();
        let stamp = UNIX_EPOCH + Duration::from_secs(*mtime);
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(stamp))
            .unwrap();
    }
}

/// The review's mandatory case: 8,005 candidates (past the default 8,000
/// shortlist) whose five lexically first names are excluded. The limited window
/// must hold the next two matches, at the default shortlist and above it.
#[test]
fn excluded_candidates_never_consume_a_sorted_result_slot() {
    let tmp = tempfile::tempdir().unwrap();
    let mut files: Vec<(String, String, u64)> = Vec::with_capacity(8_005);
    for index in 0..5 {
        files.push((format!("file{index:05}draft.txt"), "body".into(), 100));
    }
    for index in 5..8_005 {
        files.push((
            format!("file{index:05}good.txt"),
            "body".into(),
            100 + index as u64,
        ));
    }
    write_fixture(tmp.path(), &files);

    let expected = ["file00005good.txt", "file00006good.txt"];

    let narrow = engine_over(tmp.path(), 2, 0);
    let (narrow_names, narrow_error) = ordered_names(&narrow, "file !draft sort:name");
    narrow.destroy();

    let wide = engine_over(tmp.path(), 2, 10_000);
    let (wide_names, wide_error) = ordered_names(&wide, "file !draft sort:name");
    wide.destroy();

    assert_eq!(narrow_error, 0, "no filter error at the default shortlist");
    assert_eq!(wide_error, 0, "no filter error above the shortlist");
    assert_eq!(narrow_names, expected, "default 8,000 shortlist");
    assert_eq!(
        wide_names, expected,
        "raising the shortlist changes nothing"
    );
}

/// Several excluded leaders at the default shortlist, below and above it.
#[test]
fn multiple_excluded_leaders_do_not_shorten_the_window() {
    let files = [
        ("a1-draft.txt", "1", 100),
        ("a2-draft.txt", "2", 200),
        ("a3-draft.txt", "3", 300),
        ("b1-good.txt", "4", 400),
        ("b2-good.txt", "5", 500),
        ("b3-good.txt", "6", 600),
    ];
    // Candidates (6) stay under the default shortlist.
    let under = Fixture::with_limit(&files, 2);
    let (names, error) = under.ordered("txt !draft sort:name");
    assert_eq!(error, 0);
    assert_eq!(names, ["b1-good.txt", "b2-good.txt"]);

    // Candidates (6) exceed a 2-entry shortlist.
    let over = Fixture::with_options(&files, 2, 2);
    let (names, error) = over.ordered("txt !draft sort:name");
    assert_eq!(error, 0);
    assert_eq!(names, ["b1-good.txt", "b2-good.txt"]);
}

/// A candidate can reach the scorer through the index and still fail the final
/// substring test: `abc-zbcd` has the `abc` and `bcd` trigrams but not `abcd`.
#[test]
fn approximate_candidates_that_fail_final_matching_do_not_take_slots() {
    let files = [
        ("abc-zbcd1.txt", "1", 100),
        ("abc-zbcd2.txt", "2", 200),
        ("abcd-good1.txt", "3", 300),
        ("abcd-good2.txt", "4", 400),
        ("abcd-good3.txt", "5", 500),
    ];
    let under = Fixture::new(&files);
    let (names, error) = under.ordered("abcd sort:name");
    assert_eq!(error, 0, "candidates={:?}", names);
    assert_eq!(
        names,
        ["abcd-good1.txt", "abcd-good2.txt", "abcd-good3.txt"]
    );

    let over = Fixture::with_options(&files, 2, 2);
    let (names, error) = over.ordered("abcd sort:name");
    assert_eq!(error, 0);
    assert_eq!(names, ["abcd-good1.txt", "abcd-good2.txt"]);
}

/// Boolean alternatives: both branches produce candidates, the exclusion drops
/// the leading ones, and the window still fills from the remaining matches.
#[test]
fn boolean_branches_fill_the_sorted_window_after_exclusions() {
    let files = [
        ("a1-report-draft.txt", "1", 100),
        ("a2-invoice-draft.txt", "2", 200),
        ("a3-report-draft.txt", "3", 300),
        ("b1-invoice.txt", "4", 400),
        ("b2-report.txt", "5", 500),
    ];
    for fixture in [Fixture::new(&files), Fixture::with_options(&files, 2, 2)] {
        let (names, error) = fixture.ordered("report !draft OR invoice !draft sort:name");
        assert_eq!(error, 0);
        assert_eq!(names, ["b1-invoice.txt", "b2-report.txt"]);
    }
}

/// All three explicit orders select their window after matching. The limited
/// answer is compared with the a second engine's *complete* ordered match set.
#[test]
fn every_sort_order_selects_matches_before_the_window() {
    let tmp = tempfile::tempdir().unwrap();
    // Names, sizes and mtimes all lead with the excluded candidates.
    let files = vec![
        ("a1-draft.txt".to_string(), "xxxxxxxxxx".into(), 300),
        ("a2-draft.txt".to_string(), "xxxxxxxx".into(), 200),
        ("a3-draft.txt".to_string(), "xxxxxx".into(), 100),
        ("b1-good.txt".to_string(), "xxxx".into(), 90),
        ("b2-good.txt".to_string(), "xx".into(), 80),
        ("b3-good.txt".to_string(), "x".into(), 70),
    ];
    write_fixture(tmp.path(), &files);

    let narrow = engine_over(tmp.path(), 2, 2);
    let wide = engine_over(tmp.path(), 50, 10_000);
    for query in [
        "txt !draft sort:name",
        "txt !draft sort:modified",
        "txt !draft sort:size",
    ] {
        let (limited, limited_error) = ordered_names(&narrow, query);
        let (unlimited, unlimited_error) = ordered_names(&wide, query);
        assert_eq!(limited_error, 0, "{query}");
        assert_eq!(unlimited_error, 0, "{query}");
        assert_eq!(unlimited.len(), 3, "{query} matches every good file");
        assert!(
            unlimited.iter().all(|name| !name.contains("draft")),
            "{query}: exclusions are dropped from the match set"
        );
        assert_eq!(limited, unlimited[..limited.len()].to_vec(), "{query}");
        assert_eq!(limited.len(), 2, "{query} fills its window from matches");
    }
    narrow.destroy();
    wide.destroy();
}
