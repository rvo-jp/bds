//! One-shot native installation and upgrade. No development tools on the server.
use crate::{
    admin,
    bundle::Bundle,
    config::Config,
    signals::Signals,
    state::{ProcessOwner, Record},
    systemd::{self, Observe, StopTarget},
    util,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone)]
struct Layout {
    root: PathBuf,
}
impl Layout {
    fn system() -> Self {
        Self {
            root: PathBuf::from("/"),
        }
    }
    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }
    fn binary(&self) -> PathBuf {
        self.path("usr/local/bin/bdsctl")
    }
    fn config(&self) -> PathBuf {
        self.path("etc/bds/config.toml")
    }
}

trait Machine: Observe {
    fn output(&self, program: &str, args: &[&str]) -> Result<String>;
    fn prepare(&self, config: &Config) -> Result<()>;
    fn checkpoint(&self) -> Result<()>;
    fn units(
        &self,
        bundle: &Bundle,
        config: &Config,
        layout: &Layout,
    ) -> Result<BTreeMap<String, String>>;
    fn begin(&self, config: &Config, id: &str, was_active: bool) -> Result<()>;
    fn end(&self, config: &Config, id: &str) -> Result<()>;
    fn restored(&self, config: &Config, was_active: bool) -> Result<()>;
    fn status(&self, config: &Config) -> Result<()>;
}
struct Native {
    signals: RefCell<Signals>,
}
impl Native {
    fn new() -> Result<Self> {
        let path = std::env::var_os("PATH").context("PATHがありません")?;
        for program in [
            "systemctl",
            "rsync",
            "zstd",
            "id",
            "getent",
            "useradd",
            "groupadd",
            "usermod",
            "chown",
            "pkcheck",
        ] {
            ensure!(
                std::env::split_paths(&path).any(|directory| {
                    fs::metadata(directory.join(program))
                        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                }),
                "{program}が必要です"
            );
        }
        Ok(Self {
            signals: RefCell::new(Signals::installation()?),
        })
    }
}
impl Observe for Native {
    fn property(&self, unit: &str, key: &str) -> Result<String> {
        systemd::Native::with_signals(&self.signals.borrow()).property(unit, key)
    }
    fn cgroup_empty(&self, group: &str) -> Result<bool> {
        systemd::Native::default().cgroup_empty(group)
    }
}
impl Machine for Native {
    fn output(&self, program: &str, args: &[&str]) -> Result<String> {
        let mut command = Command::new(program);
        command.args(args);
        self.signals.borrow().configure_child(&mut command);
        let result = command.output()?;
        let stdout = String::from_utf8(result.stdout)?;
        ensure!(
            result.status.success(),
            "{program}が失敗しました: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(stdout.trim().into())
    }
    fn prepare(&self, config: &Config) -> Result<()> {
        crate::setup::directories(config)
    }
    fn checkpoint(&self) -> Result<()> {
        ensure!(
            !self.signals.borrow_mut().receive()?,
            "設置は停止要求により中断しました"
        );
        Ok(())
    }
    fn units(
        &self,
        bundle: &Bundle,
        _: &Config,
        layout: &Layout,
    ) -> Result<BTreeMap<String, String>> {
        let temporary = std::env::temp_dir().join(format!("bdsctl-units-{}", util::nonce()?));
        fs::create_dir(&temporary)?;
        let _cleanup = util::CleanupDir(temporary.clone());
        self.output(
            bundle
                .root
                .join("bdsctl")
                .to_str()
                .context("本体パスが不正です")?,
            &[
                "--config",
                layout.config().to_str().context("設定パスが不正です")?,
                "generate-units",
                temporary.to_str().context("出力先が不正です")?,
                layout.binary().to_str().context("設置先が不正です")?,
            ],
        )?;
        let mut units = BTreeMap::new();
        for entry in fs::read_dir(&temporary)? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("定義名が不正です"))?;
            ensure!(
                entry.file_type()?.is_file()
                    && [".service", ".timer", ".rules"]
                        .iter()
                        .any(|s| name.ends_with(s)),
                "生成された定義が不正です"
            );
            units.insert(name, fs::read_to_string(entry.path())?);
        }
        ensure!(!units.is_empty(), "サービス定義がありません");
        Ok(units)
    }
    fn begin(&self, config: &Config, id: &str, was_active: bool) -> Result<()> {
        admin::begin_deployment(config, id, was_active)
    }
    fn end(&self, config: &Config, id: &str) -> Result<()> {
        admin::end_deployment(config, id)
    }
    fn restored(&self, config: &Config, was_active: bool) -> Result<()> {
        if was_active {
            ensure!(
                crate::supervisor::running(config),
                "Minecraftの復帰を確認できません"
            );
            Ok(())
        } else {
            systemd::ensure_stopped(self, &config.server.unit, StopTarget::Bds)
        }
    }
    fn status(&self, config: &Config) -> Result<()> {
        admin::status(config)
    }
}

