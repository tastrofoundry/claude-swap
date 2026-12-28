//! `cswap login`: sign in to another account without disturbing the one
//! Claude Code is using.
//!
//! cswap implements no OAuth flow of its own. It runs Claude Code's own
//! `claude auth login` in a scratch config directory, reads back the login
//! Claude Code stored there, files it into a slot, and deletes the scratch
//! directory. The scratch profile is never logged out: `claude auth logout`
//! would revoke the login that was just created.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde_json::{json, Value};

use crate::app::App;
use crate::creds;
use crate::error::{Error, Result};
use crate::fsutil;
use crate::jsonio::{self, Object};
use crate::lock::{self, FileLock};
use crate::oauth;
use crate::proc;
use crate::roster::{self, Roster, TOKEN_PLACEHOLDER_DOMAIN};
use crate::style::{accent, dimmed, muted};
use crate::timefmt;
use crate::transfer;
use crate::usage_store::Identities;

/// Variables that would make `claude auth login` store something other than
/// a fresh subscription login in the scratch profile.
const SCRUBBED_ENV: [&str; 9] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDE_SECURESTORAGE_CONFIG_DIR",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_CODE_OAUTH_SCOPES",
    "CLAUDE_CODE_FORCE_WINDOWS_CREDMAN",
];

pub struct LoginOptions<'a> {
    pub identifier: Option<&'a str>,
    pub email_hint: Option<&'a str>,
    pub sso: bool,
    pub browser: bool,
    pub alias: Option<&'a str>,
}

struct SignIn {
    email: String,
    org_uuid: String,
    org_name: String,
    account_uuid: String,
    credentials: String,
    /// `{"oauthAccount": ...}` exactly as Claude Code wrote it.
    config: String,
}

const BROWSER_HINT: &str = "A browser signs in the claude.ai account it already holds. To choose another, open the \
                            sign-in link in a private window or a different browser profile.";

fn clear_scratch(app: &App, scratch: &Path) -> Result<()> {
    app.store.delete_profile_keychain_entry(&scratch.display().to_string());
    match std::fs::remove_dir_all(scratch) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::Session(format!("Could not clear {}: {e}. Nothing was changed.", scratch.display()))),
    }
}

/// Whether a descriptor can deliver the sign-in code to claude: a terminal,
/// or a pipe or socket a program may still write the code to. `/dev/null`, a
/// regular file (even one holding a code) and a closed descriptor cannot.
#[cfg(unix)]
fn can_carry_code(fd: i32) -> bool {
    // SAFETY: isatty and fstat only inspect the descriptor; `stat` is plain
    // data that fstat fills in.
    unsafe {
        if libc::isatty(fd) == 1 {
            return true;
        }
        let mut stat: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut stat) != 0 {
            return false;
        }
        matches!(stat.st_mode & libc::S_IFMT, libc::S_IFIFO | libc::S_IFSOCK)
    }
}

#[cfg(not(unix))]
fn can_carry_code(_fd: i32) -> bool {
    true
}

/// Without `--browser`, pasting the code on standard input is the only way
/// the sign-in can finish, and claude keeps waiting after a non-terminal
/// input ends. Refused up front, before anything is printed or created, so
/// a `cswap login </dev/null` from a script fails instead of hanging.
fn require_code_input() -> Result<()> {
    if can_carry_code(0) {
        return Ok(());
    }
    Err(Error::Session(
        "There is nowhere to paste the sign-in code: standard input is not a terminal or a pipe. Run cswap login \
         in a terminal, or add --browser to finish in the default browser (one already logged in to claude.ai \
         signs in that account)."
            .into(),
    ))
}

