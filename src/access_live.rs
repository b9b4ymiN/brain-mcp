//! v2 P1.7 — a token registry that can change while the server runs.
//!
//! [`LiveRegistry`] holds the current [`AccessRegistry`] behind a lock. The
//! `/mcp` auth middleware reads the current one on every request, so a token
//! created, changed, disabled or deleted in the Console takes effect on the
//! next request without a restart. Every change edits a copy of the parsed
//! file, validates it with [`AccessRegistry::from_file`], writes it to disk
//! (atomically, keeping `<file>.bak`) and only then swaps it in. A change
//! that fails validation or cannot be written changes nothing.
//!
//! Writing the file from the Console drops TOML comments; the previous
//! version is kept as `<file>.bak`.
//!
//! The edit helpers ([`add_space`], [`create_token`], ...) work on an
//! [`AccessFile`] so they can be tested without a server.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use serde::Serialize;

use crate::access::{
    AccessFile, AccessRegistry, PageWrite, Scope, SpaceDef, TokenEntry, generate_token,
    token_sha256_hex, validate_space_name, validate_token_name,
};

/// The running server's token registry (cheap to clone; clones share state).
#[derive(Clone, Debug)]
pub struct LiveRegistry {
    current: Arc<RwLock<Arc<AccessRegistry>>>,
    path: Option<PathBuf>,
    write_lock: Arc<Mutex<()>>,
}

impl From<AccessRegistry> for LiveRegistry {
    fn from(registry: AccessRegistry) -> Self {
        Self::new(registry, None)
    }
}

impl LiveRegistry {
    /// Wrap a loaded registry. `path` is where changes are written; `None`
    /// keeps changes in memory only (tests).
    pub fn new(registry: AccessRegistry, path: Option<PathBuf>) -> Self {
        Self {
            current: Arc::new(RwLock::new(Arc::new(registry))),
            path,
            write_lock: Arc::new(Mutex::new(())),
        }
    }

    /// The registry in effect now.
    pub fn current(&self) -> Arc<AccessRegistry> {
        self.current.read().clone()
    }

    /// The registry file, if changes are persisted.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Apply `edit` to a copy of the current file, validate, persist, swap.
    /// Changes are serialized; a failed edit, validation or write leaves the
    /// registry and the file unchanged.
    pub fn update<T>(
        &self,
        edit: impl FnOnce(&mut AccessFile) -> Result<T, String>,
    ) -> Result<T, String> {
        let _guard = self.write_lock.lock();
        let mut file = self.current().source().clone();
        let out = edit(&mut file)?;
        let registry = AccessRegistry::from_file(file.clone())?;
        if let Some(path) = &self.path {
            persist(path, &file)?;
        }
        *self.current.write() = Arc::new(registry);
        Ok(out)
    }

    /// Re-read the file from disk (after a manual edit).
    pub fn reload(&self) -> Result<(), String> {
        let _guard = self.write_lock.lock();
        let Some(path) = &self.path else {
            return Err("this registry has no file".to_owned());
        };
        let registry = AccessRegistry::load(path).map_err(|e| e.to_string())?;
        *self.current.write() = Arc::new(registry);
        Ok(())
    }
}

/// Write `file` to `path` atomically: `<path>.tmp` (mode 0600 on unix),
/// copy the old file to `<path>.bak`, rename.
fn persist(path: &Path, file: &AccessFile) -> Result<(), String> {
    let body = toml::to_string_pretty(file).map_err(|e| format!("cannot render registry: {e}"))?;
    let header = "# brain-mcp token registry. Edited by the Console (v2 P1.7);\n\
                  # the previous version is kept next to this file as .bak.\n\n";
    // Write through a symlink to the real file (a rename would replace the
    // link with a plain file).
    let real = match std::fs::canonicalize(path) {
        Ok(real) => real,
        Err(_) if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) => {
            return Err(format!(
                "{} is a symlink to a file that does not exist; fix the link first",
                path.display()
            ));
        }
        Err(_) => path.to_path_buf(),
    };
    let path = real.as_path();
    let tmp = path.with_extension("toml.tmp");
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&tmp)
            .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
        f.write_all(format!("{header}{body}").as_bytes())
            .and_then(|_| f.sync_all())
            .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    if path.exists() {
        let bak = path.with_extension("toml.bak");
        // Created 0600 before any byte is written (fs::copy would copy the
        // source's mode first).
        let mut src = std::fs::File::open(path)
            .map_err(|e| format!("cannot back up {}: {e}", path.display()))?;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut dst = opts
            .open(&bak)
            .map_err(|e| format!("cannot write {}: {e}", bak.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // An existing .bak keeps its old mode on open; tighten it.
            let _ = dst.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        std::io::copy(&mut src, &mut dst)
            .map_err(|e| format!("cannot back up {}: {e}", path.display()))?;
    }
    std::fs::rename(&tmp, path).map_err(|e| format!("cannot replace {}: {e}", path.display()))
}

// ── Views (never include a hash) ──────────────────────────────────────────────

/// A token as the Console shows it. The hash is never returned.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct TokenView {
    pub name: String,
    pub scopes: Vec<String>,
    pub spaces: Vec<String>,
    pub default_space: Option<String>,
    pub disabled: bool,
    /// True when the entry has a bearer token (false = Cloudflare Access only).
    pub has_bearer: bool,
    pub access_identities: Vec<String>,
}

