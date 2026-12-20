//! First placement of a new world or imported data, through one durable checkpoint.
use super::{
    lifecycle::ensure_stopped,
    restore::chown_data,
    state::{TRANSACTION, no_pending_reboot},
};
use crate::state::Record;
use crate::{
    config::{Config, identifier},
    releases, util,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::fs;

#[derive(Serialize, Deserialize)]
pub(crate) struct InitialPlacement {
    release: String,
    stage: String,
}

pub(crate) const PLACEMENT: Record<InitialPlacement> = Record::new("import.json", 0o600);

pub(super) fn ensure_placement_complete(c: &Config) -> Result<()> {
    ensure!(
        !PLACEMENT.exists(c),
        "初期化またはデータの取り込みが中断しています。停止状態でrecoverを実行してください"
    );
    Ok(())
}

pub(crate) fn finish_placement(c: &Config) -> Result<()> {
    let tx: InitialPlacement = PLACEMENT.load(c)?;
    identifier(&tx.release)?;
    identifier(&tx.stage)?;
    ensure!(tx.stage.starts_with(".import-"), "初回配置の記録が不正です");
    let stage = c.paths.store.join(&tx.stage);
    match fs::symlink_metadata(c.current()) {
        Ok(_) => ensure!(
            releases::current(c)? == tx.release,
            "初回配置の記録と現在のBDS版が異なります"
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    ensure!(
        !(stage.exists() && c.data().exists()),
        "取り込み元と配置先が両方存在します。管理者が確認してください"
    );
    if !c.data().exists() {
        util::files(&stage)?;
        fs::rename(&stage, c.data())?;
        fs::File::open(&c.paths.store)?.sync_all()?;
    }
    releases::prepare(c, &tx.release)?;
    chown_data(c)?;
    releases::activate(c, &tx.release)?;
    PLACEMENT.remove(c)?;
    Ok(())
}

pub fn init(c: &Config) -> Result<()> {
    init_with(c, releases::latest)
}

/// Acceptance tests supply cached versions without changing the production workflow.
pub fn init_with(c: &Config, latest: impl FnOnce() -> Result<(String, String)>) -> Result<()> {
    let _lock = crate::state::lock(c, 0)?;
    no_pending_reboot(c)?;
    ensure_stopped(c)?;
    ensure!(!TRANSACTION.exists(c), "中断した操作を先に復旧してください");
    if PLACEMENT.exists(c) {
        return finish_placement(c);
    }
    ensure_empty_destination(c)?;
    let (id, url) = latest()?;
    releases::download(c, &id, &url)?;
    let stage = c.paths.store.join(format!(".import-{}", util::nonce()?));
    fs::create_dir(&stage)?;
    publish_initial_data(c, id, util::CleanupDir(stage))
}

pub(crate) fn ensure_empty_destination(c: &Config) -> Result<()> {
    for path in [c.current(), c.data()] {
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
            Ok(_) => bail!(
                "既存データがあります。配置先を上書きしません: {}",
                path.display()
            ),
        }
    }
    Ok(())
}

/// Sync data and its parent before publishing the resumable checkpoint.
/// Preserve staging before the checkpoint write: a failed fsync may still expose it.
pub(crate) fn publish_initial_data(
    c: &Config,
    release: String,
    stage: util::CleanupDir,
) -> Result<()> {
    util::sync_tree(&stage.0)?;
    let tx = InitialPlacement {
        release,
        stage: stage
            .0
            .file_name()
            .context("取り込み先が不正です")?
            .to_str()
            .context("パスが不正です")?
            .into(),
    };
    fs::File::open(&c.paths.store)?.sync_all()?;
    stage.persist();
    PLACEMENT.save(c, &tx)?;
    finish_placement(c)
}
