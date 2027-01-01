//! `argus-helperd`: the Linux privileged helper for Argus.
//!
//! `argus-helperd serve` is the daemon systemd runs as root (see the crate
//! documentation for the protocol). `install`, `uninstall` and `start` set
//! the service up; Argus runs them through `pkexec`, so an administrator
//! approves each one in the desktop's own authentication dialog.

#[cfg(target_os = "linux")]
mod connections;
#[cfg(target_os = "linux")]
mod daemon;
#[cfg(target_os = "linux")]
mod energy;
#[cfg(target_os = "linux")]
mod files;
#[cfg(target_os = "linux")]
mod processes;
#[cfg(target_os = "linux")]
mod reply;
#[cfg(target_os = "linux")]
mod setup;

#[cfg(target_os = "linux")]
fn main() {
    use argus_helper_linux::{BINARY_NAME, PROTOCOL_VERSION};

    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = args.get(1..).unwrap_or_default();
    std::process::exit(match args.first().map(String::as_str) {
        Some("serve") => daemon::serve(rest),
        Some("install") => setup::install(rest),
        Some("uninstall") => setup::uninstall(),
        Some("start") => setup::start(),
        Some("version") => {
            println!("{} {}", env!("CARGO_PKG_VERSION"), PROTOCOL_VERSION);
            0
        }
        _ => {
            eprintln!(
                "usage: {BINARY_NAME} serve [--socket PATH] [--allow-uid UID]\n       \
                 {BINARY_NAME} install [--uid UID] | uninstall | start | version"
            );
            2
        }
    });
}

/// The value after `name`.
#[cfg(target_os = "linux")]
fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|at| args.get(at + 1))
        .map(String::as_str)
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("argus-helperd runs only on Linux");
    std::process::exit(2);
}
