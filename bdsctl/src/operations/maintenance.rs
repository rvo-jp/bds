//! Offline backups and updates share one stop/copy/start workflow.
use super::{
    lifecycle::{active, ensure_clean_backup_source, notice, start, stop},
    restore::rollback,
    state::{TRANSACTION, TransactionKind, TransactionPhase, new_transaction},
};
use crate::state::Record;
use crate::{
    config::{Config, identifier},
    releases, snapshots, util,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

pub(crate) const PENDING_RELEASE: Record<releases::Release> =
    Record::new("pending-release.json", 0o644);
pub(crate) const REJECTED_RELEASE: Record<releases::Release> =
    Record::new("rejected-release.json", 0o644);
pub(crate) const SUCCESS: Record<MaintenanceSuccess> =
    Record::new("maintenance-success.json", 0o644);
#[derive(Serialize, Deserialize)]
pub(crate) struct MaintenanceSuccess {
    at: String,
    snapshot: String,
    reason: snapshots::Reason,
}

#[derive(Debug)]
pub enum UpdateOutcome {
    Current,
    Rejected(String),
    Available(String),
    Deferred(String),
    Applied { snapshot: String },
    Maintenance,
}
impl std::fmt::Display for UpdateOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Current => write!(f, "更新はありません。"),
            Self::Rejected(id) => write!(
                f,
                "失敗済みの版{id}は適用しません。再試行はretry-updateを使用してください。"
            ),
            Self::Available(id) => write!(f, "新版{id}があります。取得・適用はしていません。"),
            Self::Deferred(id) => {
                write!(f, "新版{id}を取得しました。停止中のため適用を保留します。")
            }
            Self::Applied { snapshot } => write!(f, "更新が完了しました。バックアップ: {snapshot}"),
            Self::Maintenance => write!(f, "保守中のため更新をスキップします。"),
        }
    }
}
#[derive(Clone, Copy)]
pub(crate) enum UpdateRequest {
    Check,
    Apply,
    Retry,
    Scheduled,
}

pub(crate) fn check(c: &Config) -> Result<UpdateOutcome> {
    update_with(c, UpdateRequest::Check, releases::latest)
}
pub(crate) fn update(c: &Config, retry: bool) -> Result<UpdateOutcome> {
    update_with(
        c,
        if retry {
            UpdateRequest::Retry
        } else {
            UpdateRequest::Apply
        },
        releases::latest,
    )
}
pub(crate) fn auto_update(c: &Config) -> Result<UpdateOutcome> {
    auto_update_with(c, releases::latest)
}
/// Isolated acceptance tests provide a cached source through this same workflow.
pub fn auto_update_with(
    c: &Config,
    latest: impl FnOnce() -> Result<(String, String)>,
) -> Result<UpdateOutcome> {
    update_with(c, UpdateRequest::Scheduled, latest)
}
fn update_with(
    c: &Config,
    request: UpdateRequest,
    latest: impl FnOnce() -> Result<(String, String)>,
) -> Result<UpdateOutcome> {
    let scheduled = matches!(request, UpdateRequest::Scheduled);
    let _lock = crate::state::lock(
        c,
        if scheduled {
            c.maintenance.lock_wait_seconds
        } else {
            0
        },
    )?;
    if scheduled && crate::admin::in_maintenance(c) {
        return Ok(UpdateOutcome::Maintenance);
    }
    maintenance_preflight(c)?;
    let (id, url) = latest()?;
    // Read even when no update is available: malformed state is never silently discarded.
    let rejected = REJECTED_RELEASE.optional(c)?;
    if !releases::newer(&id, &releases::current(c)?)? {
        return Ok(UpdateOutcome::Current);
    }
    if rejected.is_some_and(|r| r.id == id) && !matches!(request, UpdateRequest::Retry) {
        return Ok(UpdateOutcome::Rejected(id));
    }
    if matches!(request, UpdateRequest::Check) {
        return Ok(UpdateOutcome::Available(id));
    }
    releases::cleanup_downloads(c)?;
    let candidate = releases::download(c, &id, &url)?;
    PENDING_RELEASE.save(c, &candidate)?;
    if matches!(request, UpdateRequest::Retry) {
        REJECTED_RELEASE.remove(c)?;
    }
    // Explicit and scheduled updates both preserve a manually stopped server.
    if util::prop(&c.server.unit, "ActiveState")? != "active" {
        return Ok(UpdateOutcome::Deferred(id));
    }
    maintenance_locked(c, Some(candidate), snapshots::Reason::Update)
        .map(|s| UpdateOutcome::Applied { snapshot: s.id })
}
fn maintenance_preflight(c: &Config) -> Result<()> {
    crate::admin::ensure_available(c)?;
    super::state::ensure_ready(c)
}
pub(crate) fn backup(c: &Config) -> Result<snapshots::Snapshot> {
    let _lock = crate::state::lock(c, 0)?;
    maintenance_preflight(c)?;
    maintenance_locked(c, None, snapshots::Reason::Manual)
}

