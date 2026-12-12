//! v2 P0.6 — Cloudflare Access JWT accepted alongside Bearer tokens.
//!
//! DoD (design doc P0.6): a request with the right AUD → 200; wrong AUD,
//! expired or bad signature → 401; Bearer tokens still work.
//!
//! Tokens are signed here with a test-only RSA key
//! (`tests/fixtures/cf_access/`), and the verifier is given the matching
//! key set directly, so no network is used. The live Cloudflare key fetch
//! is not exercised by these tests.

mod v2_harness;

use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use llm_wiki::access::AccessRegistry;
use llm_wiki::cf_access::{CfAccessConfig, CfAccessVerifier};
use llm_wiki::mcp::bearer_auth::McpAuth;
use ring::signature::RsaKeyPair;
use serde_json::{Value, json};
use tower::ServiceExt;
use v2_harness::*;

const TEAM: &str = "https://brain-test.cloudflareaccess.com";
const AUD: &str = "aud-tag-brain-mcp-0001";
const KID: &str = "test-kid-1";

fn key(name: &str) -> RsaKeyPair {
    let path = format!(
        "{}/tests/fixtures/cf_access/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    let der = STANDARD
        .decode(std::fs::read_to_string(path).unwrap().trim())
        .unwrap();
    RsaKeyPair::from_der(&der).unwrap()
}

fn jwks() -> Vec<u8> {
    let kp = key("test_rsa_key.p1.b64");
    let public: ring::rsa::PublicKeyComponents<Vec<u8>> = kp.public().into();
    let n = URL_SAFE_NO_PAD.encode(&public.n);
    let e = URL_SAFE_NO_PAD.encode(&public.e);
    json!({"keys": [{"kid": KID, "kty": "RSA", "alg": "RS256", "use": "sig", "n": n, "e": e}]})
        .to_string()
        .into_bytes()
}

fn sign(kp: &RsaKeyPair, header: Value, claims: Value) -> String {
    let h = URL_SAFE_NO_PAD.encode(header.to_string());
    let c = URL_SAFE_NO_PAD.encode(claims.to_string());
    let msg = format!("{h}.{c}");
    let mut sig = vec![0u8; kp.public().modulus_len()];
    kp.sign(
        &ring::signature::RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        msg.as_bytes(),
        &mut sig,
    )
    .unwrap();
    format!("{msg}.{}", URL_SAFE_NO_PAD.encode(sig))
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn claims(email: &str) -> Value {
    json!({
        "aud": [AUD],
        "email": email,
        "exp": now() + 600,
        "iat": now(),
        "nbf": now() - 5,
        "iss": TEAM,
        "type": "app",
        "sub": "user-uuid",
    })
}

fn good_jwt(email: &str) -> String {
    sign(
        &key("test_rsa_key.p1.b64"),
        json!({"alg": "RS256", "kid": KID, "typ": "JWT"}),
        claims(email),
    )
}

fn registry() -> String {
    format!(
        "{}[cloudflare_access]\nteam_domain = \"{TEAM}\"\naud = [\"{AUD}\"]\n\n\
         [[tokens]]\nname = \"claude-ai\"\nscopes = [\"read\",\"propose\"]\nspaces = [\"personal\"]\naccess_identities = [\"Best@Example.com\"]\n\n\
         [[tokens]]\nname = \"n8n-cf\"\nscopes = [\"read\"]\nspaces = [\"company\"]\naccess_identities = [\"svc-client-id.access\"]\n\n\
         [[tokens]]\nname = \"gone\"\nscopes = [\"read\"]\nspaces = [\"personal\"]\naccess_identities = [\"former@example.com\"]\ndisabled = true\n",
        registry_toml()
    )
}

fn cf_harness() -> Harness {
    let mut h = harness();
    let registry = AccessRegistry::from_toml(&registry()).unwrap();
    let verifier =
        CfAccessVerifier::with_jwks(registry.cloudflare_access().unwrap().clone(), &jwks())
            .unwrap();
    h.auth = Arc::new(McpAuth {
        legacy_tokens: vec![OWNER_LEGACY.to_owned()],
        registry: Some(registry.into()),
        default_space: "personal".to_owned(),
        cf_access: Some(Arc::new(verifier)),
    });
    h
}

/// tools/list with optional bearer and optional CF JWT; (status, names).
async fn list(h: &Harness, bearer: Option<&str>, jwt: Option<&str>) -> (u16, Vec<String>) {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-06-18");
    if let Some(b) = bearer {
        req = req.header("authorization", format!("Bearer {b}"));
    }
    if let Some(j) = jwt {
        req = req.header("Cf-Access-Jwt-Assertion", j);
    }
    let body = json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}).to_string();
    let resp = h
        .router()
        .oneshot(req.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), 4 << 20)
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let mut names: Vec<String> = v["result"]["tools"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|t| t["name"].as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    (status, names)
}

