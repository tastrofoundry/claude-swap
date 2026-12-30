//! Session mode (`cswap run`): launch Claude Code as a specific account in
//! this terminal only.
//!
//! Each account gets a profile directory under `sessions/`, and claude is
//! exec'd with `CLAUDE_CONFIG_DIR` pointing at it. The profile is seeded
//! with the account's stored credential (a plaintext `.credentials.json`;
//! claude moves it into its own hashed Keychain item on first rotation) and
//! shares the default profile's settings, skills and chat history by
//! symlink.
//!
//! Liveness is read from the records Claude Code itself writes at
//! `<config dir>/sessions/<pid>.json`. There is no post-exit hook (cswap is
//! replaced by `exec`), so a credential claude rotated inside a profile is
//! adopted back into the account's backup lazily, by the next cswap
//! operation that touches the slot while the profile is idle.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{json, Value};
use unicode_normalization::UnicodeNormalization;

use crate::app::App;
use crate::creds;
use crate::error::{Error, Result};
use crate::fsutil;
use crate::jsonio::{self, JsonRead, Object};
use crate::lock::{DirLock, FileLock, CONFIG_STALENESS, DEFAULT_TIMEOUT};
use crate::log;
use crate::paths::{self, DataPaths};
use crate::proc::{self, ProcError};
use crate::refresh;
use crate::store::CredentialStore;
use crate::style::{self, accent, dimmed, muted};

const SHARED_ITEMS: [&str; 7] =
    ["settings.json", "keybindings.json", "CLAUDE.md", "skills", "commands", "agents", "rules"];
const HISTORY_ITEMS: [&str; 2] = ["projects", "history.jsonl"];
const DIRECTORY_ITEMS: [&str; 5] = ["skills", "commands", "agents", "rules", "projects"];
const SHARE_MANIFEST: &str = ".cswap-shared.json";
const STALE_MARKER: &str = ".cswap-stale-credentials";
const MCP_MARKER: &str = ".cswap-mcp-mirror-v1";
const MCP_STASH: &str = ".cswap-mcp-displaced.json";
/// Variables that would override the selected account inside Claude Code.
pub const AUTH_OVERRIDE_ENV_VARS: [&str; 5] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
];
/// Claude Code exports this to the shells it starts. While it is defined
/// (even empty) claude resolves its login from it, not from
/// `CLAUDE_CONFIG_DIR`, so a session launched from inside a running claude
/// would read another store's login instead of its profile's.
pub const CREDENTIAL_STORE_ENV_VAR: &str = "CLAUDE_SECURESTORAGE_CONFIG_DIR";
const AUTH_STATUS_TIMEOUT: Duration = Duration::from_secs(10);
const BOOTSTRAP_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

/// NFC-normalize, then replace everything outside ASCII alphanumerics and
/// `._-` with `_`. Not injective; uniqueness comes from the slot prefix.
pub fn slug(email: &str) -> String {
    email.nfc().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect()
}

pub fn session_dir(paths: &DataPaths, num: &str, email: &str) -> PathBuf {
    paths.sessions_dir.join(format!("{num}-{}", slug(email)))
}

// -- live sessions --------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct ClaudeSession {
    pub pid: i64,
    pub session_id: String,
    pub cwd: String,
    pub entrypoint: String,
    /// What Claude Code says the session is doing: `busy`, `idle`, `shell`,
    /// or empty when the record carries no status.
    pub status: String,
    /// What Claude Code calls the session, or empty when the record has none.
    pub name: String,
    /// When the session started, in epoch milliseconds; 0 when unknown.
    pub started_at: i64,
}

/// Whether Claude Code is working right now in any of these sessions.
/// `None` when a session's record carries no status, so it cannot be told.
pub fn any_busy(sessions: &[ClaudeSession]) -> Option<bool> {
    if sessions.iter().any(|s| s.status == "busy") {
        return Some(true);
    }
    if sessions.iter().any(|s| s.status.is_empty()) {
        return None;
    }
    Some(false)
}

/// A process's start time straight from the kernel, in epoch seconds.
#[cfg(target_os = "macos")]
fn kernel_start_time(pid: i64) -> Option<i64> {
    // SAFETY: proc_pidinfo fills at most `size` bytes of the zeroed struct
    // we own, and reports how many it wrote.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let written = libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut libc::proc_bsdinfo as *mut libc::c_void,
            size,
        );
        (written == size && info.pbi_start_tvsec > 0).then_some(info.pbi_start_tvsec as i64)
    }
}

#[cfg(not(target_os = "macos"))]
fn kernel_start_time(_pid: i64) -> Option<i64> {
    None
}

/// Start times of several processes, in epoch seconds. Asked of the kernel
/// where that is possible (`ps -o lstart=` costs about 5 ms per process on
/// macOS), with one `ps` call for whatever is left. Pids that cannot be
/// resolved are simply absent.
fn start_times(pids: &[i64]) -> std::collections::HashMap<i64, i64> {
    let mut out = std::collections::HashMap::new();
    let mut remaining = Vec::new();
    for pid in pids {
        match kernel_start_time(*pid) {
            Some(started) => {
                out.insert(*pid, started);
            }
            None => remaining.push(*pid),
        }
    }
    if remaining.is_empty() {
        return out;
    }
    let list: Vec<String> = remaining.iter().map(i64::to_string).collect();
    let mut cmd = Command::new("ps");
    cmd.args(["-o", "pid=,lstart=", "-p", &list.join(",")]).env("LC_ALL", "C").env("TZ", "UTC");
    let Ok(result) = proc::run_with_timeout(cmd, None, Duration::from_secs(5)) else { return out };
    for line in result.stdout.lines() {
        let line = line.trim();
        let Some((pid, rest)) = line.split_once(char::is_whitespace) else { continue };
        if let (Ok(pid), Some(started)) = (pid.parse::<i64>(), parse_lstart(rest.trim())) {
            out.insert(pid, started);
        }
    }
    out
}

/// Whether a live pid is the process the record describes, not a recycled
/// pid. Anything that cannot be determined counts as a match.
fn pid_matches_record(pid: i64, proc_start: &str, started: &std::collections::HashMap<i64, i64>) -> bool {
    if proc_start.is_empty() {
        return true;
    }
    if proc_start.chars().all(|c| c.is_ascii_digit()) {
        // Linux: field 22 of /proc/<pid>/stat (start time in clock ticks).
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else { return true };
        let Some(after) = stat.rsplit_once(')').map(|(_, rest)| rest) else { return true };
        return after.split_whitespace().nth(19).is_none_or(|field| field == proc_start);
    }
    // macOS: `ps -o lstart=` text, e.g. "Wed Sep  2 20:35:59 2026".
    let (Some(recorded), Some(started)) = (parse_lstart(proc_start), started.get(&pid).copied()) else {
        return true;
    };
    if started <= recorded + 120 {
        return true;
    }
    // Started well after the record was written: a recycled pid, unless it
    // is still a claude.
    let mut cmd = Command::new("ps");
    cmd.args(["-o", "comm=,args=", "-p", &pid.to_string()]);
    match proc::run_with_timeout(cmd, None, Duration::from_secs(5)) {
        Ok(out) => out.stdout.to_lowercase().contains("claude"),
        Err(_) => true,
    }
}

/// Parse `Wed Sep  2 20:35:59 2026` (UTC) to epoch seconds, by hand: month
/// names are English regardless of locale.
fn parse_lstart(text: &str) -> Option<i64> {
    let parts: Vec<&str> = text.split_whitespace().collect();
    if parts.len() != 5 {
        return None;
    }
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let month = MONTHS.iter().position(|m| *m == parts[1])? as u32 + 1;
    let day: u32 = parts[2].parse().ok()?;
    let year: i32 = parts[4].parse().ok()?;
    let mut hms = parts[3].split(':').map(|p| p.parse::<u32>().ok());
    let (h, m, s) = (hms.next()??, hms.next()??, hms.next()??);
    let date = chrono::NaiveDate::from_ymd_opt(year, month, day)?.and_hms_opt(h, m, s)?;
    Some(date.and_utc().timestamp())
}

/// The live Claude instances running against a config dir, plus the number
/// of session records that could not be read. Every destructive guard must
/// treat an unreadable record as "may be live".
pub fn scan_live_sessions(config_dir: &Path) -> (Vec<ClaudeSession>, usize) {
    let dir = config_dir.join("sessions");
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), 0),
        Err(_) => return (Vec::new(), 1),
    };
    let mut unreadable = 0;
    // (procStart, session) of every record whose pid is alive.
    let mut alive: Vec<(String, ClaudeSession)> = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            unreadable += 1;
            continue;
        };
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let record = fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        let Some(pid) = record.as_ref().and_then(|r| r.get("pid")).and_then(Value::as_i64) else {
            unreadable += 1;
            continue;
        };
        let record = record.unwrap_or_default();
        let text = |key: &str| record.get(key).and_then(Value::as_str).unwrap_or("").to_string();
        if proc::pid_alive(pid) {
            alive.push((
                text("procStart"),
                ClaudeSession {
                    pid,
                    session_id: text("sessionId"),
                    cwd: text("cwd"),
                    entrypoint: text("entrypoint"),
                    status: text("status"),
                    name: text("name"),
                    started_at: record.get("startedAt").and_then(Value::as_i64).unwrap_or(0),
                },
            ));
        }
    }
    // One `ps` for every record that carries a textual start time.
    let textual: Vec<i64> = alive
        .iter()
        .filter(|(start, _)| !start.is_empty() && !start.chars().all(|c| c.is_ascii_digit()))
        .map(|(_, session)| session.pid)
        .collect();
    let started = start_times(&textual);
    let sessions = alive
        .into_iter()
        .filter(|(start, session)| pid_matches_record(session.pid, start, &started))
        .map(|(_, session)| session)
        .collect();
    (sessions, unreadable)
}

