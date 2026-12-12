use std::{fs, path::Path};

use llm_wiki::config::*;

// ── load_global ───────────────────────────────────────────────────────────────

#[test]
fn load_global_parses_valid_config() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(
        &path,
        r#"
[global]
default_wiki = "research"

[[wikis]]
name = "research"
path = "/tmp/research"

[defaults]
search_top_k = 15

[validation]
type_strictness = "strict"
"#,
    )
    .unwrap();

    let config = load_global(&path).unwrap();
    assert_eq!(config.global.default_wiki, "research");
    assert_eq!(config.wikis.len(), 1);
    assert_eq!(config.wikis[0].name, "research");
    assert_eq!(config.defaults.search_top_k, 15);
    assert_eq!(config.validation.type_strictness, "strict");
}

#[test]
fn load_global_returns_defaults_when_missing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let config = load_global(&path).unwrap();
    assert_eq!(config.defaults.search_top_k, 10);
    assert_eq!(config.defaults.output_format, "text");
    assert_eq!(config.index.memory_budget_mb, 50);
    assert_eq!(config.index.tokenizer, "en_stem_th");
}

#[test]
fn load_global_returns_error_on_malformed_toml() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(&path, "this is not valid toml [[[").unwrap();
    assert!(load_global(&path).is_err());
}

// ── load_wiki ─────────────────────────────────────────────────────────────────

#[test]
fn load_wiki_returns_defaults_when_missing() {
    let dir = tempfile::tempdir().unwrap();
    let config = load_wiki(dir.path()).unwrap();
    assert_eq!(config.name, "");
    assert!(config.defaults.is_none());
    assert!(config.graph.is_none());
}

#[test]
fn load_wiki_parses_ingest_auto_commit() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("wiki.toml"),
        "name = \"test\"\n\n[ingest]\nauto_commit = false\n",
    )
    .unwrap();
    let config = load_wiki(dir.path()).unwrap();
    assert!(!config.ingest.unwrap().auto_commit);
}

// ── resolve ───────────────────────────────────────────────────────────────────

#[test]
fn resolve_per_wiki_overrides_global() {
    let global = GlobalConfig {
        defaults: Defaults {
            search_top_k: 10,
            ..Default::default()
        },
        validation: ValidationConfig {
            type_strictness: "loose".into(),
        },
        ..Default::default()
    };
    let per_wiki = WikiConfig {
        defaults: Some(Defaults {
            search_top_k: 25,
            ..Default::default()
        }),
        validation: Some(ValidationConfig {
            type_strictness: "strict".into(),
        }),
        ..Default::default()
    };
    let resolved = resolve(&global, &per_wiki);
    assert_eq!(resolved.defaults.search_top_k, 25);
    assert_eq!(resolved.validation.type_strictness, "strict");
}

#[test]
fn resolve_falls_back_to_global_when_per_wiki_absent() {
    let global = GlobalConfig {
        defaults: Defaults {
            search_top_k: 10,
            ..Default::default()
        },
        ..Default::default()
    };
    let resolved = resolve(&global, &WikiConfig::default());
    assert_eq!(resolved.defaults.search_top_k, 10);
}

#[test]
fn resolve_per_wiki_overrides_graph() {
    let global = GlobalConfig {
        graph: GraphConfig {
            depth: 3,
            ..Default::default()
        },
        ..Default::default()
    };
    let per_wiki = WikiConfig {
        graph: Some(GraphConfig {
            depth: 5,
            ..Default::default()
        }),
        ..Default::default()
    };
    let resolved = resolve(&global, &per_wiki);
    assert_eq!(resolved.graph.depth, 5);
}

#[test]
fn resolve_global_only_sections_always_from_global() {
    let global = GlobalConfig {
        index: IndexConfig {
            memory_budget_mb: 100,
            tokenizer: "default".into(),
            ..Default::default()
        },
        serve: ServeConfig {
            http_port: 9090,
            ..Default::default()
        },
        ..Default::default()
    };
    let resolved = resolve(&global, &WikiConfig::default());
    assert_eq!(resolved.index.memory_budget_mb, 100);
    assert_eq!(resolved.index.tokenizer, "default");
    assert_eq!(resolved.serve.http_port, 9090);
}

