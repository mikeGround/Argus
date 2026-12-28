//! Starts programs on Linux: the command Argus was given, a folder, a
//! document or an address, and any of them as root through polkit.

use std::io;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::{Existing, TaskError, TaskIdentity, TaskOptions, split_command};

/// `pkexec` ends with this when the password prompt was dismissed.
const DISMISSED: i32 = 126;

/// What a command line starts.
#[derive(Debug, PartialEq, Eq)]
enum Target {
    Program(PathBuf, Vec<String>),
    /// Opened by the program the desktop opens such things with.
    Desktop(String),
}

pub fn launch_with(_owner: usize, options: TaskOptions) -> Result<(), TaskError> {
    let target = target(&options.command, find)?;
    match (options.effective_identity(), target) {
        (TaskIdentity::Standard, Target::Program(program, args)) => {
            detach(Command::new(program).args(args)).map(drop)
        }
        (TaskIdentity::Standard, Target::Desktop(target)) => open(&target),
        (TaskIdentity::Administrator, Target::Program(program, args)) => as_root(&program, &args),
        // Documents and folders open in a program of the desktop's, which
        // does not run as root.
        (TaskIdentity::Administrator, Target::Desktop(_)) => {
            Err(TaskError::code("not a program", 1155))
        }
        _ => Err(TaskError::code("unsupported identity", 50)),
    }
}

/// Opens a folder, a document or an address with the desktop's own program.
pub fn open(target: impl AsRef<std::ffi::OsStr>) -> Result<(), TaskError> {
    detach(Command::new("xdg-open").arg(target)).map(drop)
}

/// Starts a program in a session of its own, so that it neither ends with
/// Argus nor writes to its terminal, and collects it when it ends.
fn detach(command: &mut Command) -> Result<(), TaskError> {
    let mut child = own_session(command).spawn().map_err(|e| failed(&e))?;
    let _ = std::thread::Builder::new()
        .name("argus-child".into())
        .stack_size(64 * 1024)
        .spawn(move || child.wait());
    Ok(())
}

fn own_session(command: &mut Command) -> &mut Command {
    if let Some(home) = std::env::home_dir().filter(|home| home.is_dir()) {
        command.current_dir(home);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: `setsid` may be called between fork and exec.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        })
    }
}

/// Runs a program as root once polkit has let the account. The prompt is
/// waited for, the program is not.
fn as_root(program: &Path, args: &[String]) -> Result<(), TaskError> {
    let mut child = own_session(Command::new("pkexec").arg(program).args(args))
        .spawn()
        .map_err(|e| failed(&e))?;
    let _ = std::thread::Builder::new()
        .name("argus-child".into())
        .stack_size(64 * 1024)
        .spawn(move || {
            if let Ok(status) = child.wait()
                && status.code() == Some(DISMISSED)
            {
                log::info!("run as root: the password prompt was dismissed");
            }
        });
    Ok(())
}

fn target(command: &str, find: impl Fn(&str) -> Option<PathBuf>) -> Result<Target, TaskError> {
    let (file, tail) = split_command(command, |path| {
        // A bare name is looked up on `PATH`, not in the current folder.
        let path = path.contains('/').then(|| expanded(path))?;
        std::fs::metadata(path).ok().map(|meta| {
            if meta.is_file() {
                Existing::File
            } else {
                Existing::Other
            }
        })
    })?;
    let args = arguments(tail)?;
    if is_address(file) {
        return Ok(Target::Desktop(command.trim().to_owned()));
    }
    let path = expanded(file);
    if path.components().count() > 1 || path.is_absolute() {
        let meta = std::fs::metadata(&path).map_err(|e| failed(&e))?;
        return Ok(if meta.is_file() && executable(&meta) {
            Target::Program(path, args)
        } else {
            Target::Desktop(path.to_string_lossy().into_owned())
        });
    }
    match find(file) {
        Some(program) => Ok(Target::Program(program, args)),
        None => Err(TaskError::code("program", 2)),
    }
}

/// `~` stands for the home folder, as in a shell.
fn expanded(path: &str) -> PathBuf {
    let home = match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            std::env::home_dir().map(|home| home.join(rest.trim_start_matches('/')))
        }
        _ => None,
    };
    home.unwrap_or_else(|| path.into())
}

