//! End-to-end tests of `cswap desktop` and of what `remove` and `purge` do
//! with its folders.
//!
//! Nothing here starts an app or reads the real process list. The process
//! list is a file, and `open` is a shell script that plays the app by adding
//! itself to that file (see the test seams in `src/desktop.rs`).

// The seams exist in debug builds only: a release binary would run the real
// `ps` and `open`.
#![cfg(debug_assertions)]

mod common;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::*;
use serde_json::json;

const APP: &str = "/Applications/Claude.app/Contents/MacOS/Claude";
const HELPER: &str = "/Applications/Claude.app/Contents/Frameworks/Claude Helper (Renderer).app/Contents/MacOS/Claude \
                      Helper (Renderer)";
// The folder names of the two accounts `two_accounts` adds, computed with
// Python's hashlib: `<slug>-<sha256("{email}\n{org uuid}")[:8]>`.
const ALICE: &str = "alice_example.com-4e15b441";
const BOB: &str = "bob_example.com-13119f23";
const ALICE_LABEL: &str = "Account-1 (alice@example.com)";

/// How the stand-in for `open` behaves.
#[derive(Clone, Copy)]
struct FakeApp {
    /// Its main process and a helper join the process list.
    appears: bool,
    /// It writes a file into the folder it was given.
    writes_files: bool,
    /// `open` itself fails, the way it does when the app is not installed.
    installed: bool,
}

const WORKING_APP: FakeApp = FakeApp { appears: true, writes_files: true, installed: true };

/// Two managed accounts on macOS, a process list file and a stand-in app.
struct Desk {
    sb: Sandbox,
}

impl Desk {
    fn new() -> Desk {
        let desk = Desk { sb: two_accounts("macos").sb };
        desk.set_processes(&[format!("  100 {APP}")]);
        desk.install(WORKING_APP);
        desk
    }

    fn ps_file(&self) -> PathBuf {
        self.sb.path().join("ps.txt")
    }

    fn open_script(&self) -> PathBuf {
        self.sb.path().join("open.sh")
    }