fn service_names(config: &Config) -> Vec<String> {
    std::iter::once(config.server.unit.clone())
        .chain(crate::setup::job_units())
        .chain(crate::setup::background_units())
        .collect()
}

/// File replacements and rollback share one plan, computed before the first write.
struct Plan {
    files: BTreeMap<PathBuf, (Vec<u8>, u32)>,
}
impl Plan {
    fn new(
        bundle: &Bundle,
        config: &Config,
        layout: &Layout,
        machine: &impl Machine,
    ) -> Result<Self> {
        config.validate()?;
        let mut files = BTreeMap::new();
        files.insert(
            layout.binary(),
            (fs::read(bundle.root.join("bdsctl"))?, 0o755),
        );
        files.insert(
            layout.path("usr/local/share/bdsctl/BUILD.json"),
            (fs::read(bundle.root.join("BUILD.json"))?, 0o644),
        );
        for (name, contents) in machine.units(bundle, config, layout)? {
            let target = if name.ends_with(".rules") {
                layout.path("etc/polkit-1/rules.d").join(name)
            } else {
                layout.path("etc/systemd/system").join(name)
            };
            files.insert(target, (contents.into_bytes(), 0o644));
        }
        for target in files.keys() {
            match fs::symlink_metadata(target) {
                Ok(metadata) => ensure!(
                    metadata.is_file() && !metadata.file_type().is_symlink(),
                    "設置先が通常ファイルではありません: {}",
                    target.display()
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(Self { files })
    }
    fn verify_installed(&self) -> Result<()> {
        for (path, (bytes, mode)) in &self.files {
            let metadata = fs::symlink_metadata(path)?;
            ensure!(
                metadata.is_file()
                    && !metadata.file_type().is_symlink()
                    && metadata.permissions().mode() & 0o7777 == *mode
                    && fs::read(path)? == *bytes,
                "設置済みファイルが配布物と一致しません: {}",
                path.display()
            );
        }
        Ok(())
    }
    fn install(&self, config: &Config, machine: &impl Machine) -> Result<()> {
        machine.checkpoint()?;
        machine.prepare(config)?;
        let mut previous = BTreeMap::new();
        for path in self.files.keys() {
            let old = match fs::metadata(path) {
                Ok(metadata) => Some((fs::read(path)?, metadata.permissions().mode() & 0o7777)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
            previous.insert(path.clone(), old);
            machine.checkpoint()?;
        }
        let result = (|| {
            for (path, (bytes, mode)) in &self.files {
                machine.checkpoint()?;
                util::atomic(path, bytes, *mode)?;
            }
            machine.checkpoint()?;
            machine.output("systemctl", &["daemon-reload"])?;
            machine.checkpoint()?;
            Ok(())
        })();
        if let Err(error) = result {
            let restored = (|| -> Result<()> {
                for (path, old) in previous {
                    if let Some((bytes, mode)) = old {
                        util::atomic(&path, &bytes, mode)?;
                    } else if path.exists() {
                        fs::remove_file(&path)?;
                        fs::File::open(path.parent().unwrap())?.sync_all()?;
                    }
                }
                machine.output("systemctl", &["daemon-reload"])?;
                Ok(())
            })();
            restored.context(format!("設置失敗後の復旧にも失敗しました: {error:#}"))?;
            return Err(error);
        }
        Ok(())
    }
}
pub fn check(path: &Path, commit: &str) -> Result<Bundle> {
    ensure!(
        cfg!(all(target_os = "linux", target_arch = "x86_64")),
        "設置はx86_64 Linux専用です"
    );
    let bundle = Bundle::verify(path, commit)?;
    let output = Command::new(bundle.root.join("bdsctl"))
        .arg("--version")
        .output()?;
    ensure!(
        output.status.success() && String::from_utf8(output.stdout)?.trim() == bundle.info.version,
        "本体と指定コミットが一致しません"
    );
    Ok(bundle)
}
pub fn install(path: &Path, commit: &str) -> Result<()> {
    util::root()?;
    let bundle = check(path, commit)?;
    let layout = Layout::system();
    let config = Config::load(&layout.config())?;
    let machine = Native::new()?;
    let _lock = util::Lock::acquire(Path::new("/run/bdsctl-deploy.lock"), 0)?;
    ensure!(
        !DEPLOYMENT.exists(&config),
        "中断した配布はresume-bundleで再開してください"
    );
    let plan = Plan::new(&bundle, &config, &layout, &machine)?;
    for unit in service_names(&config) {
        systemd::ensure_stopped(&machine, &unit, StopTarget::Installation)?;
    }
    plan.install(&config, &machine)?;
    println!("設置完了。サービスの起動・有効化は行っていません。");
    Ok(())
}

crate::model::text_enum! {
    pub(crate) enum DeploymentPhase {
        EnteringMaintenance => "entering-maintenance",
        Installing => "installing",
        ResumingServices => "resuming-services",
        ResumingMinecraft => "resuming-minecraft",
    }
}
#[derive(Serialize, Deserialize)]
struct Deployment {
    commit: String,
    bundle: PathBuf,
    previous: String,
    services: BTreeMap<String, String>,
    phase: DeploymentPhase,
    #[serde(default)]
    id: String,
    #[serde(default)]
    was_active: Option<bool>,
    #[serde(default)]
    settings: String,
    #[serde(default)]
    binary_sha256: String,
    #[serde(default)]
    process: Option<ProcessOwner>,
}
const DEPLOYMENT: Record<Deployment> = Record::new("deployment.txt", 0o600);

pub(crate) struct DeploymentStatus {
    commit: String,
    previous: String,
    phase: DeploymentPhase,
    owner_alive: bool,
}
impl std::fmt::Display for DeploymentStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} → {} / {} / 実行者{}。中断後の再開はxtask resume",
            self.previous,
            self.commit,
            self.phase,
            if self.owner_alive {
                "稼働中"
            } else {
                "終了済み"
            }
        )
    }
}
pub(crate) fn status(c: &Config) -> Result<Option<DeploymentStatus>> {
    Ok(DEPLOYMENT.optional(c)?.map(|record| DeploymentStatus {
        commit: record.commit,
        previous: record.previous,
        phase: record.phase,
        owner_alive: record.process.is_some_and(|p| p.is_alive()),
    }))
}

pub fn upgrade(path: &Path, commit: &str) -> Result<()> {
    util::root()?;
    let bundle = check(path, commit)?;
    let layout = Layout::system();
    let config = Config::load(&layout.config())?;
    let machine = Native::new()?;
    let _lock = util::Lock::acquire(Path::new("/run/bdsctl-deploy.lock"), 0)?;
    admin::ensure_available(&config)?;
    crate::network::preflight(&config)?;
    crate::operations::ensure_no_interruption(&config)?;
    let current = crate::releases::current(&config)?;
    util::reserve(
        &config,
        crate::releases::execution_copies_bytes(&config, &[&current])?,
    )?;
    upgrade_with(&bundle, &config, &layout, &machine)
}
pub fn resume(path: &Path, commit: &str) -> Result<()> {
    util::root()?;
    let bundle = check(path, commit)?;
    let layout = Layout::system();
    let config = Config::load(&layout.config())?;
    let machine = Native::new()?;
    let _lock = util::Lock::acquire(Path::new("/run/bdsctl-deploy.lock"), 0)?;
    resume_with(&bundle, &config, &layout, &machine)
}
fn upgrade_with(
    bundle: &Bundle,
    config: &Config,
    layout: &Layout,
    machine: &impl Machine,
) -> Result<()> {
    ensure!(
        layout.binary().is_file() && layout.path("usr/local/share/bdsctl/BUILD.json").is_file(),
        "通常更新には設置済みのbdsctlが必要です"
    );
    ensure!(
        !DEPLOYMENT.exists(config),
        "前回の配布記録があります。xtask resumeで再開してください"
    );
    let plan = Plan::new(bundle, config, layout, machine)?;
    for unit in crate::setup::job_units() {
        systemd::ensure_stopped(machine, &unit, StopTarget::Installation)?;
    }
    let mut services = BTreeMap::new();
    for unit in crate::setup::background_units() {
        let state = stable_state(machine, &unit)?;
        services.insert(unit, state);
    }
    let was_active = stable_state(machine, &config.server.unit)? == "active";
    let previous = machine.output(
        layout.binary().to_str().context("本体パスが不正です")?,
        &["--version"],
    )?;
    let mut record = Deployment {
        commit: bundle.info.commit.clone(),
        bundle: bundle.root.clone(),
        previous,
        services,
        phase: DeploymentPhase::EnteringMaintenance,
        id: util::nonce()?,
        was_active: Some(was_active),
        settings: toml::to_string(config)?,
        binary_sha256: bundle.info.binary_sha256.clone(),
        process: Some(ProcessOwner::current()),
    };
    DEPLOYMENT.save(config, &record)?;
    continue_deployment(config, &plan, machine, &mut record)
}
fn resume_with(
    bundle: &Bundle,
    config: &Config,
    layout: &Layout,
    machine: &impl Machine,
) -> Result<()> {
    let mut record = DEPLOYMENT
        .load(config)
        .context("再開する配布記録がありません")?;
    ensure!(
        !record.process.as_ref().is_some_and(ProcessOwner::is_alive),
        "前の設置処理がまだ動いています"
    );
    ensure!(
        !record.id.is_empty() && record.was_active.is_some() && !record.settings.is_empty(),
        "この配布記録は再開に必要な情報を持ちません。管理者が状態を確認してください"
    );
    ensure!(
        record.commit == bundle.info.commit && record.binary_sha256 == bundle.info.binary_sha256,
        "中断した配布物と再開用の配布物が一致しません"
    );
    ensure!(
        record.settings == toml::to_string(config)?,
        "配布中に設定が変わっています。元の設定を確認してください"
    );
    let expected: std::collections::BTreeSet<_> = crate::setup::background_units().collect();
    ensure!(
        record.services.keys().eq(expected.iter())
            && record
                .services
                .values()
                .all(|s| matches!(s.as_str(), "active" | "inactive" | "failed")),
        "配布前の稼働状態が不正です"
    );
    let plan = Plan::new(bundle, config, layout, machine)?;
    record.process = Some(ProcessOwner::current());
    record.bundle = bundle.root.clone();
    DEPLOYMENT.save(config, &record)?;
    continue_deployment(config, &plan, machine, &mut record)
}
fn stable_state(machine: &impl Machine, unit: &str) -> Result<String> {
    let state = machine.property(unit, "ActiveState")?;
    ensure!(
        matches!(state.as_str(), "active" | "inactive" | "failed"),
        "{unit}は起動・停止の途中です"
    );
    Ok(state)
}
fn continue_deployment(
    config: &Config,
    plan: &Plan,
    machine: &impl Machine,
    record: &mut Deployment,
) -> Result<()> {
    let was_active = record
        .was_active
        .context("配布前のMinecraftの稼働状態がありません")?;
    machine.checkpoint()?;
    if record.phase == DeploymentPhase::EnteringMaintenance {
        machine.begin(config, &record.id, was_active)?;
        record.phase = DeploymentPhase::Installing;
        DEPLOYMENT.save(config, record)?;
    }
    if record.phase == DeploymentPhase::Installing {
        let _operation = crate::state::lock(config, 0)?;
        ensure!(
            admin::deployment_guard(config, &record.id, was_active)?
                == admin::MaintenancePhase::Ready,
            "配布の正常停止が完了していません"
        );
        let background: Vec<_> = crate::setup::background_units().collect();
        let stop: Vec<_> = std::iter::once("stop")
            .chain(background.iter().map(String::as_str))
            .collect();
        machine.output("systemctl", &stop)?;

        systemd::ensure_stopped(machine, &config.server.unit, StopTarget::Bds)?;
        for unit in service_names(config) {
            systemd::ensure_stopped(machine, &unit, StopTarget::Installation)?;
        }
        plan.install(config, machine)?;
        record.phase = DeploymentPhase::ResumingServices;
        DEPLOYMENT.save(config, record)?;
    }
    plan.verify_installed()?;
    if record.phase == DeploymentPhase::ResumingServices {
        ensure!(
            admin::deployment_guard(config, &record.id, was_active)?
                == admin::MaintenancePhase::Ready,
            "配布の正常停止が完了していません"
        );
        systemd::ensure_stopped(machine, &config.server.unit, StopTarget::Bds)?;
        restore_background(machine, &record.services)?;
        record.phase = DeploymentPhase::ResumingMinecraft;
        DEPLOYMENT.save(config, record)?;
    }
    machine.checkpoint()?;
    // The durable deployment record also owns restoration after the start guard was removed.
    if !admin::in_maintenance(config)
        && (stable_state(machine, &config.server.unit)? == "active") != was_active
    {
        machine.begin(config, &record.id, was_active)?;
    }
    if admin::in_maintenance(config) {
        if admin::deployment_guard(config, &record.id, was_active)?
            == admin::MaintenancePhase::Stopping
        {
            machine.begin(config, &record.id, was_active)?;
        }
        restore_background(machine, &record.services)?;
        machine.end(config, &record.id)?;
    } else {
        restore_background(machine, &record.services)?;
    }
    machine.restored(config, was_active)?;
    for (unit, state) in &record.services {
        ensure!(
            (stable_state(machine, unit)? == "active") == (state == "active"),
            "{unit}の復帰状態が一致しません"
        );
    }
    DEPLOYMENT.remove(config)?;
    if let Err(error) = machine.status(config) {
        eprintln!("設置は完了しましたが状態表示に失敗しました: {error:#}");
    }
    println!(
        "更新完了。元の稼働状態と有効化設定を維持しました。Minecraftから接続を確認してください。"
    );
    Ok(())
}

fn restore_background(machine: &impl Machine, services: &BTreeMap<String, String>) -> Result<()> {
    for (unit, expected) in services {
        machine.checkpoint()?;
        let active = stable_state(machine, unit)? == "active";
        if active != (expected == "active") {
            machine.output(
                "systemctl",
                &[
                    if expected == "active" {
                        "start"
                    } else {
                        "stop"
                    },
                    unit,
                ],
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, os::unix::fs::symlink};
    #[derive(Default)]
    struct Fake {
        fail_reload: Cell<bool>,
        interrupt_begin: Cell<bool>,
        cancel_at: Cell<usize>,
        checkpoints: Cell<usize>,
        commands: RefCell<Vec<Vec<String>>>,
        states: RefCell<BTreeMap<String, String>>,
    }
    impl Observe for Fake {
        fn property(&self, unit: &str, key: &str) -> Result<String> {
            Ok(match key {
                "LoadState" => "loaded".into(),
                "MainPID" => "0".into(),
                "ActiveState" => self
                    .states
                    .borrow()
                    .get(unit)
                    .cloned()
                    .unwrap_or("inactive".into()),
                _ => String::new(),
            })
        }
        fn cgroup_empty(&self, _: &str) -> Result<bool> {
            Ok(true)
        }
    }
    impl Machine for Fake {
        fn output(&self, _: &str, args: &[&str]) -> Result<String> {
            self.commands
                .borrow_mut()
                .push(args.iter().map(|s| s.to_string()).collect());
            if args == ["daemon-reload"] && self.fail_reload.replace(false) {
                anyhow::bail!("injected reload failure");
            }
            if matches!(args.first(), Some(&"start" | &"stop")) {
                for unit in &args[1..] {
                    self.states.borrow_mut().insert(
                        unit.to_string(),
                        if args[0] == "start" {
                            "active"
                        } else {
                            "inactive"
                        }
                        .into(),
                    );
                }
            }
            Ok(String::new())
        }
        fn prepare(&self, _: &Config) -> Result<()> {
            Ok(())
        }
        fn checkpoint(&self) -> Result<()> {
            let n = self.checkpoints.get() + 1;
            self.checkpoints.set(n);
            ensure!(self.cancel_at.get() != n, "interrupted");
            Ok(())
        }
        fn units(
            &self,
            _: &Bundle,
            config: &Config,
            layout: &Layout,
        ) -> Result<BTreeMap<String, String>> {
            crate::setup::units(config, &layout.binary(), &layout.config())
        }
        fn begin(&self, config: &Config, id: &str, was_active: bool) -> Result<()> {
            let mut mode = admin::MaintenanceMode {
                created: 0,
                was_active,
                phase: admin::MaintenancePhase::Stopping,
                deployment: Some(id.into()),
            };
            util::json(&admin::mode_path(config), &mode, 0o644)?;
            ensure!(
                !self.interrupt_begin.replace(false),
                "interrupted before completing graceful stop"
            );
            self.states
                .borrow_mut()
                .insert(config.server.unit.clone(), "inactive".into());
            mode.phase = admin::MaintenancePhase::Ready;
            util::json(&admin::mode_path(config), &mode, 0o644)
        }
        fn end(&self, config: &Config, id: &str) -> Result<()> {
            let mode: admin::MaintenanceMode = util::read_json(&admin::mode_path(config))?;
            ensure!(mode.deployment.as_deref() == Some(id), "wrong guard");
            fs::remove_file(admin::mode_path(config))?;
            if mode.was_active {
                self.states
                    .borrow_mut()
                    .insert(config.server.unit.clone(), "active".into());
            }
            Ok(())
        }
        fn restored(&self, config: &Config, was_active: bool) -> Result<()> {
            ensure!(
                (self.property(&config.server.unit, "ActiveState")? == "active") == was_active,
                "wrong state"
            );
            Ok(())
        }
        fn status(&self, _: &Config) -> Result<()> {
            Ok(())
        }
    }
    fn temporary() -> util::CleanupDir {
        let root = std::env::temp_dir().join(format!("bds-install-{}", util::nonce().unwrap()));
        fs::create_dir(&root).unwrap();
        util::CleanupDir(root)
    }
    #[test]
    fn replacement_failure_and_cancellation_restore_contents_modes_and_absent_files() {
        let root = temporary();
        let existing = root.0.join("binary");
        fs::write(&existing, b"previous").unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o700)).unwrap();
        let new = root.0.join("new-unit");
        let plan = Plan {
            files: [
                (existing.clone(), (b"next".to_vec(), 0o755)),
                (new.clone(), (b"unit".to_vec(), 0o644)),
            ]
            .into(),
        };
        // Before backup, during backup and after the first replacement.
        for cancel_at in [1, 2, 5, 0] {
            let machine = Fake {
                fail_reload: Cell::new(cancel_at == 0),
                cancel_at: Cell::new(cancel_at),
                ..Fake::default()
            };
            assert!(plan.install(&Config::default(), &machine).is_err());
            assert_eq!(fs::read(&existing).unwrap(), b"previous");
            assert_eq!(
                fs::metadata(&existing).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert!(!new.exists());
        }
        plan.install(&Config::default(), &Fake::default()).unwrap();
        assert_eq!(fs::read(existing).unwrap(), b"next");
        assert_eq!(fs::read(new).unwrap(), b"unit");
    }
    fn fixture(root: &Path) -> (Layout, Config, Bundle) {
        let layout = Layout {
            root: root.join("system"),
        };
        let mut config = Config::default();
        config.paths.store = root.join("store");
        fs::create_dir_all(config.state()).unwrap();
        fs::create_dir_all(layout.binary().parent().unwrap()).unwrap();
        fs::write(layout.binary(), "previous").unwrap();
        fs::create_dir_all(layout.path("usr/local/share/bdsctl")).unwrap();
        fs::write(
            layout.path("usr/local/share/bdsctl/BUILD.json"),
            "previous build",
        )
        .unwrap();
        let bundle = Bundle {
            root: root.join("bundle"),
            info: crate::bundle::BuildInfo {
                schema: 1,
                installer_schema: crate::bundle::INSTALLER_SCHEMA,
                commit: "a".repeat(40),
                version: "fixture".into(),
                target: crate::bundle::TARGET.into(),
                binary_sha256: String::new(),
                workflow_run: None,
            },
        };
        fs::create_dir(&bundle.root).unwrap();
        fs::write(bundle.root.join("bdsctl"), "next").unwrap();
        fs::write(bundle.root.join("BUILD.json"), "next build").unwrap();
        (layout, config, bundle)
    }
    #[test]
    fn upgrade_resumes_only_previously_running_units_and_failure_keeps_recovery_record() {
        for fail in [false, true] {
            let root = temporary();
            let (layout, config, bundle) = fixture(&root.0);
            let machine = Fake {
                fail_reload: Cell::new(fail),
                ..Fake::default()
            };
            machine
                .states
                .borrow_mut()
                .insert("bds-daily.timer".into(), "active".into());
            let result = upgrade_with(&bundle, &config, &layout, &machine);
            assert_eq!(result.is_err(), fail);
            assert_eq!(DEPLOYMENT.exists(&config), fail);
            assert_eq!(admin::in_maintenance(&config), fail);
            let commands = machine.commands.borrow();
            assert!(
                !commands
                    .iter()
                    .any(|c| c.first().is_some_and(|v| v == "enable"))
            );
            let starts: Vec<_> = commands
                .iter()
                .filter(|c| c.first().is_some_and(|v| v == "start"))
                .collect();
            if fail {
                assert!(starts.is_empty());
                assert_eq!(fs::read(layout.binary()).unwrap(), b"previous");
                assert_eq!(
                    DEPLOYMENT.load(&config).unwrap().phase,
                    DeploymentPhase::Installing
                );
                assert!(upgrade_with(&bundle, &config, &layout, &machine).is_err());
            } else {
                assert_eq!(
                    starts,
                    vec![&vec!["start".to_string(), "bds-daily.timer".to_string()]]
                );
                assert_eq!(fs::read(layout.binary()).unwrap(), b"next");
            }
        }
    }
    #[test]
    fn interrupted_deployment_resumes_each_phase_and_preserves_original_states() {
        let mut phases = std::collections::BTreeSet::new();
        for was_active in [false, true] {
            for cancel_at in 1..=64 {
                let root = temporary();
                let (layout, config, bundle) = fixture(&root.0);
                let machine = Fake {
                    cancel_at: Cell::new(cancel_at),
                    ..Fake::default()
                };
                machine.states.borrow_mut().insert(
                    config.server.unit.clone(),
                    if was_active { "active" } else { "inactive" }.into(),
                );
                machine
                    .states
                    .borrow_mut()
                    .insert("bds-daily.timer".into(), "active".into());
                if upgrade_with(&bundle, &config, &layout, &machine).is_ok() {
                    break;
                }
                let mut record = DEPLOYMENT.load(&config).unwrap();
                phases.insert(record.phase.as_str());
                // A new invocation follows termination of the recorded process.
                record.process = None;
                DEPLOYMENT.save(&config, &record).unwrap();
                machine.cancel_at.set(0);
                resume_with(&bundle, &config, &layout, &machine).unwrap();
                assert!(!DEPLOYMENT.exists(&config));
                assert!(!admin::in_maintenance(&config));
                machine.restored(&config, was_active).unwrap();
                assert_eq!(
                    machine.property("bds-daily.timer", "ActiveState").unwrap(),
                    "active"
                );
                assert_eq!(
                    machine.property("bds-update.timer", "ActiveState").unwrap(),
                    "inactive"
                );
                assert_eq!(fs::read(layout.binary()).unwrap(), b"next");
                assert!(
                    !machine
                        .commands
                        .borrow()
                        .iter()
                        .any(|c| c.first().is_some_and(|v| v == "enable"))
                );
            }
        }
        assert_eq!(
            phases,
            DeploymentPhase::ALL.iter().map(|p| p.as_str()).collect()
        );
    }
    #[test]
    fn resume_rejects_changed_inputs_foreign_maintenance_and_damaged_installed_files() {
        let root = temporary();
        let (layout, mut config, mut bundle) = fixture(&root.0);
        let machine = Fake {
            fail_reload: Cell::new(true),
            ..Fake::default()
        };
        assert!(upgrade_with(&bundle, &config, &layout, &machine).is_err());
        let mut record = DEPLOYMENT.load(&config).unwrap();
        record.process = None;
        DEPLOYMENT.save(&config, &record).unwrap();
        machine.commands.borrow_mut().clear();
        bundle.info.commit = "b".repeat(40);
        assert!(resume_with(&bundle, &config, &layout, &machine).is_err());
        bundle.info.commit = record.commit.clone();
        config.maintenance.notice_seconds += 1;
        assert!(resume_with(&bundle, &config, &layout, &machine).is_err());
        config.maintenance.notice_seconds -= 1;
        assert!(machine.commands.borrow().is_empty());
        assert_eq!(fs::read(layout.binary()).unwrap(), b"previous");
        assert!(admin::end(&config).is_err());
        let guard = fs::read(admin::mode_path(&config)).unwrap();
        let mut foreign: admin::MaintenanceMode = serde_json::from_slice(&guard).unwrap();
        foreign.deployment = None;
        util::json(&admin::mode_path(&config), &foreign, 0o644).unwrap();
        assert!(resume_with(&bundle, &config, &layout, &machine).is_err());
        fs::write(admin::mode_path(&config), guard).unwrap();
        record.phase = DeploymentPhase::ResumingServices;
        record.process = None;
        DEPLOYMENT.save(&config, &record).unwrap();
        assert!(resume_with(&bundle, &config, &layout, &machine).is_err());
        assert!(admin::in_maintenance(&config));
        assert!(DEPLOYMENT.exists(&config));
    }
    #[test]
    fn resume_after_minecraft_has_resumed_does_not_stop_it_again() {
        let root = temporary();
        let (layout, config, bundle) = fixture(&root.0);
        let machine = Fake {
            fail_reload: Cell::new(true),
            ..Fake::default()
        };
        machine
            .states
            .borrow_mut()
            .insert(config.server.unit.clone(), "active".into());
        assert!(upgrade_with(&bundle, &config, &layout, &machine).is_err());
        let mut record = DEPLOYMENT.load(&config).unwrap();
        record.process = None;
        Plan::new(&bundle, &config, &layout, &machine)
            .unwrap()
            .install(&config, &machine)
            .unwrap();
        record.phase = DeploymentPhase::ResumingMinecraft;
        machine.end(&config, &record.id).unwrap();
        DEPLOYMENT.save(&config, &record).unwrap();
        machine.commands.borrow_mut().clear();
        resume_with(&bundle, &config, &layout, &machine).unwrap();
        assert!(machine.commands.borrow().is_empty());
        machine.restored(&config, true).unwrap();
        assert!(!DEPLOYMENT.exists(&config));
    }
    #[test]
    fn resume_reconciles_guard_removal_and_reboot_without_manual_file_changes() {
        for was_active in [false, true] {
            let root = temporary();
            let (layout, config, bundle) = fixture(&root.0);
            let machine = Fake {
                fail_reload: Cell::new(true),
                ..Fake::default()
            };
            machine.states.borrow_mut().insert(
                config.server.unit.clone(),
                if was_active { "active" } else { "inactive" }.into(),
            );
            machine
                .states
                .borrow_mut()
                .insert("bds-daily.timer".into(), "active".into());
            assert!(upgrade_with(&bundle, &config, &layout, &machine).is_err());
            let mut record = DEPLOYMENT.load(&config).unwrap();
            Plan::new(&bundle, &config, &layout, &machine)
                .unwrap()
                .install(&config, &machine)
                .unwrap();
            record.phase = DeploymentPhase::ResumingMinecraft;
            record.process = None;
            DEPLOYMENT.save(&config, &record).unwrap();
            // Power cut after MODE unlink and before start, or boot-time enabled states.
            fs::remove_file(admin::mode_path(&config)).unwrap();
            machine.states.borrow_mut().insert(
                config.server.unit.clone(),
                if was_active { "inactive" } else { "active" }.into(),
            );
            machine
                .states
                .borrow_mut()
                .insert("bds-daily.timer".into(), "inactive".into());
            machine
                .states
                .borrow_mut()
                .insert("bds-update.timer".into(), "active".into());
            machine.interrupt_begin.set(true);
            assert!(resume_with(&bundle, &config, &layout, &machine).is_err());
            assert_eq!(
                admin::deployment_guard(&config, &record.id, was_active).unwrap(),
                admin::MaintenancePhase::Stopping
            );
            let mut interrupted = DEPLOYMENT.load(&config).unwrap();
            interrupted.process = None;
            DEPLOYMENT.save(&config, &interrupted).unwrap();
            resume_with(&bundle, &config, &layout, &machine).unwrap();
            assert!(!DEPLOYMENT.exists(&config));
            assert!(!admin::in_maintenance(&config));
            machine.restored(&config, was_active).unwrap();
            assert_eq!(
                machine.property("bds-daily.timer", "ActiveState").unwrap(),
                "active"
            );
            assert_eq!(
                machine.property("bds-update.timer", "ActiveState").unwrap(),
                "inactive"
            );
        }
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn live_installer_cannot_be_resumed_by_another_invocation() {
        let root = temporary();
        let (layout, config, bundle) = fixture(&root.0);
        let machine = Fake {
            fail_reload: Cell::new(true),
            ..Fake::default()
        };
        assert!(upgrade_with(&bundle, &config, &layout, &machine).is_err());
        let record = fs::read(DEPLOYMENT.path(&config)).unwrap();
        machine.commands.borrow_mut().clear();
        assert!(resume_with(&bundle, &config, &layout, &machine).is_err());
        assert!(machine.commands.borrow().is_empty());
        assert_eq!(fs::read(DEPLOYMENT.path(&config)).unwrap(), record);
    }
    #[test]
    fn preflight_rejects_symlink_without_stopping_or_replacing_anything() {
        let root = temporary();
        let (layout, config, bundle) = fixture(&root.0);
        let binary = layout.binary();
        fs::rename(&binary, binary.with_extension("original")).unwrap();
        symlink(binary.with_extension("original"), &binary).unwrap();
        let machine = Fake::default();
        assert!(upgrade_with(&bundle, &config, &layout, &machine).is_err());
        assert!(machine.commands.borrow().is_empty());
        assert!(!DEPLOYMENT.exists(&config));
        assert!(!admin::in_maintenance(&config));
        assert_eq!(fs::read(binary).unwrap(), b"previous");
    }
}