/// One printable line of a record's free text: unprintables become spaces
/// and runs of them collapse, so a record cannot inject terminal escapes.
fn record_text(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// A record's directory, printable (unprintables show as `?`, so the path
/// stays one that exists), home abbreviated to `~`.
fn record_path(value: &str) -> String {
    let printable: String = value.chars().map(|c| if c.is_control() { '?' } else { c }).collect();
    let home = paths::home_dir().display().to_string();
    match printable.strip_prefix(&home) {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("~{rest}"),
        _ => printable,
    }
}

fn entrypoint_label(entrypoint: &str) -> &str {
    match entrypoint {
        "cli" => "CLI",
        "claude-vscode" => "VS Code",
        "claude-desktop" => "Desktop",
        "sdk-cli" | "sdk-ts" | "sdk-py" => "SDK",
        "mcp" => "MCP",
        "local-agent" => "Agent",
        "remote" => "Remote",
        other => other,
    }
}

fn session_age(started_at_ms: i64) -> String {
    let elapsed = crate::timefmt::now_epoch() as i64 - started_at_ms / 1000;
    if elapsed < 60 {
        "just now".to_string()
    } else if elapsed < 3600 {
        format!("{}m ago", elapsed / 60)
    } else if elapsed < 86400 {
        format!("{}h ago", elapsed / 3600)
    } else {
        format!("{}d ago", elapsed / 86400)
    }
}

/// A line per session saying which one it is — PID, name and directory,
/// then its kind, status and age — each on its own indented line, to append
/// to a message that says why the sessions are in the way. Empty for none.
pub fn session_details(sessions: &[ClaudeSession]) -> String {
    sessions
        .iter()
        .map(|s| {
            let mut name = record_text(&s.name);
            if name.chars().count() > 60 {
                name = format!("{}...", name.chars().take(57).collect::<String>().trim_end());
            }
            let started = (s.started_at > 0).then(|| format!("started {}", session_age(s.started_at)));
            let facts: Vec<String> = [
                Some(entrypoint_label(&record_text(&s.entrypoint)).to_string()),
                Some(record_text(&s.status)),
                started,
            ]
            .into_iter()
            .flatten()
            .filter(|f| !f.is_empty())
            .collect();
            let known = facts.join(", ");
            let parts: Vec<String> = [
                Some(format!("PID {}", s.pid)),
                (!name.is_empty()).then(|| format!("\"{name}\"")),
                Some(record_path(&s.cwd)),
                (!known.is_empty()).then(|| format!("({known})")),
            ]
            .into_iter()
            .flatten()
            .filter(|p| !p.is_empty())
            .collect();
            format!("\n  {}", parts.join("  "))
        })
        .collect()
}

/// No live claude in the profile and no unreadable session record.
pub fn quiescent(dir: &Path) -> bool {
    let (sessions, unreadable) = scan_live_sessions(dir);
    sessions.is_empty() && unreadable == 0
}

/// Refuse an operation that would pull a slot out from under a running
/// session-mode claude.
pub fn ensure_no_live_session(paths: &DataPaths, num: &str, email: &str, action: &str) -> Result<()> {
    let dir = session_dir(paths, num, email);
    let (sessions, unreadable) = scan_live_sessions(&dir);
    if !sessions.is_empty() {
        let pids: Vec<String> = sessions.iter().map(|s| s.pid.to_string()).collect();
        return Err(Error::Session(format!(
            "Account-{num} ({email}) has a live session-mode Claude instance (PID {}). Exit it first, \
             then retry {action}.",
            pids.join(", ")
        )));
    }
    if unreadable > 0 {
        return Err(Error::Session(format!(
            "Account-{num} ({email}) has {unreadable} session record(s) that could not be read, so \
             whether a Claude instance is live cannot be determined. Inspect {}/sessions and remove \
             or repair them, then retry {action}.",
            dir.display()
        )));
    }
    Ok(())
}

// -- stale marker ---------------------------------------------------------------

/// A dot-file sibling of the profile dir: the backup credential changed while
/// a claude was live in the profile, so the profile must be re-bootstrapped
/// at the next launch that finds it idle.
fn stale_marker(dir: &Path) -> Option<PathBuf> {
    let name = dir.file_name()?.to_string_lossy().into_owned();
    Some(dir.parent()?.join(format!(".{name}{STALE_MARKER}")))
}

pub fn mark_session_stale(dir: &Path) -> bool {
    if !dir.is_dir() {
        return true;
    }
    stale_marker(dir).is_some_and(|m| fs::write(m, b"").is_ok())
}

pub fn is_session_stale(dir: &Path) -> bool {
    stale_marker(dir).is_some_and(|m| m.exists()) || dir.join(STALE_MARKER).exists()
}

pub fn clear_session_stale(dir: &Path) {
    if let Some(marker) = stale_marker(dir) {
        let _ = fs::remove_file(marker);
    }
    let _ = fs::remove_file(dir.join(STALE_MARKER));
}

/// Drop a profile's credential material so the next `cswap run`
/// re-bootstraps from the account's backup. History and `.claude.json`
/// survive.
///
/// A Keychain item that cannot be deleted, or one the profile is still read
/// through (a symlinked profile's target item) and cannot be read, leaves
/// the profile marked stale: it may hold the dropped login, and the mark
/// keeps the next run from reading it as a newer one. A login made by hand
/// into the profile's own item while it is marked is dropped by that run
/// as well.
pub fn invalidate_session_credentials(store: &CredentialStore, dir: &Path) -> std::io::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    let mut dropped = store.delete_profile_keychain_entry(&dir.display().to_string());
    match fs::remove_file(dir.join(".credentials.json")) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if dropped {
        // A symlinked profile is also read through its target's item, which
        // is not this profile's to delete.
        if store.read_config_dir_credentials(&dir.display().to_string(), true, None).is_err() {
            dropped = false;
        }
    }
    if dropped {
        clear_session_stale(dir);
    } else if !mark_session_stale(dir) {
        log::error(format!("Session profile {} kept a Keychain item and could not be marked stale.", dir.display()));
    }
    Ok(())
}

/// Remove a profile entirely, with its Keychain item.
pub fn delete_session_profile(store: &CredentialStore, dir: &Path) {
    store.delete_profile_keychain_entry(&dir.display().to_string());
    if dir.exists() {
        if let Err(e) = fs::remove_dir_all(dir) {
            log::warn(format!("Failed to remove session profile {}: {e}", dir.display()));
        }
    }
    clear_session_stale(dir);
}

// -- profile credentials and adoption -------------------------------------------

/// The credential a profile holds: its hashed Keychain item, then its
/// plaintext seed.
pub fn read_session_credentials(store: &CredentialStore, dir: &Path) -> Option<String> {
    if !dir.is_dir() {
        return None;
    }
    store.read_config_dir_credentials(&dir.display().to_string(), false, None).ok().filter(|c| !c.is_empty())
}

/// Whether a profile holds a login that seeding it would overwrite.
///
/// A login whose tokens are both empty is not one: Claude Code empties them
/// when a refresh is refused. An unreadable Keychain item may hold one, and
/// so may a credentials file that cannot be read or is not JSON.
fn holds_login(store: &CredentialStore, dir: &Path) -> bool {
    let creds = match store.read_config_dir_credentials(&dir.display().to_string(), true, None) {
        Ok(c) if !c.is_empty() => c,
        Ok(_) => match fs::read_to_string(dir.join(".credentials.json")) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        },
        Err(_) => return true,
    };
    if creds.trim().is_empty() {
        return false;
    }
    if serde_json::from_str::<Value>(&creds).is_err() {
        return true;
    }
    let Some(data) = creds::extract_oauth_data(&creds) else { return false };
    ["accessToken", "refreshToken"].iter().any(|k| data.get(*k).and_then(Value::as_str).is_some_and(|s| !s.is_empty()))
}

/// Raise when seeding would replace a login a session may be using: another
/// account's, or the profile's own when the probe did not confirm it. A
/// session record that cannot be read may be a running session's.
fn refuse_to_reseed_under_a_session(app: &App, dir: &Path, num: &str, email: &str, org_uuid: &str) -> Result<()> {
    let (live, unreadable) = scan_live_sessions(dir);
    if live.is_empty() && unreadable == 0 {
        return Ok(());
    }
    let drifted = identity_drifted(dir, email, org_uuid);
    if !drifted && !holds_login(&app.store, dir) {
        return Ok(());
    }
    let unconfirmed = "could not be confirmed with `claude auth status`";
    let pids: Vec<String> = live.iter().map(|s| s.pid.to_string()).collect();
    let why = if live.is_empty() {
        let state = if drifted {
            "its session profile is signed in to another account".to_string()
        } else {
            format!("the login in its session profile {unconfirmed}")
        };
        format!(
            "{state}, and {unreadable} session record(s) in it could not be read, so whether a \
             Claude session still runs there cannot be determined. Nothing in the profile was \
             changed. Inspect {}/sessions and remove or repair them, then run this again.",
            dir.display()
        )
    } else if drifted {
        format!(
            "a Claude session signed in to another account runs in its session profile (PID {}), \
             so nothing in the profile was changed. Exit it and run this again to sign the \
             profile in as Account-{num}. cswap does not copy the other account's login out: to \
             store that account, sign in to it with cswap login.{}",
            pids.join(", "),
            session_details(&live)
        )
    } else {
        format!(
            "a Claude session runs in its session profile (PID {}), and its login {unconfirmed}, \
             so nothing in the profile was changed. Run this again. Close that instance first \
             if this repeats.{}",
            pids.join(", "),
            session_details(&live)
        )
    };
    Err(Error::Session(format!("Account-{num} ({email}): {why}")))
}

/// `(email, organizationUuid)` from the profile's own `.claude.json`.
pub fn read_session_identity(dir: &Path) -> Option<(String, String)> {
    let config = jsonio::read_object_lenient(&dir.join(".claude.json"))?;
    let oauth = config.get("oauthAccount")?.as_object()?;
    let email = jsonio::get_str(oauth, "emailAddress");
    (!email.is_empty()).then(|| (email.to_string(), jsonio::get_str(oauth, "organizationUuid").to_string()))
}

/// Email differs, or both orgs are known and differ. An unreadable identity
/// is not drift.
fn identity_drifted(dir: &Path, email: &str, org_uuid: &str) -> bool {
    match read_session_identity(dir) {
        Some((e, o)) => e != email || (!o.is_empty() && !org_uuid.is_empty() && o != org_uuid),
        None => false,
    }
}

fn expires_at(credentials: &str) -> i64 {
    creds::access_token_expires_at_ms(credentials).unwrap_or(0)
}

/// The command that stores a new login for the slot. `cswap login` refuses
/// a slot under the token placeholder address.
pub fn sign_in_remedy(num: &str, email: &str) -> String {
    if email.ends_with(crate::roster::TOKEN_PLACEHOLDER_DOMAIN) {
        format!("'cswap add-token --slot {num} --email {email}' with a new token")
    } else {
        format!("'cswap login {num}'")
    }
}

/// An unreadable login is not a missing one: never send the user to a
/// re-add over it.
pub fn unreadable_backup_error(num: &str) -> Error {
    Error::Session(format!(
        "Account-{num}'s stored login cannot be read right now. On macOS, if the Keychain is \
         locked or there is no GUI session, retry from a GUI terminal. If its credential file \
         cannot be read, fix access to the file and retry. Do not re-add."
    ))
}

