//! Preserve the meaning of one BDS start across the supervisor/systemd seam.
use crate::{config::Config, supervisor, util};
use anyhow::Result;
use serde::{Deserialize, Serialize};

pub const PREVENT_RESTART_EXIT_STATUS: i32 = 78;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FailureKind {
    Preparation,
    Observation,
    Bds,
}

#[derive(Debug)]
pub struct Failure {
    pub kind: FailureKind,
    cause: anyhow::Error,
}
impl Failure {
    pub fn new(kind: FailureKind, cause: anyhow::Error) -> Self {
        Self { kind, cause }
    }
    pub fn observation(cause: anyhow::Error) -> Self {
        Self::new(
            FailureKind::Observation,
            cause.context("起動確認処理の異常（自動再試行を停止）"),
        )
    }
}
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.cause)
    }
}
impl std::error::Error for Failure {}

pub fn kind(error: &anyhow::Error) -> Option<FailureKind> {
    error.downcast_ref::<Failure>().map(|failure| failure.kind)
}
/// Untyped management I/O must never become evidence against a BDS candidate.
pub fn manager_error(error: anyhow::Error) -> anyhow::Error {
    if kind(&error).is_some() {
        error
    } else {
        Failure::observation(error).into()
    }
}
pub fn exit_status(error: &anyhow::Error) -> i32 {
    match kind(error) {
        Some(FailureKind::Preparation | FailureKind::Observation) => PREVENT_RESTART_EXIT_STATUS,
        _ => 1,
    }
}
pub fn rejects_candidate(error: &anyhow::Error) -> bool {
    kind(error) == Some(FailureKind::Bds)
}

/// Old status records have no failure_kind. Their process/exit evidence remains readable.
fn from_record(record: Option<&supervisor::Status>, exit: &str) -> Failure {
    let kind = record
        .and_then(|status| status.failure_kind)
        .unwrap_or_else(|| match record {
            Some(status) if status.pid > 0 => {
                if exit == PREVENT_RESTART_EXIT_STATUS.to_string() {
                    FailureKind::Observation
                } else {
                    FailureKind::Bds
                }
            }
            _ => FailureKind::Preparation,
        });
    let reason = record
        .map(|status| status.reason.as_str())
        .filter(|reason| !reason.is_empty())
        .unwrap_or(match kind {
            FailureKind::Preparation => "BDSの起動準備を完了できません。診断記録を確認してください",
            FailureKind::Observation => {
                "管理側の起動確認に失敗しました。診断記録を確認してください"
            }
            FailureKind::Bds => "BDSを起動できません。診断記録を確認してください",
        });
    Failure::new(kind, anyhow::anyhow!("{reason}"))
}

pub(crate) fn failed_attempt(c: &Config, previous: Option<&str>) -> Result<Failure> {
    let record = supervisor::status(c).ok().filter(|status| {
        !status.invocation.is_empty()
            && previous != Some(status.invocation.as_str())
            && status.boot == util::boot()
    });
    let exit = if record.as_ref().is_some_and(|status| status.pid > 0) {
        util::prop(&c.server.unit, "ExecMainStatus").map_err(Failure::observation)?
    } else {
        String::new()
    };
    Ok(from_record(record.as_ref(), &exit))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recorded_and_legacy_failures_preserve_retry_and_rejection_meaning() {
        for failure_kind in [
            FailureKind::Preparation,
            FailureKind::Observation,
            FailureKind::Bds,
        ] {
            let status = supervisor::Status {
                pid: 42,
                failure_kind: Some(failure_kind),
                ..Default::default()
            };
            let error: anyhow::Error = from_record(Some(&status), "1").into();
            assert_eq!(kind(&error), Some(failure_kind));
            assert_eq!(rejects_candidate(&error), failure_kind == FailureKind::Bds);
            assert_eq!(exit_status(&error) == 78, failure_kind != FailureKind::Bds);
        }
        let old = supervisor::Status {
            pid: 42,
            ..Default::default()
        };
        assert_eq!(from_record(Some(&old), "78").kind, FailureKind::Observation);
        assert_eq!(from_record(Some(&old), "1").kind, FailureKind::Bds);
        assert_eq!(from_record(None, "1").kind, FailureKind::Preparation);
        assert!(!rejects_candidate(&anyhow::anyhow!("manager I/O failure")));
        let manager = manager_error(anyhow::anyhow!("status write failure"));
        assert_eq!(kind(&manager), Some(FailureKind::Observation));
        assert_eq!(exit_status(&manager), 78);
        assert!(!rejects_candidate(&manager));
        let child =
            manager_error(Failure::new(FailureKind::Bds, anyhow::anyhow!("child exited")).into());
        assert!(rejects_candidate(&child));
    }
}
