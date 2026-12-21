mod acceptance;
mod command;
mod discord;
mod distribution;
use anyhow::{Context, Result, bail, ensure};
use bdsctl::bundle::InstallAction;
use command::{cmd, root};
use std::path::Path;
fn main() {
    if let Err(error) = run() {
        eprintln!("xtask: {error:#}");
        std::process::exit(command::exit_code());
    }
}
fn run() -> Result<()> {
    if let Some(result) = acceptance::helper() {
        return result;
    }
    let _interrupts = command::interrupts()?;
    let args: Vec<_> = std::env::args().skip(1).collect();
    let Some(action) = args.first().map(String::as_str) else {
        help();
        return Ok(());
    };
    let value = |index: usize| {
        args.get(index)
            .map(String::as_str)
            .context("引数が不足しています")
    };
    match action {
        "--help" | "help" => help(),
        "check" => {
            ensure!(args.len() == 1, "checkに引数は不要です");
            for arguments in [
                vec!["fmt", "--all", "--check"],
                vec![
                    "clippy",
                    "--locked",
                    "--workspace",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                ],
                vec!["test", "--locked", "--workspace"],
                vec!["build", "--locked", "--package", "xtask", "--examples"],
            ] {
                let mut c = cmd!("cargo");
                c.current_dir(root()).args(arguments);
                println!("{}", command::run(c)?);
            }
        }
        "register-commands" => {
            ensure!(args.len() == 2, "register-commands CONFIG");
            discord::register(Path::new(value(1)?))?;
        }
        "package" => {
            ensure!(args.len() <= 3, "package [OUTPUT_DIR [BINARY]]");
            let output = root().join(args.get(1).map(String::as_str).unwrap_or("dist"));
            let binary = root().join(
                args.get(2)
                    .map(String::as_str)
                    .unwrap_or("target/x86_64-unknown-linux-musl/release/bdsctl"),
            );
            distribution::package(&output, &binary)?;
        }
        "stage" => {
            ensure!(
                (2..=4).contains(&args.len()),
                "stage SSH_HOST [COMMIT [RELEASE_TAG]]"
            );
            distribution::stage(
                value(1)?,
                args.get(2).map(String::as_str).unwrap_or("HEAD"),
                args.get(3).map(String::as_str),
            )?;
        }
        "install" | "resume" => {
            ensure!(args.len() == 4, "{action} SSH_HOST BUNDLE_DIR COMMIT");
            distribution::apply(
                value(1)?,
                value(2)?,
                value(3)?,
                if action == "install" {
                    InstallAction::Install
                } else {
                    InstallAction::Resume
                },
            )?;
        }
        "deploy" => match args.len() {
            2 | 3 => {
                distribution::deploy(value(1)?, args.get(2).map(String::as_str).unwrap_or("HEAD"))?
            }
            4 => distribution::apply(value(1)?, value(2)?, value(3)?, InstallAction::Upgrade)?,
            _ => bail!("deploy SSH_HOST [COMMIT] または deploy SSH_HOST BUNDLE_DIR COMMIT"),
        },
        "test-linux" => {
            ensure!(args.len() == 3, "test-linux BDSCTL FIXTURES_DIRECTORY");
            acceptance::linux(Path::new(value(1)?), Path::new(value(2)?))?;
        }
        "test-bds" => {
            ensure!(
                (2..=3).contains(&args.len()),
                "test-bds BDSCTL [OFFICIAL_ZIP]"
            );
            acceptance::real_bds(Path::new(value(1)?), args.get(2).map(Path::new))?;
        }
        _ => bail!("不明なxtask: {action}"),
    }
    Ok(())
}
fn help() {
    println!(
        "cargo xtask COMMAND\n\ncheck\nregister-commands CONFIG\npackage [OUTPUT_DIR [BINARY]]\nstage SSH_HOST [COMMIT [RELEASE_TAG]]\ninstall SSH_HOST BUNDLE_DIR COMMIT\nresume SSH_HOST BUNDLE_DIR COMMIT\ndeploy SSH_HOST [COMMIT]\ndeploy SSH_HOST BUNDLE_DIR COMMIT\ntest-linux BDSCTL FIXTURES_DIRECTORY\ntest-bds BDSCTL [OFFICIAL_ZIP]\n\nローカル・CI専用。stageは転送のみ、deployはサーバーの停止と更新を行います。"
    );
}
