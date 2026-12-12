//! v2 P2.1 — procedure lifecycle: verify → promote → (fail) → needs review.
//!
//! DoD (design doc P2.1): 3 passing runs propose `status: verified`; the
//! change lands only after approval; a verified procedure ranks above a
//! draft one for the same query; a failing run of a verified procedure
//! proposes `needs_review`.

mod v2_harness;

use serde_json::{Value, json};
use v2_harness::*;

const VERIFIED_URI: &str = "wiki://personal/procedures/restart-n8n";
const DRAFT_URI: &str = "wiki://personal/procedures/restart-n8n-old";

fn page(title: &str) -> String {
    format!(
        "---\ntitle: \"{title}\"\ntype: procedure\nstatus: draft\nverification:\n- curl localhost:5678/healthz returns 200\n---\n\n# {title}\n\nรีสตาร์ท n8n บน VM: docker restart n8n แล้วเช็ค healthz\n"
    )
}

async fn make_procedure(h: &Harness, uri: &str, title: &str) {
    let r = h
        .call(ADMIN, "brain_propose", json!({"uri": uri, "content": page(title)}))
        .await
        .unwrap();
    assert_eq!(r["status"], "proposed", "procedure pages always need approval: {r}");
    let pid = r["proposal_id"].as_str().unwrap();
    h.call(DESKTOP, "brain_confirm", json!({"proposal_id": pid}))
        .await
        .unwrap();
}

async fn run(h: &Harness, token: &str, uri: &str, outcome: &str) -> Result<Value, String> {
    h.call(
        token,
        "brain_propose",
        json!({"kind": "procedure_run", "uri": uri, "outcome": outcome, "note": "ran on test VM"}),
    )
    .await
}

async fn content(h: &Harness, uri: &str) -> String {
    h.call(CODE, "brain_get", json!({"uri": uri})).await.unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn three_passing_runs_propose_verified_and_approval_applies_it() {
    let h = harness();
    make_procedure(&h, VERIFIED_URI, "Restart n8n").await;

    let r1 = run(&h, CODE, VERIFIED_URI, "pass").await.unwrap();
    assert_eq!(r1["counted"], true);
    assert_eq!(r1["passes_since_last_fail"], 1);
    assert!(r1["proposal_id"].is_null());
    // the same token again today does not count twice
    let again = run(&h, CODE, VERIFIED_URI, "pass").await.unwrap();
    assert_eq!(again["counted"], false);
    assert_eq!(again["passes_since_last_fail"], 1);

    run(&h, DESKTOP, VERIFIED_URI, "pass").await.unwrap();
    let r3 = run(&h, N8N, VERIFIED_URI, "pass").await.unwrap();
    assert_eq!(r3["passes_since_last_fail"], 3);
    let pid = r3["proposal_id"].as_str().expect("promotion proposed").to_owned();

    // nothing written yet
    assert!(content(&h, VERIFIED_URI).await.contains("status: draft"));
    // no second proposal while one is pending
    let r4 = run(&h, ADMIN, VERIFIED_URI, "pass").await.unwrap();
    assert_eq!(r4["pending_proposal"], true);
    assert!(r4["proposal_id"].is_null());

    h.call(DESKTOP, "brain_confirm", json!({"proposal_id": pid}))
        .await
        .unwrap();
    let c = content(&h, VERIFIED_URI).await;
    assert!(c.contains("status: verified"), "{c}");
    assert!(c.contains("verified_count: 3"), "{c}");
    assert!(c.contains("last_verified:"), "{c}");
    assert!(c.contains("docker restart n8n"), "body kept: {c}");
}

#[tokio::test]
async fn verified_procedure_ranks_above_draft() {
    let h = harness();
    make_procedure(&h, DRAFT_URI, "Restart n8n").await;
    make_procedure(&h, VERIFIED_URI, "Restart n8n").await;
    for t in [CODE, DESKTOP] {
        run(&h, t, VERIFIED_URI, "pass").await.unwrap();
    }
    let pid = run(&h, N8N, VERIFIED_URI, "pass").await.unwrap()["proposal_id"]
        .as_str()
        .unwrap()
        .to_owned();
    h.call(DESKTOP, "brain_confirm", json!({"proposal_id": pid}))
        .await
        .unwrap();

    let r = h
        .call(CODE, "brain_recall", json!({"query": "รีสตาร์ท n8n", "limit": 5}))
        .await
        .unwrap();
    let uris: Vec<&str> = r["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|x| x["uri"].as_str())
        .collect();
    let pos = |u: &str| uris.iter().position(|x| *x == u);
    let (v, d) = (pos(VERIFIED_URI), pos(DRAFT_URI));
    assert!(v.is_some() && d.is_some(), "{uris:?}");
    assert!(v < d, "verified should rank first: {uris:?}");
}

#[tokio::test]
async fn failing_run_of_verified_procedure_proposes_needs_review() {
    let h = harness();
    make_procedure(&h, VERIFIED_URI, "Restart n8n").await;
    for t in [CODE, DESKTOP] {
        run(&h, t, VERIFIED_URI, "pass").await.unwrap();
    }
    let pid = run(&h, N8N, VERIFIED_URI, "pass").await.unwrap()["proposal_id"]
        .as_str()
        .unwrap()
        .to_owned();
    h.call(DESKTOP, "brain_confirm", json!({"proposal_id": pid}))
        .await
        .unwrap();

    let f = run(&h, CODE, VERIFIED_URI, "fail").await.unwrap();
    assert_eq!(f["passes_since_last_fail"], 0);
    assert_eq!(f["failures"], 1);
    let pid = f["proposal_id"].as_str().expect("demotion proposed").to_owned();
    assert_eq!(f["proposal_reason"], "verified procedure failed a run and needs review");
    h.call(DESKTOP, "brain_confirm", json!({"proposal_id": pid}))
        .await
        .unwrap();
    let c = content(&h, VERIFIED_URI).await;
    assert!(c.contains("status: needs_review"), "{c}");
    assert!(c.contains("failure_count: 1"), "{c}");
}

#[tokio::test]
async fn refuses_bad_input_and_foreign_spaces() {
    let h = harness();
    make_procedure(&h, VERIFIED_URI, "Restart n8n").await;
    // read-only token
    assert!(run(&h, READER, VERIFIED_URI, "pass").await.is_err());
    // company-only token cannot touch a personal procedure
    let err = run(&h, CODEX, VERIFIED_URI, "pass").await.unwrap_err();
    assert!(err.contains("not granted"), "{err}");
    // bad outcome
    let err = run(&h, CODE, VERIFIED_URI, "maybe").await.unwrap_err();
    assert!(err.contains("outcome"), "{err}");
    // not a procedure page
    let concept = "wiki://personal/concepts/not-a-procedure";
    h.call(
        ADMIN,
        "brain_propose",
        json!({"uri": concept, "content": "---\ntitle: x\ntype: concept\nstatus: active\n---\n\nx\n"}),
    )
    .await
    .unwrap();
    let err = run(&h, CODE, concept, "pass").await.unwrap_err();
    assert!(err.contains("not a procedure"), "{err}");
    // missing page
    let err = run(&h, CODE, "wiki://personal/procedures/nope", "pass")
        .await
        .unwrap_err();
    assert!(err.contains("no page"), "{err}");
}
