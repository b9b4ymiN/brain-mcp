//! Shared harness for the v2 P0 integration tests: a real rmcp Streamable
//! HTTP `/mcp` service (stateless, JSON responses) behind the real v2 auth
//! middleware, driven with real JSON-RPC requests through
//! `tower::ServiceExt::oneshot`. No stubbed MCP layer: tools/list and
//! tools/call go through `McpServer`'s `ServerHandler` impl exactly as
//! `llm-wiki serve --http` wires it.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::{Router, body::Body, http::Request};
use llm_wiki::access::{AccessRegistry, token_sha256_hex};
use llm_wiki::engine::WikiEngine;
use llm_wiki::mcp::McpServer;
use llm_wiki::mcp::auth::AuthPolicy;
use llm_wiki::mcp::bearer_auth::{McpAuth, layer_with};
use llm_wiki::semantic::{SemanticConfig, SemanticStore};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager,
};
use serde_json::{Value, json};
use tower::ServiceExt;

pub const OWNER_LEGACY: &str = "legacy-owner-token";
pub const DESKTOP: &str = "tok-claude-desktop"; // read,propose,confirm personal+company
pub const CODE: &str = "tok-claude-code"; // read,propose personal+company
pub const CODEX: &str = "tok-codex"; // read,propose company
pub const N8N: &str = "tok-n8n"; // read,propose personal
pub const READER: &str = "tok-reader"; // read personal
pub const ADMIN: &str = "tok-admin"; // admin *

pub struct Harness {
    pub dir: tempfile::TempDir,
    pub engine: Arc<WikiEngine>,
    pub store: Arc<SemanticStore>,
    pub server: McpServer,
    pub auth: Arc<McpAuth>,
    pub config_path: PathBuf,
}

pub fn registry_toml() -> String {
    let entry = |name: &str, tok: &str, scopes: &str, spaces: &str| {
        format!(
            "[[tokens]]\nname = \"{name}\"\nsha256 = \"{}\"\nscopes = [{scopes}]\nspaces = [{spaces}]\n\n",
            token_sha256_hex(tok)
        )
    };
    let mut s = String::from("default_space = \"personal\"\n\n");
    s += &entry(
        "claude-desktop",
        DESKTOP,
        "\"read\",\"propose\",\"confirm\"",
        "\"personal\",\"company\"",
    );
    s += &entry(
        "claude-code",
        CODE,
        "\"read\",\"propose\"",
        "\"personal\",\"company\"",
    );
    s += &entry("codex", CODEX, "\"read\",\"propose\"", "\"company\"");
    s += &entry("n8n", N8N, "\"read\",\"propose\"", "\"personal\"");
    s += &entry("reader", READER, "\"read\"", "\"personal\"");
    s += &entry("admin", ADMIN, "\"admin\"", "\"*\"");
    s
}

/// Two wikis registered under the space names (`personal` default,
/// `company`) plus a semantic store, wrapped like `serve()` does.
pub fn harness() -> Harness {
    harness_with_tokenizer(None)
}

/// Like [`harness`], with `index.tokenizer` overridden in the global config
/// before the engine is built (e.g. `Some("en_stem")` for the pre-P1.2
/// baseline).
pub fn harness_with_tokenizer(tokenizer: Option<&str>) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("state").join("config.toml");
    for (name, default) in [("personal", true), ("company", false)] {
        let repo = dir.path().join(name);
        llm_wiki::spaces::create(&repo, name, None, false, default, &config_path, None).unwrap();
    }
    if let Some(tok) = tokenizer {
        let mut cfg = llm_wiki::config::load_global(&config_path).unwrap();
        cfg.index.tokenizer = tok.to_owned();
        llm_wiki::config::save_global(&cfg, &config_path).unwrap();
    }
    let engine = Arc::new(WikiEngine::build(&config_path).unwrap());
    let semantic_root = dir.path().join("semantic-store");
    let (store, _admin) =
        SemanticStore::create(&semantic_root, SemanticConfig::enabled_for(dir.path())).unwrap();
    let store = Arc::new(store);
    let page_inbox =
        Arc::new(llm_wiki::page_inbox::PageInbox::open_in(dir.path().join("state")).unwrap());
    let server = McpServer::new(engine.clone())
        .with_semantic_store(store.clone())
        .with_page_inbox(page_inbox)
        .with_auth_policy(AuthPolicy::default(), llm_wiki::mcp::owner_principal());
    let auth = Arc::new(McpAuth {
        legacy_tokens: vec![OWNER_LEGACY.to_owned()],
        registry: Some(AccessRegistry::from_toml(&registry_toml()).unwrap().into()),
        default_space: "personal".to_owned(),
        cf_access: None,
    });
    Harness {
        dir,
        engine,
        store,
        server,
        auth,
        config_path,
    }
}

impl Harness {
    pub fn router(&self) -> Router {
        let server = self.server.clone();
        let config = StreamableHttpServerConfig::default()
            .with_stateful_mode(false)
            .with_json_response(true);
        let service: StreamableHttpService<McpServer, NeverSessionManager> =
            StreamableHttpService::new(
                move || Ok(server.clone()),
                Arc::new(NeverSessionManager::default()),
                config,
            );
        Router::new()
            .nest_service("/mcp", service)
            .layer(layer_with(self.auth.clone()))
    }

    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    /// Raw POST; returns (status, body json or Null).
    pub async fn post(&self, token: Option<&str>, body: Value) -> (u16, Value) {
        let mut req = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-06-18");
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let resp = self
            .router()
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, v)
    }

    pub async fn tool_names(&self, token: &str) -> Vec<String> {
        let (status, v) = self
            .post(
                Some(token),
                json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}),
            )
            .await;
        assert_eq!(status, 200, "tools/list status, body {v}");
        let mut names: Vec<String> = v["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("no tools in {v}"))
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect();
        names.sort();
        names
    }

    /// tools/call. Ok(result json parsed from the first text content) when
    /// the call succeeded, Err(message) for a JSON-RPC error or an
    /// `isError` tool result.
    pub async fn call(&self, token: &str, name: &str, args: Value) -> Result<Value, String> {
        let (status, v) = self
            .post(
                Some(token),
                json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":name,"arguments":args}}),
            )
            .await;
        assert_eq!(status, 200, "tools/call status, body {v}");
        if let Some(err) = v.get("error") {
            return Err(err["message"].as_str().unwrap_or("").to_owned());
        }
        let result = &v["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        if result["isError"].as_bool() == Some(true) {
            return Err(text);
        }
        Ok(serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }
}
