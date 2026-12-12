//! v2 P0.2 — per-token tool filtering (+ the agent tools' space handling).
//!
//! DoD (design doc v2, P0.2):
//! - agent token `tools/list` returns 6 tools (7 with confirm)
//! - `tools/call` of a hidden tool is refused
//! - admin gets every tool
//!
//! Driven over real Streamable HTTP JSON-RPC (see `v2_harness`).

mod v2_harness;

use serde_json::json;
use v2_harness::*;

const AGENT6: [&str; 6] = [
    "brain_get",
    "brain_ingest_source",
    "brain_propose",
    "brain_recall",
    "brain_status",
    "profile_get",
];

#[tokio::test]
async fn agent_tokens_see_six_tools_seven_with_confirm() {
    let h = harness();
    for token in [CODE, CODEX, N8N] {
        assert_eq!(h.tool_names(token).await, AGENT6.to_vec(), "token {token}");
    }
    let mut seven = AGENT6.to_vec();
    seven.push("brain_confirm");
    seven.sort();
    assert_eq!(h.tool_names(DESKTOP).await, seven);
    assert_eq!(
        h.tool_names(READER).await,
        vec!["brain_get", "brain_recall", "brain_status", "profile_get"]
    );
}

#[tokio::test]
async fn admin_and_legacy_tokens_see_every_tool() {
    let h = harness();
    let all = llm_wiki::mcp::tools::tool_list().len();
    assert_eq!(all, 40, "39 v1 tools + brain_recall");
    assert_eq!(h.tool_names(ADMIN).await.len(), all);
    assert_eq!(h.tool_names(OWNER_LEGACY).await.len(), all);
}

#[tokio::test]
async fn hidden_tools_are_refused_at_call_time() {
    let h = harness();
    for tool in [
        "wiki_content_write",
        "wiki_spaces_remove",
        "brain_search",
        "brain_supersede",
        "brain_capture",
        "brain_extract",
        "semantic_search",
    ] {
        let err = h
            .call(CODE, tool, json!({}))
            .await
            .expect_err("hidden tool must be refused");
        assert!(
            err.contains("not available for this token"),
            "{tool}: {err}"
        );
    }
    // The admin token reaches the same tool (fails later on bad args, not
    // on visibility).
    let err = h
        .call(ADMIN, "brain_search", json!({}))
        .await
        .expect_err("missing query");
    assert!(!err.contains("not available"), "{err}");
}

async fn seed_pages(h: &Harness) {
    for (space, slug, title, body) in [
        (
            "personal",
            "concepts/garden-plan",
            "Garden plan",
            "Zucchini rotation for the backyard.",
        ),
        (
            "company",
            "concepts/pricing-plan",
            "Pricing plan",
            "Zucchini enterprise tier pricing.",
        ),
    ] {
        let content =
            format!("---\ntitle: {title}\ntype: concept\nstatus: active\n---\n\n{body}\n");
        h.call(
            OWNER_LEGACY,
            "wiki_content_write",
            json!({"uri": format!("wiki://{space}/{slug}"), "content": content, "commit": true}),
        )
        .await
        .unwrap_or_else(|e| panic!("seed {space}: {e}"));
    }
}

fn spaces_of(result: &serde_json::Value) -> Vec<String> {
    let mut v: Vec<String> = result["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["space"].as_str().unwrap().to_owned())
        .collect();
    v.sort();
    v.dedup();
    v
}

#[tokio::test]
async fn brain_recall_only_searches_granted_spaces() {
    let h = harness();
    seed_pages(&h).await;

    let both = h
        .call(CODE, "brain_recall", json!({"query": "zucchini"}))
        .await
        .unwrap();
    assert_eq!(spaces_of(&both), vec!["company", "personal"], "{both}");

    let codex = h
        .call(CODEX, "brain_recall", json!({"query": "zucchini"}))
        .await
        .unwrap();
    assert_eq!(spaces_of(&codex), vec!["company"], "{codex}");
    assert_eq!(codex["spaces"], json!(["company"]));

    // Asking for a space you lack yields nothing from it.
    let n8n = h
        .call(
            N8N,
            "brain_recall",
            json!({"query": "zucchini", "spaces": ["company"]}),
        )
        .await
        .unwrap();
    assert_eq!(n8n["count"], 0, "{n8n}");
}

#[tokio::test]
async fn brain_get_uri_and_profile_get_respect_spaces() {
    let h = harness();
    seed_pages(&h).await;
    let ok = h
        .call(
            CODEX,
            "brain_get",
            json!({"uri": "wiki://company/concepts/pricing-plan"}),
        )
        .await
        .unwrap();
    assert_eq!(ok["space"], "company");
    assert!(ok["content"].as_str().unwrap().contains("enterprise tier"));

    let err = h
        .call(
            CODEX,
            "brain_get",
            json!({"uri": "wiki://personal/concepts/garden-plan"}),
        )
        .await
        .expect_err("codex lacks personal");
    assert!(err.contains("not granted"), "{err}");

    // profile_get: default space ok, other space refused (by space or wiki).
    h.call(CODEX, "profile_get", json!({})).await.unwrap();
    for args in [json!({"space": "personal"}), json!({"wiki": "personal"})] {
        let err = h
            .call(CODEX, "profile_get", args)
            .await
            .expect_err("refused");
        assert!(err.contains("not granted"), "{err}");
    }
}

#[tokio::test]
async fn brain_ingest_source_file_path_is_space_checked() {
    let h = harness();
    seed_pages(&h).await;
    let err = h
        .call(
            N8N,
            "brain_ingest_source",
            json!({"operation_id": "op-i1", "file_path": "concepts/pricing-plan.md", "space": "company"}),
        )
        .await
        .expect_err("n8n lacks company");
    assert!(err.contains("not granted"), "{err}");
    // text ingest into the token's own space works
    let ok = h
        .call(
            N8N,
            "brain_ingest_source",
            json!({"operation_id": "op-i2", "text": "hello world"}),
        )
        .await
        .unwrap();
    assert_eq!(ok["chunk_count"], 1);
}

#[tokio::test]
async fn brain_propose_no_longer_needs_a_method() {
    let h = harness();
    let out = h
        .call(
            CODE,
            "brain_propose",
            json!({"operation_id": "op-p1", "subject": "Best", "predicate": "likes", "value": "tea"}),
        )
        .await
        .unwrap();
    assert_eq!(out["status"], "proposed", "{out}");
}