#[test]
fn resolve_per_wiki_overrides_ingest() {
    let global = GlobalConfig {
        ingest: IngestConfig { auto_commit: true },
        ..Default::default()
    };
    let per_wiki = WikiConfig {
        ingest: Some(IngestConfig { auto_commit: false }),
        ..Default::default()
    };
    let resolved = resolve(&global, &per_wiki);
    assert!(!resolved.ingest.auto_commit);
}

// ── save / roundtrip ──────────────────────────────────────────────────────────

#[test]
fn save_wiki_roundtrips() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = WikiConfig {
        name: "test".into(),
        description: "A test wiki".into(),
        defaults: Some(Defaults {
            search_top_k: 25,
            ..Default::default()
        }),
        graph: Some(GraphConfig {
            depth: 5,
            ..Default::default()
        }),
        ..Default::default()
    };
    save_wiki(&cfg, dir.path()).unwrap();

    let loaded = load_wiki(dir.path()).unwrap();
    assert_eq!(loaded.name, "test");
    assert_eq!(loaded.description, "A test wiki");
    assert_eq!(loaded.defaults.unwrap().search_top_k, 25);
    assert_eq!(loaded.graph.unwrap().depth, 5);
}

#[test]
fn save_global_creates_parent_dirs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deep/nested/config.toml");
    let config = GlobalConfig::default();
    save_global(&config, &path).unwrap();
    assert!(path.exists());
}

// ── set_global_config_value ───────────────────────────────────────────────────

#[test]
fn set_global_sets_defaults_key() {
    let mut g = GlobalConfig::default();
    set_global_config_value(&mut g, "defaults.search_top_k", "30").unwrap();
    assert_eq!(g.defaults.search_top_k, 30);
}

#[test]
fn set_global_sets_output_format() {
    let mut g = GlobalConfig::default();
    set_global_config_value(&mut g, "defaults.output_format", "json").unwrap();
    assert_eq!(g.defaults.output_format, "json");
}

#[test]
fn set_global_sets_index_keys() {
    let mut g = GlobalConfig::default();
    set_global_config_value(&mut g, "index.memory_budget_mb", "100").unwrap();
    set_global_config_value(&mut g, "index.tokenizer", "default").unwrap();
    assert_eq!(g.index.memory_budget_mb, 100);
    assert_eq!(g.index.tokenizer, "default");
}

#[test]
fn set_global_sets_logging_keys() {
    let mut g = GlobalConfig::default();
    set_global_config_value(&mut g, "logging.log_path", "/tmp/logs").unwrap();
    set_global_config_value(&mut g, "logging.log_rotation", "hourly").unwrap();
    set_global_config_value(&mut g, "logging.log_max_files", "14").unwrap();
    set_global_config_value(&mut g, "logging.log_format", "json").unwrap();
    assert_eq!(g.logging.log_path, "/tmp/logs");
    assert_eq!(g.logging.log_rotation, "hourly");
    assert_eq!(g.logging.log_max_files, 14);
    assert_eq!(g.logging.log_format, "json");
}

#[test]
fn set_global_sets_serve_keys() {
    let mut g = GlobalConfig::default();
    set_global_config_value(&mut g, "serve.max_restarts", "5").unwrap();
    set_global_config_value(&mut g, "serve.restart_backoff", "3").unwrap();
    set_global_config_value(&mut g, "serve.heartbeat_secs", "30").unwrap();
    set_global_config_value(&mut g, "serve.mcp_session_keep_alive_secs", "7200").unwrap();
    set_global_config_value(&mut g, "serve.mcp_init_timeout_secs", "45").unwrap();
    set_global_config_value(&mut g, "serve.mcp_completed_cache_ttl_secs", "120").unwrap();
    set_global_config_value(&mut g, "serve.mcp_tool_call_timeout_secs", "180").unwrap();
    set_global_config_value(&mut g, "serve.mcp_stateful_mode", "true").unwrap();
    set_global_config_value(&mut g, "serve.mcp_json_response", "false").unwrap();
    assert_eq!(g.serve.max_restarts, 5);
    assert_eq!(g.serve.restart_backoff, 3);
    assert_eq!(g.serve.heartbeat_secs, 30);
    assert_eq!(g.serve.mcp_session_keep_alive_secs, 7200);
    assert_eq!(g.serve.mcp_init_timeout_secs, 45);
    assert_eq!(g.serve.mcp_completed_cache_ttl_secs, 120);
    assert_eq!(g.serve.mcp_tool_call_timeout_secs, 180);
    assert!(g.serve.mcp_stateful_mode);
    assert!(!g.serve.mcp_json_response);
}

