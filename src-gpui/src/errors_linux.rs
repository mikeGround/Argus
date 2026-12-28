//! Error text on Linux: what the actions, the root helper and transfers of
//! settings may fail with. Of the Windows services only the names are here,
//! and they read as unavailable.

use crate::service::taskmgr::{Error as TaskmgrError, TaskmgrDetail};
use crate::service::{AdminError, DriverError, ServiceIssue};
use argus_app::plugins::PluginFailure;
use argus_app::settings::transfer::{TransferError, TransferOp};
use argus_core::actions::ActionError;
use argus_core::filelock::RestartManagerError;
use argus_core::handles::{HandleFailure, HandleScanIssue};
use argus_core::tr;
use argus_plugin::PluginError;

fn unavailable() -> String {
    tr!("service.incompatible")
}

fn format_handle_scan_issue(issue: &HandleScanIssue) -> String {
    match issue {
        HandleScanIssue::TooManyPaths => tr!("core.handles.tooMany"),
        HandleScanIssue::LocalPathsOnly => tr!("core.handles.localPathsOnly"),
        HandleScanIssue::ReparsePoint => tr!("core.handles.reparsePoint"),
        HandleScanIssue::NtStatus(status) => {
            tr!("core.handles.ntStatus", status = format!("0x{status:08X}"))
        }
        HandleScanIssue::LocalDisksOnly => tr!("core.handles.localDisksOnly"),
        HandleScanIssue::UnresolvedName => tr!("core.handles.unresolvedName"),
        HandleScanIssue::UnknownTable => tr!("core.handles.unknownTable"),
        HandleScanIssue::UnknownFileType => tr!("core.handles.unknownFileType"),
    }
}

/// Mirrors the Windows `format_action_error`: `None` for the kinds the
/// frontend localizes itself (including `UnsupportedPlatform`), `Some`
/// text only where the Windows host produces a sentence -- with OS
/// codes as a localized code line (`hresult_text` has no Windows
/// message to add on this platform) instead of any Debug text.
pub(crate) fn format_action_error(error: &ActionError) -> Option<String> {
    match error {
        ActionError::Ipv4Only => Some(tr!("core.connections.ipv4Only")),
        ActionError::DebuggerUnregistered => Some(tr!("core.debugger.unregistered")),
        ActionError::ServiceStopTimeout => Some(tr!("core.services.stopTimeout")),
        ActionError::StartupManaged => Some(tr!("startup.managed")),
        ActionError::StartupUnavailable => Some(tr!("startup.unavailable")),
        ActionError::StartupChanged => Some(tr!("startup.changed")),
        ActionError::HandleScan(issue) => Some(format_handle_scan_issue(issue)),
        ActionError::Os { code } => Some(argus_core::os_message::hresult_text(*code)),
        ActionError::Shell { code } => Some(format!("SHFileOperation 0x{code:X}")),
        ActionError::DesktopShell => Some(tr!("host.desktopShellTerminate")),
        ActionError::UnexpectedReply => Some(tr!("host.serviceReply")),
        ActionError::AccessDenied
        | ActionError::NotFound
        | ActionError::Critical
        | ActionError::CriticalityUnknown
        | ActionError::Refused
        | ActionError::StillSuspended
        | ActionError::UnsupportedPlatform
        | ActionError::WindowRejected
        | ActionError::Failed => None,
    }
}

pub(crate) fn format_handle_failure(_failure: &HandleFailure) -> String {
    unavailable()
}

pub(crate) fn format_restart_manager_error(_error: &RestartManagerError) -> String {
    unavailable()
}

pub(crate) fn format_service_issue(issue: &ServiceIssue) -> String {
    match issue {
        ServiceIssue::Text { message } => message.clone(),
        ServiceIssue::Incompatible => unavailable(),
    }
}

pub(crate) fn format_admin_error(_error: &AdminError) -> String {
    unavailable()
}

pub(crate) fn format_driver_error(_error: &DriverError) -> String {
    unavailable()
}

