//! v2 P1.7 — Console manages spaces, tokens and page-write policy.
//!
//! DoD (design doc): a space added in the Console is usable without a
//! restart; deleting a space removes it from recall but its files stay in
//! Git. Tokens created, changed, rotated, disabled or deleted in the
//! Console take effect on the next `/mcp` request.

mod v2_harness;

use llm_wiki::api::{ConsoleApiState, router};
use serde_json::{Value, json};
use v2_harness::*;

const SECRET: &str = "console-secret-for-tests";

async fn spawn_console(h: &Harness, state: ConsoleApiState) -> String {
    let state = state
        .with_engine(h.engine.clone())
        .with_access_registry(h.auth.registry.clone().unwrap());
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
        Self { base, client, cookie, csrf }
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

fn store_new() -> std::sync::Arc<llm_wiki::semantic::SemanticStore> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("s");
    let (s, _) = llm_wiki::semantic::SemanticStore::create(
        &root,
        llm_wiki::semantic::SemanticConfig::enabled_for(dir.path()),
    )
    .unwrap();
    std::mem::forget(dir);
    std::sync::Arc::new(s)
}

async fn mcp_status(h: &Harness, token: &str) -> u16 {
    h.post(
        Some(token),
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}),
    )
    .await
    .0
}

fn uris(v: &Value) -> Vec<String> {
    v["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["uri"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn tokens_change_without_restart_and_hashes_never_leave() {
    let h = harness();
    let c = Console::login(spawn_console(&h, ConsoleApiState::new(h.store.clone(), SECRET.into(), false)).await).await;

    let (st, view) = c.get("/access").await;
    assert_eq!(st, 200, "{view}");
    assert_eq!(view["tokens"].as_array().unwrap().len(), 6);
    assert!(!view.to_string().contains("sha256"));
    let names: Vec<&str> = view["spaces"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["company", "personal"]);

    // create → works on the next request
    let (st, v) = c
        .post("/access/tokens", json!({"name":"zcrew","scopes":["read","propose"],"spaces":["personal"]}))
        .await;
    assert_eq!(st, 200, "{v}");
    let tok = v["created"]["token"].as_str().unwrap().to_owned();
    assert!(h.call(&tok, "brain_recall", json!({"query":"x"})).await.is_ok());
    assert!(h.call(&tok, "brain_recall", json!({"query":"x","spaces":["company"]})).await.unwrap()["results"].as_array().unwrap().is_empty());

    // widen spaces
    let (st, v) = c.post("/access/tokens/zcrew", json!({"spaces":["personal","company"]})).await;
    assert_eq!(st, 200, "{v}");
    assert!(h.call(&tok, "brain_get", json!({"uri":"wiki://company/index"})).await.err().map_or(true, |e| !e.contains("not granted")));

    // rotate: old 401, new 200
    let (_, v) = c.post("/access/tokens/zcrew/rotate", json!({})).await;
    let tok2 = v["created"]["token"].as_str().unwrap().to_owned();
    assert_eq!(mcp_status(&h, &tok).await, 401);
    assert_eq!(mcp_status(&h, &tok2).await, 200);

    // disable, then delete
    c.post("/access/tokens/zcrew", json!({"disabled": true})).await;
    assert_eq!(mcp_status(&h, &tok2).await, 401);
    let (st, _) = c.post("/access/tokens/zcrew/delete", json!({})).await;
    assert_eq!(st, 200);
    assert_eq!(c.get("/access").await.1["tokens"].as_array().unwrap().len(), 6);

    // revoking one token leaves the others alone
    assert_eq!(mcp_status(&h, CODE).await, 200);

    // invalid change is refused and changes nothing
    let (st, v) = c.post("/access/tokens/codex", json!({"spaces": []})).await;
    assert_eq!(st, 400, "{v}");
    assert_eq!(mcp_status(&h, CODEX).await, 200);
    let (st, _) = c.post("/access/tokens", json!({"name":"Bad Name","scopes":["read"],"spaces":["personal"]})).await;
    assert_eq!(st, 400);
}

#[tokio::test]
async fn added_space_is_usable_at_once_and_removed_space_leaves_recall_but_keeps_files() {
    let h = harness();
    let c = Console::login(spawn_console(&h, ConsoleApiState::new(h.store.clone(), SECRET.into(), false)).await).await;

    let (st, v) = c.post("/access/spaces", json!({"name":"insurance","page_write":"inbox"})).await;
    assert_eq!(st, 200, "{v}");
    let path = std::path::PathBuf::from(v["added"]["path"].as_str().unwrap());
    assert!(path.join(".git").exists());
    let ins = v["spaces"].as_array().unwrap().iter().find(|s| s["name"] == "insurance").unwrap().clone();
    assert_eq!(ins["page_write"], "inbox");
    assert_eq!(ins["wiki"], "insurance");

    // grant DESKTOP the new space (no restart), propose a page there → Inbox
    c.post("/access/tokens/claude-desktop", json!({"spaces":["personal","company","insurance"]})).await;
    let r = h
        .call(
            CODE,
            "brain_propose",
            json!({"uri":"wiki://insurance/concepts/policy-a","space":"insurance","title":"Policy A"}),
        )
        .await;
    let e = r.unwrap_err();
    assert!(e.contains("not granted"), "CODE was not granted insurance: {e}");
    let r = h
        .call(
            DESKTOP,
            "brain_propose",
            json!({"uri":"wiki://insurance/concepts/policy-a","space":"insurance","title":"Policy A",
                   "content":"---\ntitle: \"Policy A\"\ntype: concept\nstatus: active\n---\n\nกรมธรรม์สุขภาพ แผน A\n"}),
        )
        .await
        .unwrap();
    assert_eq!(r["status"], "proposed", "{r}");
    let pid = r["proposal_id"].as_str().unwrap().to_owned();
    h.call(ADMIN, "brain_confirm", json!({"proposal_id": pid})).await.unwrap();
    let hit = h
        .call(DESKTOP, "brain_recall", json!({"query":"กรมธรรม์","spaces":["insurance"]}))
        .await
        .unwrap();
    assert!(uris(&hit).iter().any(|u| u.contains("policy-a")), "{hit}");

    // remove: gone from recall, files and history stay
    let (st, v) = c.post("/access/spaces/insurance/remove", json!({})).await;
    assert_eq!(st, 200, "{v}");
    assert!(v["removed"]["tokens_changed"].as_array().unwrap().iter().any(|t| t == "claude-desktop"));
    let hit = h.call(ADMIN, "brain_recall", json!({"query":"กรมธรรม์"})).await.unwrap();
    assert!(!uris(&hit).iter().any(|u| u.contains("policy-a")), "{hit}");
    assert!(path.join("wiki/concepts/policy-a.md").exists());
    let log = std::process::Command::new("git")
        .args(["log", "--oneline"])
        .current_dir(&path)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&log.stdout).lines().count() >= 2);

    // the default space cannot be removed
    let (st, _) = c.post("/access/spaces/personal/remove", json!({})).await;
    assert_eq!(st, 400);

    // re-adding reuses the files
    let (st, _) = c.post("/access/spaces", json!({"name":"insurance"})).await;
    assert_eq!(st, 200);
    let hit = h.call(ADMIN, "brain_recall", json!({"query":"กรมธรรม์"})).await.unwrap();
    assert!(uris(&hit).iter().any(|u| u.contains("policy-a")), "{hit}");
}

