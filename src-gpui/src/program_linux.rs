//! Where this program is started from. An AppImage runs from a mount that is
//! gone once it exits: what outlives this run (starting at sign-in, an AI
//! client's settings, a restart) has to name the AppImage itself.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static APPIMAGE: OnceLock<Option<PathBuf>> = OnceLock::new();

/// The AppImage `exe` runs from, by what its runtime says. The variables also
/// reach other programs that an AppImage starts, so the mount has to match.
fn appimage_of(exe: &Path, image: Option<PathBuf>, mount: Option<PathBuf>) -> Option<PathBuf> {
    image.filter(|image| image.is_absolute() && mount.is_some_and(|mount| exe.starts_with(mount)))
}

/// Remembers the AppImage, and keeps its variables from the programs Argus
/// starts, which are not in it.
///
/// Must run before any other thread starts: it changes the environment.
pub fn init() {
    let of = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let image = std::env::current_exe()
        .ok()
        .and_then(|exe| appimage_of(&exe, of("APPIMAGE"), of("APPDIR")));
    let _ = APPIMAGE.set(image);
    for name in ["APPIMAGE", "APPDIR", "ARGV0", "OWD"] {
        // SAFETY: the only thread so far, as the caller promises.
        unsafe { std::env::remove_var(name) };
    }
}

pub fn is_appimage() -> bool {
    matches!(APPIMAGE.get(), Some(Some(_)))
}

/// The file that starts this program again.
pub fn path() -> std::io::Result<PathBuf> {
    match APPIMAGE.get() {
        Some(Some(image)) => Ok(image.clone()),
        _ => std::env::current_exe(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_programs_own_appimage_counts() {
        let of = |exe: &str, image: &str, mount: Option<&str>| {
            appimage_of(Path::new(exe), Some(image.into()), mount.map(PathBuf::from))
        };
        let image = "/apps/Argus.AppImage";
        let exe = "/tmp/.mount_ArgusX/usr/bin/argus";
        assert_eq!(
            of(exe, image, Some("/tmp/.mount_ArgusX")),
            Some(PathBuf::from(image))
        );
        // Started from a terminal that is an AppImage itself.
        assert_eq!(
            of("/opt/argus/argus", image, Some("/tmp/.mount_Term")),
            None
        );
        assert_eq!(of(exe, image, None), None);
        assert_eq!(of(exe, "Argus.AppImage", Some("/tmp/.mount_ArgusX")), None);
    }
}
