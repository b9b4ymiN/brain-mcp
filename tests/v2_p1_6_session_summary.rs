//! v2 P1.6 — session-end summaries: daily cap + secret filter + Inbox.
//!
//! DoD (design doc P1.6): the 6th summary from the same token on the same
//! day is refused (cap 5); a summary carrying a fake token is redacted
//! before it is stored.

mod v2_harness;

use serde_json::{Value, json};
use v2_harness::*;

async fn send(h: &Harness, token: &str, summary: &str) -> Result<Value, String> {
    h.call(
        token,
        "brain_propose",
        json!({"kind": "session_summary", "summary": summary, "session_id": "abc-123"}),
    )
    .await
}

#[tokio::test]
async fn sixth_summary_same_token_same_day_is_refused() {
    let h = harness();
    for i in 0..5 {
        let r = send(&h, CODE, &format!("สรุปงานครั้งที่ {i}")).await.unwrap();
        assert_eq!(r["status"], "proposed", "{r}");
        assert_eq!(r["daily_cap"], 5);
        assert!(r["uri"].as_str().unwrap().starts_with("wiki://personal/sessions/"));
    }
    let err = send(&h, CODE, "ครั้งที่หก").await.unwrap_err();
    assert!(err.contains("daily cap reached"), "{err}");
    // another token has its own cap
    assert_eq!(send(&h, N8N, "จาก n8n").await.unwrap()["status"], "proposed");
}

#[tokio::test]
async fn secrets_are_redacted_before_storing_and_nothing_is_written_until_approved() {
    let h = harness();
    let fake = "sk-proj-FAKEFAKEFAKEFAKEFAKE1234";
    let r = send(
        &h,
        CODE,
        &format!("ตั้งค่า GLM เสร็จ ใช้ key {fake} และ password: hunter22 ทดสอบผ่าน"),
    )
    .await
    .unwrap();
    let names: Vec<&str> = r["redacted"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(names.contains(&"api-key"), "{r}");
    let uri = r["uri"].as_str().unwrap().to_owned();
    let pid = r["proposal_id"].as_str().unwrap().to_owned();

    // stored proposal (what an approver sees) has no secret
    let pending = h.call(DESKTOP, "brain_confirm", json!({})).await.unwrap();
    let text = pending.to_string();
    assert!(!text.contains(fake), "{text}");
    assert!(!text.contains("hunter22"), "{text}");
    assert!(text.contains("[REDACTED:api-key]"), "{text}");

    // not in the wiki yet
    assert!(h.call(CODE, "brain_get", json!({"uri": uri})).await.is_err());
    h.call(DESKTOP, "brain_confirm", json!({"proposal_id": pid}))
        .await
        .unwrap();
    let page = h.call(CODE, "brain_get", json!({"uri": uri})).await.unwrap();
    let content = page["content"].as_str().unwrap();
    assert!(content.contains("session-summary"), "{content}");
    assert!(content.contains("ทดสอบผ่าน"));
    assert!(!content.contains(fake));
}

#[tokio::test]
async fn needs_propose_scope_and_a_summary() {
    let h = harness();
    assert!(send(&h, READER, "x").await.is_err());
    let err = h
        .call(CODE, "brain_propose", json!({"kind": "session_summary"}))
        .await
        .unwrap_err();
    assert!(err.contains("summary"), "{err}");
    let big = "ก".repeat(20_000);
    assert!(send(&h, CODE, &big).await.unwrap_err().contains("limit"));
}
