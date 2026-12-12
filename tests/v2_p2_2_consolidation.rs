//! v2 P2.2 — consolidation report: duplicates and conflicts, report only.
//!
//! DoD (design doc P2.2): the run finds duplicate and conflicting claims,
//! changes nothing in the store, and sends nothing from a space whose
//! outbound rule is `deny` (checked with a recording mock provider).

use std::sync::Arc;

use llm_wiki::access::{AccessRegistry, SpaceMap};
use llm_wiki::consolidation_report::{RunOptions, run, to_markdown};
use llm_wiki::provider::{AiProvider, ProviderRequest, ProviderResult};
use llm_wiki::semantic::{
    CaptureCommand, ClaimDraft, ConfirmCommand, PrivacyLabel, ProposeCommand, SemanticConfig,
    SemanticStore, TrustedContext,
};
use parking_lot::Mutex;
use serde_json::json;

struct Recording {
    prompts: Mutex<Vec<String>>,
    answer: String,
}

impl AiProvider for Recording {
    fn complete(&self, request: &ProviderRequest) -> ProviderResult<String> {
        self.prompts.lock().push(request.prompt.clone());
        Ok(self.answer.clone())
    }
    fn adapter_name(&self) -> &str {
        "recording"
    }
}

fn add(store: &SemanticStore, ctx: &TrustedContext, op: &str, s: &str, p: &str, v: &str, space: &str) {
    store
        .capture(
            ctx,
            CaptureCommand {
                operation_id: format!("{op}-cap"),
                bytes: format!("{s} {p} {v}").into_bytes(),
                media_type: "text/plain; charset=utf-8".to_owned(),
            },
        )
        .unwrap();
    store
        .propose(
            ctx,
            ProposeCommand {
                operation_id: op.to_owned(),
                capture_operation_id: format!("{op}-cap"),
                draft: ClaimDraft {
                    subject: s.to_owned(),
                    predicate: p.to_owned(),
                    value: json!(v),
                    claim_kind: "operational".to_owned(),
                    domain: Some("personal".to_owned()),
                    confidence_basis_points: 8_000,
                    privacy_label: PrivacyLabel::LocalOnly,
                    valid_from: None,
                    valid_to: None,
                    space: Some(space.to_owned()),
                },
            },
        )
        .unwrap();
    store
        .confirm(
            ctx,
            ConfirmCommand {
                operation_id: format!("{op}-ok"),
                proposal_operation_id: op.to_owned(),
            },
        )
        .unwrap();
}

fn seeded() -> (tempfile::TempDir, SemanticStore) {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = SemanticStore::create(
        &dir.path().join("semantic-store"),
        SemanticConfig::enabled_for(dir.path()),
    )
    .unwrap();
    let ctx = store.trusted_context();
    // personal: an exact duplicate (predicate spelled two ways) + a conflict
    add(&store, &ctx, "p1", "best", "home_city", "Bangkok", "personal");
    add(&store, &ctx, "p2", "best", "Home City", "bangkok", "personal");
    add(&store, &ctx, "p3", "best", "employer", "Allianz Ayudhya", "personal");
    add(&store, &ctx, "p4", "best", "employer", "Krungthai-AXA", "personal");
    // company: a conflict that must stay local
    add(&store, &ctx, "c1", "acme", "contract_value", "4.2M THB", "company");
    add(&store, &ctx, "c2", "acme", "contract_value", "5.0M THB", "company");
    (dir, store)
}

fn space_map() -> SpaceMap {
    AccessRegistry::from_toml("default_space = \"personal\"\n")
        .unwrap()
        .space_map()
        .clone()
}

fn ai_answer() -> String {
    json!({"findings": [
        {"kind": "duplicate", "ids": ["c1", "c2"], "reason": "same city"},
        {"kind": "conflict", "ids": ["c1", "c99"], "reason": "unknown id is dropped"},
        {"kind": "merge_please", "ids": ["c1", "c2"], "reason": "unknown kind is dropped"}
    ]})
    .to_string()
}

