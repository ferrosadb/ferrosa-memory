//! `fmem pack`: a locked query set sealed into a pack that can be read offline.
//!
//! ## Locked, not merely saved
//!
//! A locked query set is a canonical query plus a scope and hard bounds, and it is what
//! the pack's content hash covers. The recipient cannot widen the scope, raise a bound, or
//! substitute the query: any edit changes the hash and the open refuses. That is what makes
//! the artifact something an owner can hand over without watching it.
//!
//! ## Bounds are the point
//!
//! A query set with no `max_rows` is refused. An unbounded read over a pack the owner is
//! not watching is the failure this shape exists to prevent, so the bound is required
//! rather than defaulted to "everything".
//!
//! ## The key has no default
//!
//! Sealing needs input keying material. A pack silently sealed under a key derived from
//! nothing, or from ambient machine state, is a pack anyone on that machine can open. The
//! key source is therefore required and named.
//!
//! Correctness: Correct when a locked set is refused without bounds or an expiry, the pack
//! carries ciphertext only, the same key opens it and a different one does not, and any
//! edit to the sealed content is detected.

use ferrosa_memory_core::remote_identity::PublicKeyFingerprint;
use ferrosa_memory_p2p::pack::{CipherSuite, PACK_SCHEMA_VERSION, PackProvenanceEnvelope};
use ferrosa_memory_p2p::pack_crypto::{CipherFloor, Secret};
use fmem_cli::pack::{LockError, LockedQuerySet, PackError, PackKey};

// ─── The locked query set ─────────────────────────────────────────────────────────

fn locked() -> LockedQuerySet {
    LockedQuerySet {
        canonical_query: "backpressure".to_owned(),
        scope_tags: vec!["rust".to_owned()],
        max_rows: 50,
        max_derivation_cost: 10_000,
        output_fields: vec!["result".to_owned()],
        expires_at: chrono::Utc::now() + chrono::Duration::days(30),
    }
}

#[test]
fn a_locked_query_set_carries_its_bounds_into_the_artifact() {
    let set = locked();

    let artifact = set.to_artifact();

    let query = artifact
        .query
        .as_deref()
        .expect("the locked set is carried");
    assert!(
        query.contains("max_rows"),
        "the bound must be inside the hashed payload, or it could be raised without \
         detection: {query}"
    );
    assert!(
        query.contains("\"backpressure\""),
        "the query is part of what is locked: {query}"
    );
    assert!(
        query.contains("rust"),
        "the scope must be sealed too: {query}"
    );
    assert!(
        artifact.source.contains(":-"),
        "the artifact's rule source must stay a valid Datalog rule, since the pack \
         validator parses it: {}",
        artifact.source
    );
    assert!(
        artifact.ontology_refs.iter().any(|r| r.contains("rust")),
        "the scope tags are the ontology refs: {:?}",
        artifact.ontology_refs
    );
}

/// A bound that could be edited without detection is not a bound. The source is what the
/// content hash covers.
#[test]
fn the_bounds_are_part_of_the_hashed_payload_not_metadata_beside_it() {
    let mut tighter = locked();
    tighter.max_rows = 5;

    assert_ne!(
        locked().to_artifact().query,
        tighter.to_artifact().query,
        "changing a bound must change the sealed payload"
    );
}

#[test]
fn a_locked_query_set_needs_an_expiry() {
    let mut set = locked();
    set.expires_at = chrono::Utc::now() - chrono::Duration::hours(1);

    let error = set.validate().expect_err("an expired set is not shippable");
    assert!(matches!(error, LockError::Expired), "{error:?}");
}

#[test]
fn a_locked_query_set_needs_a_row_bound() {
    let mut set = locked();
    set.max_rows = 0;

    let error = set.validate().expect_err("no bound is not a bound");
    assert!(matches!(error, LockError::Unbounded { .. }), "{error:?}");
    assert!(
        format!("{error}").contains("max-rows"),
        "the error must name the flag to use: {error}"
    );
}

#[test]
fn a_locked_query_set_needs_a_derivation_bound() {
    let mut set = locked();
    set.max_derivation_cost = 0;

    let error = set.validate().expect_err("no derivation bound");
    assert!(matches!(error, LockError::Unbounded { .. }), "{error:?}");
}

#[test]
fn a_locked_query_set_needs_a_scope() {
    let mut set = locked();
    set.scope_tags.clear();

    let error = set
        .validate()
        .expect_err("an unscoped set reads the whole graph");
    assert!(
        format!("{error}").contains("scope"),
        "the error must say the scope is missing: {error}"
    );
}