fn maintenance_locked(
    c: &Config,
    candidate: Option<releases::Release>,
    reason: snapshots::Reason,
) -> Result<snapshots::Snapshot> {
    let was_active = active(c)?;
    if !was_active {
        ensure_clean_backup_source(c)?;
    }
    capacity_preflight(c, candidate.as_ref())?;
    notice(
        c,
        if candidate.is_some() {
            "更新・バックアップ"
        } else {
            "バックアップ"
        },
    )?;
    let mut tx = new_transaction(c, TransactionKind::Maintenance, was_active)?;
    let mut candidate_failed_startup = false;
    let result = (|| {
        if was_active {
            stop(c)?;
        }
        reserve_maintenance(c, candidate.as_ref(), util::tree_bytes(&c.data())?)?;
        let snapshot = snapshots::capture_reason(c, &tx.old_release, reason)?;
        tx.snapshot = Some(snapshot.id.clone());
        tx.phase = TransactionPhase::Copied;
        TRANSACTION.save(c, &tx)?;
        if was_active {
            if let Some(ref release) = candidate {
                identifier(&release.id)?;
                ensure!(
                    c.paths
                        .releases
                        .join(&release.id)
                        .join("release.json")
                        .is_file(),
                    "更新候補がありません"
                );
                releases::prepare(c, &release.id)?;
                tx.phase = TransactionPhase::Applying;
                TRANSACTION.save(c, &tx)?;
                releases::activate(c, &release.id)?;
            }
            if let Err(error) = start(c) {
                candidate_failed_startup =
                    candidate.is_some() && crate::startup::rejects_candidate(&error);
                return Err(error);
            }
            if candidate.is_some() {
                PENDING_RELEASE.remove(c)?;
            }
        }
        TRANSACTION.remove(c)?;
        Ok(snapshot)
    })();
    match result {
        Ok(s) => {
            SUCCESS.save(
                c,
                &MaintenanceSuccess {
                    at: crate::admin::jst(util::now()),
                    snapshot: s.id.clone(),
                    reason: s.reason,
                },
            )?;
            if let Err(error) = snapshots::prune(c).and_then(|_| releases::prune(c, &[])) {
                eprintln!("世代整理に失敗しました: {error:#}");
                let _ = util::webhook(
                    &c.paths.webhook_file,
                    "バックアップ・起動は完了しましたが、古い世代の整理に失敗しました。",
                );
            }
            let _ = util::webhook(
                &c.paths.webhook_file,
                &if let Some(release) = candidate.filter(|_| was_active) {
                    format!(
                        "Minecraftの更新が完了しました: {} → {}。バックアップ: {}",
                        s.release, release.id, s.id
                    )
                } else {
                    format!("バックアップが完了しました: {}", s.id)
                },
            );
            Ok(s)
        }
        Err(error) => {
            let failure = if tx.phase == TransactionPhase::Applying {
                if let Some(ref rejected) = candidate.filter(|_| candidate_failed_startup) {
                    let _ = REJECTED_RELEASE.save(c, rejected);
                }
                if candidate_failed_startup {
                    let _ = PENDING_RELEASE.remove(c);
                }
                rollback(c, &tx)
            } else {
                tx.phase = TransactionPhase::Copied;
                TRANSACTION.save(c, &tx)?;
                let r = if was_active { start(c) } else { Ok(()) };
                if r.is_ok() {
                    TRANSACTION.remove(c)?;
                }
                r
            };
            let _ = util::webhook(
                &c.paths.webhook_file,
                if failure.is_ok() {
                    "バックアップまたは更新に失敗しました。元の構成は復帰しました。"
                } else {
                    "バックアップまたは更新に失敗し、サーバーの復帰も確認できません。診断記録を確認してください。"
                },
            );
            Err(error)
        }
    }
}

