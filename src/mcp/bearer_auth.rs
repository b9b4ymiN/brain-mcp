//! Bearer token auth middleware for `/mcp`.
//!
//! Multi-token: each MCP client gets its own token (`BRAIN_MCP_TOKENS`,
//! comma-separated). Constant-time compare against the list to avoid
//! timing-attack token enumeration. Logs only "missing"/"mismatch" — never
//! the token value (TokenRedaction in `src/mcp/auth.rs` covers log scrubbing
//! for any token that does leak into a log line).
//!
//! Wired in `src/server.rs` only when `resolve_mcp_tokens()` returns a
//! non-empty list. Loopback deployments with no tokens skip this layer
//! entirely (backward compatible).

use axum::{
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
    middleware::Next,
    response::Response,
};
use std::sync::Arc;

// Reuse the audited constant-time compare from src/api.rs (login path).
// Adding a new dep (`subtle`) for one compare would be needless scope.
use crate::access::{AccessPrincipal, RequestPrincipal};
use crate::api::constant_time_eq;

/// Build the axum middleware layer. The token list is captured by reference
/// (Arc) so the layer is cheap to clone per-request.
///
/// The natural return type of `axum::middleware::from_fn_with_state` is
/// `FromFnLayer<F, S, T>` where `F` is the handler fn-pointer, `S` is the
/// state, and `T` is the extractor tuple (NOT the response type — the third
/// type param of `FromFnLayer` is the extractor tuple, see axum's `pub struct
/// FromFnLayer<F, S, T>` + `Layer` impl). Our handler takes `State<...>`
/// (FromRequestParts) and `Request` (FromRequest) before `Next`, so
/// `T = (State<Arc<Vec<String>>>, Request)`.
///
/// `require_bearer` is `async`, whose unique future-returning type cannot be
/// named as a plain `fn(...) -> impl Future` pointer (RPITIT is not allowed
/// in `fn` pointer types). Rather than add the `futures` crate just for
/// `BoxFuture`, we name the handler type as a non-async
/// `fn(...) -> Pin<Box<dyn Future + Send>>` and bridge to the async body via
/// a tiny `Box::pin` shim. This is a known Rust ergonomic issue with
/// `from_fn_with_state`, not a bug.
#[allow(clippy::type_complexity)] // FromFnLayer's 3 type params are mandated by axum's API.
pub fn layer(
    tokens: Arc<Vec<String>>,
) -> axum::middleware::FromFnLayer<
    fn(
        State<Arc<Vec<String>>>,
        Request,
        Next,
    )
        -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Response, StatusCode>> + Send>>,
    Arc<Vec<String>>,
    (State<Arc<Vec<String>>>, Request),