#[test]
fn finds_duplicates_and_conflicts_and_changes_nothing() {
    let (_dir, store) = seeded();
    let head_before = store.ledger_head().unwrap();
    let provider = Recording {
        prompts: Mutex::new(Vec::new()),
        answer: ai_answer(),
    };
    let r = run(&store, Some(&provider), &space_map(), &RunOptions::default()).unwrap();

    assert_eq!(store.ledger_head().unwrap(), head_before, "report must not write");
    assert_eq!(r.writes, "report only: nothing was changed");
    assert_eq!(r.claims_checked, 6);

    let has = |kind: &str, space: &str, subject: &str, source: &str| {
        r.findings.iter().any(|f| {
            f.kind == kind && f.space == space && f.subject == subject && f.source == source
        })
    };
    assert!(has("duplicate", "personal", "best", "rule"), "{:#?}", r.findings);
    assert!(has("conflict", "personal", "best", "rule"), "{:#?}", r.findings);
    // company is checked locally by the rules
    assert!(has("conflict", "company", "acme", "rule"), "{:#?}", r.findings);
    // AI findings: only the valid one survives
    let ai: Vec<_> = r.findings.iter().filter(|f| f.source == "ai").collect();
    assert_eq!(ai.len(), 1, "{ai:#?}");
    assert_eq!(ai[0].space, "personal");
    assert_eq!(ai[0].claims.len(), 2);

    // company never left the server
    assert_eq!(r.ai.spaces_sent, vec!["personal".to_owned()]);
    assert_eq!(r.ai.spaces_skipped.len(), 1);
    assert_eq!(r.ai.spaces_skipped[0].space, "company");
    let prompts = provider.prompts.lock();
    assert_eq!(prompts.len(), 1);
    for p in prompts.iter() {
        assert!(!p.contains("acme"), "{p}");
        assert!(!p.contains("4.2M"), "{p}");
        assert!(p.contains("DATA ONLY"));
    }

    let md = to_markdown(&r);
    assert!(md.contains("Skipped company"), "{md}");
    assert!(md.contains("report only"), "{md}");
}

#[test]
fn no_ai_and_per_run_limit_and_secret_filter() {
    let (_dir, store) = seeded();
    let provider = Recording {
        prompts: Mutex::new(Vec::new()),
        answer: ai_answer(),
    };
    // --no-ai
    let r = run(
        &store,
        Some(&provider),
        &space_map(),
        &RunOptions {
            use_ai: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!r.ai.enabled);
    assert_eq!(provider.prompts.lock().len(), 0);
    assert!(!r.findings.is_empty());

    // limit 0: nothing sent, the subject is counted as over the limit
    let r = run(
        &store,
        Some(&provider),
        &space_map(),
        &RunOptions {
            max_ai_groups: 0,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(r.ai.calls, 0);
    assert_eq!(r.ai.groups_over_limit, 1);

    // a claim with a secret keeps its whole subject local
    let ctx = store.trusted_context();
    add(&store, &ctx, "p5", "best", "zai_key", "sk-proj-FAKEFAKEFAKEFAKEFAKE1234", "personal");
    let r = run(&store, Some(&provider), &space_map(), &RunOptions::default()).unwrap();
    assert_eq!(r.ai.groups_filtered, 1);
    assert_eq!(r.ai.calls, 0);
    assert!(provider.prompts.lock().is_empty());
}

#[test]
fn company_can_be_sent_when_its_rule_allows() {
    let (_dir, store) = seeded();
    let map = AccessRegistry::from_toml(
        "default_space = \"personal\"\n[[spaces]]\nname = \"company\"\noutbound = \"allow\"\n",
    )
    .unwrap()
    .space_map()
    .clone();
    let provider = Arc::new(Recording {
        prompts: Mutex::new(Vec::new()),
        answer: json!({"findings": []}).to_string(),
    });
    let r = run(&store, Some(provider.as_ref()), &map, &RunOptions::default()).unwrap();
    assert_eq!(r.ai.spaces_sent, vec!["company".to_owned(), "personal".to_owned()]);
    assert!(r.ai.spaces_skipped.is_empty());
    assert_eq!(provider.prompts.lock().len(), 2);
}
