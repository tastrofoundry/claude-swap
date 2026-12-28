//! Filesystem primitives: atomic publish-by-rename and small helpers.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Where a publish to `path` lands: `path` itself or, for a symlink, the end
/// of its chain.
///
/// A rename swaps a directory entry and never follows links, so renaming onto
/// a symlinked `~/.claude.json` would detach the link: the write succeeds and
/// the link's target silently stops receiving updates. Claude Code's own
/// config writer writes through the link for the same reason. A dangling final
/// hop is allowed (the write lands where it points); a loop is an error.
pub fn publish_target(path: &Path) -> io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    for _ in 0..40 {
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let dest = fs::read_link(&current)?;
                current = if dest.is_absolute() { dest } else { current.parent().unwrap_or(Path::new(".")).join(dest) };
            }
            _ => return Ok(current),
        }
    }
    Err(io::Error::other(format!("too many levels of symbolic links: {}", path.display())))
}

fn random_suffix() -> String {
    let mut buf = [0u8; 6];
    if getrandom::fill(&mut buf).is_err() {
        // Uniqueness is all that is needed here (O_EXCL does the rest).
        let nanos =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
        buf[..4].copy_from_slice(&nanos.to_le_bytes());
        buf[4..].copy_from_slice(&(std::process::id() as u16).to_le_bytes());
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn create_private(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

/// Publish `data` at `path` by temp file + rename (0600 from creation).
///
/// A reader sees the old file or the new one, never a truncated one. Claude
/// Code watches `~/.claude.json` and treats a torn read as a corrupted
/// config, so nothing in this crate writes that file any other way. A failure
/// before the rename leaves the destination untouched and removes the temp.
pub fn atomic_write(path: &Path, data: &[u8], follow_symlinks: bool) -> io::Result<()> {
    let target = if follow_symlinks { publish_target(path)? } else { path.to_path_buf() };
    let dir = target.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let prefix: String = name.chars().take(40).collect();

    let mut attempt = 0;
    let (mut file, tmp) = loop {
        let tmp = dir.join(format!("{prefix}.{}.tmp", random_suffix()));
        match create_private(&tmp) {
            Ok(f) => break (f, tmp),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempt < 8 => attempt += 1,
            Err(e) => return Err(e),
        }
    };

    let result = (|| {
        file.write_all(data)?;
        match file.sync_all() {
            Ok(()) => {}
            // Filesystems without fsync: proceed without the durability.
            Err(e) if matches!(e.raw_os_error(), Some(code) if fsync_unsupported(code)) => {}
            Err(e) => return Err(e),
        }
        drop(file);
        rename_with_retry(&tmp, &target)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(unix)]
fn fsync_unsupported(code: i32) -> bool {
    code == libc::EINVAL || code == libc::ENOTSUP || code == libc::EOPNOTSUPP || code == libc::ENOSYS
}

#[cfg(not(unix))]
fn fsync_unsupported(_code: i32) -> bool {
    false
}

/// `rename`, retried briefly on Windows where a scanner or another reader can
/// hold the destination open for a moment.
fn rename_with_retry(from: &Path, to: &Path) -> io::Result<()> {
    let mut delay = std::time::Duration::from_millis(10);
    for attempt in 0..6 {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if cfg!(windows) && attempt < 5 && transient_windows(&e) => {
                std::thread::sleep(delay);
                delay = (delay * 2).min(std::time::Duration::from_millis(250));
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

fn transient_windows(e: &io::Error) -> bool {
    // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION
    matches!(e.raw_os_error(), Some(5) | Some(32) | Some(33))
}

pub fn atomic_write_text(path: &Path, text: &str) -> io::Result<()> {
    atomic_write(path, text.as_bytes(), true)
}

/// Create a directory (and parents) readable by the owner only.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Read a file, distinguishing "absent" (`Ok(None)`) from "unreadable".
pub fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn read_optional_string(path: &Path) -> io::Result<Option<String>> {
    match read_optional(path)? {
        None => Ok(None),
        Some(bytes) => String::from_utf8(bytes).map(Some).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
    }
}

/// Whether two paths name the same directory, resolving symlinks. Unresolvable
/// paths compare unequal: treating an unknown profile as the default one is
/// what would license reading another account's credential.
pub fn same_directory(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_replaces_and_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.json");
        atomic_write_text(&p, "one").unwrap();
        atomic_write_text(&p, "two").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "two");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // No temp files left behind.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_goes_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.json");
        let link = dir.path().join("link.json");
        fs::write(&real, "old").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        atomic_write_text(&link, "new").unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&real).unwrap(), "new");
    }
}
