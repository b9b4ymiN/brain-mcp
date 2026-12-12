//! v2 P0.6: Cloudflare Access JWT verification for `/mcp`.
//!
//! When brain-mcp sits behind a Cloudflare Access application (including
//! Access "Managed OAuth" for remote MCP connectors such as claude.ai),
//! Cloudflare forwards every authenticated request with a signed JWT in the
//! `Cf-Access-Jwt-Assertion` header. This module verifies that JWT the way
//! Cloudflare documents it:
//!
//! - signature: RS256 against the team's public keys at
//!   `https://<team>.cloudflareaccess.com/cdn-cgi/access/certs` (cached,
//!   refetched when an unknown `kid` shows up, at most every 30 s);
//! - `aud` contains one of the configured Application Audience (AUD) tags;
//! - `iss` equals the team domain;
//! - `exp` / `nbf` within 60 s of now.
//!
//! The verified identity (`email` for people, `common_name` for service
//! tokens) is then mapped to a `[[tokens]]` registry entry through its
//! `access_identities` list, so a Cloudflare-authenticated caller gets
//! exactly that entry's scopes and spaces. Nothing here trusts the header
//! without a valid signature, so a request that reaches the origin without
//! Cloudflare cannot forge it.
//!
//! Config (`access.toml`):
//!
//! ```toml
//! [cloudflare_access]
//! team_domain = "https://yourteam.cloudflareaccess.com"
//! aud = ["<application AUD tag>"]
//! ```

use std::collections::HashMap;
use std::sync::RwLock;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Request header Cloudflare Access puts the JWT in.
pub const CF_ACCESS_HEADER: &str = "cf-access-jwt-assertion";

/// Allowed clock skew for `exp` / `nbf`, seconds.
pub const CLOCK_SKEW_SECS: i64 = 60;

/// How long fetched keys are trusted before a routine refetch.
const KEYS_TTL: Duration = Duration::from_secs(3600);

/// Minimum gap between two key fetches (unknown-`kid` refetches included),
/// so a stream of bad tokens cannot turn into a stream of fetches.
const MIN_REFETCH: Duration = Duration::from_secs(30);

/// `[cloudflare_access]` in the access registry file.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CfAccessConfig {
    /// `https://<team>.cloudflareaccess.com` (also the expected `iss`).
    pub team_domain: String,
    /// Application Audience (AUD) tags accepted.
    pub aud: Vec<String>,
    /// Override for the keys URL (default `<team_domain>/cdn-cgi/access/certs`).
    #[serde(default)]
    pub certs_url: Option<String>,
}

impl CfAccessConfig {
    /// Validate and normalise (no trailing `/`).
    pub fn validated(mut self) -> Result<Self, String> {
        self.team_domain = self.team_domain.trim().trim_end_matches('/').to_owned();
        if !self.team_domain.starts_with("https://") || self.team_domain.len() <= "https://".len() {
            return Err(format!(
                "cloudflare_access.team_domain must be an https URL, got '{}'",
                self.team_domain
            ));
        }
        self.aud = self
            .aud
            .into_iter()
            .map(|a| a.trim().to_owned())
            .filter(|a| !a.is_empty())
            .collect();
        if self.aud.is_empty() {
            return Err("cloudflare_access.aud must list at least one AUD tag".to_owned());
        }
        if let Some(url) = &self.certs_url
            && !url.starts_with("https://")
        {
            return Err("cloudflare_access.certs_url must be an https URL".to_owned());
        }
        Ok(self)
    }

    fn certs_url(&self) -> String {
        self.certs_url
            .clone()
            .unwrap_or_else(|| format!("{}/cdn-cgi/access/certs", self.team_domain))
    }
}

/// Who a verified token says the caller is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CfIdentity {
    /// `email` claim (people).
    pub email: Option<String>,
    /// `common_name` claim (service tokens: the Client ID).
    pub common_name: Option<String>,
    /// `sub` claim.
    pub sub: Option<String>,
}

impl CfIdentity {
    /// Identity strings to match against `access_identities`, most specific
    /// first.
    pub fn candidates(&self) -> Vec<&str> {
        let mut out = Vec::new();
        if let Some(e) = self.email.as_deref().filter(|s| !s.is_empty()) {
            out.push(e);
        }
        if let Some(c) = self.common_name.as_deref().filter(|s| !s.is_empty()) {
            out.push(c);
        }
        out
    }
}

/// RSA public key (big-endian modulus and exponent).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RsaKey {
    pub n: Vec<u8>,
    pub e: Vec<u8>,
}

