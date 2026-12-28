//! The names the interface and the host use from the Windows-only
//! `argus-service` crate. The one privileged part on Linux is the optional
//! helper (`helper_linux`); everything else is answered as absent, never as
//! done.

use std::collections::HashMap;

use argus_core::rules::{ProcessRule, RuleStats};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ServiceState {
    #[default]
    NotInstalled,
    Running,
    Stopped,
    StartPending,
    StopPending,
    Broken,
    DeletePending,
    Unavailable,
}

impl ServiceState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotInstalled => "notInstalled",
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::StartPending => "startPending",
            Self::StopPending => "stopPending",
            Self::Broken => "broken",
            Self::DeletePending => "deletePending",
            Self::Unavailable => "unavailable",
        }
    }
}

impl std::fmt::Display for ServiceState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RepairAction {
    Update,
    Repair,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Damage {
    Directory,
    Owner,
    Image,
    OwnerAndImage,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ServiceIssue {
    Text {
        message: String,
    },
    /// And any issue of the Windows service.
    #[serde(other)]
    Incompatible,
}

impl ServiceIssue {
    pub fn diagnostic(&self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::Text { message } => message.clone().into(),
            Self::Incompatible => "privileged service incompatible".into(),
        }
    }
}

fn deserialize_optional_issue<'de, D>(deserializer: D) -> Result<Option<ServiceIssue>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum WireIssue {
        Text(String),
        Structured(ServiceIssue),
    }
    Ok(
        Option::<WireIssue>::deserialize(deserializer)?.map(|wire| match wire {
            WireIssue::Text(message) => ServiceIssue::Text { message },
            WireIssue::Structured(issue) => issue,
        }),
    )
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ServiceStatus {
    pub state: ServiceState,
    pub authorized: bool,
    pub version: Option<String>,
    #[serde(deserialize_with = "deserialize_optional_issue")]
    pub error: Option<ServiceIssue>,
    pub incompatible: bool,
    pub damage: Option<Damage>,
    pub repair: Option<RepairAction>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ManageServiceAction {
    Install,
    Update,
    Start,
    Uninstall,
    Repair,
}

impl ManageServiceAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Update => "update",
            Self::Start => "start",
            Self::Uninstall => "uninstall",
            Self::Repair => "repair",
        }
    }

    pub fn parse(action: &str) -> Option<Self> {
        match action {
            "install" => Some(Self::Install),
            "update" => Some(Self::Update),
            "start" => Some(Self::Start),
            "uninstall" => Some(Self::Uninstall),
            "repair" => Some(Self::Repair),
            _ => None,
        }
    }
}

/// The helper's systemd unit.
pub fn status() -> Result<ServiceStatus, ServiceIssue> {
    Ok(crate::helper_linux::status())
}

pub fn manage(action: ManageServiceAction) -> Result<ServiceStatus, ServiceIssue> {
    crate::helper_linux::manage(action)
}

pub fn is_own_service(name: &str) -> bool {
    name == argus_helper_linux::UNIT_NAME
        || Some(name) == argus_helper_linux::UNIT_NAME.strip_suffix(".service")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum AdminError {
    Development,
    Fallback,
    Text { message: String },
}

#[derive(Debug, Clone)]
pub enum DriverError {
    Unsupported,
}

impl DriverError {}

pub mod driver {
    pub fn diagnostic_status() -> String {
        "kernel sensors are unavailable on Linux".into()
    }
}

pub mod admin {
    use serde::{Deserialize, Serialize};

    pub use super::AdminError;

    #[derive(Debug, Clone, Default, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase", default)]
    pub struct Status {
        pub supported: bool,
        pub enabled: bool,
        pub ready: bool,
        pub elevated: bool,
        pub eligible: bool,
        #[serde(deserialize_with = "deserialize_error")]
        pub error: Option<AdminError>,
    }

    fn deserialize_error<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<AdminError>, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Text(String),
            Structured(AdminError),
        }
        Ok(
            Option::<Wire>::deserialize(deserializer)?.map(|wire| match wire {
                Wire::Text(message) => AdminError::Text { message },
                Wire::Structured(error) => error,
            }),
        )
    }

    pub fn status(_id: &str) -> Status {
        Status::default()
    }

    pub fn launcher(_id: &str) -> Option<std::path::PathBuf> {
        None
    }
}