fn unreadable_profile_error(num: &str) -> Error {
    Error::Session(format!(
        "Account-{num}: the session profile's Keychain item cannot be read right now (locked \
         or no GUI session), and it may hold a newer login than the stored one. Retry from a \
         GUI terminal; do not re-add."
    ))
}

/// The profile's credential when it has rotated past the stored backup: the
/// backup is then a consumed generation and must not be activated.
///
/// With `strict`, a Keychain item that cannot be read is an error instead
/// of being answered from the seed file, and a stored login that cannot be
/// read is [`unreadable_backup_error`] instead of answering `None`.
fn profile_ahead_inner(app: &App, num: &str, email: &str, org_uuid: &str, strict: bool) -> Result<Option<String>> {
    let dir = session_dir(&app.paths, num, email);
    if !dir.is_dir() || is_session_stale(&dir) {
        return Ok(None);
    }
    let profile = if strict {
        match app.store.read_config_dir_credentials(&dir.display().to_string(), true, None)? {
            c if c.is_empty() => None,
            c => Some(c),
        }
    } else {
        read_session_credentials(&app.store, &dir)
    };
    let Some(profile) = profile else { return Ok(None) };
    // A login that cannot be renewed is never worth more than the backup.
    if !creds::has_oauth_token_pair(&profile) || identity_drifted(&dir, email, org_uuid) {
        return Ok(None);
    }
    let (backup, unreadable) = app.store.read_backup_ex(num, email);
    if unreadable {
        if strict {
            return Err(unreadable_backup_error(num));
        }
        return Ok(None);
    }
    if creds::credential_fingerprint(&profile) == creds::credential_fingerprint(&backup) {
        return Ok(None);
    }
    Ok((expires_at(&profile) > expires_at(&backup)).then_some(profile))
}

pub fn profile_ahead(app: &App, num: &str, email: &str, org_uuid: &str) -> Option<String> {
    profile_ahead_inner(app, num, email, org_uuid, false).ok().flatten()
}

/// Capture a credential an exited session rotated back into the account's
/// backup. `Some(true)`: backup advanced. `Some(false)`: the backup is
/// already the truth. `None`: undecidable, nothing written.
pub fn adopt_session_credential(app: &App, num: &str, email: &str, org_uuid: &str) -> Option<bool> {
    if !session_dir(&app.paths, num, email).is_dir() {
        return Some(false);
    }
    let _lock = FileLock::acquire(&app.paths.lock_file).ok()?;
    adopt_session_credential_locked(app, num, email, org_uuid, None)
}

/// [`adopt_session_credential`] for a caller that already holds cswap's lock.
/// `quarantine` is the slot's usage entry when it is quarantined: a profile
/// still holding the struck generation is then not adopted. `strict` is as
/// in [`profile_ahead_inner`], and a failed save is then the error itself so
/// the caller can name it.
fn adopt_session_credential_inner(
    app: &App,
    num: &str,
    email: &str,
    org_uuid: &str,
    quarantine: Option<&crate::usage_store::UsageEntry>,
    strict: bool,
) -> Result<Option<bool>> {
    let dir = session_dir(&app.paths, num, email);
    if !dir.is_dir() {
        return Ok(Some(false));
    }
    if !quiescent(&dir) {
        return Ok(None);
    }
    let Some(profile) = profile_ahead_inner(app, num, email, org_uuid, strict)? else {
        return Ok(Some(false));
    };
    if !creds::has_oauth_token_pair(&profile)
        || quarantine.is_some_and(|entry| entry.token_dead(creds::credential_fingerprint(&profile).as_deref()))
    {
        return Ok(Some(false));
    }
    // A write needs positive identity.
    if read_session_identity(&dir).is_none() {
        return Ok(None);
    }
    // A pure store write: the profile already holds this generation, so it
    // must not be invalidated.
    app.store.write_backup(num, email, &profile)?;
    log::info(format!("Adopted account {num}'s session credential into its backup"));
    Ok(Some(true))
}

pub fn adopt_session_credential_locked(
    app: &App,
    num: &str,
    email: &str,
    org_uuid: &str,
    quarantine: Option<&crate::usage_store::UsageEntry>,
) -> Option<bool> {
    match adopt_session_credential_inner(app, num, email, org_uuid, quarantine, false) {
        Ok(v) => v,
        Err(e) => {
            log::warn(format!("Could not adopt account {num}'s session credential: {e}"));
            None
        }
    }
}

// -- reuse check ------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
enum Validity {
    Valid,
    Invalid,
    /// `claude auth status` ran but gave no usable answer.
    Unknown,
    /// `claude` could not be started at all.
    Unreachable,
}

/// A claude that reads its login from the session profile `dir` and nowhere
/// else. The reuse probe and the launch share this environment, so what the
/// probe judged is what the session runs on.
fn session_command(program: &Path, dir: &Path) -> Command {
    let mut cmd = Command::new(program);
    for var in AUTH_OVERRIDE_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd.env_remove(CREDENTIAL_STORE_ENV_VAR);
    cmd.env("CLAUDE_CONFIG_DIR", dir);
    cmd
}

/// Ask claude itself whether the profile is logged in as this account. A
/// local check: no API call is made.
fn session_validity(claude: &Path, dir: &Path, email: &str, org_uuid: &str) -> Validity {
    if !dir.is_dir() {
        return Validity::Invalid;
    }
    let mut cmd = session_command(claude, dir);
    cmd.args(["auth", "status", "--json"]);
    let out = match proc::run_with_timeout(cmd, None, AUTH_STATUS_TIMEOUT) {
        Ok(out) => out,
        Err(ProcError::Timeout) => return Validity::Unknown,
        Err(_) => return Validity::Unreachable,
    };
    if out.code != Some(0) {
        return Validity::Invalid;
    }
    let Ok(Value::Object(status)) = serde_json::from_str::<Value>(out.stdout.trim()) else {
        return Validity::Unknown;
    };
    if status.get("loggedIn") != Some(&Value::Bool(true))
        || status.get("authMethod").and_then(Value::as_str) != Some("claude.ai")
        || status.get("email").and_then(Value::as_str) != Some(email)
    {
        return Validity::Invalid;
    }
    let org = status.get("orgId").and_then(Value::as_str).unwrap_or("");
    if !org.is_empty() && !org_uuid.is_empty() && org != org_uuid {
        return Validity::Invalid;
    }
    Validity::Valid
}

/// Credential material may exist and the identity has not drifted.
fn artifacts_say_usable(store: &CredentialStore, dir: &Path, email: &str, org_uuid: &str) -> bool {
    let has_file = fsutil::read_optional_string(&dir.join(".credentials.json"))
        .ok()
        .flatten()
        .is_some_and(|t| !t.trim().is_empty());
    let material = has_file
        || (store.platform.is_macos()
            // A read error leans "present": unknown is not absent.
            && store.read_config_dir_credentials(&dir.display().to_string(), true, None).map_or(true, |c| !c.is_empty()));
    material && !identity_drifted(dir, email, org_uuid)
}

fn is_session_valid(store: &CredentialStore, claude: &Path, dir: &Path, email: &str, org_uuid: &str) -> bool {
    match session_validity(claude, dir, email, org_uuid) {
        Validity::Valid => true,
        Validity::Unknown => artifacts_say_usable(store, dir, email, org_uuid),
        _ => false,
    }
}

// -- bootstrap --------------------------------------------------------------------

fn e_live_login(num: &str) -> Error {
    Error::Session(format!(
        "Account-{num}'s stored login is the live login right now, so a session would be a second \
         copy of the same login. Run 'cswap switch {num}' so cswap treats it as the active account, \
         then start claude normally."
    ))
}

/// Preserve an unreadable file before creating a replacement.
fn load_profile_config(path: &Path) -> Result<Object> {
    if is_link(path) {
        return Err(Error::Session(format!("Refusing linked profile config {}", path.display())));
    }
    match jsonio::read_object(path) {
        JsonRead::Ok(map) => Ok(map),
        JsonRead::Absent => Ok(Object::new()),
        JsonRead::Unreadable(_) => {
            let bytes = fs::read(path)?;
            let copy = path.with_extension(format!(
                "json.broken-{}",
                getrandom::u64().map_err(|_| Error::Session("Could not name config backup".into()))?
            ));
            fsutil::atomic_write(&copy, &bytes, true)?;
            style::warning(&format!("Saved damaged profile config at {}", copy.display()));
            Ok(Object::new())
        }
    }
}

