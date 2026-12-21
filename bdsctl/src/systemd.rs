//! Complete-stop evidence shared by operations and installation; no normal-save claim.
use crate::signals::Signals;
use anyhow::{Result, ensure};
use std::{fs, process::Command};

pub(crate) trait Observe {
    fn property(&self, unit: &str, key: &str) -> Result<String>;
    fn cgroup_empty(&self, group: &str) -> Result<bool>;
}

#[derive(Default)]
pub(crate) struct Native<'a> {
    signals: Option<&'a Signals>,
}
impl<'a> Native<'a> {
    pub fn with_signals(signals: &'a Signals) -> Self {
        Self {
            signals: Some(signals),
        }
    }
}
impl Observe for Native<'_> {
    fn property(&self, unit: &str, key: &str) -> Result<String> {
        let mut command = Command::new("systemctl");
        command.env("TZ", "Asia/Tokyo").args([
            "show",
            unit,
            &format!("--property={key}"),
            "--value",
        ]);
        if let Some(signals) = self.signals {
            signals.configure_child(&mut command);
        }
        let result = command.output()?;
        let value = String::from_utf8(result.stdout)?.trim().to_owned();
        // A missing definition is observable even when systemctl exits unsuccessfully.
        ensure!(
            result.status.success() || (key == "LoadState" && value == "not-found"),
            "{unit}の{key}を取得できません: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(value)
    }
    fn cgroup_empty(&self, group: &str) -> Result<bool> {
        match fs::read_to_string(format!("/sys/fs/cgroup{group}/cgroup.procs")) {
            Ok(processes) => Ok(processes.trim().is_empty()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error.into()),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum StopTarget {
    Bds,
    // Installation also encounters absent definitions and timers without MainPID.
    Installation,
}
pub(crate) fn ensure_stopped(
    observer: &impl Observe,
    unit: &str,
    target: StopTarget,
) -> Result<()> {
    let installing = matches!(target, StopTarget::Installation);
    if installing && observer.property(unit, "LoadState")? == "not-found" {
        return Ok(());
    }
    let state = observer.property(unit, "ActiveState")?;
    ensure!(
        matches!(state.as_str(), "inactive" | "failed"),
        "{unit}の完全停止を確認できません: {state}"
    );
    let pid = observer.property(unit, "MainPID")?;
    ensure!(
        pid == "0" || (installing && pid.is_empty()),
        "{unit}にプロセスが残っています"
    );
    let group = observer.property(unit, "ControlGroup")?;
    ensure!(
        group.is_empty() || observer.cgroup_empty(&group)?,
        "{unit}に子プロセスが残っています"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Observed<'a> {
        load: &'a str,
        state: &'a str,
        pid: &'a str,
        empty: bool,
        error: Option<&'a str>,
    }
    impl Default for Observed<'_> {
        fn default() -> Self {
            Self {
                load: "loaded",
                state: "inactive",
                pid: "0",
                empty: true,
                error: None,
            }
        }
    }
    impl Observe for Observed<'_> {
        fn property(&self, _: &str, key: &str) -> Result<String> {
            ensure!(self.error != Some(key), "observation unavailable");
            Ok(match key {
                "LoadState" => self.load,
                "ActiveState" => self.state,
                "MainPID" => self.pid,
                "ControlGroup" => "/bds-test",
                _ => panic!("unexpected property"),
            }
            .into())
        }
        fn cgroup_empty(&self, _: &str) -> Result<bool> {
            ensure!(self.error != Some("cgroup"), "cgroup unavailable");
            Ok(self.empty)
        }
    }
    #[test]
    fn stopped_requires_state_pid_and_no_descendants() {
        for target in [StopTarget::Bds, StopTarget::Installation] {
            for state in ["inactive", "failed"] {
                assert!(
                    ensure_stopped(
                        &Observed {
                            state,
                            ..Default::default()
                        },
                        "test",
                        target
                    )
                    .is_ok()
                );
            }
            for state in ["active", "activating", "deactivating", "reloading", ""] {
                assert!(
                    ensure_stopped(
                        &Observed {
                            state,
                            ..Default::default()
                        },
                        "test",
                        target
                    )
                    .is_err()
                );
            }
            assert!(
                ensure_stopped(
                    &Observed {
                        pid: "123",
                        ..Default::default()
                    },
                    "test",
                    target
                )
                .is_err()
            );
            assert!(
                ensure_stopped(
                    &Observed {
                        empty: false,
                        ..Default::default()
                    },
                    "test",
                    target
                )
                .is_err()
            );
        }
    }
    #[test]
    fn installation_permits_missing_definitions_and_timers_without_pid() {
        let missing = Observed {
            load: "not-found",
            error: Some("ActiveState"),
            ..Default::default()
        };
        assert!(ensure_stopped(&missing, "test", StopTarget::Installation).is_ok());
        let timer = Observed {
            pid: "",
            ..Default::default()
        };
        assert!(ensure_stopped(&timer, "test", StopTarget::Installation).is_ok());
        assert!(ensure_stopped(&timer, "test", StopTarget::Bds).is_err());
        // Operations use the existing state/PID evidence, without requiring a LoadState query.
        assert!(
            ensure_stopped(
                &Observed {
                    error: Some("LoadState"),
                    ..Default::default()
                },
                "test",
                StopTarget::Bds
            )
            .is_ok()
        );
    }
    #[test]
    fn observation_errors_never_prove_stopped() {
        for target in [StopTarget::Bds, StopTarget::Installation] {
            for key in ["ActiveState", "MainPID", "ControlGroup", "cgroup"] {
                assert!(
                    ensure_stopped(
                        &Observed {
                            error: Some(key),
                            ..Default::default()
                        },
                        "test",
                        target
                    )
                    .is_err()
                );
            }
        }
        assert!(
            ensure_stopped(
                &Observed {
                    error: Some("LoadState"),
                    ..Default::default()
                },
                "test",
                StopTarget::Installation
            )
            .is_err()
        );
    }
}
