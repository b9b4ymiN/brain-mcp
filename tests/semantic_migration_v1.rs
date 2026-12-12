//! Task 2.3 — Backfill and cutover (RED stage).
//!
//! Encodes GOAL-vNext §13 Task 2.3 DoD:
//! - migration report แสดง migrated/skipped/ambiguous/error ทุก record
//! - LLM-backfilled claims เริ่มเป็น proposed ไม่ใช่ confirmed
//! - old/new read parity ผ่าน acceptance corpus ก่อน cutover
//! - rollback และ rerun migration idempotent
//!
//! Task 2.2 left `claim_status.entity_id` nullable precisely so a legacy
//! store (or a row that lost its entity binding) could be backfilled without
//! a destructive migration. This file proves that backfill path.

use std::fs;
use std::path::Path;

use chrono::Utc;
use llm_wiki::semantic::{
    CaptureCommand, ClaimDraft, ConfirmCommand, PrivacyLabel, ProposeCommand, SemanticConfig,
    SemanticError, SemanticStore, TrustedContext,
};
use serde_json::json;
use tempfile::TempDir;

fn enabled(parent: &Path) -> SemanticConfig {
    SemanticConfig::enabled_for(parent)
}

fn fixture() -> (TempDir, SemanticStore, TrustedContext) {
    let parent = tempfile::tempdir().expect("fixture parent");
    let root = parent.path().join("semantic-store");
    let (store, _admin) = SemanticStore::create(&root, enabled(parent.path())).expect("create");
    let context = store.trusted_context();
    (parent, store, context)
}

fn capture(operation_id: &str, bytes: &[u8]) -> CaptureCommand {
    CaptureCommand {
        operation_id: operation_id.to_owned(),
        bytes: bytes.to_vec(),
        media_type: "text/plain; charset=utf-8".to_owned(),
    }
}

fn stock_draft(subject: &str, value: i64) -> ClaimDraft {
    ClaimDraft {
        subject: subject.to_owned(),
        predicate: "target_price".to_owned(),
        value: json!(value),
        claim_kind: "external_fact".to_owned(),
        domain: Some("stocks".to_owned()),
        confidence_basis_points: 8_000,
        privacy_label: PrivacyLabel::LocalOnly,
        valid_from: None,
        valid_to: None,
        space: None,
    }
}

/// Confirm one evidence-backed claim, returning the confirm operation id.
fn confirm_evidence(
    store: &SemanticStore,
    context: &TrustedContext,
    tag: &str,
    subject: &str,
    value: i64,
) -> String {
    store
        .capture(
            context,
            capture(&format!("cap-{tag}"), format!("evidence {tag}").as_bytes()),
        )
        .unwrap();
    store
        .propose(
            context,
            ProposeCommand {
                operation_id: format!("prop-{tag}"),
                capture_operation_id: format!("cap-{tag}"),
                draft: stock_draft(subject, value),
            },
        )
        .unwrap();
    let confirm_op = format!("confirm-{tag}");
    store
        .confirm(
            context,
            ConfirmCommand {
                operation_id: confirm_op.clone(),
                proposal_operation_id: format!("prop-{tag}"),
            },
        )
        .unwrap();
    confirm_op
}

// =============================================================================
// DoD bullet 1 — migration report classifies every record
// =============================================================================

/// A dry run over a store with two confirmed claims (both already bound to
/// entities by Task 2.2's confirm path) reports zero migrations needed and
/// classifies both rows as `skipped` (already have an entity_id). Nothing is
/// mutated.
#[test]
fn dry_run_classifies_already_bound_rows_as_skipped() {
    let (_parent, store, context) = fixture();
    confirm_evidence(&store, &context, "a", "GULF", 58);
    confirm_evidence(&store, &context, "b", "PTT", 160);

    let report = store
        .backfill_entity_ids(&context, true)
        .expect("dry run backfill");

    assert_eq!(report.migrated, 0, "dry run must not migrate");
    assert_eq!(report.skipped, 2, "both rows already have entity_id");
    assert_eq!(report.ambiguous, 0);
    assert_eq!(report.error, 0);
    assert_eq!(report.records.len(), 2);
    for record in &report.records {
        assert_eq!(
            record.outcome, "skipped",
            "every already-bound row is skipped"
        );
    }
}

/// A store with one legacy row whose `entity_id` is NULL (simulated by
/// clearing it) is migrated on apply, and the report records it as
/// `migrated`. The row ends up with a non-null entity_id afterwards.
#[test]
fn apply_migrates_legacy_null_entity_id_rows() {
    let (_parent, store, context) = fixture();
    confirm_evidence(&store, &context, "a", "GULF", 58);

    // Simulate a legacy row by nulling its entity_id directly.
    store.null_entity_id_for_test("stocks", "GULF", "target_price");

    let report = store
        .backfill_entity_ids(&context, false)
        .expect("apply backfill");

    assert_eq!(report.migrated, 1);
    assert_eq!(report.skipped, 0);
    assert_eq!(report.error, 0);
    assert_eq!(report.records.len(), 1);
    assert_eq!(report.records[0].outcome, "migrated");

    // The row now resolves to a real entity.
    let view = store
        .claims_current(
            store.ledger_head().unwrap(),
            Utc::now(),
            "stocks",
            "GULF",
            "target_price",
        )
        .unwrap();
    assert_eq!(view.active.len(), 1);
    assert!(
        view.active[0].entity_id.is_some(),
        "entity_id must be populated after backfill"
    );
}

/// A row whose subject cannot be resolved to any entity (corrupt/manual
/// insert with no alias) is classified as `ambiguous`, not `error` — the
/// migration does not guess, and does not abort the whole run.
#[test]
fn unresolvable_row_is_ambiguous_not_error() {
    let (_parent, store, context) = fixture();
    confirm_evidence(&store, &context, "a", "GULF", 58);

    // Insert a second claim_status row with a subject that has no entity and
    // no alias, simulating an orphan from a partial import.
    store.insert_orphan_claim_status_for_test("stocks", "GHOST", "target_price");

    let report = store
        .backfill_entity_ids(&context, false)
        .expect("apply backfill");

    let ghost = report
        .records
        .iter()
        .find(|r| r.subject == "GHOST")
        .expect("ghost row reported");
    assert_eq!(ghost.outcome, "ambiguous");
    // The legitimate row still migrated/skipped fine — one bad row doesn't
    // abort the batch.
    assert_eq!(report.error, 0);
}