#[tokio::test]
async fn correct_aud_is_accepted_with_the_mapped_entrys_tools() {
    let h = cf_harness();
    // Email match is case-insensitive.
    let (status, names) = list(&h, None, Some(&good_jwt("best@example.com"))).await;
    assert_eq!(status, 200);
    // claude-ai: read + propose → the 6 agent tools, no brain_confirm.
    assert_eq!(names.len(), 6, "{names:?}");
    assert!(!names.contains(&"brain_confirm".to_owned()));
    assert!(!names.contains(&"wiki_content_write".to_owned()));
}

#[tokio::test]
async fn service_token_common_name_maps_too() {
    let h = cf_harness();
    let mut c = claims("");
    c["email"] = json!("");
    c["common_name"] = json!("svc-client-id.access");
    let jwt = sign(
        &key("test_rsa_key.p1.b64"),
        json!({"alg": "RS256", "kid": KID}),
        c,
    );
    let (status, names) = list(&h, None, Some(&jwt)).await;
    assert_eq!(status, 200);
    assert_eq!(names.len(), 4, "read-only → 4 read tools: {names:?}");
}

#[tokio::test]
async fn wrong_aud_is_refused() {
    let h = cf_harness();
    let mut c = claims("best@example.com");
    c["aud"] = json!(["some-other-app"]);
    let jwt = sign(
        &key("test_rsa_key.p1.b64"),
        json!({"alg": "RS256", "kid": KID}),
        c,
    );
    assert_eq!(list(&h, None, Some(&jwt)).await.0, 401);
}

#[tokio::test]
async fn expired_token_is_refused() {
    let h = cf_harness();
    let mut c = claims("best@example.com");
    c["exp"] = json!(now() - 3600);
    let jwt = sign(
        &key("test_rsa_key.p1.b64"),
        json!({"alg": "RS256", "kid": KID}),
        c,
    );
    assert_eq!(list(&h, None, Some(&jwt)).await.0, 401);
    // Not yet valid.
    let mut c = claims("best@example.com");
    c["nbf"] = json!(now() + 3600);
    let jwt = sign(
        &key("test_rsa_key.p1.b64"),
        json!({"alg": "RS256", "kid": KID}),
        c,
    );
    assert_eq!(list(&h, None, Some(&jwt)).await.0, 401);
}

#[tokio::test]
async fn bad_signature_is_refused() {
    let h = cf_harness();
    // Signed by another key but claiming the trusted kid.
    let jwt = sign(
        &key("other_rsa_key.p1.b64"),
        json!({"alg": "RS256", "kid": KID}),
        claims("best@example.com"),
    );
    assert_eq!(list(&h, None, Some(&jwt)).await.0, 401);
    // Valid signature, claims swapped afterwards.
    let good = good_jwt("best@example.com");
    let parts: Vec<&str> = good.split('.').collect();
    let mut forged_claims = claims("best@example.com");
    forged_claims["email"] = json!("svc-client-id.access");
    let tampered = format!(
        "{}.{}.{}",
        parts[0],
        URL_SAFE_NO_PAD.encode(forged_claims.to_string()),
        parts[2]
    );
    assert_eq!(list(&h, None, Some(&tampered)).await.0, 401);
    // alg none.
    let none = format!(
        "{}.{}.",
        URL_SAFE_NO_PAD.encode(json!({"alg":"none","kid":KID}).to_string()),
        URL_SAFE_NO_PAD.encode(claims("best@example.com").to_string())
    );
    assert_eq!(list(&h, None, Some(&none)).await.0, 401);
    // Unknown kid.
    let jwt = sign(
        &key("test_rsa_key.p1.b64"),
        json!({"alg": "RS256", "kid": "other-kid"}),
        claims("best@example.com"),
    );
    assert_eq!(list(&h, None, Some(&jwt)).await.0, 401);
}

