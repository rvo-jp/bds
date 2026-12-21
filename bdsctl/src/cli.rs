use crate::{
    admin, archive, config::Config, discord, operations, setup, snapshots, supervisor, util,
};
use anyhow::{Context, Result, bail};
use std::path::Path;
pub fn run() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args[0] == "--help" {
        println!(
            "bdsctl [--config /etc/bds/config.toml] COMMAND\n--default-config（既定設定を表示）\n\nstatus | status-json | network-check | inventory | maintenance-begin | maintenance-end | console TEXT | backup | daily | restart | reboot | update | retry-update | check-update | auto-update\nsnapshots | verify ID | protect ID | unprotect ID | restore ID | export ID FILE\ninit | import-package FILE | recover | supervise | discord\nprepare-directories | generate-units DIR [BINARY]\nbundle-check BUNDLE COMMIT | install-bundle BUNDLE COMMIT | upgrade-bundle BUNDLE COMMIT | resume-bundle BUNDLE COMMIT\n\n破壊を伴う操作・インストール操作はroot専用です。コマンドを省略すると何も変更しません。"
        );
        return Ok(());
    }
    if args[0] == "--version" {
        println!(
            "bdsctl {} ({})",
            env!("CARGO_PKG_VERSION"),
            option_env!("BDS_COMMIT").unwrap_or("development")
        );
        return Ok(());
    }
    if args[0] == "--default-config" {
        anyhow::ensure!(args.len() == 1, "--default-configに引数は不要です");
        print!("{}", Config::default_settings()?);
        return Ok(());
    }
    let install = args[0].parse::<crate::bundle::InstallAction>().ok();
    if args[0] == "bundle-check" || install.is_some() {
        anyhow::ensure!(args.len() == 3, "COMMAND BUNDLE COMMIT");
        let bundle = Path::new(&args[1]);
        match install {
            None => {
                let checked = crate::installation::check(bundle, &args[2])?;
                println!("{}", serde_json::to_string(&checked.info)?);
            }
            Some(crate::bundle::InstallAction::Install) => {
                crate::installation::install(bundle, &args[2])?
            }
            Some(crate::bundle::InstallAction::Upgrade) => {
                crate::installation::upgrade(bundle, &args[2])?
            }
            Some(crate::bundle::InstallAction::Resume) => {
                crate::installation::resume(bundle, &args[2])?
            }
        }
        return Ok(());
    }
    let isolated = args[0] == "--isolated-config";
    let config = if matches!(args[0].as_str(), "--config" | "--isolated-config") {
        if args.len() < 3 {
            bail!("設定パスとコマンドが必要です")
        }
        let path = args.remove(1);
        args.remove(0);
        path
    } else {
        "/etc/bds/config.toml".into()
    };
    let c = if isolated {
        Config::load_isolated(Path::new(&config))?
    } else {
        Config::load(Path::new(&config))?
    };
    let command = args.remove(0);
    let arity = match command.as_str() {
        "console" => None,
        "generate-units" => None,
        "verify" | "protect" | "unprotect" | "restore" | "discord-job" | "notify-failure" => {
            Some(1)
        }
        "export" => Some(2),
        "import-package" => Some(1),
        _ => Some(0),
    };
    if let Some(n) = arity {
        anyhow::ensure!(args.len() == n, "引数の数が不正です");
    } else if command == "generate-units" {
        anyhow::ensure!(
            (1..=2).contains(&args.len()),
            "出力先と、省略可能なバイナリパスを指定してください"
        );
    } else {
        anyhow::ensure!(!args.is_empty(), "コンソールコマンドが必要です");
    }
    let value = |index: usize| -> Result<&str> {
        args.get(index)
            .map(String::as_str)
            .context("引数が不足しています")
    };
    match command.as_str() {
        "status" => {
            util::root()?;
            admin::status(&c)?;
        }
        "network-check" => {
            util::root()?;
            crate::network::preflight(&c)?;
        }
        "status-json" => {
            println!(
                "{}",
                serde_json::to_string_pretty(&supervisor::status(&c)?)?
            );
        }
        "console" => {
            util::root()?;
            supervisor::command(&c, &args.join(" "))?
        }
        "snapshots" => {
            util::root()?;
            for s in snapshots::list(&c)? {
                println!("{}", admin::snapshot_line(&s));
            }
        }
        "verify" => {
            util::root()?;
            let s = snapshots::verify(&c, value(0)?)?;
            println!("{}: {} files verified", s.id, s.files.len())
        }
        "protect" | "unprotect" => {
            util::root()?;
            operations::protect(&c, value(0)?, command == "protect")?
        }
        "export" => {
            util::root()?;
            archive::export(&c, value(0)?, Path::new(value(1)?))?
        }
        "supervise" => supervisor::run(&c)?,
        "discord" => discord::serve(&c)?,
        "generate-units" => setup::generate(
            &c,
            Path::new(
                args.get(1)
                    .map(String::as_str)
                    .unwrap_or("/usr/local/bin/bdsctl"),
            ),
            Path::new(&config),
            Path::new(value(0)?),
        )?,
        command => {
            util::root()?;
            match command {
                "prepare-directories" => setup::directories(&c)?,
                "notify-failure" => {
                    crate::config::identifier(value(0)?)?;
                    util::webhook(
                        &c.paths.webhook_file,
                        &format!(
                            "サーバー管理処理 {} が失敗しました。サービス状態と診断記録を確認してください。",
                            value(0)?
                        ),
                    )?;
                }
                "maintenance-begin" => admin::begin(&c)?,
                "maintenance-end" => admin::end(&c)?,
                "inventory" => admin::inventory(&c)?,
                "start-check" => operations::start_check(&c)?,
                "import-package" => archive::import(&c, Path::new(value(0)?))?,
                "recover" => operations::recover(&c)?,
                "init" => operations::init(&c)?,
                "backup" => {
                    operations::backup(&c)?;
                }
                "daily" => {
                    operations::daily(&c)?;
                }
                "update" | "retry-update" => {
                    println!("{}", operations::update(&c, command == "retry-update")?);
                }
                "auto-update" => {
                    println!("{}", operations::auto_update(&c)?);
                }
                "check-update" => {
                    println!("{}", operations::check(&c)?);
                }
                "restart" => operations::restart(&c)?,
                "reboot" => operations::reboot(&c)?,
                "restore" => operations::restore(&c, value(0)?)?,
                "discord-job" => discord::execute(&c, value(0)?)?,
                _ => bail!("不明なコマンドです: {command}"),
            }
        }
    }
    Ok(())
}
