//! Claude Desktop, one window per account: `cswap desktop` (experimental,
//! macOS only in this port).
//!
//! `cswap desktop N` starts a copy of the Claude Desktop app on a data folder
//! of its own, `<data root>/desktop/<account>`. The app keeps its sign-in in
//! its data folder, so each account's window stays signed in to that account
//! and no window signs another out. cswap never reads or writes that sign-in:
//! the first time a window opens, the person signs in there, and nothing here
//! checks which account they chose.
//!
//! The folder is chosen with Chromium's `--user-data-dir` switch, which
//! Anthropic does not document for this app. What claude-swap measured on
//! Claude Desktop 18.35363.2, and what this module is built on:
//!
//! - Nothing in the app stops a second copy on the same folder. So a window
//!   is opened under a lock held from the look at the process list until the
//!   copy that was started is in that list, and a running copy is brought
//!   forward instead of starting another. Deleting a folder takes the same
//!   lock, and `cswap purge` holds it from its last look for an open window
//!   until the data directory is gone.
//! - `open` hands the app the caller's environment. A terminal's variables
//!   (`CLAUDE_CONFIG_DIR`, `CLAUDE_CODE_OAUTH_TOKEN`) would reach the app and
//!   the Claude Code it runs, so the app is started with the few variables a
//!   login session has.
//! - The main process carries the switch on its command line and no
//!   `--type=` argument; the helper processes carry both.
//! - `config.json` in the data folder records the uuid of the account last
//!   seen signed in (`lastKnownAccountUuid`) and keeps it after a sign-out.
//!   That one key is read, for display only. The same file holds the app's
//!   sign-in, which is never read.
//!
//! The folder name comes from the account's email and organisation, not its
//! slot number, so `cswap swap` and `cswap move` leave it alone.
//!
//! # Test seams
//!
//! All of them are compiled out of release builds.
//!
//! A debug build never reads the real process list, never runs `open` and
//! never runs `osascript`, unless `CSWAP_ALLOW_REAL_DESKTOP=1` is set and
//! neither stand-in below is. Without that, the process list reads as "could
//! not be read" and a start fails, so a test that forgets a stand-in refuses
//! to act instead of opening the developer's own app.
//!
//! - `CSWAP_TEST_PS_FILE`: the process list is the content of this file, in
//!   the format of `/bin/ps -axww -o pid=,command=` (one `pid command` line
//!   per process). A file that is missing means the list could not be read.
//! - `CSWAP_TEST_OPEN_SCRIPT`: run instead of `/usr/bin/open`, as
//!   `/bin/sh <script> <the arguments of open>`, with the environment `open`
//!   would get. A test's script plays the app: it adds a line to the process
//!   list file, puts a file in the folder, or fails.
//! - `CSWAP_TEST_DESKTOP_WAIT_MS`: how long to wait, in milliseconds, for
//!   the app to show up, for its first files and for the launch lock, in
//!   place of 20, 10 and 30 seconds. Messages still name the real time.
//!
//! `osascript` has no stand-in: with either stand-in set, bringing a window
//! forward does nothing.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::app::App;
use crate::error::{Error, Result};
use crate::lock::FileLock;
use crate::paths::{self, DataPaths};
use crate::platform::Platform;
use crate::proc;
use crate::roster::Roster;
use crate::session;
use crate::style::{self, accent, bold, dimmed, muted};

const BUNDLE_ID: &str = "com.anthropic.claudefordesktop";
const DESKTOP_DIRNAME: &str = "desktop";
const DOWNLOAD_URL: &str = "https://claude.ai/download";
const UNSUPPORTED: &str = "cswap desktop works on macOS only in this port for now.";
/// Why it could not be told whether a copy is running, as the start of a
/// sentence.
const CANNOT_TELL: &str = "Could not read the process list";

const LAUNCH_LOCK: &str = ".cswap-desktop.lock";
// claude-swap measured on 18.35363.2: the main process was in the process
// list within half a second of the start, and the folder had its first files
// within one.
const START_TIMEOUT: Duration = Duration::from_secs(20);
const FIRST_FILES_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(250);
/// Longer than a start can take, so a second cswap outwaits the first.
const LOCK_TIMEOUT: Duration = Duration::from_secs(30);
/// For each `ps`, `open` and `osascript` call.
const HELPER_TIMEOUT: Duration = Duration::from_secs(10);

// Absolute paths, never resolved through PATH.
const PS: &str = "/bin/ps";
const OPEN: &str = "/usr/bin/open";
const OSASCRIPT: &str = "/usr/bin/osascript";

/// What a login session gives an app started from the Dock or Finder, as far
/// as the app needs it. launchd adds its own on top.
const LAUNCH_ENV_KEYS: [&str; 6] = ["HOME", "USER", "LOGNAME", "SHELL", "TMPDIR", "LANG"];
const LAUNCH_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

const USAGE: &str = "usage: cswap desktop [-h] [--delete] [--debug] [NUM|EMAIL]";
const HELP: &str = "\
[EXPERIMENTAL, macOS] Open a Claude Desktop window for a stored account,
beside the normal app and the other accounts' windows. Each window keeps its
own sign-in: you sign in there once. With no account, lists the windows.