    /// One line per run of the stand-in: the arguments it was given.
    fn starts(&self) -> Vec<String> {
        std::fs::read_to_string(self.sb.path().join("open-args"))
            .map(|text| text.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }

    /// The environment the stand-in last ran with.
    fn start_env(&self) -> Vec<String> {
        std::fs::read_to_string(self.sb.path().join("open-env")).unwrap().lines().map(str::to_string).collect()
    }

    fn root(&self) -> PathBuf {
        self.sb.data().join("desktop")
    }

    fn folder(&self, name: &str) -> PathBuf {
        self.root().join(name)
    }

    fn lock_file(&self) -> PathBuf {
        self.sb.home().join(".claude/.cswap-desktop.lock")
    }

    fn set_processes(&self, lines: &[String]) {
        std::fs::write(self.ps_file(), lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
    }

    /// Put a running copy of the app on a folder, the way `ps` shows one.
    fn window_runs_on(&self, name: &str, pid: u32) {
        let switch = format!("--user-data-dir={}", self.folder(name).display());
        let mut file = std::fs::OpenOptions::new().append(true).open(self.ps_file()).unwrap();
        writeln!(file, "{pid:>5} {APP} {switch}").unwrap();
        writeln!(file, "{:>5} {HELPER} --type=renderer {switch}", pid + 1).unwrap();
    }

    /// Quit every window.
    fn quit_all(&self) {
        self.set_processes(&[format!("  100 {APP}")]);
    }

    fn process_list_unreadable(&self) {
        std::fs::remove_file(self.ps_file()).unwrap();
    }

    /// Make a folder look used: `bytes` of data in it.
    fn used(&self, name: &str, bytes: usize) -> PathBuf {
        let folder = self.folder(name);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("Cookies"), vec![b'x'; bytes]).unwrap();
        folder
    }

    fn install(&self, app: FakeApp) {
        let dir = self.sb.path().display();
        let mut script = format!("printf '%s\\n' \"$*\" >> '{dir}/open-args'\nenv > '{dir}/open-env'\n");
        if !app.installed {
            script.push_str("echo 'LSOpenURLsWithRole() failed' >&2\n");
            script.push_str("echo 'Unable to find application named Claude' >&2\nexit 1\n");
        }
        script.push_str("for switch; do :; done\nfolder=\"${switch#--user-data-dir=}\"\n");
        if app.appears {
            script.push_str(&format!(
                "printf '%s\\n' \" 4242 {APP} $switch\" \" 4243 {HELPER} --type=renderer $switch\" >> '{dir}/ps.txt'\n"
            ));
        }
        if app.writes_files {
            script.push_str(": > \"$folder/Preferences\"\n");
        }
        std::fs::write(self.open_script(), script).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = self.sb.command();
        cmd.args(args)
            .env("CSWAP_TEST_PS_FILE", self.ps_file())
            .env("CSWAP_TEST_OPEN_SCRIPT", self.open_script())
            .env("CSWAP_TEST_DESKTOP_WAIT_MS", "150");
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Run with `input` typed at the question.
    fn answer(&self, args: &[&str], input: &str) -> Output {
        let mut child =
            self.command(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        // A command that fails before its question may be gone already.
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        child.wait_with_output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "cswap {args:?} failed\nstdout: {}\nstderr: {}", stdout(&out), stderr(&out));
        assert_eq!(stderr(&out), "", "cswap {args:?}");
        stdout(&out)
    }

    /// Run, require exit code 1 and nothing on stdout; returns stderr.
    fn refused(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert_eq!(out.status.code(), Some(1), "cswap {args:?}\nstdout: {}\nstderr: {}", stdout(&out), stderr(&out));
        assert_eq!(stdout(&out), "", "cswap {args:?}");
        stderr(&out)
    }

    /// Hold the launch lock the way another cswap would.
    fn hold_launch_lock(&self) -> std::fs::File {
        let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(self.lock_file()).unwrap();
        file.lock().unwrap();
        file
    }
}

fn start_arguments(folder: &Path) -> String {
    format!("-n -b com.anthropic.claudefordesktop --args --user-data-dir={}", folder.display())
}

// -- the command line -----------------------------------------------------------------

#[test]
fn only_macos_has_the_command() {
    let Fleet { sb, .. } = two_accounts("linux");
    for args in [&["desktop"][..], &["desktop", "1"], &["desktop", "1", "--delete"]] {
        let out = sb.run(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert_eq!(stderr(&out), "Error: cswap desktop works on macOS only in this port for now.\n");
        assert_eq!(stdout(&out), "");
    }
    assert!(!sb.data().join("desktop").exists());
    assert!(!sb.home().join(".claude/.cswap-desktop.lock").exists());
}

#[test]
fn usage_errors_and_help() {
    let sb = Sandbox::new("macos");
    for (args, message) in [
        (&["desktop", "--delete"][..], "--delete needs an account"),
        (&["desktop", "1", "2"], "unrecognized arguments: 2"),
        (&["desktop", "1", "--yes"], "unrecognized arguments: --yes"),
    ] {
        let out = sb.run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert_eq!(
            stderr(&out),
            format!("usage: cswap desktop [-h] [--delete] [--debug] [NUM|EMAIL]\ncswap desktop: error: {message}\n")
        );
        assert_eq!(stdout(&out), "");
    }
    // A usage error is one on every platform.
    assert_eq!(Sandbox::new("linux").run(&["desktop", "--delete"]).status.code(), Some(2));

    let help = sb.ok(&["desktop", "--help"]);
    assert!(help.starts_with("usage: cswap desktop [-h] [--delete] [--debug] [NUM|EMAIL]\n\n[EXPERIMENTAL, macOS] "));
    assert!(help.contains("  cswap desktop 2 --delete        # delete account 2's desktop folder"));
    assert_eq!(sb.ok(&["desktop", "1", "-h"]), help);
    let main_help = sb.ok(&["help"]);
    assert!(main_help.contains("  cswap desktop <num|email>        Claude Desktop window for an account (macOS)\n"));
    assert!(main_help.contains("  cswap desktop                    list the Claude Desktop windows\n"));
}

#[test]
fn nothing_managed_yet() {
    let sb = Sandbox::new("macos");
    assert_eq!(sb.ok(&["desktop"]), "No accounts are managed yet.\n");
    let out = sb.run(&["desktop", "nobody@example.com"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stderr(&out), "Error: No account found with identifier: nobody@example.com\n");
    assert_eq!(stderr(&sb.run(&["desktop", "1", "--delete"])), "Error: Account-1 does not exist\n");
    // Asking must not create the data directory or the lock file.
    assert!(!sb.data().exists());
    assert!(!sb.home().join(".claude/.cswap-desktop.lock").exists());
}

// -- the listing ----------------------------------------------------------------------

#[test]
fn listing_before_any_window_was_opened() {
    let desk = Desk::new();
    // No folder means no window: the process list is not needed.
    desk.process_list_unreadable();
    assert_eq!(
        desk.ok(&["desktop"]),
        "Claude Desktop windows:\n\
         \x20 1: alice@example.com  never opened\n\
         \x20 2: bob@example.com    never opened\n\
         Open one with: cswap desktop <NUM|EMAIL>\n"
    );
    assert!(!desk.root().exists());
}

#[test]
fn listing_shows_open_windows_sizes_strays_and_another_accounts_sign_in() {
    let desk = Desk::new();
    let alice = desk.used(ALICE, 1_500_000);
    // The app's own record says account 2 signed in last in account 1's
    // window. Its sign-in, in the same file, is never read.
    std::fs::write(
        alice.join("config.json"),
        json!({"lastKnownAccountUuid": "uuid-b", "oauth:tokenCache": "never-read"}).to_string(),
    )
    .unwrap();
    desk.used(BOB, 400_000);
    desk.window_runs_on(BOB, 555);
    std::fs::create_dir(desk.folder("zeta_old.example-00000000")).unwrap();
    std::fs::create_dir(desk.folder("carol_example.com-deadbeef")).unwrap();
    std::fs::write(desk.folder(".DS_Store"), "").unwrap();
    let rest = format!(
        "Folders in {} that are no account's: carol_example.com-deadbeef, zeta_old.example-00000000\n\
         Open one with: cswap desktop <NUM|EMAIL>\n",
        desk.root().display()
    );
    let note = "     Last signed in as Account-2 (bob@example.com), not alice@example.com. Sign out in that window \
                and sign in again to change it.\n";
    assert_eq!(
        desk.ok(&["desktop"]),
        format!(
            "Claude Desktop windows:\n\
             \x20 1: alice@example.com  closed       2 MB\n\
             {note}\
             \x20 2: bob@example.com    open         0 MB\n\
             {rest}"
        )
    );

    desk.process_list_unreadable();
    assert_eq!(
        desk.ok(&["desktop"]),
        format!(
            "Claude Desktop windows:\n\
             \x20 1: alice@example.com  unknown      2 MB\n\
             {note}\
             \x20 2: bob@example.com    unknown      0 MB\n\
             Could not read the process list, so open windows are not marked.\n\
             {rest}"
        )
    );
}

// -- opening --------------------------------------------------------------------------

#[test]
fn first_use_starts_the_app_and_says_how_to_sign_in() {
    let desk = Desk::new();
    let folder = desk.folder(ALICE);
    let elsewhere = desk.sb.path().join("elsewhere");
    let out = desk
        .command(&["desktop", "1"])
        // A terminal's variables must not reach the app, and the lock does
        // not follow the profile the terminal points at.
        .env("CLAUDE_CONFIG_DIR", &elsewhere)
        .env("CLAUDE_CODE_OAUTH_TOKEN", "not-for-the-app")
        .env("LANG", "en_US.UTF-8")
        .output()
        .unwrap();
    assert_eq!(stderr(&out), "");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        stdout(&out),
        format!(
            "Opened a Claude Desktop window for {ALICE_LABEL}.\n\
             Sign in there as alice@example.com. cswap does not check which account a window is signed in to.\n\
             If the browser offers to open the app after the sign-in link, cancel and choose \"Log in with code\": \
             the code signs in the window you typed your email in.\n"
        )
    );
    assert_eq!(desk.starts(), [start_arguments(&folder)]);

    let env = desk.start_env();
    let value = |key: &str| env.iter().find_map(|line| line.strip_prefix(&format!("{key}=")).map(str::to_string));
    assert_eq!(value("PATH").as_deref(), Some("/usr/bin:/bin:/usr/sbin:/sbin"));
    assert_eq!(value("HOME"), Some(desk.sb.home().display().to_string()));
    assert_eq!(value("USER").as_deref(), Some(USER));
    assert_eq!(value("LANG").as_deref(), Some("en_US.UTF-8"));
    for line in &env {
        let key = line.split('=').next().unwrap();
        // The last four are the shell's own, not handed down.
        assert!(
            ["HOME", "USER", "LOGNAME", "SHELL", "TMPDIR", "LANG", "PATH", "PWD", "SHLVL", "_", "OLDPWD"]
                .contains(&key),
            "{line} reached the app"
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&folder).unwrap().permissions().mode() & 0o777, 0o700);
    }
    assert!(desk.lock_file().exists());
    assert!(!elsewhere.exists());

    // Asked again, by email this time: the window is there, nothing starts.
    assert_eq!(
        desk.ok(&["desktop", "alice@example.com"]),
        format!("The Claude Desktop window of {ALICE_LABEL} is already open.\n")
    );
    assert_eq!(desk.starts().len(), 1);
    // The other account's window is its own.
    assert!(desk.ok(&["desktop", "2"]).starts_with("Opened a Claude Desktop window for Account-2 (bob@example.com)."));
    assert_eq!(desk.starts()[1], start_arguments(&desk.folder(BOB)));
}

#[test]
fn a_window_that_is_open_is_not_started_again() {
    let desk = Desk::new();
    let folder = desk.used(ALICE, 10);
    desk.window_runs_on(ALICE, 555);
    assert_eq!(desk.ok(&["desktop", "1"]), format!("The Claude Desktop window of {ALICE_LABEL} is already open.\n"));
    assert!(desk.starts().is_empty());

    // A window on a folder whose name only starts the same is another one.
    desk.set_processes(&[format!("  555 {APP} --user-data-dir={}5", folder.display())]);
    assert_eq!(desk.ok(&["desktop", "1"]), format!("Opened the Claude Desktop window of {ALICE_LABEL}.\n"));
    assert_eq!(desk.starts(), [start_arguments(&folder)]);
}

#[test]
fn reopening_says_when_another_account_signed_in_last() {
    let desk = Desk::new();
    let folder = desk.used(ALICE, 10);
    let record = |uuid: &str| {
        std::fs::write(folder.join("config.json"), json!({"lastKnownAccountUuid": uuid}).to_string()).unwrap();
        desk.quit_all();
    };
    let opened = format!("Opened the Claude Desktop window of {ALICE_LABEL}.\n");
    let change = "Sign out in that window and sign in again to change it.\n";

    record("uuid-a");
    assert_eq!(desk.ok(&["desktop", "1"]), opened);
    record("uuid-b");
    assert_eq!(
        desk.ok(&["desktop", "1"]),
        format!("{opened}Last signed in as Account-2 (bob@example.com), not alice@example.com. {change}")
    );
    record("uuid-of-nobody-here");
    assert_eq!(
        desk.ok(&["desktop", "1"]),
        format!("{opened}Last signed in as an account cswap does not manage, not alice@example.com. {change}")
    );
    assert_eq!(desk.starts().len(), 3);
}

#[test]
fn an_app_that_never_shows_up_is_an_error() {
    let desk = Desk::new();
    desk.install(FakeApp { appears: false, ..WORKING_APP });
    let began = Instant::now();
    assert_eq!(
        desk.refused(&["desktop", "1"]),
        "Error: Claude Desktop was started but did not show up within 20 seconds. Check whether a window opened \
         before running this again.\n"
    );
    // The wait is the seam's, not the 20 seconds the message names.
    assert!(began.elapsed() < Duration::from_secs(5));
    assert_eq!(desk.starts().len(), 1);
}

#[test]
fn an_app_that_leaves_its_folder_empty_is_reported() {
    let desk = Desk::new();
    desk.install(FakeApp { writes_files: false, ..WORKING_APP });
    let out = desk.run(&["desktop", "1"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stderr(&out), "");
    assert_eq!(
        stdout(&out),
        format!(
            "Claude Desktop started, but it left {} empty: this version of the app did not use the folder cswap \
             gave it, so the window is not a separate one. `cswap desktop` does not work with it.\n",
            desk.folder(ALICE).display()
        )
    );
}

#[test]
fn nothing_is_started_when_the_process_list_cannot_be_read() {
    let desk = Desk::new();
    desk.process_list_unreadable();
    assert_eq!(
        desk.refused(&["desktop", "1"]),
        "Error: Could not read the process list, so cswap cannot tell whether this window is already open. Nothing \
         was started.\n"
    );
    assert!(desk.starts().is_empty());
    assert!(!desk.root().exists());
}

#[test]
fn a_failed_start_says_where_to_get_the_app() {
    let desk = Desk::new();
    desk.install(FakeApp { installed: false, ..WORKING_APP });
    assert_eq!(
        desk.refused(&["desktop", "1"]),
        "Error: Could not start Claude Desktop. Is it installed? (https://claude.ai/download)\n\
         Unable to find application named Claude\n"
    );
}

#[test]
fn a_debug_build_without_a_stand_in_starts_nothing() {
    let desk = Desk::new();
    // The process list is given, the app is not: the start must fail
    // instead of falling back to the real `open`.
    let out = desk.command(&["desktop", "1"]).env_remove("CSWAP_TEST_OPEN_SCRIPT").output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).starts_with("Error: Could not start Claude Desktop: a debug build starts only"));
    // Neither given: the process list reads as unreadable.
    let out = desk.sb.run(&["desktop", "1"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).starts_with("Error: Could not read the process list"));
    assert!(desk.starts().is_empty());
}

#[test]
fn a_second_cswap_gives_up_while_the_launch_lock_is_held() {
    let desk = Desk::new();
    let folder = desk.used(ALICE, 10);
    let held = desk.hold_launch_lock();
    let busy = "Error: Another cswap is opening a Claude Desktop window or deleting its folder; try again.\n";
    assert_eq!(desk.refused(&["desktop", "1"]), busy);
    assert!(desk.starts().is_empty());
    // A deletion waits for the same lock.
    let out = desk.answer(&["desktop", "1", "--delete"], "y\n");
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stderr(&out), busy);
    assert!(folder.join("Cookies").exists());

