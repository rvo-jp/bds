//! Bounded local processes and temporary workspaces. Nothing here is shipped to the VPS.
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

pub fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}
pub fn temporary(prefix: &str) -> Result<bdsctl::util::CleanupDir> {
    temporary_in(&std::env::temp_dir(), prefix)
}
pub fn temporary_in(parent: &Path, prefix: &str) -> Result<bdsctl::util::CleanupDir> {
    let path = parent.join(format!("{prefix}{}", bdsctl::util::nonce()?));
    fs::create_dir(&path)?;
    Ok(bdsctl::util::CleanupDir(path))
}
pub struct Output {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}
pub fn output(mut command: Command) -> Result<Output> {
    output_with(&mut command, Duration::from_secs(240))
}
pub fn output_with(command: &mut Command, timeout: Duration) -> Result<Output> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| {
            format!(
                "{}を起動できません",
                command.get_program().to_string_lossy()
            )
        })?;
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let out = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).map(|_| bytes)
    });
    let err = thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).map(|_| bytes)
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!(
                "{}が期限を超えました",
                command.get_program().to_string_lossy()
            );
        }
        thread::sleep(Duration::from_millis(20));
    };
    let stdout = out
        .join()
        .map_err(|_| anyhow::anyhow!("stdout読込に失敗しました"))??;
    let stderr = err
        .join()
        .map_err(|_| anyhow::anyhow!("stderr読込に失敗しました"))??;
    Ok(Output {
        status,
        stdout: String::from_utf8_lossy(&stdout).into(),
        stderr: String::from_utf8_lossy(&stderr).into(),
    })
}
pub fn run(command: Command) -> Result<String> {
    run_with(command, Duration::from_secs(240))
}
pub fn run_with(mut command: Command, timeout: Duration) -> Result<String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let result = output_with(&mut command, timeout)?;
    ensure!(
        result.status.success(),
        "{program}が失敗しました: {}\n{}",
        result.stdout,
        result.stderr
    );
    Ok(result.stdout.trim().into())
}
macro_rules! cmd {
    ($program:expr $(,)?) => { std::process::Command::new($program) };
    ($program:expr, $($arg:expr),+ $(,)?) => {{ let mut command = std::process::Command::new($program); $(command.arg($arg);)+ command }};
}
pub(crate) use cmd;
