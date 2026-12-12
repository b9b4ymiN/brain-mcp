use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;

use anyhow::Result;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use rmcp::ServiceExt;
use rmcp::transport::streamable_http_server::session::local::{LocalSessionManager, SessionConfig};
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde::Serialize;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::config;
use crate::deployment::ReadinessCheck;
use crate::engine::WikiEngine;
use crate::mcp::McpServer;
use crate::semantic::SemanticStore;

/// Configuration for the managed Hugo web UI spawned by `serve --web`.
#[derive(Debug, Clone)]
pub struct WebServeConfig {
    pub wiki: Option<String>,
    pub bind: String,
    pub port: u16,
    pub drafts: bool,
}

struct WebTarget {
    wiki_name: String,
    repo_root: PathBuf,
    wiki_root: String,
}

// ── HTTP app state ───────────────────────────────────────────────────────────

/// Shared state for the top-level ops routes (`/health`, `/ready`). Cheap to
/// clone — every field is behind an `Arc`.
///
/// Both routes read from the live `WikiEngine`; `/ready` additionally probes
/// the semantic store. The store handle is `Option` because the serve path
/// may run with brain_* tools disabled (no store attached) — in that shape
/// `/ready` reports `not_ready` with `db_reachable=false`, which is the
/// correct answer for a brain service that cannot serve brain traffic.
#[derive(Clone)]
struct AppState {
    engine: Arc<WikiEngine>,
    store: Option<Arc<SemanticStore>>,
}

// ── serve_stdio ───────────────────────────────────────────────────────────────

async fn serve_stdio(server: McpServer, mut shutdown: watch::Receiver<bool>) -> Result<()> {
    let transport = rmcp::transport::io::stdio();
    let service = server
        .serve(transport)
        .await
        .map_err(|e| anyhow::anyhow!("failed to start MCP stdio server: {e}"))?;

    tokio::select! {
        result = service.waiting() => {
            result.map_err(|e| anyhow::anyhow!("MCP stdio server error: {e}"))?;
        }
        _ = shutdown.changed() => {
            tracing::info!("stdio: shutdown signal received");
        }
    }
    Ok(())
}

// ── serve_http ────────────────────────────────────────────────────────────────

fn optional_duration_from_secs(secs: u64) -> Option<Duration> {
    if secs == 0 {
        None
    } else {
        Some(Duration::from_secs(secs))
    }
}

pub(crate) fn mcp_session_config(serve_cfg: &config::ServeConfig) -> SessionConfig {
    let mut session_config = SessionConfig::default();
    session_config.keep_alive = optional_duration_from_secs(serve_cfg.mcp_session_keep_alive_secs);
    session_config.init_timeout = optional_duration_from_secs(serve_cfg.mcp_init_timeout_secs);
    session_config.completed_cache_ttl =
        Duration::from_secs(serve_cfg.mcp_completed_cache_ttl_secs);
    session_config
}

