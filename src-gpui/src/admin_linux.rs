//! Argus itself never runs as root on Linux: what needs root goes through
//! polkit or the helper (`helper_linux`). So there is no administrator start
//! to turn on.

use crate::native_runtime::Host;
use crate::service::admin::Status;

pub fn painted() {}

pub fn status(app: &Host) -> Status {
    crate::service::admin::status(&app.config().identifier)
}

pub fn set_mode(
    _app: &Host,
    _enabled: bool,
    _defer: bool,
    _repair: Option<bool>,
) -> Result<Status, String> {
    Err(argus_core::tr!("service.incompatible"))
}

pub fn apply_mode(_app: &Host) -> Result<(), String> {
    Ok(())
}
