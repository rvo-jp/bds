mod fixture;
mod linux;
mod network;
mod network_config;
mod real;
pub fn linux(binary: &std::path::Path, fixtures: &std::path::Path) -> anyhow::Result<()> {
    linux::run(binary, fixtures)?;
    network::run_all(binary)
}
pub fn real_bds(binary: &std::path::Path, archive: Option<&std::path::Path>) -> anyhow::Result<()> {
    real::run(binary, archive)
}
// Fixture adapters are private invocations of this executable, never normal xtask commands.
pub fn helper() -> Option<anyhow::Result<()>> {
    let mut arguments = std::env::args_os();
    let program = arguments.next();
    let name = program
        .as_deref()
        .and_then(|p| std::path::Path::new(p).file_name());
    if std::env::var_os("BDS_XTASK_MOCK_ROOT").is_some()
        && name.is_some_and(|n| {
            ["nft", "logger", "systemctl", "sudo", "sudoedit", "ufw"]
                .iter()
                .any(|v| n == *v)
        })
    {
        return Some(network_config::mock());
    }
    if name.is_some_and(|n| n == "rsync") {
        return Some(linux::rsync_fixture());
    }
    // rsync owns opaque OS filenames; only text-based fixture commands parse String arguments.
    match arguments
        .next()
        .as_deref()
        .and_then(std::ffi::OsStr::to_str)
    {
        Some("_network") => Some(network::inside(
            &std::env::args().skip(2).collect::<Vec<_>>(),
        )),
        Some("_delayed-start") => {
            Some(delayed_start(&std::env::args().skip(1).collect::<Vec<_>>()))
        }
        _ => None,
    }
}
fn delayed_start(args: &[String]) -> anyhow::Result<()> {
    use crate::command::cmd;
    use std::{os::unix::process::CommandExt, time::Duration};
    anyhow::ensure!(args.len() == 3, "_delayed-start BDSCTL CONFIG");
    std::thread::sleep(Duration::from_secs(21));
    Err(cmd!(&args[1], "--isolated-config", &args[2], "start-check")
        .exec()
        .into())
}