async fn serve_http(
    server: McpServer,
    port: u16,
    serve_cfg: &config::ServeConfig,
    cancel: CancellationToken,
    engine: Arc<WikiEngine>,
    console_provider: Option<Arc<dyn crate::provider::AiProvider>>,
) -> Result<()> {
    // Security (S1 finding, Task B1): default bind is loopback (127.0.0.1).
    // Binding all interfaces requires explicit opt-in and emits a warning.
    let bind_addr: String = if serve_cfg.http_bind_all_interfaces {
        tracing::warn!(
            "HTTP server binding 0.0.0.0 (all interfaces) — this is UNAUTHENTICATED. \
             Only safe behind a reverse proxy with auth. Do NOT expose directly."
        );
        "0.0.0.0".to_owned()
    } else {
        serve_cfg.http_bind_address.clone()
    };
    let addr: SocketAddr = match bind_addr.parse::<std::net::IpAddr>() {
        Ok(ip) => (ip, port).into(),
        Err(_) => {
            tracing::error!(bind_addr = %bind_addr, "invalid http_bind_address, falling back to 127.0.0.1");
            ([127, 0, 0, 1], port).into()
        }
    };

    let config = StreamableHttpServerConfig::default()
        .with_cancellation_token(cancel.child_token())
        .with_allowed_hosts(serve_cfg.http_allowed_hosts.clone())
        .with_stateful_mode(serve_cfg.mcp_stateful_mode)
        .with_json_response(serve_cfg.mcp_json_response);
    let session_config = mcp_session_config(serve_cfg);

    tracing::info!(
        stateful_mode = serve_cfg.mcp_stateful_mode,
        json_response = serve_cfg.mcp_json_response,
        keep_alive_secs = ?session_config.keep_alive.map(|d| d.as_secs()),
        init_timeout_secs = ?session_config.init_timeout.map(|d| d.as_secs()),
        completed_cache_ttl_secs = session_config.completed_cache_ttl.as_secs(),
        "MCP HTTP session config",
    );
    if let Some(keep_alive) = session_config.keep_alive
        && keep_alive < Duration::from_secs(600)
    {
        tracing::warn!(
            keep_alive_secs = keep_alive.as_secs(),
            "MCP HTTP session keep_alive is short; remote clients may need to reinitialize frequently",
        );
    }

    // Console HTTP API (Task E0.2). Fail-closed: only build it when bootstrap
    // credentials are configured AND a semantic store is attached (F1 lesson
    // — the gate is on the real serve path, not just a contract). Clone the
    // store handle out before `server` is moved into the MCP service closure
    // below.
    //
    // Credential resolution (Phase G, 2026-07-20):
    //   - username: `console_dev_bootstrap_username_env` env var (default
    //     "USERNAME"). Optional — when unset, login falls back to the legacy
    //     single-credential shape.
    //   - password: `console_dev_bootstrap_password_env` env var (default
    //     "PASSWORD") > `console_dev_bootstrap_secret_file` (legacy Docker
    //     secret) > `console_dev_bootstrap_secret` (legacy direct string).
    //
    // A set password-env-var that resolves to empty is a fatal startup error
    // — we do NOT silently fall back to legacy secrets. An absent password
    // keeps the Console API router unmounted (matches the pre-G contract).
    let resolved_creds = serve_cfg.resolve_bootstrap_credentials()?;
    if resolved_creds.is_some() {
        let username_source = if resolved_creds
            .as_ref()
            .and_then(|c| c.username.as_ref())
            .is_some()
        {
            "env"
        } else {
            "unset"
        };
        tracing::info!(username_source, "console bootstrap credentials resolved");
    }
    // Resolved before the Console so both share the live token registry
    // (v2 P1.7: the Console edits it, `/mcp` reads it per request).
    let mcp_auth = Arc::new(serve_cfg.resolve_mcp_auth()?);
    let console_api = match (resolved_creds, server.semantic_store.clone()) {
        (Some(creds), Some(store)) => {
            tracing::info!(
                mode = if creds.username.is_some() {
                    "username+password"
                } else {
                    "legacy-secret"
                },
                "Console HTTP API mounted at /api/v1 (dev bootstrap auth)"
            );
            Some({
                // Phase 1.5 — boot-load the Subject Validator from `rules/`
                // (falling back to the embedded TOMLs when files are absent).
                // Canonical subjects come from the live entity table so the
                // allowlist can short-circuit known entities. A parse failure
                // is fatal: subject quality tags are part of the contract.
                let canonical_subjects = store.entity_canonical_subjects_owned();
                let rules_dir = std::path::Path::new("rules");
                let subject_validator =
                    crate::subject_validator::SubjectValidator::load_with_embedded_fallback(
                        rules_dir,
                        canonical_subjects,
                    )
                    .expect("FATAL: subject validator rules failed to parse");
                let mut state = crate::api::ConsoleApiState::with_credentials(
                    store,
                    creds.username,
                    creds.password,
                    serve_cfg.http_bind_all_interfaces,
                )
                .with_engine(engine.clone())
                .with_subject_validator(subject_validator);
                if let Some(inbox) = &server.page_inbox {
                    state = state.with_page_inbox(inbox.clone());
                }
                if let Some(registry) = &mcp_auth.registry {
                    state = state.with_access_registry(registry.clone());
                }
                if let Some(p) = &console_provider {
                    state = state.with_ai_provider(p.clone());
                }
                crate::api::router(state)
            })
        }
        _ => None,
    };

    let mut session_manager = LocalSessionManager::default();
    session_manager.session_config = session_config;

    // HTTP app state for the top-level ops routes (`/health`, `/ready`). Clones
    // the semantic-store handle out of the McpServer BEFORE `server` is moved
    // into the MCP service closure below — same pattern the Console API mount
    // uses two blocks up. `store` is None when brain_* tools are disabled.
    let app_state = AppState {
        engine: engine.clone(),
        store: server.semantic_store.clone(),
    };

    // Resolve MCP auth (v2 P0.1): legacy BRAIN_MCP_TOKENS (owner) + token
    // registry (scoped principals). Nothing configured + loopback = backward
    // compat (no auth). Nothing configured + non-loopback bind = fail-closed
    // (resolve_mcp_auth already errored).
    // v2: the registry's space ↔ wiki map drives space checks in tools.
    let server = match &mcp_auth.registry {
        Some(registry) => server.with_space_map(registry.current().space_map().clone()),
        None => server,
    };
    if let Some(registry) = &mcp_auth.registry {
        tracing::info!(
            tokens = registry.current().enabled_count(),
            default_space = registry.current().default_space(),
            "MCP token registry loaded"
        );
    }
    // `Some(layer)` only when some auth is configured; `None` keeps `/mcp`
    // open (default loopback dev setup). `FromFnLayer` holds an `Arc`, so
    // the later `.clone()` per branch is cheap.
    let mcp_auth_layer = mcp_auth
        .is_configured()
        .then(|| crate::mcp::bearer_auth::layer_with(mcp_auth.clone()));

    let router = if serve_cfg.mcp_stateful_mode {
        let service: StreamableHttpService<McpServer, LocalSessionManager> =
            StreamableHttpService::new(
                move || Ok(server.clone()),
                Arc::new(session_manager),
                config,
            );
        // Layer the auth on `/mcp` BEFORE the unauthenticated `/health`,
        // `/ready`, `/metrics` routes are added — axum's `.layer()` wraps
        // only the routes registered above it on this builder.
        let mut mcp_router = axum::Router::new().nest_service("/mcp", service);
        if let Some(layer) = mcp_auth_layer.clone() {
            mcp_router = mcp_router.layer(layer);
        }
        mcp_router
            .route("/health", axum::routing::get(health_handler))
            .route("/ready", axum::routing::get(ready_handler))
            .route("/metrics", axum::routing::get(metrics_handler))
            .with_state(app_state.clone())
    } else {
        let service: StreamableHttpService<McpServer, NeverSessionManager> =
            StreamableHttpService::new(
                move || Ok(server.clone()),
                Arc::new(NeverSessionManager::default()),
                config,
            );
        let mut mcp_router = axum::Router::new().nest_service("/mcp", service);
        if let Some(layer) = mcp_auth_layer.clone() {
            mcp_router = mcp_router.layer(layer);
        }
        mcp_router
            .route("/health", axum::routing::get(health_handler))
            .route("/ready", axum::routing::get(ready_handler))
            .route("/metrics", axum::routing::get(metrics_handler))
            .with_state(app_state)
    };

    let router = match console_api {
        Some(api) => router.nest("/api/v1", api),
        None => router,
    };

    // Console static assets (Task E0.3). Served at `/` as a fallback — after the
    // `/mcp`, `/health`, and `/api/v1` mounts have had their chance to match — so
    // it never shadows an API route. NOT an auth gate: the login page/bundle must
    // load before a session exists. `None`/empty ⇒ nothing mounted.
    let router = match &serve_cfg.console_static_dir {
        Some(dir) if !dir.as_os_str().is_empty() => {
            tracing::info!(dir = %dir.display(), "Console static assets served at / (fallback, strict CSP)");
            router.fallback_service(crate::api::static_router(dir.clone()))
        }
        _ => router,
    };

    let max_attempts = if serve_cfg.max_restarts == 0 {
        1
    } else {
        serve_cfg.max_restarts
    };
    let mut backoff = std::time::Duration::from_secs(serve_cfg.restart_backoff as u64);
    let max_backoff = std::time::Duration::from_secs(30);

    for attempt in 1..=max_attempts {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => {
                tracing::info!(%addr, "HTTP server listening");
                axum::serve(listener, router)
                    .with_graceful_shutdown(cancel.cancelled_owned())
                    .await
                    .map_err(|e| anyhow::anyhow!("HTTP server error: {e}"))?;
                return Ok(());
            }
            Err(e) => {
                if attempt == max_attempts {
                    return Err(anyhow::anyhow!(
                        "HTTP bind failed after {max_attempts} attempts: {e}"
                    ));
                }
                tracing::warn!(
                    %addr,
                    error = %e,
                    attempt,
                    max = max_attempts,
                    "HTTP bind failed, retrying",
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(max_backoff);
            }
        }
    }
    unreachable!()
}