/// Run Claude Code's sign-in in a scratch profile and read back what it stored.
fn run_sign_in(app: &App, opts: &LoginOptions, hint: Option<&str>) -> Result<SignIn> {
    let claude = proc::which("claude")
        .ok_or_else(|| Error::Session("'claude' was not found on PATH. Install Claude Code first.".into()))?;
    fsutil::create_private_dir(&app.paths.root)?;
    let _lock = FileLock::acquire_timeout(&app.paths.root.join(".signin.lock"), Duration::ZERO)?
        .ok_or_else(|| Error::Lock("Another cswap login is in progress. Finish or cancel it first.".into()))?;
    let scratch = app.paths.root.join("signin");
    clear_scratch(app, &scratch)?;
    fsutil::create_private_dir(&scratch)?;

    let result = (|| -> Result<SignIn> {
        let mut cmd = Command::new(&claude);
        cmd.args(["auth", "login"]);
        if let Some(hint) = hint {
            cmd.args(["--email", hint]);
        }
        if opts.sso {
            cmd.arg("--sso");
        }
        for var in SCRUBBED_ENV {
            cmd.env_remove(var);
        }
        cmd.current_dir(&scratch)
            .env("CLAUDE_CONFIG_DIR", &scratch)
            .env("ANTHROPIC_CONFIG_DIR", scratch.join("anthropic"));
        if !opts.browser {
            // Keeps Claude Code from opening the default browser, which
            // would sign in whichever account that browser already holds.
            cmd.env("BROWSER", "true");
        }
        // So the instruction lines precede claude's own output when stdout
        // is not a terminal.
        let _ = std::io::Write::flush(&mut std::io::stdout());
        let status = cmd.status().map_err(|e| Error::Session(format!("Could not run claude: {e}")))?;
        if !status.success() {
            return Err(Error::Session(match status.code() {
                Some(code) => format!("Claude Code's sign-in did not complete (exit {code}). Nothing was changed."),
                None => "Sign-in cancelled. Nothing was changed.".to_string(),
            }));
        }
        let config = jsonio::read_object_lenient(&scratch.join(".claude.json"));
        let oauth_account = config
            .as_ref()
            .and_then(|c| c.get("oauthAccount"))
            .and_then(Value::as_object)
            .filter(|o| !jsonio::get_str(o, "emailAddress").is_empty())
            .ok_or_else(|| {
                Error::Session("Claude Code's sign-in stored no account identity. Nothing was changed.".into())
            })?;
        // Read strictly: an unreadable Keychain must not be mistaken for a
        // sign-in that stored nothing.
        let dir = scratch.display().to_string();
        let credentials = match app.store.read_config_dir_credentials(&dir, true, None) {
            Ok(c) => c,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(300));
                app.store.read_config_dir_credentials(&dir, true, None)?
            }
        };
        if creds::extract_access_token(&credentials).is_none() || creds::extract_refresh_token(&credentials).is_none() {
            return Err(Error::Session(
                "Claude Code's sign-in stored no subscription login (a Console sign-in stores an API key \
                 instead). Nothing was changed."
                    .into(),
            ));
        }
        Ok(SignIn {
            email: jsonio::get_str(oauth_account, "emailAddress").to_string(),
            org_uuid: jsonio::get_str(oauth_account, "organizationUuid").to_string(),
            org_name: jsonio::get_str(oauth_account, "organizationName").to_string(),
            account_uuid: jsonio::get_str(oauth_account, "accountUuid").to_string(),
            credentials,
            config: jsonio::to_pretty(&json!({"oauthAccount": oauth_account})),
        })
    })();
    // Always: remove the scratch profile and its Keychain item.
    let _ = clear_scratch(app, &scratch);
    result
}

/// The new login must be the account its config says it is. Advisory when
/// the lookup cannot answer; a resolved disagreement refuses.
fn verify_ownership(signed: &SignIn) -> Result<()> {
    let notice = |why: &str| {
        crate::out!(
            "{} could not verify that the new login belongs to {} ({why}). Storing it anyway.",
            accent("Notice:"),
            signed.email
        );
    };
    let Some(token) = creds::extract_access_token(&signed.credentials) else {
        return Err(Error::Session("The sign-in returned no access token. Nothing was changed.".into()));
    };
    if creds::is_access_token_expired(&signed.credentials) {
        notice("the access token is expired");
        return Ok(());
    }
    let Some(resolved) = oauth::fetch_identity(&token) else {
        notice("the identity lookup did not resolve");
        return Ok(());
    };
    let same_account = if signed.account_uuid.is_empty() {
        resolved.email.as_deref().is_none_or(|e| e.eq_ignore_ascii_case(&signed.email))
    } else {
        resolved.uuid == signed.account_uuid
    };
    let same_org = resolved.organization_uuid.as_deref().is_none_or(|org| org == signed.org_uuid);
    if !same_account || !same_org {
        return Err(Error::Session(format!(
            "The new login does not resolve to {} as Claude Code recorded it. Nothing was changed. Sign in \
             again.",
            signed.email
        )));
    }
    Ok(())
}