#[test]
fn set_global_rejects_unknown_key() {
    let mut g = GlobalConfig::default();
    assert!(set_global_config_value(&mut g, "nonexistent.key", "v").is_err());
}

// ── set_wiki_config_value ─────────────────────────────────────────────────────

#[test]
fn set_wiki_sets_defaults_key() {
    let mut cfg = WikiConfig::default();
    set_wiki_config_value(&mut cfg, "defaults.search_top_k", "42").unwrap();
    assert_eq!(cfg.defaults.unwrap().search_top_k, 42);
}

#[test]
fn set_wiki_sets_output_format() {
    let mut cfg = WikiConfig::default();
    set_wiki_config_value(&mut cfg, "defaults.output_format", "json").unwrap();
    assert_eq!(cfg.defaults.unwrap().output_format, "json");
}

#[test]
fn set_wiki_sets_graph_keys() {
    let mut cfg = WikiConfig::default();
    set_wiki_config_value(&mut cfg, "graph.format", "dot").unwrap();
    set_wiki_config_value(&mut cfg, "graph.depth", "5").unwrap();
    let g = cfg.graph.unwrap();
    assert_eq!(g.format, "dot");
    assert_eq!(g.depth, 5);
}

#[test]
fn set_wiki_sets_validation_key() {
    let mut cfg = WikiConfig::default();
    set_wiki_config_value(&mut cfg, "validation.type_strictness", "strict").unwrap();
    assert_eq!(cfg.validation.unwrap().type_strictness, "strict");
}

#[test]
fn set_wiki_sets_read_no_frontmatter() {
    let mut cfg = WikiConfig::default();
    set_wiki_config_value(&mut cfg, "read.no_frontmatter", "true").unwrap();
    assert!(cfg.read.unwrap().no_frontmatter);
}

#[test]
fn set_wiki_sets_ingest_auto_commit() {
    let mut cfg = WikiConfig::default();
    set_wiki_config_value(&mut cfg, "ingest.auto_commit", "false").unwrap();
    assert!(!cfg.ingest.unwrap().auto_commit);
}

#[test]
fn set_wiki_rejects_global_only_keys() {
    let mut cfg = WikiConfig::default();
    for key in &[
        "serve.http",
        "serve.http_port",
        "serve.http_allowed_hosts",
        "serve.acp",
        "serve.max_restarts",
        "serve.restart_backoff",
        "serve.heartbeat_secs",
        "serve.mcp_session_keep_alive_secs",
        "serve.mcp_init_timeout_secs",
        "serve.mcp_completed_cache_ttl_secs",
        "serve.mcp_tool_call_timeout_secs",
        "serve.mcp_stateful_mode",
        "serve.mcp_json_response",
        "index.auto_rebuild",
        "index.auto_recovery",
        "index.memory_budget_mb",
        "index.tokenizer",
        "logging.log_path",
        "logging.log_rotation",
        "logging.log_max_files",
        "logging.log_format",
        "global.default_wiki",
    ] {
        let result = set_wiki_config_value(&mut cfg, key, "x");
        assert!(result.is_err(), "expected error for key: {key}");
        assert!(
            result.unwrap_err().to_string().contains("global-only"),
            "expected global-only error for key: {key}"
        );
    }
}

#[test]
fn set_wiki_rejects_unknown_key() {
    let mut cfg = WikiConfig::default();
    let result = set_wiki_config_value(&mut cfg, "nonexistent.key", "value");
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("unknown key"));
}

// ── Defaults ──────────────────────────────────────────────────────────────────