// ── web supervisor ────────────────────────────────────────────────────────────

fn selected_web_target(manager: &WikiEngine, explicit_wiki: Option<&str>) -> Result<WebTarget> {
    let engine = manager.state.read();
    let wiki_name = engine.resolve_wiki_name(explicit_wiki).to_string();
    let space = engine.space(&wiki_name)?;
    let repo_root = space.repo_root.clone();
    let wiki_root = space
        .wiki_root
        .strip_prefix(&space.repo_root)
        .unwrap_or_else(|_| std::path::Path::new("wiki"))
        .to_string_lossy()
        .replace('\\', "/");
    Ok(WebTarget {
        wiki_name,
        repo_root,
        wiki_root,
    })
}

fn prepare_web_target(target: &WebTarget) -> Result<()> {
    if !crate::web::is_installed(&target.repo_root) {
        crate::web::install_hugo_site(
            &target.repo_root,
            &target.wiki_name,
            &target.wiki_root,
            false,
        )?;
    } else {
        crate::web::sync_hugo_content(&target.repo_root, &target.wiki_root)?;
    }
    Ok(())
}

fn restart_hugo_child(
    child: &mut std::process::Child,
    target: &WebTarget,
    cfg: &WebServeConfig,
) -> Result<()> {
    if let Err(e) = child.kill() {
        tracing::warn!(error = %e, "failed to stop Hugo before refresh restart");
    }
    let _ = child.wait();
    *child = crate::web::spawn_hugo_server(&target.repo_root, &cfg.bind, cfg.port, cfg.drafts)?;
    Ok(())
}

