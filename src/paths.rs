//! Path resolution for Claude Code's files and cswap's own data directory.
//!
//! Mirrors Claude Code's own resolution so cswap reads and writes the same
//! files Claude Code does:
//!
//! - Config home: `CLAUDE_CONFIG_DIR` if set, else `~/.claude`.
//! - Global config: `<config_home>/.config.json` (legacy) when Claude Code
//!   would use it, otherwise `(CLAUDE_CONFIG_DIR || $HOME)/.claude.json`. Note
//!   the asymmetry: `.claude.json` sits in the home directory by default, not
//!   inside `.claude/`.
//! - Credentials: `.credentials.json` in the secure-storage directory, which
//!   is `CLAUDE_SECURESTORAGE_CONFIG_DIR` when that is defined (empty means
//!   `~/.claude`) and the config home otherwise.
//!
//! The data directory is shared with the Python `claude-swap`, so the two
//! tools are drop-in replacements for each other: `~/.claude-swap-backup` on
//! macOS and Windows, `$XDG_DATA_HOME/claude-swap` on Linux and WSL.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::platform::Platform;

pub const LEGACY_BACKUP_DIRNAME: &str = ".claude-swap-backup";

pub fn home_dir() -> PathBuf {
    env::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

fn env_nonempty(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.is_empty())
}

/// `CLAUDE_CONFIG_DIR` or `~/.claude`.
pub fn claude_config_home() -> PathBuf {
    match env_nonempty("CLAUDE_CONFIG_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => home_dir().join(".claude"),
    }
}

/// The default profile's config home, ignoring `CLAUDE_CONFIG_DIR`.
pub fn default_claude_config_home() -> PathBuf {
    home_dir().join(".claude")
}

/// Claude Code's choice between the legacy `.config.json` and `.claude.json`.
fn pick_global_config(legacy: PathBuf, global: PathBuf) -> PathBuf {
    let Ok(meta) = fs::metadata(&legacy) else {
        return global;
    };
    if !meta.is_file() {
        return global;
    }
    if meta.len() > 0 {
        return legacy;
    }
    // Empty legacy file wins only when it is writable and no .claude.json exists.
    #[cfg(unix)]
    let writable = {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o222 != 0
    };
    #[cfg(not(unix))]
    let writable = !meta.permissions().readonly();
    if writable && !global.exists() {
        legacy
    } else {
        global
    }
}

/// The global config file Claude Code reads for this environment.
pub fn global_config_path() -> PathBuf {
    let base = match env_nonempty("CLAUDE_CONFIG_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => home_dir(),
    };
    pick_global_config(claude_config_home().join(".config.json"), base.join(".claude.json"))
}

/// The global config of the default profile, ignoring `CLAUDE_CONFIG_DIR`.
pub fn default_global_config_path() -> PathBuf {
    pick_global_config(default_claude_config_home().join(".config.json"), home_dir().join(".claude.json"))
}

/// The plaintext credentials file Claude Code reads for this environment.
pub fn credentials_path() -> PathBuf {
    match env::var("CLAUDE_SECURESTORAGE_CONFIG_DIR") {
        Err(_) => claude_config_home().join(".credentials.json"),
        Ok(secure) if secure.is_empty() => default_claude_config_home().join(".credentials.json"),
        Ok(secure) => PathBuf::from(secure).join(".credentials.json"),
    }
}

pub fn legacy_backup_root() -> PathBuf {
    home_dir().join(LEGACY_BACKUP_DIRNAME)
}

/// cswap's data directory for the current platform.
pub fn backup_root(platform: Platform) -> PathBuf {
    if matches!(platform, Platform::Linux | Platform::Wsl) {
        if let Some(xdg) = env_nonempty("XDG_DATA_HOME") {
            // A leading `~` is expanded so values set in systemd units or
            // Dockerfiles (no shell expansion) still work. Per the XDG spec a
            // non-absolute value is ignored.
            let expanded = if xdg == "~" {
                home_dir()
            } else if let Some(rest) = xdg.strip_prefix("~/") {
                home_dir().join(rest)
            } else {
                PathBuf::from(&xdg)
            };
            if expanded.is_absolute() {
                return expanded.join("claude-swap");
            }
        }
        return home_dir().join(".local").join("share").join("claude-swap");
    }
    legacy_backup_root()
}

/// Whether `target` holds anything beyond throwaway artifacts (cache, logs).
fn target_has_meaningful_data(target: &Path) -> bool {
    let Ok(entries) = fs::read_dir(target) else {
        return false;
    };
    entries.flatten().any(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        !(name == "cache" || name == ".lock" || name.starts_with("claude-swap.log"))
    })
}

/// The interrupted-migration flag: a sibling of the data directory.
fn migration_flag_for(target: &Path) -> PathBuf {
    let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    target.parent().unwrap_or(Path::new(".")).join(format!(".{name}.migrating"))
}