fn bootstrap(app: &App, dir: &Path, num: &str, email: &str, org_uuid: &str) -> Result<()> {
    // The seed replaces the profile's login, so a newer one is saved to the
    // slot first and seeded from there. Both reads are strict: a lenient one
    // answers the older seed file for a Keychain item it cannot read. A
    // profile marked stale is due to be replaced, readable or not.
    let ahead = match profile_ahead_inner(app, num, email, org_uuid, true) {
        Ok(ahead) => ahead,
        Err(Error::CredentialRead(_)) => return Err(unreadable_profile_error(num)),
        Err(e) => return Err(e),
    };
    if ahead.is_some() {
        let held = format!("Account-{num}: the session profile holds a newer login than the stored one");
        match adopt_session_credential_inner(app, num, email, org_uuid, None, true) {
            Ok(Some(true)) => {}
            Ok(Some(false)) => {
                return Err(Error::Session(format!(
                    "{held}, and it could not be read again to save it to the slot. The profile \
                     is left as it is. Run this again."
                )))
            }
            Ok(None) => {
                return Err(Error::Session(format!(
                    "{held}. It is not saved to the slot while a Claude instance runs in the \
                     profile, while a session record in {}/sessions cannot be read, or while \
                     {}/.claude.json names no account, so the profile is left as it is. Close \
                     that instance and run this again; if it stops here again, run {}.{}",
                    dir.display(),
                    dir.display(),
                    sign_in_remedy(num, email),
                    session_details(&scan_live_sessions(dir).0)
                )))
            }
            Err(Error::CredentialRead(_)) => return Err(unreadable_profile_error(num)),
            Err(e @ Error::Session(_)) => return Err(e),
            Err(e) => {
                return Err(Error::Session(format!(
                    "{held}, and saving it to the slot failed ({}). The profile is left as it \
                     is. Fix that and run this again.",
                    e.message()
                )))
            }
        }
    }
    // Refuse a second copy of the login Claude Code is using right now: two
    // holders of one refresh token invalidate each other on rotation.
    let live = app.store.read_active();
    let (backup, unreadable) = app.store.read_backup_ex(num, email);
    if let Some(live_value) = live.value.as_deref().filter(|v| !v.is_empty()) {
        if !live.degraded
            && !backup.is_empty()
            && creds::extract_refresh_token(&backup).is_some()
            && creds::credential_fingerprint(live_value) == creds::credential_fingerprint(&backup)
        {
            return Err(e_live_login(num));
        }
    }
    if backup.is_empty() {
        return Err(if unreadable {
            unreadable_backup_error(num)
        } else {
            Error::Session(format!("Account-{num} has no stored credentials. Re-add with: cswap add --slot {num}"))
        });
    }
    let config: Value = serde_json::from_str(&app.read_config_backup(num, email)).unwrap_or(json!({}));
    let oauth_account = config.get("oauthAccount").filter(|v| crate::roster::truthy(v)).cloned().ok_or_else(|| {
        Error::Session(format!("Account-{num} has no stored config backup. Re-add with: cswap add --slot {num}"))
    })?;
    fsutil::create_private_dir(dir)?;
    let _cfg = DirLock::acquire(&dir.join(".claude.json.lock"), DEFAULT_TIMEOUT, CONFIG_STALENESS)?;
    let profile_config = dir.join(".claude.json");
    let mut doc = load_profile_config(&profile_config)?;
    // Claude reads the keychain before the plaintext file, so a stale hashed
    // entry from an earlier profile at this path would shadow the seed.
    if !app.store.delete_profile_keychain_entry(&dir.display().to_string()) {
        let service = crate::store::keychain_service_name(&dir.display().to_string());
        let item = app.store.profile_keychain_value(&dir.display().to_string());
        // A setup token's fingerprint covers the whole text, which Claude
        // may have added keys to, so the access token is compared too.
        let token = creds::access_token_fingerprint(&backup);
        if let Some(item) = item.filter(|i| !i.is_empty()) {
            let another = creds::credential_fingerprint(&item) != creds::credential_fingerprint(&backup)
                && !(token.is_some() && creds::access_token_fingerprint(&item) == token);
            if another {
                // Unmarked, the next run would reuse the profile on that login.
                if !mark_session_stale(dir) {
                    log::error(format!(
                        "Account {num}'s session profile kept a Keychain item and could not be \
                         marked stale."
                    ));
                }
                return Err(Error::Session(format!(
                    "Account-{num} ({email}): the session profile's Keychain item still holds \
                     another login than the stored one and could not be deleted. Claude would \
                     use that one, so nothing was started. Delete the item named \"{service}\" \
                     in Keychain Access, then run this again."
                )));
            }
        }
    }
    // Plaintext on every platform, by design: cswap never writes claude's
    // hashed Keychain format, and claude migrates the seed on first write.
    fsutil::atomic_write_text(&dir.join(".credentials.json"), &backup)?;

    doc.insert("oauthAccount".into(), oauth_account);
    doc.insert("hasCompletedOnboarding".into(), json!(true));
    if !doc.contains_key("theme") {
        doc.insert("theme".into(), config.get("theme").filter(|t| t.is_string()).cloned().unwrap_or(json!("dark")));
    }
    jsonio::write_object(&profile_config, &doc)?;
    // Seeded: a mark left now would drop what the session rotates next.
    clear_session_stale(dir);
    Ok(())
}

// -- sharing ----------------------------------------------------------------------

fn is_link(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

fn remove_managed(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else { return };
    let result =
        if meta.file_type().is_symlink() || meta.is_file() { fs::remove_file(path) } else { fs::remove_dir_all(path) };
    if let Err(e) = result {
        log::warn(format!("Could not remove {}: {e}", path.display()));
    }
}

fn make_link(target: &Path, link: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        if target.is_dir() {
            std::os::windows::fs::symlink_dir(target, link)
        } else {
            std::os::windows::fs::symlink_file(target, link)
        }
    }
}

fn read_manifest(dir: &Path) -> Vec<String> {
    let known: Vec<&str> = SHARED_ITEMS.iter().chain(HISTORY_ITEMS.iter()).copied().collect();
    jsonio::read_object_lenient(&dir.join(SHARE_MANIFEST))
        .and_then(|m| m.get("items").and_then(Value::as_array).cloned())
        .map(|items| items.iter().filter_map(Value::as_str).filter(|n| known.contains(n)).map(str::to_string).collect())
        .unwrap_or_default()
}

/// Link the active items from the default profile into the session profile,
/// and unlink managed items that are no longer active. Only entries cswap
/// created (tracked in the manifest) are ever removed, and a real history
/// directory is never deleted.
fn sync_items(dir: &Path, active: &[&str]) {
    let default_home = paths::default_claude_config_home();
    let managed = read_manifest(dir);
    for name in &managed {
        if active.contains(&name.as_str()) {
            continue;
        }
        let dest = dir.join(name);
        if HISTORY_ITEMS.contains(&name.as_str()) && dest.exists() && !is_link(&dest) {
            continue;
        }
        remove_managed(&dest);
    }
    if active.is_empty() {
        let _ = fs::remove_file(dir.join(SHARE_MANIFEST));
        return;
    }
    let mut linked: Vec<String> = Vec::new();
    for name in active {
        let src = default_home.join(name);
        let dest = dir.join(name);
        let is_history = HISTORY_ITEMS.contains(name);
        if is_history && dest.exists() && !is_link(&dest) {
            // The profile holds its own history from before sharing. Moving
            // chat transcripts is not something this version does.
            crate::out!(
                "{}",
                dimmed(&format!(
                    "Not sharing {name}: the session profile already has its own copy \
                     (move it into ~/.claude to share it)."
                ))
            );
            continue;
        }
        if is_history && !src.exists() {
            // Seed an empty shared history so the link has a target.
            let seeded = if *name == "projects" {
                fsutil::create_private_dir(&src)
            } else {
                fsutil::create_private_dir(&default_home).and_then(|_| fsutil::atomic_write_text(&src, ""))
            };
            if let Err(e) = seeded {
                log::warn(format!("Could not create {}: {e}", src.display()));
                continue;
            }
        }
        if !src.exists() {
            if managed.iter().any(|m| m == name) {
                remove_managed(&dest);
            }
            continue;
        }
        // Link to the resolved path when the source is itself a link:
        // Claude Code's settings writer would break a link-to-link.
        let target = if is_link(&src) { fs::canonicalize(&src).unwrap_or(src.clone()) } else { src.clone() };
        let was_managed = managed.iter().any(|m| m == name);
        if is_link(&dest) {
            let current = fs::read_link(&dest).ok();
            let in_place = current.as_deref() == Some(target.as_path());
            if in_place {
                linked.push(name.to_string());
                continue;
            }
            if !(was_managed || current.as_deref() == Some(src.as_path())) {
                crate::out!(
                    "{}",
                    dimmed(&format!("Not sharing {name}: the session profile already has its own link."))
                );
                continue;
            }
            if fs::remove_file(&dest).is_err() {
                continue;
            }
        } else if dest.exists() {
            if !was_managed {
                crate::out!(
                    "{}",
                    dimmed(&format!("Not sharing {name}: the session profile already has its own copy."))
                );
                continue;
            }
            remove_managed(&dest);
        }
        match make_link(&target, &dest) {
            Ok(()) => linked.push(name.to_string()),
            Err(e) => {
                log::warn(format!("Could not link {name} into the session profile: {e}"));
                if !is_history {
                    // Settings and skills are small: copy rather than go without.
                    let copied = if DIRECTORY_ITEMS.contains(name) {
                        paths::copy_tree(&target, &dest)
                    } else {
                        fs::copy(&target, &dest).map(|_| ())
                    };
                    if copied.is_ok() {
                        linked.push(name.to_string());
                    }
                }
            }
        }
    }
    let manifest = json!({"items": linked, "mode": "symlink"});
    if let Value::Object(map) = manifest {
        let _ = jsonio::write_object(&dir.join(SHARE_MANIFEST), &map);
    }
}

/// Mirror the default profile's user-scope MCP servers into the profile's
/// `.claude.json`. One way: changes made inside a session do not persist.
/// On first adoption the profile's own definitions are stashed, never
/// destroyed.
fn sync_mcp_servers(dir: &Path, share: bool) {
    let cfg_path = dir.join(".claude.json");
    let marker = dir.join(MCP_MARKER);
    let read_source = || -> Option<Object> {
        if share {
            let global = jsonio::read_object_lenient(&paths::default_global_config_path())?;
            match global.get("mcpServers") {
                None => Some(Object::new()),
                Some(Value::Object(servers)) => Some(servers.clone()),
                Some(_) => None,
            }
        } else if marker.exists() {
            // --no-share removes what was mirrored.
            Some(Object::new())
        } else {
            // Never adopted: leave the profile's own definitions alone.
            None
        }
    };
    let read_cfg = || -> Option<(Object, Object)> {
        let meta = fs::symlink_metadata(&cfg_path).ok()?;
        if !meta.is_file() {
            return None;
        }
        let cfg = jsonio::read_object_lenient(&cfg_path)?;
        let target = match cfg.get("mcpServers") {
            None => Object::new(),
            Some(Value::Object(t)) => t.clone(),
            Some(_) => return None,
        };
        Some((cfg, target))
    };
    let (Some(source), Some((_, target))) = (read_source(), read_cfg()) else { return };
    if target == source && (!share || marker.exists()) {
        return; // steady state: no lock, no write
    }
    let lock = match DirLock::acquire(&dir.join(".claude.json.lock"), DEFAULT_TIMEOUT, CONFIG_STALENESS) {
        Ok(lock) => lock,
        Err(e) => {
            log::warn(format!("Could not sync MCP servers ({e}) — skipping this launch."));
            return;
        }
    };
    let (Some(source), Some((mut cfg, target))) = (read_source(), read_cfg()) else { return };
    if target == source {
        if share {
            let _ = fs::write(&marker, b"");
        }
        return;
    }
    if share && !marker.exists() {
        let displaced: Object =
            target.iter().filter(|(k, v)| source.get(*k) != Some(*v)).map(|(k, v)| (k.clone(), v.clone())).collect();
        if !displaced.is_empty() {
            let stash = dir.join(MCP_STASH);
            if stash.exists() {
                let valid = jsonio::read_object_lenient(&stash)
                    .is_some_and(|s| s.get("mcpServers").is_some_and(Value::is_object));
                if !valid {
                    return; // never destroy the only copy
                }
            } else {
                let mut doc = Object::new();
                doc.insert("schemaVersion".into(), json!(1));
                doc.insert("mcpServers".into(), Value::Object(displaced));
                if jsonio::write_object(&stash, &doc).is_err() {
                    return;
                }
                crate::out!(
                    "{}",
                    dimmed(&format!(
                        "Session MCP servers now mirror your default profile; the profile's previous \
                         definitions were saved to {MCP_STASH}."
                    ))
                );
            }
        }
    }
    if source.is_empty() {
        cfg.remove("mcpServers");
    } else {
        cfg.insert("mcpServers".into(), Value::Object(source));
    }
    if let Err(e) = jsonio::write_object(&cfg_path, &cfg) {
        log::warn(format!("Could not sync MCP servers ({e}) — skipping this launch."));
        return;
    }
    if share {
        let _ = fs::write(&marker, b"");
    }
    drop(lock);
}