#[test]
fn defaults_output_format() {
    assert_eq!(Defaults::default().output_format, "text");
}

#[test]
fn index_config_defaults() {
    let cfg = IndexConfig::default();
    assert!(!cfg.auto_rebuild);
    assert!(cfg.auto_recovery);
    assert_eq!(cfg.memory_budget_mb, 50);
    assert_eq!(cfg.tokenizer, "en_stem_th");
}

#[test]
fn logging_config_defaults() {
    let cfg = LoggingConfig::default();
    assert!(Path::new(&cfg.log_path).ends_with(Path::new(".llm-wiki").join("logs")));
    assert_eq!(cfg.log_rotation, "daily");
    assert_eq!(cfg.log_max_files, 7);
    assert_eq!(cfg.log_format, "text");
}

#[test]
fn serve_config_defaults() {
    let cfg = ServeConfig::default();
    assert_eq!(cfg.max_restarts, 10);
    assert_eq!(cfg.restart_backoff, 1);
    assert_eq!(cfg.heartbeat_secs, 60);
    assert_eq!(cfg.mcp_session_keep_alive_secs, 21_600);
    assert_eq!(cfg.mcp_init_timeout_secs, 60);
    assert_eq!(cfg.mcp_completed_cache_ttl_secs, 60);
    // The MCP tool-call timeout must default well above the 30 s hardcoded
    // value that was found too short for reasoning-model extractions
    // (glm-4.6/glm-5.2 routinely spend 15-30 s on `reasoning_content` before
    // writing the final `content` — anything ≤ 30 s drops the response on
    // the floor as an empty-content "EOF while parsing" error).
    assert_eq!(cfg.mcp_tool_call_timeout_secs, 300);
    assert!(!cfg.mcp_stateful_mode);
    assert!(cfg.mcp_json_response);
}

#[test]
fn ingest_config_defaults() {
    assert!(IngestConfig::default().auto_commit);
}

// ── get_config_value ──────────────────────────────────────────────────────────

#[test]
fn get_config_value_reads_resolved_keys() {
    let global = GlobalConfig {
        defaults: Defaults {
            search_top_k: 42,
            output_format: "json".into(),
            ..Default::default()
        },
        ..Default::default()
    };
    let resolved = resolve(&global, &WikiConfig::default());

    assert_eq!(
        get_config_value(&resolved, &global, "defaults.search_top_k"),
        "42"
    );
    assert_eq!(
        get_config_value(&resolved, &global, "defaults.output_format"),
        "json"
    );
}

#[test]
fn get_config_value_reads_global_only_keys() {
    let global = GlobalConfig {
        index: IndexConfig {
            memory_budget_mb: 100,
            tokenizer: "default".into(),
            ..Default::default()
        },
        serve: ServeConfig {
            http_port: 9090,
            mcp_session_keep_alive_secs: 7200,
            mcp_init_timeout_secs: 45,
            mcp_completed_cache_ttl_secs: 120,
            mcp_stateful_mode: true,
            mcp_json_response: false,
            ..Default::default()
        },
        logging: LoggingConfig {
            log_format: "json".into(),
            ..Default::default()
        },
        ..Default::default()
    };
    let resolved = resolve(&global, &WikiConfig::default());

    assert_eq!(
        get_config_value(&resolved, &global, "index.memory_budget_mb"),
        "100"
    );
    assert_eq!(
        get_config_value(&resolved, &global, "index.tokenizer"),
        "default"
    );
    assert_eq!(
        get_config_value(&resolved, &global, "serve.http_port"),
        "9090"
    );
    assert_eq!(
        get_config_value(&resolved, &global, "serve.mcp_session_keep_alive_secs"),
        "7200"
    );
    assert_eq!(
        get_config_value(&resolved, &global, "serve.mcp_init_timeout_secs"),
        "45"
    );
    assert_eq!(
        get_config_value(&resolved, &global, "serve.mcp_completed_cache_ttl_secs"),
        "120"
    );
    assert_eq!(
        get_config_value(&resolved, &global, "serve.mcp_stateful_mode"),
        "true"
    );
    assert_eq!(
        get_config_value(&resolved, &global, "serve.mcp_json_response"),
        "false"
    );
    assert_eq!(
        get_config_value(&resolved, &global, "logging.log_format"),
        "json"
    );
}

