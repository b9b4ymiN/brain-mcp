//! v2 P2.4 — Task 22 rehearsal: a v3 store (before the entity identity
//! reform) upgrades to the current schema in one run, keeps every row and
//! ends with one entity per subject.
//!
//! The v3 store is made the honest way: a current store with real claims is
//! rolled back hop by hop (6→5→4→3) with the shipped rollback plans, then
//! the pre-reform fragmentation (one subject split across domains) is
//! injected in the v3 table shape.

use std::path::{Path, PathBuf};

use llm_wiki::recovery::upgrade_chain;
use llm_wiki::semantic::{
    CURRENT_DISK_SCHEMA_VERSION, CaptureCommand, ClaimDraft, ConfirmCommand, PrivacyLabel,
    ProposeCommand, SemanticConfig, SemanticStore,
};
use rusqlite::Connection;
use serde_json::json;
use tempfile::TempDir;

fn marker_version(root: &Path) -> u8 {
    let v: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.join("store.marker.json")).unwrap()).unwrap();
    v["schema_version"].as_u64().unwrap() as u8
}

fn count(db: &Path, sql: &str) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

/// A store with 4 confirmed claims (v3 has no spaces), rolled back to v3, with a
/// fragmented subject added the way the pre-reform code stored it.
fn v3_store() -> (TempDir, PathBuf) {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("semantic-store");
    let cfg = SemanticConfig::enabled_for(parent.path());
    {
        let (store, _) = SemanticStore::create(&root, cfg.clone()).unwrap();
        let ctx = store.trusted_context();
        for (i, (subject, predicate, value, domain)) in [
            ("best", "home_city", "Bangkok", "personal"),
            ("best", "employer", "Allianz Ayudhya", "personal"),
            ("ptt", "dividend_policy", "40% of net profit", "personal"),
            ("acme", "renewal_date", "2027-03-01", "personal"),
            ("CATL", "sector", "batteries", "business"),
            ("CATL", "pe_ratio", "18", "financial"),
        ]
        .into_iter()
        .enumerate()
        {
            store
                .capture(
                    &ctx,
                    CaptureCommand {
                        operation_id: format!("cap-{i}"),
                        bytes: format!("{subject} {predicate} {value}").into_bytes(),
                        media_type: "text/plain; charset=utf-8".to_owned(),
                    },
                )
                .unwrap();
            store
                .propose(
                    &ctx,
                    ProposeCommand {
                        operation_id: format!("prop-{i}"),
                        capture_operation_id: format!("cap-{i}"),
                        draft: ClaimDraft {
                            subject: subject.to_owned(),
                            predicate: predicate.to_owned(),
                            value: json!(value),
                            claim_kind: "operational".to_owned(),
                            domain: Some(domain.to_owned()),
                            confidence_basis_points: 9_000,
                            privacy_label: PrivacyLabel::LocalOnly,
                            valid_from: None,
                            valid_to: None,
                            space: Some("personal".to_owned()),
                        },
                    },
                )
                .unwrap();
            store
                .confirm(
                    &ctx,
                    ConfirmCommand {
                        operation_id: format!("ok-{i}"),
                        proposal_operation_id: format!("prop-{i}"),
                    },
                )
                .unwrap();
        }
    }
    for to in (4..=CURRENT_DISK_SCHEMA_VERSION).rev() {
        let store = SemanticStore::open_for_upgrade(&root, cfg.clone()).unwrap();
        let plan = store.plan_schema_rollback(to - 1, to).unwrap();
        store.rollback_schema_upgrade(&plan).unwrap();
    }
    assert_eq!(marker_version(&root), 3);

    // pre-reform fragmentation: before the reform an entity was keyed by
    // (domain, subject), so CATL had one entity per domain. Split the
    // rolled-back CATL entity the same way: a second entity for the other
    // domain, with that domain's claim and alias pointing at it.
    let conn = Connection::open(root.join("semantic.sqlite3")).unwrap();
    let kept: String = conn
        .query_row(
            "SELECT domain FROM entities WHERE canonical_subject='CATL'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let other = if kept == "business" { "financial" } else { "business" };
    conn.execute(
        "INSERT INTO entities(entity_id, domain, canonical_subject, created_at)
         VALUES ('aaaaaaaa-0000-7000-8000-000000000002', ?1, 'CATL', '2026-07-01T00:00:00Z')",
        [other],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO entity_aliases(domain, alias, entity_id, kind, aliased_at_event_seq)
         VALUES (?1, 'CATL', 'aaaaaaaa-0000-7000-8000-000000000002', 'canonical', 0)",
        [other],
    )
    .unwrap();
    let moved = conn
        .execute(
            "UPDATE claim_status SET entity_id='aaaaaaaa-0000-7000-8000-000000000002'
             WHERE subject='CATL' AND domain=?1",
            [other],
        )
        .unwrap();
    assert_eq!(moved, 1, "setup: one CATL claim moved to the second entity");
    (parent, root)
}

#[test]
fn v3_store_upgrades_to_current_in_one_run_and_keeps_every_row() {
    let (parent, root) = v3_store();
    let cfg = SemanticConfig::enabled_for(parent.path());
    let db = root.join("semantic.sqlite3");
    let claims_before = count(&db, "SELECT COUNT(*) FROM claim_status");
    let events_before = count(&db, "SELECT COUNT(*) FROM events");
    assert_eq!(claims_before, 6);
    assert_eq!(count(&db, "SELECT COUNT(DISTINCT entity_id) FROM claim_status WHERE subject='CATL'"), 2);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM (SELECT canonical_subject FROM entities
             GROUP BY canonical_subject HAVING COUNT(*) > 1)"
        ),
        1,
        "setup: CATL is fragmented"
    );
    // the server refuses a v3 store
    assert!(SemanticStore::open(&root, cfg.clone()).is_err());

    // dry run: every hop listed with its plan, nothing changed
    let plan = upgrade_chain(&root, cfg.clone(), CURRENT_DISK_SCHEMA_VERSION, true).unwrap();
    let pairs: Vec<(u8, u8)> = plan.iter().map(|h| (h.from_version, h.to_version)).collect();
    assert_eq!(pairs, vec![(3, 4), (4, 5), (5, 6)]);
    assert!(plan.iter().all(|h| !h.applied && !h.plan.steps.is_empty()));
    assert!(plan.iter().all(|h| h.plan.is_reversible()));
    assert_eq!(marker_version(&root), 3);

    // real run
    let hops = upgrade_chain(&root, cfg.clone(), CURRENT_DISK_SCHEMA_VERSION, false).unwrap();
    assert_eq!(hops.len(), 3);
    assert!(hops.iter().all(|h| h.applied));
    assert_eq!(marker_version(&root), CURRENT_DISK_SCHEMA_VERSION);

    assert_eq!(count(&db, "SELECT COUNT(*) FROM claim_status"), claims_before);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM events"), events_before);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM (SELECT canonical_subject FROM entities
             GROUP BY canonical_subject HAVING COUNT(*) > 1)"
        ),
        0,
        "one entity per subject after the reform"
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(DISTINCT entity_id) FROM claim_status WHERE subject='CATL'"
        ),
        1,
        "both CATL claims point at the survivor"
    );

    // the server opens it, and the real claims read back
    let store = SemanticStore::open(&root, cfg.clone()).expect("serve after upgrade");
    let head = store.ledger_head().unwrap();
    let current = store.all_claims_current(head, chrono::Utc::now()).unwrap();
    let mut subjects: Vec<String> = current.active.iter().map(|c| c.subject.clone()).collect();
    subjects.sort();
    subjects.dedup();
    assert_eq!(current.active.len(), 6, "every claim is still active");
    for s in ["CATL", "acme", "best", "ptt"] {
        assert!(subjects.contains(&s.to_owned()), "{subjects:?}");
    }
    // v3 had no spaces: every claim comes back in the default space
    let spaces = store.claim_spaces().unwrap();
    assert!(spaces.values().all(|s| s == "personal"), "{spaces:?}");
    drop(store);

    // running it again does nothing
    assert!(upgrade_chain(&root, cfg, CURRENT_DISK_SCHEMA_VERSION, false)
        .unwrap()
        .is_empty());
}

#[test]
fn a_failing_hop_stops_the_chain_and_leaves_earlier_hops_applied() {
    let (parent, root) = v3_store();
    let cfg = SemanticConfig::enabled_for(parent.path());
    // Break the v4→v5 hop: it rebuilds claim_status, so a table in the way
    // of its new search index makes it fail.
    Connection::open(root.join("semantic.sqlite3"))
        .unwrap()
        .execute_batch("CREATE TABLE claim_search_fts(x);")
        .unwrap();
    let err = upgrade_chain(&root, cfg.clone(), CURRENT_DISK_SCHEMA_VERSION, false);
    assert!(err.is_err(), "the blocked hop must fail");
    assert_eq!(marker_version(&root), 4, "3→4 stays applied, 4→5 did not land");
    // the applied hop rolls back on its own
    let store = SemanticStore::open_for_upgrade(&root, cfg).unwrap();
    let plan = store.plan_schema_rollback(3, 4).unwrap();
    store.rollback_schema_upgrade(&plan).unwrap();
    assert_eq!(marker_version(&root), 3);
}