impl From<&TokenEntry> for TokenView {
    fn from(e: &TokenEntry) -> Self {
        Self {
            name: e.name.clone(),
            scopes: e.scopes.iter().map(|s| s.as_str().to_owned()).collect(),
            spaces: e.spaces.clone(),
            default_space: e.default_space.clone(),
            disabled: e.disabled,
            has_bearer: e.sha256.is_some(),
            access_identities: e.access_identities.clone(),
        }
    }
}

// ── Edits on an AccessFile ────────────────────────────────────────────────────

/// Add (or re-add) a space definition. The wiki is created by the caller.
pub fn add_space(file: &mut AccessFile, name: &str, page_write: Option<PageWrite>) -> Result<(), String> {
    validate_space_name(name)?;
    if file.spaces.iter().any(|d| d.name == name) {
        return Err(format!("space '{name}' already exists"));
    }
    file.spaces.push(SpaceDef {
        name: name.to_owned(),
        wiki: None,
        page_write,
        outbound: None,
    });
    Ok(())
}

/// Remove a space definition and take it out of every token's `spaces`.
/// Returns the names of tokens that lost the space. A token left with no
/// space is disabled (an empty list is invalid). Refuses the default space.
pub fn remove_space(file: &mut AccessFile, name: &str) -> Result<Vec<String>, String> {
    let default = file
        .default_space
        .clone()
        .unwrap_or_else(|| crate::access::DEFAULT_SPACE.to_owned());
    if name == default {
        return Err(format!("'{name}' is the default space and cannot be removed"));
    }
    file.spaces.retain(|d| d.name != name);
    let mut touched = Vec::new();
    for t in &mut file.tokens {
        if t.spaces.iter().any(|s| s == name) {
            t.spaces.retain(|s| s != name);
            if t.default_space.as_deref() == Some(name) {
                t.default_space = None;
            }
            touched.push(if t.spaces.is_empty() {
                format!("{} (deleted: it had no other space)", t.name)
            } else {
                t.name.clone()
            });
        }
    }
    // A token whose only space was removed is deleted, not moved to the
    // default space: re-enabling it later must never grant a space it
    // never had.
    file.tokens.retain(|t| !t.spaces.is_empty());
    Ok(touched)
}

/// Set a space's page write policy (adds a definition if there is none).
pub fn set_space_policy(file: &mut AccessFile, name: &str, page_write: PageWrite) -> Result<(), String> {
    set_space_rules(file, name, Some(page_write), None)
}

/// Set a space's page-write policy and/or outbound rule (v2 P2.3). `None`
/// leaves that rule as it is.
pub fn set_space_rules(
    file: &mut AccessFile,
    name: &str,
    page_write: Option<PageWrite>,
    outbound: Option<crate::access::Outbound>,
) -> Result<(), String> {
    validate_space_name(name)?;
    if page_write.is_none() && outbound.is_none() {
        return Err("nothing to change: give page_write and/or outbound".to_owned());
    }
    let def = match file.spaces.iter().position(|d| d.name == name) {
        Some(i) => &mut file.spaces[i],
        None => {
            file.spaces.push(SpaceDef {
                name: name.to_owned(),
                wiki: None,
                page_write: None,
                outbound: None,
            });
            file.spaces.last_mut().expect("just pushed")
        }
    };
    if let Some(p) = page_write {
        def.page_write = Some(p);
    }
    if let Some(o) = outbound {
        def.outbound = Some(o);
    }
    Ok(())
}

/// Parse scope names.
pub fn parse_scopes(raw: &[String]) -> Result<Vec<Scope>, String> {
    let mut out: Vec<Scope> = Vec::new();
    for s in raw {
        let scope = Scope::parse(s)?;
        if !out.contains(&scope) {
            out.push(scope);
        }
    }
    Ok(out)
}

/// Create a token. Returns the plaintext token — shown once, never stored.
pub fn create_token(
    file: &mut AccessFile,
    name: &str,
    scopes: Vec<Scope>,
    spaces: Vec<String>,
    default_space: Option<String>,
) -> Result<String, String> {
    validate_token_name(name)?;
    if file.tokens.iter().any(|t| t.name == name) {
        return Err(format!("token '{name}' already exists"));
    }
    let token = generate_token();
    file.tokens.push(TokenEntry {
        name: name.to_owned(),
        sha256: Some(token_sha256_hex(&token)),
        scopes,
        spaces,
        default_space,
        disabled: false,
        access_identities: Vec::new(),
    });
    Ok(token)
}

/// Fields of a token the Console may change. `None` = unchanged.
#[derive(Clone, Debug, Default)]
pub struct TokenChange {
    pub scopes: Option<Vec<Scope>>,
    pub spaces: Option<Vec<String>>,
    /// `Some(None)` clears it.
    pub default_space: Option<Option<String>>,
    pub disabled: Option<bool>,
}

