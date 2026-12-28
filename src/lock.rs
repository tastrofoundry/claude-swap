//! Locks: cswap's own cross-process file lock, and cooperation with Claude
//! Code's advisory directory locks.
//!
//! Claude Code guards its OAuth token refresh and its `~/.claude.json` writes
//! with the npm `proper-lockfile` protocol:
//!
//! - The lock artifact is a **directory**; `mkdir` atomicity is the mutex.
//! - A refresh takes two locks, in order: `<config-home>/.oauth_refresh.lock`
//!   then the legacy `<config-home>.lock` (`~/.claude.lock`). Both are stale
//!   only past 60s, and live holders touch them every 5s.
//! - The config lock (`~/.claude.json.lock`) is stale after 10s.
//!
//! Holding these while swapping credentials closes the one real race with a
//! running Claude Code: its refresh reads credentials, refreshes over the
//! network and saves, all under the credential locks, so a swap landing in
//! that window would be overwritten by the refreshed old-account token.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use crate::error::{Error, Result};
use crate::paths;

/// Cross-process exclusive lock on a file (`flock` on Unix, `LockFileEx` on
/// Windows), compatible with the Python tool's lock on the same path.
pub struct FileLock {
    file: File,
}

impl FileLock {
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

    pub fn acquire(path: &Path) -> Result<FileLock> {
        Self::acquire_timeout(path, Self::DEFAULT_TIMEOUT)?
            .ok_or_else(|| Error::Lock("Failed to acquire lock - another instance may be running".into()))
    }

    /// `Ok(None)` when the lock stayed held for the whole `timeout`.
    pub fn acquire_timeout(path: &Path, timeout: Duration) -> Result<Option<FileLock>> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
        let deadline = Instant::now() + timeout;
        // Short holds are the norm, so retry quickly at first and back off
        // to the 100 ms cadence the Python tool polls at.
        let mut pause = Duration::from_millis(2);
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(FileLock { file })),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(e)) => return Err(Error::Io(e)),
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            thread::sleep((deadline - now).min(pause));
            pause = (pause * 2).min(Duration::from_millis(100));
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

pub const CREDENTIALS_STALENESS: Duration = Duration::from_secs(60);
pub const CONFIG_STALENESS: Duration = Duration::from_secs(10);
const TOUCH_INTERVAL: Duration = Duration::from_secs(3);
/// Per-lock budget. Claude Code holds the credentials lock for one token
/// round trip and the config lock for a local read-modify-write; 9s outlasts
/// both without stalling the CLI forever.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(9);
const DECLINE_BACKOFF: Duration = Duration::from_millis(50);
const TAKEOVER_STALENESS: Duration = Duration::from_secs(5);

/// `~/.claude.lock`: the legacy credential lock Claude Code still takes.
pub fn credentials_lock_dir() -> PathBuf {
    let home = paths::claude_config_home();
    let name = home.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    home.parent().unwrap_or(Path::new(".")).join(format!("{name}.lock"))
}

/// `<config-home>/.oauth_refresh.lock`: Claude Code's primary refresh lock.
pub fn oauth_refresh_lock_dir() -> PathBuf {
    paths::claude_config_home().join(".oauth_refresh.lock")
}

/// `~/.claude.json.lock`: guards the global config file.
pub fn config_lock_dir() -> PathBuf {
    let path = paths::global_config_path();
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    path.parent().unwrap_or(Path::new(".")).join(format!("{name}.lock"))
}

fn age_of(path: &Path) -> io::Result<Duration> {
    let mtime = fs::metadata(path)?.modified()?;
    Ok(SystemTime::now().duration_since(mtime).unwrap_or(Duration::ZERO))
}

/// Sleep at most what is left of the budget.
fn nap(want: Duration, start: Instant, timeout: Duration) {
    let elapsed = start.elapsed();
    if elapsed < timeout {
        thread::sleep(want.min(timeout - elapsed));
    }
}

