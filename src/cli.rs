//! Command-line front end: argument parsing and dispatch.
//!
//! The grammar is claude-swap's: `cswap <command> [args] [options]`, where
//! options may appear anywhere, and the original flag spellings
//! (`cswap --switch`, `cswap --list`, ...) keep working.

use serde_json::{json, Value};

use crate::accounts;
use crate::app::App;
use crate::autoswitch::{Engine, Outcome};
use crate::collect::Scope;
use crate::desktop;
use crate::display;
use crate::error::{Error, Result};
use crate::jsonio;
use crate::mappings;
use crate::session::{self, RunOptions};
use crate::settings::{self, AutoSettings};
use crate::signin::{self, LoginOptions};
use crate::style::{self, dimmed};
use crate::switch;
use crate::tokens;
use crate::transfer;

const HELP: &str = "usage: cswap <command> [args] [options]

Multi-Account Switcher for Claude Code

Commands:
  cswap help                       show this help
  cswap list                       list managed accounts
  cswap status                     show current account
  cswap switch                     rotate to the next account
  cswap switch <num|email>         switch to a specific account
  cswap add                        add the account Claude Code is signed in as
  cswap login                      sign in to another account and add it; the active one stays
  cswap login <num|email>          sign in again as a stored account
  cswap add-token [TOKEN|-]        register a setup-token or API key
  cswap remove <num|email>         remove an account
  cswap disable <num|email>        hold an account out of auto-rotation
  cswap enable <num|email>         return a disabled account to rotation
  cswap threshold <num|email> <pct>  set one account's switch-away point
  cswap threshold <num|email> --unset  clear it (use the global default)
  cswap threshold                  list the global default and overrides
  cswap priority <num|email> <tier>  set priority (higher first; default 0)
  cswap priority                   list account priorities
  cswap run <num|email> [-- ...]   run as an account, this terminal only
  cswap run                        run the current dir's mapped account
  cswap rc <num|email> [name]      Remote Control as an account
  cswap pin <num|email>|--clear    Remote Control pin (requires claude-swap[pin] 1.9+)
  cswap desktop <num|email>        Claude Desktop window for an account (macOS)
  cswap desktop                    list the Claude Desktop windows
  cswap map <num|email> [path]     map a directory to an account
  cswap map                        list directory mappings
  cswap unmap [path]               remove a directory mapping
  cswap alias <num|email> <name>   set a short alias for an account
  cswap alias <num|email> --unset  remove an account's alias
  cswap alias                      list all aliases
  cswap swap <a> <b>               exchange two accounts' slot numbers
  cswap move <a> <slot>            assign an account to a slot (swaps if taken)
  cswap auto                       auto-switch when nearing rate limits
  cswap config [set KEY VALUE]     show or change settings (settings.json)
  cswap unclaimed [--purge ID]     list or drop stashed credential entries
  cswap tokens [--hours N]         tokens sent/received per prompt (this computer)
  cswap export <path>              export accounts
  cswap import <path>              import accounts
  cswap import-usage <path>        adopt usage another machine read (list --json)
  cswap tui                        account menu (also: bare cswap); g opens Auto preview
  cswap tui --auto                 start the Auto view live
  cswap watch                      dashboard with live usage refresh
  cswap tui --cached               read-only dashboard without network access
  cswap purge                      remove all cswap data

Aliases: ls=list  rm=remove

options:
  -h, --help            show this help message and exit
  --version             show the version and exit
  --debug               enable debug logging
  --auto                start live auto-switching in tui or watch
  --no-mouse            keep terminal mouse selection (the default in this build)
  --token-status        show source-labelled OAuth token diagnostics (with 'list')
  --usable-first        order accounts by when they can be used: usable now first, then those
                        at a limit by when it resets (with 'list')
  --cached              show stored readings only: no network, no token refresh, nothing
                        written (with 'list', 'status', 'watch' or 'tui')
  --json                emit machine-readable JSON to stdout (with 'list', 'status' or 'switch')
  --strategy {best,next-available}
                        with bare 'switch': pick the target by remaining 5h/7d quota
  --model NAMES         with 'switch --strategy': also count these models' weekly limits
                        (comma-separated display names, or 'all')
  --slot NUM            slot number (with 'add' or 'add-token')
  --email EMAIL         account address (with 'add-token' or 'login')
  --sso                 ask Claude Code for an SSO sign-in (with 'login')
  --browser             let Claude Code open the sign-in in your default browser (with 'login')
  --account NUM|EMAIL   limit export to one account (with 'export')
  --alias NAME          short display alias (with 'add' or 'login')
  --force               overwrite existing accounts (with 'import'); with 'switch <num|email>',
                        activate the stored credentials without backing up the current login
  --full                include full ~/.claude.json (with 'export')
  --hold SECONDS        keep this machine from fetching imported accounts (with 'import-usage')
  --yes, -y             answer yes to confirmation prompts (with 'remove', 'purge', 'add --slot')

Flags combine with subcommands:
  cswap switch --strategy best           # pick the account with most quota left
  cswap switch --strategy next-available # rotate, skipping rate-limited accounts
  cswap switch user@example.com
  cswap list --json
  cswap list --usable-first               # who can be used now, then who frees up next
  cswap add --slot 3                      # add to a specific slot
  cswap login --email me@example.com      # pre-fill the address on the sign-in page
  cswap add-token sk-ant-oat01-... --email me@example.com
  cswap run 2 -- --resume                 # forward args after '--' to claude
  cswap auto --once                       # single auto-switch tick (cron-friendly)
  cswap config set autoswitch.threshold 80

The original flag spellings (cswap --switch, cswap --list, ...) keep working.";

/// A usage error: printed with the usage line, exit code 2.
struct Usage(String);

type Parsed<T> = std::result::Result<T, Usage>;

/// Arguments with the flags pulled out, wherever they appeared.
struct Args {
    rest: Vec<String>,
    flags: Vec<(String, Option<String>)>,
}