#[test]
fn get_config_value_returns_per_wiki_override() {
    let global = GlobalConfig {
        defaults: Defaults {
            search_top_k: 10,
            ..Default::default()
        },
        ..Default::default()
    };
    let per_wiki = WikiConfig {
        defaults: Some(Defaults {
            search_top_k: 25,
            ..Default::default()
        }),
        ..Default::default()
    };
    let resolved = resolve(&global, &per_wiki);

    assert_eq!(
        get_config_value(&resolved, &global, "defaults.search_top_k"),
        "25"
    );
}

#[test]
fn get_config_value_unknown_key() {
    let global = GlobalConfig::default();
    let resolved = resolve(&global, &WikiConfig::default());

    assert!(get_config_value(&resolved, &global, "nonexistent.key").contains("unknown"));
}

// ── SearchConfig ──────────────────────────────────────────────────────────────

#[test]
fn search_config_default_has_four_built_ins() {
    let sc = SearchConfig::default();
    assert_eq!(sc.status.get("active").copied(), Some(1.0_f32));
    assert_eq!(sc.status.get("draft").copied(), Some(0.8_f32));
    assert_eq!(sc.status.get("archived").copied(), Some(0.3_f32));
    assert_eq!(sc.status.get("unknown").copied(), Some(0.9_f32));
}

#[test]
fn search_config_roundtrips_custom_entries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(
        &path,
        r#"
[search.status]
active     = 1.0
draft      = 0.8
archived   = 0.3
unknown    = 0.9
verified   = 1.0
stub       = 0.6
deprecated = 0.1
"#,
    )
    .unwrap();

    let config = load_global(&path).unwrap();
    let sc = &config.search;
    assert_eq!(sc.status.get("active").copied(), Some(1.0_f32));
    assert_eq!(sc.status.get("stub").copied(), Some(0.6_f32));
    assert_eq!(sc.status.get("deprecated").copied(), Some(0.1_f32));
    assert_eq!(sc.status.get("verified").copied(), Some(1.0_f32));
}

#[test]
fn resolve_search_status_merges_per_wiki() {
    let global = GlobalConfig {
        search: SearchConfig {
            status: [
                ("active".into(), 1.0_f32),
                ("draft".into(), 0.8),
                ("archived".into(), 0.3),
                ("unknown".into(), 0.9),
            ]
            .into_iter()
            .collect(),
        },
        ..Default::default()
    };
    let per_wiki = WikiConfig {
        search: Some(SearchConfig {
            status: [
                ("archived".into(), 0.0_f32), // override
                ("stub".into(), 0.6),         // add
            ]
            .into_iter()
            .collect(),
        }),
        ..Default::default()
    };
    let resolved = resolve(&global, &per_wiki);
    assert_eq!(
        resolved.search.status.get("active").copied(),
        Some(1.0_f32),
        "active inherited"
    );
    assert_eq!(
        resolved.search.status.get("draft").copied(),
        Some(0.8_f32),
        "draft inherited"
    );
    assert_eq!(
        resolved.search.status.get("archived").copied(),
        Some(0.0_f32),
        "archived overridden"
    );
    assert_eq!(
        resolved.search.status.get("unknown").copied(),
        Some(0.9_f32),
        "unknown inherited"
    );
    assert_eq!(
        resolved.search.status.get("stub").copied(),
        Some(0.6_f32),
        "stub added by wiki"
    );
}

// ── types registry in wiki.toml ──────────────────────────────────────────────

#[test]
fn load_wiki_parses_types() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("wiki.toml"),
        r#"
name = "research"
description = "ML research"

[types.default]
schema = "schemas/base.json"
description = "Fallback for unrecognized types"

[types.concept]
schema = "schemas/concept.json"
description = "Synthesized knowledge"

