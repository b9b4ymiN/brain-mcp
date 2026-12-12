//! v2 access control: per-token registry with scopes and spaces (design v2
//! P0.1).
//!
//! The registry is a TOML file (path from `[serve] mcp_access_file` or the
//! `BRAIN_MCP_ACCESS_FILE` env var). Each entry names one MCP client, stores
//! only the SHA-256 hash of its bearer token (never the token itself), and
//! lists the scopes and spaces it is granted:
//!
//! ```toml
//! default_space = "personal"
//!
//! [[tokens]]
//! name = "claude-code"
//! sha256 = "<64 hex chars: sha256 of the bearer token>"
//! scopes = ["read", "propose"]
//! spaces = ["personal", "company"]
//! ```
//!
//! `llm-wiki token new --name claude-code --scopes read,propose --spaces
//! personal,company` prints a fresh random token once plus the matching
//! `[[tokens]]` block.
//!
//! Legacy `BRAIN_MCP_TOKENS` (plain comma-separated tokens) keep working and
//! resolve to the owner principal (admin, every space), exactly as before.
//!
//! The registry is the operator-controlled source of truth. A presented token
//! resolves to an [`AccessPrincipal`], which the bearer middleware attaches
//! to the HTTP request; the MCP server reads it per request (see
//! `McpServer::for_request`) so every tool call is gated by the scopes and
//! spaces of whoever is actually calling.

use std::collections::BTreeSet;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::mcp::auth::{AuthPrincipal, Capability};

/// Name of the default space when the registry does not set one. Existing
/// pages and claims are treated as belonging to this space (v2 P0.3).
pub const DEFAULT_SPACE: &str = "personal";

/// Env var that, when set, overrides `[serve] mcp_access_file`.
pub const ACCESS_FILE_ENV: &str = "BRAIN_MCP_ACCESS_FILE";

/// Prefix for store-layer client labels derived from registry token names.
/// `__` is reserved by the semantic store, so registry principals can never
/// collide with the bootstrap owner.
pub const TOKEN_LABEL_PREFIX: &str = "token.";

// ── Scopes ────────────────────────────────────────────────────────────────────

/// A coarse v2 scope as written in the registry. Scopes expand to the
/// finer-grained dispatch [`Capability`] set (see [`Scope::capabilities`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Read pages, claims, profile and status.
    Read,
    /// Propose writes (claims, pages, sources). Never confirms.
    Propose,
    /// Confirm proposals made by someone else.
    Confirm,
    /// v2 P2.5: run `brain_extract` (send this token's own captured chunks
    /// to the AI provider, subject to each space's outbound rule, and
    /// propose the extracted claims). For a GLM worker token.
    Extract,
    /// Full access: every tool, every capability, may confirm own proposals.
    Admin,
}

impl Scope {
    /// Parse a scope name (`read`, `propose`, `confirm`, `admin`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "read" => Ok(Self::Read),
            "propose" => Ok(Self::Propose),
            "confirm" => Ok(Self::Confirm),
            "extract" => Ok(Self::Extract),
            "admin" => Ok(Self::Admin),
            other => Err(format!(
                "unknown scope '{other}' (expected read, propose, confirm, extract or admin)"
            )),
        }
    }

    /// The dispatch capabilities this scope grants.
    pub fn capabilities(self) -> &'static [Capability] {
        match self {
            Self::Read => &[Capability::Read],
            // brain_ingest_source / brain_capture are Capture-class; both are
            // "propose a write" from the v2 point of view.
            Self::Propose => &[Capability::Propose, Capability::Capture],
            Self::Confirm => &[Capability::Confirm],
            Self::Extract => &[Capability::Propose],
            Self::Admin => &[
                Capability::Read,
                Capability::Capture,
                Capability::Propose,
                Capability::Confirm,
                Capability::Purge,
                Capability::Admin,
            ],
        }
    }

    /// Registry spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Propose => "propose",
            Self::Confirm => "confirm",
            Self::Extract => "extract",
            Self::Admin => "admin",
        }
    }
}

// ── Registry file ─────────────────────────────────────────────────────────────