/// Parse a JWKS document (`{"keys":[{kid,kty,n,e,...}]}`), keeping RSA keys.
pub fn parse_jwks(raw: &[u8]) -> Result<HashMap<String, RsaKey>, String> {
    let doc: Value = serde_json::from_slice(raw).map_err(|e| format!("bad JWKS JSON: {e}"))?;
    let keys = doc
        .get("keys")
        .and_then(Value::as_array)
        .ok_or("JWKS has no keys array")?;
    let mut out = HashMap::new();
    for key in keys {
        if key.get("kty").and_then(Value::as_str) != Some("RSA") {
            continue;
        }
        if let Some(alg) = key.get("alg").and_then(Value::as_str)
            && alg != "RS256"
        {
            continue;
        }
        let (Some(kid), Some(n), Some(e)) = (
            key.get("kid").and_then(Value::as_str),
            key.get("n").and_then(Value::as_str),
            key.get("e").and_then(Value::as_str),
        ) else {
            continue;
        };
        let n = URL_SAFE_NO_PAD
            .decode(n.trim_end_matches('='))
            .map_err(|e| format!("bad JWKS modulus: {e}"))?;
        let e = URL_SAFE_NO_PAD
            .decode(e.trim_end_matches('='))
            .map_err(|e| format!("bad JWKS exponent: {e}"))?;
        out.insert(kid.to_owned(), RsaKey { n, e });
    }
    Ok(out)
}

fn b64_json(part: &str) -> Result<Value, String> {
    let bytes = URL_SAFE_NO_PAD
        .decode(part)
        .map_err(|_| "token is not valid base64url".to_owned())?;
    serde_json::from_slice(&bytes).map_err(|_| "token part is not JSON".to_owned())
}

/// The `kid` in a token's header (no verification).
pub fn token_kid(token: &str) -> Result<String, String> {
    let header = token.split('.').next().ok_or("malformed token")?;
    b64_json(header)?
        .get("kid")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "token header has no kid".to_owned())
}

fn claim_i64(claims: &Value, name: &str) -> Option<i64> {
    claims.get(name).and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_f64().map(|f| f as i64))
            .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
    })
}

/// Verify a token against known keys. Pure: no I/O, `now` in Unix seconds.
pub fn verify_with_keys(
    token: &str,
    keys: &HashMap<String, RsaKey>,
    issuer: &str,
    audiences: &[String],
    now: i64,
) -> Result<CfIdentity, String> {
    let mut parts = token.split('.');
    let (Some(h), Some(p), Some(s), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err("malformed token".to_owned());
    };
    let header = b64_json(h)?;
    if header.get("alg").and_then(Value::as_str) != Some("RS256") {
        return Err("token alg must be RS256".to_owned());
    }
    let kid = header
        .get("kid")
        .and_then(Value::as_str)
        .ok_or("token header has no kid")?;
    let key = keys.get(kid).ok_or("token signed with an unknown key")?;
    let signature = URL_SAFE_NO_PAD
        .decode(s)
        .map_err(|_| "bad token signature encoding".to_owned())?;
    let signed = &token[..h.len() + 1 + p.len()];
    ring::signature::RsaPublicKeyComponents {
        n: &key.n,
        e: &key.e,
    }
    .verify(
        &ring::signature::RSA_PKCS1_2048_8192_SHA256,
        signed.as_bytes(),
        &signature,
    )
    .map_err(|_| "bad token signature".to_owned())?;

    let claims = b64_json(p)?;
    let aud_ok = match claims.get("aud") {
        Some(Value::String(a)) => audiences.iter().any(|x| x == a),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .any(|a| audiences.iter().any(|x| x == a)),
        _ => false,
    };
    if !aud_ok {
        return Err("token audience does not match".to_owned());
    }
    if claims.get("iss").and_then(Value::as_str) != Some(issuer) {
        return Err("token issuer does not match".to_owned());
    }
    let exp = claim_i64(&claims, "exp").ok_or("token has no exp")?;
    if now > exp + CLOCK_SKEW_SECS {
        return Err("token expired".to_owned());
    }
    if let Some(nbf) = claim_i64(&claims, "nbf")
        && now + CLOCK_SKEW_SECS < nbf
    {
        return Err("token not yet valid".to_owned());
    }
    let text = |name: &str| {
        claims
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|s| !s.is_empty())
    };
    let identity = CfIdentity {
        email: text("email"),
        common_name: text("common_name"),
        sub: text("sub"),
    };
    if identity.candidates().is_empty() {
        return Err("token has neither email nor common_name".to_owned());
    }
    Ok(identity)
}

struct KeyCache {
    keys: HashMap<String, RsaKey>,
    fetched_at: Option<Instant>,
    last_attempt: Option<Instant>,
}

/// Verifier with a cached key set.
pub struct CfAccessVerifier {
    config: CfAccessConfig,
    cache: RwLock<KeyCache>,
    /// `false` for verifiers built with fixed keys (tests, offline).
    fetch: bool,
    http: reqwest::Client,
}