    drop(held);
    assert_eq!(desk.ok(&["desktop", "1"]), format!("Opened the Claude Desktop window of {ALICE_LABEL}.\n"));
}

// -- deleting -------------------------------------------------------------------------

#[test]
fn delete_asks_first_and_refuses_while_the_window_is_open() {
    let desk = Desk::new();
    assert_eq!(desk.ok(&["desktop", "1", "--delete"]), format!("{ALICE_LABEL} has no Claude Desktop folder\n"));

    let folder = desk.used(ALICE, 1_500_000);
    let bob = desk.used(BOB, 10);
    desk.window_runs_on(ALICE, 555);
    assert_eq!(
        desk.refused(&["desktop", "1", "--delete"]),
        format!(
            "Error: A Claude Desktop window is open on {}. Quit that window, then run this again.\n",
            folder.display()
        )
    );
    desk.process_list_unreadable();
    assert_eq!(
        desk.refused(&["desktop", "1", "--delete"]),
        format!(
            "Error: Could not read the process list, so cswap cannot tell whether a Claude Desktop window is using \
             {}. Nothing was deleted.\n",
            folder.display()
        )
    );
    assert!(folder.join("Cookies").exists());

    desk.quit_all();
    let question = format!(
        "Delete the Claude Desktop folder of {ALICE_LABEL} (2 MB)? Its window's sign-in and its list of \
         conversations go with it. [y/N] "
    );
    // Without a terminal the question cannot be answered: nothing happens.
    assert_eq!(desk.ok(&["desktop", "1", "--delete"]), format!("{question}Cancelled\n"));
    for no in ["n\n", "\n", "yes\n"] {
        let out = desk.answer(&["desktop", "1", "--delete"], no);
        assert_eq!((out.status.code(), stdout(&out)), (Some(0), format!("{question}Cancelled\n")), "{no:?}");
    }
    assert!(folder.join("Cookies").exists());

    let out = desk.answer(&["desktop", "1", "--delete"], "Y\n");
    assert_eq!(stderr(&out), "");
    assert_eq!(stdout(&out), format!("{question}Deleted {}\n", folder.display()));
    assert!(!folder.exists());
    assert!(bob.join("Cookies").exists());
    // The account itself is untouched.
    assert_eq!(desk.sb.roster()["sequence"], json!([1, 2]));
}