/// Change a token's scopes, spaces, default space or disabled flag.
pub fn update_token(file: &mut AccessFile, name: &str, change: TokenChange) -> Result<(), String> {
    let entry = file
        .tokens
        .iter_mut()
        .find(|t| t.name == name)
        .ok_or_else(|| format!("no token '{name}'"))?;
    if let Some(scopes) = change.scopes {
        entry.scopes = scopes;
    }
    if let Some(spaces) = change.spaces {
        entry.spaces = spaces;
    }
    if let Some(ds) = change.default_space {
        entry.default_space = ds;
    }
    if let Some(disabled) = change.disabled {
        entry.disabled = disabled;
    }
    Ok(())
}

/// Replace a token's secret. Returns the new plaintext token.
pub fn rotate_token(file: &mut AccessFile, name: &str) -> Result<String, String> {
    let entry = file
        .tokens
        .iter_mut()
        .find(|t| t.name == name)
        .ok_or_else(|| format!("no token '{name}'"))?;
    let token = generate_token();
    entry.sha256 = Some(token_sha256_hex(&token));
    Ok(token)
}

/// Delete a token entry.
pub fn delete_token(file: &mut AccessFile, name: &str) -> Result<(), String> {
    let before = file.tokens.len();
    file.tokens.retain(|t| t.name != name);
    if file.tokens.len() == before {
        return Err(format!("no token '{name}'"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> AccessRegistry {
        AccessRegistry::from_toml(&format!(
            "default_space = \"personal\"\n[[spaces]]\nname = \"company\"\n\n\
             [[tokens]]\nname = \"codex\"\nsha256 = \"{}\"\nscopes = [\"read\"]\nspaces = [\"company\"]\n",
            token_sha256_hex("old")
        ))
        .unwrap()
    }

    #[test]
    fn token_created_resolves_at_once_and_file_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.toml");
        let live = LiveRegistry::new(base(), Some(path.clone()));
        let tok = live
            .update(|f| create_token(f, "n8n", vec![Scope::Read, Scope::Propose], vec!["personal".into()], None))
            .unwrap();
        assert!(tok.starts_with("bmcp_"));
        assert_eq!(live.current().resolve_bearer(&tok).unwrap().name, "n8n");
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("n8n") && !on_disk.contains(&tok));
        // reload from disk gives the same answer
        assert_eq!(AccessRegistry::load(&path).unwrap().resolve_bearer(&tok).unwrap().name, "n8n");
    }

    #[cfg(unix)]
    #[test]
    fn file_and_backup_are_owner_only_and_symlink_is_kept() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real-access.toml");
        let link = dir.path().join("access.toml");
        std::fs::write(&real, "# old\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let live = LiveRegistry::new(base(), Some(link.clone()));
        live.update(|f| create_token(f, "n8n", vec![Scope::Read], vec!["personal".into()], None))
            .unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&real), 0o600);
        assert_eq!(mode(&real.with_extension("toml.bak")), 0o600);
        assert_eq!(std::fs::read_to_string(real.with_extension("toml.bak")).unwrap(), "# old\n");

        // A dangling link is refused instead of being replaced by a file.
        std::fs::remove_file(&real).unwrap();
        let err = live
            .update(|f| create_token(f, "zcrew", vec![Scope::Read], vec!["personal".into()], None))
            .unwrap_err();
        assert!(err.contains("symlink"), "{err}");
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    }

    #[test]
    fn invalid_change_leaves_everything_unchanged() {
        let live = LiveRegistry::from(base());
        let err = live
            .update(|f| update_token(f, "codex", TokenChange { spaces: Some(vec![]), ..Default::default() }))
            .unwrap_err();
        assert!(err.contains("spaces must not be empty"), "{err}");
        assert!(live.current().resolve_bearer("old").is_some());
    }

    #[test]
    fn rotate_disable_delete() {
        let live = LiveRegistry::from(base());
        let new = live.update(|f| rotate_token(f, "codex")).unwrap();
        assert!(live.current().resolve_bearer("old").is_none());
        assert!(live.current().resolve_bearer(&new).is_some());
        live.update(|f| update_token(f, "codex", TokenChange { disabled: Some(true), ..Default::default() }))
            .unwrap();
        assert!(live.current().resolve_bearer(&new).is_none());
        live.update(|f| delete_token(f, "codex")).unwrap();
        assert_eq!(live.current().entries().count(), 0);
    }

    #[test]
    fn removing_a_space_strips_it_from_tokens() {
        let live = LiveRegistry::from(base());
        let touched = live.update(|f| remove_space(f, "company")).unwrap();
        assert_eq!(touched, vec!["codex (deleted: it had no other space)".to_owned()]);
        // codex had only company: it is deleted, never moved to personal
        assert_eq!(live.current().entries().count(), 0);
        assert!(live.update(|f| remove_space(f, "personal")).is_err());
    }
}
