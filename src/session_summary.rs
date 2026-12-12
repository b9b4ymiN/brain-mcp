//! Session summaries from agent hooks (design v2 P1.6, decision D3).
//!
//! Flow: a client's session-end hook calls
//! `brain_propose {kind: "session_summary", summary, ...}` → daily cap per
//! token → secret filter → page Inbox (always held for approval, whatever
//! the space's page policy). Nothing is written to the wiki until someone
//! with confirm scope approves it.
//!
//! - Cap: [`DEFAULT_DAILY_CAP`] summaries per token per UTC day, counted
//!   from the inbox itself (so a restart does not reset it); override with
//!   `BRAIN_SESSION_SUMMARY_DAILY_CAP`.
//! - Secret filter: the built-in redaction patterns of `llm-wiki ingest
//!   --redact` plus the patterns below, applied before anything is stored.

use std::sync::LazyLock;

use regex::Regex;

/// Summaries per token per UTC day (design doc proposal; Best may change).
pub const DEFAULT_DAILY_CAP: usize = 5;

/// Inbox reason for session summaries; also the key the cap counts by.
pub const REASON: &str = "session summaries always need approval";

/// Longest summary accepted, in bytes.
pub const MAX_SUMMARY_BYTES: usize = 16 * 1024;

/// The cap in force: `BRAIN_SESSION_SUMMARY_DAILY_CAP` or the default.
pub fn daily_cap() -> usize {
    std::env::var("BRAIN_SESSION_SUMMARY_DAILY_CAP")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_DAILY_CAP)
}

static EXTRA: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    [
        (
            "private-key",
            r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----",
        ),
        ("jwt", r"eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}"),
        ("api-key", r"\bsk-[A-Za-z0-9_-]{16,}"),
        ("github-token", r"\bgh[pousr]_[A-Za-z0-9]{20,}"),
        ("slack-token", r"\bxox[abprs]-[A-Za-z0-9-]{10,}"),
        (
            "assignment",
            r"(?i)\b(password|passwd|pwd|secret|token|api[_-]?key|access[_-]?key)\b(\s*[:=]\s*)\S+",
        ),
        ("bearer", r"(?i)\bbearer\s+[A-Za-z0-9\-._~+/=]{16,}"),
    ]
    .into_iter()
    .map(|(n, p)| (n, Regex::new(p).expect("valid secret pattern")))
    .collect()
});

/// Redact secrets from `text`. Returns the cleaned text and the names of
/// the patterns that matched (for the response; never the secrets).
pub fn redact(text: &str) -> (String, Vec<String>) {
    let mut names = Vec::new();
    let mut out = text.to_owned();
    for (name, re) in EXTRA.iter() {
        if re.is_match(&out) {
            names.push((*name).to_owned());
            out = if *name == "assignment" {
                re.replace_all(&out, "$1$2[REDACTED]").into_owned()
            } else {
                re.replace_all(&out, format!("[REDACTED:{name}]").as_str())
                    .into_owned()
            };
        }
    }
    let (body, matches) =
        crate::ops::redact::redact_body(&out, &crate::config::RedactConfig::default());
    for m in matches {
        if !names.contains(&m.pattern_name) {
            names.push(m.pattern_name);
        }
    }
    (body, names)
}

/// Text safe inside a double-quoted YAML string: quotes, backslashes and
/// every control or line-separator character become a space.
fn yaml_safe(text: &str, max_chars: usize) -> String {
    text.chars()
        .map(|c| {
            if c == '"' || c == '\\' || c.is_control() || c == '\u{2028}' || c == '\u{2029}' {
                ' '
            } else {
                c
            }
        })
        .take(max_chars)
        .collect()
}

/// Page content for an approved summary.
pub fn page_content(title: &str, summary: &str, client: &str, session_id: Option<&str>) -> String {
    // At most 200 characters; a trailing backslash would escape the
    // closing quote of the YAML string.
    let title = yaml_safe(title, 200);
    let client = yaml_safe(client, 200);
    let mut fm = format!(
        "---\ntitle: \"{title}\"\ntype: doc\nstatus: active\ntags:\n  - session-summary\nsource_client: \"{client}\"\n"
    );
    if let Some(id) = session_id {
        let id: String = id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .take(80)
            .collect();
        fm.push_str(&format!("session_id: \"{id}\"\n"));
    }
    fm.push_str("---\n\n");
    fm.push_str(summary.trim());
    fm.push('\n');
    fm
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_cannot_break_the_frontmatter() {
        let page = page_content("a\"b\\\u{0}c\u{85}d\u{2028}e\nf", "body", "cli\"x", None);
        let fm_title = page.lines().nth(1).unwrap();
        assert_eq!(fm_title, "title: \"a b  c d e f\"");
        assert!(page.contains("source_client: \"cli x\""));
    }

    #[test]
    fn redacts_common_secrets() {
        let text = "deployed with token=abc123def456 and Bearer abcdefghijklmnopqrstuv\n\
                    key sk-proj-ABCDEFGHIJKLMNOPQRST and ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789\n\
                    mail best@example.com password: hunter2\n\
                    -----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----";
        let (out, names) = redact(text);
        for secret in [
            "abc123def456",
            "abcdefghijklmnopqrstuv",
            "sk-proj-ABCDEFGHIJKLMNOPQRST",
            "ghp_ABCDEF",
            "hunter2",
            "best@example.com",
            "AAAA",
        ] {
            assert!(!out.contains(secret), "{secret} left in: {out}");
        }
        assert!(names.contains(&"assignment".to_owned()), "{names:?}");
        assert!(out.contains("deployed with token=[REDACTED]"), "{out}");
    }

    #[test]
    fn plain_thai_text_is_untouched() {
        let text = "วันนี้แก้ tokenizer ไทยและทดสอบ brain_recall ผ่านแล้ว";
        let (out, names) = redact(text);
        assert_eq!(out, text);
        assert!(names.is_empty());
    }
}