// =============================================================================
// DoD bullet 2 — LLM-backfilled claims start as proposed
// =============================================================================

/// The backfill path only populates `entity_id` on ALREADY-confirmed claims;
/// it never creates new confirmed claims. New LLM-derived claims must still
/// go through `propose_inference`, which emits `claim_proposed` (status
/// `proposed`), never `claim_confirmed`. This is the §5 Memory Policy rule
/// "AI inference/reflection → Proposed" enforced at the API surface, and
/// backfill does not bypass it.
#[test]
fn backfill_never_promotes_an_llm_claim_to_confirmed() {
    let (_parent, store, context) = fixture();

    // An LLM worker proposes an inference (no evidence → unsupported).
    let outcome = store
        .propose_inference(
            &context,
            llm_wiki::semantic::ProposeInferenceCommand {
                operation_id: "llm-1".to_owned(),
                evidence_capture_operation_ids: vec![],
                method: "llm_extract".to_owned(),
                model: Some("zai-glm".to_owned()),
                prompt_version: Some("v1".to_owned()),
                subject_validator_version: None,
                draft: stock_draft("GULF", 60),
            },
        )
        .expect("propose_inference");

    assert_eq!(outcome.event.event_type, "claim_proposed");

    // The unsupported inference cannot be confirmed (TM-002 gate).
    assert!(matches!(
        store.confirm(
            &context,
            ConfirmCommand {
                operation_id: "confirm-llm".to_owned(),
                proposal_operation_id: "llm-1".to_owned(),
            },
        ),
        Err(SemanticError::UnsupportedInference)
    ));

    // Backfill operates only on confirmed claims — the unconfirmed LLM
    // proposal is not in claim_status at all, so it is invisible to
    // backfill. Nothing gets promoted.
    let report = store
        .backfill_entity_ids(&context, false)
        .expect("backfill");
    assert_eq!(report.migrated, 0);
    assert_eq!(report.skipped, 0);
}

// =============================================================================
// DoD bullet 3 — old/new read parity
// =============================================================================

/// Read parity: the claim set returned by `all_claims_current` before and
/// after a backfill is identical in every field EXCEPT the newly-populated
/// `entity_id`. The bitemporal bucketing, value, subject, predicate, and
/// provenance are unchanged — backfill is a metadata fix, not a semantic
/// mutation.
#[test]
fn read_parity_holds_across_backfill() {
    let (_parent, store, context) = fixture();
    confirm_evidence(&store, &context, "a", "GULF", 58);
    confirm_evidence(&store, &context, "b", "PTT", 160);

    let before = store
        .all_claims_current(store.ledger_head().unwrap(), Utc::now())
        .unwrap();

    // Wipe entity bindings to force a real migration.
    store.null_all_entity_ids_for_test();
    let report = store.backfill_entity_ids(&context, false).unwrap();
    assert_eq!(report.migrated, 2);

    let after = store
        .all_claims_current(store.ledger_head().unwrap(), Utc::now())
        .unwrap();

    assert_eq!(before.active.len(), after.active.len());
    for (b, a) in before.active.iter().zip(after.active.iter()) {
        assert_eq!(b.claim_id, a.claim_id);
        assert_eq!(b.subject, a.subject, "subject unchanged");
        assert_eq!(b.predicate, a.predicate);
        assert_eq!(b.value, a.value, "value unchanged");
        assert_eq!(b.claim_kind, a.claim_kind);
        assert_eq!(b.provenance_kind, a.provenance_kind);
        assert_eq!(b.origin, a.origin);
        // entity_id was None before (nulled) and Some after (migrated).
        assert!(b.entity_id.is_none() || b.entity_id == a.entity_id);
        assert!(a.entity_id.is_some(), "entity_id populated after backfill");
    }
}

// =============================================================================
// DoD bullet 4 — rollback + rerun idempotent
// =============================================================================

/// Rerunning backfill is idempotent: a second run finds every row already
/// bound and reports them all as `skipped`, with zero new migrations.
#[test]
fn rerun_backfill_is_idempotent() {
    let (_parent, store, context) = fixture();
    confirm_evidence(&store, &context, "a", "GULF", 58);
    store.null_entity_id_for_test("stocks", "GULF", "target_price");

    let first = store.backfill_entity_ids(&context, false).unwrap();
    assert_eq!(first.migrated, 1);

    let second = store.backfill_entity_ids(&context, false).unwrap();
    assert_eq!(second.migrated, 0, "second run migrates nothing");
    assert_eq!(second.skipped, 1, "the row is now skipped");
}

/// Rollback: clearing the entity bindings back to NULL (simulating a revert
/// of the migration) does not corrupt the store — claims remain queryable by
/// subject string, and a fresh backfill restores the bindings. The claim
/// payload (subject/predicate/value/provenance) is never touched by
/// backfill, so reverting only the entity_id column is lossless.
#[test]
fn rollback_to_null_bindings_is_lossless_and_recoverable() {
    let (_parent, store, context) = fixture();
    confirm_evidence(&store, &context, "a", "GULF", 58);

    store.backfill_entity_ids(&context, false).unwrap();
    let populated = store
        .claims_current(
            store.ledger_head().unwrap(),
            Utc::now(),
            "stocks",
            "GULF",
            "target_price",
        )
        .unwrap();
    assert!(populated.active[0].entity_id.is_some());

    // "Roll back" the migration by nulling bindings again.
    store.null_entity_id_for_test("stocks", "GULF", "target_price");
    let rolled_back = store
        .claims_current(
            store.ledger_head().unwrap(),
            Utc::now(),
            "stocks",
            "GULF",
            "target_price",
        )
        .unwrap();
    // Claim is still fully readable — only entity_id is None.
    assert_eq!(rolled_back.active[0].subject, "GULF");
    assert_eq!(rolled_back.active[0].value, json!(58));
    assert!(rolled_back.active[0].entity_id.is_none());

    // Re-running backfill recovers the binding.
    store.backfill_entity_ids(&context, false).unwrap();
    let recovered = store
        .claims_current(
            store.ledger_head().unwrap(),
            Utc::now(),
            "stocks",
            "GULF",
            "target_price",
        )
        .unwrap();
    assert!(recovered.active[0].entity_id.is_some());
    // And the entity_id is stable across rollback/recover (same entity).
    assert_eq!(populated.active[0].entity_id, recovered.active[0].entity_id);
}

