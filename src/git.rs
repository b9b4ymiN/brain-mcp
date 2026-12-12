use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use git2::{Delta, Repository, Signature};
use serde::{Deserialize, Serialize};

/// Initialise a new git repository at `path`.
pub fn init_repo(path: &Path) -> Result<()> {
    Repository::init(path)
        .with_context(|| format!("failed to init git repo at {}", path.display()))?;
    Ok(())
}

fn make_signature(repo: &Repository) -> Result<Signature<'_>> {
    repo.signature()
        .or_else(|_| Signature::now("llm-wiki", "llm-wiki@localhost"))
        .context("failed to create git signature")
}

const MAX_RETRIES: u32 = 3;
const BACKOFF_MS: &[u64] = &[100, 200, 400];

/// Stage all files and commit. Returns empty string if nothing to commit.
pub fn commit(repo_root: &Path, message: &str) -> Result<String> {
    do_commit(repo_root, message, |repo| {
        let mut index = repo.index()?;
        index.add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)?;
        index.write()?;
        let tree_oid = index.write_tree()?;
        let tree = repo.find_tree(tree_oid)?;
        let parent = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
        Ok((tree, tree_oid, parent))
    })
}

/// Stage specific paths and commit. Returns empty string if nothing to commit.
pub fn commit_paths(repo_root: &Path, paths: &[&Path], message: &str) -> Result<String> {
    do_commit(repo_root, message, |repo| {
        let mut index = repo.index()?;
        for path in paths {
            let rel = path.strip_prefix(repo_root).unwrap_or(path);
            if path.exists() {
                index.add_path(rel)?;
            } else {
                index.remove_path(rel)?;
            }
        }
        index.write()?;
        let tree_oid = index.write_tree()?;
        let tree = repo.find_tree(tree_oid)?;
        let parent = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
        Ok((tree, tree_oid, parent))
    })
}

/// Commit exactly `paths` (their working-tree content) on top of HEAD.
/// Unlike [`commit_paths`], anything else already staged in the index is
/// left staged and NOT included (v2 page writes commit only the page).
/// Returns empty string if nothing changed.
pub fn commit_only_paths(repo_root: &Path, paths: &[&Path], message: &str) -> Result<String> {
    do_commit(repo_root, message, |repo| {
        let parent = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
        let mut tree_index = git2::Index::new()?;
        if let Some(parent) = &parent {
            tree_index.read_tree(&parent.tree()?)?;
        }
        let mut index = repo.index()?;
        for path in paths {
            let rel = path.strip_prefix(repo_root).unwrap_or(path);
            if path.exists() {
                let bytes = std::fs::read(path)?;
                let blob = repo.blob(&bytes)?;
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                let entry = git2::IndexEntry {
                    ctime: git2::IndexTime::new(0, 0),
                    mtime: git2::IndexTime::new(0, 0),
                    dev: 0,
                    ino: 0,
                    mode: 0o100644,
                    uid: 0,
                    gid: 0,
                    file_size: bytes.len() as u32,
                    id: blob,
                    flags: (rel_str.len().min(0xfff)) as u16,
                    flags_extended: 0,
                    path: rel_str.into_bytes(),
                };
                tree_index.add(&entry)?;
                index.add_path(rel)?;
            } else {
                let _ = tree_index.remove_path(rel);
                let _ = index.remove_path(rel);
            }
        }
        // Keep the real index in step for these paths only.
        index.write()?;
        let tree_oid = tree_index.write_tree_to(repo)?;
        let tree = repo.find_tree(tree_oid)?;
        Ok((tree, tree_oid, parent))
    })
}

/// Shared commit logic with lock-contention retry.
fn do_commit<F>(repo_root: &Path, message: &str, stage: F) -> Result<String>
where
    F: Fn(&Repository) -> Result<(git2::Tree<'_>, git2::Oid, Option<git2::Commit<'_>>)>,
{
    let mut attempt = 0;
    loop {
        attempt += 1;
        match try_commit(repo_root, message, &stage) {
            Ok(result) => return Ok(result),
            Err(e) if attempt < MAX_RETRIES && is_lock_error(&e) => {
                let backoff = BACKOFF_MS[(attempt - 1) as usize];
                tracing::warn!(
                    "git lock contention, retry {attempt}/{} after {backoff}ms",
                    MAX_RETRIES
                );
                std::thread::sleep(std::time::Duration::from_millis(backoff));
            }
            Err(e) => {
                if is_lock_error(&e) {
                    try_remove_lock(repo_root);
                }
                return Err(e);
            }
        }
    }
}

fn try_commit<F>(repo_root: &Path, message: &str, stage: &F) -> Result<String>
where
    F: Fn(&Repository) -> Result<(git2::Tree<'_>, git2::Oid, Option<git2::Commit<'_>>)>,
{
    let repo = Repository::open(repo_root)
        .with_context(|| format!("failed to open repo at {}", repo_root.display()))?;
    let sig = make_signature(&repo)?;

    let (tree, tree_oid, parent) = stage(&repo)?;

    // Skip if tree matches parent (nothing changed)
    if let Some(ref p) = parent
        && p.tree_id() == tree_oid
    {
        return Ok(String::new());
    }

    let parents: Vec<&git2::Commit> = parent.iter().collect();
    let oid = repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &parents)?;
    Ok(oid.to_string())
}

fn is_lock_error(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}");
    msg.to_lowercase().contains("lock") || msg.contains(".git/index.lock")
}

fn try_remove_lock(repo_root: &Path) {
    let lock_path = repo_root.join(".git").join("index.lock");
    if lock_path.exists() {
        tracing::error!("removing stale git lock file: {}", lock_path.display());
        let _ = std::fs::remove_file(&lock_path);
    }
}