/// Remove `lock_dir` if it is still stale, serialized through a sibling
/// `.takeover` directory so two waiters that saw the same dead holder cannot
/// both remove it (the second would hit the first one's fresh lock).
fn remove_if_still_stale(lock_dir: &Path, staleness: Duration) -> bool {
    let name = lock_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let takeover = lock_dir.with_file_name(format!("{name}.takeover"));
    match fs::create_dir(&takeover) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if let Ok(meta) = fs::symlink_metadata(&takeover) {
                let old = meta
                    .modified()
                    .ok()
                    .and_then(|m| SystemTime::now().duration_since(m).ok())
                    .is_some_and(|age| age > TAKEOVER_STALENESS);
                if old && fs::remove_dir(&takeover).is_err() {
                    let _ = fs::remove_file(&takeover);
                }
            }
            return false;
        }
        Err(_) => return false,
    }
    let removed = match age_of(lock_dir) {
        Ok(age) if age > staleness => match fs::remove_dir(lock_dir) {
            Ok(()) => true,
            Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => {
                let Ok(suffix) = getrandom::u64() else { return false };
                let aside = lock_dir.with_file_name(format!("{name}.stale-{suffix:x}"));
                age_of(lock_dir).is_ok_and(|age| age > staleness) && fs::rename(lock_dir, aside).is_ok()
            }
            Err(_) => false,
        },
        _ => false,
    };
    let _ = fs::remove_dir(&takeover);
    removed
}

fn jitter() -> Duration {
    let mut b = [0u8; 1];
    let _ = getrandom::fill(&mut b);
    Duration::from_millis(250 + (b[0] as u64 * 250) / 255)
}

/// A held `proper-lockfile`-compatible directory lock. Its mtime is touched
/// in the background so other holders don't deem it stale; dropped, the
/// directory is removed.
pub struct DirLock {
    dir: PathBuf,
    #[cfg(unix)]
    handle: Arc<File>,
    #[cfg(not(unix))]
    created: SystemTime,
    stop: Arc<AtomicBool>,
    toucher: Option<JoinHandle<()>>,
}

impl DirLock {
    pub fn acquire(lock_dir: &Path, timeout: Duration, staleness: Duration) -> Result<DirLock> {
        if let Some(parent) = lock_dir.parent() {
            fs::create_dir_all(parent)?;
        }
        let start = Instant::now();
        loop {
            match fs::create_dir(lock_dir) {
                Ok(()) => break,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(Error::Io(e)),
            }
            if start.elapsed() > timeout {
                let name = lock_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                return Err(Error::ClaudeLockTimeout(format!(
                    "Could not acquire {name} — Claude Code appears to be refreshing credentials. \
                     Retry in a few seconds."
                )));
            }
            match age_of(lock_dir) {
                // A dangling symlink answers "exists" to mkdir and "not
                // found" to stat; back off rather than spin.
                Err(_) => nap(DECLINE_BACKOFF, start, timeout),
                Ok(age) if age > staleness => {
                    // Dead holder per the protocol: remove and retake.
                    if !remove_if_still_stale(lock_dir, staleness) {
                        nap(DECLINE_BACKOFF, start, timeout);
                    }
                }
                Ok(_) => nap(jitter(), start, timeout),
            }
        }

        // Keep the original inode open so even a deleted lock cannot be
        // confused with a new holder at the same path.
        #[cfg(unix)]
        let handle = Arc::new(File::open(lock_dir)?);
        #[cfg(not(unix))]
        let created = fs::metadata(lock_dir)?.created()?;
        let stop = Arc::new(AtomicBool::new(false));
        let toucher = {
            let stop = Arc::clone(&stop);
            #[cfg(unix)]
            let handle = handle.clone();
            #[cfg(not(unix))]
            let dir = lock_dir.to_path_buf();
            thread::spawn(move || {
                let mut slept = Duration::ZERO;
                let tick = Duration::from_millis(50);
                while !stop.load(Ordering::Relaxed) {
                    thread::sleep(tick);
                    slept += tick;
                    if slept >= TOUCH_INTERVAL {
                        slept = Duration::ZERO;
                        #[cfg(unix)]
                        let result = handle.set_modified(SystemTime::now());
                        #[cfg(not(unix))]
                        let result = File::open(&dir).and_then(|f| f.set_modified(SystemTime::now()));
                        match result {
                            Ok(()) => {}
                            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
                            Err(_) => {}
                        }
                    }
                }
            })
        };
        Ok(DirLock {
            #[cfg(unix)]
            handle,
            #[cfg(not(unix))]
            created,
            dir: lock_dir.to_path_buf(),
            stop,
            toucher: Some(toucher),
        })
    }
}