async fn drain_refresh_events(
    rx: &mut mpsc::Receiver<String>,
    selected_wiki: &str,
    debounce: Duration,
) -> bool {
    let mut refresh_selected = false;
    let deadline = tokio::time::sleep(debounce);
    tokio::pin!(deadline);

    loop {
        tokio::select! {
            value = rx.recv() => match value {
                Some(wiki) => {
                    if wiki == selected_wiki {
                        refresh_selected = true;
                    }
                }
                None => break,
            },
            _ = &mut deadline => break,
        }
    }

    refresh_selected
}

async fn run_web_supervisor(
    target: WebTarget,
    cfg: WebServeConfig,
    mut child: std::process::Child,
    mut rx: mpsc::Receiver<String>,
    cancel: CancellationToken,
) {
    let mut health = tokio::time::interval(Duration::from_secs(5));
    let refresh_debounce = Duration::from_millis(750);

    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            maybe_wiki = rx.recv() => {
                let Some(wiki) = maybe_wiki else {
                    break;
                };
                let mut refresh_selected = wiki == target.wiki_name;
                refresh_selected |= drain_refresh_events(&mut rx, &target.wiki_name, refresh_debounce).await;
                if refresh_selected {
                    if let Err(e) = prepare_web_target(&target)
                        .and_then(|_| restart_hugo_child(&mut child, &target, &cfg))
                    {
                        tracing::error!(wiki = %target.wiki_name, error = %e, "managed Hugo refresh failed");
                    } else {
                        tracing::info!(wiki = %target.wiki_name, "managed Hugo refreshed");
                    }
                }
            }
            _ = health.tick() => {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        tracing::warn!(wiki = %target.wiki_name, %status, "Hugo exited, restarting");
                        match crate::web::spawn_hugo_server(&target.repo_root, &cfg.bind, cfg.port, cfg.drafts) {
                            Ok(next) => child = next,
                            Err(e) => tracing::error!(wiki = %target.wiki_name, error = %e, "failed to restart Hugo"),
                        }
                    }
                    Ok(None) => {}
                    Err(e) => tracing::warn!(wiki = %target.wiki_name, error = %e, "failed to check Hugo status"),
                }
            }
        }
    }

    if let Err(e) = child.kill() {
        tracing::warn!(error = %e, "failed to stop managed Hugo");
    }
    let _ = child.wait();
    tracing::info!(wiki = %target.wiki_name, "managed Hugo stopped");
}

// ── serve (orchestration) ─────────────────────────────────────────────────────

/// Start the wiki server — spawns stdio, HTTP, ACP, and watcher transports as configured.
/// Build the AI provider from `[provider]` (used by `serve` and by the
/// v2 P2.2 consolidation report). `Ok(None)` when the provider is not
/// enabled.
pub fn build_ai_provider(
    provider_cfg: &crate::config::ProviderSection,
    state_dir: &std::path::Path,
) -> std::result::Result<Option<Arc<dyn crate::provider::AiProvider>>, String> {
    let Some((cfg, compliance)) = provider_cfg.resolve().map_err(|e| format!("{e}"))? else {
        return Ok(None);
    };
    let compliance_log_path = state_dir.join("provider_compliance.jsonl");
    // `[provider] timeout_secs` (default 600) — found live 2026-07-19:
    // the previous hardcoded 60 s `reqwest` client timeout was too
    // short for `brain_extract` against reasoning models (a single
    // ~4 KB chunk measured 119 s end-to-end against glm-4.6).
    let provider_timeout = std::time::Duration::from_secs(provider_cfg.timeout_secs);
    let adapter = crate::provider::ZaiHttpAdapter::with_timeout(
        cfg,
        compliance,
        compliance_log_path,
        provider_timeout,
    )
    .map_err(|e| format!("failed to construct AI provider adapter (compliance log unwritable?): {e}"))?;
    Ok(Some(Arc::new(adapter)))
}

