//! v2 agent surface (design v2 P0.2): per-token tool filtering, space-aware
//! argument handling for the agent tools, and the single read tool
//! `brain_recall`.
//!
//! An admin principal (the owner, a legacy `BRAIN_MCP_TOKENS` token, or a
//! registry token with the `admin` scope) sees every tool. Any other
//! registry token sees only the agent tools its scopes allow:
//!
//! | tool                  | scope   |
//! |-----------------------|---------|
//! | `brain_recall`        | read    |
//! | `brain_get`           | read    |
//! | `profile_get`         | read    |
//! | `brain_status`        | read    |
//! | `brain_propose`       | propose |
//! | `brain_ingest_source` | propose |
//! | `brain_confirm`       | confirm |
//!
//! so a `read,propose` token gets 6 tools and `read,propose,confirm` gets 7.
//! A hidden tool is refused at `tools/call` exactly as if it did not exist.

use std::collections::BTreeMap;

use rmcp::model::Tool;
use serde_json::{Map, Value};

use super::McpServer;
use super::helpers::{ToolHandlerResult, arg_str, arg_str_req, arg_usize, ok_text};
use crate::access::{AccessPrincipal, Scope};

/// The agent tool set and the scope each needs.
pub const AGENT_TOOLS: &[(&str, Scope)] = &[
    ("brain_recall", Scope::Read),
    ("brain_get", Scope::Read),
    ("profile_get", Scope::Read),
    ("brain_status", Scope::Read),
    ("brain_propose", Scope::Propose),
    ("brain_ingest_source", Scope::Propose),
    ("brain_confirm", Scope::Confirm),
    // v2 P2.5: GLM worker tokens.
    ("brain_extract", Scope::Extract),
];

/// True if `access` may see (and call) tool `name`.
pub fn tool_visible(access: &AccessPrincipal, name: &str) -> bool {
    if access.is_admin() {
        return true;
    }
    AGENT_TOOLS
        .iter()
        .any(|(tool, scope)| *tool == name && access.has_scope(*scope))
}

/// Filter a full tool list down to what `access` may see.
pub fn filter_tools(access: &AccessPrincipal, tools: Vec<Tool>) -> Vec<Tool> {
    tools
        .into_iter()
        .filter(|t| tool_visible(access, &t.name))
        .collect()
}

// ── Spaces on McpServer ───────────────────────────────────────────────────────

impl McpServer {
    /// Registered wiki names (sorted) and the global default wiki.
    pub fn wiki_names(&self) -> (Vec<String>, String) {
        let engine = self.engine();
        let mut names: Vec<String> = engine.spaces.keys().cloned().collect();
        names.sort();
        (names, engine.default_wiki_name().to_owned())
    }

    /// The space a wiki's pages belong to.
    pub fn space_of_wiki(&self, wiki: &str) -> String {
        let (wikis, default_wiki) = self.wiki_names();
        self.space_map().space_for_wiki(wiki, &wikis, &default_wiki)
    }

    /// The wiki holding a space's pages, if any.
    pub fn wiki_of_space(&self, space: &str) -> Option<String> {
        let (wikis, default_wiki) = self.wiki_names();
        self.space_map()
            .wiki_for_space(space, &wikis, &default_wiki)
    }

    /// Spaces the caller may read that currently exist (have a wiki or are
    /// the default space).
    pub fn readable_spaces(&self) -> Vec<String> {
        let (wikis, default_wiki) = self.wiki_names();
        let mut known = self.space_map().known_spaces(&wikis, &default_wiki);
        let default_space = self.space_map().default_space().to_owned();
        if !known.contains(&default_space) {
            known.push(default_space);
            known.sort();
        }
        known
            .into_iter()
            .filter(|s| self.access().can_use_space(s))
            .collect()
    }

    /// `Ok` when the caller holds `space`.
    pub fn require_space(&self, space: &str) -> Result<(), String> {
        if self.access().can_use_space(space) {
            Ok(())
        } else {
            Err(format!(
                "space '{space}' is not granted to token '{}'",
                self.access().name
            ))
        }
    }

    /// Claim spaces the caller may read: `None` = every space (admin or a
    /// `*` grant), else exactly the granted spaces (P0.3).
    pub fn claim_read_filter(&self) -> Option<Vec<String>> {
        match &self.access().spaces {
            crate::access::SpaceGrant::All => None,
            crate::access::SpaceGrant::Only(set) => Some(set.iter().cloned().collect()),
        }
    }

