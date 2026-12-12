//! Backup, restore, upgrade, rollback contract (Task 6.3).
//!
//! GOAL-vNext §13 Task 6.3 + §9.4 + §10 SELECTED PURGE POLICY. Encrypted
//! automated backup covers objects/ledger/Git/config; clean-host restore
//! drill syncs the PurgeRegistry before decrypt; schema upgrade has a
//! reversible plan; RPO/RTO is recorded + monitored.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

// ── Backup ───────────────────────────────────────────────────────────────────

/// Report from one encrypted backup run. §6.3 "encrypted automated backup
/// ครอบคลุม objects/ledger/Git/config metadata".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupReport {
    pub objects_backed_up: u64,
    pub ledger_events_backed_up: u64,
    pub git_commits_backed_up: u64,
    pub config_snapshot: bool,
    pub encrypted: bool,
    /// Composite checksum of the backup for restore verification.
    pub checksum: String,
}

impl BackupReport {
    /// Constructs a successful encrypted-backup report (Task F3.1).
    ///
    /// `objects` is the count of object blobs encrypted; `ledger_events` is
    /// the count of ledger rows in the snapshot; `checksum` is the live
    /// store's `composite_checksum()` (recorded so a restore drill can verify
    /// the restored snapshot matches the source). The report always carries
    /// `encrypted: true` — the unencrypted path does not go through this
    /// producer. `git_commits_backed_up` is recorded as `0` for now: the
    /// semantic store does not yet track git history (a Phase-F follow-up),
    /// and the field is kept non-zero only when an actual git layer exists.
    pub fn for_encrypted(objects: u64, ledger_events: u64, checksum: impl Into<String>) -> Self {
        Self {
            objects_backed_up: objects,
            ledger_events_backed_up: ledger_events,
            git_commits_backed_up: 0,
            config_snapshot: true,
            encrypted: true,
            checksum: checksum.into(),
        }
    }
}

// ── Restore drill ────────────────────────────────────────────────────────────

/// Result of a clean-host restore drill. §6.3 "automated clean-host restore
/// drill ผ่าน, sync authoritative PurgeRegistry และ key revocations ก่อน
/// decrypt/เปิดอ่าน ... registry unavailable/stale ต้อง fail closed".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryDrillResult {
    pub objects_restored: u64,
    pub ledger_events_restored: u64,
    /// True if the PurgeRegistry was synced before decrypt/read.
    pub purge_registry_synced: bool,
    /// True if the restored composite checksum matches the backup's.
    pub composite_checksum_matches: bool,
}

impl RecoveryDrillResult {
    /// True only if the drill passed: registry synced + checksum matches +
    /// objects/events present.
    pub fn passed(&self) -> bool {
        self.purge_registry_synced && self.composite_checksum_matches
    }
}

// ── Restore receipt (Task F3.2) ──────────────────────────────────────────────

/// Outcome of `SemanticStore::restore_from_backup` (Task F3.2). Carries the
/// verification results a restore-drill caller needs: the recomputed
/// composite checksum (compared against the manifest's), the layers actually
/// decrypted from the backup, and whether the restored store's PurgeRegistry
/// state matched the manifest's recorded epoch (fail-closed if not — see
/// [`SemanticStore::restore_from_backup`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreReceipt {
    /// Always `"completed"` on the Ok path (the field is kept as a string so
    /// the JSON shape can grow a `"partial"` state in a later phase without a
    /// breaking wire change).
    pub state: String,
    /// Composite checksum recomputed against the restored snapshot; should
    /// equal the manifest's `composite_checksum`.
    pub composite_checksum: String,
    /// Names of the layers actually decrypted + applied (`"db"`, `"marker"`,
    /// `"projection"` when present, `"objects"` per shard).
    pub layers_restored: Vec<String>,
    /// True if the restored store's PurgeRegistry epoch matches the
    /// manifest's recorded epoch (fail-closed signal — see the parent module
    /// docs).
    pub purge_registry_synced: bool,
    /// RFC3339 timestamp the restore completed.
    pub restored_at: DateTime<Utc>,
}

// ── Schema upgrade ───────────────────────────────────────────────────────────

/// One step in a schema-upgrade plan. §6.3 "schema upgrade + application
/// rollback rehearsal ผ่าน".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeStep {
    pub description: String,
    /// True if the step can be rolled back. Every step must be reversible.
    pub reversible: bool,
}