/// One `[[tokens]]` entry.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TokenEntry {
    /// Client name, `[a-z0-9_-]`, 1–48 chars. Shown in audit rows and logs.
    pub name: String,
    /// Lowercase hex SHA-256 of the bearer token. May be left out for an
    /// entry used only through Cloudflare Access (`access_identities`).
    #[serde(default)]
    pub sha256: Option<String>,
    /// Granted scopes.
    pub scopes: Vec<Scope>,
    /// Spaces this token may read and write. `["*"]` means every space.
    pub spaces: Vec<String>,
    /// Space used when a call does not name one. Defaults to the registry
    /// `default_space` when that is in `spaces`, else the first entry.
    #[serde(default)]
    pub default_space: Option<String>,
    /// Disable without deleting (default false).
    #[serde(default)]
    pub disabled: bool,
    /// v2 P0.6: Cloudflare Access identities that act as this entry — the
    /// `email` of a person or the `common_name` (Client ID) of a service
    /// token, matched case-insensitively. Requires `[cloudflare_access]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub access_identities: Vec<String>,
}

/// The whole registry file.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AccessFile {
    /// Default space (default `personal`).
    #[serde(default)]
    pub default_space: Option<String>,
    /// Space definitions (optional). A space with no entry here maps to the
    /// wiki of the same name; the default space also maps to the global
    /// default wiki when no wiki carries its name.
    #[serde(default)]
    pub spaces: Vec<SpaceDef>,
    /// Registered tokens.
    #[serde(default)]
    pub tokens: Vec<TokenEntry>,
    /// v2 P0.6: accept Cloudflare Access JWTs alongside bearer tokens.
    #[serde(default)]
    pub cloudflare_access: Option<crate::cf_access::CfAccessConfig>,
}

/// One `[[spaces]]` entry.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SpaceDef {
    /// Space name (`personal`, `company`, ...).
    pub name: String,
    /// Wiki (registered `llm-wiki spaces` name) holding this space's pages.
    /// Default: the wiki with the same name as the space.
    #[serde(default)]
    pub wiki: Option<String>,
    /// v2 P0.4: what happens when an agent writes a page in this space.
    /// `auto` = written at once (audit row + attributed git commit),
    /// `inbox` = waits in the page Inbox for approval. Default: `auto` for
    /// the default space, `inbox` for every other space. Profile and
    /// procedure pages always go to the Inbox whatever this says.
    #[serde(default)]
    pub page_write: Option<PageWrite>,
    /// v2 P2.3: may this space's content be sent to the AI provider (GLM)?
    /// `allow` = yes, after the secret filter; `deny` = refused before any
    /// network call. Default: `allow` for the default space, `deny` for
    /// every other space.
    #[serde(default)]
    pub outbound: Option<Outbound>,
}

/// Outbound rule for a space (v2 P2.3).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Outbound {
    /// Content may go to the AI provider (secret filter still applies).
    Allow,
    /// Content never leaves this server.
    Deny,
}

impl Outbound {
    pub fn as_str(self) -> &'static str {
        match self {
            Outbound::Allow => "allow",
            Outbound::Deny => "deny",
        }
    }
}

/// Page write policy for a space (v2 P0.4).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PageWrite {
    /// Write at once; still audited and committed with token + space.
    Auto,
    /// Queue for approval by a different token (or an admin).
    Inbox,
}

impl PageWrite {
    pub fn as_str(self) -> &'static str {
        match self {
            PageWrite::Auto => "auto",
            PageWrite::Inbox => "inbox",
        }
    }
}

/// Space ↔ wiki mapping (v2 P0.2/P0.3). Pages belong to the space of the
/// wiki they live in — no file moves or renames are needed to adopt spaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaceMap {
    default_space: String,
    defs: Vec<SpaceDef>,
}

impl Default for SpaceMap {
    fn default() -> Self {
        Self {
            default_space: DEFAULT_SPACE.to_owned(),
            defs: Vec::new(),
        }
    }
}

impl SpaceMap {
    /// Build a map from explicit definitions.
    pub fn new(default_space: &str, defs: Vec<SpaceDef>) -> Self {
        Self {
            default_space: default_space.to_owned(),
            defs,
        }
    }

    /// The default space (existing data with no space belongs here).
    pub fn default_space(&self) -> &str {
        &self.default_space
    }

    /// Page write policy for `space` (v2 P0.4): the space's `page_write`
    /// setting, else `auto` for the default space and `inbox` otherwise.
    pub fn page_write(&self, space: &str) -> PageWrite {
        if let Some(policy) = self
            .defs
            .iter()
            .find(|d| d.name == space)
            .and_then(|d| d.page_write)
        {
            return policy;
        }
        if space == self.default_space {
            PageWrite::Auto
        } else {
            PageWrite::Inbox
        }
    }

    /// Outbound rule for `space` (v2 P2.3): the space's `outbound` setting,
    /// else `allow` for the default space and `deny` otherwise.
    pub fn outbound(&self, space: &str) -> Outbound {
        if let Some(rule) = self
            .defs
            .iter()
            .find(|d| d.name == space)
            .and_then(|d| d.outbound)
        {
            return rule;
        }
        if space == self.default_space {
            Outbound::Allow
        } else {
            Outbound::Deny
        }
    }