impl std::fmt::Debug for CfAccessVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CfAccessVerifier")
            .field("team_domain", &self.config.team_domain)
            .field("aud_count", &self.config.aud.len())
            .finish()
    }
}

impl CfAccessVerifier {
    /// Verifier that fetches the team's keys over HTTPS.
    pub fn new(config: CfAccessConfig) -> Result<Self, String> {
        let config = config.validated()?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| format!("http client: {e}"))?;
        Ok(Self {
            config,
            cache: RwLock::new(KeyCache {
                keys: HashMap::new(),
                fetched_at: None,
                last_attempt: None,
            }),
            fetch: true,
            http,
        })
    }

    /// Verifier with a fixed key set (JWKS JSON); never fetches.
    pub fn with_jwks(config: CfAccessConfig, jwks: &[u8]) -> Result<Self, String> {
        let mut v = Self::new(config)?;
        v.fetch = false;
        let keys = parse_jwks(jwks)?;
        {
            let mut cache = v.cache.write().map_err(|_| "key cache poisoned")?;
            cache.keys = keys;
            cache.fetched_at = Some(Instant::now());
        }
        Ok(v)
    }

    /// The validated config.
    pub fn config(&self) -> &CfAccessConfig {
        &self.config
    }

    fn keys_snapshot(&self) -> (HashMap<String, RsaKey>, bool, bool) {
        let cache = self.cache.read().unwrap_or_else(|p| p.into_inner());
        let fresh = cache.fetched_at.is_some_and(|t| t.elapsed() < KEYS_TTL);
        let may_fetch = self.fetch
            && cache
                .last_attempt
                .is_none_or(|t| t.elapsed() >= MIN_REFETCH);
        (cache.keys.clone(), fresh, may_fetch)
    }

    async fn refresh(&self) -> Result<(), String> {
        {
            let mut cache = self.cache.write().unwrap_or_else(|p| p.into_inner());
            cache.last_attempt = Some(Instant::now());
        }
        let url = self.config.certs_url();
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("fetch Cloudflare Access keys: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!(
                "fetch Cloudflare Access keys: HTTP {}",
                resp.status()
            ));
        }
        let body = resp
            .bytes()
            .await
            .map_err(|e| format!("read Cloudflare Access keys: {e}"))?;
        let keys = parse_jwks(&body)?;
        if keys.is_empty() {
            return Err("Cloudflare Access key set is empty".to_owned());
        }
        let mut cache = self.cache.write().unwrap_or_else(|p| p.into_inner());
        cache.keys = keys;
        cache.fetched_at = Some(Instant::now());
        Ok(())
    }

    /// Verify a `Cf-Access-Jwt-Assertion` value.
    pub async fn verify(&self, token: &str) -> Result<CfIdentity, String> {
        let now = chrono::Utc::now().timestamp();
        let kid = token_kid(token)?;
        let (keys, fresh, may_fetch) = self.keys_snapshot();
        let keys = if (!fresh || !keys.contains_key(&kid)) && may_fetch {
            match self.refresh().await {
                Ok(()) => self.keys_snapshot().0,
                Err(e) => {
                    tracing::warn!(error = %e, "cf access: key refresh failed");
                    keys
                }
            }
        } else {
            keys
        };
        verify_with_keys(
            token,
            &keys,
            &self.config.team_domain,
            &self.config.aud,
            now,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_validation() {
        let ok = CfAccessConfig {
            team_domain: "https://team.cloudflareaccess.com/".into(),
            aud: vec![" abc ".into()],
            certs_url: None,
        }
        .validated()
        .unwrap();
        assert_eq!(ok.team_domain, "https://team.cloudflareaccess.com");
        assert_eq!(ok.aud, vec!["abc"]);
        assert_eq!(
            ok.certs_url(),
            "https://team.cloudflareaccess.com/cdn-cgi/access/certs"
        );
        assert!(
            CfAccessConfig {
                team_domain: "http://team".into(),
                aud: vec!["a".into()],
                certs_url: None
            }
            .validated()
            .is_err()
        );
        assert!(
            CfAccessConfig {
                team_domain: "https://team".into(),
                aud: vec![],
                certs_url: None
            }
            .validated()
            .is_err()
        );
    }

    #[test]
    fn malformed_tokens_are_rejected() {
        let keys = HashMap::new();
        for t in ["", "a.b", "a.b.c.d", "!!.@@.##"] {
            assert!(verify_with_keys(t, &keys, "https://x", &["a".into()], 0).is_err());
        }
        // alg none is refused before any key lookup.
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","kid":"k"}"#);
        let body = URL_SAFE_NO_PAD.encode(br#"{"aud":"a"}"#);
        let err = verify_with_keys(
            &format!("{header}.{body}."),
            &keys,
            "https://x",
            &["a".into()],
            0,
        )
        .unwrap_err();
        assert!(err.contains("RS256"), "{err}");
    }
}
