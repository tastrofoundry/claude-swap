//! macOS Keychain access through the system `security` tool.
//!
//! Deliberately the CLI, not Security.framework. Keychain items remember
//! which program created them: an item written in-process is bound to the
//! calling binary, and macOS shows a "wants to use your keychain" prompt when
//! a different binary (a rebuilt cswap, or Claude Code, which also uses
//! `security`) reads it. `/usr/bin/security` never changes, so creator ==
//! reader for cswap, Claude Code and the Python claude-swap alike, and reads
//! stay silent.
//!
//! The read/write/delete shapes mirror Claude Code's own implementation:
//!
//! - `set` hex-encodes the value (`-X`) and pipes the command through
//!   `security -i` so the secret never appears in process argv. It falls back
//!   to argv only when the line would overflow `security -i`'s 4096-byte
//!   stdin buffer, which would otherwise truncate mid-argument.
//! - `get` uses `find-generic-password -w` and treats exit code 44 as "not
//!   found"; any other non-zero exit is an error, so a genuine miss can be
//!   told apart from a locked or denied Keychain.
//!
//! Values must be printable text: `-w` prints non-printable data hex-encoded.
//! Credentials are ASCII JSON, so the round trip is identity.

use std::fmt;
#[cfg(debug_assertions)]
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::proc::{self, ProcError, ProcOutput};

/// `security -i` reads stdin with a 4096-byte buffer; 64 bytes of headroom.
const SECURITY_STDIN_LINE_LIMIT: usize = 4096 - 64;
/// errSecItemNotFound as surfaced by find/delete-generic-password.
const NOT_FOUND_RC: i32 = 44;
/// Bound every spawn so a wedged Keychain (a locked login keychain prompting
/// for an unlock that never comes on a headless host) cannot hang the CLI.
const TIMEOUT: Duration = Duration::from_secs(5);
/// Absolute path, never resolved through PATH: an attacker-controlled
/// `security` earlier on PATH must not be able to intercept secrets.
const SECURITY: &str = "/usr/bin/security";

#[derive(Debug, Clone)]
pub enum KeychainError {
    Failed(String),
    Timeout(String),
    Unavailable(String),
}

impl fmt::Display for KeychainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeychainError::Failed(m) | KeychainError::Timeout(m) | KeychainError::Unavailable(m) => f.write_str(m),
        }
    }
}

pub type KcResult<T> = Result<T, KeychainError>;

/// Generic-password storage. `get` returns `Ok(None)` for an absent item;
/// `delete` of an absent item is a success.
pub trait Keychain: Send + Sync {
    fn get(&self, service: &str, account: &str) -> KcResult<Option<String>>;
    fn set(&self, service: &str, account: &str, password: &str) -> KcResult<()>;
    fn delete(&self, service: &str, account: &str) -> KcResult<()>;
}

/// The account name Claude Code keys its Keychain items by: `$USER`, then the
/// OS username, then a stable fallback. Must match exactly, or cswap and
/// Claude Code would look at different items on hosts where `$USER` is unset.
pub fn keychain_account_name() -> String {
    if let Ok(user) = std::env::var("USER") {
        if !user.is_empty() {
            return user;
        }
    }
    #[cfg(unix)]
    {
        if let Some(name) = os_username() {
            return name;
        }
    }
    "claude-code-user".to_string()
}

#[cfg(unix)]
fn os_username() -> Option<String> {
    // SAFETY: getpwuid_r writes into the buffers we own; the returned pointer
    // is only read while `buf` is alive.
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = vec![0u8; 4096];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc =
            libc::getpwuid_r(libc::geteuid(), &mut pwd, buf.as_mut_ptr() as *mut libc::c_char, buf.len(), &mut result);
        if rc != 0 || result.is_null() || pwd.pw_name.is_null() {
            return None;
        }
        let name = std::ffi::CStr::from_ptr(pwd.pw_name).to_string_lossy().into_owned();
        (!name.is_empty()).then_some(name)
    }
}

/// One stamped file: `(name, inode, mtime seconds, mtime nanoseconds, size)`.
pub type StampEntry = (String, u64, i64, i64, u64);
/// A stamp of a keychain directory: the directory and its stamped files.
pub type KeychainStamp = (std::path::PathBuf, Vec<StampEntry>);

