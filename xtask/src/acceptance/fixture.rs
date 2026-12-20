use crate::command::{self, cmd};
use anyhow::{Context, Result, ensure};
use bdsctl::{config::Config, util};
use serde_json::Value;
use std::{
    fs,
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

pub fn linux_root() -> Result<()> {
    ensure!(
        cfg!(target_os = "linux") && unsafe { libc::geteuid() } == 0,
        "この試験は使い捨てLinux環境のroot専用です"
    );
    Ok(())
}
pub fn port() -> Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}
pub fn save(path: &Path, value: &impl serde::Serialize) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_vec_pretty(value)?)?;
    Ok(())
}
pub fn json(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}
pub fn wait(mut ready: impl FnMut() -> Result<bool>, seconds: u64) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < deadline {
        if ready()? {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    anyhow::bail!("隔離試験の待機期限を超えました")
}
fn resolved(path: &Path) -> Result<PathBuf> {
    fn resolve(path: &Path, remaining: usize) -> Result<PathBuf> {
        ensure!(remaining > 0, "隔離パスのリンク解決に失敗しました");
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let target = fs::read_link(path)?;
                resolve(
                    &if target.is_absolute() {
                        target
                    } else {
                        path.parent().context("親がありません")?.join(target)
                    },
                    remaining - 1,
                )
            }
            Ok(_) => Ok(path.canonicalize()?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(resolve(
                path.parent().context("絶対パスが必要です")?,
                remaining - 1,
            )?
            .join(path.file_name().context("ファイル名が必要です")?)),
            Err(error) => Err(error.into()),
        }
    }
    resolve(path, 40)
}
pub fn isolated_unit(text: &str, root: &Path) -> Result<String> {
    let root = root.canonicalize()?;
    let mut lines = Vec::new();
    for line in text.lines() {
        if let Some((key, value)) = line.split_once('=') {
            let key = key.trim();
            if key == "OnFailure" {
                continue;
            }
            if matches!(key, "RuntimeDirectory" | "StateDirectory") {
                let base = Path::new(if key == "RuntimeDirectory" {
                    "/run"
                } else {
                    "/var/lib"
                });
                for name in value.split_whitespace() {
                    let name = name.trim_matches('"');
                    let path = Path::new(name);
                    ensure!(
                        !name.contains([':', '\\', '\''])
                            && !path.is_absolute()
                            && !path.components().any(|c| matches!(c, Component::ParentDir))
                            && resolved(&base.join(path))?.starts_with(&root),
                        "{key}が隔離領域を外れています: {name}"
                    );
                }
            }
        }
        lines.push(line);
    }
    Ok(lines.join("\n") + "\n")
}