// =============================================================================
// Phase Reform Task 1 — v3→v4 upgrade-path predicate
// =============================================================================

/// Reads the schema_version field out of `<root>/store.marker.json`. Mirrors
/// the helper in `tests/recovery_integration_v1.rs` so this file's v3→v4 tests
/// can stage a v3 store independently of the fresh-store DDL version (which
/// bumps to v4 in Task 6). Without staging, a test that calls
/// `plan_schema_upgrade(3, 4)` against a fresh store would pass today only
/// because `CURRENT_DISK_SCHEMA_VERSION == 3`, and break the moment Task 6
/// bumps it — with a confusing from-mismatch error rather than a real failure.
fn read_marker_schema_version(root: &Path) -> u8 {
    let bytes = fs::read(root.join("store.marker.json")).expect("read marker");
    let value: serde_json::Value = serde_json::from_slice(&bytes).expect("marker parses");
    value
        .get("schema_version")
        .and_then(|v| v.as_u64())
        .expect("marker has schema_version") as u8
}

/// Rewrites the on-disk marker's `schema_version` to `to`. The in-memory
/// `SemanticStore` instance is unaffected (its `marker` was read on open);
/// the next `open_for_upgrade()` picks up the rewritten marker. Used to stage
/// a v3 store for the v3→v4 upgrade tests — the marker is rewritten AFTER the
/// store is dropped so the SQLite file is not contended.
fn rewrite_marker_schema_version(root: &Path, to: u8) {
    let path = root.join("store.marker.json");
    let bytes = fs::read(&path).expect("read marker");
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).expect("marker parses");
    value["schema_version"] = json!(to);
    let rewritten = serde_json::to_vec(&value).expect("serialize marker");
    fs::write(&path, rewritten).expect("rewrite marker");
}

/// Stage a v3 store: `fixture()` creates a fresh store (at whatever
/// `CURRENT_DISK_SCHEMA_VERSION` is — v4 after Task 6), close it, then
/// rewrite its on-disk marker to schema_version=3 AND recreate the
/// `entities`/`entity_aliases` tables in their v3 shape (with the `domain`
/// column and the old composite constraints). Returns the parent tempdir +
/// the store root so the test can `open_for_upgrade()` against a GENUINE v3
/// store — both the marker and the table shapes are v3. This is essential for
/// the forward/reverse migration tests, which inject legacy rows that include
/// the `domain` column.
fn fixture_at_v3() -> (TempDir, std::path::PathBuf) {
    let parent = tempfile::tempdir().expect("fixture parent");
    let root = parent.path().join("semantic-store");
    let (_store, _admin) =
        SemanticStore::create(&root, enabled(parent.path())).expect("create");
    // `_store` dropped here — closes the connection so the SQLite file is
    // not contended when we rewrite the marker + recreate tables.
    drop(_store);
    rewrite_marker_schema_version(&root, 3);
    // Recreate the entities + entity_aliases tables in v3 shape. The fresh
    // store's tables are v4 (no domain column); the migration tests need the
    // v3 shape to inject legacy fragmented rows.
    let conn = rusqlite::Connection::open(root.join("semantic.sqlite3"))
        .expect("open for v3 table recreation");
    conn.execute_batch(
        "DROP TABLE entities;\
         CREATE TABLE entities(\
           entity_id TEXT PRIMARY KEY,\
           domain TEXT NOT NULL,\
           canonical_subject TEXT NOT NULL,\
           created_at TEXT NOT NULL,\
           UNIQUE(domain, canonical_subject)\
         );\
         DROP TABLE entity_aliases;\
         CREATE TABLE entity_aliases(\
           domain TEXT NOT NULL,\
           alias TEXT NOT NULL,\
           entity_id TEXT NOT NULL,\
           kind TEXT NOT NULL,\
           aliased_at_event_seq INTEGER NOT NULL,\
           PRIMARY KEY(domain, alias, entity_id)\
         );",
    )
    .expect("recreate v3-shaped tables");
    drop(conn);
    assert_eq!(
        read_marker_schema_version(&root),
        3,
        "test setup: marker staged at v3"
    );
    (parent, root)
}