pub async fn serve(
    config_path: &std::path::Path,
    http_port: Option<u16>,
    acp: bool,
    watch: bool,
    web: Option<WebServeConfig>,
) -> Result<()> {
    // 1. Build WikiEngine
    let manager = Arc::new(WikiEngine::build(config_path)?);

    let (wiki_count, serve_cfg, provider_cfg, http_enabled, resolved_port) = {
        let engine = manager.state.read();
        let count = engine.spaces.len();
        let cfg = engine.config.serve.clone();
        let provider = engine.config.provider.clone();
        let http = http_port.is_some() || cfg.http;
        let port = http_port.unwrap_or(cfg.http_port);
        (count, cfg, provider, http, port)
    };

    // 2. Log startup summary
    let mut transports = vec!["stdio".to_string()];
    if http_enabled {
        transports.push(format!("http :{resolved_port}"));
    }
    if acp {
        transports.push("acp".to_string());
    }
    if watch {
        transports.push("watch".to_string());
    }
    if web.is_some() {
        transports.push("web".to_string());
    }
    tracing::info!(
        wikis = wiki_count,
        transports = %transports.join("] ["),
        "server started",
    );

    // 3. Shutdown coordination
    let cancel = CancellationToken::new();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // ctrl_c handler
    let cancel_for_signal = cancel.clone();
    tokio::spawn(async move {
        tokio::signal::ctrl_c().await.ok();
        tracing::info!("shutdown signal received");
        cancel_for_signal.cancel();
        let _ = shutdown_tx.send(true);
    });

    // 4. Build MCP server and optional managed web-refresh channel.
    let (web_refresh_tx, web_refresh_rx) = if web.is_some() {
        let (tx, rx) = mpsc::channel::<String>(128);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    // Phase C: attach a SemanticStore for brain_* tools. Create if absent,
    // open if present. Path: state_dir/semantic-store.
    let state_dir = {
        let engine = manager.state.read();
        engine.state_dir.clone()
    };
    let semantic_root = state_dir.join("semantic-store");
    let semantic_store = if semantic_root.join("store.marker.json").exists() {
        match crate::semantic::SemanticStore::open(
            &semantic_root,
            crate::semantic::SemanticConfig::enabled_for(&state_dir),
        ) {
            Ok(store) => {
                tracing::info!(path = %semantic_root.display(), "semantic store opened");
                Some(Arc::new(store))
            }
            Err(e) => {
                tracing::warn!(error = %e, "failed to open semantic store; brain_* tools disabled");
                None
            }
        }
    } else {
        match crate::semantic::SemanticStore::create(
            &semantic_root,
            crate::semantic::SemanticConfig::enabled_for(&state_dir),
        ) {
            Ok((store, _admin)) => {
                tracing::info!(path = %semantic_root.display(), "semantic store created");
                Some(Arc::new(store))
            }
            Err(e) => {
                tracing::warn!(error = %e, "failed to create semantic store; brain_* tools disabled");
                None
            }
        }
    };

    let mut mcp_server = if let Some(tx) = web_refresh_tx.clone() {
        McpServer::with_web_refresh(manager.clone(), tx)
    } else {
        McpServer::new(manager.clone())
    };
    if let Some(store) = semantic_store {
        mcp_server = mcp_server.with_semantic_store(store);
    }
    // v2 P0.4: page Inbox + audit log at state_dir/v2-pages.sqlite3.
    match crate::page_inbox::PageInbox::open_in(&state_dir) {
        Ok(inbox) => {
            tracing::info!(path = %inbox.path().display(), "v2 page inbox opened");
            mcp_server = mcp_server.with_page_inbox(Arc::new(inbox));
        }
        Err(e) => {
            tracing::warn!(error = %e, "failed to open v2 page inbox; agent page writes disabled");
        }
    }
    // Task F2.3: attach the per-source byte cap + per-client rate limiter to
    // the hot path. `serve()` is the only production constructor for McpServer
    // — every other entry point (tests, dev helpers) builds one without
    // limits, which keeps the gate OFF for them and preserves backwards
    // compatibility. Built from `ServeConfig` so an operator can tune the
    // caps via `[serve] ingest_max_source_bytes` /
    // `ingest_max_sources_per_minute` without touching code.
    mcp_server = mcp_server.with_ingest_limits(
        serve_cfg.ingest_max_source_bytes,
        crate::observability::IngestRateLimiter::new(serve_cfg.ingest_max_sources_per_minute),
    );
    tracing::info!(
        max_source_bytes = serve_cfg.ingest_max_source_bytes,
        max_sources_per_minute = serve_cfg.ingest_max_sources_per_minute,
        "ingest limits attached",
    );
    // Per-tool-call timeout (default 300 s, configurable via
    // `[serve] mcp_tool_call_timeout_secs`). Found live 2026-07-19: the
    // previous hardcoded 30 s was too short for `brain_extract` against
    // reasoning models. `0` disables the timeout entirely.
    mcp_server = mcp_server.with_tool_call_timeout(std::time::Duration::from_secs(
        serve_cfg.mcp_tool_call_timeout_secs,
    ));
    tracing::info!(
        tool_call_timeout_secs = serve_cfg.mcp_tool_call_timeout_secs,
        "MCP tool-call timeout attached",
    );
    // Activate the auth gate on the serve hot path (Task B3 / F1 fix). Local
    // stdio/loopback runs as the fully-trusted owner (bootstrap principal), so
    // the owner is unaffected; the point is that the gate is *on*, so a
    // restricted principal (a future worker identity) is enforced, not bypassed.
    mcp_server = mcp_server.with_auth_policy(
        crate::mcp::auth::AuthPolicy::default(),
        crate::mcp::owner_principal(),
    );

    // Extraction max_tokens budget (independent of whether the provider
    // itself is enabled — harmless to set even when `brain_extract` is
    // disabled). See `ProviderSection::extraction_max_tokens` doc for why
    // this needs to be configurable rather than a hardcoded constant.
    mcp_server = mcp_server.with_extraction_max_tokens(provider_cfg.extraction_max_tokens);

    // v2: the stdio transport has no token, but the space rules (outbound,
    // page_write, space → wiki) still come from the access file. HTTP
    // replaces this per request with the live registry's map; stdio reads
    // the file once at start, so a change made in the Console reaches
    // stdio after a restart.
    if let Some(path) = serve_cfg.resolve_mcp_access_file() {
        // Fail closed like HTTP: with the file unreadable, stdio would fall
        // back to the default rules (outbound allowed everywhere).
        let registry = crate::access::AccessRegistry::load(&path).map_err(|e| {
            anyhow::anyhow!("access file {} could not be loaded: {e}", path.display())
        })?;
        mcp_server = mcp_server.with_space_map(registry.space_map().clone());
    }

    // Optional AI provider wiring for `brain_extract` / `brain_propose`
    // (Task D1, never previously wired into the `serve` entry point — the
    // two tools returned "AI provider not configured" on every deployment
    // regardless of config until this). Disabled unless the operator opts in
    // via `[provider] enabled = true`; a misconfiguration degrades to "no
    // provider" with a warning rather than failing the whole server, the
    // same pattern used above for a `SemanticStore::open` failure.
    match build_ai_provider(&provider_cfg, &state_dir) {
        Ok(Some(provider)) => {
            mcp_server = mcp_server.with_ai_provider(provider);
            tracing::info!(
                timeout_secs = provider_cfg.timeout_secs,
                "AI provider wired: brain_extract/brain_propose enabled"
            );
        }
        Ok(None) => {
            tracing::debug!("[provider] not enabled; brain_extract/brain_propose remain disabled");
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "[provider] misconfigured or adapter unavailable; brain_extract/brain_propose remain disabled"
            );
        }
    }

    // 5. Heartbeat task
    if serve_cfg.heartbeat_secs > 0 {
        let interval_secs = serve_cfg.heartbeat_secs;
        let cancel_hb = cancel.clone();
        tokio::spawn(async move {
            let mut interval =
                tokio::time::interval(std::time::Duration::from_secs(interval_secs as u64));
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        tracing::debug!("heartbeat");
                    }
                    _ = cancel_hb.cancelled() => {
                        break;
                    }
                }
            }
        });
    }

    // 6. Start watcher (if enabled)
    // Push channel: watcher sends (wiki_name, message) to ACP sessions.
    // The original sender is dropped after spawning the watcher; only the watcher clone remains.
    let (push_tx, push_rx) = tokio::sync::mpsc::channel::<(String, String)>(64);

    let watch_handle = if watch {
        let watch_manager = manager.clone();
        let cancel_watch = cancel.clone();
        let debounce = {
            let engine = manager.state.read();
            engine.config.watch.debounce_ms
        };
        let push_tx_watch = push_tx;
        let web_refresh_tx_watch = web_refresh_tx.clone();
        Some(tokio::spawn(async move {
            let max_retries: u32 = 5;
            let mut backoff = Duration::from_secs(1);
            let max_backoff = Duration::from_secs(30);
            let hung_timeout = Duration::from_secs(300);
            for attempt in 1..=max_retries {
                let result = tokio::time::timeout(
                    hung_timeout,
                    crate::watch::run_watcher(
                        watch_manager.clone(),
                        debounce,
                        cancel_watch.clone(),
                        push_tx_watch.clone(),
                        web_refresh_tx_watch.clone(),
                    ),
                )
                .await;
                match result {
                    Ok(Ok(())) => {
                        tracing::info!("watcher exited cleanly, restarting");
                    }
                    Ok(Err(e)) => {
                        tracing::error!(error = %e, attempt, "watcher error, restarting");
                    }
                    Err(_) => {
                        tracing::error!(attempt, "watcher hung (timeout), restarting");
                    }
                }
                if cancel_watch.is_cancelled() {
                    break;
                }
                if attempt < max_retries {
                    tracing::info!(
                        attempt,
                        backoff_secs = backoff.as_secs(),
                        "restarting watcher"
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(max_backoff);
                } else {
                    tracing::error!("watcher exhausted {max_retries} retries, giving up");
                }
            }
        }))
    } else {
        drop(push_tx);
        None
    };

    let web_handle = if let (Some(web_cfg), Some(rx)) = (web, web_refresh_rx) {
        let target = selected_web_target(&manager, web_cfg.wiki.as_deref())?;
        prepare_web_target(&target)?;
        tracing::info!(
            wiki = %target.wiki_name,
            bind = %web_cfg.bind,
            port = web_cfg.port,
            "starting managed Hugo web UI",
        );
        let child = crate::web::spawn_hugo_server(
            &target.repo_root,
            &web_cfg.bind,
            web_cfg.port,
            web_cfg.drafts,
        )?;
        let cancel_web = cancel.clone();
        Some(tokio::spawn(async move {
            run_web_supervisor(target, web_cfg, child, rx, cancel_web).await;
        }))
    } else {
        None
    };

    // 7. Start transports
    // Phase 3.1: capture the AI provider handle BEFORE mcp_server is moved
    // into serve_http (which takes it by value). The single Arc instance is
    // shared between MCP and Console so there's one adapter construction,
    // one compliance log, one kill switch.
    let console_provider = mcp_server.ai_provider().cloned();
    if acp {
        let acp_manager = manager.clone();
        let cancel_acp = cancel.clone();
        let acp_sessions: crate::acp::Sessions = Arc::new(Mutex::new(HashMap::new()));
        let acp_serve_cfg = serve_cfg.clone();

        let acp_handle = tokio::spawn(async move {
            tokio::select! {
                result = crate::acp::serve_acp(acp_manager, acp_serve_cfg, acp_sessions, push_rx) => {
                    if let Err(e) = result {
                        tracing::error!(transport = "acp", error = %e, "ACP transport error");
                    }
                }
                _ = cancel_acp.cancelled() => {
                    tracing::info!("ACP: shutdown signal received");
                }
            }
        });

        if http_enabled {
            serve_http(
                mcp_server,
                resolved_port,
                &serve_cfg,
                cancel,
                manager.clone(),
                console_provider,
            )
            .await?;
        } else {
            serve_stdio(mcp_server, shutdown_rx).await?;
        }

        acp_handle.abort();
        let _ = acp_handle.await;
    } else if http_enabled {
        serve_http(
            mcp_server,
            resolved_port,
            &serve_cfg,
            cancel,
            manager.clone(),
            console_provider,
        )
        .await?;
    } else {
        serve_stdio(mcp_server, shutdown_rx).await?;
    }

    if let Some(handle) = watch_handle {
        handle.abort();
        let _ = handle.await;
    }
    if let Some(handle) = web_handle {
        handle.abort();
        let _ = handle.await;
    }

    tracing::info!("server stopped");
    Ok(())
}

