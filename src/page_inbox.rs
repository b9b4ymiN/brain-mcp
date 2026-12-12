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

/// Page types that always need approval. Any type that canonicalises to the
/// `profile` or `procedural` section counts too (e.g. `runbook`,
/// `procedural`), see [`always_inbox_kind`].
pub const ALWAYS_INBOX_TYPES: &[&str] = &["profile", "procedure"];

/// Slug prefixes (first path segment) that always need approval, whatever
/// the frontmatter says.
pub const ALWAYS_INBOX_SECTIONS: &[&str] = &["profile", "profiles", "procedural", "procedures"];

/// `Some("profile" | "procedure")` when a page with this frontmatter type
/// and slug must always go to the inbox.
pub fn always_inbox_kind(page_type: Option<&str>, slug: &str) -> Option<&'static str> {
    let by_type = page_type.and_then(|t| {
        let t = t.trim().to_ascii_lowercase();
        if ALWAYS_INBOX_TYPES.contains(&t.as_str()) {
            return Some(if t == "profile" { "profile" } else { "procedure" });
        }
        match crate::ops::canonical_section_for_type(&t) {
            Some("profile") => Some("profile"),
            Some("procedural") => Some("procedure"),
            _ => None,
        }
    });
    by_type.or_else(|| {
        let first = slug.trim_start_matches('/').split('/').next().unwrap_or("");
        let first = first.to_ascii_lowercase();
        if !ALWAYS_INBOX_SECTIONS.contains(&first.as_str()) {
            None
        } else if first.starts_with("profile") {
            Some("profile")
        } else {
            Some("procedure")
        }
    })
}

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

/// Run counts for one procedure page (v2 P2.1). Each row is one
/// (token, UTC day, outcome).
#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct ProcedureStats {
    /// Passing runs recorded after the latest failure.
    pub passes_since_last_fail: usize,
    pub passes: usize,
    pub failures: usize,
    pub last_pass: Option<String>,
    pub last_fail: Option<String>,
}

/// The page inbox + audit log.
/// How one MCP tool call ended, for [`PageInbox::record_token_call`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallOutcome {
    /// The tool ran and returned a result.
    Ok,
    /// The tool ran and returned an error.
    Error,
    /// The call was refused before the tool ran (scope, space or hidden tool).
    Denied,
}

/// Days of per-token activity kept.
pub const TOKEN_ACTIVITY_KEEP_DAYS: i64 = 90;

/// One token's calls over a period (v2 P2.5).
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct TokenActivity {
    /// Token name from the access file.
    pub token: String,
    /// Calls that ran and succeeded.
    pub ok: u64,
    /// Calls that ran and returned an error.
    pub error: u64,
    /// Calls refused before running.
    pub denied: u64,
    /// RFC 3339 time of the last call.
    pub last_at: Option<String>,
    /// Most used tools (up to 5).
    pub tools: Vec<ToolCount>,
}

/// Calls of one tool.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ToolCount {
    /// Tool name.
    pub tool: String,
    /// All calls (ok + error + denied).
    pub calls: u64,
}

