//! v2 P0.5 — a token cannot approve its own proposal (only an admin may).
//!
//! DoD (design doc P0.5): the proposer token confirming its own proposal is
//! refused, except admin. Approvers work by `proposal_id`, need the
//! `confirm` scope and the proposal's space.

mod v2_harness;

use std::sync::Arc;

use llm_wiki::access::{AccessRegistry, token_sha256_hex};
use llm_wiki::mcp::bearer_auth::McpAuth;
use serde_json::{Value, json};
use v2_harness::*;

const PERSONAL_APPROVER: &str = "tok-personal-approver";

/// Harness plus one more token: confirm, `personal` only.
fn harness_with_personal_approver() -> Harness {
    let mut h = harness();
    let toml = format!(
        "{}[[tokens]]\nname = \"personal-approver\"\nsha256 = \"{}\"\nscopes = [\"read\",\"confirm\"]\nspaces = [\"personal\"]\n",
        registry_toml(),
        token_sha256_hex(PERSONAL_APPROVER)
    );
    h.auth = Arc::new(McpAuth {
        legacy_tokens: vec![OWNER_LEGACY.to_owned()],
        registry: Some(AccessRegistry::from_toml(&toml).unwrap().into()),
        default_space: "personal".to_owned(),
        cf_access: None,
    });
    h
}

async fn propose(h: &Harness, token: &str, op: &str, subject: &str, space: &str) -> String {
    let r = h
        .call(
            token,
            "brain_propose",
            json!({"operation_id": op, "utterance": format!("I said {subject}"), "subject": subject, "predicate": "note", "value": format!("{subject} value"), "space": space}),
        )
        .await
        .expect("propose");
    assert_eq!(r["status"], "proposed", "{r}");
    r["proposal_id"].as_str().unwrap().to_owned()
}