// ── Liveness + readiness endpoints ───────────────────────────────────────────
//
// Two distinct probes (Phase F1.3), per the kubelet/SIGTERM convention:
//
//   * `/health` — LIVENESS. "Is the process up + the event loop responsive?"
//     Returns 200 as long as the server is running and can take its engine
//     state read lock. Cheap — does NOT touch the DB or check migrations. A
//     load balancer uses this to decide whether to restart the container.
//
//   * `/ready`  — READINESS. "Are deps checked; is it safe to route traffic?"
//     Returns 200 only when `ReadinessCheck::is_ready()` is true — i.e. the
//     semantic store is reachable, its on-disk schema version matches
//     `CURRENT_DISK_SCHEMA_VERSION`, and the engine's spaces all have open
//     searchers. Expensive (probes the store). A load balancer uses this to
//     decide whether to add the pod to the endpoints; on 503 it keeps the pod
//     alive but stops routing.
//
// The split matters: a slow DB probe must NOT trip a liveness restart. Only
// `/health` (cheap) feeds the restart decision; `/ready` (expensive) feeds
// the routing decision.

#[derive(Serialize)]
struct HealthResponse {
    uptime_secs: u64,
    wikis: Vec<WikiHealth>,
}

#[derive(Serialize)]
struct WikiHealth {
    name: String,
    index_open: bool,
    index_doc_count: u64,
}