/// Stage a v4 store: `SemanticStore::create` produces a fresh store at
/// `CURRENT_DISK_SCHEMA_VERSION` (v5 after the FTS5 Task 6 bump), close it,
/// then rewrite its on-disk marker to schema_version=4 AND restore the
/// `claim_status` table to its v4 shape (8 columns, NO `value_flat`) and drop
/// the three `claim_status_*` sync triggers + the `claim_search_fts` virtual
/// table that the fresh-store DDL installed. Returns the parent tempdir + the
/// store root so the v4→v5 tests can `open_for_upgrade()` against a GENUINE v4
/// store — both the marker and the FTS5 artifact shape are v4. This mirrors
/// [`fixture_at_v3`] and is essential after Task 6: without staging, a test
/// that calls `plan_schema_upgrade(4, 5)` against a fresh store fails with
/// "plan from=4 does not match live marker schema_version=5" rather than
/// exercising the v4→v5 path it claims to test. The v4 `claim_status` shape
/// here is byte-identical to what `run_fts5_reverse` produces (see
/// `claim_status_fts5_rollback` in src/semantic.rs).
fn fixture_at_v4() -> (TempDir, std::path::PathBuf) {
    let parent = tempfile::tempdir().expect("fixture parent");
    let root = parent.path().join("semantic-store");
    let (_store, _admin) =
        SemanticStore::create(&root, enabled(parent.path())).expect("create");
    // `_store` dropped here — closes the connection so the SQLite file is
    // not contended when we rewrite the marker + restore v4 table shapes.
    drop(_store);
    rewrite_marker_schema_version(&root, 4);
    // Restore the v4 FTS5 artifact shape: drop the triggers first (so no
    // AFTER-trigger fires while we rewrite claim_status), drop the FTS5
    // virtual table, then recreate claim_status WITHOUT value_flat. The
    // fresh store's claim_status is empty, so the INSERT INTO ... SELECT
    // carries zero rows but preserves the exact column list for shape parity.
    let conn = rusqlite::Connection::open(root.join("semantic.sqlite3"))
        .expect("open for v4 table recreation");
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS claim_status_au;\
         DROP TRIGGER IF EXISTS claim_status_ad;\
         DROP TRIGGER IF EXISTS claim_status_ai;\
         DROP TABLE IF EXISTS claim_search_fts;\
         CREATE TABLE claim_status_fts5_reform(\
           claim_id TEXT PRIMARY KEY,\
           domain TEXT NOT NULL,\
           subject TEXT NOT NULL,\
           predicate TEXT NOT NULL,\
           confirmed_event_seq INTEGER NOT NULL,\
           superseded_by_event_seq INTEGER,\
           retracted_at_event_seq INTEGER,\
           entity_id TEXT\
         );\
         INSERT INTO claim_status_fts5_reform(\
           claim_id, domain, subject, predicate, confirmed_event_seq,\
           superseded_by_event_seq, retracted_at_event_seq, entity_id\
         ) \
         SELECT claim_id, domain, subject, predicate, confirmed_event_seq,\
                superseded_by_event_seq, retracted_at_event_seq, entity_id \
         FROM claim_status;\
         DROP TABLE claim_status;\
         ALTER TABLE claim_status_fts5_reform RENAME TO claim_status;",
    )
    .expect("restore v4-shaped claim_status");
    drop(conn);
    assert_eq!(
        read_marker_schema_version(&root),
        4,
        "test setup: marker staged at v4"
    );
    (parent, root)
}

/// Phase Reform Task 1: the v3→v4 upgrade path is recognized as a known
/// migration route. Pre-Task-1 this returned `unsupported schema upgrade
/// path` because only `(2, 3)` was in the predicate's match; the `(3, 4)` arm
/// now makes `plan_schema_upgrade(3, 4)` succeed. The store is staged at v3
/// via [`fixture_at_v3`] so this test asserts what its name claims and
/// survives the Task 6 bump of `CURRENT_DISK_SCHEMA_VERSION` to 4.
#[test]
fn v3_to_v4_upgrade_path_is_known() {
    let (_parent, root) = fixture_at_v3();
    let store =
        SemanticStore::open_for_upgrade(&root, enabled(_parent.path())).expect("open staged v3");
    assert_eq!(store.schema_version(), 3, "live marker is at v3 pre-upgrade");

    let plan = store.plan_schema_upgrade(3, 4).expect("plan v3→v4");
    assert!(plan.is_reversible(), "v3→v4 plan must be reversible");
    assert_eq!(plan.from_version, 3);
    assert_eq!(plan.to_version, 4);
    assert_eq!(plan.steps.len(), 1, "v3→v4 is one step");
}

/// Phase Reform Task 2: planning a v3→v4 upgrade yields a reversible plan
/// whose step description names the entity consolidation. The plan is the
/// audit-trail contract an operator reads before `execute_schema_upgrade`;
/// it must advertise reversibility or `execute_schema_upgrade` will refuse it.
#[test]
fn v3_to_v4_plan_is_reversible_and_names_consolidation() {
    let (_parent, root) = fixture_at_v3();
    let store =
        SemanticStore::open_for_upgrade(&root, enabled(_parent.path())).expect("open staged v3");
    let plan = store.plan_schema_upgrade(3, 4).expect("plan v3→v4");
    assert!(plan.is_reversible(), "v3→v4 plan must be reversible");
    assert!(
        plan.steps.iter().any(|s| s.description.contains("entity")
            && s.description.contains("consolidat")),
        "plan must describe the entity consolidation; got steps: {:?}",
        plan.steps
    );
    assert_eq!(plan.from_version, 3);
    assert_eq!(plan.to_version, 4);
}