async fn search(h: &Harness, token: &str, q: &str) -> Vec<Value> {
    let r = h
        .call(token, "brain_recall", json!({"query": q}))
        .await
        .unwrap();
    r["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|x| x["kind"] == "claim")
        .cloned()
        .collect()
}

#[tokio::test]
async fn another_token_with_confirm_approves_by_proposal_id() {
    let h = harness();
    let id = propose(&h, CODE, "p1", "zeta", "company").await;
    assert!(search(&h, DESKTOP, "zeta").await.is_empty());
    let r = h
        .call(DESKTOP, "brain_confirm", json!({"proposal_id": id}))
        .await
        .expect("confirm");
    assert_eq!(r["status"], "confirmed", "{r}");
    assert_eq!(r["space"], "company");
    assert_eq!(r["proposed_by"], "token.claude-code");
    assert_eq!(search(&h, DESKTOP, "zeta").await.len(), 1);
}

#[tokio::test]
async fn proposer_cannot_confirm_its_own_proposal() {
    let h = harness();
    let id = propose(&h, DESKTOP, "p2", "theta", "personal").await;
    let err = h
        .call(DESKTOP, "brain_confirm", json!({"proposal_id": id}))
        .await
        .unwrap_err();
    assert!(err.contains("own proposal"), "{err}");
    // The operation-id path is the token's own namespace: refused too.
    let err = h
        .call(
            DESKTOP,
            "brain_confirm",
            json!({"operation_id": "c2", "proposal_operation_id": "p2"}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("own proposal"), "{err}");
    // Still pending, not searchable.
    assert!(search(&h, ADMIN, "theta").await.is_empty());
    // Rejecting your own proposal by id is refused as well.
    let err = h
        .call(
            DESKTOP,
            "brain_confirm",
            json!({"proposal_id": id, "decision": "reject"}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("own proposal"), "{err}");
    // An admin may approve it.
    let r = h
        .call(ADMIN, "brain_confirm", json!({"proposal_id": id}))
        .await
        .expect("admin confirm");
    assert_eq!(r["status"], "confirmed");
}

#[tokio::test]
async fn admin_may_confirm_its_own_proposal() {
    let h = harness();
    let id = propose(&h, ADMIN, "p3", "iota", "personal").await;
    let r = h
        .call(ADMIN, "brain_confirm", json!({"proposal_id": id}))
        .await
        .expect("admin self confirm by id");
    assert_eq!(r["status"], "confirmed");
    propose(&h, ADMIN, "p4", "kappa", "personal").await;
    h.call(
        ADMIN,
        "brain_confirm",
        json!({"operation_id": "c4", "proposal_operation_id": "p4"}),
    )
    .await
    .expect("admin self confirm by operation id");
    // Legacy BRAIN_MCP_TOKENS token = admin: same.
    propose(&h, OWNER_LEGACY, "p5", "lambda", "personal").await;
    h.call(
        OWNER_LEGACY,
        "brain_confirm",
        json!({"operation_id": "c5", "proposal_operation_id": "p5"}),
    )
    .await
    .expect("legacy self confirm");
}

#[tokio::test]
async fn token_without_confirm_cannot_approve() {
    let h = harness();
    let id = propose(&h, N8N, "p6", "mu", "personal").await;
    let err = h
        .call(CODE, "brain_confirm", json!({"proposal_id": id}))
        .await
        .unwrap_err();
    assert!(err.contains("brain_confirm"), "{err}");
}

#[tokio::test]
async fn approver_needs_the_proposals_space() {
    let h = harness_with_personal_approver();
    let id = propose(&h, CODEX, "p7", "nu", "company").await;
    let err = h
        .call(
            PERSONAL_APPROVER,
            "brain_confirm",
            json!({"proposal_id": id}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("not granted"), "{err}");
    let id = propose(&h, N8N, "p8", "xi", "personal").await;
    let r = h
        .call(
            PERSONAL_APPROVER,
            "brain_confirm",
            json!({"proposal_id": id}),
        )
        .await
        .expect("personal approve");
    assert_eq!(r["status"], "confirmed");
}

#[tokio::test]
async fn reject_by_proposal_id_then_it_is_not_pending() {
    let h = harness();
    let id = propose(&h, CODE, "p9", "omicron", "personal").await;
    let r = h
        .call(
            DESKTOP,
            "brain_confirm",
            json!({"proposal_id": id, "decision": "reject"}),
        )
        .await
        .expect("reject");
    assert_eq!(r["status"], "rejected", "{r}");
    let err = h
        .call(DESKTOP, "brain_confirm", json!({"proposal_id": id}))
        .await
        .unwrap_err();
    assert!(err.contains("no longer pending"), "{err}");
    assert!(search(&h, ADMIN, "omicron").await.is_empty());
}

#[tokio::test]
async fn unknown_proposal_id_is_an_error() {
    let h = harness();
    for id in ["not-a-uuid", "01a26955-d0e2-7a61-9ee2-80a67e73cd9c"] {
        let err = h
            .call(DESKTOP, "brain_confirm", json!({"proposal_id": id}))
            .await
            .unwrap_err();
        assert!(err.contains("unknown proposal_id"), "{err}");
    }
}

#[tokio::test]
async fn pending_list_shows_only_readable_spaces() {
    let h = harness_with_personal_approver();
    propose(&h, CODE, "p10", "pi", "personal").await;
    propose(&h, CODEX, "p11", "rho", "company").await;
    h.call(
        CODEX,
        "brain_propose",
        json!({"uri": "wiki://company/concepts/plan", "content": "---\ntitle: Plan\ntype: concept\n---\nQ1\n"}),
    )
    .await
    .unwrap();

    let all = h.call(DESKTOP, "brain_confirm", json!({})).await.unwrap();
    assert_eq!(all["claims"].as_array().unwrap().len(), 2, "{all}");
    assert_eq!(all["pages"].as_array().unwrap().len(), 1, "{all}");

    let mine = h
        .call(PERSONAL_APPROVER, "brain_confirm", json!({}))
        .await
        .unwrap();
    let claims = mine["claims"].as_array().unwrap();
    assert_eq!(claims.len(), 1, "{mine}");
    assert_eq!(claims[0]["space"], "personal");
    assert!(mine["pages"].as_array().unwrap().is_empty(), "{mine}");
}

#[tokio::test]
async fn agent_claims_are_marked_agent_reported_not_user_assertion() {
    let h = harness_with_personal_approver();
    let id = propose(&h, N8N, "n8n-kind-1", "Kettle", "personal").await;
    let r = h
        .call(PERSONAL_APPROVER, "brain_confirm", json!({"proposal_id": id, "decision": "approve"}))
        .await
        .expect("approve");
    assert_eq!(r["status"], "confirmed", "{r}");
    let got = h
        .call(N8N, "brain_get", json!({"subject": "Kettle"}))
        .await
        .expect("get");
    let claim = &got["claims"][0];
    assert_eq!(claim["kind"], "agent_reported", "{got}");
    assert_eq!(claim["confidence"], 0.7, "{got}");
}

#[tokio::test]
async fn agent_cannot_label_its_claim_as_the_users_own_words() {
    let h = harness();
    let err = h
        .call(
            N8N,
            "brain_propose",
            json!({"operation_id": "n8n-ua", "utterance": "x", "subject": "S", "predicate": "p",
                   "value": "v", "space": "personal", "claim_kind": "user_assertion"}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("reserved"), "{err}");
}
