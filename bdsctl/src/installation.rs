//! One-shot native installation and upgrade. No development tools on the server.
use crate::{admin, bundle::Bundle, config::Config, signals::Signals, state::Record, util};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    fs,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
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

trait Machine {
    fn output(&self, program: &str, args: &[&str]) -> Result<String>;
    fn prepare(&self, config: &Config) -> Result<()>;
    fn checkpoint(&self) -> Result<()>;
    fn units(
        &self,
        bundle: &Bundle,
        config: &Config,
        layout: &Layout,
    ) -> Result<BTreeMap<String, String>>;
    fn begin(&self, config: &Config) -> Result<()>;
    fn end(&self, config: &Config) -> Result<()>;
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
impl Machine for Native {
    fn output(&self, program: &str, args: &[&str]) -> Result<String> {
        let mut command = Command::new(program);
        command.args(args);
        self.signals.borrow().configure_child(&mut command);
        let result = command.output()?;
        let stdout = String::from_utf8(result.stdout)?;
        // systemctl may return failure for a missing unit even when LoadState is available.
        let absent = args.len() == 5
            && program == "systemctl"
            && args[0] == "show"
            && args[2..] == ["--property", "LoadState", "--value"]
            && stdout.trim() == "not-found";
        ensure!(
            result.status.success() || absent,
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
    fn begin(&self, config: &Config) -> Result<()> {
        admin::begin(config)
    }
    fn end(&self, config: &Config) -> Result<()> {
        admin::end(config)
    }
    fn status(&self, config: &Config) -> Result<()> {
        admin::status(config)
    }
}

fn prop(machine: &impl Machine, unit: &str, key: &str) -> Result<String> {
    machine.output("systemctl", &["show", unit, "--property", key, "--value"])
}
fn stopped(machine: &impl Machine, unit: &str) -> Result<()> {
    if prop(machine, unit, "LoadState")? == "not-found" {
        return Ok(());
    }
    let state = prop(machine, unit, "ActiveState")?;
    ensure!(
        matches!(state.as_str(), "inactive" | "failed"),
        "{unit}を停止してから実行してください: {state}"
    );
    let pid = prop(machine, unit, "MainPID")?;
    ensure!(
        pid.is_empty() || pid == "0",
        "{unit}にプロセスが残っています"
    );
    let group = prop(machine, unit, "ControlGroup")?;
    if !group.is_empty() {
        let processes = PathBuf::from(format!("/sys/fs/cgroup{group}/cgroup.procs"));
        if processes.exists() {
            ensure!(
                fs::read_to_string(processes)?.trim().is_empty(),
                "{unit}に子プロセスが残っています"
            );
        }
    }
    Ok(())
}
fn service_names(config: &Config) -> Vec<String> {
    let mut names = vec![
        config.server.unit.clone(),
        "bds-discord.service".into(),
        "bds-daily.service".into(),
        "bds-update.service".into(),
        "bds-daily.timer".into(),
        "bds-update.timer".into(),
    ];
    names.extend(
        crate::discord::Action::ALL
            .iter()
            .map(|action| action.unit()),
    );
    names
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
                replace(path, bytes, *mode)?;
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
                        replace(&path, &bytes, mode)?;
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
fn replace(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let parent = path.parent().context("設置先が不正です")?;
    fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(".bdsctl-install-{}", util::nonce()?));
    let result = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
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
    let plan = Plan::new(&bundle, &config, &layout, &machine)?;
    for unit in service_names(&config) {
        stopped(&machine, &unit)?;
    }
    plan.install(&config, &machine)?;
    println!("設置完了。サービスの起動・有効化は行っていません。");
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct Deployment {
    commit: String,
    bundle: PathBuf,
    previous: String,
    services: BTreeMap<String, String>,
    phase: String,
}
const DEPLOYMENT: Record<Deployment> = Record::new("deployment.txt", 0o600);

pub fn upgrade(path: &Path, commit: &str) -> Result<()> {
    util::root()?;
    let bundle = check(path, commit)?;
    let layout = Layout::system();
    let config = Config::load(&layout.config())?;
    let machine = Native::new()?;
    let _lock = util::Lock::acquire(Path::new("/run/bdsctl-deploy.lock"), 0)?;
    admin::deployment_check(&config)?;
    upgrade_with(&bundle, &config, &layout, &machine)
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
        "前回の配布記録があります。復旧手順を確認してください"
    );
    let plan = Plan::new(bundle, config, layout, machine)?;
    let jobs = ["bds-daily.service", "bds-update.service"]
        .map(str::to_owned)
        .into_iter()
        .chain(
            crate::discord::Action::ALL
                .iter()
                .map(|action| action.unit()),
        );
    for unit in jobs {
        stopped(machine, &unit)?;
    }
    let mut services = BTreeMap::new();
    for unit in ["bds-daily.timer", "bds-update.timer", "bds-discord.service"] {
        let state = prop(machine, unit, "ActiveState")?;
        ensure!(
            matches!(state.as_str(), "active" | "inactive" | "failed"),
            "{unit}は起動・停止の途中です"
        );
        services.insert(unit.to_string(), state);
    }
    let previous = machine.output(
        layout.binary().to_str().context("本体パスが不正です")?,
        &["--version"],
    )?;
    let mut record = Deployment {
        commit: bundle.info.commit.clone(),
        bundle: bundle.root.clone(),
        previous,
        services,
        phase: "entering-maintenance".into(),
    };
    DEPLOYMENT.save(config, &record)?;
    machine.checkpoint()?;
    machine.begin(config)?;
    machine.output(
        "systemctl",
        &[
            "stop",
            "bds-daily.timer",
            "bds-update.timer",
            "bds-discord.service",
        ],
    )?;
    record.phase = "installing".into();
    DEPLOYMENT.save(config, &record)?;
    for unit in service_names(config) {
        stopped(machine, &unit)?;
    }
    plan.install(config, machine)?;
    record.phase = "resuming-services".into();
    DEPLOYMENT.save(config, &record)?;
    for (unit, state) in &record.services {
        machine.checkpoint()?;
        if state == "active" {
            machine.output("systemctl", &["start", unit])?;
        }
    }
    machine.checkpoint()?;
    machine.end(config)?;
    DEPLOYMENT.remove(config)?;
    machine.status(config)?;
    println!(
        "更新完了。元の稼働状態と有効化設定を維持しました。Minecraftから接続を確認してください。"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, os::unix::fs::symlink};
    #[derive(Default)]
    struct Fake {
        fail_reload: Cell<bool>,
        cancel_at: Cell<usize>,
        checkpoints: Cell<usize>,
        commands: RefCell<Vec<Vec<String>>>,
        states: RefCell<BTreeMap<String, String>>,
    }
    impl Machine for Fake {
        fn output(&self, _: &str, args: &[&str]) -> Result<String> {
            self.commands
                .borrow_mut()
                .push(args.iter().map(|s| s.to_string()).collect());
            if args == ["daemon-reload"] && self.fail_reload.replace(false) {
                anyhow::bail!("injected reload failure");
            }
            if args.first() == Some(&"show") {
                return Ok(match args[3] {
                    "LoadState" => "loaded".into(),
                    "MainPID" => "0".into(),
                    "ActiveState" => self
                        .states
                        .borrow()
                        .get(args[1])
                        .cloned()
                        .unwrap_or("inactive".into()),
                    _ => String::new(),
                });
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
        fn begin(&self, config: &Config) -> Result<()> {
            fs::write(admin::mode_path(config), "guard")?;
            Ok(())
        }
        fn end(&self, config: &Config) -> Result<()> {
            fs::remove_file(admin::mode_path(config))?;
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
                assert_eq!(DEPLOYMENT.load(&config).unwrap().phase, "installing");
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