pub struct Fixture {
    pub root: PathBuf,
    pub binary: PathBuf,
    pub config_path: PathBuf,
    pub config: Config,
    pub user: String,
    pub unit: String,
    pub receiver: String,
    pub uid: u32,
    pub gid: u32,
    pub helpers: PathBuf,
    pub units: Vec<String>,
    pub checks: Vec<String>,
    user_created: bool,
}
impl Fixture {
    pub fn new(binary: &Path, helpers: &Path) -> Result<Self> {
        let helpers = helpers.canonicalize()?;
        for name in ["fake_bds", "auto_update", "initialize"] {
            ensure!(
                helpers.join(name).is_file(),
                "試験用実行ファイルがありません: {name}"
            );
        }
        Self::create(binary, helpers, true)
    }
    pub fn real(binary: &Path) -> Result<Self> {
        Self::create(binary, PathBuf::new(), false)
    }
    fn create(binary: &Path, helpers: PathBuf, fake: bool) -> Result<Self> {
        linux_root()?;
        let source = binary.canonicalize()?;
        let id = &util::nonce()?[..8];
        let user = format!("bds-xtask-{id}");
        let unit = format!("bds-xtask-{id}.service");
        let receiver = format!("bds-xtask-discord-{id}.service");
        let root = PathBuf::from(format!("/var/lib/bds-xtask-{id}"));
        fs::create_dir(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755))?;
        let binary = root.join("bdsctl");
        fs::copy(source, &binary)?;
        let config_path = root.join("config.toml");
        let mut config = Config::default();
        config.paths.store = root.join("store");
        config.paths.releases = root.join("releases");
        config.paths.runtime = root.join("runtime");
        config.paths.diagnostics = root.join("diagnostics");
        config.paths.discord_state = root.join("discord");
        config.paths.webhook_file = root.join("no-webhook");
        config.server.user = user.clone();
        config.server.unit = unit.clone();
        config.server.port_wait_seconds = 2;
        config.server.startup_seconds = 3;
        config.server.stable_seconds = 1;
        config.server.response_seconds = 1;
        config.server.restart_seconds = 1;
        config.server.start_limit = 2;
        config.maintenance.notice_seconds = 0;
        config.maintenance.minimum_free_mib = 0;
        config.maintenance.retention = 2;
        config.discord.enabled = true;
        config.discord.listen = format!("127.0.0.1:{}", port()?);
        config.discord.application_id = "1111111111111111111".into();
        config.discord.public_key =
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a".into();
        config.discord.guild_id = "2222222222222222222".into();
        config.discord.allowed_users = vec!["3333333333333333333".into()];
        let mut f = Self {
            root,
            binary,
            config_path,
            config,
            user,
            unit,
            receiver,
            uid: 0,
            gid: 0,
            helpers,
            units: Vec::new(),
            checks: Vec::new(),
            user_created: false,
        };
        command::run(cmd!(
            "useradd",
            "--system",
            "--user-group",
            "--no-create-home",
            "--shell",
            "/usr/sbin/nologin",
            &f.user
        ))?;
        f.user_created = true;
        f.uid = command::run(cmd!("id", "-u", &f.user))?.parse()?;
        f.gid = command::run(cmd!("id", "-g", &f.user))?.parse()?;
        for path in [
            &f.config.paths.store,
            &f.config.paths.releases,
            &f.config.paths.runtime,
            &f.config.paths.diagnostics,
            &f.config.paths.discord_state,
        ] {
            fs::create_dir(path)?;
        }
        for path in [
            &f.config.paths.runtime,
            &f.config.paths.diagnostics,
            &f.config.paths.discord_state,
        ] {
            f.own(path)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
        fs::create_dir_all(f.data().join("worlds"))?;
        f.set_port(port()?)?;
        f.write_config()?;
        if fake {
            fs::write(f.data().join("worlds/data"), "original-world")?;
            fs::create_dir_all(f.data().join("behavior_packs/custom/empty"))?;
            fs::write(
                f.data().join("behavior_packs/custom/manifest.json"),
                "fixture-custom-pack",
            )?;
            f.release("1.2.3.4", None)?;
            std::os::unix::fs::symlink("1.2.3.4", f.config.current())?;
            f.ctl(&["recover"])?;
        }
        command::run(cmd!(
            "chown",
            "-R",
            format!("{}:{}", f.user, f.user),
            f.data()
        ))?;
        f.ctl(&[
            "generate-units",
            f.root.join("generated").to_str().unwrap(),
            f.binary.to_str().unwrap(),
        ])?;
        for (original, name) in [
            (f.unit.clone(), f.unit.clone()),
            ("bds-discord.service".into(), f.receiver.clone()),
        ] {
            let mut text = fs::read_to_string(f.root.join("generated").join(original))?;
            if name == f.receiver {
                text = text
                    .replace("User=bds-discord", &format!("User={}", f.user))
                    .replace("Group=bds-discord", &format!("Group={}", f.user));
            }
            f.install_unit(&name, &text, &f.root.clone())?;
        }
        command::run(cmd!("systemctl", "daemon-reload"))?;
        Ok(f)
    }
    pub fn data(&self) -> PathBuf {
        self.config.data()
    }
    pub fn work(&self) -> Result<PathBuf> {
        Ok(bdsctl::releases::working(
            &self.config,
            &bdsctl::releases::current(&self.config)?,
        ))
    }
    pub fn write_config(&self) -> Result<()> {
        fs::write(&self.config_path, toml::to_string_pretty(&self.config)?)?;
        Ok(())
    }
    pub fn set_port(&self, port: u16) -> Result<()> {
        fs::write(
            self.data().join("server.properties"),
            format!("transport=nethernet\nserver-port={port}\n"),
        )?;
        Ok(())
    }
    pub fn own(&self, path: &Path) -> Result<()> {
        command::run(cmd!("chown", format!("{}:{}", self.user, self.user), path))?;
        Ok(())
    }
    pub fn ctl_command(&self, args: &[&str]) -> std::process::Command {
        let mut c = cmd!(&self.binary, "--config", &self.config_path);
        c.args(args);
        c
    }
    pub fn ctl(&self, args: &[&str]) -> Result<String> {
        command::run(self.ctl_command(args))
    }
    pub fn fails(&self, args: &[&str]) -> Result<()> {
        ensure!(
            !command::output(self.ctl_command(args))?.status.success(),
            "操作が拒否されませんでした: {args:?}"
        );
        Ok(())
    }
    pub fn status(&self) -> Result<Value> {
        json(&self.config.paths.runtime.join("status.json"))
    }
    pub fn prop(&self, key: &str) -> Result<String> {
        command::run(cmd!("systemctl", "show", &self.unit, "-p", key, "--value"))
    }
    pub fn start(&self) -> Result<()> {
        command::run(cmd!("systemctl", "reset-failed", &self.unit)).ok();
        command::run(cmd!("systemctl", "start", &self.unit))?;
        ensure!(self.status()?["ready"] == true, "BDSが起動完了していません");
        Ok(())
    }
    pub fn stop(&self) -> Result<()> {
        command::run(cmd!("systemctl", "stop", &self.unit))?;
        Ok(())
    }
    pub fn release(&self, version: &str, mode: Option<&str>) -> Result<PathBuf> {
        let path = self.config.paths.releases.join(version);
        fs::create_dir(&path)?;
        fs::copy(self.helpers.join("fake_bds"), path.join("bedrock_server"))?;
        save(
            &path.join("release.json"),
            &serde_json::json!({"id":version,"url":"fixture","sha256":"fixture"}),
        )?;
        if let Some(mode) = mode {
            fs::write(path.join("mode"), mode)?;
        }
        Ok(path)
    }
    pub fn updating(&self, version: &str, success: bool) -> Result<()> {
        let result = command::output(cmd!(
            self.helpers.join("auto_update"),
            &self.config_path,
            version
        ))?;
        ensure!(
            result.status.success() == success,
            "更新結果が異なります: {}\n{}",
            result.stdout,
            result.stderr
        );
        Ok(())
    }
    pub fn snapshots(&self) -> Result<std::collections::BTreeSet<String>> {
        Ok(fs::read_dir(self.config.snapshots())?
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| !n.starts_with('.'))
            .collect())
    }
    pub fn install_unit(&mut self, name: &str, text: &str, root: &Path) -> Result<()> {
        ensure!(name.starts_with("bds-xtask-"), "試験用unit名が不正です");
        let text = isolated_unit(text, root)?;
        fs::write(Path::new("/run/systemd/system").join(name), text)?;
        if !self.units.iter().any(|n| n == name) {
            self.units.push(name.into());
        }
        Ok(())
    }
    pub fn check(&mut self, text: &str) {
        println!("PASS {text}");
        self.checks.push(text.into());
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        for name in self.units.iter().rev() {
            let _ = command::run(cmd!("systemctl", "stop", name));
            let _ = fs::remove_file(Path::new("/run/systemd/system").join(name));
            let _ = fs::remove_dir_all(Path::new("/run/systemd/system").join(format!("{name}.d")));
            let _ = command::run(cmd!("systemctl", "reset-failed", name));
        }
        let _ = command::run(cmd!("systemctl", "daemon-reload"));
        if self.user_created {
            let _ = command::run(cmd!("userdel", &self.user));
            let _ = command::run(cmd!("groupdel", &self.user));
        }
        if self.root.starts_with("/var/lib")
            && self
                .root
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("bds-xtask-"))
        {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn directory_ownership_never_escapes_the_fixture() {
        let root = command::temporary("bds-unit-").unwrap();
        let text = "OnFailure=production.service\nStateDirectory=bds-supervisor\n";
        assert!(isolated_unit(text, &root.0).is_err());
        for value in ["/run/bds", "../../var/lib/bds", "x:outside"] {
            assert!(isolated_unit(&format!("RuntimeDirectory={value}\n"), &root.0).is_err());
        }
        let private = root.0.canonicalize().unwrap();
        let (base, relative) = if private.starts_with("/var/lib") {
            ("StateDirectory", private.strip_prefix("/var/lib").unwrap())
        } else {
            // macOS temp directories cannot be managed by systemd; no ownership directive is allowed.
            assert_eq!(
                isolated_unit("OnFailure=production.service\nType=notify\n", &private).unwrap(),
                "Type=notify\n"
            );
            return;
        };
        assert!(
            !isolated_unit(
                &format!(
                    "OnFailure=production.service\n{base}=\"{}\"\n",
                    relative.display()
                ),
                &private
            )
            .unwrap()
            .contains("OnFailure")
        );
    }
}