    /// True if the caller may read a claim stored in `space`.
    pub fn can_read_claim_space(&self, space: &str) -> bool {
        self.access().can_use_space(space)
    }

    /// The space of a tool call: explicit `space` arg, else the space of an
    /// explicit `wiki` arg, else the caller's default space.
    pub fn target_space(&self, args: &Map<String, Value>) -> String {
        if let Some(space) = arg_str(args, "space") {
            return space;
        }
        if let Some(wiki) = arg_str(args, "wiki") {
            return self.space_of_wiki(&wiki);
        }
        self.access().default_space.clone()
    }
}

/// Resolve and enforce spaces on an agent tool's arguments before dispatch.
///
/// - `profile_get`, `brain_ingest_source`: the target space (from `space`,
///   `wiki`, or the token's default) must be granted; `wiki` is set to that
///   space's wiki so the handler reads/writes the right place.
/// - `brain_get` with `uri`: the page's wiki must be in a granted space.
///
/// Admin principals skip the grant checks but still get `space` → `wiki`
/// translation.
pub fn prepare_args(
    server: &McpServer,
    name: &str,
    mut args: Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    match name {
        "profile_get" | "brain_ingest_source" => {
            let explicit_wiki = arg_str(&args, "wiki");
            let space = server.target_space(&args);
            server.require_space(&space)?;
            let wiki = match (arg_str(&args, "space"), explicit_wiki) {
                (None, Some(wiki)) => wiki,
                _ => server
                    .wiki_of_space(&space)
                    .ok_or_else(|| format!("space '{space}' has no wiki"))?,
            };
            if arg_str(&args, "space").is_some()
                && let Some(w) = arg_str(&args, "wiki")
                && w != wiki
            {
                return Err(format!("wiki '{w}' does not belong to space '{space}'"));
            }
            args.remove("space");
            args.insert("wiki".to_owned(), Value::String(wiki));
        }
        // P0.3: claim writes land in one space — the explicit `space` arg or
        // the caller's default space — which must be granted.
        // P0.4: a page proposal's space is the space of the page's wiki.
        "brain_propose" if arg_str(&args, "uri").is_some() => {
            let uri = arg_str(&args, "uri").unwrap_or_default();
            let wiki = page_wiki(server, &uri, arg_str(&args, "wiki").as_deref())?;
            let space = server.space_of_wiki(&wiki);
            if let Some(asked) = arg_str(&args, "space")
                && asked != space
            {
                return Err(format!("page {uri} belongs to space '{space}', not '{asked}'"));
            }
            server.require_space(&space)?;
            args.insert("space".to_owned(), Value::String(space));
            args.insert("wiki".to_owned(), Value::String(wiki));
        }
        "brain_propose" | "brain_capture" | "brain_extract" => {
            let space = arg_str(&args, "space")
                .unwrap_or_else(|| server.access().default_space.clone());
            crate::access::validate_space_name(&space)?;
            server.require_space(&space)?;
            args.insert("space".to_owned(), Value::String(space));
        }
        "brain_search" => {
            if let Some(space) = arg_str(&args, "space") {
                server.require_space(&space)?;
            }
        }
        "brain_get" => {
            // P1.5: brain_get absorbs semantic_get (`page_id`),
            // procedural_get (`proc_id`) and a generic `id`. A claim id
            // (UUID) stays in `id`; anything else is a page reference.
            for alias in ["page_id", "proc_id"] {
                if let Some(v) = args.remove(alias)
                    && !args.contains_key("uri")
                {
                    args.insert("uri".to_owned(), v);
                }
            }
            if let Some(id) = arg_str(&args, "id")
                && uuid::Uuid::parse_str(&id).is_err()
                && !args.contains_key("uri")
            {
                args.remove("id");
                args.insert("uri".to_owned(), Value::String(id));
            }
            if let Some(uri) = arg_str(&args, "uri") {
                let wiki = page_wiki(server, &uri, arg_str(&args, "wiki").as_deref())?;
                server.require_space(&server.space_of_wiki(&wiki))?;
            }
        }
        _ => {}
    }
    Ok(args)
}

