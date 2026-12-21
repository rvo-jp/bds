//! Administration entry points. Each workflow has one implementation.
mod lifecycle;
mod maintenance;
mod placement;
mod recovery;
mod restore;
mod state;

pub(crate) use lifecycle::{
    active, ensure_stopped, notice as maintenance_notice, reboot, restart, start, stop,
};
#[cfg(test)]
pub(crate) use maintenance::capacity_preflight;
pub use maintenance::{UpdateOutcome, auto_update_with};
pub(crate) use maintenance::{auto_update, backup, check, daily, update};
pub(crate) use placement::init;
pub use placement::init_with;
pub(crate) use recovery::{recover, start_check};
pub(crate) use restore::restore;
#[cfg(test)]
pub(crate) use state::{Transaction, TransactionKind, TransactionPhase};

pub(crate) use maintenance::{PENDING_RELEASE, REJECTED_RELEASE, SUCCESS};
pub(crate) use placement::{PLACEMENT, ensure_empty_destination, publish_initial_data};
pub(crate) use recovery::prepare_after_maintenance;
pub(crate) use state::{TRANSACTION, ensure_no_interruption};

pub(crate) fn protect(c: &crate::config::Config, id: &str, protected: bool) -> anyhow::Result<()> {
    let _lock = crate::state::lock(c, 0)?;
    crate::snapshots::protect(c, id, protected)
}
