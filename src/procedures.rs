//! Procedure lifecycle (v2 P2.1): agents report runs of a procedure page,
//! and enough passing runs propose promoting it to `status: verified`.
//!
//! - `brain_propose {kind: "procedure_run", uri, outcome: "pass"|"fail",
//!   note?}` records one run. One `pass` and one `fail` count per
//!   (page, token, UTC day), so a single token needs several days to reach
//!   the promotion count on its own.
//! - When the passing runs since the latest failure reach
//!   [`promote_at`] (default 3, env `BRAIN_PROCEDURE_PROMOTE_AT`) and the
//!   page is not `verified`, a page proposal sets `status: verified`,
//!   `verified_count` and `last_verified`. Procedure pages always go to the
//!   Inbox, so a person (or a confirm-scope token other than the one that
//!   reported the last run) approves the promotion.
//! - A failing run of a `verified` page proposes `status: needs_review`
//!   with `failure_count` and `last_failed`.
//! - Nothing is written to a page without approval, and no proposal is made
//!   while another proposal for the same page is pending.
//!
//! Search multiplies scores by status (`[search.status]`): `verified`
//! ranks above `draft`, `needs_review` and `deprecated` rank lower.

use serde_yaml::Value;

/// Default number of passing runs (distinct token-days since the latest
/// failure) that proposes a promotion.
pub const DEFAULT_PROMOTE_AT: usize = 3;

/// Longest note kept with a run.
pub const MAX_NOTE_BYTES: usize = 2 * 1024;

/// Reason on promotion proposals.
pub const PROMOTE_REASON: &str = "procedure passed enough runs to be marked verified";

/// Reason on demotion proposals.
pub const DEMOTE_REASON: &str = "verified procedure failed a run and needs review";

/// Promotion count from `BRAIN_PROCEDURE_PROMOTE_AT` (1..=100), else 3.
pub fn promote_at() -> usize {
    std::env::var("BRAIN_PROCEDURE_PROMOTE_AT")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| (1..=100).contains(n))
        .unwrap_or(DEFAULT_PROMOTE_AT)
}

/// `status` of a page (lower case), if any.
pub fn page_status(content: &str) -> Option<String> {
    crate::frontmatter::parse(content)
        .frontmatter
        .get("status")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
}

fn day(rfc3339: Option<&str>) -> Value {
    match rfc3339 {
        Some(at) if at.len() >= 10 => Value::String(at[..10].to_owned()),
        _ => Value::Null,
    }
}

/// The page with `status: verified`, `verified_count` and `last_verified`.
pub fn promoted_content(current: &str, verified_count: usize, last_pass: Option<&str>) -> String {
    let parsed = crate::frontmatter::parse(current);
    let mut fm = parsed.frontmatter;
    fm.insert("status".into(), Value::String("verified".into()));
    fm.insert("verified_count".into(), Value::Number(verified_count.into()));
    fm.insert("last_verified".into(), day(last_pass));
    crate::frontmatter::write(&fm, &parsed.body)
}

/// The page with `status: needs_review`, `failure_count` and `last_failed`.
pub fn demoted_content(current: &str, failure_count: usize, last_fail: Option<&str>) -> String {
    let parsed = crate::frontmatter::parse(current);
    let mut fm = parsed.frontmatter;
    fm.insert("status".into(), Value::String("needs_review".into()));
    fm.insert("failure_count".into(), Value::Number(failure_count.into()));
    fm.insert("last_failed".into(), day(last_fail));
    crate::frontmatter::write(&fm, &parsed.body)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = "---\ntitle: Restart n8n\ntype: procedure\nstatus: draft\nverification:\n- curl /healthz\n---\n\n## Steps\n1. docker restart n8n\n";

    #[test]
    fn promote_sets_fields_and_keeps_body() {
        let out = promoted_content(PAGE, 3, Some("2026-12-12T10:00:00+00:00"));
        assert_eq!(page_status(&out).as_deref(), Some("verified"));
        assert!(out.contains("verified_count: 3"));
        assert!(out.contains("last_verified: 2026-12-12"));
        assert!(out.contains("docker restart n8n"));
        assert!(out.contains("curl /healthz"));
    }

    #[test]
    fn demote_sets_needs_review() {
        let out = demoted_content(&promoted_content(PAGE, 3, None), 1, Some("2026-12-13T01:00:00Z"));
        assert_eq!(page_status(&out).as_deref(), Some("needs_review"));
        assert!(out.contains("failure_count: 1"));
        assert!(out.contains("last_failed: 2026-12-13"));
    }
}
