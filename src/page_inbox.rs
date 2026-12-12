//! v2 P0.4 — page writes go through policy.
//!
//! An agent writes a page with `brain_propose` (`uri` + `content`). The
//! space's policy decides what happens:
//!
//! - **auto** (default for the default space, `personal`): the page is
//!   written at once, validated first, committed with a message naming the
//!   token and the space, and an audit row is stored.
//! - **inbox** (default for every other space, e.g. `company`): the page is
//!   NOT written. A proposal is stored here; the Git file stays unchanged
//!   until a different token with the `confirm` scope (or an admin) approves
//!   it with `brain_confirm` or the Console API.
//!
//! Profile pages (`type: profile`) and procedure pages (`type: procedure`)
//! always go to the inbox, in every space — checked on both the new content
//! and the page being replaced, so changing the type cannot skip the gate.
//!
//! Storage: one SQLite file (`<state_dir>/v2-pages.sqlite3`), separate from
//! the semantic ledger, with two tables: `page_proposals` and `page_audit`.

use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use chrono::Utc;
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::access::PageWrite;
use crate::engine::WikiEngine;

/// File name of the page inbox database inside the state directory.
pub const PAGE_INBOX_FILE: &str = "v2-pages.sqlite3";

/// Page types that always need approval.
pub const ALWAYS_INBOX_TYPES: &[&str] = &["profile", "procedure"];

/// A stored page proposal.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct PageProposal {
    pub proposal_id: String,
    pub created_at: String,
    /// Principal label of the proposer (`token.<name>` or `__bootstrap__`).
    pub proposer: String,
    pub space: String,
    pub wiki: String,
    pub uri: String,
    pub content: String,
    /// sha256 of the page as it was when proposed (`None` = new page).
    pub base_sha256: Option<String>,
    /// Why it went to the inbox.
    pub reason: String,
    /// `proposed` | `approved` | `rejected`.
    pub status: String,
    pub decided_by: Option<String>,
    pub decided_at: Option<String>,
    pub commit_sha: Option<String>,
}

/// One audit row.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct PageAuditEntry {
    pub seq: i64,
    pub at: String,
    /// Principal label that acted.
    pub actor: String,
    /// `auto_write` | `propose` | `approve` | `reject`.
    pub action: String,
    pub space: String,
    pub uri: String,
    pub proposal_id: Option<String>,
    pub commit_sha: Option<String>,
}

/// The page inbox + audit log.
pub struct PageInbox {
    path: PathBuf,
    lock: Mutex<()>,
}

impl std::fmt::Debug for PageInbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageInbox")
            .field("path", &self.path)
            .finish()
    }
}

