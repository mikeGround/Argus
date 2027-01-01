# Argus on Linux

This page is for Linux users. It covers installing the Linux version, the features it leaves out, the privileged service and known limitations. The Linux and Windows versions share one interface, and features not listed here work the same way.

## System requirements

| Item | Requirement |
| --- | --- |
| Processor | x86-64 |
| System | A distribution with systemd; building from source needs a Rust version matching `.rust-version` |
| Graphics | A driver supporting Vulkan or OpenGL; a Wayland or X11 desktop; the desktop monitor needs XWayland on Wayland |
| Optional | UDisks2 (disk health), polkit's `pkexec` (privileged service and running as root), and NVML from the NVIDIA driver (NVIDIA readings) |

The AppImage needs glibc 2.39 or later, as in Ubuntu 24.04 and distributions of the same age.

The main targets are AnduinOS 2.1.1 (GNOME) and the latest CachyOS (KDE Plasma by default). So far it has been tested only in the Wayland session of AnduinOS 2.1.1.

## Installation

The Linux version installs for the current user only and doesn't need root. Build it from source, then run the install script:

```bash
node scripts/build.mjs
scripts/install-linux.sh
```

Packages needed for building:

| Distribution | Command |
| --- | --- |
| AnduinOS, Ubuntu | `sudo apt install build-essential pkg-config libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev libfontconfig1-dev libwayland-dev nodejs` |
| CachyOS, Arch Linux | `sudo pacman -S --needed base-devel libxcb libxkbcommon libxkbcommon-x11 fontconfig wayland nodejs` |

The program goes to `~/.local/opt/argus`, with an application menu entry and a link at `~/.local/bin/argus`. To update, build again and rerun the script. `scripts/install-linux.sh --uninstall` removes the program and keeps settings and history in `~/.config/dev.argus.taskmanager` and `~/.local/share/dev.argus.taskmanager`.

### Build an AppImage

An AppImage is a single file that runs without installation. Building one needs `mksquashfs` and the AppImage runtime. The script prints the runtime's address and refuses a file whose digest doesn't match:

```bash
curl --fail --location --output runtime-x86_64 "$(node scripts/appimage.mjs --runtime-url)"
node scripts/appimage.mjs --runtime runtime-x86_64
```

The result is in `target/appimage`. An AppImage needs at least the glibc of the system it was built on, so build it on an older system if it is meant for other computers.

### Choose the window system

In a Wayland session, the main window, tool windows and dialogs of Argus are native Wayland windows, and closing to the tray and returning to the front go through Wayland too. Only the desktop monitor and its cards are shown through XWayland, because Wayland doesn't let a program decide where its windows go. With the desktop monitor off, Argus shows no window through XWayland.

The main window and tool windows draw their own frame, shadow and rounded corners. Corners are square when the window is maximized or tiled against that edge of the screen.

The desktop decides where the main window goes: its size and maximized state are kept when it opens again or returns from the tray, but its position isn't.

In an X11 session all windows are X11 windows, and the position is restored as well. If the saved position is on no display any more, the window moves to the nearest one. To show all windows through XWayland in a Wayland session, and so keep the position, set the environment variable `ARGUS_X11` to `1`.

### Global shortcut

In an X11 session, the global shortcut is registered with the X server. In a Wayland session it goes through the desktop's GlobalShortcuts portal, which GNOME 48, KDE Plasma 6 and later support; the desktop then asks for permission the first time a combination is registered. If you decline, try again or choose another in **Settings → Shortcuts**.

## Removed features

The following features have no equivalent mechanism or reliable data source on Linux, so the interface doesn't show them. Values for them in the settings file are kept and do no harm.

### System integration