    /// `Ok` when `space`'s content may be sent to the AI provider.
    pub fn require_outbound(&self, space: &str) -> Result<(), String> {
        match self.outbound(space) {
            Outbound::Allow => Ok(()),
            Outbound::Deny => Err(format!(
                "space '{space}' keeps its content on this server (outbound = deny); \
                 nothing was sent to the AI provider"
            )),
        }
    }

    /// The wiki that holds `space`'s pages, given the registered wikis and
    /// the global default wiki. `None` when the space has no wiki.
    pub fn wiki_for_space(
        &self,
        space: &str,
        wikis: &[String],
        default_wiki: &str,
    ) -> Option<String> {
        if let Some(def) = self.defs.iter().find(|d| d.name == space) {
            if let Some(wiki) = &def.wiki {
                return wikis.iter().any(|w| w == wiki).then(|| wiki.clone());
            }
        }
        // A space with no `wiki` key uses the wiki of its own name, unless
        // that wiki already belongs to another space (named by another
        // space's `wiki`, or the default space's wiki). Otherwise a space
        // added later with that name would read and write the other
        // space's pages.
        if wikis.iter().any(|w| w == space) && !self.wiki_taken_by_other(space, space, wikis, default_wiki)
        {
            return Some(space.to_owned());
        }
        if space == self.default_space && wikis.iter().any(|w| w == default_wiki) {
            return Some(default_wiki.to_owned());
        }
        None
    }

    /// Whether `wiki` belongs to a space other than `me`.
    fn wiki_taken_by_other(&self, wiki: &str, me: &str, wikis: &[String], default_wiki: &str) -> bool {
        if self
            .defs
            .iter()
            .any(|d| d.name != me && d.wiki.as_deref() == Some(wiki))
        {
            return true;
        }
        me != self.default_space
            && self
                .wiki_for_space(&self.default_space, wikis, default_wiki)
                .as_deref()
                == Some(wiki)
    }

    /// The space a wiki's pages belong to (inverse of `wiki_for_space`).
    pub fn space_for_wiki(&self, wiki: &str, wikis: &[String], default_wiki: &str) -> String {
        if let Some(def) = self.defs.iter().find(|d| d.wiki.as_deref() == Some(wiki)) {
            return def.name.clone();
        }
        if self
            .wiki_for_space(&self.default_space, wikis, default_wiki)
            .as_deref()
            == Some(wiki)
        {
            return self.default_space.clone();
        }
        // An unmapped wiki is its own space, unless that name already
        // belongs to a space mapped to a different wiki (or to the default
        // space): then it gets a name no token is granted by accident.
        if self.wiki_for_space(wiki, wikis, default_wiki).as_deref() != Some(wiki) {
            return format!("unmapped:{wiki}");
        }
        wiki.to_owned()
    }

    /// Every space that currently has a wiki: explicit definitions, the
    /// default space, and each registered wiki under its own space.
    pub fn known_spaces(&self, wikis: &[String], default_wiki: &str) -> Vec<String> {
        let mut out: BTreeSet<String> = BTreeSet::new();
        for wiki in wikis {
            out.insert(self.space_for_wiki(wiki, wikis, default_wiki));
        }
        out.into_iter().collect()
    }
}

/// A validated, loaded registry.
#[derive(Clone, Debug)]
pub struct AccessRegistry {
    default_space: String,
    spaces: SpaceMap,
    tokens: Vec<LoadedToken>,
    cloudflare_access: Option<crate::cf_access::CfAccessConfig>,
    /// The parsed file this registry was built from (v2 P1.7: the Console
    /// edits a copy of it and swaps in a new registry).
    source: AccessFile,
}

#[derive(Clone, Debug)]
struct LoadedToken {
    entry: TokenEntry,
    /// `None` = no bearer token (Cloudflare Access only).
    hash: Option<[u8; 32]>,
}

