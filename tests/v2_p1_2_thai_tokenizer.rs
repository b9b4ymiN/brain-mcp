//! v2 P1.2 — Thai page search via the `en_stem_th` tokenizer.
//!
//! DoD (design doc P1.2): "ค้นหา" finds a page containing "ผลค้นหา";
//! English queries are no worse than the `en_stem` baseline (checked in
//! `v2_p1_1_thai_eval::english_queries_no_worse_than_en_stem_baseline` and
//! the unit tests in `src/thai_tokenizer.rs`). An index built by an older
//! binary with `en_stem` is rebuilt on mount when the config says
//! `en_stem_th`, so search does not silently break after an upgrade.

mod v2_harness;

use std::fs;

use llm_wiki::engine::WikiEngine;
use serde_json::json;
use v2_harness::*;

fn write_page(h: &Harness, space: &str, slug: &str, title: &str, body: &str) {
    let repo = h.root().join(space);
    let dir = repo.join("wiki").join("concepts");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(format!("{slug}.md")),
        format!("---\ntitle: \"{title}\"\nstatus: active\ntype: concept\n---\n\n{body}\n"),
    )
    .unwrap();
    llm_wiki::git::commit(&repo, "page").unwrap();
}

async fn slugs(h: &Harness, query: &str) -> Vec<String> {
    let v = h
        .call(ADMIN, "wiki_search", json!({"query": query, "wiki": "personal"}))
        .await
        .unwrap();
    v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["slug"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn thai_substring_finds_page() {
    let h = harness();
    write_page(&h, "personal", "results", "ผลค้นหา", "หน้านี้อธิบายผลค้นหาในวิกิ");
    write_page(&h, "personal", "other", "เรื่องอื่น", "ไม่มีคำที่ค้น");
    h.engine.rebuild_index("personal").unwrap();
    assert_eq!(slugs(&h, "ค้นหา").await, vec!["concepts/results"]);
    // a single Thai character still searches (unigram)
    assert!(slugs(&h, "ผลค้นหา").await.contains(&"concepts/results".to_owned()));
}

#[tokio::test]
async fn en_stem_index_is_rebuilt_when_config_switches_to_en_stem_th() {
    let h = harness_with_tokenizer(Some("en_stem"));
    write_page(&h, "personal", "results", "ผลค้นหา", "หน้านี้อธิบายผลค้นหาในวิกิ");
    h.engine.rebuild_index("personal").unwrap();
    // old analyzer: the Thai substring is not found
    assert!(slugs(&h, "ค้นหา").await.is_empty());

    let mut cfg = llm_wiki::config::load_global(&h.config_path).unwrap();
    cfg.index.tokenizer = "en_stem_th".into();
    llm_wiki::config::save_global(&cfg, &h.config_path).unwrap();

    // A CLI command (any process but `serve`) must leave the index alone:
    // an older server may still have it open.
    llm_wiki::engine::set_rebuild_on_tokenizer_change(false);
    {
        let engine = WikiEngine::build(&h.config_path).unwrap();
        let state = engine.state.read();
        let space = state.space("personal").unwrap();
        assert_eq!(
            space.index_manager.tokenizer_on_disk().as_deref(),
            Some("en_stem")
        );
    }

    // the server mounts the spaces again, as a restart after upgrade does
    llm_wiki::engine::set_rebuild_on_tokenizer_change(true);
    let engine = WikiEngine::build(&h.config_path).unwrap();
    {
        let state = engine.state.read();
        let space = state.space("personal").unwrap();
        assert_eq!(
            space.index_manager.tokenizer_on_disk().as_deref(),
            Some("en_stem_th")
        );
    }
    let state = engine.state.read();
    let found = llm_wiki::ops::search(
        &state,
        "personal",
        &llm_wiki::ops::SearchParams {
            query: "ค้นหา",
            type_filter: None,
            no_excerpt: true,
            top_k: Some(5),
            include_sections: false,
            cross_wiki: false,
        },
    );
    let found = found.unwrap();
    assert_eq!(found.results.len(), 1);
}