| Removed feature | Reason | Alternative |
| --- | --- | --- |
| Replacing Task Manager and opening with Ctrl+Shift+Esc | Relies on Windows' Image File Execution Options | Argus's global shortcut, or a desktop shortcut for `argus` |
| Restarting File Explorer | Linux has no equivalent shell process; ending the desktop may end the session | None |
| Taskbar monitor, with its styles, spacing, groups and editor | Desktops offer no common way to place a window in the panel | Tray icon and desktop monitor, whose editor is available |
| Tray hover card, including **Hover card hints**, and quick panel | The desktop draws the tray and doesn't tell where the icon is | Tray menu and tooltip |
| Always on top, for the main window and the desktop monitor | Left to the desktop; Wayland doesn't let programs do it themselves | The option in the title bar's context menu; the desktop monitor always stays beneath other windows |
| Mica and the Windows accent color | Window effects of Windows alone | Theme and accent color settings |
| Fading windows in and out | Left to the window manager | The desktop's animation settings |
| Experimental text smoothing modes | They rely on DirectWrite in Windows | The desktop's font rendering settings |
| **Keep recording with the display off on AC power** | The option is for Modern Standby in Windows | None needed: recording goes on with the display off until the system sleeps |
| Running the whole interface as administrator | Graphical programs shouldn't run as root | [Privileged service](#privileged-service) |
| In-app updates, installer and portable cleanup | Upstream publishes no Linux files | Build again and rerun the install script |

### Processes and rules

| Removed feature | Reason | Alternative |
| --- | --- | --- |
| Efficiency mode, memory priority and CPU sets | Specific to the Windows scheduler | Priority (nice), I/O priority and CPU affinity |
| Digital signatures, company and publisher | Linux programs carry no Authenticode signature or version resource | Check the program's path and package |
| Paged and non-paged pool, peak commit | The kernel keeps no such figures | Physical, private and shared memory |
| **Hide ETW handles** when examining a process | ETW is the event tracing of Windows | Filter by type, and **Hide unnamed handles** |
| "Other" I/O and disk operations per process | The kernel doesn't count them | Disk bytes read and written |
| Memory dump files | Left to the system's core dumps | `gcore` or `coredumpctl` |
| Trimming working sets and clearing the standby list | Needs privileges, and the kernel reclaims memory by itself | None |
| Window titles, "not responding" and picking a process by its window | Wayland doesn't show programs each other's windows | Search by name, PID or path |
| Running a new task as another user, SYSTEM or TrustedInstaller | The last two are Windows accounts; another user would need that user's password | The current user, or root through `pkexec` |

### Services, connections and hardware