impl AccessRegistry {
    /// Load and validate a registry file.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("cannot read MCP access file {}: {e}", path.display()))?;
        Self::from_toml(&raw)
            .map_err(|e| anyhow::anyhow!("invalid MCP access file {}: {e}", path.display()))
    }

    /// Parse and validate registry TOML.
    pub fn from_toml(raw: &str) -> Result<Self, String> {
        let file: AccessFile = toml::from_str(raw).map_err(|e| e.to_string())?;
        Self::from_file(file)
    }

    /// Validate an already-parsed registry.
    pub fn from_file(file: AccessFile) -> Result<Self, String> {
        let source = file.clone();
        let default_space = file
            .default_space
            .clone()
            .unwrap_or_else(|| DEFAULT_SPACE.to_owned());
        validate_space_name(&default_space)?;
        let mut space_names = BTreeSet::new();
        for def in &file.spaces {
            validate_space_name(&def.name)?;
            if !space_names.insert(def.name.clone()) {
                return Err(format!("duplicate space '{}'", def.name));
            }
        }
        let mut space_wikis = BTreeSet::new();
        for wiki in file.spaces.iter().filter_map(|d| d.wiki.as_ref()) {
            if !space_wikis.insert(wiki.clone()) {
                return Err(format!("wiki '{wiki}' is mapped to more than one space"));
            }
        }
        let cloudflare_access = match file.cloudflare_access {
            Some(cfg) => Some(cfg.validated()?),
            None => None,
        };
        let mut names = BTreeSet::new();
        let mut hashes = BTreeSet::new();
        let mut identities = BTreeSet::new();
        let mut tokens = Vec::new();
        for entry in file.tokens {
            validate_token_name(&entry.name)?;
            if !names.insert(entry.name.clone()) {
                return Err(format!("duplicate token name '{}'", entry.name));
            }
            let hash = match &entry.sha256 {
                Some(hex) => {
                    let hash = parse_sha256_hex(hex)
                        .map_err(|e| format!("token '{}': {e}", entry.name))?;
                    if !hashes.insert(hash) {
                        return Err(format!(
                            "token '{}': sha256 duplicates another entry",
                            entry.name
                        ));
                    }
                    Some(hash)
                }
                None => None,
            };
            if hash.is_none() && entry.access_identities.is_empty() {
                return Err(format!(
                    "token '{}': needs sha256 or access_identities",
                    entry.name
                ));
            }
            if !entry.access_identities.is_empty() && cloudflare_access.is_none() {
                return Err(format!(
                    "token '{}': access_identities needs a [cloudflare_access] section",
                    entry.name
                ));
            }
            for identity in &entry.access_identities {
                let key = identity.trim().to_lowercase();
                if key.is_empty() {
                    return Err(format!("token '{}': empty access identity", entry.name));
                }
                if !identities.insert(key) {
                    return Err(format!(
                        "token '{}': access identity '{identity}' is listed on more than one entry",
                        entry.name
                    ));
                }
            }
            if entry.scopes.is_empty() {
                return Err(format!("token '{}': scopes must not be empty", entry.name));
            }
            if entry.spaces.is_empty() {
                return Err(format!("token '{}': spaces must not be empty", entry.name));
            }
            for space in &entry.spaces {
                if space != "*" {
                    validate_space_name(space)
                        .map_err(|e| format!("token '{}': {e}", entry.name))?;
                }
            }
            if entry.scopes.contains(&Scope::Admin) && !entry.spaces.iter().any(|s| s == "*") {
                return Err(format!(
                    "token '{}': the admin scope sees every tool and space; set spaces = [\"*\"]",
                    entry.name
                ));
            }
            if let Some(ds) = &entry.default_space {
                validate_space_name(ds).map_err(|e| format!("token '{}': {e}", entry.name))?;
                let grant = SpaceGrant::from_list(&entry.spaces);
                if !grant.allows(ds) {
                    return Err(format!(
                        "token '{}': default_space '{ds}' is not in its spaces",
                        entry.name
                    ));
                }
            }
            tokens.push(LoadedToken { entry, hash });
        }
        let spaces = SpaceMap::new(&default_space, file.spaces);
        Ok(Self {
            default_space,
            spaces,
            tokens,
            cloudflare_access,
            source,
        })
    }

    /// The file this registry was built from.
    pub fn source(&self) -> &AccessFile {
        &self.source
    }

    /// The configured space ↔ wiki map.
    pub fn space_map(&self) -> &SpaceMap {
        &self.spaces
    }

    /// The registry-wide default space.
    pub fn default_space(&self) -> &str {
        &self.default_space
    }

    /// All entries (enabled and disabled), in file order.
    pub fn entries(&self) -> impl Iterator<Item = &TokenEntry> {
        self.tokens.iter().map(|t| &t.entry)
    }

    /// `[cloudflare_access]`, if configured (validated).
    pub fn cloudflare_access(&self) -> Option<&crate::cf_access::CfAccessConfig> {
        self.cloudflare_access.as_ref()
    }

    /// v2 P0.6: the enabled entry whose `access_identities` lists one of
    /// `candidates` (case-insensitive), tried in order.
    pub fn principal_for_identity(&self, candidates: &[&str]) -> Option<AccessPrincipal> {
        for candidate in candidates {
            let want = candidate.trim().to_lowercase();
            if want.is_empty() {
                continue;
            }
            if let Some(t) = self.tokens.iter().find(|t| {
                !t.entry.disabled
                    && t.entry
                        .access_identities
                        .iter()
                        .any(|i| i.trim().to_lowercase() == want)
            }) {
                return Some(self.principal_for(&t.entry));
            }
        }
        None
    }

    /// Number of enabled tokens.
    pub fn enabled_count(&self) -> usize {
        self.tokens.iter().filter(|t| !t.entry.disabled).count()
    }

    /// Resolve a presented bearer token. Hashes the presented value and
    /// compares it against every enabled entry in constant time per entry,
    /// without short-circuiting, so timing does not reveal which (if any)
    /// entry matched.
    pub fn resolve_bearer(&self, presented: &str) -> Option<AccessPrincipal> {
        let digest: [u8; 32] = Sha256::digest(presented.as_bytes()).into();
        let mut found: Option<&LoadedToken> = None;
        for token in &self.tokens {
            let matched = token
                .hash
                .is_some_and(|h| crate::api::constant_time_eq(&h, &digest));
            if matched && !token.entry.disabled && found.is_none() {
                found = Some(token);
            }
        }
        found.map(|t| self.principal_for(&t.entry))
    }

    /// Resolve an entry by name (used by the Cloudflare Access mapping).
    pub fn principal_by_name(&self, name: &str) -> Option<AccessPrincipal> {
        self.tokens
            .iter()
            .find(|t| t.entry.name == name && !t.entry.disabled)
            .map(|t| self.principal_for(&t.entry))
    }

    fn principal_for(&self, entry: &TokenEntry) -> AccessPrincipal {
        let spaces = SpaceGrant::from_list(&entry.spaces);
        let default_space = entry
            .default_space
            .clone()
            .or_else(|| {
                spaces
                    .allows(&self.default_space)
                    .then(|| self.default_space.clone())
            })
            .or_else(|| entry.spaces.iter().find(|s| *s != "*").cloned())
            .unwrap_or_else(|| self.default_space.clone());
        AccessPrincipal {
            name: entry.name.clone(),
            kind: PrincipalKind::Token,
            scopes: entry.scopes.iter().copied().collect(),
            spaces,
            default_space,
        }
    }
}