enum Stored {
    Added(String),
    Updated {
        num: String,
        live: bool,
    },
    /// The account is already stored with a healthy login.
    Kept(String),
    /// The login is the one Claude Code is using and is not managed yet.
    Unmanaged,
}

fn store_sign_in(app: &App, signed: &SignIn, target: Option<&str>, alias: Option<&str>) -> Result<Stored> {
    let _lock = FileLock::acquire(&app.paths.lock_file)?;
    let _credentials = lock::claude_credentials_lock()?;
    let _config = lock::claude_config_lock()?;
    app.setup_directories()?;
    let mut roster = app.roster_migrated()?.unwrap_or_else(Roster::empty);
    let slot = roster.find_slot(&signed.email, &signed.org_uuid);
    if let Some(target) = target {
        if slot.as_deref() != Some(target) {
            return Err(Error::Session(format!(
                "Account {target} was removed or moved while the sign-in was open. Nothing was changed."
            )));
        }
    }
    if let Some(num) = &slot {
        let stored_uuid = roster.uuid(num);
        if !stored_uuid.is_empty() && !signed.account_uuid.is_empty() && stored_uuid != signed.account_uuid {
            return Err(Error::Session(format!(
                "You signed in as {}, but Account {num} records a different account under that address. \
                 Nothing was changed.",
                signed.email
            )));
        }
    }
    let is_live = app.live_identity().is_some_and(|id| {
        id.email == signed.email
            && id.org_uuid == signed.org_uuid
            && (id.account_uuid.is_empty() || signed.account_uuid.is_empty() || id.account_uuid == signed.account_uuid)
    });
    let num = match &slot {
        None if is_live => return Ok(Stored::Unmanaged),
        // Only the login Claude Code is using is left alone. An idle stored
        // login can be dead without cswap knowing (its refresh token is
        // tried only after its access token is refused), so the fresh
        // sign-in replaces it rather than being thrown away.
        Some(num) if target.is_none() && is_live && !transfer::slot_token_dead(app, &roster, num) => {
            return Ok(Stored::Kept(num.clone()))
        }
        Some(num) => num.clone(),
        None => roster.next_number().to_string(),
    };
    if let Some(a) = alias {
        if let Some(conflict) = roster.alias_in_use(a, Some(&num)) {
            return Err(Error::Validation(format!("Alias '{a}' is already used by account {conflict}")));
        }
    }
    app.write_config_backup(&num, &signed.email, &signed.config)?;
    let updated = slot.is_some();
    if updated {
        // Existing slot: the roster first, the credential last, so a failure
        // never leaves a new login under an unrecorded slot.
        if let Some(rec) = roster.account_mut(&num) {
            if jsonio::get_str(rec, "uuid").is_empty() && !signed.account_uuid.is_empty() {
                rec.insert("uuid".into(), json!(signed.account_uuid));
            }
            if let Some(a) = alias {
                rec.insert("alias".into(), json!(a));
            }
        }
        app.save_roster(&mut roster)?;
        app.write_account_credentials(&num, &signed.email, &signed.credentials)?;
    } else {
        app.write_account_credentials(&num, &signed.email, &signed.credentials)?;
        let mut record = Object::new();
        record.insert("email".into(), json!(signed.email));
        record.insert("uuid".into(), json!(signed.account_uuid));
        record.insert("organizationUuid".into(), json!(signed.org_uuid));
        record.insert("organizationName".into(), json!(signed.org_name));
        record.insert("added".into(), json!(timefmt::timestamp()));
        if let Some(a) = alias {
            record.insert("alias".into(), json!(a));
        }
        roster.accounts_mut().insert(num.clone(), Value::Object(record));
        if let Ok(n) = num.parse::<i64>() {
            roster.add_to_sequence(n);
        }
        app.save_roster(&mut roster)?;
    }
    let mut live_rewritten = false;
    if updated && is_live {
        // Claude Code is using this account: give it the new login too,
        // keeping the machine's shared OAuth state.
        let live = app.store.read_active().value.unwrap_or_default();
        let composed = creds::prepare_for_activation(
            &signed.credentials,
            Some(&live).filter(|l| !l.is_empty()).map(String::as_str),
        );
        live_rewritten = app.store.write_active(&composed).is_ok();
    }
    Ok(if updated { Stored::Updated { num, live: live_rewritten } } else { Stored::Added(num) })
}

