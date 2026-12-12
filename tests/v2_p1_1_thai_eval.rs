//! v2 P1.1 — Thai retrieval eval: 50 queries over a synthetic Thai/English
//! corpus (`evals/thai/thai_eval_v1.json`), scored at k = 5.
//!
//! DoD (design doc P1.1): one command prints the score, it runs with the
//! normal test suite, and a baseline exists from before the fix.
//!
//! - `cargo test --test v2_p1_1_thai_eval -- --nocapture` runs the gate:
//!   `brain_recall` with the default tokenizer must reach success@5 ≥ 0.70
//!   (the design doc's "p@5 ≥ 0.7", P1.4) and prints the report.
//! - `make thai-eval` (or adding `--include-ignored`) also prints the
//!   comparison matrix, including the pre-fix baseline: `wiki_search` and
//!   `brain_recall` on an index built with the old `en_stem` tokenizer.
//!
//! Metrics, per tool and tokenizer:
//! - success@5: share of queries with at least one expected item in the top
//!   5. This is the number the design doc's p@5 gate is checked against,
//!   because most queries have exactly one right answer, which caps strict
//!   precision@5 at 0.2.
//! - precision@5: expected items in the top 5 / 5 (strict IR definition).
//! - MRR@5: mean reciprocal rank of the first expected item.

mod v2_harness;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use llm_wiki::semantic::{ClaimDraft, ConfirmCommand, PrivacyLabel, ProposeUserAssertionCommand};
use serde_json::{Value, json};
use v2_harness::*;

const K: usize = 5;
const GATE: f64 = 0.70;

fn eval_set() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("evals/thai/thai_eval_v1.json");
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

/// Load the corpus into a fresh two-space harness.
fn seeded(tokenizer: Option<&str>) -> (Harness, Value) {
    let set = eval_set();
    let h = harness_with_tokenizer(tokenizer);
    for space in ["personal", "company"] {
        let repo = h.root().join(space);
        let wiki = repo.join("wiki").join("concepts");
        fs::create_dir_all(&wiki).unwrap();
        for p in set["pages"].as_array().unwrap() {
            if p["space"] != space {
                continue;
            }
            let body = format!(
                "---\ntitle: \"{}\"\nsummary: \"{}\"\nstatus: active\ntype: concept\n---\n\n{}\n",
                p["title"].as_str().unwrap(),
                p["title"].as_str().unwrap(),
                p["body"].as_str().unwrap()
            );
            fs::write(wiki.join(format!("{}.md", p["slug"].as_str().unwrap())), body).unwrap();
        }
        llm_wiki::git::commit(&repo, "thai eval corpus").unwrap();
        h.engine.rebuild_index(space).unwrap();
    }
    let ctx = h.store.trusted_context();
    for (i, c) in set["claims"].as_array().unwrap().iter().enumerate() {
        h.store
            .propose_user_assertion(
                &ctx,
                ProposeUserAssertionCommand {
                    operation_id: format!("thai-p-{i}"),
                    utterance: format!("thai eval claim {i}").into_bytes(),
                    draft: ClaimDraft {
                        subject: c["subject"].as_str().unwrap().to_owned(),
                        predicate: c["predicate"].as_str().unwrap().to_owned(),
                        value: c["value"].clone(),
                        claim_kind: "user_assertion".to_owned(),
                        domain: Some("eval".to_owned()),
                        confidence_basis_points: 9_000,
                        privacy_label: PrivacyLabel::LocalOnly,
                        valid_from: None,
                        valid_to: None,
                        space: Some(c["space"].as_str().unwrap().to_owned()),
                    },
                },
            )
            .unwrap();
        h.store
            .confirm(
                &ctx,
                ConfirmCommand {
                    operation_id: format!("thai-c-{i}"),
                    proposal_operation_id: format!("thai-p-{i}"),
                },
            )
            .unwrap();
    }
    (h, set)
}

/// Normalise one result object to `page:<slug>` or `claim:<subject>|<predicate>`.
fn result_key(r: &Value) -> Option<String> {
    if let (Some(s), Some(p)) = (r["subject"].as_str(), r["predicate"].as_str()) {
        return Some(format!("claim:{s}|{p}"));
    }
    let slug = r["slug"]
        .as_str()
        .or_else(|| r["uri"].as_str())
        .or_else(|| r["id"].as_str())?;
    let last = slug.trim_end_matches('/').rsplit('/').next()?;
    Some(format!("page:{}", last.trim_end_matches(".md")))
}