fn sync_sharing(dir: &Path, share: bool, share_history: bool) {
    if !dir.is_dir() {
        return;
    }
    sync_mcp_servers(dir, share);
    let mut active: Vec<&str> = Vec::new();
    if share {
        active.extend(SHARED_ITEMS);
    }
    if share_history {
        active.extend(HISTORY_ITEMS);
    }
    sync_items(dir, &active);
}

// -- launch -----------------------------------------------------------------------

pub struct RunOptions {
    pub share: bool,
    /// `None` defers to `run.shareHistory`.
    pub share_history: Option<bool>,
    pub require_session: bool,
}

fn exec(mut command: Command) -> Error {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // On success this never returns: cswap is replaced by claude, whose
        // exit code becomes the process exit code.
        Error::Session(format!("could not launch claude: {}", command.exec()))
    }
    #[cfg(not(unix))]
    {
        match command.status() {
            Ok(status) => std::process::exit(status.code().unwrap_or(1)),
            Err(e) => Error::Session(format!("could not launch claude: {e}")),
        }
    }
}

fn find_claude() -> Result<PathBuf> {
    proc::which("claude")
        .ok_or_else(|| Error::Session("'claude' was not found on PATH. Install Claude Code first.".into()))
}

/// Whether the default login certainly holds no usable token. Anything
/// unreadable answers false.
fn default_login_signed_out(app: &App) -> bool {
    if std::env::var("CLAUDE_SECURESTORAGE_CONFIG_DIR").is_ok_and(|v| !v.is_empty()) {
        return false;
    }
    if std::env::var("CLAUDE_CONFIG_DIR").is_ok_and(|v| !v.is_empty()) {
        // The active store follows CLAUDE_CONFIG_DIR; the default profile's
        // state cannot be read from here with certainty.
        return false;
    }
    let active = app.store.read_active();
    if active.keychain_unavailable || active.degraded {
        return false;
    }
    let Some(value) = active.value else { return false };
    if value.trim().is_empty() {
        return true;
    }
    if creds::looks_like_api_key(&value) {
        return false;
    }
    let Some(oauth) = creds::extract_oauth_data(&value) else { return false };
    if creds::extract_refresh_token(&value).is_some() {
        return false;
    }
    if oauth.get("accessToken").and_then(Value::as_str).is_none_or(str::is_empty) {
        return true;
    }
    creds::access_token_expires_at_ms(&value).is_some_and(|at| at <= creds::now_ms())
}

/// The launch settled on one account, and the slot it was reached through
/// names another by now.
fn e_changed(identifier: &str, email: &str) -> Error {
    let place = if !identifier.is_empty() && identifier.chars().all(|c| c.is_ascii_digit()) {
        format!("slot {identifier}")
    } else {
        format!("'{identifier}'")
    };
    Error::Session(format!(
        "The account this launch settled on ({email}) is not what {place} names now. The accounts changed while \
         the launch was being prepared, for example by `cswap swap` or `cswap move` in another terminal. Nothing \
         was launched. Check `cswap list`, then run the command again."
    ))
}

/// Resolve an account, and when the launch has already settled on one,
/// insist it is still that one. A slot number names whichever account holds
/// it when read: a swap, move or remove in another terminal between two
/// reads would otherwise seed or reuse another account's profile under the
/// first one's name. Both members are compared exactly; an empty
/// organization is the personal account, never a wildcard.
///
/// The slot number and its record come from one read of the account list.
fn resolve_expecting(
    app: &App,
    identifier: &str,
    expected: Option<&(String, String)>,
) -> Result<(String, String, String)> {
    let roster = app.roster_required()?;
    let num = match (roster.resolve_existing(identifier), expected) {
        (Ok(num), _) => num,
        // A typo stays a typo; a vanished slot under a settled launch is a
        // change.
        (Err(Error::AccountNotFound(_)), Some((email, _))) => return Err(e_changed(identifier, email)),
        (Err(e), _) => return Err(e),
    };
    let found = (roster.email(&num), roster.org_uuid(&num));
    if let Some(expected) = expected {
        if &found != expected {
            return Err(e_changed(&num, &expected.0));
        }
    }
    Ok((num, found.0, found.1))
}

/// Prepare an account's session profile. Returns its directory and the slot
/// the account is in now: an email or alias follows its account to a new
/// slot, so the number can differ from the one the launch first saw.
fn setup_session(
    app: &App,
    claude: &Path,
    identifier: &str,
    identity: &(String, String),
    opts: &RunOptions,
) -> Result<(PathBuf, String)> {
    let share_history = opts.share_history.unwrap_or_else(|| app.settings.get_bool("run.shareHistory"));
    let (num, email, org_uuid) = resolve_expecting(app, identifier, Some(identity))?;
    let (num, email, org_uuid) = (num.as_str(), email.as_str(), org_uuid.as_str());
    let dir = session_dir(&app.paths, num, email);
    let stale = is_session_stale(&dir) && quiescent(&dir);
    if !stale && is_session_valid(&app.store, claude, &dir, email, org_uuid) {
        // The probe compares organizations only when both are known, and a
        // profile that moved with its account stays signed in, so the reuse
        // is confirmed against the account list once more. No lock: this
        // sees a committed swap, and the locked path below sees the rest.
        resolve_expecting(app, num, Some(identity))?;
        sync_sharing(&dir, opts.share, share_history);
        return Ok((dir, num.to_string()));
    }
    // A running session may still hold the backup's refresh token, so a
    // launch that must leave its profile alone is refused before the POST.
    refuse_to_reseed_under_a_session(app, &dir, num, email, org_uuid)?;
    // Freshen the stored token before seeding. This spends the backup's
    // refresh grant, so it goes through the consume gate, outside the lock.
    let pre = app.store.read_backup(num, email);
    if !pre.is_empty() && (creds::extract_refresh_token(&pre).is_some() || creds::credential_object(&pre).is_none()) {
        let out = refresh::consume_backup_grant(app, num, email, &pre);
        if out.error.as_deref() == Some("invalid_grant") {
            if let Some(fp) = out.consumed_fp.as_deref() {
                if let Err(e) = app.usage.record_rejection(num, identity, fp) {
                    log::warn(format!("Could not mark Account-{num} as rejected: {e}"));
                }
            }
        }
        match (out.error.as_deref(), out.credentials.is_some()) {
            (Some(_), true) if out.stashed => {
                return Err(Error::Session(format!(
                    "Account-{num}'s refreshed credential could not be stored, so the backup still \
                     holds a spent grant. The successor is stashed — please retry, and the next run \
                     adopts it automatically."
                )))
            }
            (Some(_), true) => {
                return Err(Error::Session(format!(
                    "Account-{num}'s refreshed credential could neither be stored nor stashed, so \
                     the backup holds a spent grant and the successor is gone. Fix the storage \
                     failure first, then sign the account in again: cswap login {num}"
                )))
            }
            (Some("live-login"), _) => return Err(e_live_login(num)),
            (Some("foreign-lineage"), _) => {
                return Err(Error::Session(format!(
                    "Account-{num} ({email}): the stored login is another account's, so no session can start \
                     from it. Log in as {email} and run: cswap add --slot {num}"
                )))
            }
            (Some("invalid_grant" | "no_refresh_token" | "wrong-account"), _) => {
                return Err(Error::Session(format!("Account-{num} needs a new login. Run cswap login {num}.")))
            }
            // Launching on the stored login could spend a grant an earlier
            // refresh already consumed, so these stop the launch instead of
            // continuing with a warning like the failures below.
            (Some("stash-unreadable"), _) => {
                return Err(Error::Session(format!(
                    "Account-{num}: the stored login may be spent: a login set aside by an earlier refresh may be \
                     waiting, and that login or the list of them cannot be read. Make the .unclaimed-* files in {} \
                     readable, then retry. Only for a login that stays unreadable, or a list \
                     (.unclaimed-manifest.json) that is damaged: `cswap unclaimed` lists the entries, and `cswap \
                     unclaimed --purge ID` removes one and drops the login saved in it. One purge is enough to \
                     clear a damaged list.",
                    app.paths.credentials_dir.display()
                )))
            }
            (Some("stash-write-failed"), _) => {
                return Err(Error::Session(format!(
                    "Account-{num}: the stored login is spent, and the refreshed one could not be written back. \
                     Fix the storage failure, then retry."
                )))
            }
            (Some(_), false) => style::warning(&format!(
                "Could not refresh the token for Account-{num}; continuing with the stored credentials."
            )),
            (None, _) => {}
        }
    }
    {
        let _lock = FileLock::acquire_timeout(&app.paths.lock_file, BOOTSTRAP_LOCK_TIMEOUT)?
            .ok_or_else(|| Error::Lock("Failed to acquire lock - another instance may be running".into()))?;
        // Swap and move hold this lock for their whole mutation, so from
        // here the backup that seeds the profile cannot change owner.
        resolve_expecting(app, num, Some(identity))?;
        let mut dropped = false;
        if is_session_stale(&dir) && quiescent(&dir) {
            let _ = invalidate_session_credentials(&app.store, &dir);
            dropped = true;
        }
        if is_session_valid(&app.store, claude, &dir, email, org_uuid) {
            // A peer may have bootstrapped on an older generation.
            let profile = read_session_credentials(&app.store, &dir).unwrap_or_default();
            let backup = app.store.read_backup(num, email);
            let matches = profile.is_empty()
                || backup.is_empty()
                || creds::credential_fingerprint(&profile) == creds::credential_fingerprint(&backup);
            // A login dropped above is always written again: with its
            // Keychain item left behind, the probe can still say "valid".
            if (dropped || !matches) && quiescent(&dir) {
                bootstrap(app, &dir, num, email, org_uuid)?;
            }
            sync_sharing(&dir, opts.share, share_history);
            return Ok((dir, num.to_string()));
        }
        // A session may have started there since the check above.
        refuse_to_reseed_under_a_session(app, &dir, num, email, org_uuid)?;
        bootstrap(app, &dir, num, email, org_uuid)?;
        sync_sharing(&dir, opts.share, share_history);
        let mut verdict = session_validity(claude, &dir, email, org_uuid);
        if verdict == Validity::Unknown && artifacts_say_usable(&app.store, &dir, email, org_uuid) {
            verdict = Validity::Valid;
        }
        match verdict {
            Validity::Valid => {}
            Validity::Unknown | Validity::Unreachable => {
                return Err(Error::Session(format!(
                    "Session profile for Account-{num} ({email}) could not be verified: `claude auth \
                     status` did not run or did not answer. The profile is left in place — check \
                     that `claude` is on PATH, then retry."
                )))
            }
            Validity::Invalid => {
                delete_session_profile(&app.store, &dir);
                return Err(Error::Session(format!(
                    "Session profile for Account-{num} ({email}) failed validation. Sign that \
                     account in again: cswap login {num}"
                )));
            }
        }
        // The lock is released here, before exec: claude must not inherit it.
    }
    Ok((dir, num.to_string()))
}

