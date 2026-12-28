//! File logger. Appends to `claude-swap.log` in the data directory, the same
//! file the Python tool writes, so one log tells the whole story when both
//! are in use. Never logs secrets: callers pass token tags, not tokens.
//!
//! The file is opened on the first record, so a command that logs nothing
//! creates and touches nothing.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Rotate once the log passes this size, keeping three previous files
/// (`.1` newest), as the Python tool does.
const MAX_BYTES: u64 = 1024 * 1024;
const BACKUPS: u32 = 3;

struct Logger {
    path: PathBuf,
    file: Mutex<Option<File>>,
    debug: bool,
}

static LOGGER: OnceLock<Logger> = OnceLock::new();

fn numbered(path: &Path, n: u32) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{n}"));
    PathBuf::from(name)
}

fn rotate_if_large(path: &Path) {
    if !fs::metadata(path).map(|m| m.len() > MAX_BYTES).unwrap_or(false) {
        return;
    }
    for n in (1..BACKUPS).rev() {
        let _ = fs::rename(numbered(path, n), numbered(path, n + 1));
    }
    let _ = fs::rename(path, numbered(path, 1));
}

/// Create the log's directory owner-only when it does not exist yet. An
/// existing directory keeps the mode it has.
fn create_log_dir(dir: &Path) -> Option<()> {
    if dir.is_dir() {
        return Some(());
    }
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent).ok()?;
    }
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(dir) {
        Ok(()) => Some(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Some(()),
        Err(_) => None,
    }
}

/// Open the log for appending, owner-only: lines can name an account's
/// email. The mode is also tightened on a log an older version created
/// with the umask's.
fn open(path: &Path) -> Option<File> {
    if let Some(parent) = path.parent() {
        create_log_dir(parent)?;
    }
    rotate_if_large(path);
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }
    Some(file)
}

/// Install the logger. Only the first call takes effect.
pub fn init(path: &Path, debug: bool) {
    let _ = LOGGER.set(Logger { path: path.to_path_buf(), file: Mutex::new(None), debug });
}

fn write(level: &str, message: &str) {
    let Some(logger) = LOGGER.get() else { return };
    if level == "DEBUG" && !logger.debug {
        return;
    }
    let now = chrono::Local::now();
    let line = format!("{} - {} - {}\n", now.format("%Y-%m-%d %H:%M:%S,%3f"), level, message);
    // Logging is best-effort and must never stop a command.
    if let Ok(mut guard) = logger.file.lock() {
        if guard.is_none() {
            *guard = open(&logger.path);
        }
        if let Some(file) = guard.as_mut() {
            let _ = file.write_all(line.as_bytes());
        }
    }
    if logger.debug {
        eprintln!("{level}: {message}");
    }
}

pub fn debug(message: impl AsRef<str>) {
    write("DEBUG", message.as_ref());
}

pub fn info(message: impl AsRef<str>) {
    write("INFO", message.as_ref());
}

pub fn warn(message: impl AsRef<str>) {
    write("WARNING", message.as_ref());
}

pub fn error(message: impl AsRef<str>) {
    write("ERROR", message.as_ref());
}