/// `cswap login [NUM|EMAIL|ALIAS] [--email E] [--sso] [--browser] [--alias N]`.
pub fn login(app: &App, opts: &LoginOptions) -> Result<()> {
    app.refuse_session_shell()?;
    let alias = opts.alias.map(roster::normalize_alias).transpose().map_err(Error::Validation)?;
    if opts.identifier.is_some() && opts.email_hint.is_some() {
        return Err(Error::Validation(
            "--email cannot be combined with an account: the account's stored address is used".into(),
        ));
    }
    let mut target: Option<(String, String, String)> = None;
    if let Some(identifier) = opts.identifier {
        let roster = app.roster_required()?;
        let num = roster.resolve_existing(identifier)?;
        let email = roster.email(&num);
        if roster.is_api_key(&num) {
            return Err(Error::Validation(format!(
                "Account {num} is an API key, which has no sign-in. Replace the key with: cswap add-token --slot {num}"
            )));
        }
        if email.ends_with(TOKEN_PLACEHOLDER_DOMAIN) {
            return Err(Error::Validation(format!(
                "Account {num} is a setup-token, which has no sign-in. Replace it with: cswap add-token --slot {num}"
            )));
        }
        target = Some((num.clone(), email, roster.org_uuid(&num)));
    }
    let hint = target.as_ref().map(|t| t.1.as_str()).or(opts.email_hint);
    if !opts.browser {
        require_code_input()?;
        crate::out!(
            "Open the link below in a browser window where you can sign in as {}, then paste the code it shows here.",
            hint.unwrap_or("the account to add")
        );
        crate::out!(
            "{}",
            dimmed(
                "A window already signed in to claude.ai uses that account without asking. Use a private \
                 window for a different one."
            )
        );
    }
    let signed = run_sign_in(app, opts, hint)?;
    let tag = |org: &str| muted(&format!("[{}]", if org.is_empty() { "personal" } else { org }));
    let wrong = |expected: &str| {
        Error::Session(format!(
            "You signed in as {} {}, not {expected}. Nothing was changed.\nA window already signed in to \
             claude.ai uses that account without asking; use a private window for a different one.",
            signed.email,
            tag(&signed.org_name)
        ))
    };
    if let Some(expected) = opts.email_hint {
        if !signed.email.eq_ignore_ascii_case(expected) {
            return Err(wrong(expected));
        }
    }
    if let Some((_, email, org)) = &target {
        if signed.email != *email || signed.org_uuid != *org {
            return Err(wrong(email));
        }
    }
    // Before the locks: the lookup is a network call.
    verify_ownership(&signed)?;
    let stored = store_sign_in(app, &signed, target.as_ref().map(|t| t.0.as_str()), alias.as_deref())?;
    let display = format!("{} {}", signed.email, tag(&signed.org_name));
    match stored {
        Stored::Added(num) => {
            clear_strike(app, &num, &signed);
            crate::out!("{} Account {num}: {display}", accent("Added"));
            if let Some(live) = app.live_identity() {
                crate::out!(
                    "{}",
                    dimmed(&format!(
                        "Claude Code is still signed in as {}. To use this account: cswap switch {num}",
                        live.email
                    ))
                );
            }
        }
        Stored::Updated { num, live } => {
            clear_strike(app, &num, &signed);
            crate::out!("{} for Account {num} ({display}).", accent("Updated credentials"));
            if live {
                crate::out!("{}", dimmed("Claude Code now uses the new login."));
            }
            if opts.identifier.is_none() {
                // The sign-in was not aimed at this account: say why a
                // browser may have picked it.
                crate::out!("{}", dimmed(BROWSER_HINT));
            }
        }
        Stored::Kept(num) => {
            crate::out!(
                "{display} is Account {num}, the account Claude Code is using. Its login was kept and the new \
                 sign-in was not saved."
            );
            crate::out!("{}", dimmed(BROWSER_HINT));
            crate::out!("{}", dimmed(&format!("To replace its login with a new sign-in: cswap login {num}")));
        }
        Stored::Unmanaged => {
            crate::out!(
                "{}",
                dimmed(&format!(
                    "{} is the account Claude Code is using now, and it is not managed yet. Save it with: cswap add",
                    signed.email
                ))
            );
        }
    }
    Ok(())
}

fn clear_strike(app: &App, num: &str, signed: &SignIn) {
    let ids: Identities = HashMap::from([(num.to_string(), (signed.email.clone(), signed.org_uuid.clone()))]);
    let _ = app.usage.clear_dead_token(&ids);
}