/// Phase Reform Task 3: forward v3→v4 migration collapses two entities that
/// share a canonical_subject onto one (most-claims-wins target). We construct
/// the legacy fragmented state by hand (insert two rows with the same
/// canonical_subject but different domains), run execute_schema_upgrade, and
/// assert they collapse to one.
#[test]
fn v3_to_v4_forward_consolidates_fragmented_entities() {
    use rusqlite::Connection;

    let (_parent, root) = fixture_at_v3();
    // Construct legacy fragmentation directly: two entities with the same
    // canonical_subject but different domains (the pre-reform invariant).
    // We use a second connection to the same SQLite file. The store's own
    // connection must be dropped first to avoid locking — fixture_at_v3
    // already drops the store before returning, so the file is free.
    let db_path = root.join("semantic.sqlite3");
    let conn = Connection::open(&db_path).expect("open db");
    conn.execute(
        "INSERT INTO entities(entity_id, domain, canonical_subject, created_at) \
         VALUES ('aaaaaaaa-0000-7000-8000-000000000001', 'business', 'CATL', '2026-07-01T00:00:00Z')",
        [],
    ).expect("insert dup entity 1");
    conn.execute(
        "INSERT INTO entities(entity_id, domain, canonical_subject, created_at) \
         VALUES ('aaaaaaaa-0000-7000-8000-000000000002', 'financial', 'CATL', '2026-07-01T00:00:00Z')",
        [],
    ).expect("insert dup entity 2");
    conn.execute(
        "INSERT INTO claim_status(claim_id, domain, subject, predicate, confirmed_event_seq, \
         superseded_by_event_seq, retracted_at_event_seq, entity_id) \
         VALUES ('c0000000-0000-7000-8000-0000000000a1', 'business', 'CATL', 'p', 1, NULL, NULL, \
         'aaaaaaaa-0000-7000-8000-000000000001')",
        [],
    ).expect("insert claim on entity 1");
    conn.execute(
        "INSERT INTO claim_status(claim_id, domain, subject, predicate, confirmed_event_seq, \
         superseded_by_event_seq, retracted_at_event_seq, entity_id) \
         VALUES ('c0000000-0000-7000-8000-0000000000a2', 'financial', 'CATL', 'p', 1, NULL, NULL, \
         'aaaaaaaa-0000-7000-8000-000000000002')",
        [],
    ).expect("insert claim on entity 2");
    conn.execute(
        "INSERT INTO entity_aliases(domain, alias, entity_id, kind, aliased_at_event_seq) \
         VALUES ('business', 'CATL', 'aaaaaaaa-0000-7000-8000-000000000001', 'canonical', 0)",
        [],
    ).expect("insert alias 1");
    conn.execute(
        "INSERT INTO entity_aliases(domain, alias, entity_id, kind, aliased_at_event_seq) \
         VALUES ('financial', 'CATL', 'aaaaaaaa-0000-7000-8000-000000000002', 'canonical', 0)",
        [],
    ).expect("insert alias 2");
    drop(conn);

    // Reopen for upgrade and run it.
    let store = SemanticStore::open_for_upgrade(&root, enabled(_parent.path()))
        .expect("open for upgrade");
    let plan = store.plan_schema_upgrade(3, 4).expect("plan");
    store.execute_schema_upgrade(&plan).expect("execute upgrade");

    // Assert consolidation: exactly one CATL entity remains.
    let conn = Connection::open(&db_path).expect("reopen");
    let entity_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM entities WHERE canonical_subject='CATL'",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(entity_count, 1, "CATL must consolidate to one entity");

    // Both claims now attach to the surviving entity.
    let surviving: String = conn
        .query_row(
            "SELECT entity_id FROM entities WHERE canonical_subject='CATL'",
            [],
            |row| row.get(0),
        )
        .expect("surviving entity");
    let claim_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM claim_status WHERE entity_id=?1",
            [&surviving],
            |row| row.get(0),
        )
        .expect("count claims");
    assert_eq!(claim_count, 2, "both claims must attach to the survivor");
}

/// Phase Reform Task 4: after the v3→v4 migration, the entities table no
/// longer has a `domain` column (it was dropped along with the composite
/// UNIQUE constraint). The new UNIQUE is on canonical_subject alone, and
/// entity_aliases PK no longer includes domain.
#[test]
fn v3_to_v4_forward_drops_domain_from_entity_key() {
    use rusqlite::Connection;

    let (_parent, root) = fixture_at_v3();
    let db_path = root.join("semantic.sqlite3");
    let conn = Connection::open(&db_path).expect("open db");
    // One entity, one canonical_subject, one claim — no fragmentation to
    // consolidate, but we still want the constraint change to run.
    conn.execute(
        "INSERT INTO entities(entity_id, domain, canonical_subject, created_at) \
         VALUES ('bbbbbbbb-0000-7000-8000-000000000001', 'stocks', 'GULF', '2026-07-01T00:00:00Z')",
        [],
    ).expect("insert entity");
    conn.execute(
        "INSERT INTO entity_aliases(domain, alias, entity_id, kind, aliased_at_event_seq) \
         VALUES ('stocks', 'GULF', 'bbbbbbbb-0000-7000-8000-000000000001', 'canonical', 0)",
        [],
    ).expect("insert alias");
    drop(conn);

    let store = SemanticStore::open_for_upgrade(&root, enabled(_parent.path()))
        .expect("open for upgrade");
    let plan = store.plan_schema_upgrade(3, 4).expect("plan");
    store.execute_schema_upgrade(&plan).expect("execute upgrade");

    let conn = Connection::open(&db_path).expect("reopen");

    // The entities table no longer has a `domain` column.
    let has_domain_column: bool = conn
        .prepare("PRAGMA table_info(entities)")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(1))
        .unwrap()
        .filter_map(Result::ok)
        .any(|col: String| col == "domain");
    assert!(
        !has_domain_column,
        "entities.domain must be dropped after v3→v4"
    );

    // canonical_subject is now UNIQUE on its own.
    let dup_attempt = conn.execute(
        "INSERT INTO entities(entity_id, canonical_subject, created_at) \
         VALUES ('bbbbbbbb-0000-7000-8000-000000000099', 'GULF', '2026-07-01T00:00:00Z')",
        [],
    );
    assert!(
        dup_attempt.is_err(),
        "canonical_subject must be UNIQUE after v3→v4; insert unexpectedly succeeded"
    );

    // entity_aliases PK no longer includes domain.
    let pk_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(entity_aliases)")
        .unwrap()
        .query_map([], |r| {
            let name: String = r.get(1)?;
            let pk: i64 = r.get(5)?;
            Ok(if pk > 0 { Some(name) } else { None })
        })
        .unwrap()
        .filter_map(Result::ok)
        .flatten()
        .collect();
    assert_eq!(pk_cols, vec!["alias".to_string(), "entity_id".to_string()],
        "entity_aliases PK after v3→v4 must be (alias, entity_id); got {pk_cols:?}");
}

