use rmcp::model::Content;
use serde_json::{Map, Value};

use crate::git;
use crate::ops;
use crate::slug::{ReadTarget, WikiUri, resolve_read_target};

use super::McpServer;
use super::helpers::*;

fn sync_web_content(server: &McpServer, wiki_name: &str) -> Result<Option<usize>, String> {
    let (repo_root, wiki_root) = {
        let engine = server.engine();
        let space = engine.space(wiki_name).map_err(|e| format!("{e}"))?;
        (space.repo_root.clone(), space.wiki_root.clone())
    };
    let synced = crate::web::sync_installed_hugo_content(&repo_root, &wiki_root)
        .map_err(|e| format!("{e}"))?;
    if synced.is_some() {
        server.notify_web_refresh(wiki_name);
    }
    Ok(synced)
}

/// Layer 1 post-commit hook: incremental tantivy index update + Hugo web
/// content sync + web refresh notification, executed as one unit.
///
/// Called by handlers whose git commit has just succeeded (`handle_content_commit`,
/// and implicitly via `ops::ingest_with_redact` for the ingest path). Returns
/// the `UpdateReport` so the caller can surface `updated` / `deleted` counts in
/// its MCP response. `sync_web_content` already fires `notify_web_refresh`, so
/// callers do not need to notify separately.
///
/// The underlying `WikiEngine::refresh_index` → `index_manager.update` walks
/// both committed changes (vs `last_commit`) and uncommitted working-tree
/// changes, so this is safe to call after any write or commit. Idempotent: a
/// no-op when nothing has changed.
fn index_and_sync_after_commit(
    server: &McpServer,
    wiki_name: &str,
) -> Result<crate::index_manager::UpdateReport, String> {
    let report = ops::index_after_commit(&server.manager, wiki_name).map_err(|e| format!("{e}"))?;
    let _synced = sync_web_content(server, wiki_name)?;
    Ok(report)
}

// ── Ingest limit rejection (Task F2.3) ──────────────────────────────────────
//
// Ingest handlers run the size+rate gate (`McpServer::check_ingest_limits`)
// before touching the store. A rejection from that gate must:
//   1. Increment the `ingest_rejected_total{reason="size|rate"}` counter so
//      dashboards/alerts can see the rejection rate (the metrics facade is a
//      no-op when no recorder is installed).
//   2. Return a clear, code-prefixed error string. The string carries the
//      structured `WikiError` code prefix (`PAYLOAD_TOO_LARGE` /
//      `RATE_LIMITED`) so a structured-content-aware client can branch on it,
//      and includes the configured cap value so the operator message is
//      actionable. The error then surfaces through `tools::call`'s
//      `Ok(Err(msg))` arm as a normal MCP tool error.

/// Build a client-facing error message for an ingest-limit rejection AND bump
/// the `ingest_rejected_total` counter with the matching `reason` label.
fn ingest_limit_error_message(error: &WikiError, server: &McpServer) -> String {
    match error {
        WikiError::PayloadTooLarge => {
            metrics::counter!("ingest_rejected_total", "reason" => "size").increment(1);
            err_code(
                WikiError::PayloadTooLarge,
                format!(
                    "ingest rejected: source exceeds max bytes ({} bytes)",
                    server.ingest_max_source_bytes()
                ),
            )
        }
        WikiError::RateLimited => {
            metrics::counter!("ingest_rejected_total", "reason" => "rate").increment(1);
            let max = server
                .rate_limiter_max_per_minute()
                .map(|m| format!("{m}/min"))
                .unwrap_or_else(|| "configured cap".to_owned());
            err_code(
                WikiError::RateLimited,
                format!("ingest rejected: rate limit exceeded ({max})"),
            )
        }
        // Defensive — the gate only returns PayloadTooLarge / RateLimited.
        other => err_code(other.clone(), "ingest rejected".to_owned()),
    }
}

// ── Spaces ────────────────────────────────────────────────────────────────────

/// Handle `wiki_spaces_create` — create a new wiki repository and register it.
pub fn handle_spaces_create(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let path = arg_str_req(args, "path")?;
    let name = arg_str_req(args, "name")?;
    let description = arg_str(args, "description");
    let force = arg_bool(args, "force");
    let set_default = arg_bool(args, "set_default");
    let wiki_root = arg_str(args, "wiki_root");

    let config_path = {
        let engine = server.engine();
        engine.config_path.clone()
    };
    let report = ops::spaces_create(
        &std::path::PathBuf::from(&path),
        &name,
        description.as_deref(),
        force,
        set_default,
        &config_path,
        Some(&server.manager),
        wiki_root.as_deref(),
    )
    .map_err(|e| format!("{e}"))?;

    let json = serde_json::to_string_pretty(&serde_json::json!({
        "path": report.path,
        "name": report.name,
        "created": report.created,
        "registered": report.registered,
        "committed": report.committed,
    }))
    .map_err(|e| format!("{e}"))?;
    ok_text(json)
}

/// Handle `wiki_spaces_register` — register an existing wiki repository without creating files.
pub fn handle_spaces_register(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let path = arg_str_req(args, "path")?;
    let name = arg_str_req(args, "name")?;
    let description = arg_str(args, "description");
    let wiki_root = arg_str(args, "wiki_root");

    let config_path = {
        let engine = server.engine();
        engine.config_path.clone()
    };
    let report = ops::spaces_register(
        &std::path::PathBuf::from(&path),
        &name,
        description.as_deref(),
        wiki_root.as_deref(),
        &config_path,
        Some(&server.manager),
    )
    .map_err(|e| format!("{e}"))?;

    let json = serde_json::to_string_pretty(&serde_json::json!({
        "path": report.path,
        "name": report.name,
        "registered": report.registered,
    }))
    .map_err(|e| format!("{e}"))?;
    ok_text(json)
}

/// Handle `wiki_spaces_list` — list registered wiki spaces.
pub fn handle_spaces_list(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let engine = server.engine();
    let name = arg_str(args, "name");
    let entries = ops::spaces_list(&engine.config, name.as_deref());
    let s = serde_json::to_string_pretty(&entries).map_err(|e| format!("{e}"))?;
    ok_text(s)
}

/// Handle `wiki_spaces_remove` — unregister (and optionally delete) a wiki space.
pub fn handle_spaces_remove(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let name = arg_str_req(args, "name")?;
    let delete = arg_bool(args, "delete");
    let config_path = {
        let engine = server.engine();
        engine.config_path.clone()
    };
    ops::spaces_remove(&name, delete, &config_path, Some(&server.manager))
        .map_err(|e| format!("{e}"))?;
    ok_text(format!("Removed wiki \"{name}\""))
}

/// Handle `wiki_spaces_set_default` — set the default wiki space.
pub fn handle_spaces_set_default(
    server: &McpServer,
    args: &Map<String, Value>,
) -> ToolHandlerResult {
    let name = arg_str_req(args, "name")?;
    let config_path = {
        let engine = server.engine();
        engine.config_path.clone()
    };
    ops::spaces_set_default(&name, &config_path, Some(&server.manager))
        .map_err(|e| format!("{e}"))?;
    ok_text(format!("Default wiki set to \"{name}\""))
}

// ── Config ────────────────────────────────────────────────────────────────────

/// Handle `wiki_config` — get, set, or list configuration values.
pub fn handle_config(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let action = arg_str_req(args, "action")?;
    let engine = server.engine();
    let config_path = &engine.config_path;

    match action.as_str() {
        "list" => {
            let s = ops::config_list_global(config_path).map_err(|e| format!("{e}"))?;
            ok_text(s)
        }
        "get" => {
            let key = arg_str_req(args, "key")?;
            let val = ops::config_get(config_path, &key).map_err(|e| format!("{e}"))?;
            ok_text(format!("{key}: {val}"))
        }
        "set" => {
            let key = arg_str_req(args, "key")?;
            let value = arg_str_req(args, "value")?;
            let is_global = arg_bool(args, "global");
            let wiki_name = resolve_wiki_name(&engine, args)?;
            let msg = ops::config_set(config_path, &key, &value, is_global, Some(&wiki_name))
                .map_err(|e| format!("{e}"))?;
            ok_text(msg)
        }
        _ => Err(err_code(
            WikiError::InvalidUri,
            format!("unknown config action: {action}"),
        )),
    }
}

