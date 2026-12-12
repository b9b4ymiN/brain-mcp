//! v2 P1.5 — brain_get and brain_propose cover the tools they replace.
//!
//! DoD (design doc P1.5): what the merged tools' tests checked still works
//! through the new tools:
//! - wiki_content_read / semantic_get / procedural_get / wiki_resolve →
//!   brain_get {uri | id | page_id | proc_id, backlinks}
//! - old brain_get {subject} → unchanged; new brain_get {id: claim uuid}
//! - wiki_content_write / wiki_content_new / brain_capture / brain_propose →
//!   brain_propose {uri, content} | {uri, type, title} | {utterance, ...}

mod v2_harness;

use std::fs;

use serde_json::json;
use v2_harness::*;

fn write(h: &Harness, rel: &str, body: &str) {
    let repo = h.root().join("personal");
    let path = repo.join("wiki").join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn seed_pages(h: &Harness) {
    write(
        h,
        "concepts/espresso.md",
        "---\ntitle: \"Espresso\"\ntype: concept\nstatus: active\n---\n\n9 bar, 25 seconds.\n",
    );
    write(
        h,
        "concepts/latte.md",
        "---\ntitle: \"Latte\"\ntype: concept\nstatus: active\n---\n\nStarts from [[concepts/espresso]].\n",
    );
    write(
        h,
        "procedures/deploy.md",
        "---\ntitle: \"Deploy\"\ntype: procedure\nstatus: active\n---\n\n1. pull\n2. restart\n",
    );
    llm_wiki::git::commit(&h.root().join("personal"), "seed").unwrap();
    h.engine.rebuild_index("personal").unwrap();
}

#[tokio::test]
async fn brain_get_reads_pages_by_uri_slug_and_old_aliases() {
    let h = harness();
    seed_pages(&h);
    for args in [
        json!({"uri": "wiki://personal/concepts/espresso"}),
        json!({"id": "wiki://personal/concepts/espresso"}),
        json!({"id": "concepts/espresso"}),
        json!({"page_id": "concepts/espresso"}), // semantic_get
    ] {
        let r = h.call(CODE, "brain_get", args.clone()).await.unwrap();
        assert!(r["content"].as_str().unwrap().contains("9 bar"), "{args}: {r}");
        assert_eq!(r["space"], "personal");
    }
    // procedural_get
    let r = h
        .call(CODE, "brain_get", json!({"proc_id": "procedures/deploy"}))
        .await
        .unwrap();
    assert!(r["content"].as_str().unwrap().contains("restart"), "{r}");
    // semantic_get with_backlinks
    let r = h
        .call(
            CODE,
            "brain_get",
            json!({"uri": "wiki://personal/concepts/espresso", "backlinks": true}),
        )
        .await
        .unwrap();
    assert_eq!(r["backlinks"][0]["uri"], "wiki://personal/concepts/latte", "{r}");
    // a missing page is an error, not empty content (wiki_resolve exists=false)
    assert!(
        h.call(CODE, "brain_get", json!({"uri": "wiki://personal/concepts/nope"}))
            .await
            .is_err()
    );
    // a company page stays closed to a personal-only token
    assert!(
        h.call(N8N, "brain_get", json!({"id": "wiki://company/concepts/x"}))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn brain_get_reads_one_claim_by_id() {
    let h = harness();
    let r = h
        .call(
            CODE,
            "brain_propose",
            json!({"operation_id": "p1", "utterance": "I use a Gaggia", "subject": "Best", "predicate": "เครื่องชงกาแฟ", "value": "Gaggia", "space": "personal"}),
        )
        .await
        .unwrap();
    let pid = r["proposal_id"].as_str().unwrap().to_owned();
    h.call(DESKTOP, "brain_confirm", json!({"proposal_id": pid}))
        .await
        .unwrap();
    let by_subject = h
        .call(CODE, "brain_get", json!({"subject": "Best"}))
        .await
        .unwrap();
    assert_eq!(by_subject["count"], 1);
    let id = by_subject["claims"][0]["claim_id"].as_str().unwrap().to_owned();
    let one = h.call(CODE, "brain_get", json!({"id": id})).await.unwrap();
    assert_eq!(one["value"], "Gaggia", "{one}");
    assert_eq!(one["space"], "personal");
    // company-only token cannot read a personal claim by id
    let err = h.call(CODEX, "brain_get", json!({"id": id})).await.unwrap_err();
    assert!(err.contains("no current claim"), "{err}");
    let err = h
        .call(CODE, "brain_get", json!({"id": "00000000-0000-0000-0000-000000000000"}))
        .await
        .unwrap_err();
    assert!(err.contains("no current claim"), "{err}");
}

#[tokio::test]
async fn brain_propose_creates_a_new_page_without_content() {
    let h = harness();
    // wiki_content_new: bare uri, default type concept, goes through the
    // personal policy (written at once)
    let r = h
        .call(
            N8N,
            "brain_propose",
            json!({"uri": "wiki://personal/concepts/cold-brew", "title": "Cold brew"}),
        )
        .await
        .unwrap();
    assert_eq!(r["status"], "written", "{r}");
    let page = h
        .call(N8N, "brain_get", json!({"uri": "wiki://personal/concepts/cold-brew"}))
        .await
        .unwrap();
    let content = page["content"].as_str().unwrap();
    assert!(content.contains("title: \"Cold brew\""), "{content}");
    assert!(content.contains("type: concept"), "{content}");
    // a procedure scaffold always needs approval
    let r = h
        .call(
            N8N,
            "brain_propose",
            json!({"uri": "wiki://personal/procedures/backup", "type": "procedure"}),
        )
        .await
        .unwrap();
    assert_eq!(r["status"], "proposed", "{r}");
    // type is checked
    assert!(
        h.call(
            N8N,
            "brain_propose",
            json!({"uri": "wiki://personal/concepts/x", "type": "con\ncept"}),
        )
        .await
        .is_err()
    );
}