/// Phase Reform Task 5: rollback v3→v4 restores the `domain` column on both
/// entities and entity_aliases, returning the schema to the v3 shape. We do
/// not assert that merged entities are un-merged (rollback cannot resurrect
/// deleted rows — documented); we only assert the schema shape is restored,
/// which is the reversibility contract execute_schema_upgrade enforces.
#[test]
fn v3_to_v4_rollback_restores_domain_column() {
    use rusqlite::Connection;

    let (_parent, root) = fixture_at_v3();
    let db_path = root.join("semantic.sqlite3");
    let conn = Connection::open(&db_path).expect("open db");
    conn.execute(
        "INSERT INTO entities(entity_id, domain, canonical_subject, created_at) \
         VALUES ('cccccccc-0000-7000-8000-000000000001', 'stocks', 'GULF', '2026-07-01T00:00:00Z')",
        [],
    ).expect("insert entity");
    conn.execute(
        "INSERT INTO entity_aliases(domain, alias, entity_id, kind, aliased_at_event_seq) \
         VALUES ('stocks', 'GULF', 'cccccccc-0000-7000-8000-000000000001', 'canonical', 0)",
        [],
    ).expect("insert alias");
    drop(conn);

    // Forward to v4, then rollback to v3. Both run against the same handle:
    // execute rewrites the marker FILE; rollback's version guard re-reads the
    // marker from disk (the authoritative post-upgrade version) so it does not
    // need a freshly-opened handle.
    let store = SemanticStore::open_for_upgrade(&root, enabled(_parent.path()))
        .expect("open");
    let plan = store.plan_schema_upgrade(3, 4).expect("plan");
    store.execute_schema_upgrade(&plan).expect("forward");
    store.rollback_schema_upgrade(&plan).expect("rollback");

    let conn = Connection::open(&db_path).expect("reopen");
    let entities_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(entities)")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(1))
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert!(
        entities_cols.iter().any(|c| c == "domain"),
        "entities.domain must be restored after rollback; cols = {entities_cols:?}"
    );

    let aliases_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(entity_aliases)")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(1))
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert!(
        aliases_cols.iter().any(|c| c == "domain"),
        "entity_aliases.domain must be restored after rollback; cols = {aliases_cols:?}"
    );
}

/// Phase Reform Task 6 (refreshed after FTS5 Task 6): a freshly-created store
/// is at schema_version 5, its entities table has no `domain` column (the
/// Entity Identity Reform is still in force), AND the FTS5 artifacts are
/// already present in the fresh-store DDL (the version-gate flip in FTS5 Task
/// 6 means new stores are created at v5 with FTS5 baked in, not migrated to
/// it). The version-constant assertion locks the gate at 5.
#[test]
fn fresh_store_is_at_v5_without_domain_column() {
    use llm_wiki::semantic::CURRENT_DISK_SCHEMA_VERSION;
    use rusqlite::Connection;

    let parent = tempfile::tempdir().expect("fixture parent");
    let root = parent.path().join("semantic-store");
    let (store, _admin) =
        SemanticStore::create(&root, enabled(parent.path())).expect("create");

    // v2 P0.3 bumped the gate to 6 (claim_status.space); the v5 shape
    // checks below still hold on a v6 store.
    assert_eq!(CURRENT_DISK_SCHEMA_VERSION, 6);
    assert_eq!(store.schema_version(), 6);

    let db_path = root.join("semantic.sqlite3");
    drop(store);
    let conn = Connection::open(&db_path).expect("open");
    let has_domain_column: bool = conn
        .prepare("PRAGMA table_info(entities)")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(1))
        .unwrap()
        .filter_map(Result::ok)
        .any(|col: String| col == "domain");
    assert!(!has_domain_column, "fresh v5 store must not have entities.domain");

    // The fresh store must carry the FTS5 artifacts (the v5 DDL in
    // initialize_schema mirrors what run_fts5_forward produces). This is the
    // byte-equivalence guarantee the version-gate flip relies on: a freshly
    // created v5 store and a v4→v5 migrated store are indistinguishable.
    let fts_exists: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='claim_search_fts'",
            [],
            |row| row.get(0),
        )
        .expect("query fts existence");
    assert_eq!(
        fts_exists, 1,
        "fresh v5 store must have claim_search_fts in its DDL"
    );
    let trig_count: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='trigger' AND name LIKE 'claim_status_%'",
            [],
            |row| row.get(0),
        )
        .expect("query trigger count");
    assert_eq!(
        trig_count, 3,
        "fresh v5 store must have all three claim_status_* triggers"
    );
    let cols: Vec<String> = conn
        .prepare("PRAGMA table_info(claim_status)")
        .expect("prepare pragma")
        .query_map([], |row| row.get::<_, String>(1))
        .expect("query_map")
        .filter_map(|r| r.ok())
        .collect();
    assert!(
        cols.iter().any(|c| c == "value_flat"),
        "fresh v5 store must have the value_flat column, got cols: {cols:?}"
    );
}

// =============================================================================
// FTS5 Task 1 — v4→v5 upgrade-path predicate
// =============================================================================

/// FTS5 Task 1: the v4→v5 upgrade path is recognized as a known migration
/// route. Precondition for every subsequent migration step —
/// `plan_schema_upgrade(4, 5)` must succeed. The store is staged at v4 via
/// [`fixture_at_v4`] so the plan runs against a GENUINE v4 marker (after the
/// FTS5 Task 6 bump, a fresh `SemanticStore::create` is at v5, which would fail
/// the from-version check — `plan from=4 does not match live marker
/// schema_version=5`).
#[test]
fn v4_to_v5_upgrade_path_is_known() {
    let (_parent, root) = fixture_at_v4();
    let store = SemanticStore::open_for_upgrade(&root, enabled(_parent.path()))
        .expect("open staged v4");
    assert_eq!(
        store.schema_version(),
        4,
        "live marker is at v4 pre-upgrade"
    );

    let plan = store.plan_schema_upgrade(4, 5);
    assert!(
        plan.is_ok(),
        "v4→v5 upgrade path must be recognized, got: {plan:?}"
    );
}

/// FTS5 Task 2: planning a v4→v5 upgrade yields a reversible plan whose step
/// description names the FTS5 index + value_flat column + sync triggers. The
/// plan must advertise reversibility or `execute_schema_upgrade` will refuse it.
/// Staged at v4 via [`fixture_at_v4`] for the same reason as
/// [`v4_to_v5_upgrade_path_is_known`].
#[test]
fn v4_to_v5_plan_is_reversible_and_names_fts5() {
    let (_parent, root) = fixture_at_v4();
    let store = SemanticStore::open_for_upgrade(&root, enabled(_parent.path()))
        .expect("open staged v4");
    let plan = store.plan_schema_upgrade(4, 5).expect("plan v4→v5");
    assert!(plan.is_reversible(), "v4→v5 plan must be reversible");
    assert_eq!(plan.steps.len(), 1, "v4→v5 is one step");
    let desc = plan.steps[0].description.to_lowercase();
    assert!(desc.contains("fts5"), "step description must name FTS5, got: {desc}");
    assert!(
        desc.contains("value_flat") || desc.contains("value flat"),
        "step description must name value_flat, got: {desc}"
    );
    assert!(
        desc.contains("trigger"),
        "step description must name the sync triggers, got: {desc}"
    );
}

