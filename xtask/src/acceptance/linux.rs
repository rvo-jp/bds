use super::fixture::{self, Fixture, json, save, wait};
use crate::command::{self, cmd};
use anyhow::{Context, Result, ensure};
use bdsctl::util;
use serde::Serialize;
use serde_json::json as value;
use std::{
    fs,
    io::{Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    os::unix::fs::{MetadataExt, PermissionsExt},
    process::Stdio,
    time::{Duration, Instant},
};

#[derive(Serialize)]
struct ResidentMeasurements {
    resident_pss_kib: u64,
    idle_cpu_percent_one_core: f64,
    cpu_sample_seconds: f64,
    idle_supervisor_wakeups: u64,
}
#[derive(Serialize)]
struct Report<'a> {
    checks: &'a [String],
    #[serde(flatten)]
    resident: ResidentMeasurements,
}

pub fn run(binary: &std::path::Path, helpers: &std::path::Path) -> Result<()> {
    let mut f = Fixture::new(binary, helpers)?;
    let result = (|| {
        runtime_directory(&mut f)?;
        f.start()?;
        command::run(cmd!("systemctl", "start", &f.receiver))?;
        f.check("systemd readiness requires owned TCP listener and console response");
        let work = f.work()?;
        ensure!(
            work.join("worlds").canonicalize()? == f.data().join("worlds").canonicalize()?,
            "正本へのリンクが違います"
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
                f.config.paths.releases.join("1.2.3.4/bedrock_server")
            ))?
            .status
            .success(),
            "公式配布物を書き込めます"
        );
        f.check("execution copy is writable and vendor release remains immutable");
        startup(&mut f)?;
        let resident = idle_and_http(&mut f)?;
        let snapshot = maintenance(&mut f)?;
        updates(&mut f, &snapshot)?;
        archives_and_init(&mut f)?;
        stop_error(&mut f)?;
        Ok(resident)
    })();
    if result.is_err() {
        for unit in &f.units {
            if let Ok(output) =
                command::output(cmd!("journalctl", "-u", unit, "--no-pager", "-n", "70"))
            {
                eprintln!("{}", output.stdout);
            }
        }
    }
    let report = Report {
        checks: &f.checks,
        resident: result?,
    };
    println!("{}", serde_json::to_string_pretty(&report)?);
    if let Some(path) = std::env::var_os("BDS_ACCEPTANCE_REPORT") {
        save(std::path::Path::new(&path), &report)?;
    }
    Ok(())
}
fn runtime_directory(f: &mut Fixture) -> Result<()> {
    let runtime = command::temporary_in(std::path::Path::new("/run"), "bds-xtask-runtime-")?;
    fs::set_permissions(&runtime.0, fs::Permissions::from_mode(0o755))?;
    let mut config = f.config.clone();
    config.paths.runtime = runtime.0.join("runtime");
    config.paths.diagnostics = runtime.0.join("diagnostics");
    fs::create_dir(&config.paths.diagnostics)?;
    f.own(&config.paths.diagnostics)?;
    let name = format!("bds-xtask-runtime-{}.service", &util::nonce()?[..8]);
    config.server.unit = name.clone();
    let text = bdsctl::setup::units(&config, &f.binary, &f.config_path)?
        .remove(&name)
        .context("unitがありません")?;
    let mut lines = Vec::new();
    for line in text.lines() {
        if line.starts_with("ExecStartPre=") {
            continue;
        }
        if line == "Type=notify" {
            lines.push("Type=oneshot".to_string());
        } else if line.starts_with("ExecStart=") {
            lines.push(format!(
                "ExecStart=/usr/bin/test -O {}",
                config.paths.runtime.display()
            ));
        } else {
            lines.push(line.into());
        }
    }
    f.install_unit(&name, &(lines.join("\n") + "\n"), &runtime.0)?;
    command::run(cmd!("systemctl", "daemon-reload"))?;
    command::run(cmd!("systemctl", "start", &name))?;
    ensure!(
        fs::metadata(&config.paths.runtime)?.uid() == f.uid,
        "RuntimeDirectoryの所有者が違います"
    );
    command::run(cmd!("systemctl", "stop", &name))?;
    f.check("configured RuntimeDirectory ownership stays inside the fixture");
    Ok(())
}
fn startup(f: &mut Fixture) -> Result<()> {
    let work = f.work()?;
    f.stop()?;
    fs::write(work.join("mode"), "uninspectable")?;
    let restarts = f.prop("NRestarts")?;
    ensure!(
        !command::output(cmd!("systemctl", "start", &f.unit))?
            .status
            .success(),
        "観測異常が拒否されません"
    );
    std::thread::sleep(Duration::from_secs(2));
    ensure!(
        f.prop("ExecMainStatus")? == "78"
            && f.prop("NRestarts")? == restarts
            && f.prop("MainPID")? == "0",
        "観測異常が自動再試行されました"
    );
    ensure!(
        f.status()?["failure_kind"] == "observation",
        "観測異常の意味が失われました"
    );
    fs::write(work.join("mode"), "stderr-start")?;
    f.start()?;
    f.stop()?;
    fs::remove_file(work.join("mode"))?;
    f.check("observation failure stops without retries and stderr startup evidence is accepted");
    let port = bdsctl::config::port(&f.config)?;
    let before = fs::read(f.data().join("worlds/commands.log"))?;
    {
        let _occupied = TcpListener::bind(("127.0.0.1", port))?;
        command::run(cmd!("systemctl", "reset-failed", &f.unit)).ok();
        ensure!(
            !command::output(cmd!("systemctl", "start", &f.unit))?
                .status
                .success(),
            "別の待受が拒否されません"
        );
        ensure!(
            f.prop("ExecMainStatus")? == "78"
                && f.status()?["pid"] == 0
                && f.status()?["failure_kind"] == "preparation",
            "準備異常の意味が違います"
        );
    }
    f.check("foreign listener rejects startup without executing BDS");
    {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        let mut client = TcpStream::connect(("127.0.0.1", port))?;
        let (mut accepted, _) = listener.accept()?;
        accepted.shutdown(Shutdown::Write)?;
        ensure!(client.read(&mut [0])? == 0, "終了待ちを生成できません");
        client.shutdown(Shutdown::Write)?;
        ensure!(accepted.read(&mut [0])? == 0, "終了待ちを生成できません");
    }
    command::run(cmd!("systemctl", "reset-failed", &f.unit))?;
    ensure!(
        !command::output(cmd!("systemctl", "start", &f.unit))?
            .status
            .success(),
        "終了待ちの起動期限がありません"
    );
    ensure!(
        f.status()?["phase"] == "preparing"
            && f.status()?["pid"] == 0
            && f.prop("NRestarts")? == "0",
        "準備失敗でBDSが実行されました"
    );
    f.check("closing TCP connections use the preparation deadline without BDS retries");
    command::run(cmd!("systemctl", "reset-failed", &f.unit))?;
    let invocation = f.status()?["invocation"].clone();
    command::run(cmd!("systemctl", "start", "--no-block", &f.unit))?;
    wait(
        || {
            let s = f.status()?;
            Ok(s["invocation"] != invocation && s["phase"] == "preparing")
        },
        5,
    )?;
    f.stop()?;
    let s = f.status()?;
    ensure!(
        s["phase"] == "stopped"
            && s["stopped"] == true
            && s["failed"] == false
            && s["pid"] == 0
            && s["child_exit"].is_null(),
        "準備中止を正常保存と誤記録しました"
    );
    ensure!(
        fs::read(f.data().join("worlds/commands.log"))? == before,
        "起動前にコマンドが実行されました"
    );
    f.fails(&["backup"])?;
    f.set_port(fixture::port()?)?;
    f.start()?;
    f.check("stop during preparation cancels without a child or a false clean-save record");
    let invocation = f.status()?["invocation"].clone();
    let commands = fs::read(f.data().join("worlds/commands.log"))?;
    f.fails(&["recover"])?;
    f.fails(&["start-check"])?;
    ensure!(
        f.status()?["invocation"] == invocation
            && fs::read(f.data().join("worlds/commands.log"))? == commands,
        "稼働中の復旧が変更を加えました"
    );
    f.check("recovery entry points refuse live BDS without changing its execution");
    Ok(())
}
fn ticks(pid: u32) -> Result<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let fields: Vec<_> = text
        .rsplit_once(')')
        .context("statが不正です")?
        .1
        .split_whitespace()
        .collect();
    Ok(fields[11].parse::<u64>()? + fields[12].parse::<u64>()?)
}
fn voluntary(pid: u32) -> Result<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/status"))?;
    Ok(text
        .lines()
        .find_map(|l| l.strip_prefix("voluntary_ctxt_switches:"))
        .context("状態がありません")?
        .trim()
        .parse()?)
}
fn http(f: &Fixture, body: &str) -> Result<String> {
    let mut stream = TcpStream::connect(&f.config.discord.listen)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    write!(
        stream,
        "POST /interactions HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    let mut out = String::new();
    stream.read_to_string(&mut out)?;
    Ok(out)
}
fn idle_and_http(f: &mut Fixture) -> Result<ResidentMeasurements> {
    let pids = [
        f.prop("MainPID")?.parse::<u32>()?,
        command::run(cmd!(
            "systemctl",
            "show",
            &f.receiver,
            "-p",
            "MainPID",
            "--value"
        ))?
        .parse()?,
    ];
    ensure!(pids.iter().all(|p| *p > 0), "常駐プロセスがありません");
    let pss = pids.iter().try_fold(0u64, |n, p| -> Result<u64> {
        let text = fs::read_to_string(format!("/proc/{p}/smaps_rollup"))?;
        Ok(n + text
            .lines()
            .find_map(|l| l.strip_prefix("Pss:"))
            .context("PSSがありません")?
            .split_whitespace()
            .next()
            .unwrap()
            .parse::<u64>()?)
    })?;
    let state = fs::read(f.config.paths.runtime.join("status.json"))?;
    let mtime = fs::metadata(f.config.paths.runtime.join("status.json"))?.modified()?;
    let commands = fs::read(f.data().join("worlds/commands.log"))?;
    let switches = voluntary(pids[0])?;
    let before = ticks(pids[0])? + ticks(pids[1])?;
    let started = Instant::now();
    std::thread::sleep(Duration::from_secs(30));
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let seconds = started.elapsed().as_secs_f64();
    let cpu = (ticks(pids[0])? + ticks(pids[1])? - before) as f64 / hz / seconds * 100.0;
    let wakeups = voluntary(pids[0])? - switches;
    ensure!(
        pss <= 20 * 1024 && cpu <= 0.1,
        "待機負荷を超えました: {pss}KiB / {cpu}%"
    );
    ensure!(
        fs::read(f.config.paths.runtime.join("status.json"))? == state
            && fs::metadata(f.config.paths.runtime.join("status.json"))?.modified()? == mtime
            && fs::read(f.data().join("worlds/commands.log"))? == commands
            && wakeups == 0,
        "監督が自発的に起床・記録しました"
    );
    f.ctl(&["status"])?;
    f.check("resident Rust processes meet PSS/CPU targets without periodic wakeups or probes");
    let invocation = f.status()?["invocation"].clone();
    let child = f.status()?["pid"].as_u64().context("子PIDがありません")?;
    f.ctl(&["console", "close-output"])?;
    std::thread::sleep(Duration::from_millis(100));
    let before = ticks(pids[0])? + ticks(pids[1])?;
    std::thread::sleep(Duration::from_millis(200));
    ensure!(
        ticks(pids[0])? + ticks(pids[1])? - before <= 1,
        "標準出力の切断でCPUを使い続けています"
    );
    command::run(cmd!("kill", "-KILL", child.to_string()))?;
    wait(
        || {
            let s = f.status()?;
            Ok(s["ready"] == true && s["invocation"] != invocation)
        },
        15,
    )?;
    f.check("child exit wakes supervision after stdout closes and restores BDS");
    ensure!(
        http(f, "{}")?.starts_with("HTTP/1.1 401"),
        "署名なしHTTPが拒否されません"
    );
    let open_slow = || -> Result<TcpStream> {
        let mut stream = TcpStream::connect(&f.config.discord.listen)?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        write!(
            stream,
            "POST /interactions HTTP/1.1\r\nHost: localhost\r\nContent-Length: 65536\r\nX-Signature-Timestamp: {}\r\nX-Signature-Ed25519: {}\r\n\r\n{{",
            util::now(),
            "0".repeat(128)
        )?;
        Ok(stream)
    };
    let mut pending = open_slow()?;
    ensure!(
        http(f, "{}")?.starts_with("HTTP/1.1 401"),
        "遅い要求が受付を妨害しています"
    );
    let mut response = String::new();
    pending.read_to_string(&mut response)?;
    ensure!(
        response.starts_with("HTTP/1.1 408"),
        "遅い要求に期限がありません"
    );
    drop(pending);
    // A response FIN can precede handler cleanup. Observe all responses rather than
    // assuming exactly which four connections acquired a worker before a fifth probe.
    let slow: Vec<_> = (0..5).map(|_| open_slow()).collect::<Result<_>>()?;
    let mut rejected = 0;
    let mut timed_out = 0;
    for mut stream in slow {
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        if response.starts_with("HTTP/1.1 503") {
            rejected += 1;
        } else if response.starts_with("HTTP/1.1 408") {
            timed_out += 1;
        } else {
            anyhow::bail!("遅い要求への応答が不正です: {response}");
        }
    }
    ensure!(
        rejected > 0 && (1..=4).contains(&timed_out),
        "同時接続上限を確認できません: rejected={rejected}, timed_out={timed_out}"
    );
    f.check("HTTP authorization, absolute deadlines and connection limits hold under concurrent requests");
    Ok(ResidentMeasurements {
        resident_pss_kib: pss,
        idle_cpu_percent_one_core: cpu,
        cpu_sample_seconds: seconds,
        idle_supervisor_wakeups: wakeups,
    })
}
fn maintenance(f: &mut Fixture) -> Result<String> {
    let invocation = f.status()?["invocation"].clone();
    f.ctl(&["maintenance-begin"])?;
    let mode = f.config.state().join("maintenance-mode.json");
    ensure!(
        mode.exists() && f.prop("ActiveState")? == "inactive",
        "保守が保存されません"
    );
    f.ctl(&["daily"])?;
    f.updating("offline", true)?;
    f.fails(&["restart"])?;
    command::run(cmd!("systemctl", "start", &f.unit))?;
    ensure!(f.prop("ActiveState")? == "inactive", "保守中に起動しました");
    f.ctl(&["maintenance-end"])?;
    ensure!(
        !mode.exists() && f.status()?["ready"] == true && f.status()?["invocation"] != invocation,
        "保守前の状態へ戻りません"
    );
    f.stop()?;
    f.ctl(&["maintenance-begin"])?;
    f.ctl(&["maintenance-end"])?;
    ensure!(
        f.prop("ActiveState")? == "inactive",
        "手動停止が維持されません"
    );
    f.start()?;
    f.check("maintenance persists across CLI processes and restores only a previously running BDS");
    f.ctl(&["maintenance-begin"])?;
    fs::write(f.work()?.join("mode"), "no-console")?;
    f.fails(&["maintenance-end"])?;
    ensure!(
        mode.exists() && f.prop("MainPID")? == "0",
        "保守終了失敗で保守を失いました"
    );
    fs::remove_file(f.work()?.join("mode"))?;
    command::run(cmd!("systemctl", "reset-failed", &f.unit))?;
    f.ctl(&["maintenance-end"])?;
    f.check("failed maintenance exit preserves its guard for an explicit repaired retry");
    let mut config = f.config.clone();
    config.maintenance.minimum_free_mib = 1 << 40;
    let path = f.root.join("full.toml");
    fs::write(&path, toml::to_string_pretty(&config)?)?;
    let commands = fs::read(f.data().join("worlds/commands.log"))?;
    let invocation = f.status()?["invocation"].clone();
    let rejected = command::output(cmd!(&f.binary, "--isolated-config", path, "backup"))?;
    ensure!(
        !rejected.status.success() && rejected.stderr.contains("空き容量"),
        "容量不足が拒否されません"
    );
    ensure!(
        f.status()?["invocation"] == invocation
            && fs::read(f.data().join("worlds/commands.log"))? == commands
            && !f.config.state().join("transaction.json").exists(),
        "停止前検証が状態を変更しました"
    );
    f.check("capacity preflight fails before announcements, stop and transaction publication");
    copy_failures(f)?;
    discord_revocation(f)?;
    confirm_restart(&f.config)?;
    let jobfile = f.config.paths.discord_state.join("job.json");
    f.own(&jobfile)?;
    fs::set_permissions(&jobfile, fs::Permissions::from_mode(0o600))?;
    use std::os::unix::process::CommandExt;
    let mut c = f.ctl_command(&["discord-job", "restart"]);
    unsafe {
        c.pre_exec(|| {
            libc::umask(0o077);
            Ok(())
        });
    }
    command::run(c)?;
    let outcome = command::run(cmd!(
        "runuser",
        "-u",
        &f.user,
        "--",
        "cat",
        f.config.state().join("discord-outcome.json")
    ))?;
    ensure!(
        serde_json::from_str::<serde_json::Value>(&outcome)?["phase"] == "done",
        "操作結果を受付側で読めません"
    );
    let invocation = f.status()?["invocation"].clone();
    f.fails(&["discord-job", "restart"])?;
    ensure!(
        f.status()?["invocation"] == invocation,
        "同じ操作を再実行しました"
    );
    f.check(
        "root receipts are readable by the receiver under private umask and cannot execute twice",
    );
    f.ctl(&["backup"])?;
    let sid = f
        .snapshots()?
        .last()
        .context("保存世代がありません")?
        .clone();
    ensure!(
        fs::metadata(f.config.snapshots().join(&sid).join("data/worlds/data"))?.ino()
            != fs::metadata(f.data().join("worlds/data"))?.ino(),
        "稼働データとバックアップが同じinodeです"
    );
    f.ctl(&["verify", &sid])?;
    f.ctl(&[
        "export",
        &sid,
        f.root.join("snapshot.tar.zst").to_str().unwrap(),
    ])?;
    command::run(cmd!("zstd", "-t", f.root.join("snapshot.tar.zst")))?;
    fs::write(f.data().join("worlds/data"), "changed")?;
    f.ctl(&["restore", &sid])?;
    ensure!(
        fs::read_to_string(f.data().join("worlds/data"))? == "original-world"
            && f.status()?["ready"] == true,
        "復元が正常に完了しません"
    );
    f.check("offline backup, independent restore and portable export complete through the operation interface");
    Ok(sid)
}

fn confirm_restart(config: &bdsctl::config::Config) -> Result<()> {
    let mut config = config.clone();
    // Each previous operation has a known final receipt; avoid waiting for its cooldown.
    config.discord.cooldown_seconds = 0;
    let mut request = value!({"application_id":config.discord.application_id,"guild_id":config.discord.guild_id,"member":{"user":{"id":"3333333333333333333"},"roles":config.discord.allowed_roles},"type":2,"data":{"name":"restart"}});
    let (prompt, _) = bdsctl::discord::handle(&config, &request)?;
    let custom = prompt["data"]["components"][0]["components"][0]["custom_id"]
        .as_str()
        .context("再起動の確認がありません")?;
    request["type"] = value!(3);
    request["data"] = value!({"custom_id":custom});
    ensure!(
        bdsctl::discord::handle(&config, &request)?.1.is_some(),
        "再起動の確認が受理されません"
    );
    Ok(())
}

fn discord_revocation(f: &mut Fixture) -> Result<()> {
    let invocation = f.status()?["invocation"].clone();
    let commands = fs::read(f.data().join("worlds/commands.log"))?;
    for change in ["disabled", "user", "role"] {
        let mut receiver = f.config.clone();
        if change == "role" {
            receiver.discord.allowed_users.clear();
            receiver.discord.allowed_roles = vec!["4444444444444444444".into()];
        }
        confirm_restart(&receiver)?;
        let mut current = receiver.clone();
        match change {
            "disabled" => current.discord.enabled = false,
            "user" => current.discord.allowed_users = vec!["5555555555555555555".into()],
            "role" => current.discord.allowed_roles = vec!["5555555555555555555".into()],
            _ => unreachable!(),
        }
        let config = f.root.join("revoked-discord.toml");
        fs::write(&config, toml::to_string_pretty(&current)?)?;
        let rejected = command::output(cmd!(
            &f.binary,
            "--isolated-config",
            config,
            "discord-job",
            "restart"
        ))?;
        ensure!(
            !rejected.status.success() && rejected.stderr.contains("認可設定"),
            "{change}: 取り消した権限で再起動できました"
        );
        ensure!(
            f.status()?["invocation"] == invocation
                && fs::read(f.data().join("worlds/commands.log"))? == commands
                && json(&f.config.state().join("discord-outcome.json"))?["phase"] == "failed",
            "{change}: 認可拒否がBDSに影響したか、確定した結果がありません"
        );
    }
    f.check("root Discord jobs reject disabled or revoked user/role policies without touching BDS");
    Ok(())
}
fn copy_failures(f: &mut Fixture) -> Result<()> {
    let bin = f.root.join("copy-bin");
    fs::create_dir(&bin)?;
    std::os::unix::fs::symlink(std::env::current_exe()?, bin.join("rsync"))?;
    use std::os::unix::ffi::OsStringExt;
    let opaque = std::ffi::OsString::from_vec(vec![0xff]);
    let mut adapter = cmd!(bin.join("rsync"), opaque);
    adapter
        .env("BDS_XTASK_RSYNC_ROOT", &f.root)
        .env("BDS_XTASK_RSYNC_MODE", "fail");
    let rejected = command::output(adapter)?;
    ensure!(
        rejected.status.code() == Some(1) && rejected.stderr.contains("injected copy failure"),
        "rsync試験adapterが非UTF-8引数を受け取れません"
    );
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let mut c = f.ctl_command(&["backup"]);
    c.env("PATH", &path)
        .env("BDS_XTASK_RSYNC_ROOT", &f.root)
        .env("BDS_XTASK_RSYNC_MODE", "fail");
    ensure!(
        !command::output(c)?.status.success() && f.status()?["ready"] == true,
        "コピー失敗後に旧サーバーへ戻りません"
    );
    f.check("copy failure resumes the old BDS without changing live data");
    let mut c = f.ctl_command(&["backup"]);
    c.env("PATH", &path)
        .env("BDS_XTASK_RSYNC_ROOT", &f.root)
        .env("BDS_XTASK_RSYNC_MODE", "hold")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut process = c.spawn()?;
    wait(|| Ok(f.root.join("copy-entered").exists()), 5)?;
    process.kill()?;
    process.wait()?;
    f.fails(&["recover"])?;
    wait(|| Ok(f.root.join("copy-finished").exists()), 10)?;
    std::thread::sleep(Duration::from_millis(100));
    f.ctl(&["recover"])?;
    f.start()?;
    f.check("orphaned copy retains the operation lock until completion and is then cleaned");
    Ok(())
}

pub fn rsync_fixture() -> Result<()> {
    let root = std::env::var_os("BDS_XTASK_RSYNC_ROOT")
        .map(std::path::PathBuf::from)
        .context("試験用コピーの領域がありません")?;
    ensure!(
        root.starts_with("/var/lib")
            && root
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("bds-xtask-")),
        "試験領域が不正です"
    );
    if std::env::var("BDS_XTASK_RSYNC_MODE")?.as_str() == "fail" {
        anyhow::bail!("injected copy failure");
    }
    fs::write(root.join("copy-entered"), "")?;
    std::thread::sleep(Duration::from_secs(3));
    let status = std::process::Command::new("/usr/bin/rsync")
        .args(std::env::args_os().skip(1))
        .status()?;
    ensure!(status.success(), "rsyncが失敗しました");
    fs::write(root.join("copy-finished"), "")?;
    Ok(())
}
fn updates(f: &mut Fixture, sid: &str) -> Result<()> {
    let candidate = f.release("1.2.3.5", Some("no-listener"))?;
    fs::write(candidate.join("world_templates"), "invalid directory")?;
    f.updating("1.2.3.5", false)?;
    ensure!(
        f.status()?["ready"] == true && !f.config.state().join("rejected-release.json").exists(),
        "実行コピー準備だけの失敗を新版失敗としました"
    );
    fs::remove_file(candidate.join("world_templates"))?;
    fs::set_permissions(
        candidate.join("bedrock_server"),
        fs::Permissions::from_mode(0o644),
    )?;
    f.updating("1.2.3.5", false)?;
    ensure!(
        f.status()?["ready"] == true
            && !f.config.state().join("rejected-release.json").exists()
            && json(&f.config.state().join("pending-release.json"))?["id"] == "1.2.3.5",
        "未実行の候補を拒否しました"
    );
    fs::set_permissions(
        candidate.join("bedrock_server"),
        fs::Permissions::from_mode(0o755),
    )?;
    let engine = bdsctl::releases::working(&f.config, "1.2.3.5");
    if engine.join("bedrock_server").exists() {
        fs::set_permissions(
            engine.join("bedrock_server"),
            fs::Permissions::from_mode(0o755),
        )?;
    }
    f.check("preparation and pre-launch failures preserve the retryable candidate and old service");
    f.updating("1.2.3.5", false)?;
    ensure!(
        bdsctl::releases::current(&f.config)? == "1.2.3.4"
            && f.status()?["ready"] == true
            && fs::read_to_string(f.data().join("worlds/data"))? == "original-world"
            && json(&f.config.state().join("rejected-release.json"))?["id"] == "1.2.3.5",
        "新版の失敗を切り戻せません"
    );
    let invocation = f.status()?["invocation"].clone();
    let snapshots = f.snapshots()?;
    f.updating("1.2.3.5", true)?;
    ensure!(
        f.status()?["invocation"] == invocation && f.snapshots()? == snapshots,
        "失敗済みの版を自動再適用しました"
    );
    f.check("BDS startup failure rolls back data and binary and suppresses the rejected version");
    let observed = f.release("1.2.3.6", Some("uninspectable"))?;
    f.updating("1.2.3.6", false)?;
    ensure!(
        f.status()?["ready"] == true
            && json(&f.config.state().join("rejected-release.json"))?["id"] == "1.2.3.5"
            && json(&f.config.state().join("pending-release.json"))?["id"] == "1.2.3.6",
        "管理側の観測失敗を新版の失敗にしました"
    );
    fs::write(observed.join("mode"), "no-console")?;
    fs::write(
        bdsctl::releases::working(&f.config, "1.2.3.6").join("mode"),
        "no-console",
    )?;
    f.updating("1.2.3.6", false)?;
    ensure!(
        bdsctl::releases::current(&f.config)? == "1.2.3.4"
            && f.status()?["ready"] == true
            && fs::read_dir(&f.config.paths.diagnostics)?.next().is_some(),
        "応答しない新版から復帰しません"
    );
    f.check("observation failures remain retryable while missing console readiness rejects the BDS version");
    f.stop()?;
    let transaction = value!({"id":"simulated-interruption","kind":"maintenance","phase":"applying","old_release":"1.2.3.4","snapshot":sid,"was_active":true,"owner":99999999,"owner_start":"not-running","boot":util::boot()});
    save(&f.config.state().join("transaction.json"), &transaction)?;
    fs::write(f.data().join("worlds/data"), "interrupted-new-version")?;
    fs::remove_file(f.config.current())?;
    std::os::unix::fs::symlink("1.2.3.5", f.config.current())?;
    let override_dir = std::path::Path::new("/run/systemd/system").join(format!("{}.d", f.unit));
    fs::create_dir(&override_dir)?;
    fs::write(
        override_dir.join("recovery.conf"),
        format!(
            "[Service]\nExecStartPre=\nExecStartPre=+{} _delayed-start {} {}\n",
            std::env::current_exe()?.display(),
            f.binary.display(),
            f.config_path.display()
        ),
    )?;
    command::run(cmd!("systemctl", "daemon-reload"))?;
    f.start()?;
    ensure!(
        bdsctl::releases::current(&f.config)? == "1.2.3.4"
            && fs::read_to_string(f.data().join("worlds/data"))? == "original-world",
        "起動前の中断復旧に失敗しました"
    );
    fs::remove_dir_all(override_dir)?;
    command::run(cmd!("systemctl", "daemon-reload"))?;
    f.stop()?;
    save(&f.config.state().join("transaction.json"), &transaction)?;
    fs::remove_dir_all(f.data())?;
    f.ctl(&["recover"])?;
    ensure!(
        fs::read_to_string(f.data().join("worlds/data"))? == "original-world",
        "置換途中の中断から復旧できません"
    );
    f.start()?;
    f.check("slow pre-start recovery and half-replaced data restore through the same durable transaction");
    let existing = f.snapshots()?;
    let invocation = f.status()?["invocation"].clone();
    f.updating("1.2.3.4", true)?;
    f.updating("offline", false)?;
    ensure!(
        f.status()?["invocation"] == invocation && f.snapshots()? == existing,
        "版変更なしや取得失敗で停止しました"
    );
    f.release("1.2.3.7", None)?;
    f.updating("1.2.3.7", true)?;
    ensure!(
        bdsctl::releases::current(&f.config)? == "1.2.3.7" && f.status()?["ready"] == true,
        "毎時の新版適用が完了しません"
    );
    let invocation = f.status()?["invocation"].clone();
    let existing = f.snapshots()?;
    f.updating("1.2.3.7", true)?;
    f.updating("1.2.3.4", true)?;
    ensure!(
        f.status()?["invocation"] == invocation && f.snapshots()? == existing,
        "同一版の再起動またはダウングレードが発生しました"
    );
    f.check("hourly update applies only a new version and leaves unchanged/offline/older versions alone");
    {
        let _lock = util::Lock::acquire(&f.config.paths.store.join("maintenance.lock"), 0)?;
        let mut process = cmd!(f.helpers.join("auto_update"), &f.config_path, "1.2.3.7")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        std::thread::sleep(Duration::from_millis(200));
        ensure!(process.try_wait()?.is_none(), "定期処理が排他を待ちません");
        drop(_lock);
        ensure!(process.wait()?.success(), "排他後の再判定が失敗しました");
    }
    ensure!(
        f.status()?["invocation"] == invocation && f.snapshots()? == existing,
        "排他待ちの後に重複適用しました"
    );
    f.stop()?;
    f.release("1.2.3.8", None)?;
    f.updating("1.2.3.8", true)?;
    ensure!(
        f.prop("ActiveState")? == "inactive" && bdsctl::releases::current(&f.config)? == "1.2.3.7",
        "手動停止を解除しました"
    );
    f.ctl(&["daily"])?;
    ensure!(
        f.prop("ActiveState")? == "inactive" && bdsctl::releases::current(&f.config)? == "1.2.3.7",
        "日次が保留中の新版を適用しました"
    );
    f.check(
        "hourly workers honor locks and manual stops; daily backup never applies staged updates",
    );
    let before = f.snapshots()?;
    let success = fs::read(f.config.state().join("maintenance-success.json"))?;
    fs::write(f.work()?.join("mode"), "no-console")?;
    command::run(cmd!("systemctl", "reset-failed", &f.unit)).ok();
    command::output(cmd!("systemctl", "start", &f.unit))?;
    wait(|| Ok(f.prop("ActiveState")? == "failed"), 15)?;
    f.fails(&["daily"])?;
    f.fails(&["backup"])?;
    command::run(cmd!("systemctl", "reset-failed", &f.unit))?;
    f.fails(&["daily"])?;
    ensure!(
        f.snapshots()? == before
            && fs::read(f.config.state().join("maintenance-success.json"))? == success,
        "異常終了データで正常世代を置換・削除しました"
    );
    fs::remove_file(f.work()?.join("mode"))?;
    f.check("abnormal exit and reset-failed cannot publish healthy snapshots or prune normal generations");
    Ok(())
}
fn archives_and_init(f: &mut Fixture) -> Result<()> {
    let recovered = f.root.join("recovered");
    fs::create_dir(&recovered)?;
    let mut config = f.config.clone();
    let unit = format!("bds-xtask-restored-{}.service", &util::nonce()?[..8]);
    config.server.unit = unit.clone();
    for name in ["store", "releases", "runtime", "diagnostics", "discord"] {
        fs::create_dir(recovered.join(name))?;
    }
    config.paths.store = recovered.join("store");
    config.paths.releases = recovered.join("releases");
    config.paths.runtime = recovered.join("runtime");
    config.paths.diagnostics = recovered.join("diagnostics");
    config.paths.discord_state = recovered.join("discord");
    let file = f.root.join("restore.toml");
    fs::write(&file, toml::to_string_pretty(&config)?)?;
    let ctl = |args: &[&str]| {
        let mut c = cmd!(&f.binary, "--isolated-config", &file);
        c.args(args);
        command::run(c)
    };
    ctl(&[
        "import-package",
        f.root.join("snapshot.tar.zst").to_str().unwrap(),
    ])?;
    ensure!(
        fs::read_to_string(config.data().join("worlds/data"))? == "original-world"
            && bdsctl::releases::current(&config)? == "1.2.3.4"
            && config.data().join("behavior_packs/custom/empty").is_dir(),
        "災害復元の内容が違います"
    );
    let mut c = cmd!(
        &f.binary,
        "--isolated-config",
        &file,
        "import-package",
        f.root.join("snapshot.tar.zst")
    );
    ensure!(
        !command::output_with(&mut c, Duration::from_secs(90))?
            .status
            .success(),
        "既存データへ上書きしました"
    );
    for path in [&config.paths.runtime, &config.paths.diagnostics] {
        f.own(path)?;
    }
    let text = bdsctl::setup::units(&config, &f.binary, &file)?
        .remove(&unit)
        .unwrap();
    let fixture_root = f.root.clone();
    f.install_unit(&unit, &text, &fixture_root)?;
    command::run(cmd!("systemctl", "daemon-reload"))?;
    command::run(cmd!("systemctl", "start", &unit))?;
    ensure!(
        json(&config.paths.runtime.join("status.json"))?["ready"] == true,
        "取り込んだ版で起動できません"
    );
    command::run(cmd!("systemctl", "stop", &unit))?;
    f.check("portable archive restores exact BDS and independent world into a fresh install");
    let unpack = f.root.join("archive-unpack");
    fs::create_dir(&unpack)?;
    let mut command = cmd!("zstd", "-d", "-q", "-c", f.root.join("snapshot.tar.zst"));
    let compressed = command.stdout(Stdio::piped()).spawn()?;
    let mut child = compressed;
    let mut archive = tar::Archive::new(child.stdout.take().unwrap());
    archive.unpack(&unpack)?;
    ensure!(child.wait()?.success(), "展開に失敗しました");
    fs::write(unpack.join("data/worlds/data"), "tampered")?;
    let tampered = f.root.join("tampered.tar");
    // Use explicit members so the malicious/synthetic archives exercise the real importer.
    let mut tar = tar::Builder::new(fs::File::create(&tampered)?);
    for entry in fs::read_dir(&unpack)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            tar.append_dir_all(entry.file_name(), entry.path())?;
        } else {
            tar.append_path_with_name(entry.path(), entry.file_name())?;
        }
    }
    tar.finish()?;
    drop(tar);
    command::run(cmd!(
        "zstd",
        "-q",
        &tampered,
        "-o",
        f.root.join("tampered.tar.zst")
    ))?;
    fs::remove_dir_all(config.data())?;
    fs::remove_file(config.current())?;
    ensure!(
        !command::output(cmd!(
            &f.binary,
            "--isolated-config",
            &file,
            "import-package",
            f.root.join("tampered.tar.zst")
        ))?
        .status
        .success()
            && !config.data().exists(),
        "改変されたアーカイブを公開しました"
    );
    let unsafe_tar = f.root.join("unsafe.tar");
    let mut tar = tar::Builder::new(fs::File::create(&unsafe_tar)?);
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Symlink);
    header.set_size(0);
    header.set_mode(0o777);
    header.set_link_name("/etc/passwd")?;
    header.set_cksum();
    tar.append_data(&mut header, "data/escape", std::io::empty())?;
    tar.finish()?;
    drop(tar);
    command::run(cmd!(
        "zstd",
        "-q",
        &unsafe_tar,
        "-o",
        f.root.join("unsafe.tar.zst")
    ))?;
    ensure!(
        !command::output(cmd!(
            &f.binary,
            "--isolated-config",
            &file,
            "import-package",
            f.root.join("unsafe.tar.zst")
        ))?
        .status
        .success()
            && !config.data().exists(),
        "リンクを含むアーカイブを公開しました"
    );
    f.check("tampered and linked archives fail before data publication");
    let initialized = f.root.join("initialized");
    let mut config = f.config.clone();
    config.paths.store = initialized.join("store");
    config.paths.releases = initialized.join("releases");
    config.paths.runtime = initialized.join("runtime");
    config.paths.diagnostics = initialized.join("diagnostics");
    config.paths.discord_state = initialized.join("discord");
    let release = config.paths.releases.join("1.2.3.4");
    fs::create_dir_all(&release)?;
    fs::copy(f.helpers.join("fake_bds"), release.join("bedrock_server"))?;
    save(
        &release.join("release.json"),
        &value!({"id":"1.2.3.4","url":"fixture","sha256":"fixture"}),
    )?;
    fs::write(release.join("world_templates"), "invalid directory")?;
    let file = f.root.join("init.toml");
    fs::write(&file, toml::to_string_pretty(&config)?)?;
    ensure!(
        !command::output(cmd!(f.helpers.join("initialize"), &file, "1.2.3.4"))?
            .status
            .success(),
        "初期配置の異常を検出しません"
    );
    let marker = config.state().join("import.json");
    ensure!(
        marker.exists() && config.data().is_dir(),
        "中断記録がありません"
    );
    let preserved = config.data().join("worlds/preserved");
    fs::write(&preserved, "preserve edits")?;
    fs::remove_file(release.join("world_templates"))?;
    let mut bad = config.clone();
    bad.server.user = format!("bds-missing-{}", &util::nonce()?[..8]);
    fs::write(&file, toml::to_string_pretty(&bad)?)?;
    ensure!(
        !command::output(cmd!(f.helpers.join("initialize"), &file, "offline"))?
            .status
            .success()
            && marker.exists(),
        "所有者設定の中断記録が消えました"
    );
    fs::write(&file, toml::to_string_pretty(&config)?)?;
    command::run(cmd!(f.helpers.join("initialize"), &file, "offline"))?;
    ensure!(
        !marker.exists() && fs::read_to_string(&preserved)? == "preserve edits",
        "再開が準備済みデータを作り直しました"
    );
    let stage = config.paths.store.join(".import-interrupted");
    fs::rename(config.data(), &stage)?;
    fs::remove_file(config.current())?;
    let record = value!({"release":"1.2.3.4","stage":".import-interrupted"});
    save(&marker, &record)?;
    command::run(cmd!(&f.binary, "--isolated-config", &file, "recover"))?;
    save(&marker, &record)?;
    command::run(cmd!(&f.binary, "--isolated-config", &file, "recover"))?;
    fs::remove_file(config.current())?;
    ensure!(
        !command::output(cmd!(&f.binary, "--isolated-config", &file, "recover"))?
            .status
            .success()
            && !command::output(cmd!(&f.binary, "--isolated-config", &file, "init"))?
                .status
                .success()
            && fs::read_to_string(preserved)? == "preserve edits",
        "記録のないデータを自動採用・削除しました"
    );
    f.check(
        "initialization resumes publication/ownership interruptions without downloads or data loss",
    );
    Ok(())
}
fn stop_error(f: &mut Fixture) -> Result<()> {
    fs::write(f.work()?.join("mode"), "large-stop-output")?;
    f.start()?;
    let status = f.config.paths.runtime.join("status.json");
    let restarts = f.prop("NRestarts")?;
    fs::remove_file(&status)?;
    fs::create_dir(&status)?;
    f.ctl(&["console", "stop"])?;
    let result = wait(
        || Ok(f.prop("ActiveState")? == "failed" && f.prop("MainPID")? == "0"),
        10,
    );
    fs::remove_dir(&status)?;
    fs::remove_file(f.work()?.join("mode"))?;
    result?;
    std::thread::sleep(Duration::from_secs(2));
    ensure!(
        f.prop("ExecMainStatus")? == "78" && f.prop("NRestarts")? == restarts,
        "管理側の保存失敗をBDS異常として再試行しました"
    );
    f.check(
        "manager write failure stops retries and drains large stop output without forcing a kill",
    );
    Ok(())
}