// ── Content ───────────────────────────────────────────────────────────────────

/// Handle `wiki_content_read` — read a page or list its co-located assets.
pub fn handle_content_read(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let uri = arg_str_req(args, "uri")?;
    let engine = server.engine();
    let wiki_flag = arg_str(args, "wiki");
    let no_frontmatter = arg_bool(args, "no_frontmatter");
    let list_assets = arg_bool(args, "list_assets");
    let include_backlinks = arg_bool(args, "backlinks");

    match ops::content_read(
        &engine,
        &uri,
        wiki_flag.as_deref(),
        no_frontmatter,
        list_assets,
    )
    .map_err(|e| format!("{e}"))?
    {
        ops::ContentReadResult::Page(content) => {
            if include_backlinks {
                let wiki_name = engine.resolve_wiki_name(wiki_flag.as_deref()).to_string();
                let (_entry, slug) = WikiUri::resolve(&uri, wiki_flag.as_deref(), &engine.config)
                    .map_err(|e| format!("{e}"))?;
                let backlinks = ops::backlinks_for(&engine, &wiki_name, slug.as_str())
                    .map_err(|e| format!("{e}"))?;
                let response = serde_json::json!({
                    "content": content,
                    "backlinks": backlinks,
                });
                let s = serde_json::to_string_pretty(&response).map_err(|e| format!("{e}"))?;
                ok_text(s)
            } else {
                ok_text(content)
            }
        }
        ops::ContentReadResult::Assets(assets) => ok_text(assets.join("\n")),
        ops::ContentReadResult::Binary => {
            Err("asset is binary — access it directly from the filesystem".into())
        }
    }
}

/// Handle `wiki_content_write` — write content to a wiki page by slug or URI.
pub fn handle_content_write(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let uri = arg_str_req(args, "uri")?;
    let content = arg_str_req(args, "content")?;
    // Default commit=true (the entire point of the merge). Default redact=false.
    let commit = args.get("commit").and_then(|v| v.as_bool()).unwrap_or(true);
    let redact = arg_bool(args, "redact");
    let wiki_flag = arg_str(args, "wiki");

    let (canonical_uri, wiki_name) = {
        let engine = server.engine();
        let wiki_name = engine.resolve_wiki_name(wiki_flag.as_deref()).to_string();
        let canonical_uri = ops::canonicalize_uri_for_content(&uri, &content);
        (canonical_uri, wiki_name)
    };

    let result = {
        let engine = server.engine();
        ops::content_write(
            &engine,
            &server.manager,
            &canonical_uri,
            wiki_flag.as_deref(),
            &content,
            commit,
            redact,
        )
        .map_err(|e| format!("{e}"))?
    };

    // sync_web_content is part of the commit=true path (ingest already
    // refreshed the index). When commit=false, nothing has changed in the
    // durable layer, so there is nothing to sync.
    let web_content_synced = if commit {
        sync_web_content(server, &wiki_name)?
    } else {
        None
    };

    // Fold any Hugo mirror changes written by `sync_web_content` into the
    // durable layer. Without this, the working tree is left dirty under
    // `site/content/` and the next `wiki_ingest` (whose auto_commit does a
    // full-tree `git add -A`) would sweep those mirror files into an
    // unrelated commit — breaking the "write then ingest is idempotent"
    // contract. The mirror commit is a derived/durability commit; the final
    // HEAD (returned as `commit_sha`) is what callers and tests reason about.
    //
    // We use the full-tree `git::commit` (not `commit_paths`) because the
    // mirror may add new files under nested directories (`site/content/...`)
    // and `commit_paths` cannot stage a directory in one call. The wiki page
    // itself was already committed by `ops::content_write`'s ingest step, so
    // the only uncommitted work the full-tree commit can pick up here is the
    // mirror sync. If nothing changed, `git::commit` returns empty and we
    // keep the original `commit_sha`.
    let commit_sha = if commit && web_content_synced.is_some() {
        let repo_root = {
            let engine = server.engine();
            let space = engine.space(&wiki_name).map_err(|e| format!("{e}"))?;
            space.repo_root.clone()
        };
        let mirror_sha = git::commit(
            &repo_root,
            &format!("content_write: sync site mirror for {}", result.slug),
        )
        .map_err(|e| format!("{e}"))?;
        if mirror_sha.is_empty() {
            // Mirror sync reported a change but git saw no tree delta (e.g.
            // the mirror files were already current). Keep the wiki-page sha.
            result.commit_sha.clone()
        } else {
            Some(mirror_sha)
        }
    } else {
        result.commit_sha.clone()
    };

    // content_write emits two commits per write: the page ingest (reindexed by
    // ingest()'s internal refresh_index) and a separate "sync site mirror"
    // commit. That second commit advances HEAD without touching any wiki
    // content, so the index's recorded commit pointer — still the ingest sha —
    // now lags HEAD and `status()` would flag the index stale. Re-run the
    // incremental update so state.toml.commit catches up to HEAD: update() sees
    // no wiki delta (mirror files live under site/, outside wiki_root) and just
    // advances the pointer. Errors are non-fatal here — the write already
    // succeeded; staleness is a cosmetic/self-healing concern.
    if commit && commit_sha != result.commit_sha {
        let _ = server.manager.refresh_index(&wiki_name);
    }

    let response = serde_json::json!({
        "bytes_written": result.bytes_written,
        "path": result.path,
        "slug": result.slug,
        "uri": format!("wiki://{}/{}", wiki_name, result.slug),
        "canonicalized_from": if canonical_uri != uri { Some(uri) } else { None },
        "commit": commit,
        "commit_sha": commit_sha,
        "index_updated": result.index_report.as_ref().map(|r| r.updated).unwrap_or(0),
        "index_deleted": result.index_report.as_ref().map(|r| r.deleted).unwrap_or(0),
        "web_content_synced": web_content_synced,
    });
    let s = serde_json::to_string_pretty(&response).map_err(|e| format!("{e}"))?;
    ok_text(s)
}

/// Handle `wiki_content_new` — create a new page or section with scaffolded frontmatter.
pub fn handle_content_new(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let uri = arg_str_req(args, "uri")?;
    let section = arg_bool(args, "section");
    let bundle = arg_bool(args, "bundle");
    let name = arg_str(args, "name");
    let type_ = arg_str(args, "type");

    let engine = server.engine();
    let wiki_flag = arg_str(args, "wiki");
    let wiki_name = engine.resolve_wiki_name(wiki_flag.as_deref()).to_string();
    let canonical_uri = if section {
        uri.clone()
    } else {
        ops::canonicalize_uri_for_type(&uri, type_.as_deref().or(Some("concept")))
    };

    let result = ops::content_new(
        &engine,
        &canonical_uri,
        wiki_flag.as_deref(),
        section,
        bundle,
        name.as_deref(),
        type_.as_deref(),
    )
    .map_err(|e| format!("{e}"))?;
    drop(engine);
    let web_content_synced = sync_web_content(server, &wiki_name)?;
    let s = serde_json::to_string_pretty(&serde_json::json!({
        "uri":       result.uri,
        "slug":      result.slug,
        "path":      result.path,
        "wiki_root": result.wiki_root,
        "bundle":    result.bundle,
        "canonicalized_from": if canonical_uri != uri { Some(uri) } else { None },
        "web_content_synced": web_content_synced,
    }))
    .map_err(|e| format!("{e}"))?;
    ok_text(s)
}

