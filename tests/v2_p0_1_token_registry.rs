//! v2 P0.1 — token registry (name, hash, scopes, spaces).
//!
//! DoD (design doc v2, P0.1):
//! - a token without the `confirm` scope calling `brain_confirm` is refused
//! - legacy `BRAIN_MCP_TOKENS` still works as admin
//! - `serve` on a non-loopback address without any token refuses to start
//!
//! Driven over real Streamable HTTP JSON-RPC (see `v2_harness`).

mod v2_harness;

use llm_wiki::access::{AccessRegistry, token_sha256_hex};
use llm_wiki::config::ServeConfig;
use serde_json::json;
use v2_harness::*;

#[tokio::test]
async fn missing_or_unknown_token_is_401_with_www_authenticate() {
    let h = harness();
    let body = json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}});
    let (status, _) = h.post(None, body.clone()).await;
    assert_eq!(status, 401);
    let (status, _) = h.post(Some("not-a-registered-token"), body).await;
    assert_eq!(status, 401);

    // header check needs the raw response
    use tower::ServiceExt;
    let resp = h
        .router()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("host", "localhost")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 401);
    assert_eq!(
        resp.headers()
            .get("www-authenticate")
            .unwrap()
            .to_str()
            .unwrap(),
        "Bearer"
    );
}

#[tokio::test]
async fn token_without_confirm_scope_is_refused_brain_confirm() {
    let h = harness();
    for token in [CODE, CODEX, N8N, READER] {
        let err = h
            .call(
                token,
                "brain_confirm",
                json!({"operation_id":"op-c1","proposal_operation_id":"op-p1"}),
            )
            .await
            .expect_err("brain_confirm must be refused without confirm scope");
        assert!(
            err.contains("brain_confirm")
                && (err.contains("denied") || err.contains("not available")),
            "token {token}: unexpected refusal text: {err}"
        );
    }
}

#[tokio::test]
async fn confirm_scope_passes_the_capability_gate() {
    let h = harness();
    // The proposal does not exist, so the handler fails — but NOT at the
    // capability gate.
    let err = h
        .call(
            DESKTOP,
            "brain_confirm",
            json!({"operation_id":"op-c2","proposal_operation_id":"op-missing"}),
        )
        .await
        .expect_err("no such proposal");
    assert!(
        !err.contains("capability denied"),
        "gate wrongly denied: {err}"
    );
}

#[tokio::test]
async fn read_only_token_cannot_propose() {
    let h = harness();
    let err = h
        .call(
            READER,
            "brain_propose",
            json!({"operation_id":"op-r1","subject":"x","predicate":"y","value":"z","method":"agent"}),
        )
        .await
        .expect_err("read-only token must not propose");
    assert!(err.contains("brain_propose"), "{err}");
}

#[tokio::test]
async fn legacy_bearer_token_still_works_as_admin() {
    let h = harness();
    // Every tool is visible to the legacy (owner) token.
    let names = h.tool_names(OWNER_LEGACY).await;
    assert_eq!(names.len(), llm_wiki::mcp::tools::tool_list().len(), "{names:?}");
    // And it may confirm: the call reaches the handler (missing proposal),
    // it is not refused at the gate.
    let err = h
        .call(
            OWNER_LEGACY,
            "brain_confirm",
            json!({"operation_id":"op-c3","proposal_operation_id":"op-missing"}),
        )
        .await
        .expect_err("no such proposal");
    assert!(!err.contains("capability denied"), "{err}");
    let status = h
        .call(OWNER_LEGACY, "brain_status", json!({}))
        .await
        .unwrap();
    assert!(status.is_object(), "{status}");
}

#[test]
fn store_grants_follow_registry_edits_including_revocation() {
    let h = harness();
    let ctx = h
        .store
        .sync_client_capabilities("token.claude-desktop", &["propose", "confirm"])
        .unwrap();
    // Narrow: confirm removed from the registry → store-layer grant revoked.
    let ctx2 = h
        .store
        .sync_client_capabilities("token.claude-desktop", &["propose"])
        .unwrap();
    assert_eq!(
        ctx.client_id(),
        ctx2.client_id(),
        "client identity is stable"
    );
    let caps: Vec<String> = h
        .store
        .list_clients()
        .unwrap()
        .into_iter()
        .find(|c| c.label == "token.claude-desktop")
        .map(|c| c.capabilities)
        .unwrap();
    assert_eq!(caps, vec!["propose".to_owned()]);
}