positional arguments:
  NUM|EMAIL   Account whose window to open (number, email or alias). Omit to
              list the windows.

options:
  -h, --help  show this help message and exit
  --delete    Delete the account's desktop folder (that window's sign-in and
              its list of conversations) instead of opening the window
  --debug     Enable debug logging

Examples:
  cswap desktop 2                 # open account 2's window, or bring it forward
  cswap desktop user@example.com
  cswap desktop                   # list the windows
  cswap desktop 2 --delete        # delete account 2's desktop folder";

/// The test seams described at the top of this file.
#[cfg(debug_assertions)]
mod seams {
    use std::env;
    use std::path::PathBuf;
    use std::time::Duration;

    pub const PS_FILE: &str = "CSWAP_TEST_PS_FILE";
    pub const OPEN_SCRIPT: &str = "CSWAP_TEST_OPEN_SCRIPT";

    pub fn path(name: &str) -> Option<PathBuf> {
        env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
    }

    /// Whether this process may read the real process list and start or
    /// activate the real app.
    pub fn system_helpers() -> bool {
        path(PS_FILE).is_none()
            && path(OPEN_SCRIPT).is_none()
            && env::var("CSWAP_ALLOW_REAL_DESKTOP").as_deref() == Ok("1")
    }

    pub fn wait() -> Option<Duration> {
        env::var("CSWAP_TEST_DESKTOP_WAIT_MS").ok()?.parse().ok().map(Duration::from_millis)
    }
}

/// A window could not be opened, or its folder not removed. No error kind of
/// its own: the kind is only printed by `--json`, which none of the commands
/// that can fail this way take.
fn failure(message: impl Into<String>) -> Error {
    Error::Config(message.into())
}

/// Whether this platform has `cswap desktop`.
fn supported() -> bool {
    Platform::detect().is_macos()
}

/// How long to wait for something that normally takes `production`.
fn budget(production: Duration) -> Duration {
    #[cfg(debug_assertions)]
    if let Some(wait) = seams::wait() {
        return wait;
    }
    production
}

// -- names and folders ----------------------------------------------------------------

fn desktop_root(paths: &DataPaths) -> PathBuf {
    paths.root.join(DESKTOP_DIRNAME)
}

/// Folder name for an account: its email made safe for a path, then eight hex
/// digits of a hash of the exact email and organisation.
///
/// The hash is what keeps two accounts apart. The readable part cannot:
/// `dev+work@x.co` and `dev_work@x.co` both read `dev_work_x.co`, a file
/// system that ignores case makes one name of two spellings, and two accounts
/// can share an email across organisations.
fn profile_name(email: &str, org_uuid: &str) -> String {
    let digest = Sha256::digest(format!("{email}\n{org_uuid}").as_bytes());
    let hash8: String = digest[..4].iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{hash8}", session::slug(email))
}

/// The data folder of an account's desktop window, whether or not one was
/// ever opened.
pub fn profile_dir(paths: &DataPaths, email: &str, org_uuid: &str) -> PathBuf {
    desktop_root(paths).join(profile_name(email, org_uuid))
}

/// Whether a window ever ran on this folder.
fn has_profile(folder: &Path) -> bool {
    fs::read_dir(folder).is_ok_and(|mut entries| entries.next().is_some())
}

/// Bytes the files under `folder` take, links not followed. What cannot be
/// read counts for nothing.
fn folder_size(folder: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![folder.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => stack.push(entry.path()),
                // `DirEntry::metadata` does not follow a link.
                Ok(_) => total += entry.metadata().map(|m| m.len()).unwrap_or(0),
                Err(_) => {}
            }
        }
    }
    total
}

/// A size in whole megabytes, as the listing and the questions show it.
fn megabytes(bytes: u64) -> String {
    format!("{:.0}", bytes as f64 / 1_000_000.0)
}

/// Whether a directory entry is a directory, through a link too. A link to
/// nothing is not one; any other failure is an error, so that a folder is
/// never passed over because it could not be looked at.
fn entry_is_dir(entry: &fs::DirEntry) -> io::Result<bool> {
    let kind = entry.file_type()?;
    if !kind.is_symlink() {
        return Ok(kind.is_dir());
    }
    match fs::metadata(entry.path()) {
        Ok(meta) => Ok(meta.is_dir()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Sorted names of the folders under the desktop root. No root means no
/// folders; a root that is there and cannot be read is an error.
fn list_folders(root: &Path) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry_is_dir(&entry)? {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    names.sort();
    Ok(names)
}

/// Sorted names of the folders under the desktop root, for display: what
/// cannot be read is left out. `cswap purge` lists these among what it
/// removes.
pub fn folder_names(paths: &DataPaths) -> Vec<String> {
    list_folders(&desktop_root(paths)).unwrap_or_default()
}

// -- what is running ------------------------------------------------------------------

/// `(pid, command line)` of every process in `ps` output.
fn parse_process_list(text: &str) -> Vec<(u32, String)> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            let (pid, command) = line.split_once(' ').unwrap_or((line, ""));
            if !pid.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some((pid.parse().ok()?, command.to_string()))
        })
        .collect()
}