static START_TIME: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// Liveness probe. Always 200 while the server is up; the body is informational
/// (uptime + per-wiki index state). See the module-level note above for the
/// liveness/readiness split.
async fn health_handler(State(state): State<AppState>) -> Json<HealthResponse> {
    let start = *START_TIME.get_or_init(std::time::Instant::now);
    let engine = state.engine.state.read();
    let mut wikis = Vec::new();
    for (name, space) in &engine.spaces {
        let searcher = space.index_manager.searcher().ok();
        let index_open = searcher.is_some();
        let index_doc_count = searcher.map(|s| s.num_docs()).unwrap_or(0);
        wikis.push(WikiHealth {
            name: name.clone(),
            index_open,
            index_doc_count,
        });
    }
    Json(HealthResponse {
        uptime_secs: start.elapsed().as_secs(),
        wikis,
    })
}

/// Serialized view of a [`ReadinessCheck`] for the `/ready` response body. The
/// field names are the load-bearing contract — operators and runbooks grep for
/// `db_reachable` / `migrations_applied` / `index_open`.
#[derive(Serialize)]
struct ReadyResponse {
    status: &'static str,
    checks: ReadyChecks,
}

#[derive(Serialize)]
struct ReadyChecks {
    db_reachable: bool,
    migrations_applied: bool,
    index_open: bool,
}

impl ReadyChecks {
    fn from_check(check: &ReadinessCheck) -> Self {
        Self {
            db_reachable: check.db_reachable,
            migrations_applied: check.migrations_applied,
            index_open: check.index_open,
        }
    }
}

