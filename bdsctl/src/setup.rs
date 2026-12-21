//! Installation is explicit: generating files never enables or starts a service.
use crate::{config::Config, util};
use anyhow::{Result, ensure};
use std::{collections::BTreeMap, fs, path::Path};
// One catalog drives generated definitions, status reporting and deployment guards.
const DISCORD_RECEIVER: &str = "bds-discord.service";
struct ScheduledJob {
    name: &'static str,
    command: &'static str,
    timer_definition: &'static str,
}
impl ScheduledJob {
    fn service(&self) -> String {
        format!("{}.service", self.name)
    }
    fn timer(&self) -> String {
        format!("{}.timer", self.name)
    }
}
const SCHEDULED_JOBS: &[ScheduledJob] = &[
    ScheduledJob {
        name: "bds-daily",
        command: "daily",
        timer_definition: r#"[Unit]
Description=Daily offline BDS backup
[Timer]
OnCalendar=*-*-* 04:30:00 Asia/Tokyo
AccuracySec=1s
Persistent=false
[Install]
WantedBy=timers.target
"#,
    },
    ScheduledJob {
        name: "bds-update",
        command: "auto-update",
        timer_definition: r#"[Unit]
Description=Check and install BDS updates hourly
[Timer]
OnCalendar=*-*-* *:00:00 Asia/Tokyo
RandomizedDelaySec=5m
AccuracySec=1s
Persistent=true
[Install]
WantedBy=timers.target
"#,
    },
];
pub(crate) fn job_units() -> impl Iterator<Item = String> {
    SCHEDULED_JOBS.iter().map(ScheduledJob::service).chain(
        crate::discord::Action::ALL
            .iter()
            .map(|action| action.unit()),
    )
}
pub(crate) fn timer_units() -> impl Iterator<Item = String> {
    SCHEDULED_JOBS.iter().map(ScheduledJob::timer)
}
pub(crate) fn background_units() -> impl Iterator<Item = String> {
    timer_units().chain(std::iter::once(DISCORD_RECEIVER.to_owned()))
}
fn quote(p: &Path) -> String {
    format!("\"{}\"", p.display())
}
fn managed_directory(key: &str, base: &Path, path: &Path, mode: u32) -> String {
    match path.strip_prefix(base) {
        Ok(relative) if !relative.as_os_str().is_empty() => {
            format!("{key}={}\n{key}Mode={mode:04o}\n", quote(relative))
        }
        _ => String::new(),
    }
}
pub fn units(c: &Config, binary: &Path, config: &Path) -> Result<BTreeMap<String, String>> {
    crate::config::valid_absolute(binary)?;
    crate::config::valid_absolute(config)?;
    let exec = format!(
        "{} {} {}",
        quote(binary),
        c.config_argument(),
        quote(config)
    );
    let manager_exit = crate::startup::PREVENT_RESTART_EXIT_STATUS;
    let runtime_directory = managed_directory(
        "RuntimeDirectory",
        Path::new("/run"),
        &c.paths.runtime,
        0o750,
    );
    let diagnostic_directory = managed_directory(
        "StateDirectory",
        Path::new("/var/lib"),
        &c.paths.diagnostics,
        0o700,
    );
    let discord_directory = managed_directory(
        "StateDirectory",
        Path::new("/var/lib"),
        &c.paths.discord_state,
        0o700,
    );
    let mut out = BTreeMap::new();
    let startup =
        c.server.port_wait_seconds + c.server.startup_seconds + c.server.stable_seconds + 15;
    let interval = 600.max((startup + c.server.restart_seconds) * c.server.start_limit as u64 + 60);
    out.insert(
        c.server.unit.clone(),
        format!(
            r#"[Unit]
Description=Minecraft Bedrock server
ConditionPathExists={}
Wants=network-online.target
After=network-online.target
StartLimitIntervalSec={interval}
StartLimitBurst={}

[Service]
Type=notify
NotifyAccess=main
User=bds
Group=bds
ExecStartPre=+{exec} start-check
ExecStart={exec} supervise
Restart=on-failure
RestartPreventExitStatus={manager_exit}
RestartSec={}
TimeoutStartSec=infinity
TimeoutStopSec=infinity
KillMode=mixed
SendSIGKILL=no
{runtime_directory}RuntimeDirectoryPreserve=yes
{diagnostic_directory}UMask=0027
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
ReadWritePaths={} {} {}

[Install]
WantedBy=multi-user.target
"#,
            format_args!("!{}", crate::admin::mode_path(c).display()),
            c.server.start_limit,
            c.server.restart_seconds,
            quote(&c.paths.store),
            quote(&c.paths.runtime),
            quote(&c.paths.diagnostics)
        ),
    );
    for (name, command) in SCHEDULED_JOBS
        .iter()
        .map(|job| (job.service(), job.command.to_owned()))
        .chain(
            crate::discord::Action::ALL
                .iter()
                .copied()
                .map(|action| (action.unit(), format!("discord-job {action}"))),
        )
    {
        out.insert(
            name,
            format!(
                r#"[Unit]
Description=BDS {command}
Wants=network-online.target
After=network-online.target

[Service]
Type=oneshot
ExecStart={exec} {command}
TimeoutStartSec=infinity
TimeoutStopSec=infinity
KillMode=control-group
SendSIGKILL=no
Nice=10
CPUWeight=20
IOWeight=20
UMask=0077
"#
            ),
        );
    }
    for job in SCHEDULED_JOBS {
        out.insert(job.timer(), job.timer_definition.into());
    }
    out.insert(
        DISCORD_RECEIVER.into(),
        format!(
            r#"[Unit]
Description=BDS Discord HTTP interactions
Wants=network-online.target
After=network-online.target
StartLimitIntervalSec=600
StartLimitBurst=3
[Service]
Type=notify
User=bds-discord
Group=bds-discord
ExecStart={exec} discord
Restart=on-failure
RestartSec=10
TimeoutStartSec=30
{discord_directory}UMask=0077
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
RestrictSUIDSGID=yes
ReadWritePaths={}
[Install]
WantedBy=multi-user.target
"#,
            quote(&c.paths.discord_state)
        ),
    );
    let allowed_units = crate::discord::Action::ALL
        .iter()
        .map(|action| format!("action.lookup('unit') === '{}'", action.unit()))
        .collect::<Vec<_>>()
        .join(" || ");
    out.insert("50-bds-discord.rules".into(), format!(r#"// Only the two fixed root jobs may be started by the Discord receiver.
polkit.addRule(function(action, subject) {{
  if (subject.user === 'bds-discord' && action.id === 'org.freedesktop.systemd1.manage-units' && action.lookup('verb') === 'start' && ({allowed_units})) return polkit.Result.YES;
}});
"#));
    out.insert(
        "bds-alert@.service".into(),
        format!(
            r#"[Unit]
Description=BDS failure notification
[Service]
Type=oneshot
ExecStart={exec} notify-failure %i
TimeoutStartSec=25
UMask=0077
"#
        ),
    );
    for (name, text) in out.iter_mut() {
        if name.ends_with(".service") && name != "bds-alert@.service" {
            *text = text.replacen("[Unit]\n", "[Unit]\nOnFailure=bds-alert@%n.service\n", 1);
        }
    }
    for text in out.values_mut() {
        *text = text.replace(
            "User=bds\nGroup=bds\n",
            &format!("User={}\nGroup={}\n", c.server.user, c.server.user),
        );
    }
    Ok(out)
}
pub fn generate(c: &Config, binary: &Path, config: &Path, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest)?;
    for (name, contents) in units(c, binary, config)? {
        util::atomic(&dest.join(name), contents.as_bytes(), 0o644)?;
    }
    Ok(())
}
pub fn directories(c: &Config) -> Result<()> {
    util::root()?;
    for user in [c.server.user.as_str(), "bds-discord"] {
        let exists = std::process::Command::new("id")
            .args(["-u", user])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()?
            .success();
        if !exists {
            util::run(
                "useradd",
                &[
                    "--system",
                    "--user-group",
                    "--no-create-home",
                    "--shell",
                    "/usr/sbin/nologin",
                    user,
                ],
            )?;
        }
    }
    if !std::process::Command::new("getent")
        .args(["group", "bds-notify"])
        .stdout(std::process::Stdio::null())
        .status()?
        .success()
    {
        util::run("groupadd", &["--system", "bds-notify"])?;
    }
    for user in [c.server.user.as_str(), "bds-discord"] {
        util::run("usermod", &["-a", "-G", "bds-notify", user])?;
    }
    for p in [
        &c.paths.store,
        &c.paths.releases,
        &c.state(),
        &c.snapshots(),
        &c.paths.runtime,
        &c.paths.discord_state,
        &c.paths.diagnostics,
    ] {
        fs::create_dir_all(p)?;
    }
    util::chmod(&c.paths.store, 0o755)?;
    util::chmod(&c.state(), 0o755)?;
    util::chmod(&c.snapshots(), 0o700)?;
    let bds_owner = format!("{}:{}", c.server.user, c.server.user);
    for (p, owner) in [
        (&c.paths.runtime, bds_owner.as_str()),
        (&c.paths.diagnostics, bds_owner.as_str()),
        (&c.paths.discord_state, "bds-discord:bds-discord"),
    ] {
        util::run("chown", &[owner, p.to_str().unwrap()])?;
        util::chmod(p, 0o700)?;
    }
    ensure!(
        std::process::Command::new("rsync")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .status()?
            .success(),
        "rsyncが必要です"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn custom_layout_cannot_claim_default_state_directories() {
        let mut c = Config::default();
        c.server.user = "bds-audit".into();
        c.server.unit = "bds-audit.service".into();
        c.paths.runtime = "/run/bds-audit".into();
        c.paths.diagnostics = "/var/lib/bds-audit-diagnostics".into();
        c.validate().unwrap();
        let generated = units(
            &c,
            Path::new("/usr/local/bin/bdsctl"),
            Path::new("/etc/bds/config.toml"),
        )
        .unwrap();
        let service = &generated[&c.server.unit];
        assert!(service.contains("\nRuntimeDirectory=\"bds-audit\"\n"));
        assert!(service.contains("\nStateDirectory=\"bds-audit-diagnostics\"\n"));
        assert!(!service.contains("\nRuntimeDirectory=\"bds\"\n"));
        assert!(!service.contains("\nStateDirectory=\"bds-supervisor\"\n"));
        c.paths.runtime = "/srv/bds-test-runtime".into();
        c.paths.diagnostics = "/srv/bds-test-diagnostics".into();
        c.paths.discord_state = "/srv/bds-test-discord".into();
        let generated = units(
            &c,
            Path::new("/usr/local/bin/bdsctl"),
            Path::new("/etc/bds/config.toml"),
        )
        .unwrap();
        assert!(!generated[&c.server.unit].contains("\nRuntimeDirectory="));
        assert!(!generated[&c.server.unit].contains("\nStateDirectory="));
        assert!(!generated["bds-discord.service"].contains("\nStateDirectory="));
    }
}