#[test]
fn a_locked_query_set_needs_a_query() {
    let mut set = locked();
    set.canonical_query = "   ".to_owned();

    assert!(
        set.validate().is_err(),
        "an empty query is not a locked set"
    );
}

// ─── The key ──────────────────────────────────────────────────────────────────────

#[test]
fn a_pack_key_is_required_and_has_no_default() {
    // There is no `PackKey::default()`. This test documents that the type deliberately
    // offers no way to seal under an accidental key.
    let key = PackKey::new(Secret::random(32));
    assert!(key.material().len() >= 32);
}

#[test]
fn a_key_file_is_read_and_a_missing_one_is_named_in_the_error() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("absent");

    let error = PackKey::from_file(&path).expect_err("no such key file");
    assert!(
        format!("{error}").contains("absent"),
        "the error must name the path tried: {error}"
    );
}

#[test]
fn a_key_file_shorter_than_the_minimum_is_refused() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("short");
    std::fs::write(&path, b"tooshort").expect("write");

    let error = PackKey::from_file(&path).expect_err("too little key material");
    assert!(
        format!("{error}").contains("32") || format!("{error}").contains("short"),
        "the error should say what a usable key looks like: {error}"
    );
}

#[test]
fn a_generated_key_round_trips_through_a_file() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("key");

    PackKey::generate_to_file(&path).expect("generate");
    let loaded = PackKey::from_file(&path).expect("reload");

    assert_eq!(loaded.material().len(), 32);
    // The key file is a secret: it must not be world-readable.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
        assert_eq!(
            mode & 0o077,
            0,
            "a key file must not be readable by group or other; mode was {:o}",
            mode & 0o777
        );
    }
}

// ─── Sealing round trip ───────────────────────────────────────────────────────────

fn fingerprint(seed: &str) -> PublicKeyFingerprint {
    PublicKeyFingerprint(seed.to_owned())
}

/// The reader this pack was sealed for: the OPENER's own identity, which is what binds the
/// content key. A pack is not opened with its own recorded fingerprint.
fn learner() -> PublicKeyFingerprint {
    fingerprint("learner-bbbb")
}

fn provenance() -> PackProvenanceEnvelope {
    PackProvenanceEnvelope {
        teacher_instance_id: ferrosa_memory_core::remote_identity::InstanceId::new(),
        teacher_fingerprint: fingerprint("teacher-aaaa"),
        learner_fingerprint: fingerprint("learner-bbbb"),
        request_id: None,
        source_namespace: "default".to_owned(),
    }
}

#[test]
fn sealing_produces_ciphertext_and_the_same_key_opens_it() {
    let key = PackKey::new(Secret::random(32));
    let set = locked();

    let sealed =
        fmem_cli::pack::seal(&set, &key, &provenance(), CipherSuite::Aes256Gcm).expect("seal");

    // The pack is ciphertext by type: no plaintext field, and no way to read one out.
    assert!(
        sealed.pack_ref().ciphertext_len() > 0,
        "there must be ciphertext"
    );
    assert!(sealed.pack_ref().chunk_count() >= 1);

    let opened = fmem_cli::pack::open(&sealed, &key, &learner()).expect("the same key opens it");
    assert_eq!(
        opened.locked_query_set(),
        &set,
        "what came out must equal what went in"
    );
}

#[test]
fn a_different_key_does_not_open_the_pack() {
    let sealed = fmem_cli::pack::seal(
        &locked(),
        &PackKey::new(Secret::random(32)),
        &provenance(),
        CipherSuite::Aes256Gcm,
    )
    .expect("seal");

    let error = fmem_cli::pack::open(&sealed, &PackKey::new(Secret::random(32)), &learner())
        .expect_err("the wrong key must not open it");

    assert!(
        matches!(error, PackError::Crypto { .. }),
        "an open failure must be a crypto failure, not a parse of garbage: {error:?}"
    );
}

#[test]
fn a_pack_for_one_learner_does_not_open_for_another() {
    let key = PackKey::new(Secret::random(32));
    let mut other = provenance();
    other.learner_fingerprint = fingerprint("learner-different");

    let sealed =
        fmem_cli::pack::seal(&locked(), &key, &other, CipherSuite::Aes256Gcm).expect("seal");
    let error = fmem_cli::pack::open(&sealed, &key, &learner())
        .expect_err("the content key is bound to the fingerprint pair");

    assert!(matches!(error, PackError::Crypto { .. }), "{error:?}");
}