/// Readiness probe. Builds a `ReadinessCheck` from live engine + store state
/// (the real gate, not a contract), returns 200 + `{"status":"ready",...}`
/// when `is_ready()`, or 503 + `{"status":"not_ready",...}` otherwise. See
/// the module-level note for the liveness/readiness split.
async fn ready_handler(State(state): State<AppState>) -> axum::response::Response {
    let check = ReadinessCheck::from_runtime(&state.engine, state.store.as_ref());
    let checks = ReadyChecks::from_check(&check);
    let status_code = if check.is_ready() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status_code,
        Json(ReadyResponse {
            status: if check.is_ready() {
                "ready"
            } else {
                "not_ready"
            },
            checks,
        }),
    )
        .into_response()
}

// ── Prometheus metrics endpoint (Task F2.2) ──────────────────────────────────
//
// `GET /metrics` returns the standard Prometheus text exposition
// (`text/plain; version=0.0.4`). NOT behind auth — standard ops convention:
// Prometheus scrapers don't authenticate at this layer, the loopback bind
// default (Phase B) protects it on a dev box, and production puts the route
// behind a reverse proxy with auth at the proxy layer.
//
// On each scrape we also refresh the gauges that depend on live store state
// (`projection_lag_seconds`, `job_queue_depth{state=...}`). Cheap enough for
// the default 15-60s scrape interval — it's a few mutex reads + one SQLite
// query for `ledger_head`. Counter increments live in the API handlers; this
// handler only updates the slow-moving gauges.

/// `projection_lag_seconds` is the delta between the ledger's `event_seq` head
/// and the projection file's recorded `ledger_head` — i.e. how far the
/// materialized view falls behind the source of truth. With no async
/// projection worker wired in Phase F, both numbers come from the same write
/// path and the lag is ~0; the gauge exists so a future async projector can
/// surface drift without adding a new metric.
fn refresh_store_gauges(state: &AppState) {
    let Some(store) = state.store.as_ref() else {
        // No semantic store attached (brain_* tools disabled). The gauges stay
        // at their last value (or unset); /metrics still returns 200.
        return;
    };

    let ledger_head = store.ledger_head().unwrap_or(0);
    let projection_head = store.projection_state().map(|p| p.ledger_head).unwrap_or(0);
    // `projection_lag_seconds` is a logical (event-seq) delta, not wall-clock
    // seconds — but Prometheus convention names lag-of-anything-in-seconds even
    // when the unit is "events behind", because that's what alerts + dashboards
    // treat it as (a backlog that grows over time). Documented here so the name
    // isn't misleading.
    let lag = ledger_head.saturating_sub(projection_head) as f64;
    metrics::gauge!("projection_lag_seconds").set(lag);

    if let Ok(summary) = store.job_summary() {
        metrics::gauge!("job_queue_depth", "state" => "active").set(summary.active as f64);
        metrics::gauge!("job_queue_depth", "state" => "queued").set(summary.queued as f64);
        metrics::gauge!("job_queue_depth", "state" => "failed").set(summary.failed as f64);
    }
}

/// `/metrics` handler. Returns the Prometheus text exposition. Always 200 —
/// a missing recorder (failed `init_recorder()`) yields an empty body, which
/// is a valid (if unhelpful) Prometheus payload. Refreshes the store-derived
/// gauges on each scrape so they reflect the current ledger/projection state.
async fn metrics_handler(State(state): State<AppState>) -> impl IntoResponse {
    refresh_store_gauges(&state);
    let body = crate::observability::render_prometheus();
    (
        StatusCode::OK,
        [
            (
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("text/plain; version=0.0.4"),
            ),
            (
                axum::http::header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static("no-cache"),
            ),
        ],
        body,
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::config::ServeConfig;

    use super::mcp_session_config;

    #[test]
    fn mcp_session_config_uses_long_default_keep_alive() {
        let cfg = ServeConfig::default();
        let session = mcp_session_config(&cfg);

        assert_eq!(session.keep_alive, Some(Duration::from_secs(21_600)));
        assert_eq!(session.init_timeout, Some(Duration::from_secs(60)));
        assert_eq!(session.completed_cache_ttl, Duration::from_secs(60));
        assert!(!cfg.mcp_stateful_mode);
        assert!(cfg.mcp_json_response);
    }

    #[test]
    fn mcp_session_config_zero_disables_optional_timeouts() {
        let cfg = ServeConfig {
            mcp_session_keep_alive_secs: 0,
            mcp_init_timeout_secs: 0,
            mcp_completed_cache_ttl_secs: 5,
            ..Default::default()
        };
        let session = mcp_session_config(&cfg);

        assert_eq!(session.keep_alive, None);
        assert_eq!(session.init_timeout, None);
        assert_eq!(session.completed_cache_ttl, Duration::from_secs(5));
    }
}
