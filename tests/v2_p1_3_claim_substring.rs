//! v2 P1.3 — claim search substring and query handling.
//!
//! DoD (design doc P1.3): "หุ้น" finds a claim with "ถือหุ้น"; the cause is
//! written down (see `llm_wiki::semantic::ClaimQueryPlan`). Short terms and
//! punctuation no longer fail silently.

mod v2_harness;

use llm_wiki::semantic::{
    ClaimDraft, ClaimQueryPlan, ConfirmCommand, PrivacyLabel, ProposeUserAssertionCommand,
    claim_query_plan,
};
use serde_json::json;
use v2_harness::*;

fn seed(h: &Harness) {
    let ctx = h.store.trusted_context();
    for (i, (s, p, v)) in [
        ("Best", "ถือหุ้น", "PTT"),
        ("Best", "ใช้ AI ช่วยวิเคราะห์", "Claude"),
        ("brain-mcp", "พอร์ตเซิร์ฟเวอร์", "2901"),
        ("owner:Best", "สนใจ", "c++ และ PTT."),
        ("JD", "role", "ตำแหน่งงาน"),
    ]
    .into_iter()
    .enumerate()
    {
        h.store
            .propose_user_assertion(
                &ctx,
                ProposeUserAssertionCommand {
                    operation_id: format!("p{i}"),
                    utterance: b"u".to_vec(),
                    draft: ClaimDraft {
                        subject: s.into(),
                        predicate: p.into(),
                        value: json!(v),
                        claim_kind: "user_assertion".into(),
                        domain: Some("t".into()),
                        confidence_basis_points: 9000,
                        privacy_label: PrivacyLabel::LocalOnly,
                        valid_from: None,
                        valid_to: None,
                        space: Some("personal".into()),
                    },
                },
            )
            .unwrap();
        h.store
            .confirm(
                &ctx,
                ConfirmCommand {
                    operation_id: format!("c{i}"),
                    proposal_operation_id: format!("p{i}"),
                },
            )
            .unwrap();
    }
}

fn subjects(h: &Harness, q: &str) -> Vec<String> {
    h.store
        .search_claims(q, None, 10)
        .unwrap_or_else(|e| panic!("{q}: {e}"))
        .into_iter()
        .map(|c| format!("{}|{}", c.subject, c.predicate))
        .collect()
}

#[test]
fn thai_substring_finds_claim() {
    let h = harness();
    seed(&h);
    assert_eq!(subjects(&h, "หุ้น"), vec!["Best|ถือหุ้น"]);
    assert_eq!(subjects(&h, "ถือหุ้น"), vec!["Best|ถือหุ้น"]);
}

#[test]
fn short_terms_match_as_substrings() {
    let h = harness();
    seed(&h);
    assert_eq!(subjects(&h, "AI"), vec!["Best|ใช้ AI ช่วยวิเคราะห์"]);
    assert_eq!(subjects(&h, "ai"), vec!["Best|ใช้ AI ช่วยวิเคราะห์"]);
    assert_eq!(subjects(&h, "JD"), vec!["JD|role"]);
    // short + long term: both must match
    assert_eq!(subjects(&h, "AI Claude"), vec!["Best|ใช้ AI ช่วยวิเคราะห์"]);
    assert!(subjects(&h, "AI 2901").is_empty());
    // a short Thai term is a substring
    assert_eq!(subjects(&h, "งา"), vec!["JD|role"]);
}

#[test]
fn punctuation_is_literal_not_fts_syntax() {
    let h = harness();
    seed(&h);
    assert_eq!(subjects(&h, "brain-mcp"), vec!["brain-mcp|พอร์ตเซิร์ฟเวอร์"]);
    assert_eq!(subjects(&h, "owner:Best"), vec!["owner:Best|สนใจ"]);
    assert_eq!(subjects(&h, "c++"), vec!["owner:Best|สนใจ"]);
    assert_eq!(subjects(&h, "\"PTT.\""), vec!["owner:Best|สนใจ"]);
    let ptt = subjects(&h, "PTT");
    assert_eq!(ptt.len(), 2, "{ptt:?}");
    // FTS5 operators are plain words now: no error
    assert!(subjects(&h, "a OR b NEAR").is_empty());
    assert!(subjects(&h, "").is_empty());
    assert!(subjects(&h, "   ").is_empty());
}

#[test]
fn plan_shapes() {
    assert_eq!(
        claim_query_plan("หุ้น AI brain-mcp* \"x\""),
        ClaimQueryPlan {
            fts: Some("\"หุ้น\" AND \"brain-mcp\"".into()),
            words: vec!["ai".into(), "x".into()],
            substrings: vec![],
        }
    );
}

#[tokio::test]
async fn brain_search_tool_uses_the_fix() {
    let h = harness();
    seed(&h);
    let v = h
        .call(ADMIN, "brain_search", json!({"query": "brain-mcp"}))
        .await
        .unwrap();
    assert_eq!(v["count"], 1, "{v}");
}