/// `(inode, mtime seconds, mtime nanoseconds, size)` of one path, for
/// callers gating work on "did it move". `None` when it cannot be stated.
pub fn file_stamp(path: &std::path::Path) -> Option<(u64, i64, i64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((meta.ino(), meta.mtime(), meta.mtime_nsec(), meta.len()))
    }
    #[cfg(not(unix))]
    {
        let modified = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some((0, modified.as_secs() as i64, modified.subsec_nanos() as i64, meta.len()))
    }
}

/// A stamp of the `*.keychain*` files under `root` (so a non-login default
/// keychain counts too): every write to a keychain moves a file's mtime
/// (size alone does not, measured upstream). The data-protection keychain
/// (`~/Library/Keychains/<uuid>/`) is not stamped: `security` reaches it
/// only for items stored with that flag, which this tool never does.
/// `None` where there is no stat-able keychain file.
pub fn keychain_stamp_at(root: &std::path::Path) -> Option<KeychainStamp> {
    let mut files: Vec<StampEntry> = Vec::new();
    for entry in std::fs::read_dir(root).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.contains(".keychain") {
            continue;
        }
        let (ino, sec, nsec, size) = file_stamp(&entry.path())?;
        files.push((name, ino, sec, nsec, size));
    }
    if files.is_empty() {
        return None;
    }
    files.sort();
    Some((root.to_path_buf(), files))
}

/// [`keychain_stamp_at`] for the login keychains directory of this user.
pub fn keychain_stamp() -> Option<KeychainStamp> {
    keychain_stamp_at(&crate::paths::home_dir().join("Library").join("Keychains"))
}

/// Run `security` with a hard timeout.
fn run_security(args: &[&str], stdin: Option<&str>, what: &str) -> KcResult<ProcOutput> {
    let mut command = Command::new(SECURITY);
    command.args(args);
    proc::run_with_timeout(command, stdin, TIMEOUT).map_err(|e| match e {
        ProcError::Spawn(e) => KeychainError::Unavailable(format!("could not run {SECURITY}: {e}")),
        ProcError::Timeout => KeychainError::Timeout(format!("security {what} timed out after {}s", TIMEOUT.as_secs())),
        ProcError::Wait(e) => KeychainError::Failed(format!("security {what} could not be awaited: {e}")),
    })
}

/// Quote a value for a `security -i` command line, which is re-parsed
/// shell-style.
fn quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(DIGITS[(b >> 4) as usize] as char);
        s.push(DIGITS[(b & 0xf) as usize] as char);
    }
    s
}

fn stdin_command(service: &str, account: &str, hex_value: &str) -> String {
    format!("add-generic-password -U -a {} -s {} -X {}\n", quote(account), quote(service), hex_value)
}

/// Whether a value can be stored through `security -i`'s stdin, where no
/// other user can see it. A longer command would have to go in argv.
pub fn fits_stdin(service: &str, account: &str, value: &str) -> bool {
    // Two hex digits per byte; the rest of the line is fixed.
    stdin_command(service, account, "").len() + 2 * value.len() <= SECURITY_STDIN_LINE_LIMIT
}

/// The real login Keychain, via `/usr/bin/security`.
pub struct SecurityCli;

impl Keychain for SecurityCli {
    fn get(&self, service: &str, account: &str) -> KcResult<Option<String>> {
        let out = run_security(
            &["find-generic-password", "-a", account, "-w", "-s", service],
            None,
            "find-generic-password",
        )?;
        match out.code {
            // `-w` prints the value followed by exactly one newline.
            Some(0) => Ok(Some(out.stdout.strip_suffix('\n').unwrap_or(&out.stdout).to_string())),
            Some(NOT_FOUND_RC) => Ok(None),
            code => Err(KeychainError::Failed(format!(
                "security find-generic-password failed (rc={}): {}",
                code.map_or("signal".to_string(), |c| c.to_string()),
                out.stderr.trim()
            ))),
        }
    }

