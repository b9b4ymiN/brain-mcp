//! v2 P1.4 — brain_recall: valid time, 1-hop expansion, result shape.
//! The quality gate (success@5 >= 0.7 on 50 Thai queries) is
//! `v2_p1_1_thai_eval::thai_eval_brain_recall_gate`; p95 at 10k pages is
//! `v2_scale_10k` (ignored, run on demand).

mod v2_harness;

use std::fs;

use chrono::{Duration, Utc};
use llm_wiki::semantic::{ClaimDraft, ConfirmCommand, PrivacyLabel, ProposeUserAssertionCommand};
use serde_json::{Value, json};
use v2_harness::*;

fn page(h: &Harness, slug: &str, title: &str, body: &str) {
    let repo = h.root().join("personal");
    let dir = repo.join("wiki").join("concepts");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(format!("{slug}.md")),
        format!("---\ntitle: \"{title}\"\nstatus: active\ntype: concept\n---\n\n{body}\n"),
    )
    .unwrap();
}

fn claim(h: &Harness, tag: &str, value: &str, from_days: Option<i64>, to_days: Option<i64>) {
    let ctx = h.store.trusted_context();
    let now = Utc::now();
    h.store
        .propose_user_assertion(
            &ctx,
            ProposeUserAssertionCommand {
                operation_id: format!("p-{tag}"),
                utterance: b"u".to_vec(),
                draft: ClaimDraft {
                    subject: "Best".into(),
                    predicate: format!("ที่อยู่ {tag}"),
                    value: json!(value),
                    claim_kind: "user_assertion".into(),
                    domain: Some("t".into()),
                    confidence_basis_points: 9000,
                    privacy_label: PrivacyLabel::LocalOnly,
                    valid_from: from_days.map(|d| now + Duration::days(d)),
                    valid_to: to_days.map(|d| now + Duration::days(d)),
                    space: Some("personal".into()),
                },
            },
        )
        .unwrap();
    h.store
        .confirm(
            &ctx,
            ConfirmCommand {
                operation_id: format!("c-{tag}"),
                proposal_operation_id: format!("p-{tag}"),
            },
        )
        .unwrap();
}

fn kinds(v: &Value) -> Vec<String> {
    v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| match r["kind"].as_str().unwrap() {
            "claim" => format!("claim:{}", r["predicate"].as_str().unwrap()),
            _ => format!("page:{}", r["uri"].as_str().unwrap()),
        })
        .collect()
}

#[tokio::test]
async fn claims_outside_valid_time_are_filtered_unless_history() {
    let h = harness();
    claim(&h, "old", "คอนโดบางนา", Some(-400), Some(-30)); // ended
    claim(&h, "now", "คอนโดอารีย์", Some(-30), None); // current
    claim(&h, "future", "บ้านเชียงใหม่", Some(30), None); // not yet
    let now = h
        .call(DESKTOP, "brain_recall", json!({"query": "ที่อยู่"}))
        .await
        .unwrap();
    assert_eq!(kinds(&now), vec!["claim:ที่อยู่ now"], "{now}");
    let r = &now["results"][0];
    assert_eq!(r["valid_now"], true);
    assert!(r["valid_from"].is_string());
    assert!(r["snippet"].as_str().unwrap().contains("คอนโดอารีย์"));
    assert_eq!(r["source"]["type"], "claim");

    let all = h
        .call(DESKTOP, "brain_recall", json!({"query": "ที่อยู่", "history": true}))
        .await
        .unwrap();
    assert_eq!(all["count"], 3, "{all}");
    let invalid = all["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["valid_now"] == false)
        .count();
    assert_eq!(invalid, 2);

    let then = (Utc::now() - Duration::days(100)).to_rfc3339();
    let past = h
        .call(DESKTOP, "brain_recall", json!({"query": "ที่อยู่", "as_of": then}))
        .await
        .unwrap();
    assert_eq!(kinds(&past), vec!["claim:ที่อยู่ old"], "{past}");

    let bad = h
        .call(DESKTOP, "brain_recall", json!({"query": "x", "as_of": "yesterday"}))
        .await;
    assert!(bad.unwrap_err().contains("RFC 3339"));
}

#[tokio::test]
async fn pages_linking_to_a_hit_are_added_one_hop() {
    let h = harness();
    page(&h, "target", "สูตรกาแฟดริป", "บดเมล็ดหยาบ น้ำ 92 องศา");
    page(&h, "linker", "บันทึกเช้าวันเสาร์", "วันนี้ลองทำตาม [[concepts/target]] อีกครั้ง");
    page(&h, "unrelated", "เรื่องอื่น", "ไม่เกี่ยวกัน");
    llm_wiki::git::commit(&h.root().join("personal"), "pages").unwrap();
    h.engine.rebuild_index("personal").unwrap();

    let v = h
        .call(DESKTOP, "brain_recall", json!({"query": "กาแฟดริป"}))
        .await
        .unwrap();
    let got = kinds(&v);
    assert_eq!(got[0], "page:wiki://personal/concepts/target", "{v}");
    assert!(got.contains(&"page:wiki://personal/concepts/linker".to_owned()), "{v}");
    assert!(!got.iter().any(|k| k.ends_with("unrelated")));
    let linker = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["uri"] == "wiki://personal/concepts/linker")
        .unwrap();
    assert_eq!(linker["via"]["links_to"], "wiki://personal/concepts/target");

    let off = h
        .call(DESKTOP, "brain_recall", json!({"query": "กาแฟดริป", "expand": false}))
        .await
        .unwrap();
    assert_eq!(kinds(&off), vec!["page:wiki://personal/concepts/target"]);
    let p = &off["results"][0];
    assert_eq!(p["source"]["uri"], "wiki://personal/concepts/target");
    assert_eq!(p["space"], "personal");
    assert!(p["snippet"].is_string());
}

// Query text that is not valid tantivy syntax (a field-like `word:` or an
// unbalanced quote) still finds pages instead of quietly returning none.
#[tokio::test]
async fn query_syntax_errors_fall_back_to_plain_words() {
    let h = harness();
    page(&h, "coffee", "สูตรกาแฟดริป", "owner Best บดเมล็ดหยาบ");
    llm_wiki::git::commit(&h.root().join("personal"), "pages").unwrap();
    h.engine.rebuild_index("personal").unwrap();
    for q in ["owner:Best กาแฟดริป", "\"กาแฟดริป", "กาแฟดริป (ร้อน"] {
        let v = h.call(DESKTOP, "brain_recall", json!({"query": q, "expand": false})).await.unwrap();
        assert_eq!(kinds(&v), vec!["page:wiki://personal/concepts/coffee"], "query {q}: {v}");
    }
}