/// Every process, or `None` when the list cannot be read, which a caller
/// must not take for "none".
fn process_list() -> Option<Vec<(u32, String)>> {
    #[cfg(debug_assertions)]
    if !seams::system_helpers() {
        let text = seams::path(seams::PS_FILE).and_then(|file| fs::read_to_string(file).ok());
        if text.is_none() {
            crate::log::debug(
                "desktop: no process list. A debug build reads CSWAP_TEST_PS_FILE, or the real list with \
                 CSWAP_ALLOW_REAL_DESKTOP=1.",
            );
        }
        return text.as_deref().map(parse_process_list);
    }
    let mut command = Command::new(PS);
    command.args(["-axww", "-o", "pid=,command="]);
    match proc::run_with_timeout(command, None, HELPER_TIMEOUT) {
        Ok(out) if out.code == Some(0) => Some(parse_process_list(&out.stdout)),
        _ => None,
    }
}

/// The switch that puts a copy of the app on `folder`, as `ps` prints it.
fn switch_text(folder: &Path) -> String {
    format!("--user-data-dir={}", folder.display())
}

/// Whether a command line is the app's main process carrying `switch`.
///
/// `ps` joins the arguments with spaces, so the switch is matched as text
/// that ends at a space or at the end of the line. A folder name made by
/// [`profile_name`] holds no space, so one folder cannot be read as the start
/// of another. The program must be an app bundle's own executable, which
/// leaves out the `open` that carries the switch for a moment.
fn is_main_process(command: &str, switch: &str) -> bool {
    let Some(at) = command.find(switch) else { return false };
    if command.contains(" --type=") || !command[..at].contains(".app/Contents/MacOS/") {
        return false;
    }
    matches!(command[at + switch.len()..].chars().next(), None | Some(' '))
}

/// Pids in `rows` that are the app's main process on `folder`.
fn main_pids_in(rows: &[(u32, String)], folder: &Path) -> Vec<u32> {
    let switch = switch_text(folder);
    rows.iter().filter(|(_, command)| is_main_process(command, &switch)).map(|(pid, _)| *pid).collect()
}

/// Pids of the app's main process running on `folder`; `None` when the
/// process list cannot be read.
fn main_pids(folder: &Path) -> Option<Vec<u32>> {
    process_list().map(|rows| main_pids_in(&rows, folder))
}

/// Names of the folders under the desktop root that a window is running on;
/// `None` when that cannot be told. An error when the root is there and
/// cannot be listed: that is not "no window".
fn open_folders(root: &Path) -> Result<Option<BTreeSet<String>>> {
    let names = list_folders(root).map_err(|e| {
        failure(format!(
            "Could not list the folders in {}, so cswap cannot tell whether a Claude Desktop window is using one \
             of them: {e}",
            root.display()
        ))
    })?;
    // No folder, no window: a purge with no desktop folder does not need the
    // process list.
    if names.is_empty() {
        return Ok(Some(BTreeSet::new()));
    }
    let Some(rows) = process_list() else { return Ok(None) };
    Ok(Some(names.into_iter().filter(|name| !main_pids_in(&rows, &root.join(name)).is_empty()).collect()))
}

/// Fail unless it is certain that no window runs on `folder`.
pub fn ensure_closed(folder: &Path) -> Result<()> {
    if !supported() || !folder.exists() {
        return Ok(());
    }
    match main_pids(folder) {
        None => Err(failure(format!(
            "{CANNOT_TELL}, so cswap cannot tell whether a Claude Desktop window is using {}. Nothing was deleted.",
            folder.display()
        ))),
        Some(pids) if !pids.is_empty() => Err(failure(format!(
            "A Claude Desktop window is open on {}. Quit that window, then run this again.",
            folder.display()
        ))),
        Some(_) => Ok(()),
    }
}

/// Fail unless it is certain that no window runs on any folder under the
/// desktop root.
pub fn ensure_none_open(paths: &DataPaths) -> Result<()> {
    if !supported() {
        return Ok(());
    }
    let root = desktop_root(paths);
    match open_folders(&root)? {
        None => Err(failure(format!(
            "{CANNOT_TELL}, so cswap cannot tell whether a Claude Desktop window is using a folder in {}. Nothing \
             was deleted.",
            root.display()
        ))),
        Some(open) if !open.is_empty() => Err(failure(format!(
            "Claude Desktop window(s) opened with `cswap desktop` are running: {}. Quit them first, then run this \
             again.",
            open.into_iter().collect::<Vec<_>>().join(", ")
        ))),
        Some(_) => Ok(()),
    }
}

// -- the launch lock ------------------------------------------------------------------

/// The file of the lock that orders window starts and folder deletions.
///
/// It sits in the default `~/.claude` and not in the data directory: `cswap
/// purge` deletes that directory while it holds this lock, and a lock file
/// deleted while held lets the next start take a fresh one. So purge leaves
/// this file behind.
fn launch_lock_path() -> PathBuf {
    paths::default_claude_config_home().join(LAUNCH_LOCK)
}

fn launch_lock() -> Result<FileLock> {
    FileLock::acquire_timeout(&launch_lock_path(), budget(LOCK_TIMEOUT))?.ok_or_else(|| {
        Error::Lock("Another cswap is opening a Claude Desktop window or deleting its folder; try again.".into())
    })
}