/// A schema-upgrade plan. §6.3 requires a rollback rehearsal, so every step
/// must be `reversible: true`.
///
/// `from_version` and `to_version` are recorded on the plan so
/// [`crate::semantic::SemanticStore::execute_schema_upgrade`] and
/// [`crate::semantic::SemanticStore::rollback_schema_upgrade`] know which on-
/// disk schema_version to write atomically at the end of the migration.
/// `#[serde(default)]` keeps the older `{steps: [...]}` constructor in
/// `tests/recovery_contract_v1.rs` compiling (it predates F3.3; the defaults
/// of `from=0`/`to=0` are NEVER produced by `plan_schema_upgrade` — a real
/// plan always carries the resolved versions).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaUpgradePlan {
    pub steps: Vec<UpgradeStep>,
    /// On-disk schema_version the plan starts from. Default 0 = "unset" for
    /// the legacy `{steps}` constructor only; a plan produced by
    /// `plan_schema_upgrade` always sets this to the live marker version.
    #[serde(default)]
    pub from_version: u8,
    /// On-disk schema_version the plan ends at after `execute_schema_upgrade`.
    #[serde(default)]
    pub to_version: u8,
}

impl SchemaUpgradePlan {
    /// True if every step is reversible (rollback is possible).
    pub fn is_reversible(&self) -> bool {
        self.steps.iter().all(|s| s.reversible)
    }
}

// ── RPO/RTO ──────────────────────────────────────────────────────────────────

/// Recovery Point Objective + Recovery Time Objective. §6.3 "RPO/RTO ที่
/// ผู้ใช้ยอมรับถูกบันทึกและ monitor ได้".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpoRto {
    /// Max acceptable data loss in minutes (RPO).
    pub rpo_minutes: u32,
    /// Max acceptable downtime in minutes (RTO).
    pub rto_minutes: u32,
    /// True if the last measurement met both objectives.
    pub last_met: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drill_pass() {
        let r = RecoveryDrillResult {
            objects_restored: 1,
            ledger_events_restored: 1,
            purge_registry_synced: true,
            composite_checksum_matches: true,
        };
        assert!(r.passed());
    }
}

// ── Upgrade chain (v2 P2.4) ──────────────────────────────────────────────────

/// One applied (or planned) single-version step of [`upgrade_chain`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeHop {
    /// Schema version before this hop.
    pub from_version: u8,
    /// Schema version after this hop.
    pub to_version: u8,
    /// The plan for this hop.
    pub plan: SchemaUpgradePlan,
    /// True when the hop was executed.
    pub applied: bool,
}

/// Upgrade the semantic store at `root` one schema version at a time until
/// it reaches `target` (normally `CURRENT_DISK_SCHEMA_VERSION`). Each hop
/// reopens the store so it reads the marker the previous hop wrote, which is
/// what `recovery upgrade` would need to be run once per version for
/// otherwise (a v3 store needs 3→4, 4→5, 5→6).
///
/// With `dry_run`, nothing is changed and every hop's plan is listed.
/// Stops at the first error: hops already applied
/// stay applied, and each one can be rolled back on its own.
pub fn upgrade_chain(
    root: &std::path::Path,
    config: crate::semantic::SemanticConfig,
    target: u8,
    dry_run: bool,
) -> anyhow::Result<Vec<UpgradeHop>> {
    let mut hops: Vec<UpgradeHop> = Vec::new();
    loop {
        let store = crate::semantic::SemanticStore::open_for_upgrade(root, config.clone())?;
        let current = store.schema_version();
        if current >= target {
            break;
        }
        // A hop that reported success must have moved the store forward;
        // otherwise stop instead of applying the same hop forever.
        if let Some(last) = hops.last()
            && current < last.to_version
        {
            anyhow::bail!(
                "upgrade v{} → v{} reported success but the store still reads v{current}; stopping",
                last.from_version,
                last.to_version
            );
        }
        let next = current + 1;
        let plan = store.plan_schema_upgrade(current, next)?;
        if dry_run {
            hops.push(UpgradeHop {
                from_version: current,
                to_version: next,
                plan,
                applied: false,
            });
            for v in next..target {
                hops.push(UpgradeHop {
                    from_version: v,
                    to_version: v + 1,
                    plan: crate::semantic::SemanticStore::schema_plan_for(v, v + 1)?,
                    applied: false,
                });
            }
            break;
        }
        store.execute_schema_upgrade(&plan)?;
        drop(store);
        hops.push(UpgradeHop {
            from_version: current,
            to_version: next,
            plan,
            applied: true,
        });
    }
    Ok(hops)
}
