mod fixture;
mod linux;
mod network;
mod network_config;
mod real;
pub fn linux(binary: &std::path::Path, fixtures: &std::path::Path) -> anyhow::Result<()> {
    linux::run(binary, fixtures)?;
    network::run_all()
}
pub fn real_bds(binary: &std::path::Path, archive: Option<&std::path::Path>) -> anyhow::Result<()> {
    real::run(binary, archive)
}
pub fn network(args: &[String]) -> anyhow::Result<()> {
    network::inside(args)
}

pub fn rsync_fixture() -> anyhow::Result<()> {
    linux::rsync_fixture()
}

pub fn mock() -> anyhow::Result<()> {
    network_config::mock()
}
