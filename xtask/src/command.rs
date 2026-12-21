//! Bounded local processes and temporary workspaces. Nothing here is shipped to the VPS.
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::Read,
    os::{fd::AsRawFd, unix::process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::atomic::{AtomicI32, Ordering},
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
// Install once around normal xtask execution, never around fixture adapters.
static INTERRUPTED: AtomicI32 = AtomicI32::new(0);
extern "C" fn interrupt(signal: libc::c_int) {
    INTERRUPTED.store(signal, Ordering::Relaxed);
}
pub struct Interrupts(Vec<(libc::c_int, libc::sigaction)>);
pub fn interrupts() -> Result<Interrupts> {
    let mut installed = Interrupts(Vec::new());
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = interrupt as *const () as usize;
        unsafe {
            libc::sigemptyset(&mut action.sa_mask);
        }
        let mut previous = unsafe { std::mem::zeroed() };
        ensure!(
            unsafe { libc::sigaction(signal, &action, &mut previous) } == 0,
            "中断通知を設定できません: {}",
            std::io::Error::last_os_error()
        );
        installed.0.push((signal, previous));
    }
    Ok(installed)
}
impl Drop for Interrupts {
    fn drop(&mut self) {
        for (signal, previous) in self.0.iter().rev() {
            unsafe {
                libc::sigaction(*signal, previous, std::ptr::null_mut());
            }
        }
    }
}
pub fn exit_code() -> i32 {
    let signal = INTERRUPTED.load(Ordering::Relaxed);
    if signal == 0 { 1 } else { 128 + signal }
}