#[tokio::test]
async fn wrong_issuer_is_refused() {
    let h = cf_harness();
    let mut c = claims("best@example.com");
    c["iss"] = json!("https://evil.cloudflareaccess.com");
    let jwt = sign(
        &key("test_rsa_key.p1.b64"),
        json!({"alg": "RS256", "kid": KID}),
        c,
    );
    assert_eq!(list(&h, None, Some(&jwt)).await.0, 401);
}

#[tokio::test]
async fn identity_not_in_registry_or_disabled_is_refused() {
    let h = cf_harness();
    assert_eq!(
        list(&h, None, Some(&good_jwt("stranger@example.com")))
            .await
            .0,
        401
    );
    assert_eq!(
        list(&h, None, Some(&good_jwt("former@example.com")))
            .await
            .0,
        401
    );
}

#[tokio::test]
async fn bearer_tokens_still_work_with_cf_access_configured() {
    let h = cf_harness();
    let (s, names) = list(&h, Some(DESKTOP), None).await;
    assert_eq!(s, 200);
    assert_eq!(names.len(), 7, "{names:?}");
    let (s, names) = list(&h, Some(OWNER_LEGACY), None).await;
    assert_eq!(s, 200);
    assert_eq!(names.len(), llm_wiki::mcp::tools::tool_list().len());
    // A known bearer wins over a JWT for someone else.
    let (s, names) = list(&h, Some(ADMIN), Some(&good_jwt("best@example.com"))).await;
    assert_eq!(s, 200);
    assert_eq!(names.len(), llm_wiki::mcp::tools::tool_list().len());
    // Unknown bearer (e.g. Cloudflare's own OAuth token forwarded) + valid
    // JWT → the JWT's entry.
    let (s, names) = list(
        &h,
        Some("cloudflare-forwarded-token"),
        Some(&good_jwt("best@example.com")),
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(names.len(), 6);
    // Unknown bearer, no JWT → 401. Nothing → 401.
    assert_eq!(list(&h, Some("nope"), None).await.0, 401);
    assert_eq!(list(&h, None, None).await.0, 401);
}

#[tokio::test]
async fn jwt_is_ignored_when_cf_access_is_not_configured() {
    let h = harness();
    assert_eq!(
        list(&h, None, Some(&good_jwt("best@example.com"))).await.0,
        401
    );
}

#[test]
fn registry_validation_for_access_identities() {
    let base = "[[tokens]]\nname = \"x\"\nscopes = [\"read\"]\nspaces = [\"personal\"]\n";
    // Neither sha256 nor identities.
    let err = AccessRegistry::from_toml(base).unwrap_err();
    assert!(err.contains("sha256 or access_identities"), "{err}");
    // Identities without [cloudflare_access].
    let err =
        AccessRegistry::from_toml(&format!("{base}access_identities = [\"a@b.c\"]\n")).unwrap_err();
    assert!(err.contains("[cloudflare_access]"), "{err}");
    // Same identity on two entries.
    let dup = format!(
        "[cloudflare_access]\nteam_domain = \"{TEAM}\"\naud = [\"{AUD}\"]\n\n\
         {base}access_identities = [\"a@b.c\"]\n\n\
         [[tokens]]\nname = \"y\"\nscopes = [\"read\"]\nspaces = [\"personal\"]\naccess_identities = [\"A@B.C\"]\n"
    );
    let err = AccessRegistry::from_toml(&dup).unwrap_err();
    assert!(err.contains("more than one entry"), "{err}");
    // Bad team domain / empty aud.
    let err = AccessRegistry::from_toml(
        "[cloudflare_access]\nteam_domain = \"http://x\"\naud = [\"a\"]\n",
    )
    .unwrap_err();
    assert!(err.contains("https"), "{err}");
    let err = AccessRegistry::from_toml(
        "[cloudflare_access]\nteam_domain = \"https://x.cloudflareaccess.com\"\naud = []\n",
    )
    .unwrap_err();
    assert!(err.contains("aud"), "{err}");
}

#[test]
fn config_parses_from_toml() {
    let cfg: CfAccessConfig =
        toml::from_str(&format!("team_domain = \"{TEAM}/\"\naud = [\"{AUD}\"]\n")).unwrap();
    let cfg = cfg.validated().unwrap();
    assert_eq!(cfg.team_domain, TEAM);
}
