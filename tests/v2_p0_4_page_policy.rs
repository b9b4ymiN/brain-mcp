//! v2 P0.4 — page writes go through the space policy.
//!
//! DoD (design doc P0.4):
//! - an agent writing a profile page → Inbox item; the file in Git is
//!   unchanged until approved.
//! - an agent writing a note in `personal` → passes at once, with an audit
//!   row holding the token name + space (and a commit naming both).
//! - general pages in `company` → Inbox; procedure pages → Inbox in every
//!   space; a write to a space the token lacks → rejected; a token without
//!   `propose` → rejected; the proposer cannot approve their own proposal
//!   (only an admin may); the policy per space is configurable.

mod v2_harness;

use std::path::Path;
use std::process::Command;

use llm_wiki::page_inbox::PageInbox;
use serde_json::{Value, json};
use v2_harness::*;

const PROFILE_URI: &str = "wiki://personal/profiles/best";

fn page(title: &str, ty: &str, body: &str) -> String {
    format!("---\ntitle: {title}\ntype: {ty}\n---\n{body}\n")
}

fn inbox(h: &Harness) -> PageInbox {
    PageInbox::open_in(h.root().join("state")).unwrap()
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn commit_count(repo: &Path) -> usize {
    git(repo, &["rev-list", "--count", "HEAD"]).parse().unwrap()
}

/// Read a page as the admin token (`None` when it does not exist).
async fn read(h: &Harness, uri: &str) -> Option<String> {
    h.call(ADMIN, "wiki_content_read", json!({"uri": uri}))
        .await
        .ok()
        .map(|v| match v {
            Value::String(s) => s,
            other => other.to_string(),
        })
}

async fn seed_profile(h: &Harness) {
    h.call(
        ADMIN,
        "wiki_content_write",
        json!({"uri": PROFILE_URI, "content": page("Best", "profile", "Lives in Bangkok.")}),
    )
    .await
    .expect("seed profile");
}

#[tokio::test]
async fn profile_write_by_agent_waits_in_inbox_and_git_is_unchanged() {
    let h = harness();
    seed_profile(&h).await;
    let repo = h.root().join("personal");
    let before = commit_count(&repo);
    let before_text = read(&h, PROFILE_URI).await.unwrap();

    let r = h
        .call(
            CODE,
            "brain_propose",
            json!({"uri": PROFILE_URI, "content": page("Best", "profile", "Lives in Chiang Mai.")}),
        )
        .await
        .expect("propose");
    assert_eq!(r["status"], "proposed", "{r}");
    assert_eq!(r["space"], "personal");
    let id = r["proposal_id"].as_str().unwrap().to_owned();

    // Nothing written, nothing committed.
    assert_eq!(commit_count(&repo), before);
    assert_eq!(read(&h, PROFILE_URI).await.unwrap(), before_text);
    let pending = inbox(&h).list_pending().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].proposer, "token.claude-code");

    // Another token with confirm approves → written, one attributed commit.
    let r = h
        .call(DESKTOP, "brain_confirm", json!({"proposal_id": id}))
        .await
        .expect("approve");
    assert_eq!(r["status"], "approved", "{r}");
    assert_eq!(commit_count(&repo), before + 1);
    assert!(read(&h, PROFILE_URI).await.unwrap().contains("Chiang Mai"));
    let msg = git(&repo, &["log", "-1", "--format=%s"]);
    assert!(msg.contains("token.claude-code"), "{msg}");
    assert!(msg.contains("token.claude-desktop"), "{msg}");
    assert!(msg.contains("space=personal"), "{msg}");
}