/// Keep window starts waiting for as long as the returned lock lives.
///
/// `cswap purge` wraps its last look for an open window and the deletion
/// that follows in this. A start that waited then finds the data directory
/// gone and stops. Holds nothing where no window can be started.
pub fn starts_held() -> Result<Option<FileLock>> {
    if !supported() {
        return Ok(None);
    }
    launch_lock().map(Some)
}

// -- opening a window -----------------------------------------------------------------

/// Start a new copy of the app on `folder` through `open`.
fn start(folder: &Path) -> Result<()> {
    let mut switch = OsString::from("--user-data-dir=");
    switch.push(folder);
    let mut command = Command::new(OPEN);
    #[cfg(debug_assertions)]
    if !seams::system_helpers() {
        let Some(script) = seams::path(seams::OPEN_SCRIPT) else {
            return Err(failure(
                "Could not start Claude Desktop: a debug build starts only the stand-in named by \
                 CSWAP_TEST_OPEN_SCRIPT, or the app itself with CSWAP_ALLOW_REAL_DESKTOP=1",
            ));
        };
        command = Command::new("/bin/sh");
        command.arg(script);
    }
    command.args(["-n", "-b", BUNDLE_ID, "--args"]).arg(&switch);
    command.env_clear();
    for key in LAUNCH_ENV_KEYS {
        if let Some(value) = std::env::var_os(key).filter(|v| !v.is_empty()) {
            command.env(key, value);
        }
    }
    command.env("PATH", LAUNCH_PATH);
    let out = proc::run_with_timeout(command, None, HELPER_TIMEOUT).map_err(|e| {
        let why = match e {
            proc::ProcError::Spawn(e) | proc::ProcError::Wait(e) => e.to_string(),
            proc::ProcError::Timeout => format!("{OPEN} did not finish within {} seconds", HELPER_TIMEOUT.as_secs()),
        };
        failure(format!("Could not start Claude Desktop: {why}"))
    })?;
    if out.code != Some(0) {
        let detail = out.stderr.trim().lines().last().map(|line| format!("\n{line}")).unwrap_or_default();
        return Err(failure(format!("Could not start Claude Desktop. Is it installed? ({DOWNLOAD_URL}){detail}")));
    }
    Ok(())
}

/// Bring the copy of the app with this pid to the front. Whether it worked
/// is not looked at: the window is open either way.
fn focus(pid: u32) {
    #[cfg(debug_assertions)]
    if !seams::system_helpers() {
        return;
    }
    let script = format!(
        "ObjC.import(\"AppKit\");var app = $.NSRunningApplication.runningApplicationWithProcessIdentifier({pid});\
         app.isNil() ? false : app.activateWithOptions($.NSApplicationActivateAllWindows);"
    );
    let mut command = Command::new(OSASCRIPT);
    command.args(["-l", "JavaScript", "-e", &script]);
    let _ = proc::run_with_timeout(command, None, HELPER_TIMEOUT);
}

/// `check`'s first answer within `timeout`, asked every [`POLL`].
fn wait_for<T>(timeout: Duration, mut check: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(answer) = check() {
            return Some(answer);
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        thread::sleep(POLL.min(deadline - now));
    }
}

fn create_dir_exist_ok(builder: &fs::DirBuilder, dir: &Path) -> io::Result<()> {
    match builder.create(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
        other => other,
    }
}

/// Make the account's folder, owner-only, and the desktop root above it.
///
/// The root is made without its parents: a data directory that is gone was
/// purged while this start waited for the lock, and the account went with it.
fn make_folder(folder: &Path) -> Result<()> {
    let make = || -> io::Result<()> {
        if let Some(root) = folder.parent() {
            create_dir_exist_ok(&fs::DirBuilder::new(), root)?;
        }
        let mut private = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            private.mode(0o700);
        }
        create_dir_exist_ok(&private, folder)
    };
    make().map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            failure("cswap's data was removed while this waited (`cswap purge`?). Nothing was started.")
        } else {
            failure(format!("Could not make {}: {e}. Nothing was started.", folder.display()))
        }
    })
}

#[derive(Debug, PartialEq)]
enum Opened {
    /// A running copy was brought forward; nothing was started.
    AlreadyOpen,
    /// The folder held nothing before this start, so nobody has signed in
    /// there.
    FirstUse,
    /// The app started and still left the folder empty: that build did not
    /// take the switch.
    FolderUnused,
    /// The app was started on a folder a window had used before.
    Reopened,
}

/// Open the desktop window that runs on `folder`, or bring it forward when
/// it is already open.
///
/// Refuses when it cannot be told whether a copy runs on the folder:
/// starting a second copy on a folder that already has one is the thing this
/// function exists to prevent.
fn open_window(folder: &Path) -> Result<Opened> {
    let _lock = launch_lock()?;
    let running = main_pids(folder).ok_or_else(|| {
        failure(format!(
            "{CANNOT_TELL}, so cswap cannot tell whether this window is already open. Nothing was started."
        ))
    })?;
    if let Some(pid) = running.first() {
        focus(*pid);
        return Ok(Opened::AlreadyOpen);
    }
    make_folder(folder)?;
    let first_use = !has_profile(folder);
    start(folder)?;
    // A list that cannot be read counts as "not yet".
    let shown = wait_for(budget(START_TIMEOUT), || main_pids(folder).filter(|pids| !pids.is_empty()));
    if shown.is_none() {
        return Err(failure(format!(
            "Claude Desktop was started but did not show up within {} seconds. Check whether a window opened \
             before running this again.",
            START_TIMEOUT.as_secs()
        )));
    }
    if !first_use {
        return Ok(Opened::Reopened);
    }
    match wait_for(budget(FIRST_FILES_TIMEOUT), || has_profile(folder).then_some(())) {
        Some(()) => Ok(Opened::FirstUse),
        None => Ok(Opened::FolderUnused),
    }
}