pub(crate) fn format_taskmgr_error(_error: &TaskmgrError) -> String {
    unavailable()
}

pub(crate) fn format_taskmgr_detail(_detail: &TaskmgrDetail) -> String {
    unavailable()
}

pub(crate) fn service_failure(issue: &ServiceIssue) -> crate::help::Guided {
    crate::help::Guided::new(format_service_issue(issue), None)
}

#[allow(dead_code)]
pub(crate) fn admin_failure(error: &AdminError) -> crate::help::Guided {
    crate::help::Guided::new(format_admin_error(error), None)
}

pub(crate) fn taskmgr_failure(error: &TaskmgrError) -> crate::help::Guided {
    crate::help::Guided::new(format_taskmgr_error(error), None)
}

pub(crate) fn service_issue_help(_issue: &ServiceIssue) -> Option<crate::help::Help> {
    None
}

#[allow(dead_code)]
pub(crate) fn admin_error_help(_error: &AdminError) -> Option<crate::help::Help> {
    None
}

#[allow(dead_code)]
pub(crate) fn driver_error_help(_error: &DriverError) -> Option<crate::help::Help> {
    None
}

#[allow(dead_code)]
pub(crate) fn taskmgr_error_help(_error: &TaskmgrError) -> Option<crate::help::Help> {
    None
}

pub(crate) fn format_transfer_error(op: TransferOp, error: &TransferError) -> String {
    let io_text = || {
        error
            .to_io_error()
            .map(|err| argus_core::os_message::io_error(&err))
            .unwrap_or_else(|| tr!("app.failed"))
    };
    match (op, error) {
        (TransferOp::Export, _) => tr!("settings.transfer.error.export", error = io_text()),
        (_, TransferError::TooLarge) => tr!("settings.transfer.error.tooLarge"),
        (_, TransferError::NotArgusConfig) => tr!("settings.transfer.error.notConfig"),
        (_, TransferError::NewerVersion { .. }) => tr!("settings.transfer.error.newerVersion"),
        (_, TransferError::Corrupt) => tr!("settings.transfer.error.corrupt"),
        (TransferOp::ImportRead, TransferError::Io { .. }) => {
            tr!("settings.transfer.error.read", error = io_text())
        }
        (TransferOp::ImportApply, TransferError::Io { .. }) => {
            tr!("settings.transfer.error.apply", error = io_text())
        }
        (TransferOp::Restart, _) => tr!("settings.transfer.error.restart", error = io_text()),
    }
}

/// Why a language plugin cannot be used, added or removed. Nothing of the
/// plugin's own text is in it.
pub(crate) fn plugin_failure(failure: &PluginFailure) -> String {
    let invalid = |error: &PluginError| match error {
        PluginError::TooLarge => tr!("settings.plugins.error.tooLarge"),
        PluginError::NotUtf8 | PluginError::ByteOrderMark => {
            tr!("settings.plugins.error.encoding")
        }
        PluginError::Malformed { line, column } => {
            tr!(
                "settings.plugins.error.malformed",
                line = line,
                column = column
            )
        }
        PluginError::UnknownFormat => tr!("settings.plugins.error.newer"),
        PluginError::UnknownKind => tr!("settings.plugins.error.kind"),
        PluginError::Field(field) => {
            tr!("settings.plugins.error.field", field = field.name())
        }
        PluginError::TooManyTexts => tr!("settings.plugins.error.tooMany"),
        PluginError::DuplicateKey => tr!("settings.plugins.error.duplicate"),
    };
    match failure {
        PluginFailure::Invalid(error) => invalid(error),
        PluginFailure::Missing => tr!("settings.plugins.error.missing"),
        PluginFailure::Full => tr!(
            "settings.plugins.error.full",
            most = argus_app::plugins::MAX_PLUGINS
        ),
        PluginFailure::Linked => tr!("settings.plugins.error.linked"),
        PluginFailure::Io(error) => argus_core::os_message::io_error(error),
    }
}