// ── fail-closed startup ────────────────────────────────────────────────────

fn cfg(addr: &str, all: bool, env_name: &str) -> ServeConfig {
    ServeConfig {
        http_bind_address: addr.to_owned(),
        http_bind_all_interfaces: all,
        mcp_bearer_tokens_env: env_name.to_owned(),
        mcp_access_file: None,
        ..Default::default()
    }
}

#[test]
fn non_loopback_bind_without_any_token_refuses_to_start() {
    let unset = "V2_TEST_TOKENS_NEVER_SET";
    for (addr, all) in [
        ("0.0.0.0", false), // the v1 gap: 0.0.0.0 via http_bind_address
        ("192.168.1.10", false),
        ("::", false),
        ("127.0.0.1", true),
    ] {
        let err = cfg(addr, all, unset)
            .resolve_mcp_auth()
            .expect_err(&format!("{addr} all={all} must refuse"));
        assert!(err.to_string().contains("refusing to start"), "{err}");
    }
}

#[test]
fn loopback_without_token_stays_open_for_local_dev() {
    let auth = cfg("127.0.0.1", false, "V2_TEST_TOKENS_NEVER_SET")
        .resolve_mcp_auth()
        .unwrap();
    assert!(!auth.is_configured());
    let auth = cfg("::1", false, "V2_TEST_TOKENS_NEVER_SET")
        .resolve_mcp_auth()
        .unwrap();
    assert!(!auth.is_configured());
}

#[test]
fn registry_alone_satisfies_non_loopback_bind() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("access.toml");
    std::fs::write(&path, registry_toml()).unwrap();
    let mut c = cfg("0.0.0.0", false, "V2_TEST_TOKENS_NEVER_SET");
    c.mcp_access_file = Some(path);
    let auth = c.resolve_mcp_auth().unwrap();
    assert!(auth.is_configured());
    let p = auth.resolve_bearer(CODEX).unwrap();
    assert_eq!(p.name, "codex");
}

#[test]
fn registry_alone_satisfies_bind_all_interfaces() {
    // examples/config.docker.toml sets http_bind_all_interfaces = true; a
    // registry-only deployment (no BRAIN_MCP_TOKENS) must still start.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("access.toml");
    std::fs::write(&path, registry_toml()).unwrap();
    let mut c = cfg("127.0.0.1", true, "V2_TEST_TOKENS_NEVER_SET");
    c.mcp_access_file = Some(path);
    let auth = c.resolve_mcp_auth().expect("registry-only, all interfaces");
    assert!(auth.is_configured());
    assert_eq!(auth.resolve_bearer(CODEX).unwrap().name, "codex");
}

#[test]
fn registry_with_only_disabled_tokens_does_not_count_as_auth() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("access.toml");
    std::fs::write(
        &path,
        format!(
            "[[tokens]]\nname=\"off\"\nsha256=\"{}\"\nscopes=[\"read\"]\nspaces=[\"personal\"]\ndisabled=true\n",
            token_sha256_hex("x")
        ),
    )
    .unwrap();
    let mut c = cfg("0.0.0.0", false, "V2_TEST_TOKENS_NEVER_SET");
    c.mcp_access_file = Some(path);
    assert!(c.resolve_mcp_auth().is_err());
}

#[test]
fn invalid_registry_file_is_a_startup_error_even_on_loopback() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("access.toml");
    std::fs::write(&path, "[[tokens]]\nname=\"a\"\n").unwrap();
    let mut c = cfg("127.0.0.1", false, "V2_TEST_TOKENS_NEVER_SET");
    c.mcp_access_file = Some(path);
    assert!(c.resolve_mcp_auth().is_err());
    let mut c = cfg("127.0.0.1", false, "V2_TEST_TOKENS_NEVER_SET");
    c.mcp_access_file = Some(dir.path().join("missing.toml"));
    assert!(c.resolve_mcp_auth().is_err());
}

#[test]
fn registry_parses_example_from_docs() {
    assert!(AccessRegistry::from_toml(&registry_toml()).is_ok());
}