/// Handle `wiki_resolve` — resolve a slug or URI to its filesystem path.
pub fn handle_resolve(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let uri = arg_str_req(args, "uri")?;
    let engine = server.engine();
    let wiki_flag = arg_str(args, "wiki");

    let (entry, slug) =
        WikiUri::resolve(&uri, wiki_flag.as_deref(), &engine.config).map_err(|e| format!("{e}"))?;
    let wiki_root = engine
        .space(&entry.name)
        .map(|s| s.wiki_root.clone())
        .unwrap_or_else(|_| std::path::PathBuf::from(&entry.path).join("wiki"));

    let (path, exists, bundle) = match resolve_read_target(slug.as_str(), &wiki_root) {
        Ok(ReadTarget::Page(p)) => {
            let bundle = p.ends_with("index.md");
            (p, true, bundle)
        }
        _ => {
            let p = wiki_root.join(format!("{}.md", slug.as_str()));
            (p, false, false)
        }
    };

    let s = serde_json::to_string_pretty(&serde_json::json!({
        "slug":      slug.as_str(),
        "wiki":      entry.name,
        "wiki_root": wiki_root,
        "path":      path,
        "exists":    exists,
        "bundle":    bundle,
    }))
    .map_err(|e| format!("{e}"))?;
    ok_text(s)
}

/// Handle `wiki_content_commit` — commit pending changes to git.
///
/// After the commit succeeds this fires the Layer 1 post-commit hook
/// (`index_and_sync_after_commit`): an incremental tantivy index update so
/// `wiki_search` reflects the new pages without a manual `wiki_index_rebuild`,
/// plus a Hugo web content sync + web refresh notification so the Console UI
/// catches up. The index update is non-fatal — a failure is surfaced in the
/// response as `index_updated: 0` with a warning log, and the watcher (Layer 2)
/// or `auto_rebuild` (Layer 3) will recover on their own schedule.
pub fn handle_content_commit(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let (wiki_name, message, slugs, all) = {
        let engine = server.engine();
        let wiki_name = resolve_wiki_name(&engine, args)?.to_string();
        let message = arg_str(args, "message");
        let slugs: Vec<String> = arg_str(args, "slugs")
            .map(|s| s.split(',').map(|s| s.trim().to_string()).collect())
            .unwrap_or_default();
        let all = slugs.is_empty();
        (wiki_name, message, slugs, all)
    };

    // Commit first — the index update is git-diff based and benefits from the
    // new HEAD existing (it also picks up uncommitted working-tree changes).
    let hash = {
        let engine = server.engine();
        ops::content_commit(&engine, &wiki_name, &slugs, all, message.as_deref())
            .map_err(|e| format!("{e}"))?
    };

    // Layer 1: refresh index + sync web + notify. Non-fatal — see fn doc.
    let index_report = match index_and_sync_after_commit(server, &wiki_name) {
        Ok(report) => Some(report),
        Err(e) => {
            tracing::warn!(wiki = %wiki_name, error = %e, "post-commit index update failed");
            None
        }
    };

    let response = serde_json::json!({
        "commit": hash,
        "index_updated": index_report.as_ref().map(|r| r.updated).unwrap_or(0),
        "index_deleted": index_report.as_ref().map(|r| r.deleted).unwrap_or(0),
    });
    let s = serde_json::to_string_pretty(&response).map_err(|e| format!("{e}"))?;
    ok_text(s)
}

// ── Search ────────────────────────────────────────────────────────────────────

/// Handle `wiki_search` — BM25 full-text search across a wiki.
pub fn handle_search(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let query = arg_str_req(args, "query")?;
    let cross_wiki = arg_bool(args, "cross_wiki");
    let format = arg_str(args, "format");
    let engine = server.engine();
    let wiki_name = resolve_wiki_name(&engine, args)?;

    let results = ops::search(
        &engine,
        &wiki_name,
        &ops::SearchParams {
            query: &query,
            type_filter: arg_str(args, "type").as_deref(),
            no_excerpt: format.as_deref() == Some("llms") || arg_bool(args, "no_excerpt"),
            top_k: arg_usize(args, "top_k"),
            include_sections: arg_bool(args, "include_sections"),
            cross_wiki,
        },
    )
    .map_err(|e| format!("{e}"))?;

    if format.as_deref() == Some("llms") {
        ok_text(crate::search::render_search_llms(&results))
    } else {
        let s = serde_json::to_string_pretty(&results).map_err(|e| format!("{e}"))?;
        ok_text(s)
    }
}

// ── Brain Blueprint Read Tier ────────────────────────────────────────────────

/// Handle `profile_get` — read active profile pages, optionally filtered by section.
pub fn handle_profile_get(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let engine = server.engine();
    let wiki_name = resolve_wiki_name(&engine, args)?;
    let section = arg_str(args, "section");

    let result = ops::list(
        &engine,
        &wiki_name,
        Some("profile"),
        Some("active"),
        1,
        Some(100),
    )
    .map_err(|e| format!("{e}"))?;

    let mut pages = Vec::new();
    for page in result.pages {
        let read = ops::content_read(&engine, &page.slug, Some(&wiki_name), false, false)
            .map_err(|e| format!("{e}"))?;
        let ops::ContentReadResult::Page(content) = read else {
            continue;
        };
        let parsed = crate::frontmatter::parse(&content);
        if let Some(ref wanted) = section {
            let actual = parsed
                .frontmatter
                .get("section")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if actual != wanted {
                continue;
            }
        }
        pages.push(serde_json::json!({
            "slug": page.slug,
            "uri": page.uri,
            "title": page.title,
            "section": parsed.frontmatter.get("section").and_then(|v| v.as_str()),
            "priority": parsed.frontmatter.get("priority").and_then(|v| v.as_str()),
            "content": content,
        }));
    }

    let response = serde_json::json!({
        "section": section,
        "pages": pages,
    });
    let s = serde_json::to_string_pretty(&response).map_err(|e| format!("{e}"))?;
    ok_text(s)
}

/// Handle `semantic_search` — blueprint alias over the current BM25 search.
pub fn handle_semantic_search(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    handle_search(server, args)
}

/// Handle `semantic_get` — blueprint alias over content read with backlinks.
pub fn handle_semantic_get(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let mut mapped = args.clone();
    if let Some(page_id) = mapped.remove("page_id") {
        mapped.insert("uri".to_string(), page_id);
    }
    if let Some(with_backlinks) = mapped.remove("with_backlinks") {
        mapped.insert("backlinks".to_string(), with_backlinks);
    }
    handle_content_read(server, &mapped)
}

/// Handle `procedural_find` — search verified/draft procedure runbooks by intent.
pub fn handle_procedural_find(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let intent = arg_str_req(args, "intent")?;
    let query = match arg_str(args, "context") {
        Some(context) if !context.trim().is_empty() => format!("{intent}\n{context}"),
        _ => intent,
    };

    let mut mapped = args.clone();
    mapped.insert("query".to_string(), Value::String(query));
    mapped.insert("type".to_string(), Value::String("procedure".to_string()));
    mapped.remove("intent");
    mapped.remove("context");
    handle_search(server, &mapped)
}

/// Handle `procedural_get` — read a procedure runbook.
pub fn handle_procedural_get(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let mut mapped = args.clone();
    if let Some(proc_id) = mapped.remove("proc_id") {
        mapped.insert("uri".to_string(), proc_id);
    }
    handle_content_read(server, &mapped)
}

/// Handle `graph_neighbors` — blueprint alias over graph build.
pub fn handle_graph_neighbors(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let mut mapped = args.clone();
    if let Some(page_id) = mapped.remove("page_id") {
        mapped.insert("root".to_string(), page_id);
    }
    if let Some(edge_types) = mapped.remove("edge_types") {
        mapped.insert("relation".to_string(), edge_types);
    }
    mapped.insert("format".to_string(), Value::String("llms".to_string()));
    handle_graph(server, &mapped)
}

/// Handle `audit_history` — blueprint alias over git page history.
pub fn handle_audit_history(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let mut mapped = args.clone();
    if let Some(path) = mapped.remove("path") {
        mapped.insert("slug".to_string(), path);
    }
    handle_history(server, &mapped)
}

// ── List ──────────────────────────────────────────────────────────────────────

