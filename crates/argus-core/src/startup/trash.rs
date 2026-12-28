//! Moving a file to the trash of the account, as the desktops do
//! (freedesktop.org's Trash specification): it can be put back from there.

use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

/// A path as the trash records it: every byte but plain ones escaped.
fn escaped(path: &Path) -> String {
    let mut out = String::new();
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.~".contains(&byte) {
            out.push(byte.into());
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn home_trash() -> Option<PathBuf> {
    let absolute = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    absolute("XDG_DATA_HOME")
        .or_else(|| Some(absolute("HOME")?.join(".local/share")))
        .map(|data| data.join("Trash"))
}

/// Moves `file` to the trash; it stays where it is when that fails.
pub fn put(file: &Path) -> std::io::Result<()> {
    let trash = home_trash().ok_or(std::io::ErrorKind::NotFound)?;
    // SAFETY: `localtime_r` and `strftime` write only to the buffers given.
    let date = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut parts: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut parts);
        let mut text = [0u8; 32];
        let length = libc::strftime(
            text.as_mut_ptr().cast(),
            text.len(),
            c"%Y-%m-%dT%H:%M:%S".as_ptr(),
            &parts,
        );
        String::from_utf8_lossy(&text[..length]).into_owned()
    };
    put_in(&trash, file, &date)
}

fn put_in(trash: &Path, file: &Path, date: &str) -> std::io::Result<()> {
    let name = file.file_name().ok_or(std::io::ErrorKind::InvalidInput)?;
    let (files, info) = (trash.join("files"), trash.join("info"));
    std::fs::create_dir_all(&files)?;
    std::fs::create_dir_all(&info)?;
    for number in 1..1000 {
        let mut kept = name.to_owned();
        if number > 1 {
            kept.push(format!(".{number}"));
        }
        let mut record = kept.clone();
        record.push(".trashinfo");
        let record = info.join(record);
        // Making the record takes the name.
        let mut written = match std::fs::File::create_new(&record) {
            Ok(written) => written,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        let target = files.join(&kept);
        let moved = if std::fs::symlink_metadata(&target).is_ok() {
            Err(std::io::ErrorKind::AlreadyExists.into())
        } else {
            write!(
                written,
                "[Trash Info]\nPath={}\nDeletionDate={date}\n",
                escaped(file)
            )
            .and_then(|()| std::fs::rename(file, &target))
        };
        match moved {
            Ok(()) => return Ok(()),
            Err(error) => {
                let _ = std::fs::remove_file(&record);
                if error.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(error);
                }
            }
        }
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_of_one_name_are_kept_apart() {
        let directory = std::env::temp_dir().join(format!("argus-trash-{}", std::process::id()));
        let trash = directory.join("Trash");
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("my app.desktop");
        for text in ["one", "two"] {
            std::fs::write(&file, text).unwrap();
            put_in(&trash, &file, "2026-01-02T03:04:05").unwrap();
            assert!(!file.exists());
        }
        let read = |name: &str| std::fs::read_to_string(trash.join(name)).unwrap();
        assert_eq!(read("files/my app.desktop"), "one");
        assert_eq!(read("files/my app.desktop.2"), "two");
        let record = read("info/my app.desktop.2.trashinfo");
        assert!(record.contains("my%20app.desktop\nDeletionDate=2026-01-02T03:04:05\n"));
        assert!(put_in(&trash, &file, "").is_err());
        assert_eq!(std::fs::read_dir(trash.join("info")).unwrap().count(), 2);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
