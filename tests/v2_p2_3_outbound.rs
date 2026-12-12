//! v2 P2.3 — outbound rule per space at every AI provider (GLM) call.
//!
//! DoD (design doc P2.3): company content is refused before any network
//! call (the mock provider records zero calls); personal content still goes
//! out after the secret filter; the rule can be changed per space without a
//! restart; the Console's AI review follows the same rule and sends no
//! claims from other spaces.

mod v2_harness;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use llm_wiki::access::{Outbound, Scope};
use llm_wiki::provider::{AiProvider, ProviderRequest, ProviderResult};
use parking_lot::Mutex;
use serde_json::{Value, json};
use v2_harness::*;

/// Records every request that would have gone to the network.
struct RecordingProvider {
    calls: AtomicUsize,
    prompts: Mutex<Vec<String>>,
    response: String,
}

impl RecordingProvider {
    fn new(response: String) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            prompts: Mutex::new(Vec::new()),
            response,
        })
    }
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl AiProvider for RecordingProvider {
    fn complete(&self, request: &ProviderRequest) -> ProviderResult<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.prompts.lock().push(request.prompt.clone());
        Ok(self.response.clone())
    }
    fn adapter_name(&self) -> &str {
        "recording-mock"
    }
}

fn extraction_response() -> String {
    json!({"claims": [{
        "subject": "acme", "predicate": "renewal_date", "value": "2027-03-01",
        "claim_kind": "external_fact", "domain": "clients",
        "confidence_basis_points": 9000, "supported": true
    }]})
    .to_string()
}

/// A GLM worker token (`propose` + `extract`) on both spaces.
fn worker(h: &Harness, name: &str) -> String {
    h.auth
        .registry
        .as_ref()
        .unwrap()
        .update(|f| {
            llm_wiki::access_live::create_token(
                f,
                name,
                vec![Scope::Read, Scope::Propose, Scope::Extract],
                vec!["personal".to_owned(), "company".to_owned()],
                None,
            )
        })
        .unwrap()
}

fn harness_with(provider: Arc<RecordingProvider>) -> Harness {
    let mut h = harness();
    h.server = h
        .server
        .clone()
        .with_ai_provider(provider as Arc<dyn AiProvider>);
    h
}

async fn ingest(h: &Harness, token: &str, op: &str, space: &str, text: &str) -> Value {
    h.call(
        token,
        "brain_ingest_source",
        json!({"operation_id": op, "text": text, "space": space}),
    )
    .await
    .unwrap()
}

async fn extract(h: &Harness, token: &str, op: &str) -> Result<Value, String> {
    h.call(
        token,
        "brain_extract",
        json!({"capture_operation_id": format!("{op}-chunk-0"), "method": "llm_extraction"}),
    )
    .await
}

#[tokio::test]
async fn company_content_is_refused_before_any_provider_call() {
    let p = RecordingProvider::new(extraction_response());
    let h = harness_with(p.clone());
    let w = worker(&h, "glm-worker");
    let r = ingest(&h, &w, "co-1", "company", "สัญญาลูกค้า ACME ต่ออายุ 1 มี.ค. 2027 ราคา 4.2 ล้าน").await;
    assert_eq!(r["chunks"][0]["space"], "company");

    let err = extract(&h, &w, "co-1").await.unwrap_err();
    assert!(err.contains("outbound = deny"), "{err}");
    assert_eq!(p.calls(), 0, "nothing may reach the provider");
}

#[tokio::test]
async fn personal_content_goes_out_and_claims_land_in_its_space() {
    let p = RecordingProvider::new(extraction_response());
    let h = harness_with(p.clone());
    let w = worker(&h, "glm-worker");
    ingest(&h, &w, "pe-1", "personal", "นัดหมอฟันวันศุกร์ที่ 18 ธันวา").await;
    let r = extract(&h, &w, "pe-1").await.unwrap();
    assert_eq!(r["proposed_count"], 1, "{r}");
    assert_eq!(p.calls(), 1);
    assert!(p.prompts.lock()[0].contains("นัดหมอฟัน"));

    // the claim is a personal claim: a company-only token cannot see it
    // once confirmed
    let pid = r["proposed"][0]["proposal_id"].as_str().unwrap().to_owned();
    h.call(DESKTOP, "brain_confirm", json!({"proposal_id": pid}))
        .await
        .unwrap();
    let mine = h
        .call(CODE, "brain_recall", json!({"query": "acme renewal_date"}))
        .await
        .unwrap();
    assert!(mine["results"].to_string().contains("renewal_date"), "{mine}");
    let theirs = h
        .call(CODEX, "brain_recall", json!({"query": "acme renewal_date"}))
        .await
        .unwrap();
    assert_eq!(theirs["count"], 0, "{theirs}");
}