[types.paper]
schema = "schemas/paper.json"
description = "Academic source"
"#,
    )
    .unwrap();

    let config = load_wiki(dir.path()).unwrap();
    assert_eq!(config.name, "research");
    assert_eq!(config.types.len(), 3);
    assert_eq!(config.types["default"].schema, "schemas/base.json");
    assert_eq!(config.types["concept"].schema, "schemas/concept.json");
    assert_eq!(config.types["concept"].description, "Synthesized knowledge");
    assert_eq!(config.types["paper"].schema, "schemas/paper.json");
}

#[test]
fn load_wiki_empty_types_when_absent() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("wiki.toml"), "name = \"test\"\n").unwrap();

    let config = load_wiki(dir.path()).unwrap();
    assert!(config.types.is_empty());
}

#[test]
fn save_wiki_roundtrips_types() {
    let dir = tempfile::tempdir().unwrap();
    let mut types = std::collections::HashMap::new();
    types.insert(
        "concept".into(),
        TypeEntry {
            schema: "schemas/concept.json".into(),
            description: "Synthesized knowledge".into(),
        },
    );
    let cfg = WikiConfig {
        name: "test".into(),
        types,
        ..Default::default()
    };
    save_wiki(&cfg, dir.path()).unwrap();

    let loaded = load_wiki(dir.path()).unwrap();
    assert_eq!(loaded.types.len(), 1);
    assert_eq!(loaded.types["concept"].schema, "schemas/concept.json");
    assert_eq!(loaded.types["concept"].description, "Synthesized knowledge");
}

// ── wiki_root ─────────────────────────────────────────────────────────────────

#[test]
fn wiki_config_wiki_root_defaults_to_wiki() {
    let cfg: WikiConfig = toml::from_str("name = \"test\"\n").unwrap();
    assert_eq!(cfg.wiki_root, "wiki");
}

#[test]
fn wiki_config_wiki_root_parses_custom_value() {
    let cfg: WikiConfig = toml::from_str("name = \"test\"\nwiki_root = \"skills\"\n").unwrap();
    assert_eq!(cfg.wiki_root, "skills");
}

#[test]
fn graph_config_snapshot_defaults() {
    let cfg = GraphConfig::default();
    assert!(cfg.snapshot);
    assert_eq!(cfg.snapshot_keep, 3);
    assert_eq!(cfg.snapshot_format, "bincode+lz4");
}

// ── ProviderSection ───────────────────────────────────────────────────────────
// Covers the `[provider]` wiring that `server.rs::serve` uses to decide
// whether to construct a `ZaiHttpAdapter` and call `with_ai_provider`. Before
// this section existed, `brain_extract`/`brain_propose` failed on every
// deployment ("AI provider not configured") regardless of config, because
// nothing in the CLI entry point ever called `with_ai_provider` at all.

#[test]
fn provider_section_disabled_by_default() {
    let cfg = GlobalConfig::default();
    assert!(!cfg.provider.enabled);
    assert!(cfg.provider.resolve().unwrap().is_none());
}

#[test]
fn provider_section_default_still_resolves_to_none_even_if_toml_omits_provider() {
    // A config.toml with no [provider] table at all — the common case for
    // every deployment created before this feature existed — must keep
    // behaving exactly as before: no provider, no error.
    let global: GlobalConfig = toml::from_str(
        r#"
[global]
default_wiki = "brain"
"#,
    )
    .unwrap();
    assert!(!global.provider.enabled);
    assert!(global.provider.resolve().unwrap().is_none());
}

#[test]
fn provider_section_enabled_without_compliance_decision_is_fail_closed() {
    let mut cfg = GlobalConfig::default();
    cfg.provider.enabled = true;
    // compliance_user_decision left empty — §8.2 gate must refuse, not
    // silently proceed or default to some placeholder consent.
    let err = cfg.provider.resolve().unwrap_err();
    assert!(err.to_string().contains("compliance_user_decision"));
}

#[test]
fn provider_section_enabled_with_whitespace_only_decision_is_still_fail_closed() {
    let mut cfg = GlobalConfig::default();
    cfg.provider.enabled = true;
    cfg.provider.compliance_user_decision = "   ".to_owned();
    assert!(cfg.provider.resolve().is_err());
}