impl Args {
    /// Split `argv` into positionals and flags. `value_flags` take a value
    /// (`--flag V` or `--flag=V`); `optional_value_flags` take one when the
    /// next token is not another flag.
    fn parse(
        argv: &[String],
        bool_flags: &[&str],
        value_flags: &[&str],
        optional_value_flags: &[&str],
    ) -> Parsed<Args> {
        let mut rest = Vec::new();
        let mut flags = Vec::new();
        let mut i = 0;
        while i < argv.len() {
            let token = &argv[i];
            i += 1;
            if token == "-" || !token.starts_with('-') {
                rest.push(token.clone());
                continue;
            }
            let (name, inline) = match token.split_once('=') {
                Some((n, v)) if n.starts_with("--") => (n.to_string(), Some(v.to_string())),
                _ => (token.clone(), None),
            };
            if bool_flags.contains(&name.as_str()) {
                flags.push((name, None));
            } else if value_flags.contains(&name.as_str()) {
                let value = match inline {
                    Some(v) => v,
                    None => {
                        let v = argv
                            .get(i)
                            .cloned()
                            .ok_or_else(|| Usage(format!("argument {name}: expected one argument")))?;
                        i += 1;
                        v
                    }
                };
                flags.push((name, Some(value)));
            } else if optional_value_flags.contains(&name.as_str()) {
                let value = match inline {
                    Some(v) => v,
                    None => match argv.get(i) {
                        Some(next) if next == "-" || !next.starts_with('-') => {
                            i += 1;
                            next.clone()
                        }
                        _ => String::new(),
                    },
                };
                flags.push((name, Some(value)));
            } else {
                return Err(Usage(format!("unrecognized arguments: {token}")));
            }
        }
        Ok(Args { rest, flags })
    }

    fn has(&self, name: &str) -> bool {
        self.flags.iter().any(|(n, _)| n == name)
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.flags.iter().rev().find(|(n, _)| n == name).and_then(|(_, v)| v.as_deref())
    }

    fn float(&self, name: &str) -> Parsed<Option<f64>> {
        match self.value(name) {
            None => Ok(None),
            Some(raw) => raw
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .map(Some)
                .ok_or_else(|| Usage(format!("argument {name}: invalid float value: '{raw}'"))),
        }
    }

    fn int(&self, name: &str) -> Parsed<Option<i64>> {
        match self.value(name) {
            None => Ok(None),
            Some(raw) => raw
                .trim()
                .parse::<i64>()
                .map(Some)
                .map_err(|_| Usage(format!("argument {name}: invalid int value: '{raw}'"))),
        }
    }
}

fn usage_exit(message: &str) -> i32 {
    eprintln!("usage: cswap <command> [args] [options]");
    eprintln!("cswap: error: {message}");
    2
}

fn error_envelope(e: &Error) -> Value {
    json!({"schemaVersion": 1, "error": {"type": e.kind(), "message": e.message()}})
}

/// Report a failed command: exit code 1.
fn fail(e: &Error, json: bool) -> i32 {
    if json {
        println!("{}", jsonio::to_pretty(&error_envelope(e)));
    } else {
        style::error(&e.message());
    }
    1
}

fn finish(result: Result<()>, json: bool) -> i32 {
    match result {
        Ok(()) => 0,
        Err(e) => fail(&e, json),
    }
}

fn new_app(debug: bool) -> Result<App> {
    let app = App::new(debug)?;
    app.refuse_root()?;
    Ok(app)
}

/// Read one line without echoing it.
fn read_secret(prompt: &str) -> String {
    style::out(prompt);
    #[cfg(unix)]
    let saved = {
        // SAFETY: termios calls on stdin with a zeroed, then filled, struct.
        unsafe {
            let mut term: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut term) == 0 {
                let saved = term;
                term.c_lflag &= !libc::ECHO;
                libc::tcsetattr(0, libc::TCSANOW, &term);
                Some(saved)
            } else {
                None
            }
        }
    };
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    #[cfg(unix)]
    if let Some(saved) = saved {
        // SAFETY: restores the attributes read above.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &saved) };
        style::outln("");
    }
    line.trim().to_string()
}

// -- pre-dispatched verbs -----------------------------------------------------------

fn cmd_run(argv: &[String]) -> i32 {
    // Everything after the first `--` belongs to claude.
    let split = argv.iter().position(|a| a == "--");
    let (head, tail) = match split {
        Some(i) => (&argv[..i], &argv[i + 1..]),
        None => (argv, &argv[argv.len()..]),
    };
    let args = match Args::parse(
        head,
        &["--no-share", "--share-history", "--no-share-history", "--require-session", "--debug", "-h", "--help"],
        &[],
        &[],
    ) {
        Ok(a) => a,
        Err(Usage(m)) => return usage_exit(&m),
    };
    if args.has("-h") || args.has("--help") {
        println!(
            "usage: cswap run [NUM|EMAIL] [--no-share] [--share-history | --no-share-history] \
             [--require-session] [-- claude args]\n\nLaunch Claude Code as an account in this terminal only.\n\n\
             options:\n  --require-session     Refuse to launch when the launch would run plain claude on the \
             default login (which a later switch could pull out from under the session) instead of in a session \
             profile: the account is already the active default login, or no account is given and the current \
             directory has no mapped account"
        );
        return 0;
    }
    // Every cswap notice goes to stderr: stdout belongs to claude.
    style::redirect_stdout_to_stderr();
    let run = || -> Result<()> {
        let app = new_app(args.has("--debug"))?;
        let opts = RunOptions {
            share: !args.has("--no-share"),
            share_history: if args.has("--share-history") {
                Some(true)
            } else if args.has("--no-share-history") {
                Some(false)
            } else {
                None
            },
            require_session: args.has("--require-session"),
        };
        session::run(&app, args.rest.first().map(String::as_str), &opts, tail)
    };
    finish(run(), false)
}

const RC_HELP: &str = "usage: cswap rc [NUM|EMAIL] [NAME] [options] [claude options] [-- claude args]

[EXPERIMENTAL] Start Claude Code Remote Control as a stored account: short
for `cswap run NUM|EMAIL -- remote-control`, with the launch rules of
`cswap run`. `rc` and `remote-control` are one command.

  NUM|EMAIL   Account (number or email). Omit to use the current directory's
              mapping (see `cswap map`).
  NAME        Session name, as claude.ai/code shows it. A single argument is
              always the account: with the mapping, use -n.