// -- who signed in last ---------------------------------------------------------------

/// The uuid of the account the window on `folder` last had signed in, or
/// `None` when the app recorded none. The app does not clear it on sign-out,
/// so it says who was there last, not that anyone is signed in.
fn last_account_uuid(folder: &Path) -> Option<String> {
    let bytes = fs::read(folder.join("config.json")).ok()?;
    let config: Value = serde_json::from_slice(&bytes).ok()?;
    let uuid = config.as_object()?.get("lastKnownAccountUuid")?.as_str()?.trim();
    (!uuid.is_empty()).then(|| uuid.to_string())
}

/// Who the app's own record says was signed in last, when that is not the
/// window's own account.
#[derive(Debug, PartialEq)]
enum LastAccount {
    /// Another managed account, by slot.
    Slot(String),
    /// An account that is no slot's.
    Other,
}

/// `seen` is the uuid the app recorded in the window of account `num`.
/// `None` when it was this account, or nothing says.
fn last_account(roster: &Roster, num: &str, seen: Option<&str>) -> Option<LastAccount> {
    let seen = seen.filter(|s| !s.is_empty())?;
    let own = roster.uuid(num);
    if own.is_empty() || own == seen {
        return None;
    }
    Some(roster.numbers().into_iter().find(|n| roster.uuid(n) == seen).map_or(LastAccount::Other, LastAccount::Slot))
}

/// The sentence for a window whose last sign-in was another account.
fn other_account_note(roster: &Roster, email: &str, last: &LastAccount) -> String {
    let who = match last {
        LastAccount::Other => "an account cswap does not manage".to_string(),
        LastAccount::Slot(num) => format!("Account-{num} ({})", roster.email(num)),
    };
    format!("Last signed in as {who}, not {email}. Sign out in that window and sign in again to change it.")
}

// -- deleting a folder ----------------------------------------------------------------

/// Delete an account's desktop folder, and with it that window's sign-in and
/// its list of conversations. `Ok(false)` when there was none.
///
/// Refuses while a window runs on it, and when that cannot be told. A
/// failure to delete comes back as [`Error::Io`], for the caller to word.
fn remove_profile(folder: &Path) -> Result<bool> {
    if !folder.exists() {
        return Ok(false);
    }
    let _lock = launch_lock()?;
    ensure_closed(folder)?;
    fs::remove_dir_all(folder)?;
    Ok(true)
}

/// Word an I/O failure of [`remove_profile`]; a refusal passes through.
fn deletion_error(folder: &Path, error: Error, consequence: &str) -> Error {
    match error {
        Error::Io(e) => failure(format!("Could not delete {}: {e}{consequence}", folder.display())),
        other => other,
    }
}

/// The sentence a confirmation shows before an account is removed, when the
/// account has a Claude Desktop folder that goes with it.
pub fn removal_note(folder: &Path) -> Option<String> {
    folder.exists().then(|| {
        format!(
            "Its Claude Desktop folder ({} MB) is deleted too: that window's sign-in and its list of conversations.",
            megabytes(folder_size(folder))
        )
    })
}

/// Delete the desktop folder of account `num`, which `cswap remove` does
/// before it deletes anything else of the account.
pub fn remove_with_account(folder: &Path, num: &str) -> Result<()> {
    remove_profile(folder)
        .map(|_| ())
        .map_err(|e| deletion_error(folder, e, &format!(". Account-{num} was not removed.")))
}

/// `cswap desktop N --delete`.
fn delete_folder(folder: &Path, label: &str) -> Result<()> {
    if !folder.exists() {
        crate::out!("{}", dimmed(&format!("{label} has no Claude Desktop folder")));
        return Ok(());
    }
    ensure_closed(folder)?;
    let answer = style::prompt(&format!(
        "Delete the Claude Desktop folder of {label} ({} MB)? Its window's sign-in and its list of conversations go \
         with it. [y/N] ",
        megabytes(folder_size(folder))
    ))
    .unwrap_or_default();
    if !answer.eq_ignore_ascii_case("y") {
        crate::out!("{}", dimmed("Cancelled"));
        return Ok(());
    }
    remove_profile(folder).map_err(|e| deletion_error(folder, e, ""))?;
    crate::out!("{} {}", accent("Deleted"), folder.display());
    Ok(())
}

// -- the command ----------------------------------------------------------------------