// =============================================================================
// FTS5 Task 4 — forward v4→v5 migration body
// =============================================================================

/// FTS5 Task 4: forward v4→v5 migration installs the FTS5 virtual table, the
/// value_flat column, the three sync triggers, and backfills the index from
/// existing claim_status rows. Staged at v4 via [`fixture_at_v4`] (after the
/// Task 6 bump a fresh store is v5, so `execute_schema_upgrade(4, 5)` would
/// refuse it — from-version mismatch).
#[test]
fn v4_to_v5_forward_installs_fts5_and_backfills() {
    let (_parent, root) = fixture_at_v4();
    let store = SemanticStore::open_for_upgrade(&root, enabled(_parent.path()))
        .expect("open staged v4");
    assert_eq!(store.schema_version(), 4, "live marker is at v4 pre-upgrade");

    // Stage a real claim_status row (v4 shape: no value_flat) so the backfill
    // and trigger paths are actually exercised. Without this the FTS5 rowid
    // mapping (implicit rowid, NOT the TEXT claim_id) would never be validated.
    store.insert_orphan_claim_status_for_test("test-domain", "Reinvent the Wheel", "is");

    let plan = store.plan_schema_upgrade(4, 5).expect("plan v4→v5");
    store.execute_schema_upgrade(&plan).expect("execute v4→v5");
    drop(store); // release the file handle before opening a raw connection

    let db_path = root.join("semantic.sqlite3");
    let conn = rusqlite::Connection::open(&db_path).expect("open raw conn");

    // FTS5 table + 3 triggers + value_flat column exist.
    let fts_exists: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='claim_search_fts'",
            [],
            |row| row.get(0),
        )
        .expect("query fts existence");
    assert_eq!(fts_exists, 1, "claim_search_fts must exist post-migration");

    let trig_count: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='trigger' AND name LIKE 'claim_status_%'",
            [],
            |row| row.get(0),
        )
        .expect("query trigger count");
    assert_eq!(trig_count, 3, "all three claim_status_* triggers must exist");

    let cols: Vec<String> = conn
        .prepare("PRAGMA table_info(claim_status)")
        .expect("prepare pragma")
        .query_map([], |row| row.get::<_, String>(1))
        .expect("query_map")
        .filter_map(|r| r.ok())
        .collect();
    assert!(
        cols.iter().any(|c| c == "value_flat"),
        "value_flat column must exist post-migration, got cols: {cols:?}"
    );

    // The staged row MUST have been backfilled into the FTS index. This is the
    // assertion that catches the content_rowid-over-TEXT-PK bug: if the rowid
    // mapping were broken, the backfill would still insert a row, but a MATCH
    // on the subject would fail to retrieve it.
    let fts_rows: i64 = conn
        .query_row("SELECT count(*) FROM claim_search_fts", [], |row| row.get(0))
        .expect("count fts rows");
    assert_eq!(fts_rows, 1, "the staged claim must be backfilled into the FTS index");

    let matched: i64 = conn
        .query_row(
            "SELECT count(*) FROM claim_search_fts WHERE claim_search_fts MATCH ?1",
            ["reinvent"],
            |row| row.get(0),
        )
        .expect("match query");
    assert_eq!(
        matched, 1,
        "MATCH on the subject must find the staged claim (rowid mapping works)"
    );

    let drift: Vec<(String,)> = conn
        .prepare("INSERT INTO claim_search_fts(claim_search_fts) VALUES('integrity-check')")
        .expect("prepare integrity-check")
        .query_map([], |row| Ok((row.get::<_, String>(0)?,)))
        .expect("query_map")
        .filter_map(|r| r.ok())
        .collect();
    assert!(drift.is_empty(), "FTS5 integrity-check must report no drift, got: {drift:?}");
}

/// Locks the documented Phase A limitation for legacy claim values: the v4→v5
/// migration backfills `value_flat = ''` for pre-existing claim_status rows
/// because it runs in the migration transaction WITHOUT access to the event
/// payloads (which are encrypted/structured and only rehydratable via the
/// confirm-event lookup). This is called out in the spec, but locking it here
/// means a future "fix" that changes the backfill value cannot silently slip
/// through. If a later phase starts populating value_flat for legacy rows
/// (e.g. by decrypting event payloads during migration), THIS TEST MUST BE
/// UPDATED — the empty-string assertion is the documented contract.
///
/// We cannot assert via `search_claims` here: that path tries to rehydrate the
/// value from the events table, and the orphan row has no confirmation event,
/// so it errors (same shape as the Task 8 smoke). Instead we assert on the raw
/// post-migration DB: value_flat is '' (the limitation), yet the row IS in the
/// FTS index and reachable by a subject term (search-by-subject works; only
/// search-by-value-term is limited for legacy rows).
#[test]
fn v4_to_v5_legacy_claim_value_flat_is_empty_post_migration() {
    let (_parent, root) = fixture_at_v4();
    let store = SemanticStore::open_for_upgrade(&root, enabled(_parent.path()))
        .expect("open staged v4");

    // Stage a legacy claim_status row (v4 shape: no value_flat). The orphan
    // helper inserts with confirmed_event_seq=0 and no confirmation event,
    // i.e. exactly the pre-migration legacy shape.
    store.insert_orphan_claim_status_for_test("legacy-domain", "Legacy Subject", "is");

    let plan = store.plan_schema_upgrade(4, 5).expect("plan v4→v5");
    store.execute_schema_upgrade(&plan).expect("execute v4→v5");
    drop(store); // release the file handle before opening a raw connection

    let db_path = root.join("semantic.sqlite3");
    let conn = rusqlite::Connection::open(&db_path).expect("open raw conn");

    // The documented limitation: the legacy row's value_flat is the empty
    // string (the migration could not decrypt the event payload, so it
    // backfilled '' rather than guessing).
    let value_flat: String = conn
        .query_row(
            "SELECT value_flat FROM claim_status WHERE subject='Legacy Subject'",
            [],
            |row| row.get(0),
        )
        .expect("query value_flat");
    assert_eq!(
        value_flat, "",
        "legacy claim value_flat must be the documented empty-string backfill, got: {value_flat:?}"
    );

    // The row IS in the FTS index and reachable by its SUBJECT term. Only
    // value-term search is limited for legacy rows; subject-term search works
    // because the subject is plaintext on claim_status and backfilled directly.
    let fts_match: i64 = conn
        .query_row(
            "SELECT count(*) FROM claim_search_fts WHERE claim_search_fts MATCH ?1",
            ["legacy"],
            |row| row.get(0),
        )
        .expect("match query");
    assert_eq!(
        fts_match, 1,
        "the legacy claim must be in the FTS index, reachable by subject term"
    );
}