/// Handle `wiki_list` — paginated page listing with optional type/status filters.
pub fn handle_list(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let engine = server.engine();
    let wiki_name = resolve_wiki_name(&engine, args)?;
    let format = arg_str(args, "format");

    let result = ops::list(
        &engine,
        &wiki_name,
        arg_str(args, "type").as_deref(),
        arg_str(args, "status").as_deref(),
        arg_usize(args, "page").unwrap_or(1),
        arg_usize(args, "page_size"),
    )
    .map_err(|e| format!("{e}"))?;

    if format.as_deref() == Some("llms") {
        ok_text(crate::search::render_list_llms(&result))
    } else {
        let s = serde_json::to_string_pretty(&result).map_err(|e| format!("{e}"))?;
        ok_text(s)
    }
}

// ── Ingest ────────────────────────────────────────────────────────────────────

/// Handle `wiki_ingest` — validate, redact, commit, and index files in the wiki tree.
pub fn handle_ingest(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let path = arg_str_req(args, "path")?;
    let dry_run = arg_bool(args, "dry_run");
    let redact = arg_bool(args, "redact");

    // Task F2.3: rate-limit only. `wiki_ingest` operates on a directory tree
    // (potentially many files); the per-source byte cap is sized for a single
    // document source and would be wrong to apply to a multi-file ingest, so
    // we pass `0` to skip the size check while still consuming a rate bucket.
    // The gate is a no-op when no limiter is attached (legacy/test path).
    server
        .check_ingest_limits(0)
        .map_err(|e| ingest_limit_error_message(&e, server))?;

    // Read path: ingest (ops handles WikiEngine mutation internally)
    let (report, wiki_name, notify_uris) = {
        let engine = server.engine();
        let wiki_name = resolve_wiki_name(&engine, args)?;

        let report =
            ops::ingest_with_redact(&engine, &server.manager, &path, dry_run, redact, &wiki_name)
                .map_err(|e| format!("{e}"))?;

        let notify_uris = if !dry_run {
            let space = engine.space(&wiki_name).map_err(|e| format!("{e}"))?;
            let ingest_path = space.wiki_root.join(&path);
            collect_page_uris(&ingest_path, &space.wiki_root, &wiki_name)
        } else {
            vec![]
        };

        (report, wiki_name, notify_uris)
    };

    let web_content_synced = if !dry_run {
        sync_web_content(server, &wiki_name)?
    } else {
        None
    };
    let mut value = serde_json::to_value(&report).map_err(|e| format!("{e}"))?;
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "web_content_synced".to_string(),
            serde_json::to_value(web_content_synced).map_err(|e| format!("{e}"))?,
        );
    }
    let s = serde_json::to_string_pretty(&value).map_err(|e| format!("{e}"))?;
    Ok((vec![Content::text(s)], notify_uris))
}

// ── Index ─────────────────────────────────────────────────────────────────────

/// Handle `wiki_index_rebuild` — rebuild the tantivy search index from scratch.
pub fn handle_index_rebuild(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let wiki_name = {
        let engine = server.engine();
        resolve_wiki_name(&engine, args)?
    };

    let report = ops::index_rebuild(&server.manager, &wiki_name).map_err(|e| format!("{e}"))?;
    let web_content_synced = sync_web_content(server, &wiki_name)?;

    // Non-fatal: refresh the graph snapshot after index rebuild.
    {
        let engine = server.engine();
        if let Ok(space) = engine.space(&wiki_name) {
            let current_gen = space.index_manager.generation();
            if let Ok(searcher) = space.index_manager.searcher()
                && let Err(e) = space.graph_cache.rebuild(current_gen, || {
                    crate::graph::build_graph(
                        &searcher,
                        &space.index_schema,
                        &crate::graph::GraphFilter::default(),
                        &space.type_registry,
                    )
                })
            {
                tracing::error!(wiki = %wiki_name, error = %e, "graph cache rebuild failed");
            }
        }
    }

    let mut value = serde_json::to_value(&report).map_err(|e| format!("{e}"))?;
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "web_content_synced".to_string(),
            serde_json::to_value(web_content_synced).map_err(|e| format!("{e}"))?,
        );
    }
    let s = serde_json::to_string_pretty(&value).map_err(|e| format!("{e}"))?;
    ok_text(s)
}

/// Handle `wiki_index_status` — report health and staleness of the search index.
pub fn handle_index_status(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let engine = server.engine();
    let wiki_name = resolve_wiki_name(&engine, args)?;

    let status = ops::index_status(&engine, &wiki_name).map_err(|e| format!("{e}"))?;
    let s = serde_json::to_string_pretty(&status).map_err(|e| format!("{e}"))?;
    ok_text(s)
}

// ── Graph ─────────────────────────────────────────────────────────────────────

/// Handle `wiki_graph` — build and render the concept graph.
pub fn handle_graph(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let engine = server.engine();
    let wiki_name = resolve_wiki_name(&engine, args)?;

    let result = ops::graph_build(
        &engine,
        &wiki_name,
        &ops::GraphParams {
            format: arg_str(args, "format").as_deref(),
            root: arg_str(args, "root"),
            depth: arg_usize(args, "depth"),
            type_filter: arg_str(args, "type").as_deref(),
            relation: arg_str(args, "relation"),
            output: arg_str(args, "output").as_deref(),
            cross_wiki: arg_bool(args, "cross_wiki"),
        },
    )
    .map_err(|e| format!("{e}"))?;

    ok_text(result.rendered)
}

// ── History ───────────────────────────────────────────────────────────────────

/// Handle `wiki_history` — return git commit history for a page slug.
pub fn handle_history(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let slug = arg_str_req(args, "slug")?;
    let limit = arg_usize(args, "limit");
    let follow = args.get("follow").and_then(|v| v.as_bool());
    let wiki_flag = arg_str(args, "wiki");

    let engine = server.engine();
    let result = ops::history(&engine, &slug, wiki_flag.as_deref(), limit, follow)
        .map_err(|e| format!("{e}"))?;
    let s = serde_json::to_string_pretty(&result).map_err(|e| format!("{e}"))?;
    ok_text(s)
}

/// Handle `wiki_stats` — return aggregate health and coverage stats for a wiki.
pub fn handle_stats(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let engine = server.engine();
    let wiki_name = resolve_wiki_name(&engine, args)?;
    let result = ops::stats(&engine, &wiki_name).map_err(|e| format!("{e}"))?;
    let s = serde_json::to_string_pretty(&result).map_err(|e| format!("{e}"))?;
    ok_text(s)
}

/// Handle `wiki_lint` — run deterministic lint rules and return findings.
pub fn handle_lint(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let engine = server.engine();
    let wiki_name = resolve_wiki_name(&engine, args)?;
    let rules = arg_str(args, "rules");
    let severity = arg_str(args, "severity");
    let result = ops::run_lint(&engine, &wiki_name, rules.as_deref(), severity.as_deref())
        .map_err(|e| format!("{e}"))?;
    let s = serde_json::to_string_pretty(&result).map_err(|e| format!("{e}"))?;
    ok_text(s)
}

/// Handle `wiki_suggest` — suggest related pages to link from a given slug.
pub fn handle_suggest(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let slug = arg_str_req(args, "slug")?;
    let limit = arg_usize(args, "limit");
    let wiki_flag = arg_str(args, "wiki");
    let engine = server.engine();
    let result =
        ops::suggest(&engine, &slug, wiki_flag.as_deref(), limit).map_err(|e| format!("{e}"))?;
    let s = serde_json::to_string_pretty(&result).map_err(|e| format!("{e}"))?;
    ok_text(s)
}