An option not listed below goes to `claude remote-control` as typed, with the
arguments after it, so the account and the name come first. `--debug` is
cswap's own: claude's is `-d`, or goes after `--`.

options:
  -n NAME, --name NAME  Same as NAME
  -c, --continue        Reattach to the session last recorded for this directory
  -w, --worktree        A git worktree per session started on demand (`--spawn worktree`)
  --no-share            Do not share settings, skills and MCP servers with the default profile
  --share-history, --no-share-history
                        Share chat history with the default profile, or keep it apart
  --require-session     Refuse to launch when the launch would run plain claude on the default
                        login instead of in a session profile
  --debug               Enable debug logging

Examples:
  cswap rc 2 laptop
  cswap rc -n laptop -w -c
  cswap rc 2 --capacity 4";

/// What `cswap rc ...` asks for.
#[derive(Debug, Default, PartialEq)]
struct RcPlan {
    account: Option<String>,
    claude_args: Vec<String>,
    no_share: bool,
    share_history: Option<bool>,
    require_session: bool,
    debug: bool,
    help: bool,
}

/// Split the arguments of `cswap rc`. Its own options are recognised
/// anywhere before the first `--`, exactly as spelled; everything else stays
/// in order. Of that remainder, what comes before the first option-looking
/// token is the account and the name, and the rest goes to
/// `claude remote-control` as typed.
fn plan_rc(argv: &[String]) -> Parsed<RcPlan> {
    let split = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
    let (head, tail) = (&argv[..split], argv.get(split + 1..).unwrap_or(&[]));
    let mut plan = RcPlan::default();
    let (mut name, mut resume, mut worktree) = (None::<String>, false, false);
    let mut rest: Vec<&String> = Vec::new();
    let mut i = 0;
    while i < head.len() {
        let token = &head[i];
        i += 1;
        match token.as_str() {
            "-n" | "--name" => match head.get(i) {
                Some(value) if !value.starts_with('-') => {
                    name = Some(value.clone());
                    i += 1;
                }
                _ => return Err(Usage("argument -n/--name: expected one argument".into())),
            },
            "-c" | "--continue" => resume = true,
            "-w" | "--worktree" => worktree = true,
            "--no-share" => plan.no_share = true,
            "--share-history" => plan.share_history = Some(true),
            "--no-share-history" => plan.share_history = Some(false),
            "--require-session" => plan.require_session = true,
            "--debug" => plan.debug = true,
            "-h" | "--help" => plan.help = true,
            other => match other.split_once('=') {
                Some(("--name", value)) => name = Some(value.to_string()),
                Some((
                    flag @ ("--debug" | "--require-session" | "--no-share" | "--continue" | "--worktree"),
                    value,
                )) => return Err(Usage(format!("argument {flag}: ignored explicit argument '{value}'"))),
                _ => rest.push(token),
            },
        }
    }
    let first_option = rest.iter().position(|t| t.starts_with('-')).unwrap_or(rest.len());
    let (positionals, forwarded) = rest.split_at(first_option);
    if let Some(extra) = positionals.get(2) {
        return Err(Usage(format!("unexpected argument: {extra}")));
    }
    if positionals.len() == 2 && name.is_some() {
        return Err(Usage("the name is given twice: as NAME and with -n/--name".into()));
    }
    // A single positional is always the account, never the name.
    plan.account = positionals.first().map(|s| s.to_string());
    let name = positionals.get(1).map(|s| s.to_string()).or(name);
    plan.claude_args.push("remote-control".into());
    if let Some(name) = name {
        plan.claude_args.extend(["--name".to_string(), name]);
    }
    if resume {
        plan.claude_args.push("--continue".into());
    }
    if worktree {
        plan.claude_args.extend(["--spawn".to_string(), "worktree".to_string()]);
    }
    plan.claude_args.extend(forwarded.iter().map(|s| s.to_string()));
    plan.claude_args.extend(tail.iter().cloned());
    Ok(plan)
}

/// `cswap rc` / `cswap remote-control`: `cswap run ACCOUNT -- remote-control
/// ...`, with every launch rule of `run`.
fn cmd_rc(verb: &str, argv: &[String]) -> i32 {
    let plan = match plan_rc(argv) {
        Ok(plan) => plan,
        Err(Usage(m)) => {
            eprintln!("usage: cswap {verb} [NUM|EMAIL] [NAME] [options] [claude options] [-- claude args]");
            eprintln!("cswap {verb}: error: {m}");
            return 2;
        }
    };
    if plan.help {
        println!("{}", RC_HELP.replacen("cswap rc", &format!("cswap {verb}"), 1));
        return 0;
    }
    // Every cswap notice goes to stderr: stdout belongs to claude.
    style::redirect_stdout_to_stderr();
    let run = || -> Result<()> {
        let app = new_app(plan.debug)?;
        let opts = RunOptions {
            share: !plan.no_share,
            share_history: plan.share_history,
            require_session: plan.require_session,
        };
        session::run(&app, plan.account.as_deref(), &opts, &plan.claude_args)
    };
    finish(run(), false)
}