/// Top-K keys for `query` through `tool`.
async fn top_k(h: &Harness, tool: &str, query: &str) -> Vec<String> {
    match tool {
        // pages only, both spaces, merged by score (pre-v2 read path)
        "wiki_search" => {
            let mut all: Vec<(f64, String)> = Vec::new();
            for space in ["personal", "company"] {
                let v = h
                    .call(
                        ADMIN,
                        "wiki_search",
                        json!({"query": query, "wiki": space, "top_k": K}),
                    )
                    .await
                    .unwrap_or(Value::Null);
                for r in v["results"].as_array().cloned().unwrap_or_default() {
                    if let Some(k) = result_key(&r) {
                        all.push((r["score"].as_f64().unwrap_or(0.0), k));
                    }
                }
            }
            all.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
            all.into_iter().map(|(_, k)| k).take(K).collect()
        }
        // claims only
        "brain_search" => {
            let v = h
                .call(ADMIN, "brain_search", json!({"query": query, "top_k": K}))
                .await
                .unwrap_or(Value::Null);
            v["results"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter_map(result_key)
                .take(K)
                .collect()
        }
        _ => {
            let v = h
                .call(DESKTOP, tool, json!({"query": query, "top_k": K}))
                .await
                .unwrap_or(Value::Null);
            v["results"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter_map(result_key)
                .take(K)
                .collect()
        }
    }
}

struct Report {
    success: f64,
    precision: f64,
    mrr: f64,
    by_category: BTreeMap<String, (usize, usize)>,
    misses: Vec<String>,
}

async fn run(tool: &str, tokenizer: Option<&str>) -> Report {
    let (h, set) = seeded(tokenizer);
    let queries = set["queries"].as_array().unwrap();
    let (mut hits, mut prec, mut rr) = (0usize, 0f64, 0f64);
    let mut by_category: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut misses = Vec::new();
    for q in queries {
        let query = q["query"].as_str().unwrap();
        let expected: Vec<&str> = q["expected"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e.as_str().unwrap())
            .collect();
        let got = top_k(&h, tool, query).await;
        let relevant = got.iter().filter(|g| expected.contains(&g.as_str())).count();
        let first = got.iter().position(|g| expected.contains(&g.as_str()));
        let cat = by_category
            .entry(q["category"].as_str().unwrap().to_owned())
            .or_default();
        cat.1 += 1;
        if let Some(pos) = first {
            hits += 1;
            cat.0 += 1;
            rr += 1.0 / (pos as f64 + 1.0);
        } else {
            misses.push(format!("{query} → {got:?}"));
        }
        prec += relevant as f64 / K as f64;
    }
    let n = queries.len() as f64;
    Report {
        success: hits as f64 / n,
        precision: prec / n,
        mrr: rr / n,
        by_category,
        misses,
    }
}

fn print(label: &str, r: &Report) {
    println!(
        "{label:<34} success@5 {:.2}  precision@5 {:.3}  MRR@5 {:.3}",
        r.success, r.precision, r.mrr
    );
}

#[tokio::test]
async fn thai_eval_set_is_well_formed() {
    let set = eval_set();
    assert_eq!(set["queries"].as_array().unwrap().len(), 50);
    assert_eq!(set["k"], 5);
}

/// The P1.4 gate: brain_recall, default tokenizer.
#[tokio::test]
async fn thai_eval_brain_recall_gate() {
    let r = run("brain_recall", None).await;
    print("brain_recall (default tokenizer)", &r);
    for (cat, (hit, total)) in &r.by_category {
        println!("  {cat:<18} {hit}/{total}");
    }
    for m in &r.misses {
        println!("  miss: {m}");
    }
    assert!(
        r.success >= GATE,
        "brain_recall success@5 {:.2} < {GATE}",
        r.success
    );
}

/// Full comparison matrix, including the pre-fix baseline. Prints only.
#[tokio::test]
#[ignore = "comparison report; run with --include-ignored (make thai-eval)"]
async fn thai_eval_matrix() {
    for (label, tool, tok) in [
        ("baseline wiki_search en_stem", "wiki_search", Some("en_stem")),
        ("baseline brain_recall en_stem", "brain_recall", Some("en_stem")),
        ("brain_search (claims only)", "brain_search", None),
        ("wiki_search en_stem_th", "wiki_search", None),
        ("brain_recall en_stem_th", "brain_recall", None),
    ] {
        let r = run(tool, tok).await;
        print(label, &r);
    }
}

/// P1.2 DoD: English queries are no worse than on the old `en_stem` index.
#[tokio::test]
async fn english_queries_no_worse_than_en_stem_baseline() {
    let base = run("wiki_search", Some("en_stem")).await;
    let th = run("wiki_search", None).await;
    for (cat, (hit, total)) in &base.by_category {
        if !cat.starts_with("english") {
            continue;
        }
        let (th_hit, _) = th.by_category[cat];
        println!("{cat}: en_stem {hit}/{total}, en_stem_th {th_hit}/{total}");
        assert!(th_hit >= *hit, "{cat} got worse: {th_hit} < {hit}");
    }
}

/// P1.8: write brain_recall's top-20 keys per query to JSON so the vector
/// experiment (`scripts/v2/vector_experiment.py`) fuses against the real
/// lexical ranking. Path: env `THAI_EVAL_DUMP`, else
/// `target/thai_eval_lexical.json`.
#[tokio::test]
#[ignore = "writes a file for scripts/v2/vector_experiment.py"]
async fn dump_brain_recall_ranks() {
    let (h, set) = seeded(None);
    let mut out = serde_json::Map::new();
    for q in set["queries"].as_array().unwrap() {
        let query = q["query"].as_str().unwrap();
        let v = h
            .call(DESKTOP, "brain_recall", json!({"query": query, "top_k": 20}))
            .await
            .unwrap_or(Value::Null);
        let keys: Vec<Value> = v["results"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(result_key)
            .map(Value::String)
            .collect();
        out.insert(query.to_owned(), Value::Array(keys));
    }
    let path = std::env::var("THAI_EVAL_DUMP")
        .unwrap_or_else(|_| "target/thai_eval_lexical.json".to_owned());
    std::fs::write(&path, serde_json::to_string_pretty(&Value::Object(out)).unwrap()).unwrap();
    println!("wrote {path}");
}
