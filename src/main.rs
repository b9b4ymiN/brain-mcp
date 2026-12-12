use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::Parser;

use llm_wiki::cli::{
    BrainAction, Cli, Commands, ConfigAction, ContentAction, IndexAction, LogsAction, RecoveryAction,
    SchemaAction, SpacesAction, TokenAction, WebAction,
};
use llm_wiki::config;
use llm_wiki::engine::WikiEngine;
use llm_wiki::observability::RedactingMakeWriter;
use llm_wiki::ops;
use llm_wiki::search;

fn global_config_path(cli_override: Option<&Path>) -> PathBuf {
    let path = if let Some(p) = cli_override {
        p.to_path_buf()
    } else if let Ok(p) = std::env::var("LLM_WIKI_CONFIG") {
        PathBuf::from(p)
    } else {
        let home = config::home_dir();
        PathBuf::from(home).join(".llm-wiki").join("config.toml")
    };
    // The state dir is the config's directory, and the semantic store
    // checks its root against an absolute parent, so a relative
    // `--config state/config.toml` made every `recovery` command fail with
    // "root must be a direct child of allowed parent". Make it absolute.
    std::path::absolute(&path).unwrap_or(path)
}

fn selected_wiki_paths(
    config_path: &Path,
    explicit_wiki: Option<&str>,
) -> Result<(String, PathBuf, String)> {
    let manager = WikiEngine::build(config_path)?;
    let engine = manager.state.read();
    let wiki_name = engine.resolve_wiki_name(explicit_wiki).to_string();
    let space = engine.space(&wiki_name)?;
    let repo_root = space.repo_root.clone();
    let wiki_root = space
        .wiki_root
        .strip_prefix(&space.repo_root)
        .unwrap_or_else(|_| Path::new("wiki"))
        .to_string_lossy()
        .replace('\\', "/");
    Ok((wiki_name, repo_root, wiki_root))
}

/// `llm-wiki token ...` (v2 P0.1). Never writes a token to disk or logs.
/// `llm-wiki brain ...` (v2 P2.2).
fn run_brain_command(config_path: &Path, action: BrainAction) -> Result<()> {
    match action {
        BrainAction::ConsolidationReport {
            no_ai,
            max_ai_groups,
            out,
            format,
        } => {
            let manager = WikiEngine::build(config_path)?;
            let (state_dir, provider_cfg, serve_cfg) = {
                let engine = manager.state.read();
                (
                    engine.state_dir.clone(),
                    engine.config.provider.clone(),
                    engine.config.serve.clone(),
                )
            };
            // the store checks that its root sits directly under state_dir,
            // so both must be absolute (a relative --config would fail)
            let state_dir = std::fs::canonicalize(&state_dir).unwrap_or(state_dir);
            let semantic_root = state_dir.join("semantic-store");
            if !semantic_root.join("store.marker.json").exists() {
                anyhow::bail!("semantic store not found at {}", semantic_root.display());
            }
            let store = llm_wiki::semantic::SemanticStore::open(
                &semantic_root,
                llm_wiki::semantic::SemanticConfig::enabled_for(&state_dir),
            )?;
            let space_map = match serve_cfg.resolve_mcp_access_file() {
                Some(path) => llm_wiki::access::AccessRegistry::load(&path)?
                    .space_map()
                    .clone(),
                None => llm_wiki::access::SpaceMap::default(),
            };
            let provider = if no_ai {
                None
            } else {
                llm_wiki::server::build_ai_provider(&provider_cfg, &state_dir)
                    .map_err(|e| anyhow::anyhow!(e))?
            };
            let opts = llm_wiki::consolidation_report::RunOptions {
                use_ai: !no_ai,
                max_ai_groups,
                now: chrono::Utc::now(),
            };
            let report =
                llm_wiki::consolidation_report::run(&store, provider.as_deref(), &space_map, &opts)?;
            let dir = out
                .map(PathBuf::from)
                .unwrap_or_else(|| state_dir.join("reports").join("consolidation"));
            std::fs::create_dir_all(&dir)?;
            let stem = report.generated_at.format("%Y-%m-%dT%H%M%SZ").to_string();
            let json_path = dir.join(format!("{stem}.json"));
            let md_path = dir.join(format!("{stem}.md"));
            std::fs::write(&json_path, serde_json::to_string_pretty(&report)?)?;
            std::fs::write(&md_path, llm_wiki::consolidation_report::to_markdown(&report))?;
            if is_json(&format) {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "{} claims checked, {} findings ({} from the AI). {}.",
                    report.claims_checked,
                    report.findings.len(),
                    report.findings.iter().filter(|f| f.source == "ai").count(),
                    report.writes
                );
                if report.ai.enabled {
                    println!(
                        "AI: {} calls; sent {:?}; skipped {:?}",
                        report.ai.calls,
                        report.ai.spaces_sent,
                        report
                            .ai
                            .spaces_skipped
                            .iter()
                            .map(|s| s.space.as_str())
                            .collect::<Vec<_>>()
                    );
                }
                println!("Report: {} and {}", md_path.display(), json_path.display());
            }
        }
    }
    Ok(())
}

