//! v2 P0.3 — every claim has a space; tokens read and write only their
//! spaces; the v5→v6 store migration is reversible and loses nothing.
//!
//! DoD (design doc P0.3):
//! - space field on page + claim; existing data migrates to `personal`.
//! - run on a store copy first: counts before = after, every row has space.
//! - a token without `company` gets 0 results from `company`.

mod v2_harness;

use std::fs;
use std::path::Path;

use llm_wiki::semantic::{
    CURRENT_DISK_SCHEMA_VERSION, ClaimDraft, ConfirmCommand, PrivacyLabel,
    ProposeUserAssertionCommand, SemanticConfig, SemanticStore, TrustedContext,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use v2_harness::*;

fn draft(subject: &str, value: &str, space: Option<&str>) -> ClaimDraft {
    ClaimDraft {
        subject: subject.to_owned(),
        predicate: "note".to_owned(),
        value: json!(value),
        claim_kind: "user_assertion".to_owned(),
        domain: Some("test".to_owned()),
        confidence_basis_points: 9_000,
        privacy_label: PrivacyLabel::LocalOnly,
        valid_from: None,
        valid_to: None,
        space: space.map(str::to_owned),
    }
}

fn propose_confirm(store: &SemanticStore, ctx: &TrustedContext, tag: &str, d: ClaimDraft) {
    store
        .propose_user_assertion(
            ctx,
            ProposeUserAssertionCommand {
                operation_id: format!("p-{tag}"),
                utterance: format!("utterance {tag}").into_bytes(),
                draft: d,
            },
        )
        .expect("propose");
    store
        .confirm(
            ctx,
            ConfirmCommand {
                operation_id: format!("c-{tag}"),
                proposal_operation_id: format!("p-{tag}"),
            },
        )
        .expect("confirm");
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn rewrite_marker(root: &Path, version: u8) {
    let path = root.join("store.marker.json");
    let mut v: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    v["schema_version"] = json!(version);
    fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
}

fn marker_version(root: &Path) -> u64 {
    let v: Value =
        serde_json::from_slice(&fs::read(root.join("store.marker.json")).unwrap()).unwrap();
    v["schema_version"].as_u64().unwrap()
}

fn columns(db: &Path) -> Vec<String> {
    let conn = Connection::open(db).unwrap();
    let mut stmt = conn.prepare("PRAGMA table_info(claim_status)").unwrap();
    stmt.query_map([], |r| r.get::<_, String>(1))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

fn count(db: &Path, sql: &str) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

/// Build a real store with claims, then put it back in the exact v5 shape
/// (no `space` column, marker at 5) the way a pre-v2 production store is.
fn staged_v5_store() -> (tempfile::TempDir, std::path::PathBuf) {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("semantic-store");
    let (store, _) =
        SemanticStore::create(&root, SemanticConfig::enabled_for(parent.path())).unwrap();
    let ctx = store.trusted_context();
    for i in 0..7 {
        propose_confirm(
            &store,
            &ctx,
            &format!("c{i}"),
            draft(&format!("Subj{i}"), "alpha", None),
        );
    }
    // one proposal left pending
    store
        .propose_user_assertion(
            &ctx,
            ProposeUserAssertionCommand {
                operation_id: "p-pending".to_owned(),
                utterance: b"pending".to_vec(),
                draft: draft("Pending", "beta", None),
            },
        )
        .unwrap();
    drop(store);
    let db = root.join("semantic.sqlite3");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "DROP INDEX claim_status_space; ALTER TABLE claim_status DROP COLUMN space;",
    )
    .unwrap();
    conn.execute("UPDATE meta SET value='5' WHERE key='schema_version'", [])
        .ok();
    drop(conn);
    rewrite_marker(&root, 5);
    assert!(!columns(&db).contains(&"space".to_owned()));
    (parent, root)
}

#[test]
fn schema_version_is_6() {
    assert_eq!(CURRENT_DISK_SCHEMA_VERSION, 6);
}

#[test]
fn v5_store_is_refused_until_upgraded() {
    let (parent, root) = staged_v5_store();
    let err = SemanticStore::open(&root, SemanticConfig::enabled_for(parent.path()))
        .err()
        .expect("serving a v5 store must be refused");
    assert!(format!("{err}").contains("upgrade"), "{err}");
}

#[test]
fn migration_on_a_copy_keeps_every_row_and_gives_each_a_space() {
    let (parent, root) = staged_v5_store();
    let db = root.join("semantic.sqlite3");
    let before_claims = count(&db, "SELECT COUNT(*) FROM claim_status");
    let before_events = count(&db, "SELECT COUNT(*) FROM events");
    let before_proposals = count(&db, "SELECT COUNT(*) FROM proposal_status");
    let before_fts = count(&db, "SELECT COUNT(*) FROM claim_search_fts");
    assert_eq!(before_claims, 7);

    // Operator step 1: upgrade a COPY first. The marker pins the allowed
    // parent directory, so the copy sits next to the original.
    let copy_root = parent.path().join("semantic-store-copy");
    copy_dir(&root, &copy_root);
    let copy_db = copy_root.join("semantic.sqlite3");
    let store =
        SemanticStore::open_for_upgrade(&copy_root, SemanticConfig::enabled_for(parent.path()))
            .unwrap();
    let plan = store
        .plan_schema_upgrade(5, 6)
        .expect("v5→v6 path is known");
    assert!(plan.is_reversible());
    store.execute_schema_upgrade(&plan).expect("upgrade copy");
    drop(store);

    assert_eq!(marker_version(&copy_root), 6);
    assert_eq!(
        count(&copy_db, "SELECT COUNT(*) FROM claim_status"),
        before_claims
    );
    assert_eq!(
        count(&copy_db, "SELECT COUNT(*) FROM events"),
        before_events
    );
    assert_eq!(
        count(&copy_db, "SELECT COUNT(*) FROM proposal_status"),
        before_proposals
    );
    assert_eq!(
        count(&copy_db, "SELECT COUNT(*) FROM claim_search_fts"),
        before_fts
    );
    assert_eq!(
        count(
            &copy_db,
            "SELECT COUNT(*) FROM claim_status WHERE space IS NULL OR space=''"
        ),
        0,
        "every row has a space"
    );
    assert_eq!(
        count(
            &copy_db,
            "SELECT COUNT(*) FROM claim_status WHERE space='personal'"
        ),
        before_claims,
        "existing claims migrate to personal"
    );

    // The original is untouched.
    assert_eq!(marker_version(&root), 5);
    assert!(!columns(&db).contains(&"space".to_owned()));

    // The upgraded copy serves, and search sees the migrated claims.
    let store =
        SemanticStore::open(&copy_root, SemanticConfig::enabled_for(parent.path())).unwrap();
    let hits = store
        .search_claims_in_spaces("alpha", None, Some(&["personal".to_owned()]), 50)
        .unwrap();
    assert_eq!(hits.len(), 7);
    assert!(hits.iter().all(|h| h.space == "personal"));
    let none = store
        .search_claims_in_spaces("alpha", None, Some(&["company".to_owned()]), 50)
        .unwrap();
    assert!(none.is_empty());
    // The pending proposal confirms into the default space after upgrade.
    let ctx = store.trusted_context();
    store
        .confirm(
            &ctx,
            ConfirmCommand {
                operation_id: "c-pending".to_owned(),
                proposal_operation_id: "p-pending".to_owned(),
            },
        )
        .unwrap();
    assert_eq!(
        store.claim_space_counts().unwrap().get("personal"),
        Some(&8)
    );
    drop(store);

    // Rollback restores the v5 shape with the same row count.
    let store =
        SemanticStore::open_for_upgrade(&copy_root, SemanticConfig::enabled_for(parent.path()))
            .unwrap();
    let plan = store.plan_schema_upgrade(5, 6).err();
    assert!(plan.is_some(), "planning 5→6 on a v6 store must be refused");
    // `recovery upgrade --rollback` plans through plan_schema_rollback,
    // which needs the store to be at the plan's `to` version.
    let wrong = store.plan_schema_rollback(4, 5).err();
    assert!(wrong.is_some(), "rollback 4→5 on a v6 store must be refused");
    let plan = store.plan_schema_rollback(5, 6).expect("rollback plan");
    assert_eq!((plan.from_version, plan.to_version), (5, 6));
    assert!(plan.steps.iter().all(|s| s.reversible));
    store.rollback_schema_upgrade(&plan).expect("rollback");
    drop(store);
    assert_eq!(marker_version(&copy_root), 5);
    assert!(!columns(&copy_db).contains(&"space".to_owned()));
    assert_eq!(count(&copy_db, "SELECT COUNT(*) FROM claim_status"), 8);
}

#[test]
fn claims_keep_the_space_they_were_proposed_in() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("semantic-store");
    let (store, _) =
        SemanticStore::create(&root, SemanticConfig::enabled_for(parent.path())).unwrap();
    let ctx = store.trusted_context();
    propose_confirm(
        &store,
        &ctx,
        "a",
        draft("Acme", "pricing gamma", Some("company")),
    );
    propose_confirm(
        &store,
        &ctx,
        "b",
        draft("Garden", "gamma beans", Some("personal")),
    );
    propose_confirm(&store, &ctx, "c", draft("Book", "gamma ray", None));

    let counts = store.claim_space_counts().unwrap();
    assert_eq!(counts.get("company"), Some(&1));
    assert_eq!(counts.get("personal"), Some(&2), "None means personal");

    let personal = store
        .search_claims_in_spaces("gamma", None, Some(&["personal".to_owned()]), 10)
        .unwrap();
    assert_eq!(personal.len(), 2);
    assert!(personal.iter().all(|h| h.space == "personal"));
    let company = store
        .search_claims_in_spaces("gamma", None, Some(&["company".to_owned()]), 10)
        .unwrap();
    assert_eq!(company.len(), 1);
    assert_eq!(company[0].subject, "Acme");
    assert!(
        store
            .search_claims_in_spaces("gamma", None, Some(&[]), 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(store.search_claims("gamma", None, 10).unwrap().len(), 3);

    let pending = store
        .propose_user_assertion(
            &ctx,
            ProposeUserAssertionCommand {
                operation_id: "p-bad".to_owned(),
                utterance: b"x".to_vec(),
                draft: draft("Bad", "x", Some("Not A Space")),
            },
        )
        .err();
    assert!(pending.is_some(), "invalid space names are rejected");
}

// ── over MCP ──────────────────────────────────────────────────────────────

async fn seed_claims(h: &Harness) {
    for (tag, subject, space) in [
        ("co1", "AcmeDeal", "company"),
        ("co2", "AcmeHiring", "company"),
        ("pe1", "HomeGarden", "personal"),
    ] {
        let r = h
            .call(
                OWNER_LEGACY,
                "brain_capture",
                json!({
                    "operation_id": format!("cap-{tag}"),
                    "utterance": format!("note about {subject} delta"),
                    "subject": subject,
                    "predicate": "note",
                    "value": "delta memo",
                    "space": space,
                }),
            )
            .await
            .expect("capture");
        assert_eq!(r["status"], "proposed");
        h.call(
            OWNER_LEGACY,
            "brain_confirm",
            json!({"operation_id": format!("conf-{tag}"), "proposal_operation_id": format!("cap-{tag}")}),
        )
        .await
        .expect("confirm");
    }
}

fn claim_spaces(recall: &Value) -> Vec<String> {
    recall["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["kind"] == "claim")
        .map(|r| r["space"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn token_without_company_gets_zero_company_results() {
    let h = harness();
    seed_claims(&h).await;

    // n8n holds personal only.
    let r = h
        .call(N8N, "brain_recall", json!({"query": "delta"}))
        .await
        .unwrap();
    let spaces = claim_spaces(&r);
    assert_eq!(spaces, vec!["personal".to_owned()], "{r}");
    // Asking for company explicitly still yields nothing.
    let r = h
        .call(
            N8N,
            "brain_recall",
            json!({"query": "delta", "spaces": ["company"]}),
        )
        .await
        .unwrap();
    assert_eq!(r["count"], 0, "{r}");
    let r = h
        .call(N8N, "brain_get", json!({"subject": "AcmeDeal"}))
        .await
        .unwrap();
    assert_eq!(r["count"], 0, "{r}");
    let r = h.call(N8N, "brain_status", json!({})).await.unwrap();
    assert_eq!(r["active_claims"], 1, "{r}");

    // codex holds company only.
    let r = h
        .call(CODEX, "brain_recall", json!({"query": "delta"}))
        .await
        .unwrap();
    let mut spaces = claim_spaces(&r);
    spaces.sort();
    assert_eq!(
        spaces,
        vec!["company".to_owned(), "company".to_owned()],
        "{r}"
    );
    let r = h
        .call(CODEX, "brain_get", json!({"subject": "HomeGarden"}))
        .await
        .unwrap();
    assert_eq!(r["count"], 0);
    let r = h
        .call(CODEX, "brain_get", json!({"subject": "AcmeDeal"}))
        .await
        .unwrap();
    assert_eq!(r["count"], 1);
    assert_eq!(r["claims"][0]["space"], "company");

    // desktop holds both; admin sees everything, brain_search included.
    let r = h
        .call(DESKTOP, "brain_recall", json!({"query": "delta"}))
        .await
        .unwrap();
    assert_eq!(claim_spaces(&r).len(), 3, "{r}");
    let r = h
        .call(ADMIN, "brain_search", json!({"query": "delta"}))
        .await
        .unwrap();
    assert_eq!(r["count"], 3);
    let r = h
        .call(
            ADMIN,
            "brain_search",
            json!({"query": "delta", "space": "company"}),
        )
        .await
        .unwrap();
    assert_eq!(r["count"], 2);
}

#[tokio::test]
async fn propose_lands_in_a_granted_space_only() {
    let h = harness();
    // n8n may not write to company.
    let err = h
        .call(
            N8N,
            "brain_propose",
            json!({"operation_id": "n1", "subject": "X", "predicate": "p", "value": "v", "space": "company"}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("not granted"), "{err}");
    // A bad space name is refused.
    let err = h
        .call(
            CODE,
            "brain_propose",
            json!({"operation_id": "n2", "subject": "X", "predicate": "p", "value": "v", "space": "../etc"}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("invalid space"), "{err}");
    // codex defaults to its only space, company.
    h.call(
        CODEX,
        "brain_propose",
        json!({"operation_id": "n3", "subject": "CodexThing", "predicate": "p", "value": "v"}),
    )
    .await
    .unwrap();
    let pending = h.store.list_pending_proposals().unwrap();
    let p = pending.iter().find(|p| p.subject == "CodexThing").unwrap();
    assert_eq!(p.space.as_deref(), Some("company"));
    // claude-code with no space lands in its default (personal).
    h.call(
        CODE,
        "brain_propose",
        json!({"operation_id": "n4", "subject": "CodeThing", "predicate": "p", "value": "v"}),
    )
    .await
    .unwrap();
    let pending = h.store.list_pending_proposals().unwrap();
    let p = pending.iter().find(|p| p.subject == "CodeThing").unwrap();
    assert_eq!(p.space.as_deref(), Some("personal"));
}

#[tokio::test]
async fn pages_carry_their_space() {
    let h = harness();
    h.call(
        OWNER_LEGACY,
        "wiki_content_write",
        json!({"uri": "wiki://company/concepts/roadmap", "content": "---\ntitle: Roadmap\ntype: concept\n---\nEpsilon roadmap\n"}),
    )
    .await
    .unwrap();
    let r = h
        .call(
            DESKTOP,
            "brain_get",
            json!({"uri": "wiki://company/concepts/roadmap"}),
        )
        .await
        .unwrap();
    assert_eq!(r["space"], "company");
    let err = h
        .call(
            N8N,
            "brain_get",
            json!({"uri": "wiki://company/concepts/roadmap"}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("not granted"), "{err}");
}

#[test]
fn rollback_is_refused_while_claims_live_outside_personal() {
    // Review fix: dropping the space column would put company claims into
    // `personal` after a later re-upgrade. Rollback must refuse instead.
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("semantic-store");
    let (store, _) =
        SemanticStore::create(&root, SemanticConfig::enabled_for(parent.path())).unwrap();
    let ctx = store.trusted_context();
    propose_confirm(&store, &ctx, "a", draft("Acme", "pricing", Some("company")));
    drop(store);
    let db = root.join("semantic.sqlite3");
    let store =
        SemanticStore::open_for_upgrade(&root, SemanticConfig::enabled_for(parent.path())).unwrap();
    let plan = store.plan_schema_rollback(5, 6).expect("plan");
    let err = store.rollback_schema_upgrade(&plan).expect_err("must refuse");
    assert!(err.to_string().contains("restore the pre-upgrade backup"), "{err}");
    drop(store);
    assert_eq!(marker_version(&root), 6);
    assert!(columns(&db).contains(&"space".to_owned()));
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM claim_status WHERE space='company'"),
        1
    );
}