fn cmd_auto(argv: &[String]) -> i32 {
    let args = match Args::parse(
        argv,
        &[
            "--once",
            "--json",
            "--dry-run",
            "--debug",
            "--include-api-key-accounts",
            "--no-include-api-key-accounts",
            "-h",
            "--help",
        ],
        &["--interval", "--threshold", "--weekly-threshold", "--cooldown", "--model", "--strategy"],
        &[],
    ) {
        Ok(a) => a,
        Err(Usage(m)) => return usage_exit(&m),
    };
    if args.has("-h") || args.has("--help") {
        println!(
            "usage: cswap auto [--once] [--json] [--dry-run] [--interval SECONDS] [--threshold PCT]\n                  \
             [--weekly-threshold PCT] [--cooldown SECONDS] [--model NAMES]\n                  \
             [--strategy {{best,weekly-first,consume-first,priority-consume-first}}]\n                  \
             [--include-api-key-accounts | --no-include-api-key-accounts]\n\n\
             Watch usage and switch accounts before a rate limit is hit.\n\
             With --once the exit code reports the outcome: 0 switched, 1 error, 2 nothing to do, 3 blocked."
        );
        return 0;
    }
    let json = args.has("--json");
    let build = || -> std::result::Result<(App, AutoSettings), std::result::Result<Error, Usage>> {
        let app = new_app(args.has("--debug")).map_err(Ok)?;
        let mut s = AutoSettings::from(&app.settings);
        let number = |flag: &str, key: &str| -> Parsed<Option<f64>> {
            Ok(args.float(flag)?.map(|v| AutoSettings::clamp(key, v)))
        };
        if let Some(v) = number("--threshold", "autoswitch.threshold").map_err(Err)? {
            s.threshold = v;
        }
        if let Some(v) = number("--weekly-threshold", "autoswitch.weeklyThreshold").map_err(Err)? {
            s.weekly_threshold = Some(v);
        }
        if let Some(v) = number("--interval", "autoswitch.intervalSeconds").map_err(Err)? {
            s.interval_seconds = v;
        }
        if let Some(v) = number("--cooldown", "autoswitch.cooldownSeconds").map_err(Err)? {
            s.cooldown_seconds = v;
        }
        if let Some(strategy) = args.value("--strategy") {
            if !["best", "weekly-first", "consume-first", "priority-consume-first"].contains(&strategy) {
                return Err(Err(Usage(format!(
                    "argument --strategy: invalid choice: '{strategy}' (choose from best, weekly-first, \
                     consume-first, priority-consume-first)"
                ))));
            }
            s.strategy = strategy.to_string();
        }
        if let Some(model) = args.value("--model").filter(|m| !m.trim().is_empty()) {
            s.model = Some(model.to_string());
        }
        if args.has("--include-api-key-accounts") {
            s.include_api_key_accounts = true;
        }
        if args.has("--no-include-api-key-accounts") {
            s.include_api_key_accounts = false;
        }
        Ok((app, s))
    };
    let (app, settings) = match build() {
        Ok(pair) => pair,
        Err(Err(Usage(m))) => return usage_exit(&m),
        Err(Ok(e)) => {
            if json {
                println!("{}", error_envelope(&e));
            } else {
                style::error(&e.message());
            }
            return 1;
        }
    };
    let mut engine = Engine::new(&app, settings, args.has("--dry-run"), json);
    if args.has("--once") {
        return match engine.once() {
            Outcome::Switched => 0,
            Outcome::Error => 1,
            Outcome::NoAction => 2,
            Outcome::Blocked => 3,
        };
    }
    engine.run_loop()
}

fn cmd_config(argv: &[String]) -> i32 {
    let args = match Args::parse(argv, &["--json", "--debug", "-h", "--help"], &[], &[]) {
        Ok(a) => a,
        Err(Usage(m)) => return usage_exit(&m),
    };
    if args.has("-h") || args.has("--help") {
        print!("{}", settings::help_text());
        return 0;
    }
    let json = args.has("--json");
    if json && !matches!(args.rest.first().map(String::as_str), None | Some("list") | Some("get")) {
        return usage_exit("--json can only be used with list or get");
    }
    let run = || -> Result<()> {
        let app = new_app(args.has("--debug"))?;
        settings::run_config(&app.paths.root, &args.rest, json)
    };
    finish(run(), json)
}

/// `cswap tokens [--hours N] [--limit N] [--json]`. It takes no `--debug`
/// and, as a read-only report, does not refuse to run as root.
fn cmd_tokens(argv: &[String]) -> i32 {
    let parsed = tokens::expand_flags(argv)
        .map_err(Usage)
        .and_then(|argv| Args::parse(&argv, &["--json", "-h", "--help"], &["--hours", "--limit"], &[]));
    let args = match parsed {
        Ok(a) => a,
        Err(Usage(m)) => return usage_exit(&m),
    };
    if args.has("-h") || args.has("--help") {
        println!("{}", tokens::HELP);
        return 0;
    }
    if !args.rest.is_empty() {
        return usage_exit(&format!("unrecognized arguments: {}", args.rest.join(" ")));
    }
    let (hours, limit) = match (args.float("--hours"), args.int("--limit")) {
        (Ok(hours), Ok(limit)) => (hours.unwrap_or(24.0), limit.unwrap_or(25)),
        (Err(Usage(m)), _) | (_, Err(Usage(m))) => return usage_exit(&m),
    };
    finish(App::new(false).and_then(|app| tokens::run(&app, hours, limit, args.has("--json"))), false)
}

/// `alias`, `threshold` and `priority` share one shape:
/// `<verb> [ACCOUNT] [VALUE] [--unset]`.
fn cmd_account_value(
    argv: &[String],
    value_name: &str,
    account_name: &str,
    missing_value: &str,
    list: fn(&App) -> Result<()>,
    set: fn(&App, &str, Option<&str>) -> Result<()>,
) -> i32 {
    let args = match Args::parse(argv, &["--unset", "--debug"], &[], &[]) {
        Ok(a) => a,
        Err(Usage(m)) => return usage_exit(&m),
    };
    let unset = args.has("--unset");
    let account = args.rest.first().map(String::as_str);
    let value = args.rest.get(1).map(String::as_str);
    if unset && value.is_some() {
        return usage_exit(&format!("--unset does not take a {value_name} argument"));
    }
    if unset && account.is_none() {
        return usage_exit(&format!("{account_name} is required with --unset"));
    }
    if !unset && account.is_some() && value.is_none() {
        return usage_exit(missing_value);
    }
    let run = || -> Result<()> {
        let app = new_app(args.has("--debug"))?;
        match account {
            None => list(&app),
            Some(account) => set(&app, account, value),
        }
    };
    finish(run(), false)
}

fn cmd_two_accounts(argv: &[String], verb: &str, action: fn(&App, &str, &str) -> Result<()>) -> i32 {
    let args = match Args::parse(argv, &["--debug"], &[], &[]) {
        Ok(a) => a,
        Err(Usage(m)) => return usage_exit(&m),
    };
    let (Some(a), Some(b)) = (args.rest.first(), args.rest.get(1)) else {
        return usage_exit(&format!("{verb} needs two arguments"));
    };
    let run = || -> Result<()> {
        let app = new_app(args.has("--debug"))?;
        action(&app, a, b)
    };
    finish(run(), false)
}