pub mod taskmgr {
    use serde::{Deserialize, Serialize};

    use super::ServiceIssue;

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub enum TaskmgrState {
        #[default]
        Disabled,
        Enabled,
        RecoveryNeeded,
        Conflict,
        Revoked,
    }

    impl TaskmgrState {
        pub const fn as_str(self) -> &'static str {
            match self {
                Self::Disabled => "disabled",
                Self::Enabled => "enabled",
                Self::RecoveryNeeded => "recoveryNeeded",
                Self::Conflict => "conflict",
                Self::Revoked => "revoked",
            }
        }
    }

    impl std::fmt::Display for TaskmgrState {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.as_str())
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub enum ManageTaskmgrAction {
        Enable,
        Restore,
    }

    impl ManageTaskmgrAction {
        pub const fn as_str(self) -> &'static str {
            match self {
                Self::Enable => "enable",
                Self::Restore => "restore",
            }
        }

        pub fn parse(action: &str) -> Option<Self> {
            match action {
                "enable" => Some(Self::Enable),
                "restore" => Some(Self::Restore),
                _ => None,
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub enum ConflictKind {
        Conflict,
        Modified,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "kind", rename_all = "camelCase")]
    pub enum ConflictDebugger {
        Empty,
        Value { value: String },
        NonText,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct ConflictFound {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub debugger: Option<ConflictDebugger>,
        pub use_filter: bool,
        pub subkey_count: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub subkeys: Vec<String>,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "kind", rename_all = "camelCase")]
    pub enum TaskmgrDetail {
        Native,
        Revoked,
        NeedsService,
        ServiceDamaged,
        ServiceRemoved,
        Enabled,
        EnabledOlder {
            version: String,
        },
        Interrupted,
        RecordMissing,
        UnsafeRecovery,
        DevBuild,
        OtherAccount,
        Conflict {
            reason: ConflictKind,
            found: Option<ConflictFound>,
        },
        Service {
            issue: ServiceIssue,
        },
        Text {
            message: String,
        },
    }

    impl Default for TaskmgrDetail {
        fn default() -> Self {
            Self::Native
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "kind", rename_all = "camelCase")]
    pub enum Error {
        NotAllowed,
        NotActive,
        Text { message: String },
    }

    impl std::fmt::Display for Error {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("the Windows task manager replacement is unavailable on Linux")
        }
    }

    #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase", default)]
    pub struct Status {
        pub state: TaskmgrState,
        pub can_enable: bool,
        pub can_restore: bool,
        pub recovery_path: String,
        #[serde(deserialize_with = "deserialize_taskmgr_detail")]
        pub detail: TaskmgrDetail,
    }

    fn deserialize_taskmgr_detail<'de, D>(deserializer: D) -> Result<TaskmgrDetail, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum WireDetail {
            Text(String),
            Structured(TaskmgrDetail),
        }
        Ok(match WireDetail::deserialize(deserializer)? {
            WireDetail::Text(message) => TaskmgrDetail::Text { message },
            WireDetail::Structured(detail) => detail,
        })
    }

    impl Status {}

    pub struct Failure {
        pub error: Error,
    }

    impl Failure {
        pub fn log(&self) -> String {
            "task manager replacement unavailable on Linux".into()
        }
    }

    pub fn status() -> Result<Status, Error> {
        Ok(Status::default())
    }

    pub fn open_native() -> Result<(), Error> {
        Err(Error::NotAllowed)
    }

    pub fn manage(action: ManageTaskmgrAction) -> Result<Status, Box<Failure>> {
        let _ = action;
        Err(Box::new(Failure {
            error: Error::NotAllowed,
        }))
    }

    pub mod ready {}
}

/// The rules' counts. The sampler carries the rules out.
#[derive(Default)]
pub struct RuleRunner;

impl RuleRunner {
    pub fn inactive() -> Self {
        Self
    }

    pub fn set_rules(&self, _rules: Vec<ProcessRule>) {}

    pub fn stats(&self) -> HashMap<String, RuleStats> {
        argus_app::sampler::rule_stats_snapshot()
    }
}

/// A disk's details are read from its storage driver on Windows only; without
/// one, the fields stay unknown.
pub fn disk_details(_index: u32) -> argus_core::hardware::disk_details::DiskDetails {
    argus_core::hardware::disk_details::DiskDetails::default()
}