    fn set(&self, service: &str, account: &str, password: &str) -> KcResult<()> {
        let hex_value = hex(password.as_bytes());
        let command = stdin_command(service, account, &hex_value);
        let out = if command.len() <= SECURITY_STDIN_LINE_LIMIT {
            run_security(&["-i"], Some(&command), "add-generic-password")?
        } else {
            // Would overflow the stdin line buffer. Hex in argv can be read
            // by other users of the machine while the command runs, but the
            // alternative is a silently truncated (corrupt) entry. Only items
            // Claude Code itself must find in the Keychain get this far: the
            // store keeps its own long copies in files instead (see
            // `fits_stdin`). Errors from this branch never carry the argv.
            run_security(
                &["add-generic-password", "-U", "-a", account, "-s", service, "-X", &hex_value],
                None,
                "add-generic-password",
            )?
        };
        match out.code {
            Some(0) => Ok(()),
            code => Err(KeychainError::Failed(format!(
                "security add-generic-password failed (rc={}): {}",
                code.map_or("signal".to_string(), |c| c.to_string()),
                out.stderr.trim()
            ))),
        }
    }

    fn delete(&self, service: &str, account: &str) -> KcResult<()> {
        let out =
            run_security(&["delete-generic-password", "-a", account, "-s", service], None, "delete-generic-password")?;
        match out.code {
            Some(0) | Some(NOT_FOUND_RC) => Ok(()),
            code => Err(KeychainError::Failed(format!(
                "security delete-generic-password failed (rc={}): {}",
                code.map_or("signal".to_string(), |c| c.to_string()),
                out.stderr.trim()
            ))),
        }
    }
}