/// Handle `wiki_schema` — list, show, add, remove, or validate type schemas.
pub fn handle_schema(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let action = arg_str(args, "action").ok_or("action is required")?;
    let engine = server.engine();
    let wiki_name = resolve_wiki_name(&engine, args)?;

    match action.as_str() {
        "list" => {
            let entries = ops::schema_list(&engine, &wiki_name).map_err(|e| format!("{e}"))?;
            let s = serde_json::to_string_pretty(&entries).map_err(|e| format!("{e}"))?;
            ok_text(s)
        }
        "show" => {
            let type_name = arg_str(args, "type").ok_or("type is required for show")?;
            let template = args
                .get("template")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if template {
                let tmpl = ops::schema_show_template(&engine, &wiki_name, &type_name)
                    .map_err(|e| format!("{e}"))?;
                ok_text(tmpl)
            } else {
                let content = ops::schema_show(&engine, &wiki_name, &type_name)
                    .map_err(|e| format!("{e}"))?;
                ok_text(content)
            }
        }
        "add" => {
            let type_name = arg_str(args, "type").ok_or("type is required for add")?;
            let schema_path =
                arg_str(args, "schema_path").ok_or("schema_path is required for add")?;
            let msg = ops::schema_add(
                &engine,
                &wiki_name,
                &type_name,
                std::path::Path::new(&schema_path),
            )
            .map_err(|e| format!("{e}"))?;
            ok_text(msg)
        }
        "remove" => {
            let type_name = arg_str(args, "type").ok_or("type is required for remove")?;
            let delete = args
                .get("delete")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let delete_pages = args
                .get("delete_pages")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let dry_run = args
                .get("dry_run")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            drop(engine);
            let report = ops::schema_remove(
                &server.manager,
                &wiki_name,
                &type_name,
                delete,
                delete_pages,
                dry_run,
            )
            .map_err(|e| format!("{e}"))?;
            let s = serde_json::to_string_pretty(&report).map_err(|e| format!("{e}"))?;
            ok_text(s)
        }
        "validate" => {
            let type_name = arg_str(args, "type");
            let issues = ops::schema_validate(&engine, &wiki_name, type_name.as_deref())
                .map_err(|e| format!("{e}"))?;
            if issues.is_empty() {
                ok_text("ok".to_string())
            } else {
                ok_text(issues.join("\n"))
            }
        }
        _ => Err(err_code(
            WikiError::InvalidUri,
            format!("unknown action: {action}"),
        )),
    }
}

// ── Export ────────────────────────────────────────────────────────────────────

/// Handle `wiki_export` — export the full wiki to llms.txt, llms-full, or JSON.
pub fn handle_export(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let wiki = arg_str_req(args, "wiki")?;
    let engine = server.engine();

    let format = ops::ExportFormat::parse(arg_str(args, "format").as_deref().unwrap_or("llms-txt"));
    let include_archived = arg_str(args, "status").as_deref() == Some("all");

    let report = ops::export(
        &engine,
        &ops::ExportOptions {
            wiki: wiki.clone(),
            path: arg_str(args, "path"),
            format,
            include_archived,
        },
    )
    .map_err(|e| format!("{e}"))?;

    let s = serde_json::to_string_pretty(&report).map_err(|e| format!("{e}"))?;
    ok_text(s)
}

// ── brain_* semantic tool handlers (Phase C Task C1) ─────────────────────────

pub fn handle_brain_status(server: &McpServer, _args: &Map<String, Value>) -> ToolHandlerResult {
    let Some(store) = &server.semantic_store else {
        return Err("brain not initialized — no SemanticStore attached".to_owned());
    };
    let head = store.ledger_head().map_err(|e| format!("{e}"))?;
    let claims = store
        .all_claims_current(head, chrono::Utc::now())
        .map_err(|e| format!("{e}"))?;
    // v2 P0.3: count only claims in spaces the caller may read.
    let active_claims = if server.claim_read_filter().is_none() {
        claims.active.len()
    } else {
        let spaces = store.claim_spaces().map_err(|e| format!("{e}"))?;
        claims
            .active
            .iter()
            .filter(|c| {
                let space = spaces
                    .get(&c.claim_id)
                    .map(String::as_str)
                    .unwrap_or(crate::semantic::DEFAULT_CLAIM_SPACE);
                server.can_read_claim_space(space)
            })
            .count()
    };
    let payload = serde_json::json!({
        "ledger_head": head,
        "active_claims": active_claims,
        "schema_version": store.schema_version(),
        "status": "healthy",
    });
    let s = serde_json::to_string_pretty(&payload).map_err(|e| format!("{e}"))?;
    ok_text(s)
}

pub fn handle_brain_search(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let Some(store) = &server.semantic_store else {
        return Err("brain not initialized".to_owned());
    };
    let query = arg_str_req(args, "query")?;
    let domain = arg_str(args, "domain");
    let top_k = arg_usize(args, "top_k").unwrap_or(10);

    // Delegate to FTS5-backed search. `search_claims` turns the query into
    // literal terms itself (see `claim_query_plan`), so it is passed as is.
    // v2 P0.3: never return claims from spaces the caller does not hold.
    let spaces: Option<Vec<String>> = match (server.claim_read_filter(), arg_str(args, "space")) {
        (None, None) => None,
        (None, Some(one)) => Some(vec![one]),
        (Some(granted), None) => Some(granted),
        (Some(granted), Some(one)) => Some(granted.into_iter().filter(|s| *s == one).collect()),
    };
    let hits = store
        .search_claims_in_spaces(&query, domain.as_deref(), spaces.as_deref(), top_k)
        .map_err(|e| format!("{e}"))?;

    let payload = serde_json::json!({
        "query": query,
        "count": hits.len(),
        "results": hits.iter().map(|h| serde_json::json!({
            "claim_id": h.claim_id,
            "subject": h.subject,
            "predicate": h.predicate,
            "value": h.value,
            "domain": h.domain,
            "space": h.space,
            "score": h.score,
        })).collect::<Vec<_>>(),
    });
    let s = serde_json::to_string_pretty(&payload).map_err(|e| format!("{e}"))?;
    ok_text(s)
}

pub fn handle_brain_get(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    // v2: `uri` reads one page (space already checked by `v2::prepare_args`).
    if let Some(uri) = arg_str(args, "uri") {
        let wiki = super::v2::page_wiki(server, &uri, arg_str(args, "wiki").as_deref())?;
        let space = server.space_of_wiki(&wiki);
        let engine = server.engine();
        let read = ops::content_read(&engine, &uri, Some(&wiki), false, false)
            .map_err(|e| format!("{e}"))?;
        let ops::ContentReadResult::Page(content) = read else {
            return Err(format!("{uri} is not a page"));
        };
        let mut payload = serde_json::json!({
            "uri": uri,
            "space": space,
            "content": content,
        });
        // P1.5 (from semantic_get / wiki_content_read): pages linking here.
        if arg_bool(args, "backlinks") || arg_bool(args, "with_backlinks") {
            let (_entry, slug) = WikiUri::resolve(&uri, Some(&wiki), &engine.config)
                .map_err(|e| format!("{e}"))?;
            let links = ops::backlinks_for(&engine, &wiki, slug.as_str())
                .map_err(|e| format!("{e}"))?;
            payload["backlinks"] = serde_json::json!(
                links
                    .iter()
                    .map(|l| serde_json::json!({
                        "uri": format!("wiki://{wiki}/{}", l.slug),
                        "title": l.title,
                    }))
                    .collect::<Vec<_>>()
            );
        }
        let s = serde_json::to_string_pretty(&payload).map_err(|e| format!("{e}"))?;
        return ok_text(s);
    }
    let Some(store) = &server.semantic_store else {
        return Err("brain not initialized".to_owned());
    };
    // P1.5: one claim by id.
    if let Some(id) = arg_str(args, "id") {
        let claim_id = uuid::Uuid::parse_str(&id).map_err(|_| format!("'{id}' is not a claim id"))?;
        let head = store.ledger_head().map_err(|e| format!("{e}"))?;
        let claims = store
            .all_claims_current(head, chrono::Utc::now())
            .map_err(|e| format!("{e}"))?;
        let spaces = store.claim_spaces().map_err(|e| format!("{e}"))?;
        let space = spaces
            .get(&claim_id)
            .cloned()
            .unwrap_or_else(|| crate::semantic::DEFAULT_CLAIM_SPACE.to_owned());
        let found = claims
            .active
            .iter()
            .find(|c| c.claim_id == claim_id)
            .filter(|_| server.can_read_claim_space(&space))
            .ok_or_else(|| format!("no current claim {id} in your spaces"))?;
        let payload = serde_json::json!({
            "claim_id": found.claim_id,
            "subject": found.subject,
            "predicate": found.predicate,
            "value": found.value,
            "domain": found.domain,
            "space": space,
            "kind": found.claim_kind,
            "origin": format!("{:?}", found.origin),
            "provenance": found.provenance_kind,
            "entity_id": found.entity_id,
            "confidence": found.confidence_basis_points as f64 / 10_000.0,
        });
        let s = serde_json::to_string_pretty(&payload).map_err(|e| format!("{e}"))?;
        return ok_text(s);
    }
    let subject = arg_str(args, "subject")
        .ok_or_else(|| "one of id, subject or uri is required".to_owned())?;
    let domain_filter = arg_str(args, "domain");

    let head = store.ledger_head().map_err(|e| format!("{e}"))?;
    let claims = store
        .all_claims_current(head, chrono::Utc::now())
        .map_err(|e| format!("{e}"))?;

    // v2 P0.3: keep only claims in spaces the caller may read.
    let spaces = store.claim_spaces().map_err(|e| format!("{e}"))?;
    let space_of = |id: &uuid::Uuid| {
        spaces
            .get(id)
            .cloned()
            .unwrap_or_else(|| crate::semantic::DEFAULT_CLAIM_SPACE.to_owned())
    };
    let results: Vec<serde_json::Value> = claims
        .active
        .iter()
        .filter(|c| {
            if let Some(ref d) = domain_filter
                && c.domain != *d
            {
                return false;
            }
            c.subject == subject && server.can_read_claim_space(&space_of(&c.claim_id))
        })
        .map(|c| {
            serde_json::json!({
                "claim_id": c.claim_id,
                "subject": c.subject,
                "predicate": c.predicate,
                "value": c.value,
                "domain": c.domain,
                "space": space_of(&c.claim_id),
                "kind": c.claim_kind,
                "origin": format!("{:?}", c.origin),
                "provenance": c.provenance_kind,
                "entity_id": c.entity_id,
                "confidence": c.confidence_basis_points as f64 / 10_000.0,
            })
        })
        .collect();

    let payload = serde_json::json!({
        "subject": subject,
        "count": results.len(),
        "claims": results,
    });
    let s = serde_json::to_string_pretty(&payload).map_err(|e| format!("{e}"))?;
    ok_text(s)
}