#[test]
fn remove_refuses_while_the_window_is_open_and_deletes_the_folder_otherwise() {
    let desk = Desk::new();
    let folder = desk.used(ALICE, 1_500_000);
    let bob = desk.used(BOB, 10);
    desk.window_runs_on(ALICE, 555);
    for args in [&["remove", "1", "--yes"][..], &["remove", "1"]] {
        assert_eq!(
            desk.refused(args),
            format!(
                "Error: A Claude Desktop window is open on {}. Quit that window, then run this again.\n",
                folder.display()
            )
        );
    }
    desk.process_list_unreadable();
    assert!(desk.refused(&["remove", "1", "--yes"]).contains("Nothing was deleted."));
    assert_eq!(desk.sb.roster()["sequence"], json!([1, 2]));
    assert!(folder.join("Cookies").exists());

    desk.quit_all();
    // The question says what else goes; unanswered, nothing does.
    assert_eq!(
        desk.ok(&["remove", "1"]),
        "Its Claude Desktop folder (2 MB) is deleted too: that window's sign-in and its list of conversations.\n\
         Are you sure you want to permanently remove Account-1 (alice@example.com)? [y/N] Cancelled\n"
    );
    assert!(folder.join("Cookies").exists());

    // A deletion that cannot take the launch lock stops the removal before
    // anything of the account is deleted.
    let held = desk.hold_launch_lock();
    assert!(desk.refused(&["remove", "1", "--yes"]).contains("Another cswap is opening a Claude Desktop window"));
    assert_eq!(desk.sb.roster()["sequence"], json!([1, 2]));
    assert!(desk.sb.backup(1, "alice@example.com").contains("rt-a1"));
    drop(held);

    assert_eq!(desk.ok(&["remove", "1", "--yes"]), "Removed Account-1 (alice@example.com)\n");
    assert!(!folder.exists());
    assert!(bob.join("Cookies").exists());
    assert_eq!(desk.sb.roster()["sequence"], json!([2]));

    // An account without a folder is removed without a look at what runs.
    std::fs::remove_dir_all(&bob).unwrap();
    desk.process_list_unreadable();
    assert!(desk.ok(&["remove", "2", "--yes"]).ends_with("Removed Account-2 (bob@example.com)\n"));
}