/// Get current HEAD commit hash. Returns None if repo has no commits.
pub fn current_head(repo_root: &Path) -> Option<String> {
    let repo = Repository::open(repo_root).ok()?;
    let head = repo.head().ok()?.peel_to_commit().ok()?;
    Some(head.id().to_string())
}

// ── Change detection ──────────────────────────────────────────────────────────

/// A file that changed between git tree states.
#[derive(Debug, Clone)]
pub struct ChangedFile {
    /// Repository-relative path of the changed file.
    pub path: PathBuf,
    /// Git delta status (Added, Modified, Deleted, etc.).
    pub status: Delta,
}

/// Detect changed `.md` files under `wiki/` in the working tree vs HEAD.
pub fn changed_wiki_files(repo_root: &Path, wiki_root: &Path) -> Result<Vec<ChangedFile>> {
    let repo = Repository::open(repo_root)
        .with_context(|| format!("failed to open repo at {}", repo_root.display()))?;
    let head_tree = repo
        .head()
        .and_then(|h| h.peel_to_tree())
        .context("no HEAD commit")?;
    let mut opts = git2::DiffOptions::new();
    opts.include_untracked(true).recurse_untracked_dirs(true);
    let diff = repo.diff_tree_to_workdir_with_index(Some(&head_tree), Some(&mut opts))?;
    let prefix = wiki_root
        .strip_prefix(repo_root)
        .unwrap_or(Path::new("wiki"));
    Ok(collect_md_changes(&diff, prefix))
}

/// Detect changed `.md` files under `wiki/` between a past commit and HEAD.
pub fn changed_since_commit(
    repo_root: &Path,
    wiki_root: &Path,
    from_commit: &str,
) -> Result<Vec<ChangedFile>> {
    let repo = Repository::open(repo_root)
        .with_context(|| format!("failed to open repo at {}", repo_root.display()))?;
    let from_oid = git2::Oid::from_str(from_commit)
        .with_context(|| format!("invalid commit hash: {from_commit}"))?;
    let from_tree = repo.find_commit(from_oid)?.tree()?;
    let head_tree = repo
        .head()
        .and_then(|h| h.peel_to_tree())
        .context("no HEAD commit")?;
    let diff = repo.diff_tree_to_tree(Some(&from_tree), Some(&head_tree), None)?;
    let prefix = wiki_root
        .strip_prefix(repo_root)
        .unwrap_or(Path::new("wiki"));
    Ok(collect_md_changes(&diff, prefix))
}

fn collect_md_changes(diff: &git2::Diff, wiki_prefix: &Path) -> Vec<ChangedFile> {
    let mut changes = Vec::new();
    diff.foreach(
        &mut |delta, _| {
            let path = delta.new_file().path().or_else(|| delta.old_file().path());
            if let Some(p) = path
                && p.starts_with(wiki_prefix)
                && p.extension().and_then(|e| e.to_str()) == Some("md")
            {
                changes.push(ChangedFile {
                    path: p.to_path_buf(),
                    status: delta.status(),
                });
            }
            true
        },
        None,
        None,
        None,
    )
    .ok();
    changes
}

/// Collect all changed `.md` files by merging two git diffs:
/// - Working tree vs HEAD (uncommitted changes)
/// - `last_indexed_commit` vs HEAD (commits since last index update)
///
/// Working tree changes overwrite commit-based changes on duplicates.
pub fn collect_changed_files(
    repo_root: &Path,
    wiki_root: &Path,
    last_indexed_commit: Option<&str>,
) -> Result<HashMap<PathBuf, Delta>> {
    let mut changes = HashMap::new();

    // B: last indexed commit vs HEAD (insert first so A wins on duplicates)
    if let Some(from_hash) = last_indexed_commit
        && let Ok(files) = changed_since_commit(repo_root, wiki_root, from_hash)
    {
        for f in files {
            changes.insert(f.path, f.status);
        }
    }

    // A: working tree vs HEAD (overwrites B on duplicates)
    if let Ok(files) = changed_wiki_files(repo_root, wiki_root) {
        for f in files {
            changes.insert(f.path, f.status);
        }
    }

    Ok(changes)
}

// ── Page history ──────────────────────────────────────────────────────────────

/// A single entry from `git log` for a wiki page.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// Full commit SHA-1 hash.
    pub hash: String,
    /// ISO-8601 author date string.
    pub date: String,
    /// Commit subject line.
    pub message: String,
    /// Author name.
    pub author: String,
}

/// Return git commit history for a file path relative to repo root.
/// Uses `git log` (shell) for simplicity and built-in `--follow` support.
pub fn page_history(
    repo_root: &Path,
    rel_path: &Path,
    limit: usize,
    follow: bool,
) -> Result<Vec<HistoryEntry>> {
    let mut cmd = std::process::Command::new("git");
    cmd.current_dir(repo_root)
        .args(["log", "--format=%H%x00%aI%x00%s%x00%an"]);
    if follow {
        cmd.arg("--follow");
    }
    if limit > 0 {
        cmd.args(["-n", &limit.to_string()]);
    }
    cmd.arg("--").arg(rel_path);

    let output = cmd
        .output()
        .context("failed to run git log — is git installed?")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        // Empty history is not an error (new file, no commits yet)
        if stderr.is_empty() {
            return Ok(Vec::new());
        }
        anyhow::bail!("git log failed: {stderr}");
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut entries = Vec::new();
    for line in stdout.lines() {
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.splitn(4, '\0').collect();
        if parts.len() == 4 {
            entries.push(HistoryEntry {
                hash: parts[0].to_string(),
                date: parts[1].to_string(),
                message: parts[2].to_string(),
                author: parts[3].to_string(),
            });
        }
    }
    Ok(entries)
}