// ── Principal ─────────────────────────────────────────────────────────────────

/// Which spaces a principal may use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpaceGrant {
    /// Every space (owner, admin `["*"]`).
    All,
    /// Only these spaces.
    Only(BTreeSet<String>),
}

impl SpaceGrant {
    /// Build from a registry list (`"*"` anywhere means all).
    pub fn from_list(list: &[String]) -> Self {
        if list.iter().any(|s| s == "*") {
            Self::All
        } else {
            Self::Only(list.iter().cloned().collect())
        }
    }

    /// True if `space` is granted.
    pub fn allows(&self, space: &str) -> bool {
        match self {
            Self::All => true,
            Self::Only(set) => set.contains(space),
        }
    }
}

/// Owner (legacy / loopback / stdio) or a registry token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrincipalKind {
    /// The single local owner: stdio, unauthenticated loopback HTTP, and
    /// legacy `BRAIN_MCP_TOKENS`. Full access, unchanged from v1.
    Owner,
    /// A named registry token.
    Token,
}

/// Who is calling, as resolved at the HTTP edge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessPrincipal {
    /// `owner` for the owner, else the registry token name.
    pub name: String,
    /// Owner or registry token.
    pub kind: PrincipalKind,
    /// Granted scopes.
    pub scopes: BTreeSet<Scope>,
    /// Granted spaces.
    pub spaces: SpaceGrant,
    /// Space used when a call names none.
    pub default_space: String,
}

impl AccessPrincipal {
    /// The owner principal: every scope, every space.
    pub fn owner(default_space: &str) -> Self {
        Self {
            name: "owner".to_owned(),
            kind: PrincipalKind::Owner,
            scopes: [Scope::Read, Scope::Propose, Scope::Confirm, Scope::Admin]
                .into_iter()
                .collect(),
            spaces: SpaceGrant::All,
            default_space: default_space.to_owned(),
        }
    }

    /// True for the owner or any token holding the `admin` scope.
    pub fn is_admin(&self) -> bool {
        self.kind == PrincipalKind::Owner || self.scopes.contains(&Scope::Admin)
    }

    /// True if the principal holds `scope` (admin implies every scope).
    pub fn has_scope(&self, scope: Scope) -> bool {
        self.is_admin() || self.scopes.contains(&scope)
    }

