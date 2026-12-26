#[cfg(windows)]
mod device_monitor;
mod driver;
mod key_dialog;
mod key_store;
mod mark;
mod model;
mod panel;
mod picker;
mod process;
mod report;
mod source;
mod tool_conflict;

use std::sync::Arc;

pub use driver::{DriverCheck, DriverReport};
pub(crate) use key_dialog::{open_key_manager_dialog, toggle_key_writing};
pub(crate) use key_store::KeyWriteAccess;
pub use key_store::{
    KeyChannel, KeyProbeReport, KeyService, KeyStatus, KeyTarget, KeyWriteResult, KeyWriteSource,
    SerialHostHint, SharedKeyService, SshHostCandidate, SystemKeyService, TargetSpec,
};
pub(crate) use mark::FlashingMark;
pub use model::{
    EraseMode, FlashHistory, FlashMode, FlashOutcome, FlashPostAction, FlashRecord, HISTORY_LIMIT,
};
use model::{FlashProgress, ParsedLine, Phase};
pub use panel::{FlashingCommand, FlashingPanel, FlashingPanelEvent};
pub(crate) use panel::{open_path_in_os, write_archived_log};
pub use process::AdbDeviceCandidate;
use process::{Run, RunEvent};

type NativeTargets = Vec<(shellrs_aw::Port, String)>;
type ProbedTargets = Vec<shellrs_aw::ProbeTarget>;
pub(crate) type NativeScanner = Arc<dyn Fn() -> Result<ProbedTargets, String> + Send + Sync>;

pub(crate) fn system_scanner() -> NativeScanner {
    #[cfg(windows)]
    return Arc::new(|| {
        let _lease = process::ConsoleLease::acquire()?;
        tool_conflict::check()?;
        shellrs_aw::probe_targets()
    });
    #[cfg(not(windows))]
    Arc::new(shellrs_aw::scan_targets)
}

#[cfg(windows)]
pub(crate) fn system_scanner_ignoring_conflict() -> NativeScanner {
    Arc::new(|| {
        let _lease = process::ConsoleLease::acquire()?;
        shellrs_aw::probe_targets()
    })
}

pub(crate) fn disabled_scanner() -> NativeScanner {
    Arc::new(|| Ok(Vec::new()))
}