#[tokio::test]
async fn policy_change_applies_to_the_next_write() {
    let h = harness();
    let c = Console::login(spawn_console(&h, ConsoleApiState::new(h.store.clone(), SECRET.into(), false)).await).await;
    let page = |slug: &str| {
        json!({"uri": format!("wiki://personal/concepts/{slug}"), "title": slug,
               "content": format!("---\ntitle: \"{slug}\"\ntype: concept\nstatus: active\n---\n\nbody\n")})
    };
    let r = h.call(CODE, "brain_propose", page("one")).await.unwrap();
    assert_ne!(r["status"], "proposed", "personal defaults to auto: {r}");
    let (st, _) = c.post("/access/spaces/personal/policy", json!({"page_write":"inbox"})).await;
    assert_eq!(st, 200);
    let r = h.call(CODE, "brain_propose", page("two")).await.unwrap();
    assert_eq!(r["status"], "proposed", "{r}");
    let (st, _) = c.post("/access/spaces/personal/policy", json!({"page_write":"sometimes"})).await;
    assert_eq!(st, 400);
}

#[tokio::test]
async fn changes_need_csrf_and_a_recent_login() {
    let h = harness();
    let stale = ConsoleApiState::with_session_ttl_and_reauth_freshness(
        store_new(),
        SECRET.into(),
        false,
        chrono::Duration::hours(1),
        chrono::Duration::zero(),
    );
    let c = Console::login(spawn_console(&h, stale).await).await;
    std::thread::sleep(std::time::Duration::from_millis(20));
    let (st, v) = c.post("/access/tokens", json!({"name":"x","scopes":["read"],"spaces":["personal"]})).await;
    assert_eq!(st, 403, "{v}");
    assert_eq!(v["error"], "reauth_required");
    // reads still work
    assert_eq!(c.get("/access").await.0, 200);
    // no CSRF header → refused
    let r = c
        .client
        .post(format!("{}/access/tokens", c.base))
        .header("Cookie", &c.cookie)
        .json(&json!({"name":"x","scopes":["read"],"spaces":["personal"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 403);
}