/// The sealed bytes are what a host stores. Anything that edits them must be detected
/// rather than silently opened.
#[test]
fn a_edited_ciphertext_is_detected() {
    let key = PackKey::new(Secret::random(32));
    let sealed =
        fmem_cli::pack::seal(&locked(), &key, &provenance(), CipherSuite::Aes256Gcm).expect("seal");

    let mut tampered = sealed.pack_ref().clone();
    if let Some(chunk) = tampered.chunks.first_mut() {
        chunk.ciphertext[0] ^= 0xff;
    }
    let tampered = fmem_cli::pack::SealedPack::from_parts(tampered, locked(), provenance());

    let error = fmem_cli::pack::open(&tampered, &key, &learner()).expect_err("AEAD must reject it");
    assert!(matches!(error, PackError::Crypto { .. }), "{error:?}");
}

// ─── The round trip through a file ─────────────────────────────────────────────────

#[test]
fn a_sealed_pack_writes_to_a_file_and_reads_back() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("q.knp");
    let key = PackKey::new(Secret::random(32));

    // Capture the time-dependent fixture once; a second locked() may cross a second.
    let expected = locked();
    let sealed =
        fmem_cli::pack::seal(&expected, &key, &provenance(), CipherSuite::Aes256Gcm).expect("seal");
    fmem_cli::pack::write_pack(&path, &sealed).expect("write");

    let loaded = fmem_cli::pack::read_pack(&path).expect("read");
    assert_eq!(
        loaded.pack_ref().manifest.pack_id,
        sealed.pack_ref().manifest.pack_id
    );
    assert_eq!(
        loaded.pack_ref().manifest.schema_version,
        PACK_SCHEMA_VERSION,
        "the schema version travels with the pack so a reader can refuse an unknown one"
    );
    let opened = fmem_cli::pack::open(&loaded, &key, &learner()).expect("open after reload");
    let got = opened.locked_query_set();
    assert_eq!(got.canonical_query, expected.canonical_query);
    assert_eq!(got.scope_tags, expected.scope_tags);
    assert_eq!(got.max_rows, expected.max_rows);
    assert_eq!(got.max_derivation_cost, expected.max_derivation_cost);
    assert_eq!(got.output_fields, expected.output_fields);
    assert_eq!(
        got.expires_at.timestamp(),
        expected.expires_at.timestamp(),
        "the expiry survives to the second"
    );
}

/// `info` prints the manifest, which holds no plaintext, so it is safe on an untrusted
/// pack -- and it must not need the key.
#[test]
fn the_manifest_can_be_read_without_the_key() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("q.knp");
    let sealed = fmem_cli::pack::seal(
        &locked(),
        &PackKey::new(Secret::random(32)),
        &provenance(),
        CipherSuite::Aes256Gcm,
    )
    .expect("seal");
    fmem_cli::pack::write_pack(&path, &sealed).expect("write");

    let loaded = fmem_cli::pack::read_pack(&path).expect("read without a key");
    let shown = fmem_cli::pack::render_info(&loaded);

    assert!(
        shown.contains(&loaded.pack_ref().manifest.pack_id.to_string()),
        "{shown}"
    );
    assert!(
        shown.contains("ciphertext") || shown.contains("bytes"),
        "the info output should say the payload is ciphertext: {shown}"
    );
    assert!(
        !shown.contains("backpressure"),
        "the manifest holds no plaintext, so info must not print any: {shown}"
    );
}

#[test]
fn reading_a_file_that_is_not_a_pack_is_a_named_error() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("nope.knp");
    std::fs::write(&path, b"this is not a pack").expect("write");

    let error = fmem_cli::pack::read_pack(&path).expect_err("not a pack");
    assert!(
        format!("{error}").contains("pack"),
        "the error must say what was expected: {error}"
    );
}

#[test]
fn the_floor_is_enforced_on_the_way_in() {
    // A floor above the suite used to seal must refuse to open, not downgrade.
    let key = PackKey::new(Secret::random(32));
    let sealed =
        fmem_cli::pack::seal(&locked(), &key, &provenance(), CipherSuite::Aes256Gcm).expect("seal");

    let error = fmem_cli::pack::open_with_floor(&sealed, &key, &learner(), CipherFloor(999))
        .expect_err("a floor above the suite must refuse");
    assert!(matches!(error, PackError::Crypto { .. }), "{error:?}");
}
