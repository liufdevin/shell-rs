mod compatibility;
mod console;
#[cfg(windows)]
mod device_monitor;
mod driver;
mod firmware;
mod mark;
mod model;
mod panel;
mod picker;
mod process;
mod source;
mod tool_conflict;

use std::sync::Arc;

pub use driver::{DriverCheck, DriverReport};
pub(crate) use mark::FlashingMark;
pub use model::EraseMode;
use model::{Completion, FlashProgress, ParsedLine, Phase, parse_line};
pub use panel::{FlashingCommand, FlashingPanel, FlashingPanelEvent};
pub use process::AdbDeviceCandidate;
use process::{Run, RunEvent, start_wait, tool_dir};

pub(crate) type NativeScanner =
    Arc<dyn Fn() -> Result<Vec<shellrs_aw::Port>, String> + Send + Sync>;

pub(crate) fn system_scanner() -> NativeScanner {
    Arc::new(shellrs_aw::scan)
}

pub(crate) fn disabled_scanner() -> NativeScanner {
    Arc::new(|| Ok(Vec::new()))
}