| Removed feature | Reason | Alternative |
| --- | --- | --- |
| Deleting services, and Automatic (Delayed Start) | Units belong to packages, and systemd has no delayed start type | Start, stop, enable and disable |
| Opening the Services console | A Windows program | `systemctl` |
| Kernel sensors (PawnIO), including reading motherboard monitoring chips directly and the notes on probes skipped after a crash | PawnIO is a Windows driver | Temperatures and [motherboard readings](#motherboard-readings) from hwmon, and RAPL power |
| Core voltage as the processor reports it, memory timings and full SMU readings, including power and current limits | Not provided by hwmon | Vcore as the motherboard measures it, where the driver names it |
| Argus's own reading of vendor-specific SATA drive health attributes, and ATA device statistics | Reading the drive directly needs root | Disk health from UDisks2 |
| DirectX version and graphics driver date | Linux has no such information | Driver version |
| Shared GPU memory the driver doesn't report | No data source | Dedicated GPU memory |
| Memory capacity, total memory and driver date of an NPU | Not reported by the drivers | Utilization, physical location and shared memory in use |

### Motherboard readings

The motherboard's fans, temperatures and voltages come from the kernel's hwmon drivers, so the kernel needs a driver for the monitoring chip:

- All fan speeds are shown. Where the driver names the connector, such as `CPU_FAN`, the name stands beside the number.
- Only temperatures and voltages the driver names are shown, such as Vcore, +12 V and the CPU socket temperature. Inputs without a name are left out, as nothing tells what they measure or by what divider.

### NPU readings

The shared memory in use needs `npu_memory_utilization` from Intel's NPU driver (`intel_vpu`), and isn't shown without it. Drivers that are part of the kernel have no version of their own, so **Driver version** shows "—".

### Time spent waiting for resources

The CPU, Memory and Disk views of the Performance page list **Waiting for CPU**, **Waiting for memory** and **Waiting for disks**: the share of time between two samples in which at least one program waited for that resource. Hover over a value for an explanation, and for the share of time in which all active programs waited for memory or disks at once. The disk value covers all disks together, so every disk shows the same one.

The History page records these readings too. They come from the kernel's pressure stall information (PSI, `/proc/pressure`), which needs no root but requires a kernel with `CONFIG_PSI` that was not started with `psi=0`; otherwise they are neither shown nor recorded. Windows provides no such data, so the Windows version does not have these readings.

### AI access

[AI access](settings/ai-access.md) has the same tools as on Windows, with these differences:

- `get_overview` also has `pressure`, the [time spent waiting for resources](#time-spent-waiting-for-resources).
- `get_process` has no signature, publisher, integrity level, window titles, efficiency mode or memory priority. `elevated` means that the process runs as root.
- `handles` of `inspect_process` lists file descriptors with their number, type and how they were opened, and `modules` lists programs and libraries. Threads have a state, but no wait reason or start address.
- `find_file_users` takes absolute paths on this computer, such as `/home/user/report.odt`, without `..`. Folders that autofs mounts by name, such as `/net`, are refused too, so that a query contacts no other computer.
- With the privileged service, `inspect_process`, `find_file_users` and `list_connections` cover other users' processes. Without it, only the threads of those processes can be read.

Argus and its clients talk over a Unix socket of the current user, which other ordinary users can't connect to.

## Privileged service

The privileged service, `argus-helperd`, is optional and not installed by default. Without it, Argus can't read the program path, disk activity, network connections, open files, loaded libraries and GPU use of other users' processes, manage those processes, or close TCP connections. A search for the processes using a file then says how many it couldn't look into.

Install or uninstall it in **Settings → Permissions**; polkit asks for administrator approval. The service then offers these operations:

- Read the program path and I/O counters of other users' processes, and which process a socket belongs to.
- Find which of other users' processes use a file or folder, and read what they use of AMD and Intel graphics.
- List the files other users' processes have open and the libraries they have loaded: names only, not contents.
- Close an established TCP connection of any process, over IPv4 or IPv6.
- Read the processor's energy counters and memory module information.
- Send processes the signals to end, suspend and resume, and change their priority, I/O priority and CPU affinity.

> [!WARNING]
> The service checks the account, not the program: anything running under that account can use these operations. Install it only on a personal account.

The service runs no command and opens no path named in a request; it only compares such a path with those the kernel gives. It refuses to act on process 1, kernel threads and itself, and compares a process's start time before acting, so a reused PID isn't affected. Closing connections needs `CAP_NET_ADMIN` and the system's own network namespace; the systemd unit still keeps the service from opening IPv4 or IPv6 sockets.

When the installed service is older than Argus, **Settings → Permissions** offers to update it. Until then, the older service keeps offering what it did before.

## Known limitations

These come from the data sources or the desktop:

- Network traffic per process covers TCP only. Connections opened and closed between two samples aren't counted.
- On AMD and Intel graphics, GPU use of other users' processes can't be read without the privileged service.
- Disk health is as UDisks2 interprets it; some vendor attributes aren't shown.
- Usually only root may read the processor's energy counters. Without the privileged service, power isn't shown.
- On computers with several processors, temperatures per socket are shown for Intel processors only (the `coretemp` driver).
- The search for left-behind processes counts only those that lost their parent while Argus was running. Linux gives such a process a new parent at once, so earlier cases can't be told apart.
- The tray icon needs a desktop supporting StatusNotifierItem. GNOME needs the AppIndicator extension.
- Scheduled tasks come from systemd timers, which can be enabled and disabled but not deleted.

AMD and Intel graphics, NPUs, batteries, computers with several processors and the KDE desktop (including CachyOS) are implemented but not yet verified on real hardware.