fn cmd_simple(argv: &[String], value_flags: &[&str], action: impl FnOnce(&App, &Args) -> Result<()>) -> i32 {
    let args = match Args::parse(argv, &["--debug"], value_flags, &[]) {
        Ok(a) => a,
        Err(Usage(m)) => return usage_exit(&m),
    };
    let run = || -> Result<()> {
        let app = new_app(args.has("--debug"))?;
        action(&app, &args)
    };
    finish(run(), false)
}

/// The live dashboard: the `list` view, redrawn as readings come due.
fn cmd_watch(app: &App, interval: f64) -> Result<()> {
    loop {
        let roster = app.roster_migrated()?.ok_or_else(|| Error::Config("No accounts are managed yet".into()))?;
        let lines = display::render_list(app, &roster, false, Scope::All);
        // Clear the screen and home the cursor; no alternate screen, so an
        // interrupted watch leaves the terminal as it found it.
        print!("\x1b[2J\x1b[H");
        for line in lines {
            println!("{line}");
        }
        println!();
        println!(
            "{}",
            dimmed(&format!(
                "Updated {} · refreshing every {interval:.0}s · Ctrl-C to quit",
                chrono::Local::now().format("%H:%M:%S")
            ))
        );
        std::thread::sleep(std::time::Duration::from_secs_f64(interval));
    }
}

// -- the main command set -------------------------------------------------------------

const BOOL_FLAGS: &[&str] = &[
    "--debug",
    "--token-status",
    "--usable-first",
    "--cached",
    "--json",
    "--sso",
    "--browser",
    "--force",
    "--full",
    "--yes",
    "-y",
    "-h",
    "--help",
    "--version",
    "--list",
    "--status",
    "--switch",
    "--add-account",
    "--purge",
    "--upgrade",
    "--auto",
    "--no-mouse",
    "--tui",
    "--watch",
    "--menubar",
];
const VALUE_FLAGS: &[&str] = &[
    "--strategy",
    "--model",
    "--slot",
    "--email",
    "--account",
    "--alias",
    "--hold",
    "--interval",
    "--switch-to",
    "--remove-account",
    "--disable-account",
    "--enable-account",
    "--export",
    "--import",
    "--import-usage",
];
const OPTIONAL_VALUE_FLAGS: &[&str] = &["--login", "--add-token"];

/// `(action, optional positional)` from the first positional or a legacy flag.
fn resolve_action(args: &Args) -> Parsed<(String, Option<String>)> {
    let legacy = [
        ("--list", "list"),
        ("--status", "status"),
        ("--switch", "switch"),
        ("--add-account", "add"),
        ("--purge", "purge"),
        ("--upgrade", "upgrade"),
        ("--tui", "watch"),
        ("--watch", "watch"),
        ("--menubar", "menubar"),
        ("--switch-to", "switch"),
        ("--remove-account", "remove"),
        ("--disable-account", "disable"),
        ("--enable-account", "enable"),
        ("--export", "export"),
        ("--import", "import"),
        ("--import-usage", "import-usage"),
        ("--login", "login"),
        ("--add-token", "add-token"),
    ];
    let mut found: Vec<(&str, &str, Option<String>)> = legacy
        .iter()
        .filter(|(flag, _)| args.has(flag))
        .map(|(flag, action)| (*flag, *action, args.value(flag).map(str::to_string)))
        .collect();
    if found.len() > 1 {
        return Err(Usage(format!("argument {}: not allowed with argument {}", found[1].0, found[0].0)));
    }
    if let Some((flag, action, value)) = found.pop() {
        if !args.rest.is_empty() {
            return Err(Usage(format!("unrecognized arguments: {}", args.rest.join(" "))));
        }
        let _ = flag;
        return Ok((action.to_string(), value));
    }
    let Some(first) = args.rest.first() else {
        return Err(Usage("no command given — try 'cswap help'".into()));
    };
    let action = match first.as_str() {
        "ls" => "list",
        "rm" => "remove",
        "update" => "upgrade",
        "tui" => "watch",
        other => other,
    };
    const KNOWN: [&str; 17] = [
        "help",
        "list",
        "status",
        "switch",
        "add",
        "login",
        "add-token",
        "remove",
        "disable",
        "enable",
        "export",
        "import",
        "import-usage",
        "purge",
        "upgrade",
        "watch",
        "menubar",
    ];
    if !KNOWN.contains(&action) {
        return Err(Usage(format!("unknown command '{first}' — try 'cswap help'")));
    }
    if args.rest.len() > 2 {
        return Err(Usage(format!("unrecognized arguments: {}", args.rest[2..].join(" "))));
    }
    Ok((action.to_string(), args.rest.get(1).cloned()))
}