impl Drop for DirLock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.toucher.take() {
            let _ = handle.join();
        }
        let Ok(current) = fs::symlink_metadata(&self.dir) else { return };
        #[cfg(unix)]
        let ours = {
            use std::os::unix::fs::MetadataExt;
            self.handle.metadata().is_ok_and(|m| m.dev() == current.dev() && m.ino() == current.ino())
        };
        #[cfg(not(unix))]
        let ours = current.created().ok() == Some(self.created);
        if ours {
            let _ = fs::remove_dir(&self.dir);
        }
    }
}

/// Claude Code's credential-refresh locks, taken in Claude Code's own order
/// so a waiting cswap and a waiting Claude Code can never deadlock.
pub struct ClaudeCredentialsLock {
    // Dropped in declaration order: legacy first, then primary (reverse of
    // acquisition).
    _legacy: DirLock,
    _primary: DirLock,
}

pub fn claude_credentials_lock() -> Result<ClaudeCredentialsLock> {
    let primary = DirLock::acquire(&oauth_refresh_lock_dir(), DEFAULT_TIMEOUT, CREDENTIALS_STALENESS)?;
    let legacy = DirLock::acquire(&credentials_lock_dir(), DEFAULT_TIMEOUT, CREDENTIALS_STALENESS)?;
    Ok(ClaudeCredentialsLock { _legacy: legacy, _primary: primary })
}

pub fn claude_config_lock() -> Result<DirLock> {
    DirLock::acquire(&config_lock_dir(), DEFAULT_TIMEOUT, CONFIG_STALENESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_lock_excludes_a_second_holder() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".lock");
        let first = FileLock::acquire(&p).unwrap();
        assert!(FileLock::acquire_timeout(&p, Duration::from_millis(150)).unwrap().is_none());
        drop(first);
        assert!(FileLock::acquire_timeout(&p, Duration::from_millis(150)).unwrap().is_some());
    }

    #[test]
    fn dir_lock_is_released_on_drop_and_times_out_when_held() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.lock");
        let held = DirLock::acquire(&p, Duration::from_secs(1), Duration::from_secs(60)).unwrap();
        assert!(p.is_dir());
        let err = DirLock::acquire(&p, Duration::from_millis(200), Duration::from_secs(60));
        assert!(matches!(err, Err(Error::ClaudeLockTimeout(_))));
        drop(held);
        assert!(!p.exists());
    }

    #[test]
    fn replacement_directory_survives_original_guards_drop() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.lock");
        let held = DirLock::acquire(&p, Duration::from_secs(1), CONFIG_STALENESS).unwrap();
        fs::rename(&p, dir.path().join("old")).unwrap();
        fs::create_dir(&p).unwrap();
        drop(held);
        assert!(p.exists());
    }

    #[test]
    fn stale_dir_lock_is_taken_over() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.lock");
        fs::create_dir(&p).unwrap();
        fs::write(p.join("preserved"), b"data").unwrap();
        let old = SystemTime::now() - Duration::from_secs(120);
        File::open(&p).unwrap().set_modified(old).unwrap();
        let held = DirLock::acquire(&p, Duration::from_secs(2), Duration::from_secs(60)).unwrap();
        drop(held);
        assert!(!p.exists());
    }
}