/// `cswap desktop` with no account: one row per account, in slot order, and
/// the folders under the desktop root that are no account's.
fn print_windows(app: &App) -> Result<()> {
    struct Row {
        number: String,
        email: String,
        used: bool,
        /// `None` when the process list cannot be read.
        open: Option<bool>,
        size: u64,
        last_account: Option<LastAccount>,
    }

    let roster = app.roster_migrated()?.unwrap_or_else(Roster::empty);
    let root = desktop_root(&app.paths);
    let open_now = open_folders(&root)?;
    let mut owned = BTreeSet::new();
    let mut rows = Vec::new();
    for number in roster.sequence().iter().map(i64::to_string) {
        let email = roster.email(&number);
        let name = profile_name(&email, &roster.org_uuid(&number));
        let folder = root.join(&name);
        let used = has_profile(&folder);
        rows.push(Row {
            open: open_now.as_ref().map(|open| open.contains(&name)),
            size: if used { folder_size(&folder) } else { 0 },
            last_account: used.then(|| last_account(&roster, &number, last_account_uuid(&folder).as_deref())).flatten(),
            number,
            email,
            used,
        });
        owned.insert(name);
    }
    if rows.is_empty() {
        crate::out!("{}", dimmed("No accounts are managed yet."));
        return Ok(());
    }
    crate::out!("{}", bold("Claude Desktop windows:"));
    let width = rows.iter().map(|row| row.email.chars().count()).max().unwrap_or(0);
    for row in &rows {
        let state = if row.used {
            let word = match row.open {
                None => "unknown",
                Some(true) => "open",
                Some(false) => "closed",
            };
            format!("{word:<8}{:>6} MB", megabytes(row.size))
        } else {
            muted("never opened")
        };
        crate::out!("  {}: {:<width$}  {state}", row.number, row.email);
        if let Some(last) = &row.last_account {
            crate::out!("     {}", muted(&other_account_note(&roster, &row.email, last)));
        }
    }
    if rows.iter().any(|row| row.used && row.open.is_none()) {
        style::warning(&format!("{CANNOT_TELL}, so open windows are not marked."));
    }
    let strays: Vec<String> =
        list_folders(&root).unwrap_or_default().into_iter().filter(|name| !owned.contains(name)).collect();
    if !strays.is_empty() {
        crate::out!(
            "{}",
            muted(&format!("Folders in {} that are no account's: {}", root.display(), strays.join(", ")))
        );
    }
    crate::out!("{}", muted("Open one with: cswap desktop <NUM|EMAIL>"));
    Ok(())
}

fn run(account: Option<&str>, delete: bool, debug: bool) -> Result<i32> {
    if !supported() {
        return Err(failure(UNSUPPORTED));
    }
    let app = App::new(debug)?;
    app.refuse_root()?;
    let Some(identifier) = account else {
        print_windows(&app)?;
        return Ok(0);
    };
    // The slot and its record come from one read of the roster: read
    // separately, a swap in another process between the two would pair one
    // account's slot number with another's email and organisation.
    let roster = app.roster_migrated()?.unwrap_or_else(Roster::empty);
    let num = roster.resolve_existing(identifier)?;
    let email = roster.email(&num);
    let folder = profile_dir(&app.paths, &email, &roster.org_uuid(&num));
    let label = format!("Account-{num} ({email})");
    if delete {
        delete_folder(&folder, &label)?;
        return Ok(0);
    }
    match open_window(&folder)? {
        Opened::AlreadyOpen => crate::out!("The Claude Desktop window of {label} is already open."),
        Opened::FolderUnused => {
            style::warning(&format!(
                "Claude Desktop started, but it left {} empty: this version of the app did not use the folder \
                 cswap gave it, so the window is not a separate one. `cswap desktop` does not work with it.",
                folder.display()
            ));
            return Ok(1);
        }
        Opened::FirstUse => {
            crate::out!("{} a Claude Desktop window for {label}.", accent("Opened"));
            crate::out!("Sign in there as {email}. cswap does not check which account a window is signed in to.");
            crate::out!(
                "{}",
                muted(
                    "If the browser offers to open the app after the sign-in link, cancel and choose \"Log in \
                     with code\": the code signs in the window you typed your email in."
                )
            );
        }
        Opened::Reopened => {
            crate::out!("{} the Claude Desktop window of {label}.", accent("Opened"));
            if let Some(last) = last_account(&roster, &num, last_account_uuid(&folder).as_deref()) {
                style::warning(&other_account_note(&roster, &email, &last));
            }
        }
    }
    Ok(0)
}

fn usage_exit(message: &str) -> i32 {
    eprintln!("{USAGE}");
    eprintln!("cswap desktop: error: {message}");
    2
}