/// Move the legacy `~/.claude-swap-backup` to `target` (Linux/WSL XDG path).
///
/// Guarded by a flag file touched before the move and removed after, so an
/// interrupted migration can be told apart from a foreign collision.
/// Returns whether the move ran in this call.
pub fn migrate_legacy_backup_dir(target: &Path) -> Result<bool> {
    let legacy = legacy_backup_root();
    let same = match (fs::canonicalize(&legacy), fs::canonicalize(target)) {
        (Ok(a), Ok(b)) => a == b,
        _ => legacy == target,
    };
    if same {
        return Ok(false);
    }
    let flag = migration_flag_for(target);
    if !legacy.exists() {
        let _ = fs::remove_file(&flag);
        return Ok(false);
    }
    let source = match fs::canonicalize(&legacy) {
        Ok(path) => path,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !legacy.exists() => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if target.ancestors().filter_map(|p| fs::canonicalize(p).ok()).any(|p| p.starts_with(&source)) {
        return Err(Error::Migration("XDG_DATA_HOME must be outside the legacy backup directory".into()));
    }
    let _lock = crate::lock::FileLock::acquire(&flag.with_extension("lock"))?;
    if !legacy.exists() || fs::canonicalize(target).ok().as_ref() == Some(&source) {
        return Ok(false);
    }
    let run = || -> std::io::Result<Option<String>> {
        if !flag.exists() && target.exists() {
            if target_has_meaningful_data(target) {
                return Ok(Some(format!(
                    "Both legacy ({}) and new ({}) backup paths exist. Refusing to merge or \
                     overwrite — inspect both and remove the stale one manually before re-running.",
                    legacy.display(),
                    target.display()
                )));
            }
            fs::remove_dir_all(target)?;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&flag, b"")?;
        #[cfg(unix)]
        if legacy.is_symlink() {
            std::os::unix::fs::symlink(&source, target)?;
            fs::remove_file(&legacy)?;
            fs::remove_file(&flag)?;
            return Ok(None);
        }
        if target.exists() || fs::rename(&legacy, target).is_err() {
            // Different filesystem: copy, then remove the source.
            // A previous cross-device copy may have reached the source
            // deletion step. Preserve every file now only in the target.
            resume_copy(&legacy, target)?;
            fs::remove_dir_all(&legacy)?;
        }
        fs::remove_file(&flag)?;
        Ok(None)
    };
    match run() {
        Ok(None) => Ok(true),
        Ok(Some(collision)) => Err(Error::Migration(collision)),
        Err(e) => {
            Err(Error::Migration(format!("Migration of {} → {} failed: {e}", legacy.display(), target.display())))
        }
    }
}

fn resume_copy(from: &Path, to: &Path) -> std::io::Result<()> {
    if to.is_symlink() {
        return Err(std::io::Error::other("linked migration destination"));
    }
    crate::fsutil::create_private_dir(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let dest = to.join(entry.file_name());
        let ty = entry.file_type()?;
        if ty.is_dir() {
            resume_copy(&entry.path(), &dest)?;
        } else {
            if fs::symlink_metadata(&dest).is_ok() {
                fs::remove_file(&dest)?;
            }
            #[cfg(unix)]
            if ty.is_symlink() {
                std::os::unix::fs::symlink(fs::read_link(entry.path())?, dest)?;
                continue;
            }
            fs::copy(entry.path(), dest)?;
        }
    }
    Ok(())
}

pub fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dest = to.join(entry.file_name());
        if ty.is_dir() {
            copy_tree(&entry.path(), &dest)?;
        } else if ty.is_symlink() {
            #[cfg(unix)]
            std::os::unix::fs::symlink(fs::read_link(entry.path())?, &dest)?;
            #[cfg(not(unix))]
            fs::copy(entry.path(), &dest).map(|_| ())?;
        } else {
            fs::copy(entry.path(), &dest)?;
        }
    }
    Ok(())
}

/// Every path cswap owns under its data directory.
#[derive(Clone, Debug)]
pub struct DataPaths {
    pub root: PathBuf,
    pub sequence_file: PathBuf,
    pub configs_dir: PathBuf,
    pub credentials_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub sessions_dir: PathBuf,
    pub lock_file: PathBuf,
    pub log_file: PathBuf,
}

impl DataPaths {
    pub fn new(root: PathBuf) -> Self {
        DataPaths {
            sequence_file: root.join("sequence.json"),
            configs_dir: root.join("configs"),
            credentials_dir: root.join("credentials"),
            cache_dir: root.join("cache"),
            sessions_dir: root.join("sessions"),
            lock_file: root.join(".lock"),
            log_file: root.join("claude-swap.log"),
            root,
        }
    }

    pub fn config_backup(&self, num: &str, email: &str) -> PathBuf {
        self.configs_dir.join(format!(".claude-config-{num}-{email}.json"))
    }

    pub fn enc_backup(&self, num: &str, email: &str) -> PathBuf {
        self.credentials_dir.join(format!(".creds-{num}-{email}.enc"))
    }

    pub fn enc_prev_backup(&self, num: &str, email: &str) -> PathBuf {
        self.credentials_dir.join(format!(".creds-{num}-{email}.enc.prev"))
    }
}