/// `https://…`, `mailto:…`: a scheme before a colon, and no path before it.
fn is_address(text: &str) -> bool {
    let Some((scheme, _)) = text.split_once(':') else {
        return false;
    };
    scheme.len() > 1
        && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

fn executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    meta.permissions().mode() & 0o111 != 0
}

/// The program of this name on `PATH`.
fn find(name: &str) -> Option<PathBuf> {
    let folders = std::env::var_os("PATH")?;
    std::env::split_paths(&folders)
        .map(|folder| folder.join(name))
        .find(|path| std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && executable(&meta)))
}

/// Splits arguments as a shell quotes them. Nothing is expanded.
fn arguments(text: &str) -> Result<Vec<String>, TaskError> {
    let mut all = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(open), c) if c == open => quote = None,
            (Some('"'), '\\') => {
                let next = chars.next().unwrap_or('\\');
                let word = word.get_or_insert_default();
                if !matches!(next, '"' | '\\' | '$' | '`') {
                    word.push('\\');
                }
                word.push(next);
            }
            (Some(_), c) => word.get_or_insert_default().push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, '\\') => word
                .get_or_insert_default()
                .push(chars.next().unwrap_or('\\')),
            (None, c) if c.is_whitespace() => all.extend(word.take()),
            (None, c) => word.get_or_insert_default().push(c),
        }
    }
    if quote.is_some() {
        return Err(TaskError::code("quote", 87));
    }
    all.extend(word);
    Ok(all)
}

/// The system's error, by the kinds `TaskError` tells apart.
fn failed(error: &io::Error) -> TaskError {
    let mut failure = TaskError::code(
        "start",
        match error.kind() {
            io::ErrorKind::NotFound => 2,
            io::ErrorKind::PermissionDenied => 5,
            io::ErrorKind::InvalidInput => 87,
            _ => 50,
        },
    );
    failure.code = error.raw_os_error().unwrap_or(0) as u32;
    failure
}

#[cfg(test)]
mod tests {
    use super::{Target, arguments, is_address, target};

    fn resolve(command: &str) -> Target {
        target(command, |name| {
            (name == "editor").then(|| "/opt/contoso/editor".into())
        })
        .unwrap()
    }

    #[test]
    fn arguments_are_quoted_as_in_a_shell() {
        assert_eq!(
            arguments(r#"one "two three" 'fo"ur' fi\ ve "" a"b"c "x\"y\z""#).unwrap(),
            ["one", "two three", "fo\"ur", "fi ve", "", "abc", "x\"y\\z"]
        );
        assert!(arguments("").unwrap().is_empty());
        assert!(arguments("'open").is_err());
        assert!(arguments("\"open").is_err());
    }

    #[test]
    fn a_program_a_folder_and_an_address_are_told_apart() {
        assert_eq!(
            resolve("editor -n 'a b'"),
            Target::Program(
                "/opt/contoso/editor".into(),
                vec!["-n".into(), "a b".into()]
            )
        );
        assert_eq!(
            resolve("/bin/sh -c true"),
            Target::Program("/bin/sh".into(), vec!["-c".into(), "true".into()])
        );
        assert_eq!(resolve("/usr"), Target::Desktop("/usr".into()));
        assert_eq!(
            resolve("/etc/passwd"),
            Target::Desktop("/etc/passwd".into())
        );
        assert_eq!(
            resolve("https://example.com/a?b=c"),
            Target::Desktop("https://example.com/a?b=c".into())
        );
        assert!(target("missing-program", |_| None).is_err());
        assert!(target("/missing/program", |_| None).is_err());
    }

    #[test]
    fn only_a_scheme_makes_an_address() {
        assert!(is_address("mailto:someone@example.com"));
        assert!(!is_address("/home/a:b"));
        assert!(!is_address("C:\\Tools"));
        assert!(!is_address("editor"));
    }

    #[test]
    fn a_started_program_is_collected_when_it_ends() {
        super::detach(&mut std::process::Command::new("true")).unwrap();
        assert!(super::detach(&mut std::process::Command::new("/missing/program")).is_err());
    }
}