/// `cswap desktop [-h] [--delete] [--debug] [NUM|EMAIL]`: returns the exit
/// code.
pub fn main(argv: &[String]) -> i32 {
    let mut account = None;
    let (mut delete, mut debug) = (false, false);
    let mut unrecognized = Vec::new();
    for token in argv {
        match token.as_str() {
            "-h" | "--help" => {
                crate::out!("{USAGE}\n\n{HELP}");
                return 0;
            }
            "--delete" => delete = true,
            "--debug" => debug = true,
            flag if flag.starts_with('-') && flag != "-" => unrecognized.push(flag),
            positional if account.is_none() => account = Some(positional),
            extra => unrecognized.push(extra),
        }
    }
    if !unrecognized.is_empty() {
        return usage_exit(&format!("unrecognized arguments: {}", unrecognized.join(" ")));
    }
    if delete && account.is_none() {
        return usage_exit("--delete needs an account");
    }
    match run(account, delete, debug) {
        Ok(code) => code,
        Err(e) => {
            style::error(&e.message());
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const APP: &str = "/Applications/Claude.app/Contents/MacOS/Claude";
    const HELPER: &str =
        "/Applications/Claude.app/Contents/Frameworks/Claude Helper (Renderer).app/Contents/MacOS/Claude \
                          Helper (Renderer)";

    #[test]
    fn folder_names_are_pinned() {
        // Another name would leave a signed-in folder behind. Both computed
        // with Python's hashlib.
        assert_eq!(profile_name("user@example.com", ""), "user_example.com-fd911bd8");
        assert_eq!(profile_name("dev+work@x.co", "11111111-2222-3333-4444-555555555555"), "dev_work_x.co-33d8faaa");
        let paths = DataPaths::new(PathBuf::from("/data"));
        assert_eq!(profile_dir(&paths, "user@example.com", ""), Path::new("/data/desktop/user_example.com-fd911bd8"));
    }

    #[test]
    fn the_hash_keeps_apart_what_the_readable_part_cannot() {
        let readable = |name: &str| name.rsplit_once('-').unwrap().0.to_string();
        // Both are valid addresses and both read `dev_work_example.com`.
        let plus = profile_name("dev+work@example.com", "org-1");
        let underscore = profile_name("dev_work@example.com", "org-1");
        assert_ne!(plus, underscore);
        assert_eq!(readable(&plus), readable(&underscore));
        // Spellings that differ only in case must not meet on a file system
        // that ignores case.
        assert_ne!(
            profile_name("User@Example.com", "").to_lowercase(),
            profile_name("user@example.com", "").to_lowercase()
        );
        // One email in two organisations.
        assert_ne!(profile_name("u@x.co", "aaaaaaaa-1"), profile_name("u@x.co", "bbbbbbbb-1"));
        let odd = profile_name("we ird/na\\me@x.co", "../../etc");
        assert!(!odd.contains([' ', '/', '\\']), "{odd}");
    }

    #[test]
    fn ps_output_is_split_into_pid_and_command() {
        let text = format!("    1 /sbin/launchd\n 4242 {APP} --x=1\n\nPID COMMAND\n  77\n+5 /bin/sh\n");
        assert_eq!(
            parse_process_list(&text),
            vec![(1, "/sbin/launchd".to_string()), (4242, format!("{APP} --x=1")), (77, String::new())]
        );
    }

    #[test]
    fn main_process_is_found_and_helpers_are_not() {
        let folder = Path::new("/data/desktop/a_b.co-1a2b3c4d");
        let switch = switch_text(folder);
        let rows = vec![
            (1, APP.to_string()),
            // The switch at the end of the line.
            (2, format!("{APP} {switch}")),
            (3, format!("{HELPER} --type=renderer {switch}")),
            // The switch followed by a space.
            (4, format!("{APP} {switch} --some-flag")),
            // A folder that only starts the same is another window.
            (5, format!("{APP} {switch}5")),
            (6, format!("{APP} {switch}/sub")),
            // The `open` that carries the switch for a moment is not the app.
            (7, format!("/usr/bin/open -n -b {BUNDLE_ID} --args {switch}")),
            (8, format!("{APP} --user-data-dir=/data/desktop/other_b.co-00000000")),
        ];
        assert_eq!(main_pids_in(&rows, folder), vec![2, 4]);
        assert_eq!(main_pids_in(&rows, Path::new("/data/desktop/a_b.co-1a2b3c4d5")), vec![5]);
        assert!(main_pids_in(&rows, Path::new("/data/desktop/a_b.co")).is_empty());
        assert!(main_pids_in(&[], folder).is_empty());
    }

    #[test]
    fn sizes_are_whole_megabytes() {
        assert_eq!(megabytes(0), "0");
        assert_eq!(megabytes(388_400_000), "388");
        assert_eq!(megabytes(412_600_000), "413");
        // Ties go to the even number, as Python's `:.0f` does.
        assert_eq!(megabytes(500_000), "0");
        assert_eq!(megabytes(1_500_000), "2");
        assert_eq!(megabytes(2_500_000), "2");
        assert_eq!(format!("{:<8}{:>6} MB", "closed", megabytes(388_000_000)), "closed     388 MB");
        assert_eq!(format!("{:<8}{:>6} MB", "unknown", megabytes(12_345_678_901)), "unknown  12346 MB");
    }

    #[test]
    fn size_adds_up_the_files_and_follows_no_link() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), [b'x'; 10]).unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/b"), [b'y'; 5]).unwrap();
        assert_eq!(folder_size(dir.path()), 15);
        assert_eq!(folder_size(&dir.path().join("missing")), 0);
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            fs::write(outside.path().join("big"), [b'z'; 1000]).unwrap();
            std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
            let link_size = fs::symlink_metadata(dir.path().join("link")).unwrap().len();
            assert_eq!(folder_size(dir.path()), 15 + link_size);
        }
    }

    #[test]
    fn a_folder_is_used_once_it_holds_something() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!has_profile(&dir.path().join("missing")));
        assert!(!has_profile(dir.path()));
        fs::write(dir.path().join("x"), "").unwrap();
        assert!(has_profile(dir.path()));
    }

    #[test]
    fn folders_are_listed_sorted_and_files_are_not_folders() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("desktop");
        assert!(list_folders(&root).unwrap().is_empty());
        fs::create_dir(&root).unwrap();
        fs::write(root.join(".DS_Store"), "").unwrap();
        assert!(list_folders(&root).unwrap().is_empty());
        // No folder means no window, without a look at what runs.
        assert_eq!(open_folders(&root).unwrap(), Some(BTreeSet::new()));
        fs::create_dir(root.join("b_x.co-00000000")).unwrap();
        fs::create_dir(root.join("a_x.co-00000000")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("a_x.co-00000000"), root.join("link")).unwrap();
            std::os::unix::fs::symlink(root.join("gone"), root.join("dangling")).unwrap();
            assert_eq!(list_folders(&root).unwrap(), ["a_x.co-00000000", "b_x.co-00000000", "link"]);
        }
        // A file where the root should be is no folders, not an error.
        assert!(list_folders(&root.join(".DS_Store")).unwrap().is_empty());
    }

    #[test]
    fn last_sign_in_reads_only_its_own_key() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(last_account_uuid(dir.path()), None);
        let config = dir.path().join("config.json");
        fs::write(&config, json!({"lastKnownAccountUuid": " uuid-2 ", "oauth:tokenCache": "never-read"}).to_string())
            .unwrap();
        assert_eq!(last_account_uuid(dir.path()).as_deref(), Some("uuid-2"));
        for text in ["", "not json", "[]", "{}", r#"{"lastKnownAccountUuid": 5}"#, r#"{"lastKnownAccountUuid": "  "}"#]
        {
            fs::write(&config, text).unwrap();
            assert_eq!(last_account_uuid(dir.path()), None, "{text}");
        }
    }

    #[test]
    fn last_account_names_another_slot_or_an_unmanaged_account() {
        let mut roster = Roster::empty();
        roster.accounts_mut().insert("1".into(), json!({"email": "a@x.co", "uuid": "uuid-1"}));
        roster.accounts_mut().insert("2".into(), json!({"email": "b@x.co", "uuid": " uuid-2 "}));
        roster.accounts_mut().insert("3".into(), json!({"email": "token@x.co", "uuid": ""}));
        // Nothing recorded, or the window's own account.
        assert_eq!(last_account(&roster, "1", None), None);
        assert_eq!(last_account(&roster, "1", Some("")), None);
        assert_eq!(last_account(&roster, "1", Some("uuid-1")), None);
        assert_eq!(last_account(&roster, "2", Some("uuid-2")), None);
        // An account with no stored uuid cannot be told from anyone.
        assert_eq!(last_account(&roster, "3", Some("uuid-1")), None);
        assert_eq!(last_account(&roster, "9", Some("uuid-1")), None);
        assert_eq!(last_account(&roster, "1", Some("uuid-2")), Some(LastAccount::Slot("2".into())));
        assert_eq!(last_account(&roster, "2", Some("uuid-1")), Some(LastAccount::Slot("1".into())));
        assert_eq!(last_account(&roster, "1", Some("uuid-9")), Some(LastAccount::Other));
        assert_eq!(
            other_account_note(&roster, "a@x.co", &LastAccount::Slot("2".into())),
            "Last signed in as Account-2 (b@x.co), not a@x.co. Sign out in that window and sign in again to change it."
        );
        assert_eq!(
            other_account_note(&roster, "a@x.co", &LastAccount::Other),
            "Last signed in as an account cswap does not manage, not a@x.co. Sign out in that window and sign in \
             again to change it."
        );
    }

    #[test]
    fn a_folder_is_not_made_in_a_data_directory_that_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let purged = dir.path().join("purged");
        let folder = purged.join("desktop").join("user_example.com-fd911bd8");
        let error = make_folder(&folder).unwrap_err();
        assert!(error.message().starts_with("cswap's data was removed while this waited"), "{error}");
        assert!(!purged.exists());

        fs::create_dir(&purged).unwrap();
        make_folder(&folder).unwrap();
        make_folder(&folder).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&folder).unwrap().permissions().mode() & 0o077, 0);
        }
    }

    #[test]
    fn waiting_stops_at_the_first_answer_or_the_deadline() {
        let mut asked = 0;
        let answer = wait_for(Duration::from_secs(5), || {
            asked += 1;
            (asked == 1).then_some("there")
        });
        assert_eq!((answer, asked), (Some("there"), 1));
        let mut asked = 0;
        let answer: Option<()> = wait_for(Duration::ZERO, || {
            asked += 1;
            None
        });
        assert_eq!((answer, asked), (None, 1));
    }

    #[test]
    fn a_failed_deletion_is_worded_and_a_refusal_is_not() {
        let folder = Path::new("/data/desktop/a_b.co-1a2b3c4d");
        let io = Error::Io(io::Error::other("disk on fire"));
        assert_eq!(
            deletion_error(folder, io, ". Account-3 was not removed.").message(),
            "Could not delete /data/desktop/a_b.co-1a2b3c4d: disk on fire. Account-3 was not removed."
        );
        let refusal = deletion_error(folder, failure("Quit that window"), ". Account-3 was not removed.");
        assert_eq!(refusal.message(), "Quit that window");
    }
}