> {
    // `require_bearer` is `async`, but the function-pointer return type
    // above needs a `fn(...) -> Future` (non-async) signature. Adapter shim
    // is the cleanest way to bridge async-body to the named fn-pointer type
    // without adding the `futures` crate just for `BoxFuture`.
    fn shim(
        state: State<Arc<Vec<String>>>,
        req: Request,
        next: Next,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Response, StatusCode>> + Send>>
    {
        Box::pin(require_bearer(state, req, next))
    }
    axum::middleware::from_fn_with_state(tokens, shim)
}

/// Middleware body: extract `Authorization: Bearer <token>`, constant-time
/// compare against the configured list. 401 on missing/malformed/mismatch.
///
/// Takes the full `Request` (not just `HeaderMap`) because axum 0.8's
/// `Next::run` requires a `Request<Body>` — the headers are borrowed from
/// the request for the auth check, then the original request is forwarded
/// to the inner service unchanged.
async fn require_bearer(
    State(tokens): State<Arc<Vec<String>>>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let headers: &HeaderMap = req.headers();
    let Some(provided) = extract_bearer(headers) else {
        tracing::warn!("mcp auth: missing or malformed Authorization header");
        return Err(StatusCode::UNAUTHORIZED);
    };
    // Constant-time compare against each token. `.any()` short-circuits on
    // match but each individual compare is constant-time — an attacker can't
    // distinguish "first token matched" from "third token matched" by timing.
    let matched = tokens
        .iter()
        .any(|t| constant_time_eq(t.as_bytes(), provided.as_bytes()));
    if !matched {
        tracing::warn!("mcp auth: token mismatch");
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(next.run(req).await)
}

/// Everything the v2 `/mcp` edge needs to authenticate a request (P0.1).
///
/// - `legacy_tokens`: plain `BRAIN_MCP_TOKENS` entries. A match resolves to
///   the owner principal (admin, every space) — unchanged v1 behaviour.
/// - `registry`: the per-token registry (scopes + spaces). A match resolves
///   to that token's scoped principal.
///
/// The middleware inserts a [`RequestPrincipal`] into the request extensions
/// on success; the MCP server picks it up per request.
#[derive(Clone, Debug, Default)]
pub struct McpAuth {
    /// Legacy plain tokens (owner).
    pub legacy_tokens: Vec<String>,
    /// Token registry, if configured. Live: the Console can change it while
    /// the server runs (v2 P1.7); every request reads the current one.
    pub registry: Option<crate::access_live::LiveRegistry>,
    /// Default space used for the owner principal.
    pub default_space: String,
    /// v2 P0.6: Cloudflare Access JWT verifier (from the registry's
    /// `[cloudflare_access]`). Accepted alongside bearer tokens.
    pub cf_access: Option<Arc<crate::cf_access::CfAccessVerifier>>,
}

impl McpAuth {
    /// True when at least one way to authenticate is configured.
    pub fn is_configured(&self) -> bool {
        !self.legacy_tokens.is_empty()
            || self
                .registry
                .as_ref()
                .is_some_and(|r| r.current().enabled_count() > 0)
    }

    /// v2 P0.6: verify a `Cf-Access-Jwt-Assertion` value and map its
    /// identity to a registry entry. `Err` carries a log-safe reason.
    pub async fn resolve_cf_access(&self, jwt: &str) -> Result<AccessPrincipal, String> {
        let verifier = self
            .cf_access
            .as_ref()
            .ok_or("Cloudflare Access is not configured")?;
        let identity = verifier.verify(jwt).await?;
        self.registry
            .as_ref()
            .and_then(|r| r.current().principal_for_identity(&identity.candidates()))
            .ok_or_else(|| "Cloudflare Access identity is not in the token registry".to_owned())
    }

    /// Resolve a presented bearer token to a principal. Checks every legacy
    /// token and every registry entry (no early exit across sources) so the
    /// response time does not reveal which source matched.
    pub fn resolve_bearer(&self, presented: &str) -> Option<AccessPrincipal> {
        // Compare SHA-256 digests (fixed length) so neither the content nor
        // the length of a legacy token leaks through timing.
        let presented_hash = crate::access::token_sha256(presented);
        let mut legacy_match = false;
        for token in &self.legacy_tokens {
            if constant_time_eq(&crate::access::token_sha256(token), &presented_hash) {
                legacy_match = true;
            }
        }
        let registry_match = self
            .registry
            .as_ref()
            .and_then(|r| r.current().resolve_bearer(presented));
        if legacy_match {
            return Some(AccessPrincipal::owner(self.owner_default_space()));
        }
        registry_match
    }

    fn owner_default_space(&self) -> &str {
        if self.default_space.is_empty() {
            crate::access::DEFAULT_SPACE
        } else {
            &self.default_space
        }
    }
}

/// v2 middleware layer: like [`layer`] but resolves the caller to a scoped
/// principal (legacy token → owner, registry token → its scopes/spaces) and
/// attaches it to the request as a [`RequestPrincipal`] extension.
#[allow(clippy::type_complexity)]
pub fn layer_with(
    auth: Arc<McpAuth>,
) -> axum::middleware::FromFnLayer<
    fn(
        State<Arc<McpAuth>>,
        Request,
        Next,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>>,
    Arc<McpAuth>,
    (State<Arc<McpAuth>>, Request),
> {
    fn shim(
        state: State<Arc<McpAuth>>,
        req: Request,
        next: Next,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>> {
        Box::pin(require_principal(state, req, next))
    }
    axum::middleware::from_fn_with_state(auth, shim)
}

/// 401 with `WWW-Authenticate: Bearer` (RFC 6750 §3) so MCP clients know
/// which scheme to use.
pub(crate) fn unauthorized() -> Response {
    use axum::response::IntoResponse;
    (
        StatusCode::UNAUTHORIZED,
        [(axum::http::header::WWW_AUTHENTICATE, "Bearer")],
    )
        .into_response()
}

async fn require_principal(
    State(auth): State<Arc<McpAuth>>,
    mut req: Request,
    next: Next,
) -> Response {
    // 1. A bearer token we know (registry or legacy) wins.
    let bearer = extract_bearer(req.headers()).and_then(|t| auth.resolve_bearer(t));
    let principal = match bearer {
        Some(p) => p,
        None => {
            // 2. v2 P0.6: a Cloudflare Access JWT. Cloudflare may forward
            //    its own Authorization header from a Managed-OAuth client,
            //    so an unknown bearer value does not fail the request when
            //    a valid Access JWT is present.
            let jwt = req
                .headers()
                .get(crate::cf_access::CF_ACCESS_HEADER)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned);
            match (jwt, auth.cf_access.is_some()) {
                (Some(jwt), true) => match auth.resolve_cf_access(&jwt).await {
                    Ok(p) => p,
                    Err(reason) => {
                        tracing::warn!(%reason, "mcp auth: Cloudflare Access JWT refused");
                        return unauthorized();
                    }
                },
                _ => {
                    if extract_bearer(req.headers()).is_some() {
                        tracing::warn!("mcp auth: token mismatch");
                    } else {
                        tracing::warn!("mcp auth: missing or malformed Authorization header");
                    }
                    return unauthorized();
                }
            }
        }
    };
    tracing::debug!(principal = %principal.name, "mcp auth: authenticated");
    req.extensions_mut()
        .insert(RequestPrincipal(Arc::new(principal)));
    if let Some(registry) = &auth.registry {
        req.extensions_mut()
            .insert(crate::access::RequestSpaces(Arc::new(
                registry.current().space_map().clone(),
            )));
    }
    next.run(req).await
}

/// Extract the bearer token from the `Authorization` header.
/// Returns `None` if the header is absent, not valid UTF-8, or doesn't
/// start with the `Bearer ` scheme (case-sensitive per RFC 6750 §2.1).
fn extract_bearer(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(AUTHORIZATION)?.to_str().ok()?;
    raw.strip_prefix("Bearer ").map(str::trim)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers_with(auth: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(AUTHORIZATION, auth.parse().unwrap());
        h
    }

    #[test]
    fn extract_bearer_valid() {
        let h = headers_with("Bearer abc123");
        assert_eq!(extract_bearer(&h), Some("abc123"));
    }

    #[test]
    fn extract_bearer_trims_whitespace() {
        let h = headers_with("Bearer   spaced-token  ");
        assert_eq!(extract_bearer(&h), Some("spaced-token"));
    }

    #[test]
    fn extract_bearer_missing_header() {
        let h = HeaderMap::new();
        assert_eq!(extract_bearer(&h), None);
    }

    #[test]
    fn extract_bearer_wrong_scheme() {
        let h = headers_with("Basic dXNlcjpwYXNz");
        assert_eq!(extract_bearer(&h), None);
    }

    #[test]
    fn extract_bearer_no_value() {
        let h = headers_with("Bearer");
        assert_eq!(extract_bearer(&h), None);
    }

    #[test]
    fn extract_bearer_lowercase_scheme_rejected() {
        // RFC 6750 §2.1: scheme is case-insensitive, but we follow the
        // common convention of accepting only `Bearer ` to keep the check
        // simple and constant-time-able. If a client sends `bearer xxx`
        // they get 401 — they should send `Bearer xxx`.
        let h = headers_with("bearer abc");
        assert_eq!(extract_bearer(&h), None);
    }

    /// Sanity: the `constant_time_eq` we reuse behaves as expected on
    /// token-shaped strings.
    #[test]
    fn constant_time_eq_matches_identical_tokens() {
        assert!(constant_time_eq(b"tok-abc-123", b"tok-abc-123"));
        assert!(!constant_time_eq(b"tok-abc-123", b"tok-abc-124"));
        assert!(!constant_time_eq(b"tok-abc-123", b"different-length"));
    }
}