fn validate(action: &str, target: &Option<String>, args: &Args) -> Parsed<()> {
    let require = |metavar: &str| -> Parsed<()> {
        match target.as_deref() {
            Some(v) if !v.is_empty() => Ok(()),
            _ => Err(Usage(format!("'{action}' requires a non-empty {metavar}"))),
        }
    };
    match action {
        "remove" | "disable" | "enable" => require("NUM|EMAIL")?,
        "export" | "import" | "import-usage" => require("PATH")?,
        _ => {}
    }
    let only = |flag: &str, allowed: &[&str], message: &str| -> Parsed<()> {
        if args.has(flag) && !allowed.contains(&action) {
            return Err(Usage(message.to_string()));
        }
        Ok(())
    };
    only("--token-status", &["list"], "--token-status can only be used with 'list'")?;
    only("--usable-first", &["list"], "--usable-first can only be used with 'list'")?;
    only("--cached", &["list", "status", "watch"], "--cached requires list, status, watch or tui")?;
    if args.has("--cached") && args.has("--auto") {
        return Err(Usage("--cached cannot be combined with --auto".into()));
    }
    only("--json", &["list", "status", "switch"], "--json can only be used with 'list', 'status', or 'switch'")?;
    if args.has("--token-status") && args.has("--json") {
        return Err(Usage("--token-status cannot be combined with --json".into()));
    }
    if args.has("--strategy") && !(action == "switch" && target.is_none()) {
        return Err(Usage("--strategy can only be used with bare 'switch'".into()));
    }
    if let Some(strategy) = args.value("--strategy") {
        if strategy != "best" && strategy != "next-available" {
            return Err(Usage(format!(
                "argument --strategy: invalid choice: '{strategy}' (choose from best, next-available)"
            )));
        }
    }
    if args.has("--model") && !args.has("--strategy") {
        return Err(Usage(
            "--model can only be used with 'switch --strategy best' or 'switch --strategy next-available'".into(),
        ));
    }
    only("--slot", &["add", "add-token"], "--slot can only be used with 'add' or 'add-token'")?;
    only("--email", &["add-token", "login"], "--email can only be used with 'add-token' or 'login'")?;
    only("--sso", &["login"], "--sso can only be used with 'login'")?;
    only("--browser", &["login"], "--browser can only be used with 'login'")?;
    only("--account", &["export"], "--account can only be used with 'export'")?;
    only("--alias", &["add", "login"], "--alias can only be used with 'add' or 'login'")?;
    if args.has("--force") && !(action == "import" || (action == "switch" && target.is_some())) {
        return Err(Usage("--force can only be used with 'import' or 'switch <num|email>'".into()));
    }
    only("--full", &["export"], "--full can only be used with 'export'")?;
    only("--hold", &["import-usage"], "--hold can only be used with 'import-usage'")?;
    only("--auto", &["watch"], "--auto requires tui or watch")?;
    only("--no-mouse", &["watch"], "--no-mouse requires tui or watch")?;
    only("--interval", &["watch"], "--interval can only be used with 'watch'")?;
    if args.float("--interval")?.is_some_and(|v| std::time::Duration::try_from_secs_f64(v.max(5.0)).is_err()) {
        return Err(Usage("--interval must be a finite duration in seconds".into()));
    }
    if let Some(hold) = args.float("--hold")? {
        if !hold.is_finite() || hold < 0.0 {
            return Err(Usage("--hold must be a non-negative number of seconds".into()));
        }
    }
    Ok(())
}

fn run_main(action: &str, target: Option<String>, args: &Args) -> std::result::Result<i32, Error> {
    let json = args.has("--json");
    let yes = args.has("--yes") || args.has("-y");
    let app = new_app(args.has("--debug"))?;
    match action {
        "list" => {
            let cached = args.has("--cached");
            let usable_first = args.has("--usable-first");
            if json {
                println!("{}", jsonio::to_pretty(&display::list_payload(&app, cached, usable_first)?));
            } else {
                display::list_accounts_ordered(&app, args.has("--token-status"), cached, usable_first)?;
            }
        }
        "status" => {
            let cached = args.has("--cached");
            if json {
                println!("{}", jsonio::to_pretty(&display::status_payload(&app, cached)?));
            } else {
                display::status(&app, cached)?;
            }
        }
        "switch" => {
            let (result, models, source) = match &target {
                Some(identifier) => {
                    (switch::switch_to(&app, identifier, !json, !json, args.has("--force"))?, Vec::new(), None)
                }
                None => {
                    let strategy = args.value("--strategy");
                    let (models, source) = match (strategy, args.value("--model")) {
                        (None, _) => (Vec::new(), None),
                        (Some(_), Some(raw)) => (settings::parse_models(raw), Some("cli")),
                        (Some(_), None) => {
                            let configured = AutoSettings::from(&app.settings).models();
                            let source = (!configured.is_empty()).then_some("autoswitch.model");
                            (configured, source)
                        }
                    };
                    (switch::switch(&app, strategy, json, &models, source)?, models, source)
                }
            };
            if let (true, Some(result)) = (json, result) {
                println!("{}", jsonio::to_pretty(&result.to_json(&models, source)));
            }
        }
        "add" => accounts::add_account(&app, args.int("--slot").map_err(usage_error)?, yes, args.value("--alias"))?,
        "login" => signin::login(
            &app,
            &LoginOptions {
                identifier: target.as_deref().filter(|t| !t.is_empty()),
                email_hint: args.value("--email"),
                sso: args.has("--sso"),
                browser: args.has("--browser"),
                alias: args.value("--alias"),
            },
        )?,
        "add-token" => {
            let token = match target.as_deref() {
                Some("-") => {
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line)?;
                    line.trim().to_string()
                }
                Some(t) if !t.is_empty() => t.to_string(),
                _ => read_secret("Token: "),
            };
            accounts::add_token(&app, &token, args.value("--email"), args.int("--slot").map_err(usage_error)?, yes)?;
        }
        "remove" => accounts::remove_account(&app, target.as_deref().unwrap_or(""), yes)?,
        "disable" => accounts::set_disabled(&app, target.as_deref().unwrap_or(""), true)?,
        "enable" => accounts::set_disabled(&app, target.as_deref().unwrap_or(""), false)?,
        "export" => {
            transfer::export(&app, target.as_deref().unwrap_or(""), args.value("--account"), args.has("--full"))?
        }
        "import" => transfer::import(&app, target.as_deref().unwrap_or(""), args.has("--force"))?,
        "import-usage" => {
            transfer::import_usage(&app, target.as_deref().unwrap_or(""), args.float("--hold").map_err(usage_error)?)?
        }
        "purge" => accounts::purge(&app, yes)?,
        "watch" => {
            let interval = args.float("--interval").map_err(usage_error)?.unwrap_or(30.0).max(5.0);
            let manual =
                (args.rest.first().is_some_and(|s| s == "tui") || args.has("--tui")) && !args.has("--interval");
            #[cfg(unix)]
            if style::stdin_is_tty() && style::stdout_is_tty() && std::env::var("TERM").as_deref() != Ok("dumb") {
                let mode = if args.has("--auto") {
                    crate::dashboard::Mode::Auto
                } else if args.has("--cached") {
                    crate::dashboard::Mode::Cached
                } else if manual {
                    crate::dashboard::Mode::Manual
                } else {
                    crate::dashboard::Mode::Watch
                };
                return crate::dashboard::run(&app, mode, args.float("--interval").map_err(usage_error)?);
            }
            if args.has("--cached") || (manual && !args.has("--auto")) {
                display::list_accounts(&app, false, true)?;
                return Ok(0);
            }
            if args.has("--auto") {
                let mut settings = AutoSettings::from(&app.settings);
                if args.has("--interval") {
                    settings.interval_seconds = AutoSettings::clamp("autoswitch.intervalSeconds", interval);
                }
                return Ok(Engine::new(&app, settings, false, false).dashboard());
            }
            cmd_watch(&app, interval)?;
        }
        "upgrade" => {
            println!(
                "cswap is a single binary with no self-updater. Upgrade it the way you installed it:\n  uv:              uv tool upgrade cswap-rust\n  crates.io:       cargo install cswap --force\n  release binary:  download the new build from the GitHub releases page and replace this file\n  source checkout: git pull && cargo install --path . --force"
            );
        }
        "menubar" => {
            style::error("The menu bar app is not part of this build. Use 'cswap watch' or 'cswap auto'.");
            return Ok(1);
        }
        _ => unreachable!("validated action"),
    }
    Ok(0)
}

