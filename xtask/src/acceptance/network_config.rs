//! Validate operational UFW/rsyslog interfaces using private files and command adapters.
use super::fixture::wait;
use crate::command::{self, cmd};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::Write,
    os::unix::net::UnixDatagram,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn asset(name: &str) -> PathBuf {
    command::root().join("bdsctl/assets").join(name)
}
struct ConfigFixture {
    directory: bdsctl::util::CleanupDir,
    bin: PathBuf,
    events: PathBuf,
}
impl ConfigFixture {
    fn new() -> Result<Self> {
        let directory = command::temporary_in(Path::new("/etc/rsyslog.d"), ".bds-xtask-config-")?;
        let bin = directory.0.join("bin");
        fs::create_dir(&bin)?;
        for name in ["nft", "logger", "systemctl", "sudo", "sudoedit", "ufw"] {
            std::os::unix::fs::symlink(std::env::current_exe()?, bin.join(name))?;
        }
        let events = directory.0.join("events");
        Ok(Self {
            directory,
            bin,
            events,
        })
    }
    fn shell(&self, text: &str, cwd: &Path, env: &[(&str, &str)]) -> Result<command::Output> {
        let mut c = cmd!("sh", "-c", text);
        c.current_dir(cwd)
            .env(
                "PATH",
                format!("{}:/usr/sbin:/usr/bin:/sbin:/bin", self.bin.display()),
            )
            .env("BDS_XTASK_MOCK_ROOT", &self.directory.0);
        for (key, value) in env {
            c.env(key, value);
        }
        command::output(c)
    }
    fn events(&self) -> Result<String> {
        Ok(fs::read_to_string(&self.events).unwrap_or_default())
    }
    fn reset(&self) -> Result<()> {
        if self.events.exists() {
            fs::remove_file(&self.events)?;
        }
        Ok(())
    }
}
pub fn mock() -> Result<()> {
    let root = std::env::var_os("BDS_XTASK_MOCK_ROOT")
        .map(PathBuf::from)
        .context("試験用コマンドの領域がありません")?;
    ensure!(
        root.parent() == Some(Path::new("/etc/rsyslog.d"))
            && root
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(".bds-xtask-config-")),
        "試験領域が不正です"
    );
    let program = std::env::args_os()
        .next()
        .and_then(|p| {
            Path::new(&p)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
        })
        .context("コマンドがありません")?;
    let args: Vec<_> = std::env::args().skip(1).collect();
    let mut events = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("events"))?;
    writeln!(events, "{program} {}", args.join(" "))?;
    match program.as_str() {
        "nft" => {
            let joined = args.join(" ");
            let variable = if joined.contains("--check") {
                "BDS_FAIL_CHECK"
            } else if joined.contains("bds-ipban.nft") {
                "BDS_FAIL_BAN"
            } else if joined.contains("bds-ip-history.nft") {
                "BDS_FAIL_HISTORY"
            } else {
                "BDS_UNUSED_FAILURE"
            };
            ensure!(
                std::env::var(variable).unwrap_or_default() != "1",
                "injected nft failure"
            );
        }
        "logger" => ensure!(
            std::env::var("BDS_FAIL_LOGGER").unwrap_or_default() != "1",
            "injected logger failure"
        ),
        "sudoedit" => {
            let path = Path::new(args.first().context("編集先がありません")?);
            ensure!(path.starts_with(&root), "編集先が試験領域を外れました");
            fs::write(path, "changed\n")?;
        }
        "sudo" => {
            use std::os::unix::process::CommandExt;
            let (program, args) = args.split_first().context("コマンドがありません")?;
            let mut c = Command::new(program);
            c.args(args);
            return Err(c.exec().into());
        }
        "systemctl" | "ufw" => {}
        _ => anyhow::bail!("不明な試験adapter"),
    }
    Ok(())
}
fn reload(f: &ConfigFixture, env: &[(&str, &str)]) -> Result<command::Output> {
    let original = fs::read_to_string("/lib/ufw/ufw-init-functions")?;
    let function = regex::Regex::new(r"(?ms)^ufw_reload\(\) \{.*?^\}")?
        .find(&original)
        .context("UFWのreloadが見つかりません")?
        .as_str()
        .to_string();
    let fragment = fs::read_to_string(asset("ufw-bds.after-init.sh"))?
        .replace("/usr/sbin/nft", f.bin.join("nft").to_str().unwrap())
        .replace("/usr/bin/logger", f.bin.join("logger").to_str().unwrap());
    let hook = f.directory.0.join("after.init");
    fs::write(
        &hook,
        format!("#!/bin/sh\nset -e\ncase \"$1\" in\nstart)\n{fragment}\n;;\nstop) ;;\nesac\n"),
    )?;
    bdsctl::util::chmod(&hook, 0o700)?;
    let text = format!(
        "ufw_stop() {{ printf 'ufw_stop\\n' >> '{}'; }}\nufw_start() {{ printf 'ufw_start\\n' >> '{}'; '{}'/after.init start; }}\n{function}\nRULES_PATH='{}'\nENABLED=yes\nufw_reload\n",
        f.events.display(),
        f.events.display(),
        f.directory.0.display(),
        f.directory.0.display()
    );
    f.shell(&text, &f.directory.0, env)
}
fn config_update(f: &ConfigFixture, failure: Option<&str>) -> Result<()> {
    let private = f
        .directory
        .0
        .join(format!("update-{}", bdsctl::util::nonce()?));
    fs::create_dir(&private)?;
    for name in ["etc/ufw", "etc/rsyslog.d", "run", "bdsctl/assets"] {
        fs::create_dir_all(private.join(name))?;
    }
    fs::write(
        private.join("etc/rsyslog.conf"),
        format!(
            "action(type=\"omfile\" file=\"{}\")\n",
            private.join("unused.log").display()
        ),
    )?;
    for name in ["ufw-ip-history.nft.example", "rsyslog-bds-ip-history.conf"] {
        fs::copy(asset(name), private.join("bdsctl/assets").join(name))?;
    }
    if failure == Some("rsyslog") {
        fs::write(
            private.join("bdsctl/assets/rsyslog-bds-ip-history.conf"),
            "not valid rsyslog syntax {\n",
        )?;
    }
    let history = private.join("etc/ufw/bds-ip-history.nft");
    let filter = private.join("etc/rsyslog.d/19-bds-ip-history.conf");
    fs::write(&history, "existing history\n")?;
    fs::write(&filter, "# existing filter\n")?;
    let doc = fs::read_to_string(command::root().join("bdsctl/docs/ip-history.md"))?;
    let script = doc
        .split_once("sudo sh -eu <<'SH'\n")
        .context("設置手順がありません")?
        .1
        .split_once("\nSH\n")
        .context("設置手順が閉じていません")?
        .0;
    let re = regex::Regex::new(r"/etc/ufw/|/etc/rsyslog.d/|/etc/rsyslog.conf|/run/bds-ip-")?;
    let script = re
        .replace_all(script, |cap: &regex::Captures| {
            format!("{}{}", private.display(), &cap[0])
        })
        .into_owned();
    for path in regex::Regex::new(r#"(?:/etc|/run)/[^\s'\"<>]+"#)?.find_iter(&script) {
        ensure!(
            path.as_str().starts_with(private.to_str().unwrap()),
            "手順が試験領域を外れています"
        );
    }
    let env = if failure == Some("nft") {
        vec![("BDS_FAIL_CHECK", "1")]
    } else {
        Vec::new()
    };
    let result = f.shell(&("set -eu\n".to_owned() + &script), &private, &env)?;
    ensure!(
        result.status.success() == failure.is_none(),
        "設置手順の検証結果が違います: {} {}",
        result.stdout,
        result.stderr
    );
    if failure.is_some() {
        ensure!(
            fs::read_to_string(&history)? == "existing history\n"
                && fs::read_to_string(&filter)? == "# existing filter\n",
            "検証失敗で正本を書き換えました"
        );
    } else {
        ensure!(
            fs::read(&history)? == fs::read(asset("ufw-ip-history.nft.example"))?
                && fs::read(&filter)? == fs::read(asset("rsyslog-bds-ip-history.conf"))?,
            "設置内容が違います"
        );
    }
    for name in ["etc/ufw", "etc/rsyslog.d", "run"] {
        ensure!(
            fs::read_dir(private.join(name))?.all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".bds-")),
            "候補ファイルを残しました"
        );
    }
    Ok(())
}
fn ban_update(f: &ConfigFixture, failure: bool) -> Result<()> {
    let private = f
        .directory
        .0
        .join(format!("ban-{}", bdsctl::util::nonce()?));
    fs::create_dir(&private)?;
    let target = private.join("bds-ipban.nft");
    fs::write(&target, "existing\n")?;
    let doc = fs::read_to_string(command::root().join("bdsctl/docs/firewall.md"))?;
    let cap = regex::Regex::new(r"(?s)```sh\n(candidate=\$\(sudo mktemp .*?)\n```")?
        .captures(&doc)
        .context("BAN更新手順がありません")?;
    let script = cap[1].replace("/etc/ufw/", &(private.to_string_lossy().into_owned() + "/"));
    let env = if failure {
        vec![("BDS_FAIL_CHECK", "1")]
    } else {
        Vec::new()
    };
    let out = f.shell(&script, &private, &env)?;
    ensure!(
        out.status.success(),
        "BAN更新手順が失敗しました: {}",
        out.stderr
    );
    ensure!(
        fs::read_to_string(&target)? == if failure { "existing\n" } else { "changed\n" },
        "BAN更新の正本が違います"
    );
    ensure!(
        fs::read_dir(&private)?.all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".bds-")),
        "BAN候補を残しました"
    );
    Ok(())
}
fn filter(f: &ConfigFixture) -> Result<()> {
    let sockets = command::temporary_in(Path::new("/var/lib"), "bds-xtask-rsyslog-")?;
    let logs = command::temporary_in(Path::new("/var/log"), ".bds-xtask-rsyslog-")?;
    fs::create_dir(sockets.0.join("dev"))?;
    let address = sockets.0.join("dev/log");
    let output = logs.0.join("output.log");
    let path = f.directory.0.join("filter.conf");
    fs::copy(asset("rsyslog-bds-ip-history.conf"), &path)?;
    let config = f.directory.0.join("rsyslog.conf");
    fs::write(
        &config,
        format!(
            "module(load=\"imuxsock\" SysSock.Use=\"off\")\ninput(type=\"imuxsock\" Socket=\"{}\")\ninclude(file=\"{}\")\naction(type=\"omfile\" file=\"{}\")\n",
            address.display(),
            path.display(),
            output.display()
        ),
    )?;
    command::run(cmd!("rsyslogd", "-N1", "-f", &config))?;
    let errors = f.directory.0.join("rsyslog.stderr");
    let mut c = cmd!("rsyslogd", "-n", "-iNONE", "-f", &config);
    for key in [
        "NOTIFY_SOCKET",
        "LISTEN_FDS",
        "LISTEN_PID",
        "LISTEN_FDNAMES",
    ] {
        c.env_remove(key);
    }
    let child = c
        .stdout(Stdio::null())
        .stderr(fs::File::create(&errors)?)
        .spawn()?;
    struct Process(std::process::Child);
    impl Drop for Process {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }
    let mut process = Process(child);
    wait(
        || Ok(address.exists() && process.0.try_wait()?.is_none()),
        5,
    )?;
    let sender = UnixDatagram::unbound()?;
    for message in [
        "<6>audit: [BDS-IP] private-history",
        "<6>audit: ordinary-kernel",
        "<14>audit: [BDS-IP] ordinary-user",
    ] {
        sender.send_to(message.as_bytes(), &address)?;
    }
    wait(
        || {
            let content = fs::read_to_string(&output).unwrap_or_default();
            Ok(content.contains("ordinary-kernel") && content.contains("ordinary-user"))
        },
        5,
    )?;
    ensure!(
        !fs::read_to_string(&output)?.contains("private-history"),
        "IP履歴をファイルへ重複保存しました"
    );
    unsafe {
        libc::kill(process.0.id() as i32, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while process.0.try_wait()?.is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(30));
    }
    ensure!(
        process
            .0
            .try_wait()?
            .context("rsyslogの停止期限を超えました")?
            .success(),
        "rsyslogの正常停止に失敗しました: {}",
        fs::read_to_string(errors)?
    );
    Ok(())
}
pub fn run() -> Result<()> {
    let f = ConfigFixture::new()?;
    for (env, success) in [
        (Vec::new(), true),
        (vec![("BDS_FAIL_HISTORY", "1")], true),
        (
            vec![("BDS_FAIL_HISTORY", "1"), ("BDS_FAIL_LOGGER", "1")],
            true,
        ),
        (vec![("BDS_FAIL_BAN", "1")], false),
    ] {
        f.reset()?;
        let out = reload(&f, &env)?;
        ensure!(
            out.status.success() == success,
            "UFW再読込の結果が違います: {}",
            out.stderr
        );
        let events = f.events()?;
        if env.iter().any(|(name, _)| *name == "BDS_FAIL_HISTORY") {
            ensure!(
                out.stderr.contains("Continuing UFW startup.") && events.contains("logger "),
                "観測失敗の診断を隠しました"
            );
        }
        if !success {
            ensure!(
                !events.contains("--file /etc/ufw/bds-ip-history.nft"),
                "必須の拒否設定失敗を隠しました"
            );
        }
        ensure!(
            events.contains("ufw_stop") && events.contains("ufw_start"),
            "通常UFWが復帰しません"
        );
        let start = events.find("ufw_start").unwrap();
        let custom = events.find("nft ").context("独自表を読みません")?;
        ensure!(start < custom, "独自表を通常UFWより前に読みました");
    }
    for failure in [None, Some("nft"), Some("rsyslog")] {
        f.reset()?;
        config_update(&f, failure)?;
    }
    for failure in [false, true] {
        f.reset()?;
        ban_update(&f, failure)?;
    }
    filter(&f)?;
    println!(
        "PASS UFW reload, optional observation failures, validated configuration updates and private rsyslog filtering"
    );
    Ok(())
}
