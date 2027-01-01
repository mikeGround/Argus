//! Installing and removing the service, run as root through pkexec.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use argus_helper_linux::{
    BINARY_NAME, CONFIG_PATH, INSTALL_BIN, SOCKET_PATH, UNIT_NAME, UNIT_PATH,
};

use crate::flag;

/// The service shares the system's network, whose connections it closes, but
/// may open no socket to it: only its own and the kernel's (netlink).
fn unit_text() -> String {
    format!(
        "# Written by Argus; `{BINARY_NAME} uninstall` removes it.\n\
         [Unit]\n\
         Description=Argus privileged helper\n\
         Documentation=https://github.com/Ray-lea/Argus\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={INSTALL_BIN} serve\n\
         Restart=on-failure\n\
         RestartSec=2\n\
         RuntimeDirectory=argus-helper\n\
         RuntimeDirectoryMode=0755\n\
         UMask=0177\n\
         CapabilityBoundingSet=CAP_KILL CAP_SYS_NICE CAP_SYS_PTRACE CAP_DAC_READ_SEARCH CAP_CHOWN CAP_NET_ADMIN\n\
         NoNewPrivileges=yes\n\
         ProtectSystem=strict\n\
         ProtectHome=yes\n\
         PrivateTmp=yes\n\
         PrivateDevices=yes\n\
         ProtectClock=yes\n\
         ProtectHostname=yes\n\
         ProtectKernelLogs=yes\n\
         ProtectKernelTunables=yes\n\
         ProtectKernelModules=yes\n\
         ProtectControlGroups=yes\n\
         RestrictAddressFamilies=AF_UNIX AF_NETLINK\n\
         RestrictNamespaces=yes\n\
         RestrictRealtime=yes\n\
         RestrictSUIDSGID=yes\n\
         LockPersonality=yes\n\
         MemoryDenyWriteExecute=yes\n\
         SystemCallArchitectures=native\n\
         SystemCallFilter=@system-service\n\
         SystemCallErrorNumber=EPERM\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    )
}

fn run(program: &str, args: &[&str]) -> i32 {
    match std::process::Command::new(program).args(args).status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(error) => {
            eprintln!("{program}: {error}");
            1
        }
    }
}

fn require_root() -> bool {
    let root = unsafe { libc::geteuid() } == 0;
    if !root {
        eprintln!("{BINARY_NAME}: this command needs root (run it through pkexec)");
    }
    root
}

/// Writes `text` to `path` through a temporary file in the same folder,
/// so a reader never sees half a file.
fn write_file(path: &str, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    let temporary = format!("{path}.argus-new");
    // Some distributions let a group write below `/usr/local`: a file or link
    // left there under this name is never written through.
    let _ = std::fs::remove_file(&temporary);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(bytes)?;
    file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    file.sync_all()?;
    std::fs::rename(&temporary, path)
}

pub fn install(args: &[String]) -> i32 {
    if !require_root() {
        return 1;
    }
    // pkexec names the account that asked; `--uid` is for a manual
    // install from a root shell.
    let uid = std::env::var("PKEXEC_UID")
        .ok()
        .or_else(|| flag(args, "--uid").map(str::to_owned))
        .and_then(|uid| uid.trim().parse::<u32>().ok());
    let Some(uid) = uid.filter(|uid| *uid != 0) else {
        eprintln!("{BINARY_NAME}: no account to allow (run through pkexec, or pass --uid)");
        return 2;
    };
    // The program that was started and approved, not whatever is at its path
    // by now: that may be a folder the account can write to.
    let program = match std::fs::read("/proc/self/exe") {
        Ok(program) => program,
        Err(error) => {
            eprintln!("cannot read this program: {error}");
            return 1;
        }
    };
    let steps = || -> std::io::Result<()> {
        if let Some(folder) = Path::new(INSTALL_BIN).parent() {
            std::fs::create_dir_all(folder)?;
        }
        write_file(INSTALL_BIN, &program, 0o755)?;
        write_file(
            CONFIG_PATH,
            format!("allowed_uid={uid}\n").as_bytes(),
            0o644,
        )?;
        write_file(UNIT_PATH, unit_text().as_bytes(), 0o644)
    };
    if let Err(error) = steps() {
        eprintln!("{BINARY_NAME}: install failed: {error}");
        return 1;
    }
    let reload = run("systemctl", &["daemon-reload"]);
    if reload != 0 {
        return reload;
    }
    let enable = run("systemctl", &["enable", UNIT_NAME]);
    if enable != 0 {
        return enable;
    }
    // A restart also replaces a running older daemon.
    run("systemctl", &["restart", UNIT_NAME])
}

pub fn uninstall() -> i32 {
    if !require_root() {
        return 1;
    }
    let _ = run("systemctl", &["disable", "--now", UNIT_NAME]);
    for path in [UNIT_PATH, INSTALL_BIN, CONFIG_PATH, SOCKET_PATH] {
        if let Err(error) = std::fs::remove_file(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("cannot remove {path}: {error}");
        }
    }
    run("systemctl", &["daemon-reload"])
}

pub fn start() -> i32 {
    run("systemctl", &["start", UNIT_NAME])
}