// =============================================================================
// FTS5 Task 5 — reverse v5→v4 migration body
// =============================================================================

/// FTS5 Task 5: v4→v5→v4 round trip drops the FTS5 artifacts and the
/// value_flat column cleanly, leaving a v4-shaped claim_status. Rehearses the
/// operator rollback path documented in the spec §Migration Plan. Staged at v4
/// via [`fixture_at_v4`] for the same reason as
/// [`v4_to_v5_forward_installs_fts5_and_backfills`].
#[test]
fn v4_to_v5_to_v4_round_trip_drops_fts5_artifacts() {
    let (_parent, root) = fixture_at_v4();
    let store = SemanticStore::open_for_upgrade(&root, enabled(_parent.path()))
        .expect("open staged v4");
    assert_eq!(store.schema_version(), 4, "live marker is at v4 pre-upgrade");

    // Stage a real claim_status row so the rollback's table-recreation
    // (INSERT INTO claim_status_fts5_rollback(...) SELECT ... FROM claim_status)
    // is actually exercised — an empty table would pass even with a wrong
    // column list. Mirrors the forward test's discipline.
    store.insert_orphan_claim_status_for_test("test-domain", "Reinvent the Wheel", "is");

    let plan = store.plan_schema_upgrade(4, 5).expect("plan v4→v5");
    store.execute_schema_upgrade(&plan).expect("execute v4→v5");
    drop(store); // release the file handle before reopening

    // Roll back to v4 using the original plan (remembers from=4, to=5).
    let upgraded =
        SemanticStore::open_for_upgrade(&root, enabled(_parent.path()))
            .expect("reopen at v5");
    upgraded.rollback_schema_upgrade(&plan).expect("rollback v5→v4");
    drop(upgraded);

    // On-disk marker must be back at v4.
    assert_eq!(
        read_marker_schema_version(&root),
        4,
        "on-disk marker must be at v4 after rollback"
    );

    // FTS5 virtual table + three triggers must be gone; value_flat column gone.
    let db_path = root.join("semantic.sqlite3");
    let conn = rusqlite::Connection::open(&db_path).expect("open raw conn");

    let fts_exists: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='claim_search_fts'",
            [],
            |row| row.get(0),
        )
        .expect("query fts existence");
    assert_eq!(fts_exists, 0, "claim_search_fts must be dropped on rollback");

    let trig_count: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='trigger' AND name LIKE 'claim_status_%'",
            [],
            |row| row.get(0),
        )
        .expect("query trigger count");
    assert_eq!(trig_count, 0, "all claim_status_* triggers must be dropped on rollback");

    let cols: Vec<String> = conn
        .prepare("PRAGMA table_info(claim_status)")
        .expect("prepare pragma")
        .query_map([], |row| row.get::<_, String>(1))
        .expect("query_map")
        .filter_map(|r| r.ok())
        .collect();
    assert!(
        !cols.iter().any(|c| c == "value_flat"),
        "value_flat column must be dropped on rollback, got cols: {cols:?}"
    );

    // The staged row must survive the round trip (forward migrated it into the
    // FTS-backed claim_status; reverse dropped value_flat but kept the 8 core
    // columns). This is the assertion an empty-fixture test could never catch.
    let surviving: Vec<(String, String, String)> = conn
        .prepare("SELECT domain, subject, predicate FROM claim_status")
        .expect("prepare surviving claims")
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .expect("query_map")
        .filter_map(|r| r.ok())
        .collect();
    assert_eq!(
        surviving.len(),
        1,
        "the staged claim must survive the v4→v5→v4 round trip"
    );
    assert_eq!(surviving[0].1, "Reinvent the Wheel", "subject preserved");
    assert_eq!(surviving[0].2, "is", "predicate preserved");
    assert_eq!(surviving[0].0, "test-domain", "domain preserved");
}

// =============================================================================
// FTS5 Task 11 — fresh-store integrity-check smoke probe
// =============================================================================

/// FTS5 Task 11: on a fresh v5 store, an FTS5 `integrity-check` reports no
/// drift between the index and claim_status. This is the SQLite-documented
/// health probe for external-content tables.
#[test]
fn v5_fresh_store_fts5_integrity_check_passes() {
    use llm_wiki::semantic::{SemanticConfig, SemanticStore};
    let parent = tempfile::tempdir().expect("fixture parent");
    let root = parent.path().join("semantic-store");
    let (store, _admin) =
        SemanticStore::create(&root, SemanticConfig::enabled_for(parent.path()))
            .expect("create");
    drop(store); // release the file handle before opening a raw connection

    // Fresh store at v5 has the FTS5 artifacts (Task 6 fresh-store DDL).
    // integrity-check returns zero rows when the index is consistent.
    let db_path = root.join("semantic.sqlite3");
    let conn = rusqlite::Connection::open(&db_path).expect("open raw conn");
    let drift: Vec<(String,)> = conn
        .prepare("INSERT INTO claim_search_fts(claim_search_fts) VALUES('integrity-check')")
        .expect("prepare integrity-check")
        .query_map([], |row| Ok((row.get::<_, String>(0)?,)))
        .expect("query_map")
        .filter_map(|r| r.ok())
        .collect();
    assert!(
        drift.is_empty(),
        "FTS5 integrity-check must report no drift on a fresh v5 store, got: {drift:?}"
    );
}