/// The managed account whose login the default profile holds, as
/// `(email, organizationUuid)`.
///
/// The default profile's config only names an account; another host signed
/// in to a different one can have rewritten it. Plain claude would run as
/// the login's account, and a session for that account would be a second
/// copy of the default login, so the login itself is asked. It is read from
/// the default profile whatever `CLAUDE_CONFIG_DIR` says, which means taking
/// the variable out of this process's environment for the length of the
/// read: every path this crate resolves reads it afresh. Nothing else runs
/// in the process at this point of a launch.
fn default_login_account(app: &App) -> Option<(String, String)> {
    let labelled = app.default_profile_identity();
    let preset = std::env::var_os("CLAUDE_CONFIG_DIR");
    if preset.is_some() {
        std::env::remove_var("CLAUDE_CONFIG_DIR");
    }
    let account = app.live_login_account(labelled.as_ref());
    if let Some(preset) = preset {
        std::env::set_var("CLAUDE_CONFIG_DIR", preset);
    }
    account
}

/// What a launch with no account argument runs as: the account mapped to the
/// current directory with the identity the mapping names, or `None` for
/// plain claude on the default login (after saying so).
fn mapped_account_for_cwd(app: &App, require_session: bool) -> Result<Option<(String, (String, String))>> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let (slot, email, org) = crate::mappings::account_for_directory(app, &cwd);
    if let (Some(slot), Some(email)) = (&slot, &email) {
        return Ok(Some((slot.clone(), (email.clone(), org))));
    }
    if require_session {
        // Before either "launching the default account" notice: this launch
        // is exactly what the flag exists to prevent.
        let reason = match &email {
            Some(email) => format!("Mapped account {email} no longer exists"),
            None => format!("No account is mapped for {}", cwd.display()),
        };
        return Err(Error::Session(format!(
            "{reason}, so this launch would run plain claude on the default login rather than in a session \
             profile, which --require-session refuses. Pass an account (number or email), or map this directory \
             with `cswap map <NUM|EMAIL>`."
        )));
    }
    match email {
        Some(email) => {
            style::warning(&format!("Mapped account {email} no longer exists — launching the default account."))
        }
        None => crate::out!(
            "{}",
            dimmed(&format!("No account mapped for {} — launching the default account.", cwd.display()))
        ),
    }
    Ok(None)
}

/// `cswap run [ACCOUNT] [-- claude args]`. Returns only on failure.
pub fn run(app: &App, identifier: Option<&str>, opts: &RunOptions, claude_args: &[String]) -> Result<()> {
    // An explicit account pins nothing yet; a mapped launch is held to the
    // account its mapping names.
    let (identifier, expected) = match identifier {
        Some(identifier) => (identifier.to_string(), None),
        None => match mapped_account_for_cwd(app, opts.require_session)? {
            Some((slot, identity)) => (slot, Some(identity)),
            None => {
                // Plain claude, environment untouched.
                let mut cmd = Command::new(find_claude()?);
                cmd.args(claude_args);
                return Err(exec(cmd));
            }
        },
    };
    let claude = find_claude()?;
    let (num, email, org_uuid) = resolve_expecting(app, &identifier, expected.as_ref())?;
    // The guards and the fast path below judge this account, so it is the
    // one the profile set-up has to find under `identifier` as well.
    let identity = (email.clone(), org_uuid.clone());
    let api_key = app.roster_required()?.is_api_key(&num);
    let is_default = !api_key && default_login_account(app).as_ref() == Some(&identity);
    let signed_out = is_default && default_login_signed_out(app);
    if signed_out {
        crate::out!(
            "{}",
            dimmed(&format!(
                "Account-{num} ({email}) is the default login, but that login holds no usable \
                 token; launching from the stored login in a session profile."
            ))
        );
    }
    if is_default && !signed_out {
        // A second copy of the active credential would go stale, so the
        // default login runs as plain claude.
        if opts.require_session {
            return Err(Error::Session(format!(
                "Account-{num} ({email}) is the active default login, so this launch would run plain \
                 claude on the default login rather than in a session profile (a second copy of the \
                 active credential would drift). Switch the default login to another account first, \
                 or run `claude` directly."
            )));
        }
        crate::out!(
            "{}",
            dimmed(&format!(
                "Account-{num} ({email}) is already the active default login — launching claude directly."
            ))
        );
        // History the account's sessions wrote into its own profile is not
        // what plain claude shows.
        let dir = session_dir(&app.paths, &num, &email);
        if HISTORY_ITEMS.iter().any(|name| dir.join(name).exists() && !is_link(&dir.join(name))) {
            crate::out!(
                "{}",
                dimmed("   This launch uses the default login's chat history (~/.claude), not the account's own.")
            );
        }
        let mut cmd = Command::new(&claude);
        cmd.args(claude_args).env_remove("CLAUDE_CONFIG_DIR");
        return Err(exec(cmd));
    }
    if let Ok(preset) = std::env::var("CLAUDE_CONFIG_DIR") {
        if !preset.is_empty() {
            style::warning(&format!("CLAUDE_CONFIG_DIR is already set ({preset}); overriding it for this launch."));
        }
    }
    let scrubbed: Vec<&str> =
        AUTH_OVERRIDE_ENV_VARS.iter().copied().filter(|v| std::env::var(v).is_ok_and(|x| !x.is_empty())).collect();
    if !scrubbed.is_empty() {
        style::warning(&format!(
            "Ignoring {} for this session — it would override the selected account inside Claude Code.",
            scrubbed.join(", ")
        ));
    }
    // Defined, not merely non-empty: an empty value selects the default
    // login's store.
    if std::env::var_os(CREDENTIAL_STORE_ENV_VAR).is_some() {
        style::warning(&format!(
            "Ignoring {CREDENTIAL_STORE_ENV_VAR} for this session: it would make Claude Code read its login from \
             another credential store than the selected account's profile."
        ));
    }
    if api_key {
        let dir = session_dir(&app.paths, &num, &email);
        let mut cmd = session_command(&claude, &dir);
        {
            let _lock = FileLock::acquire(&app.paths.lock_file)?;
            resolve_expecting(app, &num, Some(&identity))?;
            let (key, unreadable) = app.store.read_backup_ex(&num, &email);
            let key = key.trim();
            if unreadable || !creds::looks_like_api_key(key) {
                return Err(Error::Session(format!("Account-{num} has no readable API key.")));
            }
            fsutil::create_private_dir(&dir)?;
            {
                let _cfg = DirLock::acquire(&dir.join(".claude.json.lock"), DEFAULT_TIMEOUT, CONFIG_STALENESS)?;
                let path = dir.join(".claude.json");
                let mut doc = load_profile_config(&path)?;
                doc.insert("hasCompletedOnboarding".into(), json!(true));
                crate::store::approve_api_key(&mut doc, key);
                jsonio::write_object(&path, &doc)?;
            }
            sync_sharing(
                &dir,
                opts.share,
                opts.share_history.unwrap_or_else(|| app.settings.get_bool("run.shareHistory")),
            );
            cmd.env_remove("ANTHROPIC_BASE_URL").env("ANTHROPIC_API_KEY", key);
        }
        crate::out!("{} Account-{num} ({email}) {}", accent("Launching"), muted("[session mode]"));
        cmd.args(claude_args);
        return Err(exec(cmd));
    }
    let (dir, num) = setup_session(app, &claude, &identifier, &identity, opts)?;
    crate::out!("{} Account-{num} ({email}) {}", accent("Launching"), muted("[session mode]"));
    let mut cmd = session_command(&claude, &dir);
    cmd.args(claude_args);
    Err(exec(cmd))
}