pub fn capacity_preflight(c: &Config, candidate: Option<&releases::Release>) -> Result<()> {
    if let Some(r) = candidate {
        identifier(&r.id)?;
        let saved: releases::Release =
            util::read_json(&c.paths.releases.join(&r.id).join("release.json"))?;
        ensure!(
            saved.id == r.id
                && c.paths
                    .releases
                    .join(&r.id)
                    .join("bedrock_server")
                    .is_file(),
            "更新候補が不完全です"
        );
    }
    reserve_maintenance(c, candidate, util::estimate_tree_bytes(&c.data())?)
}

fn reserve_maintenance(
    c: &Config,
    candidate: Option<&releases::Release>,
    bytes: u64,
) -> Result<()> {
    let current = releases::current(c)?;
    let mut versions = vec![current.as_str()];
    if let Some(release) = candidate {
        versions.push(&release.id);
    }
    let copies = releases::execution_copies_bytes(c, &versions)?;
    util::reserve(
        c,
        bytes
            .checked_mul(if candidate.is_some() { 2 } else { 1 })
            .and_then(|n| n.checked_add(copies))
            .context("必要容量が大きすぎます")?,
    )
}

pub fn daily(c: &Config) -> Result<Option<snapshots::Snapshot>> {
    let _lock = crate::state::lock(c, c.maintenance.lock_wait_seconds)?;
    if crate::admin::in_maintenance(c) {
        println!("保守中のため日次バックアップをスキップします");
        return Ok(None);
    }
    maintenance_preflight(c)?;
    maintenance_locked(c, None, snapshots::Reason::Daily).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};
    #[test]
    fn queries_and_current_updates_do_not_download_stop_or_create_records() {
        let root = std::env::temp_dir().join(format!("bds-update-{}", util::nonce().unwrap()));
        let _cleanup = util::CleanupDir(root.clone());
        let mut c = Config::default();
        c.paths.store = root.join("store");
        c.paths.releases = root.join("releases");
        fs::create_dir_all(c.state()).unwrap();
        fs::create_dir_all(c.paths.releases.join("1.2.3.4")).unwrap();
        symlink("1.2.3.4", c.current()).unwrap();
        let run = |request, id: &str| {
            update_with(&c, request, || {
                Ok((id.into(), "not a downloadable URL".into()))
            })
        };
        assert!(matches!(
            run(UpdateRequest::Check, "1.2.3.5").unwrap(),
            UpdateOutcome::Available(_)
        ));
        for request in [
            UpdateRequest::Apply,
            UpdateRequest::Scheduled,
            UpdateRequest::Retry,
        ] {
            assert!(matches!(
                run(request, "1.2.3.4").unwrap(),
                UpdateOutcome::Current
            ));
        }
        assert!(!PENDING_RELEASE.exists(&c));
        assert!(!TRANSACTION.exists(&c));
        REJECTED_RELEASE
            .save(
                &c,
                &releases::Release {
                    id: "1.2.3.5".into(),
                    url: "fixture".into(),
                    sha256: "fixture".into(),
                },
            )
            .unwrap();
        assert!(matches!(
            run(UpdateRequest::Apply, "1.2.3.5").unwrap(),
            UpdateOutcome::Rejected(_)
        ));
        assert!(matches!(
            run(UpdateRequest::Check, "1.2.3.5").unwrap(),
            UpdateOutcome::Rejected(_)
        ));
        fs::write(REJECTED_RELEASE.path(&c), "broken-json").unwrap();
        assert!(run(UpdateRequest::Apply, "1.2.3.5").is_err());
        assert!(run(UpdateRequest::Retry, "1.2.3.5").is_err());
    }
    #[test]
    fn backup_preflight_does_not_depend_on_download_cleanup() {
        let root =
            std::env::temp_dir().join(format!("bds-staging-preflight-{}", util::nonce().unwrap()));
        let _cleanup = util::CleanupDir(root.clone());
        let mut c = Config::default();
        c.paths.store = root.join("store");
        c.paths.releases = root.join("releases");
        fs::create_dir_all(&c.paths.releases).unwrap();
        let outside = root.join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(
            &outside,
            c.paths
                .releases
                .join(".release-0123456789abcdef0123456789abcdef"),
        )
        .unwrap();
        assert!(releases::cleanup_downloads(&c).is_err());
        maintenance_preflight(&c).unwrap();
    }
}