fn usage_error(u: Usage) -> Error {
    Error::Validation(u.0)
}

/// Resolve `ui.theme` once, before dispatch, mirroring upstream's CLI:
/// `auto` probes the terminal background only for invocations where that
/// is safe (never for `run`/`rc`, `--json`, pipes or colourless output),
/// and a theme failure must never block a command.
fn apply_cli_theme(argv: &[String]) {
    let probe = crate::appearance::cli_should_probe(argv, style::color_enabled());
    let root = crate::paths::backup_root(crate::platform::Platform::detect());
    let setting = settings::Settings::load(&root).get_string("ui.theme");
    style::set_theme(crate::appearance::cli_theme(&setting, probe).name());
}

/// Run the CLI and return the process exit code.
pub fn main(argv: Vec<String>) -> i32 {
    if let Some(code) = crate::pin::dispatch(&argv) {
        return code;
    }
    apply_cli_theme(&argv);
    let Some(first) = argv.first() else {
        // Bare `cswap`: the dashboard on a terminal, a usage error otherwise.
        if style::stdout_is_tty() && style::stdin_is_tty() {
            return main(vec!["tui".to_string()]);
        }
        return usage_exit("no command given — try 'cswap help'");
    };
    let tail = &argv[1..];
    match first.as_str() {
        "run" => return cmd_run(tail),
        "rc" | "remote-control" => return cmd_rc(first, tail),
        "auto" => return cmd_auto(tail),
        "config" => return cmd_config(tail),
        "desktop" => return desktop::main(tail),
        "tokens" => return cmd_tokens(tail),
        "map" => {
            return cmd_simple(tail, &[], |app, args| {
                mappings::cmd_map(app, args.rest.first().map(String::as_str), args.rest.get(1).map(String::as_str))
            })
        }
        "unmap" => {
            return cmd_simple(tail, &[], |app, args| mappings::cmd_unmap(app, args.rest.first().map(String::as_str)))
        }
        "unclaimed" => {
            return cmd_simple(tail, &["--purge"], |app, args| accounts::unclaimed(app, args.value("--purge")))
        }
        "alias" => {
            return cmd_account_value(
                tail,
                "NAME",
                "NUM|EMAIL",
                "NAME is required (or pass --unset to remove the alias)",
                accounts::list_aliases,
                accounts::set_alias,
            )
        }
        "threshold" => {
            return cmd_account_value(
                tail,
                "PCT",
                "NUM|EMAIL",
                "PCT is required (or pass --unset to remove the override)",
                accounts::list_thresholds,
                accounts::set_threshold,
            )
        }
        "priority" => {
            return cmd_account_value(
                tail,
                "TIER",
                "NUM|EMAIL|ALIAS",
                "TIER is required (or pass --unset)",
                accounts::list_priorities,
                accounts::set_priority,
            )
        }
        "swap" => return cmd_two_accounts(tail, "swap", accounts::swap_accounts),
        "move" => return cmd_two_accounts(tail, "move", accounts::move_account),
        _ => {}
    }
    let args = match Args::parse(&argv, BOOL_FLAGS, VALUE_FLAGS, OPTIONAL_VALUE_FLAGS) {
        Ok(a) => a,
        Err(Usage(m)) => return usage_exit(&m),
    };
    if args.has("--version") {
        println!("cswap {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    if args.has("-h") || args.has("--help") || args.rest.first().map(String::as_str) == Some("help") {
        println!("{HELP}");
        return 0;
    }
    let (action, target) = match resolve_action(&args).and_then(|(a, t)| validate(&a, &t, &args).map(|_| (a, t))) {
        Ok(pair) => pair,
        Err(Usage(m)) => return usage_exit(&m),
    };
    let json = args.has("--json");
    match run_main(&action, target, &args) {
        Ok(code) => code,
        Err(e) => fail(&e, json),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(tokens: &[&str]) -> Parsed<(String, Option<String>, Args)> {
        let argv: Vec<String> = tokens.iter().map(|s| s.to_string()).collect();
        let args = Args::parse(&argv, BOOL_FLAGS, VALUE_FLAGS, OPTIONAL_VALUE_FLAGS)?;
        let (action, target) = resolve_action(&args)?;
        validate(&action, &target, &args)?;
        Ok((action, target, args))
    }

    fn rc(tokens: &[&str]) -> Parsed<RcPlan> {
        plan_rc(&tokens.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    /// `(account, what follows "remote-control")`.
    fn rc_ok(tokens: &[&str]) -> (Option<String>, String) {
        let plan = rc(tokens).unwrap_or_else(|Usage(m)| panic!("{tokens:?}: {m}"));
        assert_eq!(plan.claude_args[0], "remote-control");
        (plan.account, plan.claude_args[1..].join(" "))
    }

    #[test]
    fn rc_takes_the_account_then_the_name_and_forwards_the_rest() {
        let two = Some("2".to_string());
        assert_eq!(rc_ok(&["2"]), (two.clone(), String::new()));
        // A single argument is always the account.
        assert_eq!(rc_ok(&["laptop"]), (Some("laptop".into()), String::new()));
        for typed in [&["2", "laptop"][..], &["2", "-n", "laptop"], &["2", "--name=laptop"], &["2", "--name", "laptop"]]
        {
            assert_eq!(rc_ok(typed), (two.clone(), "--name laptop".into()), "{typed:?}");
        }
        assert_eq!(
            rc_ok(&["2", "laptop", "--capacity", "4", "--worktree", "--continue", "--", "--verbose"]),
            (two.clone(), "--name laptop --continue --spawn worktree --capacity 4 --verbose".into())
        );
        // Own options are recognised behind an unknown one too.
        let plan = rc(&["2", "--spawn", "worktree", "--require-session", "--debug"]).ok().unwrap();
        assert!(plan.require_session && plan.debug);
        assert_eq!(plan.claude_args[1..].join(" "), "--spawn worktree");
        // No abbreviations: these are claude's.
        for unknown in ["--deb", "-d", "--bogus"] {
            let plan = rc(&["2", unknown]).ok().unwrap();
            assert!(!plan.debug);
            assert_eq!(plan.claude_args[1..].join(" "), unknown);
        }
        // Everything after the first `--` is claude's, later `--` included.
        assert_eq!(rc_ok(&["2", "--", "--name", "a", "--", "b"]), (two.clone(), "--name a -- b".into()));
        let plan = rc(&["2", "--", "--no-share", "--debug"]).ok().unwrap();
        assert!(!plan.no_share && !plan.debug);
        assert_eq!(plan.claude_args[1..].join(" "), "--no-share --debug");
        // With the directory's mapping: no account, and an option's value
        // is not the account.
        assert_eq!(rc_ok(&["-n", "laptop"]), (None, "--name laptop".into()));
        assert_eq!(rc_ok(&["--spawn", "worktree"]), (None, "--spawn worktree".into()));
        let plan = rc(&["--require-session", "2", "laptop"]).ok().unwrap();
        assert!(plan.require_session);
        assert_eq!((plan.account.as_deref(), plan.claude_args[1..].join(" ")), (Some("2"), "--name laptop".into()));
    }

    #[test]
    fn rc_usage_errors() {
        let message = |tokens: &[&str]| rc(tokens).err().map(|Usage(m)| m).unwrap_or_default();
        assert_eq!(message(&["2", "laptop", "-n", "desk"]), "the name is given twice: as NAME and with -n/--name");
        assert_eq!(message(&["2", "my", "laptop"]), "unexpected argument: laptop");
        assert!(message(&["2", "--debug=api"]).contains("--debug"));
        assert_eq!(message(&["2", "-n"]), "argument -n/--name: expected one argument");
    }

    #[test]
    fn subcommands_and_legacy_flags_agree() {
        for (modern, legacy) in [
            (vec!["list"], vec!["--list"]),
            (vec!["ls"], vec!["--list"]),
            (vec!["switch"], vec!["--switch"]),
            (vec!["switch", "2"], vec!["--switch-to", "2"]),
            (vec!["rm", "a@b.co"], vec!["--remove-account", "a@b.co"]),
            (vec!["add"], vec!["--add-account"]),
            (vec!["import", "f.json"], vec!["--import=f.json"]),
        ] {
            let a = parse(&modern).ok().unwrap();
            let b = parse(&legacy).ok().unwrap();
            assert_eq!((a.0, a.1), (b.0, b.1));
        }
    }

    #[test]
    fn flags_may_appear_anywhere() {
        let (action, target, args) = parse(&["--json", "switch", "--strategy", "best"]).ok().unwrap();
        assert_eq!((action.as_str(), target), ("switch", None));
        assert!(args.has("--json"));
        assert_eq!(args.value("--strategy"), Some("best"));
        let (_, target, args) = parse(&["switch", "2", "--force"]).ok().unwrap();
        assert_eq!(target.as_deref(), Some("2"));
        assert!(args.has("--force"));
    }

    #[test]
    fn optional_value_flags_do_not_swallow_other_flags() {
        let (action, target, args) = parse(&["--login", "--browser"]).ok().unwrap();
        assert_eq!((action.as_str(), target.as_deref()), ("login", Some("")));
        assert!(args.has("--browser"));
        let (_, target, _) = parse(&["add-token", "-"]).ok().unwrap();
        assert_eq!(target.as_deref(), Some("-"));
    }

    #[test]
    fn dashboard_flags_are_scoped() {
        for cmd in ["watch", "tui", "--watch", "--tui"] {
            assert!(parse(&[cmd, "--auto", "--no-mouse"]).is_ok());
        }
        assert!(parse(&["list", "--auto"]).is_err());
        assert!(parse(&["status", "--no-mouse"]).is_err());
    }

    #[test]
    fn misplaced_flags_are_usage_errors() {
        let message = |tokens: &[&str]| parse(tokens).err().map(|u| u.0).unwrap();
        assert_eq!(message(&["status", "--token-status"]), "--token-status can only be used with 'list'");
        assert_eq!(message(&["status", "--usable-first"]), "--usable-first can only be used with 'list'");
        // Checked after --token-status and before --json.
        assert_eq!(
            message(&["add", "--usable-first", "--token-status", "--json"]),
            "--token-status can only be used with 'list'"
        );
        assert_eq!(message(&["add", "--usable-first", "--json"]), "--usable-first can only be used with 'list'");
        assert_eq!(message(&["add", "--json"]), "--json can only be used with 'list', 'status', or 'switch'");
        assert_eq!(message(&["switch", "2", "--strategy", "best"]), "--strategy can only be used with bare 'switch'");
        assert_eq!(message(&["switch", "--force"]), "--force can only be used with 'import' or 'switch <num|email>'");
        assert_eq!(message(&["--list", "--status"]), "argument --status: not allowed with argument --list");
        assert_eq!(message(&["remove"]), "'remove' requires a non-empty NUM|EMAIL");
        assert_eq!(message(&[]), "no command given — try 'cswap help'");
        assert!(message(&["frobnicate"]).starts_with("unknown command"));
        assert!(message(&["list", "--nope"]).starts_with("unrecognized arguments"));
        assert_eq!(message(&["import-usage", "f", "--hold", "-1"]), "--hold must be a non-negative number of seconds");
        assert_eq!(message(&["import-usage", "f", "--hold"]), "argument --hold: expected one argument");
    }
}
