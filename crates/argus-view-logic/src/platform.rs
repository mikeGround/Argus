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
/// Keeping the main window or the desktop monitor above other windows: on
/// Linux that is the desktop's to offer, in the menu of a window's title bar.
pub const KEEP_ON_TOP: bool = WINDOWS;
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
/// Closing TCP connections over IPv6 as well: Windows closes only those over
/// IPv4.
pub const CLOSE_IPV6: bool = !WINDOWS;
/// The windows of a program with their titles: the desktops on Wayland show
/// no program another's.
pub const WINDOW_TITLES: bool = WINDOWS;
/// Who published a program, from the version resource of its file.
pub const PUBLISHERS: bool = WINDOWS;
/// The card and the panel Argus draws beside its tray icon: elsewhere the
/// desktop draws the tip and the menu, and tells no place for them.
pub const TRAY_PANELS: bool = WINDOWS;
/// Fading windows in and out: elsewhere the window manager animates them.
pub const WINDOW_FADES: bool = WINDOWS;
/// Picking a program by its window: the desktops on Wayland do not tell whose
/// window lies under the pointer.
pub const WINDOW_PICKER: bool = WINDOWS;
/// A service that starts a while after the system does.
pub const SERVICE_DELAYED_START: bool = WINDOWS;
/// The system's own window for its services.
pub const SERVICES_CONSOLE: bool = WINDOWS;
/// Removing a service.
pub const SERVICE_DELETE: bool = WINDOWS;
/// The version of DirectX and the date of a graphics driver.
pub const GRAPHICS_DRIVER_FACTS: bool = WINDOWS;
/// Whether every graphics card has figures for memory of its own and shared
/// memory. Linux drivers tell only of what the card has.
pub const GPU_MEMORY_ALWAYS: bool = WINDOWS;
/// Whether every neural processor has figures for its memory and the limits
/// of it. Linux drivers tell at most how much is in use.
pub const NPU_MEMORY_ALWAYS: bool = WINDOWS;
/// Handles of the system's event tracing among those of a process.
pub const ETW_HANDLES: bool = WINDOWS;
/// Sampling that pauses while the display is off, as on PCs with Modern
/// Standby: elsewhere it goes on until the system sleeps.
pub const SCREEN_OFF_PAUSE: bool = WINDOWS;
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

/// The sections of the Settings page, in its order.
pub const SETTINGS_SECTIONS: &[&str] = if UPDATES {
    &[
        "language",
        "startup",
        "hotkey",
        "privilege",
        "motion",
        "data",
        "ai",
        "rules",
        "update",
        "transfer",
    ]
} else {
    &[
        "language",
        "startup",
        "hotkey",
        "privilege",
        "motion",
        "data",
        "ai",
        "rules",
        "transfer",
    ]
};

/// The sections of the Components page: one per available component, the
/// limits their readings share, then the planned ones.
pub const COMPONENT_SECTIONS: &[&str] = if TASKBAR_MONITOR {
    &["desktop", "taskbar", "tray", "thresholds", "planned"]
} else {
    &["desktop", "tray", "thresholds", "planned"]
};

/// Whether the introduction has the step `step` of `desktop.json` here. The
/// kernel sensors' step also depends on the processor.
pub fn onboarding_step(step: &str) -> bool {
    match step {
        "update" => UPDATES,
        "administrator" => ADMINISTRATOR_START,
        "sensors" => KERNEL_SENSORS,
        "taskManager" => TASK_MANAGER,
        _ => true,
    }
}

/// Between the volumes of a disk: drive letters need no more than a space,
/// names and paths can have spaces of their own.
pub const VOLUME_SEPARATOR: &str = if WINDOWS { " " } else { ", " };