    /// True if `space` is granted.
    pub fn can_use_space(&self, space: &str) -> bool {
        self.spaces.allows(space)
    }

    /// Store-layer / audit label: `__bootstrap__` for the owner (matches
    /// `SemanticStore`'s bootstrap client), `token.<name>` otherwise.
    pub fn label(&self) -> String {
        match self.kind {
            PrincipalKind::Owner => "__bootstrap__".to_owned(),
            PrincipalKind::Token => format!("{TOKEN_LABEL_PREFIX}{}", self.name),
        }
    }

    /// The dispatch-layer principal the existing `AuthPolicy` gate checks.
    pub fn auth_principal(&self) -> AuthPrincipal {
        if self.kind == PrincipalKind::Owner {
            return crate::mcp::owner_principal();
        }
        let mut caps: Vec<Capability> = Vec::new();
        for scope in &self.scopes {
            for cap in scope.capabilities() {
                if !caps.contains(cap) {
                    caps.push(*cap);
                }
            }
        }
        AuthPrincipal {
            id: self.label(),
            capabilities: caps,
        }
    }
}

/// Request extension inserted by the `/mcp` auth middleware once a caller is
/// authenticated. The MCP server reads it per request; when absent (stdio,
/// unauthenticated loopback HTTP) the server acts as the owner.
#[derive(Clone, Debug)]
pub struct RequestPrincipal(pub std::sync::Arc<AccessPrincipal>);

/// v2 P1.7: the space map in effect when the request was authenticated
/// (the registry can change while the server runs). Attached next to
/// [`RequestPrincipal`] by the `/mcp` auth middleware.
#[derive(Clone, Debug)]
pub struct RequestSpaces(pub std::sync::Arc<SpaceMap>);

// ── Helpers ───────────────────────────────────────────────────────────────────

/// SHA-256 of a token as lowercase hex (what goes in `sha256 = "..."`).
/// SHA-256 of a bearer token (raw digest).
pub fn token_sha256(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

pub fn token_sha256_hex(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// Generate a fresh random bearer token (`bmcp_` + 64 hex chars, 244 random
/// bits from two UUIDv4s drawn from the OS RNG).
pub fn generate_token() -> String {
    format!(
        "bmcp_{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn parse_sha256_hex(raw: &str) -> Result<[u8; 32], String> {
    let raw = raw.trim();
    if raw.len() != 64 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("sha256 must be 64 hex characters".to_owned());
    }
    let bytes = hex::decode(raw.to_ascii_lowercase()).map_err(|e| e.to_string())?;
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

/// Token names: 1–48 chars of `[a-z0-9_-]`.
pub fn validate_token_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 48
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "invalid token name '{name}' (1-48 chars of a-z, 0-9, '-', '_')"
        ))
    }
}

/// Space names: 1–48 chars of `[a-z0-9_-]`.
pub fn validate_space_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 48
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "invalid space name '{name}' (1-48 chars of a-z, 0-9, '-', '_')"
        ))
    }
}

