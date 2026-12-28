//! Argus updates itself on Windows only: releases carry no files for Linux.
//! This module answers what the interface asks of the updater, as one that is
//! turned off, and opens release pages.

use std::sync::Mutex;

use crate::native_runtime::Host;
use crate::update_state::Inner;

pub use crate::update_state::{InstallError, ReleaseEntry, UpdatePhase, UpdateStatus, Updates};
pub use argus_app::config::PROXY_PRESETS;

pub(crate) const REPO: &str = "https://github.com/Ray-lea/Argus";
pub(crate) const UPDATED_ARG: &str = "--updated";

pub fn init_updates(_identifier: &str, _settings_unread: bool) -> (Updates, bool) {
    let status = UpdateStatus {
        state: UpdatePhase::Disabled,
        ..Default::default()
    };
    let (restored, _) = tokio::sync::watch::channel(true);
    (Updates(Mutex::new(Inner::new(status)), restored), false)
}

pub fn status(app: &Host) -> UpdateStatus {
    app.updates().0.lock().unwrap().status.clone()
}

pub async fn check(_app: &Host) {}

pub fn reset(_app: &Host) {}

pub fn install(_app: &Host) -> Result<(), InstallError> {
    Err(InstallError {
        cancelled: false,
        message: argus_core::tr!("app.failed"),
    })
}

pub fn normalize_proxy(proxy: &str) -> Result<String, String> {
    let proxy = proxy.trim();
    if proxy.is_empty() {
        return Ok(String::new());
    }
    let url = url::Url::parse(proxy).map_err(|_| argus_core::tr!("updater.proxyInvalid"))?;
    match url.scheme() {
        "http" | "https" => Ok(proxy.to_owned()),
        _ => Err(argus_core::tr!("updater.proxyInvalid")),
    }
}

pub(crate) fn unasked_checks_allowed(_update_check: bool, _onboarding_completed: u32) -> bool {
    false
}

pub fn reroute(_app: &Host) {}

pub fn open_release_page(version: &str, _mirror_download: bool) -> Result<(), String> {
    crate::shell::open_url(&format!("{REPO}/releases/tag/v{version}"))
}

/// The offered release's notes follow the interface language on Windows;
/// no release is offered in the app here.
pub fn language_changed(_app: &Host) {}