struct Running {
    child: Child,
    reaped: bool,
}
impl Drop for Running {
    fn drop(&mut self) {
        if !self.reaped {
            // The direct child stays unreaped until both pipes close, reserving its PID/PGID.
            unsafe {
                libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL);
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
struct Pipe<R> {
    reader: R,
    open: bool,
    bytes: Vec<u8>,
}
impl<R: Read + AsRawFd> Pipe<R> {
    fn new(reader: R) -> Result<Self> {
        let fd = reader.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        ensure!(
            flags >= 0 && unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } >= 0,
            "コマンド出力を非同期にできません"
        );
        Ok(Self {
            reader,
            open: true,
            bytes: Vec::new(),
        })
    }
    fn drain(&mut self) -> Result<()> {
        if !self.open {
            return Ok(());
        }
        // Bound each drain so continuously readable output cannot starve the deadline.
        for _ in 0..16 {
            let mut buffer = [0; 8192];
            match self.reader.read(&mut buffer) {
                Ok(0) => {
                    self.open = false;
                    break;
                }
                Ok(n) => self.bytes.extend_from_slice(&buffer[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
    fn pollfd(&self) -> libc::pollfd {
        libc::pollfd {
            fd: if self.open {
                self.reader.as_raw_fd()
            } else {
                -1
            },
            events: libc::POLLIN,
            revents: 0,
        }
    }
}
pub fn output_with(command: &mut Command, timeout: Duration) -> Result<Output> {
    execute(command, timeout, true)
}
/// Best-effort resource removal must still run after normal work was cancelled.
/// It keeps the same finite deadline and owned process-group cleanup.
pub fn cleanup(mut command: Command) -> Result<Output> {
    execute(&mut command, Duration::from_secs(240), false)
}
fn execute(command: &mut Command, timeout: Duration, cancellable: bool) -> Result<Output> {
    let check_interruption = || {
        ensure!(
            !cancellable || INTERRUPTED.load(Ordering::Relaxed) == 0,
            "停止要求によりコマンドを中断しました"
        );
        Ok::<(), anyhow::Error>(())
    };
    check_interruption()?;
    let deadline = Instant::now() + timeout;
    let child = command
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| {
            format!(
                "{}を起動できません",
                command.get_program().to_string_lossy()
            )
        })?;
    let mut running = Running {
        child,
        reaped: false,
    };
    let mut stdout = Pipe::new(running.child.stdout.take().unwrap())?;
    let mut stderr = Pipe::new(running.child.stderr.take().unwrap())?;
    loop {
        check_interruption()?;
        ensure!(
            Instant::now() < deadline,
            "{}が期限を超えました",
            command.get_program().to_string_lossy()
        );
        stdout.drain()?;
        stderr.drain()?;
        if !stdout.open
            && !stderr.open
            && let Some(status) = running.child.try_wait()?
        {
            running.reaped = true;
            return Ok(Output {
                status,
                stdout: String::from_utf8_lossy(&stdout.bytes).into(),
                stderr: String::from_utf8_lossy(&stderr.bytes).into(),
            });
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let millis = remaining.as_millis().saturating_add(1).min(20) as i32;
        let mut fds = [stdout.pollfd(), stderr.pollfd()];
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, millis) } < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        }
    }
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
    ($program:expr $(,)?) => {{
        let mut command = std::process::Command::new($program);
        command.stdin(std::process::Stdio::null());
        command
    }};
    ($program:expr, $($arg:expr),+ $(,)?) => {{
        let mut command = $crate::command::cmd!($program);
        $(command.arg($arg);)+
        command
    }};
}
pub(crate) use cmd;

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, thread};

    fn fixture(mode: &str, marker: &Path) -> Command {
        let mut command = cmd!(std::env::current_exe().unwrap());
        command
            .args([
                "--ignored",
                "--exact",
                "command::tests::child_fixture",
                "--nocapture",
            ])
            .env("BDS_COMMAND_FIXTURE", mode)
            .env("BDS_COMMAND_MARKER", marker);
        command
    }
    #[test]
    #[ignore = "subprocess fixture for command lifetime tests"]
    fn child_fixture() {
        let mode = std::env::var("BDS_COMMAND_FIXTURE").unwrap();
        let marker = PathBuf::from(std::env::var_os("BDS_COMMAND_MARKER").unwrap());
        match mode.as_str() {
            "inherited-pipe" => {
                // Deliberately leave a descendant holding both pipes after this process exits.
                #[allow(clippy::zombie_processes)]
                let _descendant = fixture("heartbeat", &marker).spawn().unwrap();
            }
            "heartbeat" => {
                for n in 0..500 {
                    fs::write(&marker, n.to_string()).unwrap();
                    thread::sleep(Duration::from_millis(10));
                }
            }
            "output" => {
                for _ in 0..32 {
                    std::io::stdout().write_all(&[b'o'; 8192]).unwrap();
                    std::io::stderr().write_all(&[b'e'; 8192]).unwrap();
                }
                std::io::stdout().write_all(&[0xff]).unwrap();
                std::process::exit(7);
            }
            "wait" | "closed-pipes" | "stream" => {
                fs::write(&marker, std::process::id().to_string()).unwrap();
                if mode == "closed-pipes" {
                    unsafe {
                        libc::close(1);
                        libc::close(2);
                    }
                }
                if mode == "stream" {
                    for _ in 0..5000 {
                        std::io::stdout().write_all(&[b'x'; 8192]).unwrap();
                        thread::sleep(Duration::from_millis(1));
                    }
                } else {
                    thread::sleep(Duration::from_secs(5));
                }
            }
            "cleanup" => fs::write(marker.with_extension("cleaned"), "removed").unwrap(),
            "input" => {
                let mut input = String::new();
                std::io::stdin().read_to_string(&mut input).unwrap();
                fs::write(&marker, input).unwrap();
            }
            "cancel-owner" => {
                let _interrupts = interrupts().unwrap();
                fs::write(
                    marker.with_extension("owner"),
                    std::process::id().to_string(),
                )
                .unwrap();
                let result =
                    output_with(&mut fixture("heartbeat", &marker), Duration::from_secs(5));
                assert!(result.is_err());
                let blocked = marker.with_extension("blocked");
                assert!(output(fixture("input", &blocked)).is_err());
                assert!(!blocked.exists());
                assert!(
                    cleanup(fixture("cleanup", &marker))
                        .unwrap()
                        .status
                        .success()
                );
                std::process::exit(exit_code());
            }
            _ => panic!("unknown fixture"),
        }
    }
    #[test]
    fn deadline_covers_pipes_inherited_after_the_direct_child_exits() {
        let work = temporary("bds-command-test-").unwrap();
        let marker = work.0.join("heartbeat");
        let start = Instant::now();
        let result = output_with(
            &mut fixture("inherited-pipe", &marker),
            Duration::from_secs(1),
        );
        assert!(result.is_err(), "inherited output must obey the deadline");
        assert!(start.elapsed() < Duration::from_secs(3));
        let previous = fs::read(&marker).unwrap();
        thread::sleep(Duration::from_millis(80));
        assert_eq!(
            fs::read(marker).unwrap(),
            previous,
            "descendant still writes after cancellation"
        );
    }
    #[test]
    fn captures_both_streams_and_preserves_failure_and_non_utf8_output() {
        let work = temporary("bds-command-test-").unwrap();
        let result = output(fixture("output", &work.0.join("unused"))).unwrap();
        assert_eq!(result.status.code(), Some(7));
        assert!(result.stdout.contains(&"o".repeat(32 * 8192)));
        assert!(result.stdout.contains('\u{fffd}'));
        assert_eq!(result.stderr, "e".repeat(32 * 8192));
    }
    #[test]
    fn deadline_reaps_running_children_with_open_closed_or_busy_pipes() {
        for mode in ["wait", "closed-pipes", "stream"] {
            let work = temporary("bds-command-test-").unwrap();
            let marker = work.0.join("pid");
            let result = output_with(&mut fixture(mode, &marker), Duration::from_secs(1));
            assert!(result.is_err());
            let pid = fs::read_to_string(marker).unwrap().parse::<i32>().unwrap();
            assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ESRCH)
            );
        }
    }
    #[test]
    fn finite_commands_default_to_eof_but_accept_explicit_stdin() {
        let work = temporary("bds-command-test-").unwrap();
        let marker = work.0.join("input");
        assert!(output(fixture("input", &marker)).unwrap().status.success());
        assert_eq!(fs::read_to_string(&marker).unwrap(), "");
        let source = work.0.join("source");
        fs::write(&source, "explicit input").unwrap();
        let mut command = fixture("input", &marker);
        command.stdin(Stdio::from(fs::File::open(source).unwrap()));
        assert!(output(command).unwrap().status.success());
        assert_eq!(fs::read_to_string(marker).unwrap(), "explicit input");
    }
    #[test]
    fn interruption_cancels_the_owned_process_group() {
        let work = temporary("bds-command-test-").unwrap();
        let marker = work.0.join("heartbeat");
        let mut command = fixture("cancel-owner", &marker);
        let result = thread::spawn(move || output_with(&mut command, Duration::from_secs(8)));
        let deadline = Instant::now() + Duration::from_secs(3);
        while !marker.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let pid = fs::read_to_string(marker.with_extension("owner"))
            .unwrap()
            .parse::<i32>()
            .unwrap();
        assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
        assert_eq!(result.join().unwrap().unwrap().status.code(), Some(130));
        assert_eq!(
            fs::read_to_string(marker.with_extension("cleaned")).unwrap(),
            "removed"
        );
        let previous = fs::read(&marker).unwrap();
        thread::sleep(Duration::from_millis(80));
        assert_eq!(fs::read(marker).unwrap(), previous);
    }
}