// ── brain_ingest_source (Task D3) ────────────────────────────────────────────

/// Handle `brain_ingest_source` — quarantine a URL/file/text source, chunked
/// on paragraph boundaries, one capture per chunk (Task D3). Each chunk is
/// its own captured object, so an extraction proposal's evidence span can
/// only ever mean "this whole capture" — exact by construction, no partial
/// byte-range plumbing needed at the store layer.
///
/// `url` goes through [`crate::source_ingest::fetch_url`] (SSRF-guarded:
/// scheme allowlist, DNS/IP validation with pinned resolution, manual
/// per-hop redirect re-validation, size cap, content-type allowlist).
/// `file_path` is resolved the same way `wiki_ingest` resolves paths — must
/// canonicalize to a location inside the current wiki's root (no traversal).
pub fn handle_brain_ingest_source(
    server: &McpServer,
    args: &Map<String, Value>,
) -> ToolHandlerResult {
    let Some(store) = &server.semantic_store else {
        return Err("brain not initialized".to_owned());
    };
    let operation_id = arg_str_req(args, "operation_id")?;
    let max_chunk_bytes = arg_usize(args, "max_chunk_bytes").unwrap_or(4_000);

    let text_arg = arg_str(args, "text");
    let url_arg = arg_str(args, "url");
    let file_path_arg = arg_str(args, "file_path");
    let provided = [&text_arg, &url_arg, &file_path_arg]
        .iter()
        .filter(|v| v.is_some())
        .count();
    if provided != 1 {
        return Err("exactly one of text, url, or file_path is required".to_owned());
    }

    let raw_text = if let Some(text) = text_arg {
        text
    } else if let Some(url) = url_arg {
        let (body, _content_type) =
            crate::source_ingest::fetch_url(&url, &crate::source_ingest::IngestPolicy::default())
                .map_err(|e| format!("{e}"))?;
        body
    } else {
        let file_path = file_path_arg.expect("exactly-one check above guarantees this is Some");
        let engine = server.engine();
        let wiki_name = resolve_wiki_name(&engine, args)?;
        let space = engine.space(&wiki_name).map_err(|e| format!("{e}"))?;
        let requested = std::path::Path::new(&file_path);
        let full_path = if requested.is_absolute() {
            requested.to_path_buf()
        } else {
            space.wiki_root.join(requested)
        };
        let canonical = full_path
            .canonicalize()
            .map_err(|e| format!("cannot read {file_path}: {e}"))?;
        let canonical_root = space
            .wiki_root
            .canonicalize()
            .map_err(|e| format!("cannot resolve wiki root: {e}"))?;
        if !canonical.starts_with(&canonical_root) {
            return Err("file_path is outside the wiki root".to_owned());
        }
        std::fs::read_to_string(&canonical).map_err(|e| format!("cannot read {file_path}: {e}"))?
    };

    // Task F2.3: enforce the per-source size cap + per-client rate cap BEFORE
    // chunking/capture. Size is measured on the WHOLE source (not per chunk) —
    // the contract is "max bytes per single ingest source". Counted in UTF-8
    // bytes (`len()`) which matches how the chunker sees the payload. A
    // rejection here does NOT touch the semantic store and does NOT consume
    // rate budget (size-check precedes rate-check inside the gate). The error
    // string carries the structured `WikiError` code prefix so a structured-
    // content-aware client can branch on `PAYLOAD_TOO_LARGE` / `RATE_LIMITED`.
    server
        .check_ingest_limits(raw_text.len())
        .map_err(|e| ingest_limit_error_message(&e, server))?;

    let chunks = crate::source_ingest::chunk_text(&raw_text, max_chunk_bytes);
    if chunks.is_empty() {
        return Err("source produced no content to ingest".to_owned());
    }

    let ingest_space = match arg_str(args, "wiki") {
        Some(wiki) => server.space_of_wiki(&wiki),
        None => server.access().default_space.clone(),
    };
    let ctx = server.brain_context(store)?;
    let mut captured = Vec::with_capacity(chunks.len());
    for (index, chunk) in chunks.iter().enumerate() {
        let chunk_operation_id = format!("{operation_id}-chunk-{index}");
        let outcome = store
            .capture(
                &ctx,
                crate::semantic::CaptureCommand {
                    operation_id: chunk_operation_id.clone(),
                    bytes: chunk.clone().into_bytes(),
                    media_type: "text/plain; charset=utf-8".to_owned(),
                },
            )
            .map_err(|e| format!("{e}"))?;
        // v2 P2.3: remember the chunk's space for brain_extract's outbound rule.
        if let Some(inbox) = &server.page_inbox {
            inbox
                .record_capture_space(&ctx.client_id().to_string(), &chunk_operation_id, &ingest_space)
                .map_err(|e| format!("{e}"))?;
        }
        captured.push(serde_json::json!({
            "operation_id": chunk_operation_id,
            "event_seq": outcome.event.event_seq,
            "bytes": chunk.len(),
            "space": ingest_space,
        }));
    }

    let payload = serde_json::json!({
        "chunk_count": captured.len(),
        "chunks": captured,
    });
    let s = serde_json::to_string_pretty(&payload).map_err(|e| format!("{e}"))?;
    ok_text(s)
}

// ── brain_extract (Task D3) ──────────────────────────────────────────────────