#[tokio::test]
async fn personal_content_with_a_secret_is_still_filtered() {
    let p = RecordingProvider::new(extraction_response());
    let h = harness_with(p.clone());
    let w = worker(&h, "glm-worker");
    ingest(
        &h,
        &w,
        "pe-2",
        "personal",
        "GLM key ของผมคือ sk-proj-FAKEFAKEFAKEFAKEFAKE1234 อย่าลืม",
    )
    .await;
    let err = extract(&h, &w, "pe-2").await.unwrap_err();
    assert!(err.contains("outbound policy denied"), "{err}");
    assert_eq!(p.calls(), 0);
}

#[tokio::test]
async fn the_rule_changes_per_space_without_a_restart() {
    let p = RecordingProvider::new(extraction_response());
    let h = harness_with(p.clone());
    let w = worker(&h, "glm-worker");
    let reg = h.auth.registry.as_ref().unwrap();

    ingest(&h, &w, "co-2", "company", "ข้อมูลบริษัทที่ตกลงให้ส่งได้").await;
    assert!(extract(&h, &w, "co-2").await.is_err());
    assert_eq!(p.calls(), 0);

    reg.update(|f| {
        llm_wiki::access_live::set_space_rules(f, "company", None, Some(Outbound::Allow))
    })
    .unwrap();
    extract(&h, &w, "co-2").await.unwrap();
    assert_eq!(p.calls(), 1);

    // and personal can be locked down too
    reg.update(|f| {
        llm_wiki::access_live::set_space_rules(f, "personal", None, Some(Outbound::Deny))
    })
    .unwrap();
    ingest(&h, &w, "pe-3", "personal", "เรื่องส่วนตัว").await;
    let err = extract(&h, &w, "pe-3").await.unwrap_err();
    assert!(err.contains("outbound = deny"), "{err}");
    assert_eq!(p.calls(), 1);
}

#[tokio::test]
async fn a_token_without_the_chunks_space_cannot_extract_it() {
    // The worker ingests into company, then loses company.
    let p = RecordingProvider::new(extraction_response());
    let h = harness_with(p.clone());
    let w = worker(&h, "glm-worker");
    let reg = h.auth.registry.as_ref().unwrap();
    reg.update(|f| {
        llm_wiki::access_live::set_space_rules(f, "company", None, Some(Outbound::Allow))
    })
    .unwrap();
    ingest(&h, &w, "co-3", "company", "ข้อมูลบริษัท").await;
    reg.update(|f| {
        llm_wiki::access_live::update_token(
            f,
            "glm-worker",
            llm_wiki::access_live::TokenChange {
                spaces: Some(vec!["personal".to_owned()]),
                ..Default::default()
            },
        )
    })
    .unwrap();
    let err = extract(&h, &w, "co-3").await.unwrap_err();
    assert!(err.contains("not granted"), "{err}");
    assert_eq!(p.calls(), 0);
}

#[tokio::test]
async fn agents_without_the_extract_scope_do_not_see_brain_extract() {
    let h = harness();
    assert!(!h.tool_names(CODE).await.contains(&"brain_extract".to_owned()));
    let w = worker(&h, "glm-worker");
    assert!(h.tool_names(&w).await.contains(&"brain_extract".to_owned()));
}

// An operation that is not an ingested chunk has no recorded space, so its
// text (here a company claim proposal) cannot be sent out through
// brain_extract by a non-admin token.
#[tokio::test]
async fn an_operation_without_a_recorded_space_is_not_sent() {
    let p = RecordingProvider::new(extraction_response());
    let h = harness_with(p.clone());
    let w = worker(&h, "glm-worker");
    h.call(
        &w,
        "brain_propose",
        json!({"operation_id": "co-claim", "subject": "ACME", "predicate": "ราคาเป้าหมาย",
               "value": "ลับ", "utterance": "ข้อมูลบริษัท", "space": "company"}),
    )
    .await
    .unwrap();
    let err = h
        .call(
            &w,
            "brain_extract",
            json!({"capture_operation_id": "co-claim", "method": "llm_extraction"}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("no space is recorded"), "{err}");
    assert_eq!(p.calls(), 0);
}
