//! What this system's build offers. The interface asks here before it shows a
//! control, a column or a section, so that a build leaves out what its system
//! cannot do instead of showing it empty or turned off. `docs/guide/linux.md`
//! lists what the Linux build leaves out, and why.

/// Whether this is the Windows build, whose interface has everything.
const WINDOWS: bool = cfg!(windows);

/// Taking the place of the system's task manager, and opening that one.
pub const TASK_MANAGER: bool = WINDOWS;
/// The desktop shell as a process that is ended and started again.
pub const SHELL_RESTART: bool = WINDOWS;
/// The monitor in the taskbar.
pub const TASKBAR_MONITOR: bool = WINDOWS;
/// Running the whole interface as administrator.
pub const ADMINISTRATOR_START: bool = WINDOWS;
/// Sensors read through a kernel driver of Argus's own.
pub const KERNEL_SENSORS: bool = WINDOWS;
/// Checking the signatures of programs.
pub const SIGNATURES: bool = WINDOWS;
/// Efficiency mode, memory priority and CPU sets of a process.
pub const PROCESS_QOS: bool = WINDOWS;
/// Writing a process's memory to a file.
pub const MEMORY_DUMPS: bool = WINDOWS;
/// Emptying working sets and the standby list.
pub const MEMORY_TRIMMING: bool = WINDOWS;
/// The kernel's paged and non-paged memory pools.
pub const KERNEL_POOLS: bool = WINDOWS;
/// Picking a program by its window: the desktops on Wayland do not tell whose
/// window lies under the pointer.
pub const WINDOW_PICKER: bool = WINDOWS;
/// A service that starts a while after the system does.
pub const SERVICE_DELAYED_START: bool = WINDOWS;
/// Removing a service.
pub const SERVICE_DELETE: bool = WINDOWS;
/// Updates installed by Argus itself.
pub const UPDATES: bool = WINDOWS;

/// The identities a new task may run under, as the dialog keys them. On Linux
/// the administrator is root, whom pkexec asks for.
pub const TASK_IDENTITIES: &[&str] = if WINDOWS {
    &[
        "standard",
        "administrator",
        "otherUser",
        "system",
        "trustedInstaller",
    ]
} else {
    &["standard", "administrator"]
};

/// Between the volumes of a disk: drive letters need no more than a space,
/// names and paths can have spaces of their own.
pub const VOLUME_SEPARATOR: &str = if WINDOWS { " " } else { ", " };