#[test]
fn provider_section_enabled_with_compliance_resolves_to_adapter_shape() {
    let mut cfg = GlobalConfig::default();
    cfg.provider.enabled = true;
    cfg.provider.base_url = "https://example.test/v1/chat/completions".to_owned();
    cfg.provider.api_key_env = "MY_KEY_VAR".to_owned();
    cfg.provider.routine_model = "test-model".to_owned();
    cfg.provider.compliance_user_decision = "approved for testing".to_owned();

    let (provider_config, compliance) = cfg.provider.resolve().unwrap().unwrap();

    assert_eq!(
        provider_config.base_url,
        "https://example.test/v1/chat/completions"
    );
    assert_eq!(provider_config.api_key_ref, "env:MY_KEY_VAR");
    assert_eq!(provider_config.routine_model, "test-model");
    assert!(!provider_config.kill_switch);
    assert_eq!(compliance.user_decision, "approved for testing");
    assert_eq!(compliance.endpoint, provider_config.base_url);
    // acknowledged_at must be a real timestamp, not left blank.
    assert!(!compliance.acknowledged_at.is_empty());
}

#[test]
fn provider_section_defaults_match_zai_test_convention() {
    // Matches the shape `tests/adversarial_corpus_live_v1.rs` builds by hand
    // from ZAI_ENDPOINT/ZAI_API_KEY/ZAI_MODEL env vars, so an operator who
    // already knows that convention gets the same defaults from config.toml.
    let cfg = ProviderSection::default();
    assert_eq!(
        cfg.base_url,
        "https://api.z.ai/api/coding/paas/v4/chat/completions"
    );
    assert_eq!(cfg.api_key_env, "ZAI_API_KEY");
    assert_eq!(cfg.routine_model, "glm-4.6");
    assert_eq!(cfg.reasoning_model, "glm-4.6");
}

#[test]
fn provider_section_default_timeout_is_600_seconds() {
    // Found live 2026-07-19: the previous hardcoded 60 s `reqwest` client
    // timeout was too short for `brain_extract` against reasoning models —
    // a single 4 KB chunk took ~119 s of `reasoning_content` before the
    // final answer. The default must sit well above that.
    let cfg = ProviderSection::default();
    assert_eq!(cfg.timeout_secs, 600);
}

#[test]
fn set_global_sets_provider_keys() {
    let mut g = GlobalConfig::default();
    set_global_config_value(&mut g, "provider.enabled", "true").unwrap();
    set_global_config_value(&mut g, "provider.base_url", "https://x.test/v1").unwrap();
    set_global_config_value(&mut g, "provider.api_key_env", "X_KEY").unwrap();
    set_global_config_value(&mut g, "provider.routine_model", "m1").unwrap();
    set_global_config_value(&mut g, "provider.reasoning_model", "m2").unwrap();
    set_global_config_value(&mut g, "provider.compliance_user_decision", "approved").unwrap();
    set_global_config_value(&mut g, "provider.timeout_secs", "240").unwrap();
    assert!(g.provider.enabled);
    assert_eq!(g.provider.base_url, "https://x.test/v1");
    assert_eq!(g.provider.api_key_env, "X_KEY");
    assert_eq!(g.provider.routine_model, "m1");
    assert_eq!(g.provider.reasoning_model, "m2");
    assert_eq!(g.provider.compliance_user_decision, "approved");
    assert_eq!(g.provider.timeout_secs, 240);
}

#[test]
fn get_config_value_reads_provider_keys() {
    let mut global = GlobalConfig::default();
    global.provider.enabled = true;
    global.provider.compliance_user_decision = "approved".to_owned();
    let resolved = resolve(&global, &WikiConfig::default());

    assert_eq!(
        get_config_value(&resolved, &global, "provider.enabled"),
        "true"
    );
    assert_eq!(
        get_config_value(&resolved, &global, "provider.compliance_user_decision"),
        "approved"
    );
}

#[test]
fn set_wiki_config_value_rejects_provider_key_as_global_only() {
    let mut wiki_cfg = WikiConfig::default();
    assert!(set_wiki_config_value(&mut wiki_cfg, "provider.enabled", "true").is_err());
}