/// A Keychain that always fails. Used off macOS, and in debug builds that
/// were not explicitly allowed to touch the real login Keychain.
pub struct NoKeychain(pub &'static str);

impl Keychain for NoKeychain {
    fn get(&self, _: &str, _: &str) -> KcResult<Option<String>> {
        Err(KeychainError::Unavailable(self.0.to_string()))
    }
    fn set(&self, _: &str, _: &str, _: &str) -> KcResult<()> {
        Err(KeychainError::Unavailable(self.0.to_string()))
    }
    fn delete(&self, _: &str, _: &str) -> KcResult<()> {
        Err(KeychainError::Unavailable(self.0.to_string()))
    }
}

/// Directory-backed stand-in for the Keychain, for tests. One file per item,
/// named by the hex of `service` and `account`. A file named `LOCKED` in the
/// directory makes every operation fail, simulating a locked Keychain.
#[cfg(debug_assertions)]
pub struct DirKeychain {
    dir: PathBuf,
}

#[cfg(debug_assertions)]
impl DirKeychain {
    pub fn new(dir: &Path) -> Self {
        let _ = std::fs::create_dir_all(dir);
        DirKeychain { dir: dir.to_path_buf() }
    }

    fn item(&self, service: &str, account: &str) -> PathBuf {
        self.dir.join(format!("{}.{}", hex(service.as_bytes()), hex(account.as_bytes())))
    }

    fn check_locked(&self) -> KcResult<()> {
        if self.dir.join("LOCKED").exists() {
            Err(KeychainError::Failed("fake keychain is locked".into()))
        } else {
            Ok(())
        }
    }
}

#[cfg(debug_assertions)]
impl Keychain for DirKeychain {
    fn get(&self, service: &str, account: &str) -> KcResult<Option<String>> {
        self.check_locked()?;
        match std::fs::read_to_string(self.item(service, account)) {
            Ok(s) => Ok(Some(s)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(KeychainError::Failed(e.to_string())),
        }
    }
    fn set(&self, service: &str, account: &str, password: &str) -> KcResult<()> {
        self.check_locked()?;
        std::fs::write(self.item(service, account), password).map_err(|e| KeychainError::Failed(e.to_string()))
    }
    fn delete(&self, service: &str, account: &str) -> KcResult<()> {
        self.check_locked()?;
        match std::fs::remove_file(self.item(service, account)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(KeychainError::Failed(e.to_string())),
        }
    }
}

/// The Keychain implementation for this process.
///
/// Release builds on macOS use the real login Keychain. Debug builds never
/// do unless `CSWAP_ALLOW_REAL_KEYCHAIN=1`: the login Keychain is per-user,
/// not per-`$HOME`, so a test run with a temporary home directory would
/// otherwise read and overwrite the developer's real Claude Code login.
pub fn system_keychain() -> Box<dyn Keychain> {
    #[cfg(debug_assertions)]
    {
        if let Ok(dir) = std::env::var("CSWAP_FAKE_KEYCHAIN_DIR") {
            if !dir.is_empty() {
                return Box::new(DirKeychain::new(Path::new(&dir)));
            }
        }
        if std::env::var("CSWAP_ALLOW_REAL_KEYCHAIN").as_deref() != Ok("1") {
            return Box::new(NoKeychain(
                "debug builds do not touch the real Keychain (set CSWAP_FAKE_KEYCHAIN_DIR, or \
                 CSWAP_ALLOW_REAL_KEYCHAIN=1)",
            ));
        }
    }
    if cfg!(target_os = "macos") {
        Box::new(SecurityCli)
    } else {
        Box::new(NoKeychain("no Keychain on this platform"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stamp_moves_with_a_keychain_file_and_ignores_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(keychain_stamp_at(dir.path()), None);
        std::fs::write(dir.path().join("notes.txt"), "x").unwrap();
        assert_eq!(keychain_stamp_at(dir.path()), None);
        let kc = dir.path().join("login.keychain-db");
        std::fs::write(&kc, "x").unwrap();
        let before = keychain_stamp_at(dir.path()).expect("a keychain file stamps");
        std::fs::write(dir.path().join("notes.txt"), "changed").unwrap();
        assert_eq!(keychain_stamp_at(dir.path()), Some(before.clone()));
        std::fs::write(&kc, "changed").unwrap();
        assert_ne!(keychain_stamp_at(dir.path()), Some(before));
        std::fs::remove_file(&kc).unwrap();
        assert_eq!(keychain_stamp_at(dir.path()), None);
    }

    #[test]
    fn quoting_escapes_quotes_and_backslashes() {
        assert_eq!(quote("Claude Code-credentials"), "\"Claude Code-credentials\"");
        assert_eq!(quote(r#"a"b\c"#), r#""a\"b\\c""#);
    }

    #[test]
    fn hex_matches_python_bytes_hex() {
        assert_eq!(hex(b"{\"a\":1}"), "7b2261223a317d");
    }

    /// Round-trips a throwaway item through the real `security` tool.
    /// Opt-in (`cargo test -- --ignored real_keychain`): it adds and removes
    /// one dummy item in the login Keychain, under its own service name.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "touches the real login Keychain (a throwaway item)"]
    fn real_keychain_round_trip() {
        let kc = SecurityCli;
        let service = "cswap-selftest";
        let account = format!("selftest-{}", std::process::id());
        kc.delete(service, &account).unwrap();
        assert_eq!(kc.get(service, &account).unwrap(), None);
        // A realistic credential: JSON with quotes, braces and a space in
        // the service-style strings. Goes through `security -i` stdin.
        let small = r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-abc","refreshToken":"sk-ant-ort01-def","expiresAt":1765972800000,"scopes":["user:inference","user:profile"]}}"#;
        kc.set(service, &account, small).unwrap();
        assert_eq!(kc.get(service, &account).unwrap().as_deref(), Some(small));
        // Update in place (-U), with a value too long for the stdin line
        // buffer: must fall back to argv rather than truncate.
        let large = format!(r#"{{"claudeAiOauth":{{"accessToken":"{}"}},"mcpOAuth":{{}}}}"#, "x".repeat(6000));
        kc.set(service, &account, &large).unwrap();
        assert_eq!(kc.get(service, &account).unwrap().as_deref(), Some(large.as_str()));
        kc.delete(service, &account).unwrap();
        assert_eq!(kc.get(service, &account).unwrap(), None);
        // Deleting what is not there is a success.
        kc.delete(service, &account).unwrap();
    }

    #[test]
    fn dir_keychain_round_trips_and_locks() {
        let dir = tempfile::tempdir().unwrap();
        let kc = DirKeychain::new(dir.path());
        assert_eq!(kc.get("svc", "acct").unwrap(), None);
        kc.set("svc", "acct", "secret").unwrap();
        assert_eq!(kc.get("svc", "acct").unwrap().as_deref(), Some("secret"));
        std::fs::write(dir.path().join("LOCKED"), "").unwrap();
        assert!(kc.get("svc", "acct").is_err());
        std::fs::remove_file(dir.path().join("LOCKED")).unwrap();
        kc.delete("svc", "acct").unwrap();
        kc.delete("svc", "acct").unwrap();
        assert_eq!(kc.get("svc", "acct").unwrap(), None);
    }
}