pub struct PageInbox {
    path: PathBuf,
    lock: Mutex<()>,
    /// Held across "check base sha → write → commit" so two v2 page writes
    /// (approve or auto-pass) never interleave in one server process.
    apply_lock: Mutex<()>,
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
             );
             CREATE TABLE IF NOT EXISTS procedure_runs(
               seq INTEGER PRIMARY KEY AUTOINCREMENT,
               at TEXT NOT NULL,
               day TEXT NOT NULL,
               actor TEXT NOT NULL,
               space TEXT NOT NULL,
               wiki TEXT NOT NULL,
               uri TEXT NOT NULL,
               outcome TEXT NOT NULL,
               note TEXT,
               UNIQUE(uri, actor, day, outcome)
             );
             CREATE INDEX IF NOT EXISTS procedure_runs_uri ON procedure_runs(uri);
             CREATE TABLE IF NOT EXISTS capture_spaces(
               client_id TEXT NOT NULL,
               operation_id TEXT NOT NULL,
               space TEXT NOT NULL,
               at TEXT NOT NULL,
               PRIMARY KEY(client_id, operation_id)
             );
             CREATE TABLE IF NOT EXISTS token_activity(
               token TEXT NOT NULL,
               day TEXT NOT NULL,
               tool TEXT NOT NULL,
               ok INTEGER NOT NULL DEFAULT 0,
               error INTEGER NOT NULL DEFAULT 0,
               denied INTEGER NOT NULL DEFAULT 0,
               last_at TEXT NOT NULL,
               PRIMARY KEY(token, day, tool)
             );",
        )?;
        // A crash between claiming a proposal and recording the decision
        // leaves it `applying`. Put it back to `proposed`: if the write did
        // land, the base-sha check refuses a second approval. (One server
        // process owns a state directory; see docs/guides/v2-access.md.)
        conn.execute(
            "UPDATE page_proposals SET status='proposed' WHERE status='applying'",
            [],
        )?;
        Ok(Self {
            path,
            lock: Mutex::new(()),
            apply_lock: Mutex::new(()),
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
    pub(crate) fn insert_proposal(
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

    /// Insert a proposal unless `proposer` already has `cap` proposals with
    /// this `reason` created on the current UTC day (v2 P1.6 daily cap for
    /// session summaries). Count and insert happen under one lock, so two
    /// concurrent calls cannot both take the last slot. `Err(count)` when
    /// the cap is reached.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_capped(
        &self,
        proposer: &str,
        space: &str,
        wiki: &str,
        uri: &str,
        content: &str,
        reason: &str,
        cap: usize,
    ) -> Result<std::result::Result<PageProposal, usize>> {
        let _guard = self.lock.lock();
        let conn = self.conn()?;
        let now = Utc::now();
        let day = now.format("%Y-%m-%d").to_string();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM page_proposals WHERE proposer=?1 AND reason=?2 AND substr(created_at,1,10)=?3",
            params![proposer, reason, day],
            |r| r.get(0),
        )?;
        let count = count as usize;
        if count >= cap {
            return Ok(Err(count));
        }
        let id = Uuid::now_v7().to_string();
        let at = now.to_rfc3339();
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO page_proposals(proposal_id,created_at,proposer,space,wiki,uri,content,base_sha256,reason,status)
             VALUES (?1,?2,?3,?4,?5,?6,?7,NULL,?8,'proposed')",
            params![id, at, proposer, space, wiki, uri, content, reason],
        )?;
        tx.execute(
            "INSERT INTO page_audit(at,actor,action,space,uri,proposal_id,commit_sha) VALUES (?1,?2,'propose',?3,?4,?5,NULL)",
            params![at, proposer, space, uri, id],
        )?;
        tx.commit()?;
        drop(conn);
        Ok(Ok(self
            .get(&id)?
            .ok_or_else(|| anyhow!("page proposal {id} vanished after insert"))?))
    }

    /// Record one run of a procedure (v2 P2.1). One `pass` and one `fail`
    /// per (page, token, UTC day) count; a repeat returns `false` and is not
    /// stored again, so one token cannot reach the promotion count in a day.
    #[allow(clippy::too_many_arguments)]
    pub fn record_procedure_run(
        &self,
        actor: &str,
        space: &str,
        wiki: &str,
        uri: &str,
        outcome: &str,
        note: Option<&str>,
    ) -> Result<bool> {
        let _guard = self.lock.lock();
        let now = Utc::now();
        let day = now.format("%Y-%m-%d").to_string();
        let conn = self.conn()?;
        let seen: i64 = conn.query_row(
            "SELECT COUNT(*) FROM procedure_runs WHERE uri=?1 AND actor=?2 AND day=?3 AND outcome=?4",
            params![uri, actor, day, outcome],
            |r| r.get(0),
        )?;
        // One row per (page, token, day, outcome), so a token counts at most
        // once a day towards promotion. A repeat moves the row's time
        // forward: pass 09:00, fail 10:00, pass 11:00 must read as "passed
        // after the latest failure", and fail-pass-fail as "failed last".
        conn.execute(
            "INSERT INTO procedure_runs(at,day,actor,space,wiki,uri,outcome,note)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(uri, actor, day, outcome) DO UPDATE SET at=excluded.at, note=excluded.note",
            params![now.to_rfc3339(), day, actor, space, wiki, uri, outcome, note],
        )?;
        Ok(seen == 0)
    }

    /// Run counts for one procedure page.
    pub fn procedure_stats(&self, uri: &str) -> Result<ProcedureStats> {
        let conn = self.conn()?;
        let last_fail: Option<String> = conn.query_row(
            "SELECT MAX(at) FROM procedure_runs WHERE uri=?1 AND outcome='fail'",
            [uri],
            |r| r.get(0),
        )?;
        let last_pass: Option<String> = conn.query_row(
            "SELECT MAX(at) FROM procedure_runs WHERE uri=?1 AND outcome='pass'",
            [uri],
            |r| r.get(0),
        )?;
        let count = |sql: &str, since: Option<&str>| -> Result<usize> {
            let n: i64 = conn.query_row(sql, params![uri, since.unwrap_or("")], |r| r.get(0))?;
            Ok(n as usize)
        };
        Ok(ProcedureStats {
            passes_since_last_fail: count(
                "SELECT COUNT(*) FROM procedure_runs WHERE uri=?1 AND outcome='pass' AND at>?2",
                last_fail.as_deref(),
            )?,
            passes: count(
                "SELECT COUNT(*) FROM procedure_runs WHERE uri=?1 AND outcome='pass' AND at>?2",
                None,
            )?,
            failures: count(
                "SELECT COUNT(*) FROM procedure_runs WHERE uri=?1 AND outcome='fail' AND at>?2",
                None,
            )?,
            last_pass,
            last_fail,
        })
    }

    /// Remember which space a captured chunk came from (v2 P2.3), so a
    /// later `brain_extract` applies that space's outbound rule. The first
    /// record for an operation wins (captures are idempotent).
    pub fn record_capture_space(&self, client_id: &str, operation_id: &str, space: &str) -> Result<()> {
        let _guard = self.lock.lock();
        self.conn()?.execute(
            "INSERT OR IGNORE INTO capture_spaces(client_id,operation_id,space,at) VALUES (?1,?2,?3,?4)",
            params![client_id, operation_id, space, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    /// The space recorded for a captured chunk, if any.
    pub fn capture_space(&self, client_id: &str, operation_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn()?
            .query_row(
                "SELECT space FROM capture_spaces WHERE client_id=?1 AND operation_id=?2",
                params![client_id, operation_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Count one MCP tool call for a token (v2 P2.5). One row per token,
    /// day and tool; only counts and the last time are kept, never
    /// arguments or results.
    pub fn record_token_call(&self, token: &str, tool: &str, outcome: CallOutcome) -> Result<()> {
        let now = Utc::now();
        let day = now.format("%Y-%m-%d").to_string();
        let (ok, error, denied) = match outcome {
            CallOutcome::Ok => (1, 0, 0),
            CallOutcome::Error => (0, 1, 0),
            CallOutcome::Denied => (0, 0, 1),
        };
        // tool names come from the client; keep them short
        let tool: String = tool.chars().take(64).collect();
        let _guard = self.lock.lock();
        // Delete rows past the keep window once a day, on write, so the
        // table stays bounded even if nobody opens the Console view.
        static PRUNED_DAY: parking_lot::Mutex<String> = parking_lot::Mutex::new(String::new());
        {
            let mut pruned = PRUNED_DAY.lock();
            if *pruned != day {
                let keep_from = (now.date_naive() - chrono::Duration::days(TOKEN_ACTIVITY_KEEP_DAYS))
                    .format("%Y-%m-%d")
                    .to_string();
                self.conn()?
                    .execute("DELETE FROM token_activity WHERE day < ?1", [&keep_from])?;
                *pruned = day.clone();
            }
        }
        self.conn()?.execute(
            "INSERT INTO token_activity(token,day,tool,ok,error,denied,last_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(token,day,tool) DO UPDATE SET
               ok=ok+excluded.ok, error=error+excluded.error,
               denied=denied+excluded.denied, last_at=excluded.last_at",
            params![token, day, tool, ok, error, denied, now.to_rfc3339()],
        )?;
        Ok(())
    }

    /// Calls per token over the last `days` days (today included), newest
    /// use first. Rows older than [`TOKEN_ACTIVITY_KEEP_DAYS`] are deleted
    /// here.
    pub fn token_activity(&self, days: u32) -> Result<Vec<TokenActivity>> {
        let today = Utc::now().date_naive();
        let since = (today - chrono::Duration::days(i64::from(days.max(1)) - 1))
            .format("%Y-%m-%d")
            .to_string();
        let keep_from = (today - chrono::Duration::days(TOKEN_ACTIVITY_KEEP_DAYS))
            .format("%Y-%m-%d")
            .to_string();
        let conn = self.conn()?;
        {
            let _guard = self.lock.lock();
            conn.execute("DELETE FROM token_activity WHERE day < ?1", [&keep_from])?;
        }
        let mut stmt = conn.prepare(
            "SELECT token, tool, SUM(ok), SUM(error), SUM(denied), MAX(last_at)
             FROM token_activity WHERE day >= ?1 GROUP BY token, tool",
        )?;
        let rows = stmt.query_map([&since], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        let mut by_token: std::collections::BTreeMap<String, TokenActivity> = Default::default();
        for row in rows {
            let (token, tool, ok, error, denied, last_at) = row?;
            let entry = by_token.entry(token.clone()).or_insert_with(|| TokenActivity {
                token,
                ..Default::default()
            });
            entry.ok += ok as u64;
            entry.error += error as u64;
            entry.denied += denied as u64;
            if entry.last_at.as_deref().is_none_or(|l| l < last_at.as_str()) {
                entry.last_at = Some(last_at);
            }
            entry.tools.push(ToolCount {
                tool,
                calls: (ok + error + denied) as u64,
            });
        }
        let mut out: Vec<TokenActivity> = by_token.into_values().collect();
        for t in &mut out {
            t.tools.sort_by(|a, b| b.calls.cmp(&a.calls).then(a.tool.cmp(&b.tool)));
            t.tools.truncate(5);
        }
        out.sort_by(|a, b| b.last_at.cmp(&a.last_at));
        Ok(out)
    }

    /// True when a pending proposal for `uri` exists.
    pub fn has_pending(&self, uri: &str) -> Result<bool> {
        let n: i64 = self.conn()?.query_row(
            "SELECT COUNT(*) FROM page_proposals WHERE uri=?1 AND status IN ('proposed','applying')",
            [uri],
            |r| r.get(0),
        )?;
        Ok(n > 0)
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

    /// Claim a pending proposal for approval (`proposed` → `applying`), so
    /// a concurrent approve or reject of the same proposal fails.
    fn claim_for_apply(&self, proposal_id: &str) -> Result<()> {
        let _guard = self.lock.lock();
        let changed = self.conn()?.execute(
            "UPDATE page_proposals SET status='applying' WHERE proposal_id=?1 AND status='proposed'",
            [proposal_id],
        )?;
        if changed != 1 {
            bail!("page proposal {proposal_id} is no longer pending");
        }
        Ok(())
    }

    /// Undo [`Self::claim_for_apply`] after a failed approval.
    fn release_claim(&self, proposal_id: &str) {
        let _guard = self.lock.lock();
        if let Ok(conn) = self.conn() {
            let _ = conn.execute(
                "UPDATE page_proposals SET status='proposed' WHERE proposal_id=?1 AND status='applying'",
                [proposal_id],
            );
        }
    }

    /// Mark a proposal decided. A rejection needs it `proposed`; an approval
    /// needs it `applying` (claimed by [`Self::claim_for_apply`]), so two
    /// deciders cannot both win.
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
        let from = if status == "approved" {
            "applying"
        } else {
            "proposed"
        };
        let _guard = self.lock.lock();
        let conn = self.conn()?;
        let tx = conn.unchecked_transaction()?;
        let now = Utc::now().to_rfc3339();
        let changed = tx.execute(
            "UPDATE page_proposals SET status=?2, decided_by=?3, decided_at=?4, commit_sha=?5
             WHERE proposal_id=?1 AND status=?6",
            params![proposal.proposal_id, status, decided_by, now, commit_sha, from],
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
    let slug = slug_of(manager, uri, wiki);
    let gated_type = [page_type(content), current.as_deref().and_then(page_type)]
        .into_iter()
        .map(|t| always_inbox_kind(t.as_deref(), &slug))
        .flatten()
        .next();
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
            let message = format!(
                "v2 page write: {slug} [space={space}] by {} (auto-pass)",
                actor.label
            );
            let result = {
                let _apply = inbox.apply_lock.lock();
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
    check_decidable(&p, approver, &may_use_space, "approve")?;
    let _apply = inbox.apply_lock.lock();
    inbox.claim_for_apply(&p.proposal_id)?;
    let result = apply_claimed(manager, inbox, &p, approver);
    if let Err(e) = &result
        && e.downcast_ref::<AppliedUnrecorded>().is_none()
    {
        inbox.release_claim(&p.proposal_id);
    }
    result
}

/// The page write landed but the inbox could not record the approval.
#[derive(Debug)]
struct AppliedUnrecorded(String);

impl std::fmt::Display for AppliedUnrecorded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AppliedUnrecorded {}

fn apply_claimed(
    manager: &WikiEngine,
    inbox: &PageInbox,
    p: &PageProposal,
    approver: &Actor,
) -> Result<serde_json::Value> {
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
    // The page is written now. If recording the decision fails, try once
    // more, then keep the row `applying` (never back to `proposed`, so it
    // cannot be rejected or re-applied while the write is live).
    if let Err(first) = inbox.decide(p, "approved", &approver.label, commit.as_deref()) {
        if inbox
            .decide(p, "approved", &approver.label, commit.as_deref())
            .is_err()
        {
            return Err(AppliedUnrecorded(format!(
                "page {} was written (commit {}) but recording the approval failed: {first}",
                p.uri,
                commit.as_deref().unwrap_or("none")
            ))
            .into());
        }
    }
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
    // Same rule as claims: a non-admin token cannot decide on its own
    // proposal, approve or reject.
    check_decidable(&p, approver, &may_use_space, "reject")?;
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
    verb: &str,
) -> Result<()> {
    if p.status != "proposed" {
        bail!("page proposal {} is no longer pending", p.proposal_id);
    }
    if !may_use_space(&p.space) {
        bail!("space '{}' is not granted to {}", p.space, approver.label);
    }
    if p.proposer == approver.label && !approver.is_admin {
        bail!("cannot {verb} your own proposal (only an admin may)");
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

    // The same token on the same day: the latest run decides, so a failure
    // after a pass is not hidden by an earlier failure that day.
    #[test]
    fn procedure_runs_latest_outcome_of_a_day_wins() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = PageInbox::open_in(dir.path()).unwrap();
        let u = "wiki://personal/procedures/deploy";
        let run = |o: &str| inbox.record_procedure_run("t", "personal", "personal", u, o, None).unwrap();
        assert!(run("fail"));
        assert!(run("pass"));
        assert!(!run("fail"), "second fail of the day is not a new row");
        assert_eq!(inbox.procedure_stats(u).unwrap().passes_since_last_fail, 0);
        assert!(!run("pass"));
        assert_eq!(inbox.procedure_stats(u).unwrap().passes_since_last_fail, 1);
        assert_eq!(inbox.procedure_stats(u).unwrap().passes, 1, "one pass per token per day");
    }

    #[test]
    fn claimed_proposal_cannot_be_rejected_or_claimed_twice() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = PageInbox::open_in(dir.path()).unwrap();
        let p = inbox
            .insert_proposal("token.a", "company", "company", "wiki://company/x", "c", None, "r")
            .unwrap();
        inbox.claim_for_apply(&p.proposal_id).unwrap();
        assert!(inbox.claim_for_apply(&p.proposal_id).is_err(), "second approver");
        assert!(inbox.decide(&p, "rejected", "token.b", None).is_err(), "reject mid-apply");
        inbox.decide(&p, "approved", "token.c", Some("sha")).unwrap();
        assert_eq!(inbox.get(&p.proposal_id).unwrap().unwrap().status, "approved");

        // A crash mid-apply leaves `applying`; reopening puts it back.
        let q = inbox
            .insert_proposal("token.a", "company", "company", "wiki://company/y", "c", None, "r")
            .unwrap();
        inbox.claim_for_apply(&q.proposal_id).unwrap();
        drop(inbox);
        let inbox = PageInbox::open_in(dir.path()).unwrap();
        assert_eq!(inbox.get(&q.proposal_id).unwrap().unwrap().status, "proposed");
        // release_claim is a no-op unless the row is `applying`.
        inbox.release_claim(&q.proposal_id);
        assert_eq!(inbox.list_pending().unwrap().len(), 1);
    }

    #[test]
    fn always_inbox_covers_type_aliases_and_sections() {
        assert_eq!(always_inbox_kind(Some("profile"), "concepts/x"), Some("profile"));
        assert_eq!(always_inbox_kind(Some("procedure"), "concepts/x"), Some("procedure"));
        assert_eq!(always_inbox_kind(Some("runbook"), "concepts/x"), Some("procedure"));
        assert_eq!(always_inbox_kind(Some("Procedural"), "concepts/x"), Some("procedure"));
        assert_eq!(always_inbox_kind(Some("concept"), "profiles/best"), Some("profile"));
        assert_eq!(always_inbox_kind(None, "procedural/deploy"), Some("procedure"));
        assert_eq!(always_inbox_kind(Some("concept"), "concepts/coffee"), None);
        assert_eq!(always_inbox_kind(None, "concepts/profile-ideas"), None);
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
        assert!(check_decidable(&p, &me, &|_| true, "approve").is_err());
        let admin = Actor {
            label: "token.a".into(),
            is_admin: true,
        };
        assert!(check_decidable(&p, &admin, &|_| true, "approve").is_ok());
        let other = Actor {
            label: "token.b".into(),
            is_admin: false,
        };
        assert!(check_decidable(&p, &other, &|_| true, "approve").is_ok());
        assert!(check_decidable(&p, &other, &|_| false, "approve").is_err());
    }
}