/// Render a ready-to-paste `[[tokens]]` block for `llm-wiki token new`.
pub fn render_token_block(
    name: &str,
    hash_hex: &str,
    scopes: &[Scope],
    spaces: &[String],
) -> String {
    let scopes: Vec<String> = scopes
        .iter()
        .map(|s| format!("\"{}\"", s.as_str()))
        .collect();
    let spaces: Vec<String> = spaces.iter().map(|s| format!("\"{s}\"")).collect();
    format!(
        "[[tokens]]\nname = \"{name}\"\nsha256 = \"{hash_hex}\"\nscopes = [{}]\nspaces = [{}]\n",
        scopes.join(", "),
        spaces.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry(tokens: &str) -> AccessRegistry {
        AccessRegistry::from_toml(tokens).expect("valid registry")
    }

    fn block(name: &str, token: &str, scopes: &str, spaces: &str) -> String {
        format!(
            "[[tokens]]\nname = \"{name}\"\nsha256 = \"{}\"\nscopes = [{scopes}]\nspaces = [{spaces}]\n",
            token_sha256_hex(token)
        )
    }

    #[test]
    fn resolves_token_by_hash_to_scoped_principal() {
        let reg = registry(&block(
            "claude-code",
            "secret-1",
            "\"read\", \"propose\"",
            "\"personal\", \"company\"",
        ));
        let p = reg.resolve_bearer("secret-1").expect("match");
        assert_eq!(p.name, "claude-code");
        assert_eq!(p.kind, PrincipalKind::Token);
        assert!(p.has_scope(Scope::Read));
        assert!(p.has_scope(Scope::Propose));
        assert!(!p.has_scope(Scope::Confirm));
        assert!(!p.is_admin());
        assert!(p.can_use_space("company"));
        assert!(!p.can_use_space("insurance"));
        assert_eq!(p.default_space, "personal");
        assert_eq!(p.label(), "token.claude-code");
        assert!(reg.resolve_bearer("secret-2").is_none());
    }

    #[test]
    fn scopes_expand_to_capabilities() {
        let reg = registry(&block("n8n", "t", "\"read\", \"propose\"", "\"personal\""));
        let ap = reg.resolve_bearer("t").unwrap().auth_principal();
        assert!(ap.has(Capability::Read));
        assert!(ap.has(Capability::Propose));
        assert!(ap.has(Capability::Capture));
        assert!(!ap.has(Capability::Confirm));
        assert!(!ap.has(Capability::Admin));
        assert_eq!(ap.id, "token.n8n");
    }

    #[test]
    fn admin_scope_and_star_space_grant_everything() {
        let reg = registry(&block("admin", "a", "\"admin\"", "\"*\""));
        let p = reg.resolve_bearer("a").unwrap();
        assert!(p.is_admin());
        assert!(p.has_scope(Scope::Confirm));
        assert!(p.can_use_space("anything"));
        let ap = p.auth_principal();
        assert!(ap.has(Capability::Purge));
    }

    #[test]
    fn disabled_token_does_not_resolve() {
        let raw = format!(
            "{}disabled = true\n",
            block("old", "x", "\"read\"", "\"personal\"")
        );
        let reg = registry(&raw);
        assert!(reg.resolve_bearer("x").is_none());
        assert_eq!(reg.enabled_count(), 0);
    }

    #[test]
    fn rejects_bad_registries() {
        let dup = format!(
            "{}{}",
            block("a", "1", "\"read\"", "\"personal\""),
            block("a", "2", "\"read\"", "\"personal\"")
        );
        assert!(AccessRegistry::from_toml(&dup).is_err());
        let same_hash = format!(
            "{}{}",
            block("a", "1", "\"read\"", "\"personal\""),
            block("b", "1", "\"read\"", "\"personal\"")
        );
        assert!(AccessRegistry::from_toml(&same_hash).is_err());
        assert!(
            AccessRegistry::from_toml(&block("a", "1", "", "\"personal\"")).is_err(),
            "empty scopes"
        );
        assert!(
            AccessRegistry::from_toml(&block("a", "1", "\"read\"", "")).is_err(),
            "empty spaces"
        );
        assert!(
            AccessRegistry::from_toml(&block("A b", "1", "\"read\"", "\"personal\"")).is_err(),
            "bad name"
        );
        assert!(
            AccessRegistry::from_toml(&block("a", "1", "\"write\"", "\"personal\"")).is_err(),
            "unknown scope"
        );
        let bad_hash =
            "[[tokens]]\nname=\"a\"\nsha256=\"abc\"\nscopes=[\"read\"]\nspaces=[\"personal\"]\n";
        assert!(AccessRegistry::from_toml(bad_hash).is_err());
        let unknown_field = format!(
            "{}plaintext = \"oops\"\n",
            block("a", "1", "\"read\"", "\"p\"")
        );
        assert!(AccessRegistry::from_toml(&unknown_field).is_err());
        let bad_default = format!(
            "{}default_space = \"company\"\n",
            block("a", "1", "\"read\"", "\"personal\"")
        );
        assert!(AccessRegistry::from_toml(&bad_default).is_err());
    }

    #[test]
    fn default_space_falls_back_to_first_granted() {
        let reg = registry(&block("codex", "c", "\"read\"", "\"company\""));
        assert_eq!(reg.resolve_bearer("c").unwrap().default_space, "company");
    }

    #[test]
    fn space_map_defaults_and_explicit_wiki() {
        let wikis = vec!["main".to_owned(), "company".to_owned(), "notes".to_owned()];
        let map = SpaceMap::default();
        // personal has no wiki of its name → global default wiki.
        assert_eq!(
            map.wiki_for_space("personal", &wikis, "main").as_deref(),
            Some("main")
        );
        assert_eq!(
            map.wiki_for_space("company", &wikis, "main").as_deref(),
            Some("company")
        );
        assert_eq!(map.wiki_for_space("insurance", &wikis, "main"), None);
        assert_eq!(map.space_for_wiki("main", &wikis, "main"), "personal");
        assert_eq!(map.space_for_wiki("company", &wikis, "main"), "company");
        assert_eq!(map.space_for_wiki("notes", &wikis, "main"), "notes");
        assert_eq!(
            map.known_spaces(&wikis, "main"),
            vec![
                "company".to_owned(),
                "notes".to_owned(),
                "personal".to_owned()
            ]
        );
        let map = SpaceMap::new(
            "personal",
            vec![SpaceDef {
                name: "company".to_owned(),
                wiki: Some("notes".to_owned()),
                page_write: Some(PageWrite::Auto),
                outbound: None,
            }],
        );
        assert_eq!(map.page_write("company"), PageWrite::Auto);
        assert_eq!(map.outbound("personal"), Outbound::Allow);
        assert_eq!(map.outbound("company"), Outbound::Deny);
        assert!(map.require_outbound("company").is_err());
        assert_eq!(map.page_write("personal"), PageWrite::Auto);
        assert_eq!(map.page_write("other"), PageWrite::Inbox);
        assert_eq!(SpaceMap::default().page_write("company"), PageWrite::Inbox);
        assert_eq!(
            map.wiki_for_space("company", &wikis, "main").as_deref(),
            Some("notes")
        );
        assert_eq!(map.space_for_wiki("notes", &wikis, "main"), "company");
    }

    #[test]
    fn unmapped_wiki_cannot_borrow_a_space_mapped_elsewhere() {
        let reg = AccessRegistry::from_toml(
            "[[spaces]]\nname=\"company\"\nwiki=\"corp\"\n[[spaces]]\nname=\"lab\"\n",
        )
        .unwrap();
        let map = reg.space_map();
        let wikis: Vec<String> = ["main", "corp", "company", "lab", "misc"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(map.space_for_wiki("corp", &wikis, "main"), "company");
        assert_eq!(map.space_for_wiki("company", &wikis, "main"), "unmapped:company");
        // `lab` has no wiki key: it means the wiki with the same name.
        assert_eq!(map.space_for_wiki("lab", &wikis, "main"), "lab");
        // default space `personal` lives in the default wiki `main`.
        assert_eq!(map.space_for_wiki("main", &wikis, "main"), "personal");
        assert_eq!(map.space_for_wiki("misc", &wikis, "main"), "misc");
    }

    // A space added later must not take over a wiki that already belongs to
    // another space (explicit `wiki` key, or the default space's wiki).
    #[test]
    fn new_space_cannot_take_another_spaces_wiki() {
        let reg = AccessRegistry::from_toml(
            "default_space=\"personal\"\n[[spaces]]\nname=\"company\"\nwiki=\"notes\"\n\
             [[spaces]]\nname=\"notes\"\n[[spaces]]\nname=\"main\"\n",
        )
        .unwrap();
        let map = reg.space_map();
        let wikis: Vec<String> = ["main", "notes"].iter().map(|s| s.to_string()).collect();
        assert_eq!(map.wiki_for_space("company", &wikis, "main").as_deref(), Some("notes"));
        assert_eq!(map.wiki_for_space("notes", &wikis, "main"), None);
        assert_eq!(map.wiki_for_space("personal", &wikis, "main").as_deref(), Some("main"));
        assert_eq!(map.wiki_for_space("main", &wikis, "main"), None);
    }

    #[test]
    fn registry_rejects_bad_space_defs() {
        assert!(AccessRegistry::from_toml("[[spaces]]\nname=\"Bad Name\"\n").is_err());
        assert!(
            AccessRegistry::from_toml("[[spaces]]\nname=\"a\"\n[[spaces]]\nname=\"a\"\n").is_err()
        );
        assert!(
            AccessRegistry::from_toml(
                "[[spaces]]\nname=\"a\"\nwiki=\"w\"\n[[spaces]]\nname=\"b\"\nwiki=\"w\"\n"
            )
            .is_err()
        );
    }

    #[test]
    fn owner_principal_is_full_access() {
        let p = AccessPrincipal::owner("personal");
        assert!(p.is_admin());
        assert!(p.can_use_space("company"));
        assert_eq!(p.label(), "__bootstrap__");
        assert_eq!(p.auth_principal().id, "__bootstrap__");
    }

    #[test]
    fn generated_token_round_trips_through_block() {
        let token = generate_token();
        assert!(token.starts_with("bmcp_"));
        assert_eq!(token.len(), 5 + 64);
        let block = render_token_block(
            "claude-desktop",
            &token_sha256_hex(&token),
            &[Scope::Read, Scope::Propose, Scope::Confirm],
            &["personal".to_owned(), "company".to_owned()],
        );
        let reg = registry(&block);
        let p = reg.resolve_bearer(&token).unwrap();
        assert!(p.has_scope(Scope::Confirm));
    }
}