impl PageInbox {
    /// Open (or create) the inbox database at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(&path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS page_proposals(
               proposal_id TEXT PRIMARY KEY,
               created_at TEXT NOT NULL,
               proposer TEXT NOT NULL,
               space TEXT NOT NULL,
               wiki TEXT NOT NULL,
               uri TEXT NOT NULL,
               content TEXT NOT NULL,
               base_sha256 TEXT,
               reason TEXT NOT NULL,
               status TEXT NOT NULL DEFAULT 'proposed',
               decided_by TEXT,
               decided_at TEXT,
               commit_sha TEXT
             );
             CREATE INDEX IF NOT EXISTS page_proposals_status ON page_proposals(status);
             CREATE TABLE IF NOT EXISTS page_audit(
               seq INTEGER PRIMARY KEY AUTOINCREMENT,
               at TEXT NOT NULL,
               actor TEXT NOT NULL,
               action TEXT NOT NULL,
               space TEXT NOT NULL,
               uri TEXT NOT NULL,
               proposal_id TEXT,
               commit_sha TEXT
             );",
        )?;
        Ok(Self {
            path,
            lock: Mutex::new(()),
        })
    }

    /// Open the inbox in a state directory (`<state_dir>/v2-pages.sqlite3`).
    pub fn open_in(state_dir: impl AsRef<Path>) -> Result<Self> {
        Self::open(state_dir.as_ref().join(PAGE_INBOX_FILE))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn conn(&self) -> Result<Connection> {
        let conn = Connection::open(&self.path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(conn)
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_proposal(
        &self,
        proposer: &str,
        space: &str,
        wiki: &str,
        uri: &str,
        content: &str,
        base_sha256: Option<&str>,
        reason: &str,
    ) -> Result<PageProposal> {
        let _guard = self.lock.lock();
        let conn = self.conn()?;
        let id = Uuid::now_v7().to_string();
        let now = Utc::now().to_rfc3339();
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO page_proposals(proposal_id,created_at,proposer,space,wiki,uri,content,base_sha256,reason,status)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'proposed')",
            params![id, now, proposer, space, wiki, uri, content, base_sha256, reason],
        )?;
        tx.execute(
            "INSERT INTO page_audit(at,actor,action,space,uri,proposal_id,commit_sha) VALUES (?1,?2,'propose',?3,?4,?5,NULL)",
            params![now, proposer, space, uri, id],
        )?;
        tx.commit()?;
        drop(conn);
        self.get(&id)?
            .ok_or_else(|| anyhow!("page proposal {id} vanished after insert"))
    }

    /// Record a write that happened without a proposal (auto-pass).
    pub fn audit_auto_write(
        &self,
        actor: &str,
        space: &str,
        uri: &str,
        commit_sha: Option<&str>,
    ) -> Result<()> {
        let _guard = self.lock.lock();
        self.conn()?.execute(
            "INSERT INTO page_audit(at,actor,action,space,uri,proposal_id,commit_sha) VALUES (?1,?2,'auto_write',?3,?4,NULL,?5)",
            params![Utc::now().to_rfc3339(), actor, space, uri, commit_sha],
        )?;
        Ok(())
    }

    /// One proposal by id.
    pub fn get(&self, proposal_id: &str) -> Result<Option<PageProposal>> {
        let conn = self.conn()?;
        Ok(conn
            .query_row(
                "SELECT proposal_id,created_at,proposer,space,wiki,uri,content,base_sha256,reason,status,decided_by,decided_at,commit_sha
                 FROM page_proposals WHERE proposal_id=?1",
                [proposal_id],
                row_to_proposal,
            )
            .optional()?)
    }

    /// Proposals still waiting, oldest first.
    pub fn list_pending(&self) -> Result<Vec<PageProposal>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT proposal_id,created_at,proposer,space,wiki,uri,content,base_sha256,reason,status,decided_by,decided_at,commit_sha
             FROM page_proposals WHERE status='proposed' ORDER BY created_at ASC, proposal_id ASC",
        )?;
        let rows = stmt
            .query_map([], row_to_proposal)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Audit rows, newest first.
    pub fn audit_log(&self, limit: usize) -> Result<Vec<PageAuditEntry>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT seq,at,actor,action,space,uri,proposal_id,commit_sha FROM page_audit ORDER BY seq DESC LIMIT ?1",
        )?;
        let rows = stmt
            .query_map([limit as i64], |r| {
                Ok(PageAuditEntry {
                    seq: r.get(0)?,
                    at: r.get(1)?,
                    actor: r.get(2)?,
                    action: r.get(3)?,
                    space: r.get(4)?,
                    uri: r.get(5)?,
                    proposal_id: r.get(6)?,
                    commit_sha: r.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Mark a proposal decided. Fails if it is no longer `proposed` (so two
    /// approvers cannot both apply it).
    fn decide(
        &self,
        proposal: &PageProposal,
        status: &str,
        decided_by: &str,
        commit_sha: Option<&str>,
    ) -> Result<()> {
        let action = if status == "approved" {
            "approve"
        } else {
            "reject"
        };
        let conn = self.conn()?;
        let tx = conn.unchecked_transaction()?;
        let now = Utc::now().to_rfc3339();
        let changed = tx.execute(
            "UPDATE page_proposals SET status=?2, decided_by=?3, decided_at=?4, commit_sha=?5
             WHERE proposal_id=?1 AND status='proposed'",
            params![proposal.proposal_id, status, decided_by, now, commit_sha],
        )?;
        if changed != 1 {
            bail!(
                "page proposal {} is no longer pending",
                proposal.proposal_id
            );
        }
        tx.execute(
            "INSERT INTO page_audit(at,actor,action,space,uri,proposal_id,commit_sha) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![now, decided_by, action, proposal.space, proposal.uri, proposal.proposal_id, commit_sha],
        )?;
        tx.commit()?;
        Ok(())
    }
}

fn row_to_proposal(r: &rusqlite::Row<'_>) -> rusqlite::Result<PageProposal> {
    Ok(PageProposal {
        proposal_id: r.get(0)?,
        created_at: r.get(1)?,
        proposer: r.get(2)?,
        space: r.get(3)?,
        wiki: r.get(4)?,
        uri: r.get(5)?,
        content: r.get(6)?,
        base_sha256: r.get(7)?,
        reason: r.get(8)?,
        status: r.get(9)?,
        decided_by: r.get(10)?,
        decided_at: r.get(11)?,
        commit_sha: r.get(12)?,
    })
}

fn sha256_hex(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// The `type` frontmatter field of a page, if any.
pub fn page_type(content: &str) -> Option<String> {
    crate::frontmatter::parse(content)
        .frontmatter
        .get("type")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
}

/// Current content of a page, `None` when it does not exist.
pub fn current_page(manager: &WikiEngine, uri: &str, wiki: &str) -> Option<String> {
    let engine = manager.state.read();
    match crate::ops::content_read(&engine, uri, Some(wiki), false, false) {
        Ok(crate::ops::ContentReadResult::Page(content)) => Some(content),
        _ => None,
    }
}

/// What a page write request turned into.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PageWriteOutcome {
    /// Auto-pass: written and committed.
    Written {
        uri: String,
        space: String,
        commit_sha: Option<String>,
        policy: &'static str,
    },
    /// Waiting in the inbox.
    Proposed {
        proposal_id: String,
        uri: String,
        space: String,
        reason: String,
    },
}

/// Who is acting (label for audit + commit messages, admin flag).
#[derive(Clone, Debug)]
pub struct Actor {
    pub label: String,
    pub is_admin: bool,
}

/// Route one page write through the space policy (see module docs). The
/// caller has already checked that `actor` may write to `space`.
pub fn submit_page_write(
    manager: &WikiEngine,
    inbox: &PageInbox,
    actor: &Actor,
    policy: PageWrite,
    space: &str,
    wiki: &str,
    uri: &str,
    content: &str,
) -> Result<PageWriteOutcome> {
    if content.trim().is_empty() {
        bail!("content must not be empty");
    }
    let current = current_page(manager, uri, wiki);
    let gated_type = [page_type(content), current.as_deref().and_then(page_type)]
        .into_iter()
        .flatten()
        .find(|t| ALWAYS_INBOX_TYPES.contains(&t.as_str()));
    let reason = match (&gated_type, policy) {
        (Some(t), _) => Some(format!("{t} pages always need approval")),
        (None, PageWrite::Inbox) => {
            Some(format!("space '{space}' requires approval for page writes"))
        }
        (None, PageWrite::Auto) => None,
    };
    match reason {
        Some(reason) => {
            let base = current.as_deref().map(sha256_hex);
            let p = inbox.insert_proposal(
                &actor.label,
                space,
                wiki,
                uri,
                content,
                base.as_deref(),
                &reason,
            )?;
            Ok(PageWriteOutcome::Proposed {
                proposal_id: p.proposal_id,
                uri: p.uri,
                space: p.space,
                reason,
            })
        }
        None => {
            let slug = slug_of(manager, uri, wiki);
            let message = format!(
                "v2 page write: {slug} [space={space}] by {} (auto-pass)",
                actor.label
            );
            let result = {
                let engine = manager.state.read();
                crate::ops::content_write_attributed(
                    &engine,
                    manager,
                    uri,
                    Some(wiki),
                    content,
                    &message,
                )?
            };
            let commit = result.commit_sha.filter(|s| !s.is_empty());
            inbox.audit_auto_write(&actor.label, space, uri, commit.as_deref())?;
            Ok(PageWriteOutcome::Written {
                uri: uri.to_owned(),
                space: space.to_owned(),
                commit_sha: commit,
                policy: PageWrite::Auto.as_str(),
            })
        }
    }
}

fn slug_of(manager: &WikiEngine, uri: &str, wiki: &str) -> String {
    let engine = manager.state.read();
    crate::slug::WikiUri::resolve(uri, Some(wiki), &engine.config)
        .map(|(_, slug)| slug.as_str().to_owned())
        .unwrap_or_else(|_| uri.to_owned())
}

/// Approve a pending page proposal: re-check it, write it, commit it with
/// proposer + approver + space, mark it approved.
///
/// Refused when: the proposal is not pending; `may_use_space` is false for
/// its space; the approver is the proposer and not an admin; the page
/// changed since the proposal was made.
pub fn approve_page(
    manager: &WikiEngine,
    inbox: &PageInbox,
    proposal_id: &str,
    approver: &Actor,
    may_use_space: impl Fn(&str) -> bool,
) -> Result<serde_json::Value> {
    let p = inbox
        .get(proposal_id)?
        .ok_or_else(|| anyhow!("no page proposal {proposal_id}"))?;
    check_decidable(&p, approver, &may_use_space)?;
    let current = current_page(manager, &p.uri, &p.wiki);
    if current.as_deref().map(sha256_hex) != p.base_sha256 {
        bail!(
            "page {} changed since it was proposed; reject this proposal and propose again",
            p.uri
        );
    }
    let slug = slug_of(manager, &p.uri, &p.wiki);
    let message = format!(
        "v2 page write: {slug} [space={}] proposed by {}, approved by {} (proposal {})",
        p.space, p.proposer, approver.label, p.proposal_id
    );
    let result = {
        let engine = manager.state.read();
        crate::ops::content_write_attributed(
            &engine,
            manager,
            &p.uri,
            Some(&p.wiki),
            &p.content,
            &message,
        )?
    };
    let commit = result.commit_sha.filter(|s| !s.is_empty());
    inbox.decide(&p, "approved", &approver.label, commit.as_deref())?;
    Ok(serde_json::json!({
        "status": "approved",
        "proposal_id": p.proposal_id,
        "uri": p.uri,
        "space": p.space,
        "commit_sha": commit,
    }))
}

/// Reject a pending page proposal (nothing is written).
pub fn reject_page(
    inbox: &PageInbox,
    proposal_id: &str,
    approver: &Actor,
    may_use_space: impl Fn(&str) -> bool,
) -> Result<serde_json::Value> {
    let p = inbox
        .get(proposal_id)?
        .ok_or_else(|| anyhow!("no page proposal {proposal_id}"))?;
    // A proposer may withdraw their own proposal.
    if p.status != "proposed" {
        bail!("page proposal {proposal_id} is no longer pending");
    }
    if !may_use_space(&p.space) {
        bail!("space '{}' is not granted to {}", p.space, approver.label);
    }
    inbox.decide(&p, "rejected", &approver.label, None)?;
    Ok(serde_json::json!({
        "status": "rejected",
        "proposal_id": p.proposal_id,
        "uri": p.uri,
        "space": p.space,
    }))
}

fn check_decidable(
    p: &PageProposal,
    approver: &Actor,
    may_use_space: &impl Fn(&str) -> bool,
) -> Result<()> {
    if p.status != "proposed" {
        bail!("page proposal {} is no longer pending", p.proposal_id);
    }
    if !may_use_space(&p.space) {
        bail!("space '{}' is not granted to {}", p.space, approver.label);
    }
    if p.proposer == approver.label && !approver.is_admin {
        bail!("cannot approve your own proposal (only an admin may)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_type_reads_frontmatter() {
        assert_eq!(
            page_type("---\ntitle: X\ntype: Profile\n---\nbody").as_deref(),
            Some("profile")
        );
        assert_eq!(page_type("no frontmatter"), None);
    }

    #[test]
    fn decide_is_single_shot_and_audited() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = PageInbox::open_in(dir.path()).unwrap();
        let p = inbox
            .insert_proposal(
                "token.a",
                "company",
                "company",
                "wiki://company/x",
                "c",
                None,
                "r",
            )
            .unwrap();
        assert_eq!(inbox.list_pending().unwrap().len(), 1);
        inbox.decide(&p, "rejected", "token.b", None).unwrap();
        assert!(inbox.decide(&p, "approved", "token.c", None).is_err());
        assert!(inbox.list_pending().unwrap().is_empty());
        let log = inbox.audit_log(10).unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].action, "reject");
        assert_eq!(log[0].actor, "token.b");
        assert_eq!(log[1].action, "propose");
        assert_eq!(log[1].actor, "token.a");
        assert_eq!(log[1].space, "company");
    }

    #[test]
    fn self_approval_needs_admin() {
        let p = PageProposal {
            proposal_id: "1".into(),
            created_at: String::new(),
            proposer: "token.a".into(),
            space: "personal".into(),
            wiki: "personal".into(),
            uri: "u".into(),
            content: "c".into(),
            base_sha256: None,
            reason: String::new(),
            status: "proposed".into(),
            decided_by: None,
            decided_at: None,
            commit_sha: None,
        };
        let me = Actor {
            label: "token.a".into(),
            is_admin: false,
        };
        assert!(check_decidable(&p, &me, &|_| true).is_err());
        let admin = Actor {
            label: "token.a".into(),
            is_admin: true,
        };
        assert!(check_decidable(&p, &admin, &|_| true).is_ok());
        let other = Actor {
            label: "token.b".into(),
            is_admin: false,
        };
        assert!(check_decidable(&p, &other, &|_| true).is_ok());
        assert!(check_decidable(&p, &other, &|_| false).is_err());
    }
}