fn run_token_command(action: TokenAction) -> Result<()> {
    use llm_wiki::access;
    let split = |raw: &str| -> Vec<String> {
        raw.split(',')
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect()
    };
    match action {
        TokenAction::New {
            name,
            scopes,
            spaces,
        } => {
            access::validate_token_name(&name).map_err(anyhow::Error::msg)?;
            let scopes: Vec<access::Scope> = split(&scopes)
                .iter()
                .map(|s| access::Scope::parse(s))
                .collect::<std::result::Result<_, _>>()
                .map_err(anyhow::Error::msg)?;
            let spaces = split(&spaces);
            for space in &spaces {
                if space != "*" {
                    access::validate_space_name(space).map_err(anyhow::Error::msg)?;
                }
            }
            if scopes.is_empty() || spaces.is_empty() {
                anyhow::bail!("--scopes and --spaces must not be empty");
            }
            let token = access::generate_token();
            let block = access::render_token_block(
                &name,
                &access::token_sha256_hex(&token),
                &scopes,
                &spaces,
            );
            // Validate the block parses exactly as the server will read it.
            access::AccessRegistry::from_toml(&block).map_err(anyhow::Error::msg)?;
            println!("Token for '{name}' (shown once, give it to the client):\n");
            println!("  {token}\n");
            println!("Add this block to your MCP access file:\n");
            print!("{block}");
        }
        TokenAction::Hash => {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            let token = line.trim();
            if token.is_empty() {
                anyhow::bail!("no token on stdin");
            }
            println!("{}", access::token_sha256_hex(token));
        }
        TokenAction::Check { path } => {
            let registry = access::AccessRegistry::load(&path)?;
            println!(
                "OK: {} token(s), {} enabled, default space '{}'",
                registry.entries().count(),
                registry.enabled_count(),
                registry.default_space()
            );
            for entry in registry.entries() {
                let scopes: Vec<&str> = entry.scopes.iter().map(|s| s.as_str()).collect();
                println!(
                    "  {}{}  scopes=[{}]  spaces=[{}]",
                    entry.name,
                    if entry.disabled { " (disabled)" } else { "" },
                    scopes.join(","),
                    entry.spaces.join(",")
                );
            }
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let config_path = global_config_path(cli.config.as_deref());

    let _log_guard = init_logging(&cli.command, &config_path);
    // Only the server may delete an index built with another tokenizer.
    llm_wiki::engine::set_rebuild_on_tokenizer_change(matches!(
        cli.command,
        Commands::Serve { .. }
    ));

    match cli.command {
        // ── Spaces ────────────────────────────────────────────────────
        Commands::Spaces { action } => match action {
            SpacesAction::Create {
                path,
                name,
                description,
                force,
                set_default,
                wiki_root,
            } => {
                let report = ops::spaces_create(
                    &PathBuf::from(&path),
                    &name,
                    description.as_deref(),
                    force,
                    set_default,
                    &config_path,
                    None,
                    wiki_root.as_deref(),
                )?;
                if report.created {
                    println!("Created wiki \"{}\" at {}", report.name, report.path);
                } else {
                    println!("Wiki \"{}\" at {} already exists", report.name, report.path);
                }
                if report.registered {
                    println!("Registered in {}", config_path.display());
                }
                if report.committed {
                    println!("Initial commit: create: {}", report.name);
                }
            }
            SpacesAction::Register {
                path,
                name,
                description,
                wiki_root,
            } => {
                let report = ops::spaces_register(
                    &PathBuf::from(&path),
                    &name,
                    description.as_deref(),
                    wiki_root.as_deref(),
                    &config_path,
                    None,
                )?;
                if report.registered {
                    println!("Registered wiki \"{}\" at {}", report.name, report.path);
                    println!("Registered in {}", config_path.display());
                } else {
                    println!("Wiki \"{}\" already registered", report.name);
                }
            }
            SpacesAction::List { name, format } => {
                let global = config::load_global(&config_path)?;
                let entries = ops::spaces_list(&global, name.as_deref());
                if is_json(&format) {
                    println!("{}", serde_json::to_string_pretty(&entries)?);
                } else if entries.is_empty() {
                    println!("No wikis registered.");
                } else {
                    println!("  {:<12} {:<40} description", "name", "path");
                    for e in &entries {
                        let marker = if e.name == global.global.default_wiki {
                            "*"
                        } else {
                            " "
                        };
                        let desc = e.description.as_deref().unwrap_or("—");
                        println!("{marker} {:<12} {:<40} {desc}", e.name, e.path);
                    }
                }
            }
            SpacesAction::Remove { name, delete } => {
                ops::spaces_remove(&name, delete, &config_path, None)?;
                println!("Removed wiki \"{name}\"");
                if delete {
                    println!("Deleted wiki directory");
                }
            }
            SpacesAction::SetDefault { name } => {
                ops::spaces_set_default(&name, &config_path, None)?;
                println!("Default wiki set to \"{name}\"");
            }
        },

        // ── Config ────────────────────────────────────────────────────
        Commands::Config { action } => match action {
            ConfigAction::Get { key } => {
                let val = ops::config_get(&config_path, &key)?;
                println!("{val}");
            }
            ConfigAction::Set {
                key,
                value,
                global: is_global,
                wiki: wiki_name,
            } => {
                let msg =
                    ops::config_set(&config_path, &key, &value, is_global, wiki_name.as_deref())?;
                println!("{msg}");
            }
            ConfigAction::List {
                global: is_global,
                wiki: _,
                format,
            } => {
                if is_global {
                    let s = ops::config_list_global(&config_path)?;
                    println!("{s}");
                } else {
                    let resolved = ops::config_list_resolved(&config_path)?;
                    if is_json(&format) {
                        println!("{}", serde_json::to_string_pretty(&resolved)?);
                    } else {
                        println!("{}", toml::to_string_pretty(&resolved)?);
                    }
                }
            }
        },

        // ── Content ───────────────────────────────────────────────────
        Commands::Content { action } => match action {
            ContentAction::Read {
                uri,
                no_frontmatter,
                list_assets,
            } => {
                let manager = WikiEngine::build(&config_path)?;
                let engine = manager.state.read();

                match ops::content_read(
                    &engine,
                    &uri,
                    cli.wiki.as_deref(),
                    no_frontmatter,
                    list_assets,
                )? {
                    ops::ContentReadResult::Page(content) => print!("{content}"),
                    ops::ContentReadResult::Assets(assets) => {
                        for a in &assets {
                            println!("{a}");
                        }
                    }
                    ops::ContentReadResult::Binary => {
                        anyhow::bail!("asset is binary — access it directly from the filesystem");
                    }
                }
            }
            ContentAction::Write { uri, file } => {
                let content = if let Some(ref path) = file {
                    std::fs::read_to_string(path)?
                } else {
                    use std::io::Read;
                    let mut buf = String::new();
                    std::io::stdin().read_to_string(&mut buf)?;
                    buf
                };

                let manager = WikiEngine::build(&config_path)?;
                let engine = manager.state.read();
                let result = ops::content_write(
                    &engine,
                    &manager,
                    &uri,
                    cli.wiki.as_deref(),
                    &content,
                    /* commit */ false,
                    /* redact */ false,
                )?;
                println!(
                    "Wrote {} bytes to {}",
                    result.bytes_written,
                    result.path.display()
                );
            }
            ContentAction::New {
                uri,
                section,
                bundle,
                name,
                r#type,
                dry_run,
            } => {
                if dry_run {
                    let manager = WikiEngine::build(&config_path)?;
                    let engine = manager.state.read();
                    let global = &engine.config;
                    let (entry, slug) =
                        llm_wiki::slug::WikiUri::resolve(&uri, cli.wiki.as_deref(), global)?;
                    let kind = if section {
                        "section"
                    } else if bundle {
                        "bundle"
                    } else {
                        "flat"
                    };
                    println!("Would create {kind} at wiki://{}/{slug}", entry.name);
                } else {
                    let manager = WikiEngine::build(&config_path)?;
                    let engine = manager.state.read();
                    let result = ops::content_new(
                        &engine,
                        &uri,
                        cli.wiki.as_deref(),
                        section,
                        bundle,
                        name.as_deref(),
                        r#type.as_deref(),
                    )?;
                    println!("Created: {}", result.uri);
                }
            }
            ContentAction::Commit {
                slugs,
                all,
                message,
            } => {
                let manager = WikiEngine::build(&config_path)?;
                let engine = manager.state.read();
                let wiki_name = engine.resolve_wiki_name(cli.wiki.as_deref()).to_string();

                let hash =
                    ops::content_commit(&engine, &wiki_name, &slugs, all, message.as_deref())?;

                if hash.is_empty() {
                    println!("Nothing to commit");
                } else {
                    println!("{hash}");
                }
            }
        },

        // ── Search ────────────────────────────────────────────────────
        Commands::Search {
            query,
            r#type,
            no_excerpt,
            top_k,
            include_sections,
            cross_wiki,
            format,
        } => {
            let manager = WikiEngine::build(&config_path)?;
            let engine = manager.state.read();
            let wiki_name = engine.resolve_wiki_name(cli.wiki.as_deref());

            let results = ops::search(
                &engine,
                wiki_name,
                &ops::SearchParams {
                    query: &query,
                    type_filter: r#type.as_deref(),
                    no_excerpt,
                    top_k,
                    include_sections,
                    cross_wiki,
                },
            )?;

            if is_json(&format) {
                println!("{}", serde_json::to_string_pretty(&results)?);
            } else if format.as_deref() == Some("llms") {
                print!("{}", search::render_search_llms(&results));
            } else {
                for r in &results.results {
                    println!("slug:  {}", r.slug);
                    println!("uri:   {}", r.uri);
                    println!("title: {}", r.title);
                    println!("score: {:.2}", r.score);
                    if let Some(ref excerpt) = r.excerpt {
                        println!("excerpt: {excerpt}");
                    }
                    println!();
                }
            }
        }

        // ── List ──────────────────────────────────────────────────────
        Commands::List {
            r#type,
            status,
            page,
            page_size,
            format,
        } => {
            let manager = WikiEngine::build(&config_path)?;
            let engine = manager.state.read();
            let wiki_name = engine.resolve_wiki_name(cli.wiki.as_deref());

            let result = ops::list(
                &engine,
                wiki_name,
                r#type.as_deref(),
                status.as_deref(),
                page,
                page_size,
            )?;

            if is_json(&format) {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else if format.as_deref() == Some("llms") {
                print!("{}", search::render_list_llms(&result));
            } else {
                for p in &result.pages {
                    println!(
                        "{:<40} {:<16} {:<8} {}",
                        p.slug, p.r#type, p.status, p.title
                    );
                }
                println!(
                    "\nPage {}/{} ({} total)",
                    result.page,
                    (result.total + result.page_size - 1) / result.page_size.max(1),
                    result.total
                );
            }
        }

        // ── Ingest ────────────────────────────────────────────────────
        Commands::Ingest {
            path,
            dry_run,
            redact,
            format,
        } => {
            let manager = WikiEngine::build(&config_path)?;
            let report = {
                let engine = manager.state.read();
                let wiki_name = engine.resolve_wiki_name(cli.wiki.as_deref()).to_string();
                ops::ingest_with_redact(&engine, &manager, &path, dry_run, redact, &wiki_name)?
            };

            if is_json(&format) {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                let redaction_count: usize = report.redacted.iter().map(|r| r.matches.len()).sum();
                println!(
                    "Ingested: {} pages, {} unchanged, {} assets, {} warnings, {} redactions",
                    report.pages_validated,
                    report.unchanged_count,
                    report.assets_found,
                    report.warnings.len(),
                    redaction_count,
                );
                for w in &report.warnings {
                    println!("  warn: {w}");
                }
                for r in &report.redacted {
                    for m in &r.matches {
                        println!(
                            "  redacted: {} line {} [{}]",
                            r.slug, m.line_number, m.pattern_name
                        );
                    }
                }
                if dry_run {
                    println!("(dry run — nothing committed)");
                } else if !report.commit.is_empty() {
                    println!("Commit: {}", report.commit);
                }
            }
        }

        // ── Graph ─────────────────────────────────────────────────────
        Commands::Graph {
            format,
            root,
            depth,
            r#type,
            relation,
            output,
            cross_wiki,
        } => {
            let manager = WikiEngine::build(&config_path)?;
            let engine = manager.state.read();
            let wiki_name = engine.resolve_wiki_name(cli.wiki.as_deref());

            let result = ops::graph_build(
                &engine,
                wiki_name,
                &ops::GraphParams {
                    format: format.as_deref(),
                    root,
                    depth,
                    type_filter: r#type.as_deref(),
                    relation,
                    output: output.as_deref(),
                    cross_wiki,
                },
            )?;

            // If no output file, print rendered graph
            if output.is_none() {
                print!("{}", result.rendered);
            } else {
                println!("Wrote graph to {}", result.report.output);
            }
        }

        // ── Export ────────────────────────────────────────────────────
        Commands::Export {
            path,
            format,
            status,
        } => {
            let manager = WikiEngine::build(&config_path)?;
            let engine = manager.state.read();
            let wiki_name = engine.resolve_wiki_name(cli.wiki.as_deref()).to_string();

            let export_format = ops::ExportFormat::parse(format.as_deref().unwrap_or("llms-txt"));
            let include_archived = status.as_deref() == Some("all");

            let report = ops::export(
                &engine,
                &ops::ExportOptions {
                    wiki: wiki_name,
                    path,
                    format: export_format,
                    include_archived,
                },
            )?;
            println!(
                "Exported {} pages ({} bytes) → {}",
                report.pages_written, report.bytes, report.path
            );
        }

        // ── Index ─────────────────────────────────────────────────────
        Commands::Index { action } => match action {
            IndexAction::Rebuild { dry_run, format } => {
                let manager = WikiEngine::build(&config_path)?;
                let wiki_name = {
                    let engine = manager.state.read();
                    engine.resolve_wiki_name(cli.wiki.as_deref()).to_string()
                };

                if dry_run {
                    let engine = manager.state.read();
                    let space = engine.space(&wiki_name)?;
                    let count = walkdir::WalkDir::new(&space.wiki_root)
                        .into_iter()
                        .filter_map(|e| e.ok())
                        .filter(|e| {
                            e.path().is_file()
                                && e.path().extension().and_then(|x| x.to_str()) == Some("md")
                        })
                        .count();
                    println!(
                        "Would index {count} pages from {}",
                        space.wiki_root.display()
                    );
                } else {
                    let report = ops::index_rebuild(&manager, &wiki_name)?;
                    if is_json(&format) {
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    } else {
                        println!(
                            "Indexed {} pages in {}ms",
                            report.pages_indexed, report.duration_ms
                        );
                    }
                }
            }
            IndexAction::Status { format } => {
                let manager = WikiEngine::build(&config_path)?;
                let engine = manager.state.read();
                let wiki_name = engine.resolve_wiki_name(cli.wiki.as_deref());

                let status = ops::index_status(&engine, wiki_name)?;

                if is_json(&format) {
                    println!("{}", serde_json::to_string_pretty(&status)?);
                } else {
                    println!("wiki:      {}", status.wiki);
                    println!("path:      {}", status.path);
                    println!("built:     {}", status.built.as_deref().unwrap_or("never"));
                    println!("pages:     {}", status.pages);
                    println!("sections:  {}", status.sections);
                    println!("stale:     {}", if status.stale { "yes" } else { "no" });
                    println!("openable:  {}", if status.openable { "yes" } else { "no" });
                    println!("queryable: {}", if status.queryable { "yes" } else { "no" });
                }
            }
        },

        // ── History ────────────────────────────────────────────────────
        Commands::History {
            slug,
            limit,
            no_follow,
            format,
        } => {
            let manager = WikiEngine::build(&config_path)?;
            let engine = manager.state.read();
            let follow = if no_follow { Some(false) } else { None };
            let result = ops::history(&engine, &slug, cli.wiki.as_deref(), limit, follow)?;

            if is_json(&format) {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                for e in &result.entries {
                    println!(
                        "{}  {}  {:<40}  {}",
                        &e.hash[..7.min(e.hash.len())],
                        &e.date[..10.min(e.date.len())],
                        e.message,
                        e.author
                    );
                }
            }
        }

        // ── Serve ─────────────────────────────────────────────────────
        Commands::Schema { action } => {
            let manager = WikiEngine::build(&config_path)?;
            let engine = manager.state.read();
            let wiki_name = engine.resolve_wiki_name(cli.wiki.as_deref()).to_string();

            match action {
                SchemaAction::List { format } => {
                    let entries = ops::schema_list(&engine, &wiki_name)?;
                    if is_json(&format) {
                        println!("{}", serde_json::to_string_pretty(&entries)?);
                    } else {
                        for e in &entries {
                            println!("{:<16}{}", e.name, e.description);
                        }
                    }
                }
                SchemaAction::Show {
                    name,
                    template,
                    format: _,
                } => {
                    if template {
                        let tmpl = ops::schema_show_template(&engine, &wiki_name, &name)?;
                        println!("{tmpl}");
                    } else {
                        let content = ops::schema_show(&engine, &wiki_name, &name)?;
                        println!("{content}");
                    }
                }
                SchemaAction::Add { name, schema_path } => {
                    let msg = ops::schema_add(&engine, &wiki_name, &name, Path::new(&schema_path))?;
                    println!("{msg}");
                }
                SchemaAction::Remove {
                    name,
                    delete,
                    delete_pages,
                    dry_run,
                } => {
                    drop(engine);
                    let report = ops::schema_remove(
                        &manager,
                        &wiki_name,
                        &name,
                        delete,
                        delete_pages,
                        dry_run,
                    )?;
                    if is_json(&None::<String>) {
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    } else {
                        if report.dry_run {
                            println!("DRY RUN:");
                        }
                        println!("pages removed from index: {}", report.pages_removed);
                        println!(
                            "page files deleted from disk: {}",
                            report.pages_deleted_from_disk
                        );
                        println!("wiki.toml updated: {}", report.wiki_toml_updated);
                        println!("schema file deleted: {}", report.schema_file_deleted);
                    }
                }
                SchemaAction::Validate { name } => {
                    let issues = ops::schema_validate(&engine, &wiki_name, name.as_deref())?;
                    if issues.is_empty() {
                        println!("ok");
                    } else {
                        for issue in &issues {
                            println!("{issue}");
                        }
                        std::process::exit(1);
                    }
                }
            }
        }

        Commands::Web { action } => {
            let (wiki_name, repo_root, wiki_root) =
                selected_wiki_paths(&config_path, cli.wiki.as_deref())?;

            match action {
                WebAction::Install { force, title } => {
                    let title = title.unwrap_or_else(|| wiki_name.clone());
                    let report =
                        llm_wiki::web::install_hugo_site(&repo_root, &title, &wiki_root, force)?;
                    println!(
                        "Installed web UI at {} ({} written, {} skipped, {} content synced)",
                        report.site_path, report.written, report.skipped, report.content_synced
                    );
                }
                WebAction::Serve { port, bind, drafts } => {
                    if !llm_wiki::web::is_installed(&repo_root) {
                        llm_wiki::web::install_hugo_site(
                            &repo_root, &wiki_name, &wiki_root, false,
                        )?;
                    } else {
                        llm_wiki::web::sync_hugo_content(&repo_root, &wiki_root)?;
                    }
                    println!("Web UI: http://{bind}:{port}/");
                    let mut child =
                        llm_wiki::web::spawn_hugo_server(&repo_root, &bind, port, drafts)?;
                    let status = child.wait()?;
                    if !status.success() {
                        std::process::exit(status.code().unwrap_or(1));
                    }
                }
                WebAction::Build { minify } => {
                    if !llm_wiki::web::is_installed(&repo_root) {
                        llm_wiki::web::install_hugo_site(
                            &repo_root, &wiki_name, &wiki_root, false,
                        )?;
                    } else {
                        llm_wiki::web::sync_hugo_content(&repo_root, &wiki_root)?;
                    }
                    let status = llm_wiki::web::build_hugo_site(&repo_root, minify)?;
                    if !status.success() {
                        std::process::exit(status.code().unwrap_or(1));
                    }
                }
                WebAction::Status => {
                    let site = llm_wiki::web::site_path(&repo_root);
                    println!("wiki:      {wiki_name}");
                    println!("repo:      {}", repo_root.display());
                    println!("site:      {}", site.display());
                    println!(
                        "installed: {}",
                        if llm_wiki::web::is_installed(&repo_root) {
                            "yes"
                        } else {
                            "no"
                        }
                    );
                    match llm_wiki::web::hugo_version()? {
                        Some(version) => println!("hugo:      {version}"),
                        None => println!("hugo:      not found on PATH"),
                    }
                }
            }
        }

        Commands::Serve {
            http,
            acp,
            watch,
            web,
            web_port,
            web_bind,
            dry_run,
        } => {
            if dry_run {
                let mut transports = vec!["stdio".to_string()];
                if http.is_some() {
                    transports.push("http".to_string());
                }
                if acp {
                    transports.push("acp".to_string());
                }
                if watch {
                    transports.push("watch".to_string());
                }
                if web {
                    transports.push("web".to_string());
                }
                println!("Would start: [{}]", transports.join("] ["));
                return Ok(());
            }

            // A value that is not a port (e.g. `127.0.0.1:2901`) used to be
            // dropped silently and the server came up without HTTP. Refuse it.
            let http_port = match http.as_ref().and_then(|opt| opt.as_deref()) {
                Some(raw) => match raw.trim_start_matches(':').parse::<u16>() {
                    Ok(port) => Some(port),
                    Err(_) => anyhow::bail!(
                        "--http expects a port like :2901 or 2901, got '{raw}' \
                         (the bind address comes from [serve] http_bind_address)"
                    ),
                },
                None => None,
            };
            // A bare `--http` means "HTTP on the configured port"; it used
            // to leave HTTP off unless `[serve] http = true`.
            let http_port = match (http.as_ref(), http_port) {
                (Some(None), None) => Some(config::load_global(&config_path)?.serve.http_port),
                (_, p) => p,
            };
            if http_port == Some(0) {
                anyhow::bail!("--http needs a port from 1 to 65535");
            }

            let web_config = if web {
                println!("Web UI: http://{web_bind}:{web_port}/");
                Some(llm_wiki::server::WebServeConfig {
                    wiki: cli.wiki.clone(),
                    bind: web_bind,
                    port: web_port,
                    drafts: true,
                })
            } else {
                None
            };

            // Task F2.2: install the global Prometheus metrics recorder BEFORE
            // entering the tokio runtime / `serve`. Metrics are observability,
            // not correctness — a failed install logs a warning and the server
            // still boots (the `/metrics` route returns an empty body, which
            // is a valid Prometheus payload). The recorder is process-global
            // and idempotent; install attempts after the first are no-ops.
            if let Err(e) = llm_wiki::observability::init_recorder() {
                tracing::warn!(
                    error = ?e,
                    "failed to install metrics recorder; /metrics will be empty"
                );
            }

            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(llm_wiki::server::serve(
                &config_path,
                http_port,
                acp,
                watch,
                web_config,
            ))?;
        }

        // ── Stats ───────────────────────────────────────────────────────
        Commands::Stats { format } => {
            let manager = WikiEngine::build(&config_path)?;
            let engine = manager.state.read();
            let wiki_name = engine.resolve_wiki_name(cli.wiki.as_deref()).to_string();
            let result = ops::stats(&engine, &wiki_name)?;

            if is_json(&format) {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                println!(
                    "{} — {} pages, {} sections",
                    result.wiki, result.pages, result.sections
                );
                let types: Vec<String> = result
                    .types
                    .iter()
                    .map(|(k, v)| format!("{k}({v})"))
                    .collect();
                println!("types:     {}", types.join(" "));
                let statuses: Vec<String> = result
                    .status
                    .iter()
                    .map(|(k, v)| format!("{k}({v})"))
                    .collect();
                println!("status:    {}", statuses.join(" "));
                println!("orphans:   {}", result.orphans);
                println!(
                    "graph:     {:.1} avg connections, {:.2} density",
                    result.avg_connections, result.graph_density
                );
                println!(
                    "staleness: fresh({}) 7d({}) 30d({})",
                    result.staleness.fresh, result.staleness.stale_7d, result.staleness.stale_30d
                );
                println!(
                    "index:     {}, built {}",
                    if result.index.stale { "stale" } else { "ok" },
                    result.index.built.as_deref().unwrap_or("never")
                );
            }
        }

        // ── Lint ───────────────────────────────────────────────────────
        Commands::Lint {
            rules,
            severity,
            format,
        } => {
            let manager = WikiEngine::build(&config_path)?;
            let engine = manager.state.read();
            let wiki_name = engine.resolve_wiki_name(cli.wiki.as_deref()).to_string();
            let report = ops::run_lint(&engine, &wiki_name, rules.as_deref(), severity.as_deref())?;

            if is_json(&format) {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else if report.findings.is_empty() {
                println!("wiki {wiki_name}: ok (no findings)");
            } else {
                for f in &report.findings {
                    println!("[{}] {} — {} ({})", f.severity, f.slug, f.message, f.rule);
                }
                println!(
                    "\n{} finding(s): {} error(s), {} warning(s)",
                    report.total, report.errors, report.warnings
                );
            }

            if report.errors > 0 {
                std::process::exit(1);
            }
        }

        // ── Suggest ────────────────────────────────────────────────────
        Commands::Suggest {
            slug,
            limit,
            format,
        } => {
            let manager = WikiEngine::build(&config_path)?;
            let engine = manager.state.read();
            let result = ops::suggest(&engine, &slug, cli.wiki.as_deref(), limit)?;

            if is_json(&format) {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else if result.is_empty() {
                println!("No suggestions.");
            } else {
                for s in &result {
                    println!("{:<40} {:.2}  {}", s.slug, s.score, s.title);
                    println!("  → {}  ({})", s.field, s.reason);
                }
            }
        }

        Commands::Watch { wiki } => {
            let manager = std::sync::Arc::new(WikiEngine::build(&config_path)?);
            let debounce = {
                let engine = manager.state.read();
                engine.config.watch.debounce_ms
            };
            println!("Watching for changes (ctrl+c to stop)...");
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(async {
                let cancel = tokio_util::sync::CancellationToken::new();
                let cancel_for_signal = cancel.clone();
                tokio::spawn(async move {
                    tokio::signal::ctrl_c().await.ok();
                    cancel_for_signal.cancel();
                });
                let (push_tx, _push_rx) = tokio::sync::mpsc::channel(1);
                llm_wiki::watch::run_watcher(manager, debounce, cancel, push_tx, None).await
            })?;
            let _ = wiki; // reserved for future single-wiki watch
        }

        Commands::Logs { action } => match action {
            LogsAction::Tail { lines } => {
                let output = ops::logs_tail(&config_path, lines)?;
                println!("{output}");
            }
            LogsAction::List => {
                let files = ops::logs_list(&config_path)?;
                if files.is_empty() {
                    println!("no log files");
                } else {
                    for f in &files {
                        println!("{f}");
                    }
                }
            }
            LogsAction::Clear => {
                let removed = ops::logs_clear(&config_path)?;
                println!("removed {removed} log file(s)");
            }
        },

        // ── Recovery (encrypted backup) ─────────────────────────────────
        // Phase F3.1: produces an AES-256-GCM encrypted full-store snapshot
        // under the operator-supplied --output dir. The output MUST be a
        // child of the configured state_dir (the store's allowed_parent), so
        // operators running under Docker Compose pass `/backups/<date>` only
        // when `/backups` itself is a sibling of the data volume — the
        // shipped compose instead mounts it as a sibling of `/data`, so the
        // common shape is `--output /data/backups/<date>` (under the data
        // volume) and an external cron copies the result onto the `/backups`
        // bind-mount for off-host rotation.
        Commands::Token { action } => run_token_command(action)?,
        Commands::Brain { action } => run_brain_command(&config_path, action)?,
        Commands::Recovery { action } => match action {
            RecoveryAction::Backup { output, format } => {
                let (state_dir, semantic_root) = {
                    let manager = WikiEngine::build(&config_path)?;
                    let engine = manager.state.read();
                    let state_dir = engine.state_dir.clone();
                    let semantic_root = state_dir.join("semantic-store");
                    (state_dir, semantic_root)
                };
                if !semantic_root.join("store.marker.json").exists() {
                    anyhow::bail!(
                        "semantic store not found at {}; start the server once (or run any \
                         brain_* operation) to create it before taking an encrypted backup",
                        semantic_root.display()
                    );
                }
                let store = llm_wiki::semantic::SemanticStore::open(
                    &semantic_root,
                    llm_wiki::semantic::SemanticConfig::enabled_for(&state_dir),
                )?;
                let report = store.backup_encrypted(Path::new(&output))?;
                if is_json(&format) {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    println!("Encrypted backup written to {output}");
                    println!(
                        "  objects: {}, ledger events: {}, encrypted: {}, checksum: {}",
                        report.objects_backed_up,
                        report.ledger_events_backed_up,
                        report.encrypted,
                        report.checksum
                    );
                    println!(
                        "  NOTE: back up {}/backup.key SEPARATELY — it is the encryption key.",
                        semantic_root.display()
                    );
                }
            }
            RecoveryAction::Restore {
                backup_dir,
                target_dir,
                key_file,
                format,
            } => {
                let (state_dir, semantic_root) = {
                    let manager = WikiEngine::build(&config_path)?;
                    let engine = manager.state.read();
                    let state_dir = engine.state_dir.clone();
                    let semantic_root = state_dir.join("semantic-store");
                    (state_dir, semantic_root)
                };
                if !semantic_root.join("store.marker.json").exists() {
                    anyhow::bail!(
                        "semantic store not found at {}; start the server once (or run any \
                         brain_* operation) to create it before restoring an encrypted backup",
                        semantic_root.display()
                    );
                }
                let store = llm_wiki::semantic::SemanticStore::open(
                    &semantic_root,
                    llm_wiki::semantic::SemanticConfig::enabled_for(&state_dir),
                )?;
                let key_bytes = std::fs::read(&key_file).map_err(|error| {
                    anyhow::anyhow!(
                        "failed to read backup key at {key_file}: {error}\n  the key is the \
                         `<state_dir>/semantic-store/backup.key` produced on first backup; it is \
                         NOT embedded in the backup itself"
                    )
                })?;
                if key_bytes.len() != 32 {
                    anyhow::bail!(
                        "backup key at {key_file} is {} bytes (expected 32); refusing to use \
                         a malformed key",
                        key_bytes.len()
                    );
                }
                let key = aes_gcm::Key::<aes_gcm::Aes256Gcm>::from_slice(&key_bytes);
                let receipt = store.restore_from_backup(&backup_dir, &target_dir, key)?;
                if is_json(&format) {
                    println!("{}", serde_json::to_string_pretty(&receipt)?);
                } else {
                    println!("Restored backup {backup_dir} into {target_dir}");
                    println!("  state: {}", receipt.state);
                    println!("  composite_checksum: {}", receipt.composite_checksum);
                    println!("  layers_restored: {}", receipt.layers_restored.join(", "));
                    println!("  purge_registry_synced: {}", receipt.purge_registry_synced);
                    println!("  restored_at: {}", receipt.restored_at.to_rfc3339());
                    if !receipt.purge_registry_synced {
                        println!(
                            "  WARNING: PurgeRegistry epoch diverged between backup and restore \
                             (fail-closed signal); the restored snapshot may be missing denials \
                             that landed in the source store after backup"
                        );
                    }
                }
            }
            RecoveryAction::Drill {
                backup_dir,
                key_file,
                format,
            } => {
                let (state_dir, semantic_root) = {
                    let manager = WikiEngine::build(&config_path)?;
                    let engine = manager.state.read();
                    let state_dir = engine.state_dir.clone();
                    let semantic_root = state_dir.join("semantic-store");
                    (state_dir, semantic_root)
                };
                if !semantic_root.join("store.marker.json").exists() {
                    anyhow::bail!(
                        "semantic store not found at {}; start the server once (or run any \
                         brain_* operation) to create it before drilling",
                        semantic_root.display()
                    );
                }
                let store = llm_wiki::semantic::SemanticStore::open(
                    &semantic_root,
                    llm_wiki::semantic::SemanticConfig::enabled_for(&state_dir),
                )?;
                let key_bytes = std::fs::read(&key_file).map_err(|error| {
                    anyhow::anyhow!(
                        "failed to read backup key at {key_file}: {error}\n  the key is the \
                         `<state_dir>/semantic-store/backup.key` produced on first backup; it is \
                         NOT embedded in the backup itself"
                    )
                })?;
                if key_bytes.len() != 32 {
                    anyhow::bail!(
                        "backup key at {key_file} is {} bytes (expected 32); refusing to use \
                         a malformed key",
                        key_bytes.len()
                    );
                }
                let key = aes_gcm::Key::<aes_gcm::Aes256Gcm>::from_slice(&key_bytes);
                let result = store.run_restore_drill(&backup_dir, key)?;
                if is_json(&format) {
                    println!("{}", serde_json::to_string_pretty(&result)?);
                } else {
                    println!("Restore drill against {backup_dir}");
                    println!("  passed: {}", result.passed());
                    println!("  purge_registry_synced: {}", result.purge_registry_synced);
                    println!(
                        "  composite_checksum_matches: {}",
                        result.composite_checksum_matches
                    );
                    println!(
                        "  outcome file: {}/restore-drill.json",
                        semantic_root.display()
                    );
                    if !result.passed() {
                        std::process::exit(1);
                    }
                }
            }
            RecoveryAction::Upgrade {
                from,
                to,
                dry_run,
                rollback,
                format,
            } => {
                let (state_dir, semantic_root) = {
                    let manager = WikiEngine::build(&config_path)?;
                    let engine = manager.state.read();
                    let state_dir = engine.state_dir.clone();
                    let semantic_root = state_dir.join("semantic-store");
                    (state_dir, semantic_root)
                };
                if !semantic_root.join("store.marker.json").exists() {
                    anyhow::bail!(
                        "semantic store not found at {}; start the server once (or run any \
                         brain_* operation) to create it before planning a schema upgrade",
                        semantic_root.display()
                    );
                }
                // open_for_upgrade (not open): the schema-version gate's
                // refuse-to-serve-until-upgraded branch would otherwise block
                // opening a v2 store for the very upgrade that brings it to
                // v3. A genuinely unsupported version still fails closed.
                let store = llm_wiki::semantic::SemanticStore::open_for_upgrade(
                    &semantic_root,
                    llm_wiki::semantic::SemanticConfig::enabled_for(&state_dir),
                )?;
                // v2 P2.4: with no --from/--to, walk every version up to this
                // binary's (a v3 store goes 3→4→5→6 in one command).
                if !rollback && from.is_none() && to.is_none() {
                    drop(store);
                    let hops = llm_wiki::recovery::upgrade_chain(
                        &semantic_root,
                        llm_wiki::semantic::SemanticConfig::enabled_for(&state_dir),
                        llm_wiki::semantic::CURRENT_DISK_SCHEMA_VERSION,
                        dry_run,
                    )?;
                    if is_json(&format) {
                        println!("{}", serde_json::to_string_pretty(&hops)?);
                    } else if hops.is_empty() {
                        println!(
                            "Store is already at v{}; nothing to do",
                            llm_wiki::semantic::CURRENT_DISK_SCHEMA_VERSION
                        );
                    } else {
                        for hop in &hops {
                            println!(
                                "{} v{} → v{} (reversible: {})",
                                if hop.applied { "Applied" } else { "Plan" },
                                hop.from_version,
                                hop.to_version,
                                hop.plan.is_reversible()
                            );
                            for (i, step) in hop.plan.steps.iter().enumerate() {
                                println!("  step {i}: {}", step.description);
                            }
                        }
                        if dry_run {
                            println!("--dry-run: leaving store untouched");
                        } else {
                            println!(
                                "Each hop can be rolled back on its own: \
                                 recovery upgrade --rollback --to <version>"
                            );
                        }
                    }
                    return Ok(());
                }
                let (from_version, to_version, plan) = if rollback {
                    // Rollback: the store is at `to` (default: its current
                    // version) and goes back to `from` (default: to - 1).
                    let to_version = to.unwrap_or_else(|| store.schema_version());
                    let from_version = from.unwrap_or(to_version.saturating_sub(1));
                    let plan = store.plan_schema_rollback(from_version, to_version)?;
                    (from_version, to_version, plan)
                } else {
                    let from_version = from.unwrap_or_else(|| store.schema_version());
                    let to_version =
                        to.unwrap_or(llm_wiki::semantic::CURRENT_DISK_SCHEMA_VERSION);
                    let plan = store.plan_schema_upgrade(from_version, to_version)?;
                    (from_version, to_version, plan)
                };
                if is_json(&format) {
                    println!("{}", serde_json::to_string_pretty(&plan)?);
                } else {
                    println!(
                        "Schema upgrade plan: v{from_version} → v{to_version} (reversible: {})",
                        plan.is_reversible()
                    );
                    for (i, step) in plan.steps.iter().enumerate() {
                        println!(
                            "  step {i}: {} (reversible={})",
                            step.description, step.reversible
                        );
                    }
                }
                if dry_run {
                    if !is_json(&format) {
                        println!("--dry-run: leaving store untouched");
                    }
                    return Ok(());
                }
                if rollback {
                    store.rollback_schema_upgrade(&plan)?;
                    if !is_json(&format) {
                        println!(
                            "Rolled back schema upgrade: v{to_version} → v{from_version}; reopen \
                             the store to pick up the rewritten marker"
                        );
                    }
                } else {
                    store.execute_schema_upgrade(&plan)?;
                    if !is_json(&format) {
                        println!(
                            "Applied schema upgrade: v{from_version} → v{to_version}; reopen the \
                             store to pick up the rewritten marker"
                        );
                    }
                }
            }
            RecoveryAction::RpoRto {
                rpo,
                rto,
                met,
                not_met,
                format,
            } => {
                let (state_dir, semantic_root) = {
                    let manager = WikiEngine::build(&config_path)?;
                    let engine = manager.state.read();
                    let state_dir = engine.state_dir.clone();
                    let semantic_root = state_dir.join("semantic-store");
                    (state_dir, semantic_root)
                };
                if !semantic_root.join("store.marker.json").exists() {
                    anyhow::bail!(
                        "semantic store not found at {}; start the server once (or run any \
                         brain_* operation) to create it before recording RPO/RTO",
                        semantic_root.display()
                    );
                }
                let store = llm_wiki::semantic::SemanticStore::open(
                    &semantic_root,
                    llm_wiki::semantic::SemanticConfig::enabled_for(&state_dir),
                )?;
                // WRITE branch: at least one of --rpo / --rto supplied, OR an
                // explicit --met / --not-met flag is set. Without ANY of these
                // the command is a READ.
                let wants_write = rpo.is_some() || rto.is_some() || met || not_met;
                if wants_write {
                    if met && not_met {
                        anyhow::bail!("--met and --not-met are mutually exclusive");
                    }
                    let rpo_v = rpo.ok_or_else(|| {
                        anyhow::anyhow!(
                            "writing RPO/RTO requires both --rpo <minutes> and --rto <minutes>"
                        )
                    })?;
                    let rto_v = rto.ok_or_else(|| {
                        anyhow::anyhow!(
                            "writing RPO/RTO requires both --rpo <minutes> and --rto <minutes>"
                        )
                    })?;
                    let met_v = if met {
                        true
                    } else if not_met {
                        false
                    } else {
                        // Preserve the prior `last_met` if neither flag is
                        // set (operator is updating just the minute targets).
                        store
                            .read_rpo_rto()?
                            .map(|prior| prior.last_met)
                            .unwrap_or(false)
                    };
                    let record = store.record_rpo_rto(rpo_v, rto_v, met_v)?;
                    if is_json(&format) {
                        println!("{}", serde_json::to_string_pretty(&record)?);
                    } else {
                        println!(
                            "Recorded RPO/RTO: rpo={}min rto={}min last_met={}",
                            record.rpo_minutes, record.rto_minutes, record.last_met
                        );
                    }
                } else {
                    let record = store.read_rpo_rto()?;
                    match record {
                        Some(value) => {
                            if is_json(&format) {
                                println!("{}", serde_json::to_string_pretty(&value)?);
                            } else {
                                println!(
                                    "RPO/RTO: rpo={}min rto={}min last_met={}",
                                    value.rpo_minutes, value.rto_minutes, value.last_met
                                );
                            }
                        }
                        None => {
                            if is_json(&format) {
                                println!("null");
                            } else {
                                println!("No RPO/RTO recorded yet");
                            }
                        }
                    }
                }
            }
        },
    }

    Ok(())
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn is_json(format: &Option<String>) -> bool {
    format.as_deref() == Some("json")
}

fn init_logging(
    command: &Commands,
    config_path: &std::path::Path,
) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::prelude::*;

    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "llm_wiki=info,warn".into());

    let is_serve = matches!(command, Commands::Serve { .. });

    if !is_serve {
        tracing_subscriber::fmt()
            .compact()
            .with_env_filter(env_filter)
            .with_writer(RedactingMakeWriter::new(std::io::stderr))
            .init();
        return None;
    }

    let logging_cfg = config::load_global(config_path)
        .map(|g| g.logging)
        .unwrap_or_default();

    if logging_cfg.log_path.is_empty() {
        if logging_cfg.log_format == "json" {
            tracing_subscriber::fmt()
                .json()
                .with_env_filter(env_filter)
                .with_writer(RedactingMakeWriter::new(std::io::stderr))
                .init();
        } else {
            tracing_subscriber::fmt()
                .compact()
                .with_env_filter(env_filter)
                .with_writer(RedactingMakeWriter::new(std::io::stderr))
                .init();
        }
        return None;
    }

    let log_path = std::path::PathBuf::from(&logging_cfg.log_path);
    if let Err(e) = std::fs::create_dir_all(&log_path) {
        eprintln!(
            "warning: failed to create log directory {}: {e}",
            log_path.display()
        );
        tracing_subscriber::fmt()
            .compact()
            .with_env_filter(env_filter)
            .with_writer(RedactingMakeWriter::new(std::io::stderr))
            .init();
        return None;
    }

    let rotation = match logging_cfg.log_rotation.as_str() {
        "hourly" => tracing_appender::rolling::Rotation::HOURLY,
        "never" => tracing_appender::rolling::Rotation::NEVER,
        _ => tracing_appender::rolling::Rotation::DAILY,
    };

    let mut builder = tracing_appender::rolling::RollingFileAppender::builder()
        .rotation(rotation)
        .filename_prefix("wiki")
        .filename_suffix("log");

    if logging_cfg.log_max_files > 0 {
        builder = builder.max_log_files(logging_cfg.log_max_files as usize);
    }

    let file_appender = match builder.build(&log_path) {
        Ok(appender) => appender,
        Err(e) => {
            eprintln!(
                "warning: failed to create log file in {}: {e}",
                log_path.display()
            );
            tracing_subscriber::fmt()
                .compact()
                .with_env_filter(env_filter)
                .with_writer(RedactingMakeWriter::new(std::io::stderr))
                .init();
            return None;
        }
    };

    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);

    if logging_cfg.log_format == "json" {
        let stderr_layer = tracing_subscriber::fmt::layer()
            .json()
            .with_writer(RedactingMakeWriter::new(std::io::stderr));
        let file_layer = tracing_subscriber::fmt::layer()
            .json()
            .with_writer(RedactingMakeWriter::new(non_blocking));
        tracing_subscriber::registry()
            .with(env_filter)
            .with(stderr_layer)
            .with(file_layer)
            .init();
    } else {
        let stderr_layer = tracing_subscriber::fmt::layer()
            .compact()
            .with_writer(RedactingMakeWriter::new(std::io::stderr));
        let file_layer = tracing_subscriber::fmt::layer()
            .compact()
            .with_writer(RedactingMakeWriter::new(non_blocking));
        tracing_subscriber::registry()
            .with(env_filter)
            .with(stderr_layer)
            .with(file_layer)
            .init();
    }

    Some(guard)
}