#[tokio::test]
async fn new_profile_page_also_waits() {
    let h = harness();
    let r = h
        .call(
            CODE,
            "brain_propose",
            json!({"uri": "wiki://personal/profiles/new-person", "content": page("New", "profile", "x")}),
        )
        .await
        .unwrap();
    assert_eq!(r["status"], "proposed", "{r}");
    assert!(
        read(&h, "wiki://personal/profiles/new-person")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn personal_note_passes_at_once_with_audit_row() {
    let h = harness();
    let repo = h.root().join("personal");
    let before = commit_count(&repo);
    let r = h
        .call(
            N8N,
            "brain_propose",
            json!({"uri": "wiki://personal/concepts/coffee", "content": page("Coffee", "concept", "Drip, no sugar.")}),
        )
        .await
        .expect("write");
    assert_eq!(r["status"], "written", "{r}");
    assert_eq!(r["space"], "personal");
    assert_eq!(commit_count(&repo), before + 1);
    assert!(
        read(&h, "wiki://personal/concepts/coffee")
            .await
            .unwrap()
            .contains("Drip")
    );
    let msg = git(&repo, &["log", "-1", "--format=%s"]);
    assert!(
        msg.contains("token.n8n") && msg.contains("space=personal"),
        "{msg}"
    );

    let log = inbox(&h).audit_log(10).unwrap();
    let row = log
        .iter()
        .find(|e| e.action == "auto_write")
        .expect("audit row");
    assert_eq!(row.actor, "token.n8n");
    assert_eq!(row.space, "personal");
    assert!(row.commit_sha.is_some());
}

#[tokio::test]
async fn company_general_page_goes_to_inbox() {
    let h = harness();
    let repo = h.root().join("company");
    let before = commit_count(&repo);
    let r = h
        .call(
            CODEX,
            "brain_propose",
            json!({"uri": "wiki://company/concepts/pricing", "content": page("Pricing", "concept", "Tier A.")}),
        )
        .await
        .unwrap();
    assert_eq!(r["status"], "proposed", "{r}");
    assert_eq!(r["space"], "company");
    assert_eq!(commit_count(&repo), before);
}

#[tokio::test]
async fn procedure_pages_always_go_to_inbox() {
    let h = harness();
    let r = h
        .call(
            N8N,
            "brain_propose",
            json!({"uri": "wiki://personal/procedures/deploy", "content": page("Deploy", "procedure", "1. build")}),
        )
        .await
        .unwrap();
    assert_eq!(r["status"], "proposed", "{r}");
    assert!(r["reason"].as_str().unwrap().contains("procedure"), "{r}");
}

#[tokio::test]
async fn retyping_a_profile_page_to_dodge_the_gate_still_waits() {
    let h = harness();
    seed_profile(&h).await;
    let r = h
        .call(
            N8N,
            "brain_propose",
            json!({"uri": PROFILE_URI, "content": page("Best", "concept", "overwritten")}),
        )
        .await
        .unwrap();
    assert_eq!(r["status"], "proposed", "{r}");
}

#[tokio::test]
async fn write_to_a_space_the_token_lacks_is_rejected() {
    let h = harness();
    let err = h
        .call(
            N8N,
            "brain_propose",
            json!({"uri": "wiki://company/concepts/x", "content": page("X", "concept", "x")}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("not granted"), "{err}");
    // Mismatched explicit space is refused too.
    let err = h
        .call(
            CODE,
            "brain_propose",
            json!({"uri": "wiki://company/concepts/x", "space": "personal", "content": page("X", "concept", "x")}),
        )
        .await
        .unwrap_err();
    assert!(err.contains("belongs to space"), "{err}");
    assert!(inbox(&h).list_pending().unwrap().is_empty());
}

#[tokio::test]
async fn token_without_propose_is_rejected() {
    let h = harness();
    let err = h
        .call(
            READER,
            "brain_propose",
            json!({"uri": "wiki://personal/concepts/x", "content": page("X", "concept", "x")}),
        )
        .await
        .unwrap_err();
    assert!(!err.is_empty());
    assert!(read(&h, "wiki://personal/concepts/x").await.is_none());
}

#[tokio::test]
async fn proposer_cannot_approve_own_proposal_but_admin_can() {
    let h = harness();
    // claude-desktop has confirm, proposes then tries to approve itself.
    let r = h
        .call(
            DESKTOP,
            "brain_propose",
            json!({"uri": "wiki://company/concepts/plan", "content": page("Plan", "concept", "Q1")}),
        )
        .await
        .unwrap();
    let id = r["proposal_id"].as_str().unwrap().to_owned();
    let err = h
        .call(DESKTOP, "brain_confirm", json!({"proposal_id": id}))
        .await
        .unwrap_err();
    assert!(err.contains("own proposal"), "{err}");
    // A token without confirm cannot approve at all.
    let err = h
        .call(CODE, "brain_confirm", json!({"proposal_id": id}))
        .await
        .unwrap_err();
    assert!(!err.is_empty());
    // Admin approves.
    let r = h
        .call(ADMIN, "brain_confirm", json!({"proposal_id": id}))
        .await
        .expect("admin approve");
    assert_eq!(r["status"], "approved", "{r}");

    // Admin approving its own proposal is allowed.
    let r = h
        .call(
            ADMIN,
            "brain_propose",
            json!({"uri": PROFILE_URI, "content": page("Best", "profile", "admin")}),
        )
        .await
        .unwrap();
    assert_eq!(r["status"], "proposed");
    let id = r["proposal_id"].as_str().unwrap().to_owned();
    h.call(ADMIN, "brain_confirm", json!({"proposal_id": id}))
        .await
        .expect("admin self-approve");
}

#[tokio::test]
async fn reject_leaves_the_page_alone_and_cannot_be_approved_later() {
    let h = harness();
    seed_profile(&h).await;
    let r = h
        .call(
            CODE,
            "brain_propose",
            json!({"uri": PROFILE_URI, "content": page("Best", "profile", "wrong")}),
        )
        .await
        .unwrap();
    let id = r["proposal_id"].as_str().unwrap().to_owned();
    let r = h
        .call(
            DESKTOP,
            "brain_confirm",
            json!({"proposal_id": id, "decision": "reject"}),
        )
        .await
        .expect("reject");
    assert_eq!(r["status"], "rejected", "{r}");
    assert!(!read(&h, PROFILE_URI).await.unwrap().contains("wrong"));
    let err = h
        .call(DESKTOP, "brain_confirm", json!({"proposal_id": id}))
        .await
        .unwrap_err();
    assert!(err.contains("no longer pending"), "{err}");
}

#[tokio::test]
async fn stale_proposal_is_refused_when_the_page_changed() {
    let h = harness();
    seed_profile(&h).await;
    let r = h
        .call(
            CODE,
            "brain_propose",
            json!({"uri": PROFILE_URI, "content": page("Best", "profile", "proposal")}),
        )
        .await
        .unwrap();
    let id = r["proposal_id"].as_str().unwrap().to_owned();
    // The page changes after the proposal.
    h.call(
        ADMIN,
        "wiki_content_write",
        json!({"uri": PROFILE_URI, "content": page("Best", "profile", "edited directly")}),
    )
    .await
    .unwrap();
    let err = h
        .call(DESKTOP, "brain_confirm", json!({"proposal_id": id}))
        .await
        .unwrap_err();
    assert!(err.contains("changed since"), "{err}");
    assert!(
        read(&h, PROFILE_URI)
            .await
            .unwrap()
            .contains("edited directly")
    );
}

#[tokio::test]
async fn approver_needs_the_space() {
    let h = harness();
    let r = h
        .call(
            CODEX,
            "brain_propose",
            json!({"uri": "wiki://company/concepts/secret", "content": page("S", "concept", "s")}),
        )
        .await
        .unwrap();
    let id = r["proposal_id"].as_str().unwrap().to_owned();
    // The harness has no confirm token limited to `personal`, so check the
    // space rule on the inbox API directly.
    let inbox = inbox(&h);
    let actor = llm_wiki::page_inbox::Actor {
        label: "token.personal-only".to_owned(),
        is_admin: false,
    };
    let err =
        llm_wiki::page_inbox::approve_page(&h.engine, &inbox, &id, &actor, |s| s == "personal")
            .unwrap_err();
    assert!(format!("{err}").contains("company"), "{err}");
}

#[tokio::test]
async fn space_policy_is_configurable() {
    use llm_wiki::access::{PageWrite, SpaceDef, SpaceMap};
    let mut h = harness();
    let map = SpaceMap::new(
        "personal",
        vec![
            SpaceDef {
                name: "personal".to_owned(),
                wiki: None,
                page_write: Some(PageWrite::Inbox),
            },
            SpaceDef {
                name: "company".to_owned(),
                wiki: None,
                page_write: Some(PageWrite::Auto),
            },
        ],
    );
    h.server = h.server.clone().with_space_map(map);
    let r = h
        .call(
            CODEX,
            "brain_propose",
            json!({"uri": "wiki://company/concepts/open", "content": page("Open", "concept", "ok")}),
        )
        .await
        .unwrap();
    assert_eq!(r["status"], "written", "{r}");
    let r = h
        .call(
            N8N,
            "brain_propose",
            json!({"uri": "wiki://personal/concepts/held", "content": page("Held", "concept", "ok")}),
        )
        .await
        .unwrap();
    assert_eq!(r["status"], "proposed", "{r}");
    // Profile pages still wait even in an auto space.
    let r = h
        .call(
            CODEX,
            "brain_propose",
            json!({"uri": "wiki://company/profiles/acme", "content": page("Acme", "profile", "x")}),
        )
        .await
        .unwrap();
    assert_eq!(r["status"], "proposed", "{r}");
}

#[tokio::test]
async fn claim_proposals_still_work() {
    let h = harness();
    let r = h
        .call(
            CODE,
            "brain_propose",
            json!({"operation_id": "op-1", "subject": "best", "predicate": "likes", "value": "coffee"}),
        )
        .await
        .expect("claim propose");
    assert!(r.to_string().contains("proposed"), "{r}");
    let err = h
        .call(CODE, "brain_propose", json!({"subject": "best"}))
        .await
        .unwrap_err();
    assert!(err.contains("operation_id"), "{err}");
}

// ── review fixes ─────────────────────────────────────────────────────────

#[tokio::test]
async fn procedure_type_aliases_and_sections_always_go_to_inbox() {
    let h = harness();
    let repo = h.root().join("personal");
    let before = commit_count(&repo);
    for (uri, ty) in [
        ("wiki://personal/concepts/deploy-a", "runbook"),
        ("wiki://personal/concepts/deploy-b", "procedural"),
        ("wiki://personal/procedural/deploy-c", "concept"),
        ("wiki://personal/profile/someone", "note"),
    ] {
        let r = h
            .call(N8N, "brain_propose", json!({"uri": uri, "content": page("X", ty, "steps")}))
            .await
            .unwrap();
        assert_eq!(r["status"], "proposed", "{uri} type={ty}: {r}");
    }
    assert_eq!(commit_count(&repo), before, "nothing written");
}

#[tokio::test]
async fn dot_dot_slug_is_refused_for_read_and_write() {
    let h = harness();
    std::fs::write(h.root().join("personal").join("index.md"), "outside wiki root").unwrap();
    for uri in ["wiki://personal/..", "wiki://personal/concepts/..", "wiki://personal/./x"] {
        let r = h.call(N8N, "brain_get", json!({"uri": uri})).await;
        assert!(
            !format!("{r:?}").contains("outside wiki root"),
            "{uri} leaked: {r:?}"
        );
        let r = h
            .call(N8N, "brain_propose", json!({"uri": uri, "content": page("X", "concept", "x")}))
            .await;
        assert!(r.is_err() || r.as_ref().unwrap()["status"] != "written", "{uri}: {r:?}");
    }
}

#[tokio::test]
async fn auto_write_commits_only_the_page_not_other_staged_files() {
    let h = harness();
    let repo = h.root().join("personal");
    std::fs::write(repo.join("staged-elsewhere.txt"), "unrelated").unwrap();
    git(&repo, &["add", "staged-elsewhere.txt"]);
    let r = h
        .call(
            N8N,
            "brain_propose",
            json!({"uri": "wiki://personal/concepts/tea", "content": page("Tea", "concept", "Green.")}),
        )
        .await
        .unwrap();
    assert_eq!(r["status"], "written", "{r}");
    let files = git(&repo, &["show", "--name-only", "--format=", "HEAD"]);
    assert!(files.contains("tea.md"), "{files}");
    assert!(!files.contains("staged-elsewhere"), "{files}");
    // still staged, not lost
    let staged = git(&repo, &["diff", "--cached", "--name-only"]);
    assert!(staged.contains("staged-elsewhere.txt"), "{staged}");
}

#[tokio::test]
async fn pending_list_shows_the_page_content() {
    let h = harness();
    let r = h
        .call(
            CODEX,
            "brain_propose",
            json!({"uri": "wiki://company/concepts/pricing", "content": page("Pricing", "concept", "Tier A is 100.")}),
        )
        .await
        .unwrap();
    assert_eq!(r["status"], "proposed");
    let list = h.call(DESKTOP, "brain_confirm", json!({})).await.unwrap();
    let p = &list["pages"][0];
    assert!(p["content"].as_str().unwrap().contains("Tier A is 100."), "{list}");
    assert_eq!(p["new_page"], true);
    assert_eq!(p["content_truncated"], false);
}

#[tokio::test]
async fn proposer_cannot_reject_own_page_proposal_but_admin_can() {
    let h = harness();
    let r = h
        .call(
            DESKTOP,
            "brain_propose",
            json!({"uri": "wiki://company/concepts/plan", "content": page("Plan", "concept", "x")}),
        )
        .await
        .unwrap();
    let id = r["proposal_id"].as_str().unwrap().to_owned();
    let err = h
        .call(DESKTOP, "brain_confirm", json!({"proposal_id": id, "decision": "reject"}))
        .await
        .unwrap_err();
    assert!(err.contains("cannot reject your own proposal"), "{err}");
    let r = h
        .call(ADMIN, "brain_confirm", json!({"proposal_id": id, "decision": "reject"}))
        .await
        .unwrap();
    assert_eq!(r["status"], "rejected");
}

#[tokio::test]
async fn auto_write_keeps_the_file_mode_in_tree_and_index() {
    use std::os::unix::fs::PermissionsExt;
    let h = harness();
    let repo = h.root().join("personal");
    let uri = "wiki://personal/concepts/script-note";
    let r = h
        .call(N8N, "brain_propose", json!({"uri": uri, "content": page("S", "concept", "v1")}))
        .await
        .unwrap();
    assert_eq!(r["status"], "written", "{r}");
    let file = repo.join("wiki/concepts/script-note.md");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    git(&repo, &["add", "wiki/concepts/script-note.md"]);
    git(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "chmod"]);
    let r = h
        .call(N8N, "brain_propose", json!({"uri": uri, "content": page("S", "concept", "v2")}))
        .await
        .unwrap();
    assert_eq!(r["status"], "written", "{r}");
    let tree = git(&repo, &["ls-tree", "HEAD", "wiki/concepts/script-note.md"]);
    assert!(tree.starts_with("100755"), "{tree}");
    let status = git(&repo, &["status", "--porcelain", "wiki/concepts/script-note.md"]);
    assert!(status.is_empty(), "index and HEAD disagree: {status}");
}

#[test]
fn slug_rejects_traversal_variants() {
    use llm_wiki::slug::Slug;
    for bad in ["..", "a/..", "./a", "a/./b", "a/.. /b", "a/... /b", "a/.../b", "C:/Windows/x", "a/b:c"] {
        assert!(Slug::try_from(bad).is_err(), "{bad} must be rejected");
    }
    for ok in ["concepts/moe", ".obsidian/notes", "v1.2/notes", "a/b.c-d/e"] {
        assert!(Slug::try_from(ok).is_ok(), "{ok} must stay valid");
    }
}
