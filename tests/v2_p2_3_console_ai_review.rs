//! v2 P2.3 — the Console's AI review follows each space's outbound rule.
//!
//! A company proposal (outbound = deny by default) is reviewed with the
//! deterministic rules only: the provider is never called. A personal
//! proposal is sent, and the prompt carries no claim from another space.

use std::sync::Arc;

use llm_wiki::access::AccessRegistry;
use llm_wiki::api::{ConsoleApiState, router};
use llm_wiki::provider::{AiProvider, ProviderRequest, ProviderResult};
use llm_wiki::semantic::{
    CaptureCommand, ClaimDraft, ConfirmCommand, PrivacyLabel, ProposeCommand, SemanticConfig,
    SemanticStore, TrustedContext,
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use uuid::Uuid;

const SECRET: &str = "dev-bootstrap-secret";

struct Recording {
    prompts: Mutex<Vec<String>>,
}

impl AiProvider for Recording {
    fn complete(&self, request: &ProviderRequest) -> ProviderResult<String> {
        self.prompts.lock().push(request.prompt.clone());
        Ok(r#"{"tags": []}"#.to_owned())
    }
    fn adapter_name(&self) -> &str {
        "recording"
    }
}

fn draft(subject: &str, predicate: &str, value: &str, space: &str) -> ClaimDraft {
    ClaimDraft {
        subject: subject.to_owned(),
        predicate: predicate.to_owned(),
        value: json!(value),
        claim_kind: "external_fact".to_owned(),
        domain: Some("clients".to_owned()),
        confidence_basis_points: 8_000,
        privacy_label: PrivacyLabel::LocalOnly,
        valid_from: None,
        valid_to: None,
        space: Some(space.to_owned()),
    }
}

fn propose(store: &SemanticStore, ctx: &TrustedContext, op: &str, d: ClaimDraft) -> Uuid {
    store
        .capture(
            ctx,
            CaptureCommand {
                operation_id: format!("{op}-cap"),
                bytes: format!("evidence for {op}: {} {}", d.subject, d.value).into_bytes(),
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
                draft: d,
            },
        )
        .unwrap()
        .generated
        .proposal_id
        .unwrap()
}

fn confirm(store: &SemanticStore, ctx: &TrustedContext, op: &str) {
    store
        .confirm(
            ctx,
            ConfirmCommand {
                operation_id: format!("{op}-confirm"),
                proposal_operation_id: op.to_owned(),
            },
        )
        .unwrap();
}

async fn review(base: &str, cookie: &str, pid: Uuid) -> Value {
    let resp = reqwest::Client::new()
        .get(format!("{base}/api/v1/inbox/{pid}/ai-review"))
        .header("Cookie", cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    resp.json().await.unwrap()
}

#[tokio::test]
async fn ai_review_respects_outbound_and_sends_only_same_space_claims() {
    let parent = tempfile::tempdir().unwrap();
    let (store, _admin) = SemanticStore::create(
        &parent.path().join("semantic-store"),
        SemanticConfig::enabled_for(parent.path()),
    )
    .unwrap();
    let store = Arc::new(store);
    let ctx = store.trusted_context();

    // an existing company claim about the same subject
    propose(&store, &ctx, "co-old", draft("acme", "contract_value", "4.2M THB secret-ish", "company"));
    confirm(&store, &ctx, "co-old");
    // an existing personal claim about the same subject
    propose(&store, &ctx, "pe-old", draft("acme", "met_at", "Bangkok meetup", "personal"));
    confirm(&store, &ctx, "pe-old");

    let company_pid = propose(&store, &ctx, "co-new", draft("acme", "renewal_date", "2027-03-01", "company"));
    let personal_pid = propose(&store, &ctx, "pe-new", draft("acme", "likes", "Thai food", "personal"));

    let registry: llm_wiki::access_live::LiveRegistry =
        AccessRegistry::from_toml("default_space = \"personal\"\n").unwrap().into();
    let provider = Arc::new(Recording {
        prompts: Mutex::new(Vec::new()),
    });
    let state = ConsoleApiState::new(store.clone(), SECRET.to_owned(), false)
        .with_ai_provider(provider.clone() as Arc<dyn AiProvider>)
        .with_access_registry(registry);
    let app = axum::Router::new().nest("/api/v1", router(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let resp = reqwest::Client::new()
        .post(format!("{base}/api/v1/auth/login"))
        .json(&json!({"secret": SECRET}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let cookie = resp.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();

    let co = review(&base, &cookie, company_pid).await;
    assert_eq!(co["ai_used"], false, "{co}");
    assert!(provider.prompts.lock().is_empty(), "company content must not be sent");

    let pe = review(&base, &cookie, personal_pid).await;
    assert_eq!(pe["ai_used"], true, "{pe}");
    let prompts = provider.prompts.lock();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("met_at"), "same-space claim kept: {}", prompts[0]);
    assert!(!prompts[0].contains("contract_value"), "company claim leaked: {}", prompts[0]);
    assert!(!prompts[0].contains("4.2M"), "{}", prompts[0]);
}
