//! Non-Windows stand-in for portable cleanup. The cleanup removes the
//! Windows integrations a portable build registered (the privileged
//! service, the task manager entry, the elevated copy); no other platform
//! registers them, so there is nothing to clean up.
use serde::{Deserialize, Serialize};

use crate::help::Guided;
use crate::native_runtime::Host;

/// Summary returned to the UI after portable cleanup completes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PortableCleanupReport {
    pub delete_pending: bool,
    pub copy_locked: bool,
    pub data_left: Vec<String>,
}

/// Portable cleanup never removes data folders here.
pub fn data_deleted() -> bool {
    false
}

pub fn run(_app: &Host, _delete_data: bool) -> Result<PortableCleanupReport, Guided> {
    Err(Guided::from(argus_core::tr!("service.incompatible")))
}

pub fn reveal_and_quit(_app: &Host) -> Result<(), String> {
    Err(argus_core::tr!("service.incompatible"))
}

pub fn open_windows_apps_settings() -> Result<(), String> {
    Err(argus_core::tr!("service.incompatible"))
}

/// Formats leftover data paths for display in the completion notice.
pub fn format_leftover_paths(paths: &[String]) -> String {
    paths.join("\n")
}