/// Every session profile directory under `sessions/`.
pub fn all_session_dirs(paths: &DataPaths) -> Vec<PathBuf> {
    fs::read_dir(&paths.sessions_dir)
        .map(|entries| entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_account_app(dir: &Path) -> App {
        use crate::keychain::DirKeychain;
        use crate::platform::Platform;
        use crate::settings::Settings;
        use crate::usage_store::UsageStore;
        let paths = DataPaths::new(dir.join("data"));
        fs::create_dir_all(&paths.root).unwrap();
        let roster = json!({
            "activeAccountNumber": 1, "sequence": [1, 2],
            "accounts": {
                "1": {"email": "a@x.com", "uuid": "u1", "organizationUuid": "org", "alias": "work"},
                "2": {"email": "a@x.com", "uuid": "u1", "organizationUuid": ""},
            },
        });
        fs::write(&paths.sequence_file, roster.to_string()).unwrap();
        App {
            platform: Platform::Linux,
            store: CredentialStore::new(Platform::Linux, paths.clone(), Box::new(DirKeychain::new(&dir.join("kc")))),
            usage: UsageStore::new(&paths.cache_dir),
            settings: Settings::load(&paths.root),
            paths,
            verdicts: Default::default(),
            session_login_looks: Default::default(),
            ignored_logins: Default::default(),
            snapshot_cache: Default::default(),
        }
    }

    #[test]
    fn a_settled_launch_insists_on_the_account_it_settled_on() {
        let dir = tempfile::tempdir().unwrap();
        let app = two_account_app(dir.path());
        let org = ("a@x.com".to_string(), "org".to_string());
        let personal = ("a@x.com".to_string(), String::new());
        let message = |r: Result<(String, String, String)>| r.err().map(|e| e.message()).unwrap_or_default();

        assert_eq!(resolve_expecting(&app, "1", None).unwrap(), ("1".into(), "a@x.com".into(), "org".into()));
        assert_eq!(resolve_expecting(&app, "1", Some(&org)).unwrap().0, "1");
        // An alias follows its account.
        assert_eq!(resolve_expecting(&app, "work", Some(&org)).unwrap().0, "1");
        // Same email, other organization: an empty one is no wildcard.
        let changed = message(resolve_expecting(&app, "1", Some(&personal)));
        assert!(changed.starts_with("The account this launch settled on (a@x.com) is not what slot 1 names now."));
        assert!(changed.ends_with("Check `cswap list`, then run the command again."));
        // A slot that emptied under a settled launch is a change; a typo
        // with nothing settled stays a typo.
        assert!(message(resolve_expecting(&app, "9", Some(&org))).contains("is not what slot 9 names now"));
        assert!(matches!(resolve_expecting(&app, "9", None), Err(Error::AccountNotFound(_))));
        assert!(message(resolve_expecting(&app, "gone", Some(&org))).contains("is not what 'gone' names now"));
    }

    #[test]
    fn slug_examples() {
        assert_eq!(slug("alice@example.com"), "alice_example.com");
        assert_eq!(slug("bob.smith+tag@corp.io"), "bob.smith_tag_corp.io");
        assert_eq!(slug("josé@ex.com"), "jos__ex.com");
    }

    #[test]
    fn profile_service_names_match_the_spec_vectors() {
        // Computed with Python's hashlib over the same strings.
        assert_eq!(
            crate::store::keychain_service_name("/Users/alice/.claude-swap-backup/sessions/2-alice_example.com"),
            "Claude Code-credentials-6af87746"
        );
        assert_eq!(
            crate::store::keychain_service_name("/Users/alice/.claude-swap-backup/sessions/2-alice_example.com/"),
            "Claude Code-credentials-38e95dec"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn kernel_start_time_agrees_with_ps() {
        let pid = std::process::id() as i64;
        let kernel = kernel_start_time(pid).expect("own start time");
        let mut cmd = Command::new("ps");
        cmd.args(["-o", "lstart=", "-p", &pid.to_string()]).env("LC_ALL", "C").env("TZ", "UTC");
        let out = proc::run_with_timeout(cmd, None, Duration::from_secs(5)).unwrap_or_else(|_| panic!("ps failed"));
        let from_ps = parse_lstart(out.stdout.trim()).expect("lstart");
        assert!((kernel - from_ps).abs() <= 1, "kernel {kernel} vs ps {from_ps}");
        assert_eq!(kernel_start_time(999_999_999), None);
    }

    #[test]
    fn lstart_parses_by_hand() {
        assert_eq!(parse_lstart("Wed Sep  2 20:35:59 2026"), Some(1_788_381_359));
        assert_eq!(parse_lstart("garbage"), None);
    }

    #[test]
    fn live_session_scan_ignores_dead_pids_and_counts_unreadable_records() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(scan_live_sessions(dir.path()).1, 0);
        let sessions = dir.path().join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::write(sessions.join("1.json"), json!({"pid": 999_999_999i64}).to_string()).unwrap();
        fs::write(sessions.join("2.json"), "{not json").unwrap();
        fs::write(sessions.join("3.json"), json!({"pid": std::process::id(), "sessionId": "s"}).to_string()).unwrap();
        let (live, unreadable) = scan_live_sessions(dir.path());
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].pid, std::process::id() as i64);
        assert_eq!(unreadable, 1);
        assert!(!quiescent(dir.path()));
    }

    const SEED_CREDS: &str = r#"{"claudeAiOauth":{"accessToken":"at-old","refreshToken":"rt-old","expiresAt":1000}}"#;
    const ROTATED_CREDS: &str =
        r#"{"claudeAiOauth":{"accessToken":"at-new","refreshToken":"rt-new","expiresAt":2000}}"#;
    const BOOT_EMAIL: &str = "a@example.com";

    /// A keychain whose deletes are refused while its reads and writes work:
    /// a profile item that stays behind after a seed.
    struct DeleteFailsKc {
        inner: crate::keychain::DirKeychain,
    }
    impl crate::keychain::Keychain for DeleteFailsKc {
        fn get(&self, s: &str, a: &str) -> crate::keychain::KcResult<Option<String>> {
            crate::keychain::Keychain::get(&self.inner, s, a)
        }
        fn set(&self, s: &str, a: &str, p: &str) -> crate::keychain::KcResult<()> {
            crate::keychain::Keychain::set(&self.inner, s, a, p)
        }
        fn delete(&self, _: &str, _: &str) -> crate::keychain::KcResult<()> {
            Err(crate::keychain::KeychainError::Failed("delete refused".into()))
        }
    }

    /// A macOS app whose slot 2 stores `SEED_CREDS`, with a session profile
    /// seeded from it and `profile_item` in the profile's Keychain item.
    /// Returns the app, the profile dir, and a plain handle on the fake
    /// keychain directory for arranging and inspecting items.
    fn bootstrappable_app(
        root: &Path,
        delete_fails: bool,
        profile_item: Option<&str>,
    ) -> (App, PathBuf, crate::keychain::DirKeychain) {
        use crate::keychain::{DirKeychain, Keychain};
        use crate::platform::Platform;
        use crate::settings::Settings;
        use crate::usage_store::UsageStore;
        let paths = DataPaths::new(root.join("data"));
        fs::create_dir_all(&paths.root).unwrap();
        let kc_dir = root.join("kc");
        let kc: Box<dyn Keychain> = if delete_fails {
            Box::new(DeleteFailsKc { inner: DirKeychain::new(&kc_dir) })
        } else {
            Box::new(DirKeychain::new(&kc_dir))
        };
        let app = App {
            platform: Platform::MacOs,
            store: CredentialStore::new(Platform::MacOs, paths.clone(), kc),
            usage: UsageStore::new(&paths.cache_dir),
            settings: Settings::load(&paths.root),
            paths,
            verdicts: Default::default(),
            session_login_looks: Default::default(),
            ignored_logins: Default::default(),
            snapshot_cache: Default::default(),
        };
        app.store.write_backup("2", BOOT_EMAIL, SEED_CREDS).unwrap();
        app.write_config_backup(
            "2",
            BOOT_EMAIL,
            &json!({"oauthAccount": {"emailAddress": BOOT_EMAIL, "organizationUuid": ""}}).to_string(),
        )
        .unwrap();
        let dir = session_dir(&app.paths, "2", BOOT_EMAIL);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(".claude.json"),
            json!({"oauthAccount": {"emailAddress": BOOT_EMAIL, "organizationUuid": ""}}).to_string(),
        )
        .unwrap();
        fs::write(dir.join(".credentials.json"), SEED_CREDS).unwrap();
        let plain = DirKeychain::new(&kc_dir);
        if let Some(item) = profile_item {
            plain
                .set(
                    &crate::store::keychain_service_name(&dir.display().to_string()),
                    &crate::keychain::keychain_account_name(),
                    item,
                )
                .unwrap();
        }
        (app, dir, plain)
    }

    fn profile_item(kc: &crate::keychain::DirKeychain, dir: &Path) -> Option<String> {
        use crate::keychain::Keychain;
        kc.get(
            &crate::store::keychain_service_name(&dir.display().to_string()),
            &crate::keychain::keychain_account_name(),
        )
        .unwrap()
    }

    #[test]
    fn bootstrap_saves_the_profiles_newer_login_before_seeding() {
        let root = tempfile::tempdir().unwrap();
        let (app, dir, kc) = bootstrappable_app(root.path(), false, Some(ROTATED_CREDS));
        bootstrap(&app, &dir, "2", BOOT_EMAIL, "").unwrap();
        assert_eq!(app.store.read_backup("2", BOOT_EMAIL), ROTATED_CREDS);
        assert_eq!(fs::read_to_string(dir.join(".credentials.json")).unwrap(), ROTATED_CREDS);
        assert_eq!(profile_item(&kc, &dir), None);
    }

    #[test]
    fn a_seed_that_cannot_happen_keeps_the_profiles_login() {
        let root = tempfile::tempdir().unwrap();
        let (app, dir, kc) = bootstrappable_app(root.path(), false, Some(ROTATED_CREDS));
        app.write_config_backup("2", BOOT_EMAIL, "{}").unwrap();
        let err = bootstrap(&app, &dir, "2", BOOT_EMAIL, "").unwrap_err();
        assert!(err.message().contains("no stored config"), "{}", err.message());
        assert_eq!(profile_item(&kc, &dir).as_deref(), Some(ROTATED_CREDS));
    }

    #[test]
    fn a_newer_login_without_an_identity_stops_with_the_remedy() {
        let root = tempfile::tempdir().unwrap();
        let (app, dir, kc) = bootstrappable_app(root.path(), false, Some(ROTATED_CREDS));
        fs::remove_file(dir.join(".claude.json")).unwrap();
        let err = bootstrap(&app, &dir, "2", BOOT_EMAIL, "").unwrap_err();
        assert!(err.message().contains("cswap login 2"), "{}", err.message());
        assert_eq!(profile_item(&kc, &dir).as_deref(), Some(ROTATED_CREDS));
        assert_eq!(app.store.read_backup("2", BOOT_EMAIL), SEED_CREDS);
    }

    #[test]
    fn an_unreadable_profile_item_is_not_seeded_over() {
        let root = tempfile::tempdir().unwrap();
        let (app, dir, _) = bootstrappable_app(root.path(), false, Some(ROTATED_CREDS));
        fs::write(root.path().join("kc/LOCKED"), "").unwrap();
        let err = bootstrap(&app, &dir, "2", BOOT_EMAIL, "").unwrap_err();
        assert!(err.message().contains("session profile's Keychain item cannot be read"), "{}", err.message());
        assert!(err.message().contains("do not re-add"), "{}", err.message());
        assert_eq!(fs::read_to_string(dir.join(".credentials.json")).unwrap(), SEED_CREDS);
    }

    #[test]
    fn an_item_that_stays_with_another_login_stops_the_launch() {
        let other = r#"{"claudeAiOauth":{"accessToken":"at-x","refreshToken":"rt-x","expiresAt":500}}"#;
        let root = tempfile::tempdir().unwrap();
        let (app, dir, _) = bootstrappable_app(root.path(), true, Some(other));
        fs::write(dir.join(".credentials.json"), "seed-before").unwrap();
        let err = bootstrap(&app, &dir, "2", BOOT_EMAIL, "").unwrap_err();
        let service = crate::store::keychain_service_name(&dir.display().to_string());
        assert!(err.message().contains("still holds another login"), "{}", err.message());
        assert!(err.message().contains(&service), "{}", err.message());
        assert!(is_session_stale(&dir));
        assert_eq!(fs::read_to_string(dir.join(".credentials.json")).unwrap(), "seed-before");
    }

    #[test]
    fn an_item_that_stays_with_the_stored_login_is_seeded() {
        let root = tempfile::tempdir().unwrap();
        let (app, dir, _) = bootstrappable_app(root.path(), true, Some(SEED_CREDS));
        bootstrap(&app, &dir, "2", BOOT_EMAIL, "").unwrap();
        assert_eq!(fs::read_to_string(dir.join(".credentials.json")).unwrap(), SEED_CREDS);
    }

    #[test]
    fn invalidate_marks_stale_when_the_item_cannot_be_deleted() {
        use crate::platform::Platform;
        let root = tempfile::tempdir().unwrap();
        let paths = DataPaths::new(root.path().join("data"));
        let kc_dir = root.path().join("kc");
        let store = CredentialStore::new(
            Platform::MacOs,
            paths.clone(),
            Box::new(DeleteFailsKc { inner: crate::keychain::DirKeychain::new(&kc_dir) }),
        );
        let dir = root.path().join("2-a_example.com");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(".credentials.json"), SEED_CREDS).unwrap();
        invalidate_session_credentials(&store, &dir).unwrap();
        assert!(!dir.join(".credentials.json").exists());
        assert!(is_session_stale(&dir));

        let store = CredentialStore::new(Platform::MacOs, paths, Box::new(crate::keychain::DirKeychain::new(&kc_dir)));
        fs::write(dir.join(".credentials.json"), SEED_CREDS).unwrap();
        invalidate_session_credentials(&store, &dir).unwrap();
        assert!(!is_session_stale(&dir));
    }

    #[test]
    fn holds_login_knows_an_emptied_login_from_a_held_one() {
        use crate::platform::Platform;
        let root = tempfile::tempdir().unwrap();
        let paths = DataPaths::new(root.path().join("data"));
        let store = CredentialStore::new(
            Platform::Linux,
            paths,
            Box::new(crate::keychain::DirKeychain::new(&root.path().join("kc"))),
        );
        let dir = root.path().join("profile");
        assert!(!holds_login(&store, &dir), "no profile, no login");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join(".credentials.json");
        fs::write(&file, "").unwrap();
        assert!(!holds_login(&store, &dir));
        fs::write(&file, r#"{"claudeAiOauth":{"accessToken":"","refreshToken":""}}"#).unwrap();
        assert!(!holds_login(&store, &dir), "both tokens emptied is no login");
        fs::write(&file, r#"{"claudeAiOauth":{"accessToken":"at-x"}}"#).unwrap();
        assert!(holds_login(&store, &dir));
        fs::write(&file, r#"{"claudeAiOauth":{"refreshToken":"rt-x"}}"#).unwrap();
        assert!(holds_login(&store, &dir));
        fs::write(&file, "{}").unwrap();
        assert!(!holds_login(&store, &dir));
        fs::write(&file, "not json").unwrap();
        assert!(holds_login(&store, &dir), "unreadable material may hold one");
    }

    fn live_record(dir: &Path) {
        let sessions = dir.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::write(
            sessions.join("live.json"),
            json!({"pid": std::process::id(), "sessionId": "s", "cwd": "/work", "entrypoint": "cli"}).to_string(),
        )
        .unwrap();
    }

    #[test]
    fn refuse_to_reseed_names_the_running_instance_it_protects() {
        let root = tempfile::tempdir().unwrap();
        let app = two_account_app(root.path());
        let dir = root.path().join("profile");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(".credentials.json"), SEED_CREDS).unwrap();
        fs::write(
            dir.join(".claude.json"),
            json!({"oauthAccount": {"emailAddress": "a@x.com", "organizationUuid": "org"}}).to_string(),
        )
        .unwrap();
        live_record(&dir);
        let err = refuse_to_reseed_under_a_session(&app, &dir, "1", "a@x.com", "org").unwrap_err();
        assert!(err.message().contains("could not be confirmed with `claude auth status`"), "{}", err.message());
        assert!(err.message().contains("Close that instance first"), "{}", err.message());
        assert!(err.message().contains(&format!("PID {}", std::process::id())), "{}", err.message());

        // Signed in to another account inside the session.
        fs::write(
            dir.join(".claude.json"),
            json!({"oauthAccount": {"emailAddress": "other@x.com", "organizationUuid": ""}}).to_string(),
        )
        .unwrap();
        let err = refuse_to_reseed_under_a_session(&app, &dir, "1", "a@x.com", "org").unwrap_err();
        assert!(err.message().contains("signed in to another account runs"), "{}", err.message());

        // No login held: seeding overwrites nothing, live or not.
        fs::write(dir.join(".credentials.json"), r#"{"claudeAiOauth":{"accessToken":"","refreshToken":""}}"#).unwrap();
        fs::write(
            dir.join(".claude.json"),
            json!({"oauthAccount": {"emailAddress": "a@x.com", "organizationUuid": "org"}}).to_string(),
        )
        .unwrap();
        assert!(refuse_to_reseed_under_a_session(&app, &dir, "1", "a@x.com", "org").is_ok());

        // Only an unreadable record: it may be a running session's.
        fs::write(dir.join(".credentials.json"), SEED_CREDS).unwrap();
        fs::remove_file(dir.join("sessions/live.json")).unwrap();
        fs::write(dir.join("sessions/bad.json"), "{nope").unwrap();
        let err = refuse_to_reseed_under_a_session(&app, &dir, "1", "a@x.com", "org").unwrap_err();
        assert!(err.message().contains("could not be read"), "{}", err.message());
        assert!(err.message().contains("remove or repair them"), "{}", err.message());
    }

    /// A stand-in `claude`: signed in only while the profile holds the seed.
    #[cfg(unix)]
    fn fake_claude(root: &Path) -> PathBuf {
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let script = r#"#!/bin/sh
dir="${CLAUDE_CONFIG_DIR:-$HOME/.claude}"
if [ "$1" = "auth" ] && [ "$2" = "status" ]; then
  if grep -q "at-seed" "$dir/.credentials.json" 2>/dev/null; then
    email=$(grep -o '"emailAddress": *"[^"]*"' "$dir/.claude.json" | head -1 | sed 's/.*: *"\(.*\)"/\1/')
    printf '{"loggedIn": true, "authMethod": "claude.ai", "email": "%s"}\n' "$email"
    exit 0
  fi
  echo '{"loggedIn": false}'
  exit 1
fi
exit 0
"#;
        let path = bin.join("claude");
        fs::write(&path, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn run_leaves_a_live_profiles_login_alone_when_the_probe_cannot_confirm_it() {
        let root = tempfile::tempdir().unwrap();
        let app = two_account_app(root.path());
        let dir = session_dir(&app.paths, "1", "a@x.com");
        fs::create_dir_all(&dir).unwrap();
        let held = r#"{"claudeAiOauth":{"accessToken":"at-live","refreshToken":"rt-live","expiresAt":9999999999000}}"#;
        fs::write(dir.join(".credentials.json"), held).unwrap();
        fs::write(
            dir.join(".claude.json"),
            json!({"oauthAccount": {"emailAddress": "a@x.com", "organizationUuid": "org"}}).to_string(),
        )
        .unwrap();
        live_record(&dir);
        let claude = fake_claude(root.path());
        let opts = RunOptions { share: false, share_history: Some(false), require_session: false };
        let identity = ("a@x.com".to_string(), "org".to_string());
        let err = setup_session(&app, &claude, "1", &identity, &opts).unwrap_err();
        assert!(err.message().contains("could not be confirmed"), "{}", err.message());
        assert_eq!(fs::read_to_string(dir.join(".credentials.json")).unwrap(), held);
    }

    #[cfg(unix)]
    #[test]
    fn run_seeds_a_live_profile_only_when_it_holds_no_login() {
        let root = tempfile::tempdir().unwrap();
        let app = two_account_app(root.path());
        let seed = r#"{"claudeAiOauth":{"accessToken":"at-seed"}}"#;
        app.store.write_backup("1", "a@x.com", seed).unwrap();
        app.write_config_backup(
            "1",
            "a@x.com",
            &json!({"oauthAccount": {"emailAddress": "a@x.com", "organizationUuid": "org"}}).to_string(),
        )
        .unwrap();
        let dir = session_dir(&app.paths, "1", "a@x.com");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(".credentials.json"), r#"{"claudeAiOauth":{"accessToken":"","refreshToken":""}}"#).unwrap();
        fs::write(
            dir.join(".claude.json"),
            json!({"oauthAccount": {"emailAddress": "a@x.com", "organizationUuid": "org"}}).to_string(),
        )
        .unwrap();
        live_record(&dir);
        let claude = fake_claude(root.path());
        let opts = RunOptions { share: false, share_history: Some(false), require_session: false };
        let identity = ("a@x.com".to_string(), "org".to_string());
        let (out, num) = setup_session(&app, &claude, "1", &identity, &opts).unwrap();
        assert_eq!(num, "1");
        assert_eq!(out, dir);
        assert_eq!(fs::read_to_string(dir.join(".credentials.json")).unwrap(), seed);
    }

    #[test]
    fn sign_in_remedy_names_add_token_for_a_token_slot() {
        assert_eq!(sign_in_remedy("2", "a@example.com"), "'cswap login 2'");
        assert_eq!(
            sign_in_remedy("3", "work-3@token.local"),
            "'cswap add-token --slot 3 --email work-3@token.local' with a new token"
        );
    }

    #[test]
    fn session_details_name_the_pid_and_directory() {
        let s = ClaudeSession { pid: 4242, cwd: "/work/tree".into(), entrypoint: "cli".into(), ..Default::default() };
        let details = session_details(std::slice::from_ref(&s));
        assert!(details.contains("PID 4242"), "{details}");
        assert!(details.contains("/work/tree"), "{details}");
        assert_eq!(session_details(&[]), "");
    }

    #[test]
    fn stale_marker_is_a_sibling_dot_file() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("2-a_b.com");
        fs::create_dir_all(&dir).unwrap();
        assert!(!is_session_stale(&dir));
        assert!(mark_session_stale(&dir));
        assert!(root.path().join(".2-a_b.com.cswap-stale-credentials").exists());
        assert!(is_session_stale(&dir));
        clear_session_stale(&dir);
        assert!(!is_session_stale(&dir));
    }
}