#[test]
fn purge_refuses_while_a_window_is_open_and_keeps_the_launch_lock_file() {
    let desk = Desk::new();
    desk.used(ALICE, 10);
    desk.used(BOB, 10);
    desk.window_runs_on(BOB, 555);
    for args in [&["purge", "--yes"][..], &["purge"]] {
        assert_eq!(
            desk.refused(args),
            format!(
                "Error: Claude Desktop window(s) opened with `cswap desktop` are running: {BOB}. Quit them first, \
                 then run this again.\n"
            )
        );
    }
    desk.window_runs_on(ALICE, 777);
    assert!(desk.refused(&["purge", "--yes"]).contains(&format!("are running: {ALICE}, {BOB}. Quit them first")));
    desk.process_list_unreadable();
    assert_eq!(
        desk.refused(&["purge", "--yes"]),
        format!(
            "Error: Could not read the process list, so cswap cannot tell whether a Claude Desktop window is using \
             a folder in {}. Nothing was deleted.\n",
            desk.root().display()
        )
    );
    assert!(desk.folder(ALICE).join("Cookies").exists());

    desk.quit_all();
    let asked = desk.ok(&["purge"]);
    assert!(asked.contains(&format!(
        "  - Claude Desktop folders (each window's sign-in and its list of conversations): {ALICE}, {BOB}\n"
    )));
    assert!(asked.ends_with("Cancelled\n"));
    assert!(desk.sb.data().exists());

    // A window start in progress holds the purge off.
    let held = desk.hold_launch_lock();
    let out = desk.run(&["purge", "--yes"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("Another cswap is opening a Claude Desktop window"));
    assert!(desk.folder(ALICE).join("Cookies").exists());
    assert!(desk.sb.backup(1, "alice@example.com").contains("rt-a1"));
    drop(held);

    assert!(desk.ok(&["purge", "--yes"]).contains("Purge complete."));
    assert!(!desk.sb.data().exists());
    // Deleting a lock another start may hold would let a third take a
    // fresh copy of it.
    assert!(desk.lock_file().exists());
}

#[test]
fn other_platforms_delete_the_folders_without_looking_for_windows() {
    // A data directory that came from a Mac: the folders are plain data
    // here, and there is no process list to ask.
    let Fleet { sb, .. } = two_accounts("linux");
    let folder = |name: &str| sb.data().join("desktop").join(name);
    for name in [ALICE, BOB] {
        std::fs::create_dir_all(folder(name)).unwrap();
        std::fs::write(folder(name).join("Cookies"), "x").unwrap();
    }
    assert!(sb.ok(&["remove", "1", "--yes"]).contains("Removed Account-1 (alice@example.com)"));
    assert!(!folder(ALICE).exists());
    assert!(folder(BOB).exists());
    let purged = sb.ok(&["purge", "--yes"]);
    assert!(purged.contains(&format!(
        "  - Claude Desktop folders (each window's sign-in and its list of conversations): {BOB}\n"
    )));
    assert!(!sb.data().exists());
}
