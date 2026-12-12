//! v2 P2.5 — one token per automated client, with activity per token.
//!
//! DoD (design doc P2.5): n8n, zcrew and the GLM worker each have their own
//! token; the Console shows activity per token; revoking one token leaves
//! the others working.

mod v2_harness;

use llm_wiki::access::Scope;
use llm_wiki::api::{ConsoleApiState, router};
use serde_json::{Value, json};
use v2_harness::*;

const SECRET: &str = "console-secret-for-tests";

fn add_token(h: &Harness, name: &str, scopes: Vec<Scope>, spaces: &[&str]) -> String {
    h.auth
        .registry
        .as_ref()
        .unwrap()
        .update(|f| {
            llm_wiki::access_live::create_token(
                f,
                name,
                scopes,
                spaces.iter().map(|s| (*s).to_owned()).collect(),
                None,
            )
        })
        .unwrap()
}

async fn spawn_console(h: &Harness) -> String {
    let state = ConsoleApiState::new(h.store.clone(), SECRET.into(), false)
        .with_engine(h.engine.clone())
        .with_access_registry(h.auth.registry.clone().unwrap())
        .with_page_inbox(h.server.page_inbox.clone().unwrap());
    let app = axum::Router::new().nest("/api/v1", router(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}/api/v1")
}

struct Console {
    base: String,
    client: reqwest::Client,
    cookie: String,
    csrf: String,
}

impl Console {
    async fn login(base: String) -> Self {
        let client = reqwest::Client::new();
        let resp = client
            .post(format!("{base}/auth/login"))
            .json(&json!({"secret": SECRET}))
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success());
        let cookie = resp.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let body: Value = resp.json().await.unwrap();
        let csrf = body["csrf_token"].as_str().unwrap().to_owned();
        Self {
            base,
            client,
            cookie,
            csrf,
        }
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        let r = self
            .client
            .get(format!("{}{path}", self.base))
            .header("Cookie", &self.cookie)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let r = self
            .client
            .post(format!("{}{path}", self.base))
            .header("Cookie", &self.cookie)
            .header("X-CSRF-Token", &self.csrf)
            .json(&body)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }
}

fn row<'a>(v: &'a Value, name: &str) -> &'a Value {
    v["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == name)
        .unwrap_or_else(|| panic!("no row for {name} in {v}"))
}

async fn tools_call_status(h: &Harness, token: &str) -> u16 {
    h.post(
        Some(token),
        json!({"jsonrpc":"2.0","id":9,"method":"tools/call",
               "params":{"name":"brain_status","arguments":{}}}),
    )
    .await
    .0
}

#[tokio::test]
async fn each_client_has_its_own_activity_and_revoking_one_leaves_the_rest() {
    let h = harness();
    // n8n already exists in the harness (read + propose, personal)
    let zcrew = add_token(&h, "zcrew", vec![Scope::Read, Scope::Propose], &["company"]);
    let glm = add_token(&h, "glm-worker", vec![Scope::Propose, Scope::Extract], &["personal"]);

    // n8n: 2 ok, 1 refused (tool it cannot see)
    h.call(N8N, "brain_recall", json!({"query": "anything"})).await.unwrap();
    h.call(N8N, "brain_status", json!({})).await.unwrap();
    h.call(N8N, "brain_confirm", json!({"operation_id": "x"}))
        .await
        .expect_err("n8n cannot confirm");
    // zcrew: 1 ok, 1 refused (space not granted)
    h.call(&zcrew, "brain_recall", json!({"query": "acme"})).await.unwrap();
    let err = h
        .call(&zcrew, "brain_get", json!({"uri": "wiki://personal/concepts/x"}))
        .await
        .expect_err("zcrew lacks personal");
    assert!(err.contains("not granted"), "{err}");
    // glm-worker: no read scope, so recall is refused
    h.call(&glm, "brain_recall", json!({"query": "x"}))
        .await
        .expect_err("worker cannot read");

    let c = Console::login(spawn_console(&h).await).await;
    let (status, v) = c.get("/access/activity?days=7").await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["days"], 7);
    let n8n = row(&v, "n8n");
    assert_eq!((n8n["ok"].as_u64(), n8n["denied"].as_u64()), (Some(2), Some(1)), "{n8n}");
    assert!(n8n["last_at"].is_string());
    let tools: Vec<&str> = n8n["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["tool"].as_str().unwrap())
        .collect();
    assert!(tools.contains(&"brain_recall") && tools.contains(&"brain_confirm"), "{tools:?}");
    let z = row(&v, "zcrew");
    assert_eq!((z["ok"].as_u64(), z["denied"].as_u64()), (Some(1), Some(1)), "{z}");
    let g = row(&v, "glm-worker");
    assert_eq!((g["ok"].as_u64(), g["denied"].as_u64()), (Some(0), Some(1)), "{g}");
    // a token that made no call is listed with zeros
    let reader = row(&v, "reader");
    assert_eq!(reader["ok"], 0);
    assert!(reader["last_at"].is_null());
    // nothing of the arguments is stored
    assert!(!v.to_string().contains("acme"), "{v}");

    // revoke n8n in the Console: n8n is refused at the door, the others work
    let (status, body) = c.post("/access/tokens/n8n/delete", json!({})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(tools_call_status(&h, N8N).await, 401);
    h.call(&zcrew, "brain_recall", json!({"query": "acme"})).await.unwrap();
    h.call(CODE, "brain_status", json!({})).await.unwrap();
    // the worker still gets past auth (it is refused only for the tool)
    assert_eq!(tools_call_status(&h, &glm).await, 200);

    // the revoked token's history stays, marked removed
    let (_, v) = c.get("/access/activity?days=1").await;
    let n8n = row(&v, "n8n");
    assert_eq!(n8n["removed"], true, "{n8n}");
    assert_eq!(n8n["ok"], 2);
    assert_eq!(row(&v, "zcrew")["ok"], 2);
}

#[tokio::test]
async fn activity_needs_a_console_login() {
    let h = harness();
    let base = spawn_console(&h).await;
    let r = reqwest::get(format!("{base}/access/activity")).await.unwrap();
    assert_eq!(r.status().as_u16(), 401);
}