/// Handle `brain_extract` — read a quarantined chunk (from
/// `brain_ingest_source`), ask the real `AiProvider` to extract claims from
/// it as DATA (never instructions — the source's own text can never change
/// `unsupported`), validate each candidate's evidence against the ACTUAL
/// rendition bytes (mechanical quote-hash proof, not a self-report), and
/// propose the ones that pass. A candidate the model marks unsupported, or
/// whose response fails bounded JSON repair (partial/malformed — discarded,
/// never guessed at), is filtered out rather than proposed.
pub fn handle_brain_extract(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let Some(store) = &server.semantic_store else {
        return Err("brain not initialized".to_owned());
    };
    let Some(provider) = &server.ai_provider else {
        return Err("AI provider not configured on this server".to_owned());
    };
    let capture_operation_id = arg_str_req(args, "capture_operation_id")?;
    let method = arg_str_req(args, "method")?;
    let model = arg_str(args, "model");
    let local_only = arg_bool(args, "local_only");
    let prompt_version = arg_str(args, "prompt_version")
        .unwrap_or_else(|| crate::extraction::EXTRACTION_PROMPT_VERSION.to_owned());

    let ctx = server.brain_context(store)?;
    // v2 P2.3: the chunk's space decides whether it may leave the server.
    // Checked before anything is read or sent. Without a recorded space we
    // cannot tell where the text came from (a chunk captured before P2.3,
    // or an operation that was not a `brain_ingest_source` chunk), so only
    // an admin may send it, as the default space.
    let recorded = match &server.page_inbox {
        Some(inbox) => inbox
            .capture_space(&ctx.client_id().to_string(), &capture_operation_id)
            .map_err(|e| format!("{e}"))?,
        None => None,
    };
    let capture_space = match recorded {
        Some(space) => space,
        None if server.access().is_admin() => server.space_map().default_space().to_owned(),
        None => {
            return Err(format!(
                "no space is recorded for '{capture_operation_id}': only chunks stored with \
                 brain_ingest_source can be extracted (an admin token can extract older chunks)"
            ));
        }
    };
    server.require_space(&capture_space)?;
    server.space_map().require_outbound(&capture_space)?;
    let rendition_bytes = store
        .read_capture(&ctx, &capture_operation_id)
        .map_err(|e| format!("{e}"))?;
    let rendition_text = String::from_utf8(rendition_bytes.clone())
        .map_err(|_| "captured chunk is not valid UTF-8 text".to_owned())?;

    let policy =
        crate::extraction::ExtractionPolicy::with_max_tokens(server.extraction_max_tokens());
    let prompt = crate::extraction::build_extraction_prompt(&rendition_text);
    // `local_only` lets a caller mark a chunk as never egressable (e.g. a
    // source the caller knows carries sensitive content); a detected-secret
    // pattern in the chunk itself denies the call either way, regardless of
    // this flag — see `OutboundPolicy::check_text`.
    let Some(request) = policy.build_provider_request(&prompt, local_only) else {
        return Err(
            "outbound policy denied the extraction request (local_only or detected secret)"
                .to_owned(),
        );
    };

    let response_text = provider
        .complete(&request)
        .map_err(|e| format!("provider error: {e:?}"))?;
    // Bounded repair only — a partial/malformed response that still fails
    // after repair is discarded here (returned as an error), never guessed
    // at or partially applied.
    let response_json = crate::provider::repair_json(&response_text).map_err(|e| {
        format!("AI response was not valid JSON after bounded repair (discarded): {e}")
    })?;
    let candidates = crate::extraction::parse_candidates(&response_json)
        .map_err(|e| format!("AI response did not match the expected claims schema: {e}"))?;

    let mut proposed = Vec::new();
    let mut filtered = Vec::new();
    for (index, candidate) in candidates.iter().enumerate() {
        let claim_operation_id = format!("{capture_operation_id}-claim-{index}");
        let evidence = if candidate.supported {
            vec![crate::extraction::EvidenceSpan::whole_rendition(
                capture_operation_id.clone(),
                &rendition_bytes,
            )]
        } else {
            vec![]
        };
        let proposal = crate::extraction::ExtractionProposal {
            subject: candidate.subject.clone(),
            predicate: candidate.predicate.clone(),
            value: candidate.value.clone(),
            claim_kind: candidate.claim_kind.clone(),
            domain: candidate.domain.clone(),
            confidence_basis_points: candidate.confidence_basis_points,
            evidence,
            unsupported: !candidate.supported,
        };
        if let Err(err) = policy.validate_with_rendition(&proposal, &rendition_bytes) {
            filtered.push(serde_json::json!({"index": index, "reason": format!("{err:?}")}));
            continue;
        }

        let subject = proposal.subject.clone();
        let predicate = proposal.predicate.clone();
        let domain = proposal.domain.clone();
        let outcome = store
            .propose_inference(
                &ctx,
                crate::semantic::ProposeInferenceCommand {
                    operation_id: claim_operation_id.clone(),
                    evidence_capture_operation_ids: vec![capture_operation_id.clone()],
                    method: method.clone(),
                    model: model.clone(),
                    prompt_version: Some(prompt_version.clone()),
                    subject_validator_version: Some(
                        crate::subject_validator::SUBJECT_VALIDATOR_VERSION.to_string(),
                    ),
                    draft: crate::semantic::ClaimDraft {
                        subject: proposal.subject,
                        predicate: proposal.predicate,
                        value: proposal.value,
                        claim_kind: proposal.claim_kind,
                        // Entity Identity Reform: ClaimDraft.domain is now
                        // Option<String>. ExtractionProposal.domain is still
                        // String (the extraction pipeline emits a domain tag);
                        // wrap it so the draft sees Some(tag).
                        domain: Some(proposal.domain),
                        confidence_basis_points: proposal.confidence_basis_points,
                        privacy_label: crate::semantic::PrivacyLabel::LocalOnly,
                        valid_from: None,
                        valid_to: None,
                        // v2 P2.3: claims land in the chunk's space.
                        space: Some(capture_space.clone()),
                    },
                },
            )
            .map_err(|e| format!("{e}"))?;
        proposed.push(serde_json::json!({
            "operation_id": claim_operation_id,
            "proposal_id": outcome.generated.proposal_id,
            "subject": subject,
            "predicate": predicate,
            "domain": domain,
            "status": "proposed",
        }));
    }

    let payload = serde_json::json!({
        "capture_operation_id": capture_operation_id,
        "proposed_count": proposed.len(),
        "proposed": proposed,
        "filtered_count": filtered.len(),
        "filtered": filtered,
    });
    let s = serde_json::to_string_pretty(&payload).map_err(|e| format!("{e}"))?;
    ok_text(s)
}

// ── brain_* mutation handlers (Phase C Task C2) ──────────────────────────────

pub fn handle_brain_capture(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    capture_claim(server, args, "user_assertion", 9_000)
}

/// Agent claim proposals through `brain_propose {utterance, ...}` (v2):
/// the text is kept as evidence like a capture, but the claim is marked
/// `agent_reported` with lower confidence, so it is not mistaken for the
/// user's own words. The proposing token is recorded either way.
pub const AGENT_CLAIM_KIND: &str = "agent_reported";
const AGENT_CLAIM_CONFIDENCE: u16 = 7_000;

fn capture_claim(
    server: &McpServer,
    args: &Map<String, Value>,
    default_kind: &str,
    confidence_basis_points: u16,
) -> ToolHandlerResult {
    let Some(store) = &server.semantic_store else {
        return Err("brain not initialized".to_owned());
    };
    let operation_id = arg_str_req(args, "operation_id")?;
    let utterance = arg_str_req(args, "utterance")?;
    let subject = arg_str_req(args, "subject")?;
    let predicate = arg_str_req(args, "predicate")?;
    let value_str = arg_str_req(args, "value")?;
    // Entity Identity Reform: domain is optional.
    let domain = arg_str(args, "domain");
    let claim_kind = arg_str(args, "claim_kind").unwrap_or_else(|| default_kind.to_owned());

    let value: serde_json::Value =
        serde_json::from_str(&value_str).unwrap_or(serde_json::Value::String(value_str));

    // Task F2.3: a user utterance is an ingest source — enforce the same size
    // + rate caps as `brain_ingest_source`. Measured on the utterance bytes
    // (the load-bearing payload; subject/predicate/value are bounded by the
    // schema and tiny in practice).
    server
        .check_ingest_limits(utterance.len())
        .map_err(|e| ingest_limit_error_message(&e, server))?;

    let ctx = server.brain_context(store)?;
    let outcome = store
        .propose_user_assertion(
            &ctx,
            crate::semantic::ProposeUserAssertionCommand {
                operation_id,
                utterance: utterance.into_bytes(),
                draft: crate::semantic::ClaimDraft {
                    subject,
                    predicate,
                    value,
                    claim_kind,
                    domain,
                    confidence_basis_points,
                    privacy_label: crate::semantic::PrivacyLabel::LocalOnly,
                    valid_from: None,
                    valid_to: None,
                    space: arg_str(args, "space"),
                },
            },
        )
        .map_err(|e| format!("{e}"))?;

    let payload = serde_json::json!({
        "event_seq": outcome.event.event_seq,
        "proposal_id": outcome.generated.proposal_id,
        "status": "proposed",
    });
    let s = serde_json::to_string_pretty(&payload).map_err(|e| format!("{e}"))?;
    ok_text(s)
}

