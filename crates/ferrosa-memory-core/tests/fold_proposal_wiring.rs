//! The fold path must stop writing heuristic guesses as entities.
//!
//! `fold.rs` extracts candidates from a fold summary and writes each one through
//! `smart_ingest` as an entity, discarding every error with `let _ =`. That is
//! the concrete instance of the defect the proposal path exists to fix: nothing
//! decides, nothing validates, and a failure is invisible.
//!
//! These assertions are on the source, because the behaviour they pin is *the
//! absence of a call*: the honest way to check that a write no longer happens is
//! to check the write is not there. Once the fold path routes through a governed
//! proposal store with its own observable effects, these are replaced by
//! behavioural tests on that store.

use std::fs;

fn fold_source() -> String {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/src/fold.rs");
    fs::read_to_string(path).expect("fold.rs is readable")
}

/// The extraction step must not write entities itself.
#[test]
fn the_fold_path_does_not_write_extracted_candidates_as_entities() {
    let source = fold_source();

    // The pattern that must not come back: extract, then immediately ingest each
    // candidate as an entity.
    let writes_loop = source.contains("for (name, entity_type) in candidates");
    assert!(
        !writes_loop,
        "fold.rs still writes extracted candidates as entities; extraction must produce \
         proposals and only a decision may create an entity"
    );
}

/// A discarded error is a silent failure, and this one hid a whole write path.
#[test]
fn the_fold_path_does_not_discard_extraction_errors_silently() {
    let source = fold_source();

    let swallowed = source.contains("let _ = crate::smart_ingest::smart_ingest");
    assert!(
        !swallowed,
        "fold.rs still discards smart_ingest errors with `let _ =`; a failed write must be \
         visible, not silent"
    );
}
