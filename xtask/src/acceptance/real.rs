use super::fixture::{self, Fixture, save, wait};
use crate::command::{self, cmd};
use anyhow::{Result, ensure};
use bdsctl::util;
use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt, path::Path, process::Stdio};

const VERSION: &str = "1.26.63.1";
const DIGEST: &str = "b40b04c8f5a7c42a19ee685c22fc593e66116b9c22741b8c75489306b252ff62";
fn hashes(root: &Path) -> Result<BTreeMap<std::path::PathBuf, String>> {
    util::files(root)?
        .into_iter()
        .map(|p| Ok((p.clone(), util::hash(&root.join(p))?)))
        .collect()
}
fn public_key(path: &Path) -> Result<String> {
    command::run(cmd!("openssl", "pkey", "-in", path, "-pubout"))
}
pub fn run(binary: &Path, archive: Option<&Path>) -> Result<()> {
    fixture::linux_root()?;
    let download = command::temporary("bds-official-")?;
    let archive = if let Some(path) = archive {
        path.canonicalize()?
    } else {
        let path = download.0.join("bedrock.zip");
        command::run(cmd!(
            "curl",
            "--fail",
            "--location",
            "--retry",
            "2",
            "--max-time",
            "180",
            "-A",
            "Mozilla/5.0 bdsctl",
            "-o",
            &path,
            format!(
                "https://www.minecraft.net/bedrockdedicatedserver/bin-linux/bedrock-server-{VERSION}.zip"
            )
        ))?;
        path
    };
    ensure!(
        util::hash(&archive)? == DIGEST,
        "公式BDSアーカイブのSHA-256が一致しません"
    );
    let mut f = Fixture::real(binary)?;
    let namespace = f.user.clone();
    command::run(cmd!("ip", "netns", "add", &namespace))?;
    struct Namespace(String);
    impl Drop for Namespace {
        fn drop(&mut self) {
            let _ = command::cleanup(cmd!("ip", "netns", "del", &self.0));
        }
    }
    let _network = Namespace(namespace.clone());
    command::run(cmd!("ip", "-n", &namespace, "link", "set", "lo", "up"))?;
    let vendor = f.config.paths.releases.join(VERSION);
    fs::create_dir(&vendor)?;
    let mut zip = zip::ZipArchive::new(fs::File::open(archive)?)?;
    zip.extract(&vendor)?;
    fs::set_permissions(
        vendor.join("bedrock_server"),
        fs::Permissions::from_mode(0o755),
    )?;
    save(
        &vendor.join("release.json"),
        &serde_json::json!({"id":VERSION,"url":"fixture","sha256":DIGEST}),
    )?;
    let before = hashes(&vendor)?;
    std::os::unix::fs::symlink(VERSION, f.config.current())?;
    fs::write(
        f.data().join("server.properties"),
        "server-name=Isolated acceptance\nlevel-name=Test\nonline-mode=false\nallow-list=false\ntransport=nethernet\nserver-port=29132\nserver-udp-ports=29132\nenable-lan-visibility=false\nview-distance=5\ntick-distance=4\nmax-threads=1\n",
    )?;
    f.config.server.startup_seconds = 30;
    f.config.server.port_wait_seconds = 90;
    f.config.server.start_limit = 3;
    f.write_config()?;
    let mut text = bdsctl::setup::units(&f.config, &f.binary, &f.config_path)?
        .remove(&f.unit)
        .unwrap();
    text = text.replace(
        "[Service]",
        &format!("[Service]\nNetworkNamespacePath=/run/netns/{namespace}"),
    );
    let unit = f.unit.clone();
    let root = f.root.clone();
    f.install_unit(&unit, &text, &root)?;
    command::run(cmd!("systemctl", "daemon-reload"))?;
    let result = (|| {
        let work = bdsctl::releases::working(&f.config, VERSION);
        let key = f.data().join("keys/server_identity_key.pem");
        let mut identity = None;
        for cycle in 0..3 {
            f.start()?;
            let invocation = f.status()?["invocation"].as_str().unwrap().to_owned();
            ensure!(
                work.join("Dedicated_Server.txt").is_file()
                    && work.join("keys").canonicalize()? == f.data().join("keys").canonicalize()?,
                "実行領域が正本と分離されていません"
            );
            command::run(cmd!("runuser", "-u", &f.user, "--", "test", "-w", &work))?;
            ensure!(
                !command::output(cmd!(
                    "runuser",
                    "-u",
                    &f.user,
                    "--",
                    "test",
                    "-w",
                    vendor.join("bedrock_server")
                ))?
                .status
                .success(),
                "公式本体を書き込めます"
            );
            let actual = public_key(&key)?;
            let expected = identity.get_or_insert(actual.clone());
            ensure!(
                *expected == actual && fs::metadata(&key)?.permissions().mode() & 0o777 == 0o600,
                "識別鍵が維持されていません"
            );
            f.ctl(&["console", "serveridentity save"])?;
            f.ctl(&["console", "list"])?;
            if cycle == 0 {
                fs::write(work.join("cache-probe"), "retained")?;
                f.ctl(&["backup"])?;
                let snapshots = f.snapshots()?;
                ensure!(snapshots.len() == 1, "保存世代が違います");
                let id = snapshots.first().unwrap();
                f.ctl(&["verify", id])?;
                ensure!(
                    public_key(&key)?
                        == public_key(
                            &f.config
                                .snapshots()
                                .join(id)
                                .join("data/keys/server_identity_key.pem")
                        )?,
                    "保存した識別が違います"
                );
            }
            ensure!(
                fs::read_to_string(work.join("cache-probe"))? == "retained",
                "実行コピーのキャッシュを失いました"
            );
            f.stop()?;
            let logs = command::run(cmd!(
                "journalctl",
                format!("_SYSTEMD_INVOCATION_ID={invocation}"),
                "--no-pager",
                "-o",
                "cat"
            ))?;
            ensure!(
                f.status()?["stopped"] == true
                    && logs.contains("Saved server identity key to ")
                    && !logs.contains("Invalid server identity key file")
                    && public_key(&key)? == *expected,
                "公式BDSの保存・停止・識別が一致しません"
            );
            for name in [
                "Dedicated_Server.txt",
                "minecraftpe",
                "premium_cache",
                "treatments",
            ] {
                ensure!(
                    work.join(name).exists(),
                    "実行時ファイルがありません: {name}"
                );
            }
            f.check(&format!(
                "official BDS cycle {}: writable engine, stable identity and normal save/exit",
                cycle + 1
            ));
        }
        f.start()?;
        command::run(cmd!(
            "ip",
            "netns",
            "exec",
            &namespace,
            std::env::current_exe()?,
            "_network",
            "join-http"
        ))?;
        f.stop()?;
        ensure!(
            !command::run(cmd!(
                "ip",
                "netns",
                "exec",
                &namespace,
                "ss",
                "-Hant",
                "state",
                "time-wait",
                "sport = :29132"
            ))?
            .is_empty(),
            "終了待ちTCPを生成できません"
        );
        let previous = f.status()?["invocation"].clone();
        let mut start = cmd!("systemctl", "start", &f.unit)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        wait(
            || {
                let s = f.status()?;
                Ok(s["invocation"] != previous && s["phase"] == "preparing")
            },
            15,
        )?;
        ensure!(f.status()?["pid"] == 0, "終了待ち中にBDSを起動しました");
        f.stop()?;
        start.wait()?;
        let cancelled = f.status()?;
        ensure!(
            cancelled["phase"] == "stopped"
                && cancelled["pid"] == 0
                && cancelled["child_exit"].is_null(),
            "準備取消を保存済みとして記録しました"
        );
        f.start()?;
        ensure!(
            f.status()?["phase"] == "running"
                && f.prop("NRestarts")? == "0"
                && public_key(&key)? == identity.unwrap(),
            "終了待ちから無駄な再起動が発生しました"
        );
        let invocation = f.status()?["invocation"].as_str().unwrap().to_owned();
        let logs = command::run(cmd!(
            "journalctl",
            format!("_SYSTEMD_INVOCATION_ID={invocation}"),
            "--no-pager",
            "-o",
            "cat"
        ))?;
        ensure!(
            logs.contains("終了待ちの接続が解消するまでBDSの起動を保留します")
                && logs.matches("Starting Server").count() == 1
                && !logs.contains("BDS異常"),
            "準備待ちが起動異常になりました"
        );
        f.stop()?;
        ensure!(hashes(&vendor)? == before, "公式配布物が変更されました");
        f.check("official BDS waits for TCP reuse, cancels pre-launch, restarts once and preserves vendor files");
        Ok(())
    })();
    if result.is_err()
        && let Ok(logs) =
            command::output(cmd!("journalctl", "-u", &f.unit, "--no-pager", "-n", "100"))
    {
        eprintln!("{}", logs.stdout);
    }
    // Stop and remove the fixture before its persistent namespace is deleted.
    drop(f);
    result
}