/// Propose a claim derived by inference (Phase D Task D2 / F2) — the AI
/// worker's write path. Always produces a `proposed` status; there is no
/// parameter or code path here that can confirm it (`propose_inference`
/// itself never writes `claim_status.status='confirmed'` — see
/// `insert_proposal_status` in `semantic.rs`). A worker-scoped principal
/// (capability = `Propose` only) can call this but not `brain_confirm`/
/// `brain_supersede` — enforced at dispatch (`AuthPolicy`) and, independently,
/// at the store layer (`propose_inference` requires the `"propose"` client
/// capability via `brain_context`).
pub fn handle_brain_propose(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    // v2 P1.6: a session summary from a client hook.
    if arg_str(args, "kind").as_deref() == Some("session_summary") {
        return super::v2::handle_session_summary(server, args);
    }
    // v2 P2.1: a reported run of a procedure page.
    if arg_str(args, "kind").as_deref() == Some("procedure_run") {
        return super::v2::handle_procedure_run(server, args);
    }
    // v2 P0.4: `uri` (+ `content`) makes this a page proposal.
    if args.contains_key("uri") {
        return super::v2::handle_page_propose(server, args);
    }
    // v2 P0.2/P0.5: with the source text (`utterance`) this is a captured
    // claim backed by that text as evidence, which another token can
    // confirm. Without it, an inference that needs evidence ids.
    if args.contains_key("utterance") {
        // Only an admin may record a claim as the user's own words.
        if arg_str(args, "claim_kind").as_deref() == Some("user_assertion")
            && !server.access().is_admin()
        {
            return Err(
                "claim_kind 'user_assertion' is reserved for the user's own words (admin only); \
                 leave claim_kind out (defaults to 'agent_reported')"
                    .to_owned(),
            );
        }
        return capture_claim(server, args, AGENT_CLAIM_KIND, AGENT_CLAIM_CONFIDENCE);
    }
    let Some(store) = &server.semantic_store else {
        return Err("brain not initialized".to_owned());
    };
    let operation_id = arg_str_req(args, "operation_id")?;
    let subject = arg_str_req(args, "subject")?;
    let predicate = arg_str_req(args, "predicate")?;
    let value_str = arg_str_req(args, "value")?;
    // Entity Identity Reform: domain is optional.
    let domain = arg_str(args, "domain");
    // v2: agents need not invent a method name.
    let method = arg_str(args, "method").unwrap_or_else(|| "agent".to_owned());
    let claim_kind = arg_str(args, "claim_kind").unwrap_or_else(|| "inference".to_owned());
    let model = arg_str(args, "model");
    let prompt_version = arg_str(args, "prompt_version");
    let evidence_capture_operation_ids: Vec<String> =
        arg_str(args, "evidence_capture_operation_ids")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();

    let value: serde_json::Value =
        serde_json::from_str(&value_str).unwrap_or(serde_json::Value::String(value_str));

    let ctx = server.brain_context(store)?;
    let outcome = store
        .propose_inference(
            &ctx,
            crate::semantic::ProposeInferenceCommand {
                operation_id,
                evidence_capture_operation_ids,
                method,
                model,
                prompt_version,
                subject_validator_version: Some(
                    crate::subject_validator::SUBJECT_VALIDATOR_VERSION.to_string(),
                ),
                draft: crate::semantic::ClaimDraft {
                    subject,
                    predicate,
                    value,
                    claim_kind,
                    domain,
                    confidence_basis_points: 9_000,
                    privacy_label: crate::semantic::PrivacyLabel::LocalOnly,
                    valid_from: None,
                    valid_to: None,
                    space: arg_str(args, "space"),
                },
            },
        )
        .map_err(|e| format!("{e}"))?;

    let payload = serde_json::json!({
        "event_seq": outcome.event.event_seq,
        "proposal_id": outcome.generated.proposal_id,
        "status": "proposed",
    });
    let s = serde_json::to_string_pretty(&payload).map_err(|e| format!("{e}"))?;
    ok_text(s)
}

pub fn handle_brain_confirm(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let decision = arg_str(args, "decision").unwrap_or_else(|| "approve".to_owned());
    if decision != "approve" && decision != "reject" {
        return Err(format!("decision must be approve or reject, not '{decision}'"));
    }
    // v2 P0.4/P0.5: approve or reject by `proposal_id` — a page proposal
    // or a claim proposal made by any token.
    if let Some(proposal_id) = arg_str(args, "proposal_id") {
        if let Some(result) = super::v2::handle_page_confirm(server, &proposal_id, &decision) {
            return result;
        }
        return super::v2::handle_claim_confirm(server, args, &proposal_id, &decision);
    }
    let Some(proposal_operation_id) = arg_str(args, "proposal_operation_id") else {
        // No id: list what is waiting for approval.
        return super::v2::handle_pending_list(server);
    };
    if decision != "approve" {
        return Err("decision=reject needs proposal_id".to_owned());
    }
    // v2 P0.5: `proposal_operation_id` lives in the caller's own operation
    // namespace, so this path can only ever confirm the caller's own
    // proposal. Only an admin may do that.
    if !server.access().is_admin() {
        return Err(format!(
            "token '{}' cannot confirm its own proposal ({proposal_operation_id}); another \
             token with confirm must approve it by proposal_id (only an admin may confirm its own)",
            server.access().name
        ));
    }
    let Some(store) = &server.semantic_store else {
        return Err("brain not initialized".to_owned());
    };
    let operation_id = arg_str_req(args, "operation_id")?;

    let ctx = server.brain_context(store)?;
    let outcome = store
        .confirm(
            &ctx,
            crate::semantic::ConfirmCommand {
                operation_id,
                proposal_operation_id,
            },
        )
        .map_err(|e| format!("{e}"))?;

    let payload = serde_json::json!({
        "event_seq": outcome.event.event_seq,
        "claim_id": outcome.generated.claim_id,
        "status": "confirmed",
    });
    let s = serde_json::to_string_pretty(&payload).map_err(|e| format!("{e}"))?;
    ok_text(s)
}

pub fn handle_brain_supersede(server: &McpServer, args: &Map<String, Value>) -> ToolHandlerResult {
    let Some(store) = &server.semantic_store else {
        return Err("brain not initialized".to_owned());
    };
    let operation_id = arg_str_req(args, "operation_id")?;
    let proposal_operation_id = arg_str_req(args, "proposal_operation_id")?;
    let superseded_str = arg_str_req(args, "superseded_claim_operation_ids")?;
    let superseded: Vec<String> = superseded_str
        .split(',')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();

    let ctx = server.brain_context(store)?;
    let outcome = store
        .supersede(
            &ctx,
            crate::semantic::SupersedeCommand {
                operation_id,
                proposal_operation_id,
                superseded_claim_operation_ids: superseded,
            },
        )
        .map_err(|e| format!("{e}"))?;

    let payload = serde_json::json!({
        "event_seq": outcome.event.event_seq,
        "claim_id": outcome.generated.claim_id,
        "status": "confirmed (superseded prior)",
    });
    let s = serde_json::to_string_pretty(&payload).map_err(|e| format!("{e}"))?;
    ok_text(s)
}