/// The wiki a page URI or slug refers to.
pub fn page_wiki(server: &McpServer, uri: &str, wiki_flag: Option<&str>) -> Result<String, String> {
    let engine = server.engine();
    let (entry, _slug) = crate::slug::WikiUri::resolve(uri, wiki_flag, &engine.config)
        .map_err(|e| format!("{e}"))?;
    Ok(entry.name)
}

// ── brain_recall ──────────────────────────────────────────────────────────────

/// Reciprocal-rank-fusion constant (standard value from Cormack et al.).
const RRF_K: f64 = 60.0;

/// Requested spaces from `spaces` (array or comma string). `None` = all.
fn requested_spaces(args: &Map<String, Value>) -> Option<Vec<String>> {
    match args.get("spaces") {
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_owned()))
                .filter(|s| !s.is_empty())
                .collect(),
        ),
        Some(Value::String(raw)) => Some(
            raw.split(',')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect(),
        ),
        _ => None,
    }
}

/// Weight of the graph list in the fusion: a page reached by one link hop
/// from a direct hit counts half as much as a direct hit at the same rank.
const GRAPH_WEIGHT: f64 = 0.5;
/// Direct page hits whose backlinks are expanded.
const GRAPH_SEEDS: usize = 3;

/// The words of a query with tantivy's query syntax taken out, for a retry
/// after a syntax error.
fn plain_words(query: &str) -> String {
    query
        .chars()
        .map(|c| {
            if matches!(
                c,
                ':' | '+' | '-' | '!' | '(' | ')' | '{' | '}' | '[' | ']' | '^' | '"' | '~' | '*'
                    | '?' | '\\' | '/' | '\''
            ) {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .split_whitespace()
        .filter(|w| !matches!(*w, "AND" | "OR" | "NOT" | "IN"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Handle `brain_recall` — one read over pages and confirmed claims in the
/// spaces the caller may read (v2 P1.4).
///
/// Pipeline (design doc P1.4):
/// 1. scope: spaces the token may read, narrowed by `spaces`
/// 2. lexical: BM25 over each space's pages (Thai bigram tokenizer, P1.2)
///    and FTS5 over confirmed claims (P1.3)
/// 3. vector: not used (P1.8 decides)
/// 4. fuse the lists with reciprocal-rank fusion (k = 60)
/// 5. expand 1 hop: pages that link to the top direct page hits join as a
///    third, half-weight list (`expand: false` turns it off)
/// 6. filter: claims must be valid at `as_of` (default now) unless
///    `history: true`; superseded and retracted claims never appear
/// 7. return top-k with snippet, source, space and valid time; read the
///    full item with `brain_get`
///
/// Spaces the caller does not hold are never searched (they contribute
/// zero results), whether or not they were requested.
pub fn handle_brain_recall(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let query = arg_str_req(args, "query")?;
    if query.trim().is_empty() {
        return Err("query must not be empty".to_owned());
    }
    let top_k = arg_usize(args, "top_k").unwrap_or(10).clamp(1, 50);
    let history = args.get("history").and_then(Value::as_bool).unwrap_or(false);
    let expand = args.get("expand").and_then(Value::as_bool).unwrap_or(true);
    let as_of = match arg_str(args, "as_of") {
        Some(t) => chrono::DateTime::parse_from_rfc3339(&t)
            .map_err(|e| format!("as_of must be RFC 3339 (e.g. 2026-12-12T00:00:00Z): {e}"))?
            .with_timezone(&chrono::Utc),
        None => chrono::Utc::now(),
    };
    let readable = server.readable_spaces();
    let spaces: Vec<String> = match requested_spaces(args) {
        Some(wanted) => readable
            .iter()
            .filter(|s| wanted.contains(s))
            .cloned()
            .collect(),
        None => readable.clone(),
    };

    // key -> (fused score, item)
    let mut fused: BTreeMap<String, (f64, Value)> = BTreeMap::new();
    let mut add = |key: String, rank: usize, weight: f64, item: Value| {
        let entry = fused.entry(key).or_insert((0.0, item));
        entry.0 += weight / (RRF_K + rank as f64 + 1.0);
    };

    // (space, wiki, slug, uri) of direct page hits, best first, for expansion
    let mut seeds: Vec<(f64, String, String, String, String)> = Vec::new();
    for space in &spaces {
        let Some(wiki) = server.wiki_of_space(space) else {
            continue;
        };
        let engine = server.engine();
        let run = |q: &str| {
            crate::ops::search(
                &engine,
                &wiki,
                &crate::ops::SearchParams {
                    query: q,
                    type_filter: None,
                    no_excerpt: false,
                    top_k: Some(top_k),
                    include_sections: false,
                    cross_wiki: false,
                },
            )
        };
        // The page index uses tantivy's query syntax, which rejects input
        // such as `owner:Best` or an unbalanced quote. Agents send plain
        // text, so on a syntax error search the words alone instead of
        // silently dropping every page.
        let result = run(&query).or_else(|e| {
            let plain = plain_words(&query);
            if plain.is_empty() || plain == query {
                Err(e)
            } else {
                run(&plain)
            }
        });
        let result = match result {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(space = %space, error = %e, "brain_recall: page search failed");
                continue;
            }
        };
        for (rank, page) in result.results.iter().enumerate() {
            seeds.push((
                f64::from(page.score),
                space.clone(),
                wiki.clone(),
                page.slug.clone(),
                page.uri.clone(),
            ));
            add(
                format!("page:{}", page.uri),
                rank,
                1.0,
                page_item(space, page),
            );
        }
    }

    if expand && !seeds.is_empty() {
        seeds.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        let engine = server.engine();
        let mut rank = 0usize;
        for (_, space, wiki, slug, uri) in seeds.iter().take(GRAPH_SEEDS) {
            let Ok(links) = crate::ops::backlinks_for(&engine, wiki, slug) else {
                continue;
            };
            for link in links {
                let link_uri = format!("wiki://{wiki}/{}", link.slug);
                add(
                    format!("page:{link_uri}"),
                    rank,
                    GRAPH_WEIGHT,
                    serde_json::json!({
                        "kind": "page",
                        "space": space,
                        "uri": link_uri,
                        "title": link.title,
                        "source": {"type": "page", "uri": link_uri},
                        "via": {"links_to": uri},
                    }),
                );
                rank += 1;
            }
        }
    }

    if let Some(store) = &server.semantic_store {
        // P0.3: claims are filtered by space inside the query. A token
        // reads only its granted spaces; `spaces` narrows that further.
        // P1.7: only spaces that exist now (granted ∩ requested ∩ has a
        // wiki), so a space removed in the Console drops out of recall.
        let claim_spaces: Option<Vec<String>> = Some(spaces.clone());
        // Fetch extra so the valid-time filter does not starve the list.
        let hits = store
            .search_claims_in_spaces(&query, None, claim_spaces.as_deref(), top_k * 3)
            .map_err(|e| format!("{e}"))?;
        let mut rank = 0usize;
        for hit in &hits {
            let valid = hit.valid_at(as_of);
            if !valid && !history {
                continue;
            }
            add(
                format!("claim:{}", hit.claim_id),
                rank,
                1.0,
                claim_item(hit, valid),
            );
            rank += 1;
            if rank >= top_k {
                break;
            }
        }
    }

    let mut ranked: Vec<(f64, Value)> = fused.into_values().collect();
    ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    ranked.truncate(top_k);
    let results: Vec<Value> = ranked
        .into_iter()
        .map(|(score, mut item)| {
            item["score"] = serde_json::json!((score * 1e6).round() / 1e6);
            item
        })
        .collect();
    let payload = serde_json::json!({
        "query": query,
        "spaces": spaces,
        "as_of": as_of.to_rfc3339(),
        "history": history,
        "count": results.len(),
        "results": results,
    });
    let s = serde_json::to_string_pretty(&payload).map_err(|e| format!("{e}"))?;
    ok_text(s)
}

fn page_item(space: &str, page: &crate::search::PageRef) -> Value {
    serde_json::json!({
        "kind": "page",
        "space": space,
        "uri": page.uri,
        "title": page.title,
        "summary": page.summary,
        "snippet": page.excerpt.as_deref().or(page.summary.as_deref()).unwrap_or(""),
        "excerpt": page.excerpt,
        "source": {"type": "page", "uri": page.uri},
    })
}

fn claim_item(hit: &crate::semantic::ClaimSearchHit, valid: bool) -> Value {
    let value_text = match &hit.value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    serde_json::json!({
        "kind": "claim",
        "space": hit.space,
        "claim_id": hit.claim_id,
        "subject": hit.subject,
        "predicate": hit.predicate,
        "value": hit.value,
        "domain": hit.domain,
        "snippet": format!("{} {} {}", hit.subject, hit.predicate, value_text),
        "source": {"type": "claim", "claim_id": hit.claim_id},
        "valid_from": hit.valid_from,
        "valid_to": hit.valid_to,
        "valid_now": valid,
    })
}

/// `brain_propose {kind: "session_summary", summary, title?, session_id?,
/// space?}` (v2 P1.6): cap per token per day → secret filter → page Inbox.
/// `space` was resolved and checked by [`prepare_args`].
pub fn handle_session_summary(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    use crate::session_summary as ss;
    let Some(inbox) = &server.page_inbox else {
        return Err("session summaries need the page inbox (not enabled on this server)".to_owned());
    };
    let summary = arg_str_req(args, "summary")?;
    if summary.trim().is_empty() {
        return Err("summary must not be empty".to_owned());
    }
    if summary.len() > ss::MAX_SUMMARY_BYTES {
        return Err(format!(
            "summary is {} bytes; the limit is {}",
            summary.len(),
            ss::MAX_SUMMARY_BYTES
        ));
    }
    let space = arg_str(args, "space").unwrap_or_else(|| server.access().default_space.clone());
    server.require_space(&space)?;
    let wiki = server
        .wiki_of_space(&space)
        .ok_or_else(|| format!("space '{space}' has no wiki"))?;
    let label = server.access().label();
    let (clean, redacted) = ss::redact(&summary);
    let now = chrono::Utc::now();
    let session_id = arg_str(args, "session_id");
    let title = arg_str(args, "title")
        .map(|t| ss::redact(&t).0)
        .unwrap_or_else(|| format!("Session summary {}", now.format("%Y-%m-%d %H:%M UTC")));
    let short = uuid::Uuid::now_v7().simple().to_string();
    let uri = format!(
        "wiki://{wiki}/sessions/{}-{}",
        now.format("%Y-%m-%d-%H%M%S"),
        &short[short.len() - 6..]
    );
    let content = ss::page_content(&title, &clean, &label, session_id.as_deref());
    let cap = ss::daily_cap();
    match inbox
        .insert_capped(&label, &space, &wiki, &uri, &content, ss::REASON, cap)
        .map_err(|e| format!("{e}"))?
    {
        Ok(p) => {
            let payload = serde_json::json!({
                "status": "proposed",
                "proposal_id": p.proposal_id,
                "uri": p.uri,
                "space": p.space,
                "reason": ss::REASON,
                "redacted": redacted,
                "daily_cap": cap,
            });
            ok_text(serde_json::to_string_pretty(&payload).map_err(|e| format!("{e}"))?)
        }
        Err(count) => Err(format!(
            "daily cap reached: {label} already sent {count} session summaries today (UTC); the cap is {cap}"
        )),
    }
}

/// `brain_propose {kind: "procedure_run", uri, outcome, note?}` (v2 P2.1):
/// record one run of a procedure page and, when the runs call for it,
/// queue a promotion or demotion proposal. See [`crate::procedures`].
/// `space` and `wiki` were resolved and checked by [`prepare_args`].
pub fn handle_procedure_run(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    use crate::procedures as pr;
    let Some(inbox) = &server.page_inbox else {
        return Err("procedure runs need the page inbox (not enabled on this server)".to_owned());
    };
    let uri = arg_str_req(args, "uri")?;
    let wiki = arg_str_req(args, "wiki")?;
    let space = arg_str_req(args, "space")?;
    server.require_space(&space)?;
    let outcome = arg_str_req(args, "outcome")?.trim().to_ascii_lowercase();
    if outcome != "pass" && outcome != "fail" {
        return Err(format!("outcome must be \"pass\" or \"fail\", not '{outcome}'"));
    }
    let note = arg_str(args, "note").filter(|n| !n.trim().is_empty());
    if let Some(n) = &note
        && n.len() > pr::MAX_NOTE_BYTES
    {
        return Err(format!(
            "note is {} bytes; the limit is {}",
            n.len(),
            pr::MAX_NOTE_BYTES
        ));
    }
    let note = note.map(|n| crate::session_summary::redact(&n).0);
    let current = crate::page_inbox::current_page(&server.manager, &uri, &wiki)
        .ok_or_else(|| format!("no page {uri}"))?;
    if crate::page_inbox::page_type(&current).as_deref() != Some("procedure") {
        return Err(format!("{uri} is not a procedure page (type: procedure)"));
    }
    let label = server.access().label();
    // Recording the run, reading the counts, checking for a pending
    // proposal and queueing one happen as one step, so two runs reported at
    // the same moment cannot queue two promotions for the same page.
    static PROCEDURE_RUN_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    let _one_at_a_time = PROCEDURE_RUN_LOCK.lock();
    let counted = inbox
        .record_procedure_run(&label, &space, &wiki, &uri, &outcome, note.as_deref())
        .map_err(|e| format!("{e}"))?;
    let stats = inbox.procedure_stats(&uri).map_err(|e| format!("{e}"))?;
    let status = pr::page_status(&current).unwrap_or_else(|| "draft".to_owned());
    let threshold = pr::promote_at();
    let pending = inbox.has_pending(&uri).map_err(|e| format!("{e}"))?;

    let proposal = if pending {
        None
    } else if outcome == "pass" && status != "verified" && stats.passes_since_last_fail >= threshold {
        Some((
            pr::promoted_content(&current, stats.passes_since_last_fail, stats.last_pass.as_deref()),
            pr::PROMOTE_REASON,
        ))
    } else if outcome == "fail" && status == "verified" && counted {
        Some((
            pr::demoted_content(&current, stats.failures, stats.last_fail.as_deref()),
            pr::DEMOTE_REASON,
        ))
    } else {
        None
    };
    let proposal_id = match proposal {
        Some((content, reason)) => {
            let base = {
                use sha2::Digest;
                hex::encode(sha2::Sha256::digest(current.as_bytes()))
            };
            let p = inbox
                .insert_proposal(&label, &space, &wiki, &uri, &content, Some(&base), reason)
                .map_err(|e| format!("{e}"))?;
            Some((p.proposal_id, reason))
        }
        None => None,
    };
    let payload = serde_json::json!({
        "status": "recorded",
        "uri": uri,
        "space": space,
        "outcome": outcome,
        "counted": counted,
        "page_status": status,
        "passes_since_last_fail": stats.passes_since_last_fail,
        "promote_at": threshold,
        "failures": stats.failures,
        "pending_proposal": pending,
        "proposal_id": proposal_id.as_ref().map(|(id, _)| id),
        "proposal_reason": proposal_id.as_ref().map(|(_, r)| *r),
    });
    ok_text(serde_json::to_string_pretty(&payload).map_err(|e| format!("{e}"))?)
}

/// Frontmatter-only page for `brain_propose {uri, type?, title?}` without
/// `content` (replaces `wiki_content_new` for agents, which wrote to disk
/// without the write policy).
pub fn new_page_scaffold(uri: &str, page_type: &str, title: Option<&str>) -> Result<String, String> {
    if !page_type
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        || page_type.is_empty()
    {
        return Err(format!("invalid page type '{page_type}'"));
    }
    let slug_title = uri.trim_end_matches('/').rsplit('/').next().unwrap_or(uri);
    let title = title.unwrap_or(slug_title).replace('"', "'");
    Ok(format!(
        "---\ntitle: \"{title}\"\ntype: {page_type}\nstatus: draft\n---\n\n"
    ))
}

// ── page proposals (P0.4) ─────────────────────────────────────────────────────

fn page_actor(server: &McpServer) -> crate::page_inbox::Actor {
    crate::page_inbox::Actor {
        label: server.access().label(),
        is_admin: server.access().is_admin(),
    }
}

/// `brain_propose` with `uri` + `content`: route a page write through the
/// space policy. `space` and `wiki` were resolved and checked by
/// [`prepare_args`].
pub fn handle_page_propose(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let Some(inbox) = &server.page_inbox else {
        return Err("page writes are not enabled on this server (no page inbox)".to_owned());
    };
    let uri = arg_str_req(args, "uri")?;
    // P1.5 (from wiki_content_new): no `content` proposes a new page
    // scaffold of `type` (default concept), titled `title` or the slug.
    let content = match arg_str(args, "content") {
        Some(c) => c,
        None => new_page_scaffold(
            &uri,
            arg_str(args, "type").as_deref().unwrap_or("concept"),
            arg_str(args, "title").as_deref(),
        )?,
    };
    let wiki = match arg_str(args, "wiki") {
        Some(w) => w,
        None => page_wiki(server, &uri, None)?,
    };
    let space = arg_str(args, "space").unwrap_or_else(|| server.space_of_wiki(&wiki));
    server.require_space(&space)?;
    let uri = crate::ops::canonicalize_uri_for_content(&uri, &content);
    let policy = server.space_map().page_write(&space);
    let outcome = crate::page_inbox::submit_page_write(
        &server.manager,
        inbox,
        &page_actor(server),
        policy,
        &space,
        &wiki,
        &uri,
        &content,
    )
    .map_err(|e| format!("{e}"))?;
    let s = serde_json::to_string_pretty(&outcome).map_err(|e| format!("{e}"))?;
    ok_text(s)
}

/// `brain_confirm` with a page proposal id: approve (default) or reject.
/// Returns `None` when `proposal_id` is not a page proposal.
pub fn handle_page_confirm(
    server: &McpServer,
    proposal_id: &str,
    decision: &str,
) -> Option<ToolHandlerResult> {
    let inbox = server.page_inbox.as_ref()?;
    match inbox.get(proposal_id) {
        Ok(Some(_)) => {}
        Ok(None) => return None,
        Err(e) => return Some(Err(format!("{e}"))),
    }
    let actor = page_actor(server);
    let may = |space: &str| server.access().can_use_space(space);
    let result = match decision {
        "approve" => crate::page_inbox::approve_page(&server.manager, inbox, proposal_id, &actor, may),
        "reject" => crate::page_inbox::reject_page(inbox, proposal_id, &actor, may),
        other => return Some(Err(format!("decision must be approve or reject, not '{other}'"))),
    };
    Some(
        result
            .map_err(|e| format!("{e}"))
            .and_then(|v| ok_text(serde_json::to_string_pretty(&v).map_err(|e| format!("{e}"))?)),
    )
}

// ── claim approval by proposal_id (P0.5) ──────────────────────────────────────

/// `brain_confirm {proposal_id}` for a claim proposal: refuses the token
/// that proposed it (unless admin) and tokens without the claim's space.
pub fn handle_claim_confirm(
    server: &McpServer,
    args: &Map<String, Value>,
    proposal_id: &str,
    decision: &str,
) -> ToolHandlerResult {
    let Some(store) = &server.semantic_store else {
        return Err("unknown proposal_id".to_owned());
    };
    let id = uuid::Uuid::parse_str(proposal_id).map_err(|_| "unknown proposal_id".to_owned())?;
    let origin = store
        .proposal_origin(id)
        .map_err(|e| format!("{e}"))?
        .ok_or_else(|| "unknown proposal_id".to_owned())?;
    server.require_space(&origin.space)?;
    if origin.status.as_deref() != Some("proposed") {
        return Err(format!(
            "proposal {proposal_id} is no longer pending ({})",
            origin.status.as_deref().unwrap_or("unknown")
        ));
    }
    let ctx = server.brain_context(store)?;
    if origin.proposer_client_id == ctx.client_id() && !server.access().is_admin() {
        return Err("cannot approve your own proposal (only an admin may)".to_owned());
    }
    let operation_id =
        arg_str(args, "operation_id").unwrap_or_else(|| format!("{decision}:{proposal_id}"));
    let payload = if decision == "reject" {
        let outcome = store
            .reject_by_proposal_id(
                &ctx,
                crate::semantic::RejectByProposalIdCommand {
                    operation_id,
                    proposal_id: id,
                },
            )
            .map_err(|e| format!("{e}"))?;
        serde_json::json!({
            "event_seq": outcome.event.event_seq,
            "proposal_id": id,
            "space": origin.space,
            "status": "rejected",
        })
    } else {
        let outcome = store
            .confirm_by_proposal_id(
                &ctx,
                crate::semantic::ConfirmByProposalIdCommand {
                    operation_id,
                    proposal_id: id,
                },
            )
            .map_err(|e| format!("{e}"))?;
        serde_json::json!({
            "event_seq": outcome.event.event_seq,
            "claim_id": outcome.generated.claim_id,
            "proposal_id": id,
            "space": origin.space,
            "proposed_by": origin.proposer_label,
            "status": "confirmed",
        })
    };
    ok_text(serde_json::to_string_pretty(&payload).map_err(|e| format!("{e}"))?)
}

/// `brain_confirm {}`: pending page and claim proposals in the spaces the
/// caller may read, so an approver can find what waits.
/// Characters of a pending page's content shown by `brain_confirm {}`.
const PENDING_CONTENT_CHARS: usize = 8_000;

pub fn handle_pending_list(server: &McpServer) -> ToolHandlerResult {
    let mut pages = Vec::new();
    if let Some(inbox) = &server.page_inbox {
        for p in inbox.list_pending().map_err(|e| format!("{e}"))? {
            if server.access().can_use_space(&p.space) {
                // The approver sees what they approve (capped; the full
                // text is what gets written).
                let truncated = p.content.chars().count() > PENDING_CONTENT_CHARS;
                let content: String = p.content.chars().take(PENDING_CONTENT_CHARS).collect();
                pages.push(serde_json::json!({
                    "proposal_id": p.proposal_id,
                    "kind": "page",
                    "uri": p.uri,
                    "space": p.space,
                    "proposed_by": p.proposer,
                    "reason": p.reason,
                    "created_at": p.created_at,
                    "new_page": p.base_sha256.is_none(),
                    "content": content,
                    "content_truncated": truncated,
                }));
            }
        }
    }
    let mut claims = Vec::new();
    if let Some(store) = &server.semantic_store {
        for c in store.list_pending_proposals().map_err(|e| format!("{e}"))? {
            let space = c
                .space
                .clone()
                .unwrap_or_else(|| crate::semantic::DEFAULT_CLAIM_SPACE.to_owned());
            if server.access().can_use_space(&space) {
                claims.push(serde_json::json!({
                    "proposal_id": c.proposal_id,
                    "kind": "claim",
                    "subject": c.subject,
                    "predicate": c.predicate,
                    "value": c.value,
                    "space": space,
                    "submitted_at": c.submitted_at,
                }));
            }
        }
    }
    let payload = serde_json::json!({"pages": pages, "claims": claims});
    ok_text(serde_json::to_string_pretty(&payload).map_err(|e| format!("{e}"))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::{AccessPrincipal, PrincipalKind, SpaceGrant};

    fn token(scopes: &[Scope]) -> AccessPrincipal {
        AccessPrincipal {
            name: "t".to_owned(),
            kind: PrincipalKind::Token,
            scopes: scopes.iter().copied().collect(),
            spaces: SpaceGrant::Only(["personal".to_owned()].into_iter().collect()),
            default_space: "personal".to_owned(),
        }
    }

    fn visible(p: &AccessPrincipal) -> Vec<&'static str> {
        let mut v: Vec<&str> = super::super::tools::tool_list()
            .iter()
            .filter(|t| tool_visible(p, &t.name))
            .map(|t| {
                AGENT_TOOLS
                    .iter()
                    .find(|(n, _)| *n == t.name)
                    .map(|(n, _)| *n)
                    .unwrap_or("other")
            })
            .collect();
        v.sort();
        v
    }

    #[test]
    fn agent_tool_counts_match_design() {
        assert_eq!(visible(&token(&[Scope::Read, Scope::Propose])).len(), 6);
        assert_eq!(
            visible(&token(&[Scope::Read, Scope::Propose, Scope::Confirm])).len(),
            7
        );
        assert_eq!(visible(&token(&[Scope::Read])).len(), 4);
        let all = super::super::tools::tool_list().len();
        assert_eq!(visible(&token(&[Scope::Admin])).len(), all);
        assert_eq!(visible(&AccessPrincipal::owner("personal")).len(), all);
    }

    #[test]
    fn every_agent_tool_exists_in_the_tool_list() {
        let names: Vec<String> = super::super::tools::tool_list()
            .iter()
            .map(|t| t.name.to_string())
            .collect();
        for (tool, _) in AGENT_TOOLS {
            assert!(names.iter().any(|n| n == tool), "missing {tool}");
        }
    }
}
