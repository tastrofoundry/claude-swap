//! Account management commands: add, add-token, remove, alias, threshold,
//! priority, enable/disable, swap, move, unclaimed and purge.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::app::{App, LiveIdentity};
use crate::creds;
use crate::desktop;
use crate::error::{Error, Result};
use crate::fsutil;
use crate::jsonio::{self, Object};
use crate::lock::FileLock;
use crate::log;
use crate::mappings;
use crate::oauth;
use crate::paths;
use crate::refresh;
use crate::roster::{self, Roster, TOKEN_PLACEHOLDER_DOMAIN};
use crate::session;
use crate::settings::AutoSettings;
use crate::store::SECURITY_SERVICE;
use crate::style::{self, accent, bold, dimmed, muted};
use crate::timefmt;
use crate::usage::fmt_g;

fn tag(roster: &Roster, num: &str) -> String {
    muted(&format!("[{}]", roster.display_tag(num)))
}

fn clear_strike(app: &App, num: &str, email: &str, org_uuid: &str) {
    let ids = HashMap::from([(num.to_string(), (email.to_string(), org_uuid.to_string()))]);
    if let Err(e) = app.usage.clear_dead_token(&ids) {
        log::warn(format!("Could not clear the dead-token strike for account {num}: {e}"));
    }
}

/// Take the data-directory lock and load the roster under it. The roster is
/// checked first, so a command run before anything is managed fails without
/// creating the data directory as a side effect.
fn lock_roster(app: &App) -> Result<(FileLock, Roster)> {
    app.roster_required()?;
    let lock = FileLock::acquire(&app.paths.lock_file)?;
    Ok((lock, app.roster_required()?))
}

/// Remove a slot's record, files and sequence entry.
fn drop_slot(app: &App, roster: &mut Roster, num: &str, action: &str) -> Result<()> {
    let email = roster.email(num);
    app.delete_account_files(num, &email, action)?;
    roster.accounts_mut().remove(num);
    if let Ok(n) = num.parse::<i64>() {
        roster.remove_from_sequence(n);
    }
    Ok(())
}

fn confirm_move(roster: &Roster, old: Option<&str>, num: &str) -> bool {
    let Some(old) = old else { return true };
    let answer =
        style::prompt(&format!("Move {} from slot {old} to slot {num}? [y/N] ", roster.email(old))).unwrap_or_default();
    matches!(answer.to_lowercase().as_str(), "y" | "yes")
}

/// Advance a slot's backup to its session profile's generation before an
/// add replaces that backup. The caller holds the roster lock and has passed
/// `ensure_no_live_session` for the slot. The write below drops the profile's
/// login, so a generation rotated inside the profile is captured first or
/// the add is refused.
fn adopt_before_add(app: &App, num: &str, email: &str, org_uuid: &str) -> Result<()> {
    if session::adopt_session_credential_locked(app, num, email, org_uuid, None).is_none()
        && session::profile_ahead(app, num, email, org_uuid).is_some()
    {
        return Err(Error::Session(format!(
            "Account-{num} ({email}) has a session profile whose credential has rotated past the stored backup, \
             and it could not be adopted into the backup. Nothing was changed. Re-login inside the profile \
             ('cswap run {num}', then /login) so its identity is rewritten, or, if that run stops at the \
             profile, sign in again with {}. Then retry the add.",
            session::sign_in_remedy(num, email)
        )));
    }
    Ok(())
}

/// Best-effort: put a slot key's backups back to what they were before a
/// failed add. `unreadable` means what the key's credential held is unknown,
/// so the failed add's login stays and the warning says so. `listed` means
/// the account list still has this email in the slot.
fn restore_slot_key(
    app: &App,
    num: &str,
    email: &str,
    credentials: &str,
    unreadable: bool,
    config: &str,
    listed: bool,
) {
    let outcome: Result<()> = (|| {
        if !credentials.is_empty() && !unreadable && app.store.read_backup(num, email) != credentials {
            app.write_account_credentials(num, email, credentials)?;
            // The write kept the failed add's login as the previous one.
            app.store.delete_previous_backup(num, email);
        }
        if !config.is_empty() {
            if app.read_config_backup(num, email) != config {
                app.write_config_backup(num, email, config)?;
            }
        } else {
            app.delete_config_backup(num, email);
        }
        if unreadable {
            // Not deleted: it may be the login the key held before.
            return Err(Error::CredentialRead(
                "its credential was unreadable before the add, so the new login was left in place".into(),
            ));
        }
        if credentials.is_empty() {
            // Strict: the plain delete only logs a failure.
            app.store.delete_backup_strict(num, email)?;
        }
        Ok(())
    })();
    if let Err(e) = outcome {
        log::error(format!("Could not restore slot {num} ({email}): {e}"));
        if listed {
            style::warning(&format!(
                "Account-{num} ({email}) may hold the login of the failed add; sign in to it again with \
                 `cswap login {num}`."
            ));
        } else {
            style::warning(&format!("The add failed, and a leftover backup of slot {num} could not be removed."));
        }
    }
}

/// Put an account into slot `num`, then drop what that replaces. The caller
/// holds the roster lock.
///
/// `roster` is the account list read under that lock, `displace` the
/// `(email, organizationUuid)` of another account that holds the slot,
/// `migrate_from` the account's old slot. Nothing of either is removed until
/// the roster names the new slot: a failure before that puts back what stood
/// under the new slot's key, unless the key was already this account's. An
/// occupant whose email differs from the new one only in letter case is
/// refused.
#[allow(clippy::too_many_arguments)]
fn store_slot(
    app: &App,
    roster: &mut Roster,
    num: &str,
    record: Object,
    credentials: &str,
    config: &str,
    displace: Option<(String, String)>,
    migrate_from: Option<String>,
) -> Result<()> {
    let email = jsonio::get_str(&record, "email").to_string();
    let org_uuid = jsonio::get_str(&record, "organizationUuid").to_string();
    // One file name where the file system ignores case, so removing the
    // occupant's files would remove the new ones.
    if let Some((d_email, _)) = &displace {
        if *d_email != email && d_email.to_lowercase() == email.to_lowercase() {
            return Err(Error::Config(format!(
                "Slot {num} holds {d_email}, which differs from {email} only in letter case, so the two can \
                 share their files. Nothing was changed. Remove that account first (`cswap remove {num}`), \
                 then run this again."
            )));
        }
    }
    let mut leaving: Vec<(String, String)> = Vec::new();
    if let Some((d_email, _)) = &displace {
        leaving.push((num.to_string(), d_email.clone()));
    }
    if let Some(old) = &migrate_from {
        leaving.push((old.clone(), roster.email(old)));
    }
    for (old_num, old_email) in &leaving {
        session::ensure_no_live_session(&app.paths, old_num, old_email, "the add")?;
    }
    // Backups are keyed by (slot, email): an occupant with the same email in
    // another organization has the new login's key.
    let shared_key = displace.as_ref().is_some_and(|(d_email, _)| *d_email == email);
    // The session profile's name is not unique per email, also where the file
    // system ignores case, and the write drops the login in it.
    if let Some((d_email, d_org)) = &displace {
        let a = session::session_dir(&app.paths, num, d_email).to_string_lossy().to_lowercase();
        let b = session::session_dir(&app.paths, num, &email).to_string_lossy().to_lowercase();
        if a == b {
            adopt_before_add(app, num, d_email, d_org)?;
        }
    }

    let before = roster.account(num).cloned();
    // The account's own slot is never put back, so nothing of it is read.
    let own_slot = before.is_some() && displace.is_none();
    let (previous, unreadable, previous_config) = if own_slot {
        (String::new(), false, String::new())
    } else {
        let (prev, mut unread) = app.store.read_backup_ex(num, &email);
        let prev_config = match fsutil::read_optional_string(&app.paths.config_backup(num, &email)) {
            Ok(v) => v.unwrap_or_default(),
            Err(_) => {
                // Under any other key it is a leftover that no account names.
                unread = unread || shared_key;
                String::new()
            }
        };
        (prev, unread, prev_config)
    };
    if unreadable && shared_key {
        return Err(Error::Config(format!(
            "Account-{num}'s stored credential or config could not be read (keychain unavailable?), so it \
             could not be put back if this add failed. Nothing was changed."
        )));
    }

    for (old_num, _) in &leaving {
        roster.accounts_mut().remove(old_num);
    }
    let gone: Vec<i64> = leaving.iter().filter_map(|(n, _)| n.parse::<i64>().ok()).collect();
    let mut seq: Vec<i64> = roster.sequence().into_iter().filter(|n| !gone.contains(n)).collect();
    if let Ok(n) = num.parse::<i64>() {
        if !seq.contains(&n) {
            seq.push(n);
        }
    }
    roster.set_sequence(seq);
    roster.accounts_mut().insert(num.to_string(), Value::Object(record.clone()));
    let record_value = Value::Object(record);

    let mut publishing = false;
    let mut step_err: Option<Error> = None;
    if let Err(e) = app.write_account_credentials(num, &email, credentials) {
        step_err = Some(e);
    } else if let Err(e) = app.write_config_backup(num, &email, config) {
        step_err = Some(e);
    } else {
        publishing = true;
        if let Err(e) = app.save_roster(roster) {
            step_err = Some(e);
        }
    }
    if let Some(e) = step_err {
        // Until the list write starts, the list cannot name the new login. A
        // failure after it may have, and then the new files must stay. So
        // must they when the list cannot be read back.
        let mut row = before;
        let mut keep_new = false;
        if publishing {
            match app.roster() {
                Ok(reread) => {
                    row = reread.as_ref().and_then(|r| r.account(num).cloned());
                    keep_new = row.as_ref().is_some_and(|o| Value::Object(o.clone()) == record_value);
                }
                Err(re) => {
                    keep_new = true;
                    log::error(format!(
                        "Account list unreadable after a failed add, so slot {num} keeps the new login's files: \
                         {re}"
                    ));
                    style::warning(&format!(
                        "The add failed and the account list could not be read back, so check which account \
                         slot {num} names before you use it."
                    ));
                }
            }
        }
        // An account's own slot keeps the new login: the write has dropped or
        // staled a session's rotated one, so the old backup may be spent.
        if !keep_new && !own_slot {
            let listed = row.as_ref().is_some_and(|o| jsonio::get_str(o, "email") == email);
            restore_slot_key(app, num, &email, &previous, unreadable, &previous_config, listed);
        }
        return Err(e);
    }

    // The roster no longer names what left, so a file that stays behind is a
    // stale one, never a wrong read.
    for (old_num, old_email) in &leaving {
        let cleanup: Result<()> = if old_num == num && old_email == &email {
            // The files are the new login's now.
            app.store.delete_previous_backup(num, &email);
            // `run` reuses a profile without the lock.
            session::ensure_no_live_session(&app.paths, num, &email, "the add").inspect(|()| {
                session::delete_session_profile(&app.store, &session::session_dir(&app.paths, num, &email));
            })
        } else {
            app.delete_account_files(old_num, old_email, "the operation")
        };
        if let Err(e) = cleanup {
            // A refusal can go on past its first line about what is running.
            let why = e.to_string();
            let why = why.lines().next().unwrap_or("");
            log::error(format!("Stale backup left under old key {old_num} ({old_email}): {why}"));
        }
    }
    if let Some((d_email, d_org)) = &displace {
        mappings::prune_account(app, d_email, d_org);
    }
    let ids = HashMap::from([(num.to_string(), (email.clone(), org_uuid))]);
    if let Err(e) = app.usage.clear_dead_token(&ids) {
        log::error(format!("Could not clear slot {num}'s re-login mark: {e}"));
        let stored_fp = creds::credential_fingerprint(&app.store.read_backup(num, &email));
        let marked = app
            .usage
            .entries(&ids, &[], crate::timefmt::now_epoch())
            .get(num)
            .is_some_and(|entry| entry.token_dead(stored_fp.as_deref()));
        if marked {
            style::warning(&format!(
                "Account-{num} ({email}) still reads \"re-login needed\": the mark could not be cleared. Run \
                 this command again."
            ));
        }
    }
    Ok(())
}

// -- add ------------------------------------------------------------------------

/// Guard for `add`: the stored token must be this account's.
///
/// `add` reads the identity from `.claude.json` and the credential from the
/// Keychain or file store: two sources nothing forces to agree. A slot
/// labelled one account and containing another logs the wrong user in on
/// every later switch. The identity endpoint answers "whose token is this";
/// the check is advisory in one direction only: an unresolvable answer
/// registers with a notice, a resolved identity that disagrees refuses.
fn reject_foreign_capture(credentials: &str, identity: &LiveIdentity) -> Result<()> {
    let email = &identity.email;
    let unverified = |why: &str| {
        crate::out!(
            "{} could not verify that the stored credential belongs to {email} ({why}). Registering \
             anyway; re-run where the check can complete to confirm.",
            accent("Notice:")
        );
    };
    if creds::is_wiped(credentials) {
        // Provably unusable, not merely unverifiable: registering it would
        // overwrite a working backup.
        return Err(Error::Config(format!(
            "The stored credential for {email} has no access or refresh token (Claude Code clears \
             both after a rejected refresh). Nothing was changed. Log in as {email} again, then re-run."
        )));
    }
    let Some(token) = creds::extract_access_token(credentials) else {
        unverified("no access token to resolve");
        return Ok(());
    };
    if creds::is_access_token_expired(credentials) {
        // Not refreshed here: spending a grant is a coordinated transition
        // that belongs to the locked refresh paths.
        unverified("the access token is expired");
        return Ok(());
    }
    let Some(profile) = oauth::fetch_identity(&token) else {
        unverified("the identity lookup did not resolve");
        return Ok(());
    };
    let mismatch = |detail: String| {
        Error::Config(format!(
            "The stored credential does not belong to {email}: {detail}. Nothing was changed. This \
             happens when the config names one account while the credential store still holds \
             another's token (e.g. a renamed .claude.json over a live keychain item). Log in as \
             {email} in THIS environment, then re-run."
        ))
    };
    if !identity.account_uuid.is_empty() {
        if profile.uuid != identity.account_uuid {
            return Err(mismatch(format!(
                "the token resolves to account {}, not {}",
                profile.uuid, identity.account_uuid
            )));
        }
    } else {
        let seen = profile.email.as_deref().unwrap_or("").trim();
        if seen.is_empty() {
            unverified("the resolved identity carries no address");
            return Ok(());
        }
        if !seen.eq_ignore_ascii_case(email) {
            return Err(mismatch(format!("the token resolves to {seen}")));
        }
    }
    // An absent organization is unverifiable, not "personal".
    let Some(seen_org) = profile.organization_uuid.as_deref().map(str::trim) else {
        return Ok(());
    };
    if seen_org == identity.org_uuid {
        return Ok(());
    }
    let describe = |org: &str| {
        if org.is_empty() {
            "your personal account".to_string()
        } else {
            format!("organization {org}")
        }
    };
    Err(Error::Config(format!(
        "The stored credential for {email} belongs to {}, but the config names {}. Nothing was \
         changed. Two accounts can share an email across organizations, and either the credential \
         or the config is out of date. Log in again in THIS environment to the account you want to \
         add, then re-run.",
        describe(seen_org),
        describe(&identity.org_uuid)
    )))
}

/// Refuse when the live login moved since it was verified: the credential
/// rotated, or the config now names another account. Asked after the
/// network ownership check, and again under the lock before writing,
/// because a switch can land before the lock is taken.
fn reject_drift_since_verify(app: &App, identity: &LiveIdentity, credentials: &str) -> Result<()> {
    if let Ok(Some(now)) = app.read_capture_credentials() {
        if !now.is_empty() && creds::credential_fingerprint(&now) != creds::credential_fingerprint(credentials) {
            return Err(Error::Config(
                "The stored credential rotated while it was being verified. Nothing was changed. \
                 Registering the pre-rotation generation would hand the slot a credential the server \
                 has already retired. Re-run when no refresh is in flight."
                    .into(),
            ));
        }
    }
    let now = app.live_identity();
    if now.as_ref() != Some(identity) {
        return Err(Error::Config(format!(
            "The active account changed while {} was being verified (now {}). Nothing was changed. \
             Re-run when no other login is in flight.",
            identity.email,
            now.map(|i| i.email).unwrap_or_else(|| "unknown".into())
        )));
    }
    Ok(())
}

/// Read and vet the live credential for capture into a slot.
fn capture(app: &App, identity: &LiveIdentity) -> Result<(String, String)> {
    let credentials = app
        .read_capture_credentials()?
        .ok_or_else(|| Error::CredentialRead("Failed to read credentials for current account".into()))?;
    if credentials.is_empty() {
        return Err(Error::CredentialRead("No credentials found for current account".into()));
    }
    if creds::looks_like_api_key(&credentials) {
        return Err(Error::Validation(
            "Active login is an API-key account. Add it with 'cswap add-token sk-ant-...' instead of 'cswap add'."
                .into(),
        ));
    }
    reject_foreign_capture(&credentials, identity)?;
    // The ownership check went over the network: make sure neither the
    // credential nor the identity moved underneath it.
    reject_drift_since_verify(app, identity, &credentials)?;
    let config = fsutil::read_optional_string(&app.config_path())
        .map_err(|e| Error::Config(format!("Could not read the Claude config: {e}")))?
        .ok_or_else(|| Error::Config("Claude config file not found".into()))?;
    Ok((credentials, config))
}

/// Refuse when slot `num` no longer holds what it did in `then`.
///
/// `then` is the account list a command asked or decided from, `now` the
/// one it read under the lock. A slot's account is its email, organisation
/// and uuid, so a slot that was swapped, emptied or filled since is refused
/// before anything is written. A uuid one side does not record (it can be
/// filled in later) is no difference.
fn slot_field<'r>(roster: Option<&'r Roster>, num: &str, key: &str) -> &'r str {
    roster.and_then(|r| r.account(num)).map_or("", |r| jsonio::get_str(r, key))
}

fn reject_changed_slot(then: Option<&Roster>, now: &Roster, num: &str) -> Result<()> {
    let same_login =
        ["email", "organizationUuid"].iter().all(|k| slot_field(then, num, k) == slot_field(Some(now), num, k));
    let uuids = [slot_field(then, num, "uuid").trim(), slot_field(Some(now), num, "uuid").trim()];
    if same_login && (uuids.iter().any(|u| u.is_empty()) || uuids[0] == uuids[1]) {
        return Ok(());
    }
    // Two organizations under one email can share a name.
    let org_name = |roster: Option<&Roster>| -> String {
        let name = slot_field(roster, num, "organizationName");
        if name.is_empty() {
            "personal".to_string()
        } else {
            name.to_string()
        }
    };
    let one_name =
        slot_field(then, num, "email") == slot_field(Some(now), num, "email") && org_name(then) == org_name(Some(now));
    let named = |roster: Option<&Roster>| -> String {
        let Some(record) = roster.and_then(|r| r.account(num)) else { return "no account".to_string() };
        let email = jsonio::get_str(record, "email");
        let org = jsonio::get_str(record, "organizationUuid");
        let tag = roster.map_or_else(String::new, |r| r.display_tag(num));
        // An id is named when nothing else tells the two apart.
        let which = if same_login {
            format!(" (account id {})", jsonio::get_str(record, "uuid"))
        } else if one_name && !org.is_empty() {
            format!(" (organization id {org})")
        } else {
            String::new()
        };
        format!("{email} [{tag}]{which}")
    };
    Err(Error::Config(format!(
        "Slot {num} now holds {}; it held {} when this command read it. This command changed nothing; run it \
         again.",
        named(Some(now)),
        named(then)
    )))
}

/// `cswap add [--slot N] [--alias NAME]`: save the login Claude Code is
/// using now.
pub fn add_account(app: &App, slot: Option<i64>, assume_yes: bool, alias: Option<&str>) -> Result<()> {
    app.refuse_session_shell()?;
    app.setup_directories()?;
    let alias = alias.map(roster::normalize_alias).transpose().map_err(Error::Validation)?;
    let identity = app
        .live_identity()
        .ok_or_else(|| Error::Config("No active Claude account found. Please log in first.".into()))?;
    if slot.is_some_and(|s| s < 1) {
        return Err(Error::Config("Slot number must be >= 1".into()));
    }
    // Ask before anything is written, and without the lock: the locked part
    // below reads the list again and refuses when a slot the question was
    // about has changed. `listed` is the list the `--slot` question is made
    // from; without `--slot` no question is asked and the slot is chosen
    // under the lock, from the list as it is when it writes.
    let at_start = app.roster()?;
    let listed = if slot.is_some() { at_start.clone() } else { None };
    if let (Some(slot_n), Some(listed)) = (slot, &listed) {
        let num = slot_n.to_string();
        let listed_existing = listed.find_slot(&identity.email, &identity.org_uuid);
        if !assume_yes && !confirm_move(listed, listed_existing.as_deref().filter(|old| *old != num), &num) {
            crate::out!("{}", dimmed("Cancelled"));
            return Ok(());
        }
        if let Some(record) = listed.account(&num) {
            let same = jsonio::get_str(record, "email") == identity.email
                && jsonio::get_str(record, "organizationUuid") == identity.org_uuid;
            if !same {
                style::warning(&format!("Slot {num} already occupied"));
                crate::out!("{} {}", listed.email(&num), tag(listed, &num));
                if !assume_yes {
                    let answer =
                        style::prompt(&format!("Overwrite slot {num}? [y/N] ")).unwrap_or_default().to_lowercase();
                    if answer != "y" && answer != "yes" {
                        crate::out!("{}", dimmed("Cancelled"));
                        return Ok(());
                    }
                }
            }
        }
    }
    // Read the live login before the lock: the ownership check asks the
    // network.
    let (credentials, config) = capture(app, &identity)?;
    let org_name = serde_json::from_str::<Value>(&config)
        .ok()
        .and_then(|c| c.pointer("/oauthAccount/organizationName").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default();

    let _lock = FileLock::acquire(&app.paths.lock_file)?;
    if app.roster()?.is_none() {
        if at_start.is_some() {
            return Err(Error::Config(
                "The account list was removed while this command was running. This command changed nothing; run \
                 it again."
                    .into(),
            ));
        }
        app.save_roster(&mut Roster::empty())?;
    }
    let mut roster = app.roster_migrated()?.unwrap_or_else(Roster::empty);
    // The drift checks again, now under the lock: a switch can land before
    // the lock is taken, after the reads above licensed these bytes.
    reject_drift_since_verify(app, &identity, &credentials)?;
    let existing = roster.find_slot(&identity.email, &identity.org_uuid);

    // No slot given and the account is already managed: refresh it in place.
    if let (None, Some(num)) = (slot, &existing) {
        if let Some(a) = &alias {
            if let Some(conflict) = roster.alias_in_use(a, Some(num)) {
                return Err(Error::Validation(format!("Alias '{a}' is already used by account {conflict}")));
            }
        }
        app.write_account_credentials(num, &identity.email, &credentials)?;
        app.write_config_backup(num, &identity.email, &config)?;
        clear_strike(app, num, &identity.email, &identity.org_uuid);
        if let (Some(a), Some(rec)) = (&alias, roster.account_mut(num)) {
            rec.insert("alias".into(), json!(a));
        }
        if let Ok(n) = num.parse::<i64>() {
            roster.set_active(n);
        }
        app.save_roster(&mut roster)?;
        log::info(format!("Updated credentials for account {num}: {}", identity.email));
        crate::out!("{} for Account {num} ({} {}).", accent("Updated credentials"), identity.email, tag(&roster, num));
        crate::out!("{}", dimmed("To add a different account, run: cswap login"));
        return Ok(());
    }

    let num = slot.map(|s| s.to_string()).unwrap_or_else(|| roster.next_number().to_string());
    let migrate_from = existing.filter(|old| *old != num);
    let mut displace: Option<(String, String)> = None;
    if let Some(record) = roster.account(&num) {
        let same = jsonio::get_str(record, "email") == identity.email
            && jsonio::get_str(record, "organizationUuid") == identity.org_uuid;
        if !same {
            displace = Some((roster.email(&num), roster.org_uuid(&num)));
        }
    }
    // Another terminal can reassign a slot, or give this account one, while
    // the question is open or the server is being asked. The slots this add
    // is about must still hold what the list it asked from said.
    if slot.is_some() {
        let listed_in = listed.as_ref().and_then(|l| l.find_slot(&identity.email, &identity.org_uuid));
        for check in [listed_in.as_deref(), Some(num.as_str()), migrate_from.as_deref()].into_iter().flatten() {
            reject_changed_slot(listed.as_ref(), &roster, check)?;
        }
    }

    // The alias, disabled flag, threshold and priority belong to the
    // account, not to the login being refreshed. Only a record of the same
    // account is read: a displaced occupant's settings end with it.
    let mut carried = Object::new();
    if displace.is_none() {
        if let Some(prior) = roster.account(&num) {
            carried = Roster::carried_settings(prior);
        }
    }
    if let Some(old) = &migrate_from {
        if let Some(prior) = roster.account(old) {
            for (k, v) in Roster::carried_settings(prior) {
                carried.insert(k, v);
            }
        }
    }
    if let Some(a) = &alias {
        // The target slot and the slot this account is moving out of may
        // hold the alias already; any other holder is a conflict.
        let holder = roster.find_by_alias(a).filter(|c| *c != num && Some(c.as_str()) != migrate_from.as_deref());
        if let Some(conflict) = holder {
            return Err(Error::Validation(format!("Alias '{a}' is already used by account {conflict}")));
        }
        carried.insert("alias".into(), json!(a));
    }

    let mut record = Object::new();
    record.insert("email".into(), json!(identity.email));
    record.insert("uuid".into(), json!(identity.account_uuid));
    record.insert("organizationUuid".into(), json!(identity.org_uuid));
    record.insert("organizationName".into(), json!(org_name));
    record.insert("added".into(), json!(timefmt::timestamp()));
    for (k, v) in carried {
        record.insert(k, v);
    }
    if let Ok(n) = num.parse::<i64>() {
        roster.set_active(n);
    }
    store_slot(app, &mut roster, &num, record, &credentials, &config, displace, migrate_from.clone())?;
    log::info(format!(
        "Added account {num}: {} (org: {})",
        identity.email,
        if identity.org_uuid.is_empty() { "personal" } else { &identity.org_uuid }
    ));
    if let Some(old) = &migrate_from {
        crate::out!("{}", dimmed(&format!("Moved from slot {old} → {num}")));
    }
    crate::out!("{} Account {num}: {} {}", accent("Added"), identity.email, tag(&roster, &num));
    Ok(())
}

// -- add-token ------------------------------------------------------------------

/// `cswap add-token [TOKEN|-] [--email E] [--slot N]`: register a
/// setup-token or a Console API key. No network calls are made.
pub fn add_token(app: &App, token: &str, email: Option<&str>, slot: Option<i64>, assume_yes: bool) -> Result<()> {
    app.refuse_session_shell()?;
    let token = token.trim();
    if token.is_empty() {
        return Err(Error::Validation("Token cannot be empty".into()));
    }
    // Before anything is created or asked. The message never echoes the token.
    if creds::looks_like_session_key(token) {
        return Err(Error::Validation(
            "This is a claude.ai session key (sk-ant-sid...), the browser's login cookie, and Claude Code cannot \
             sign in with it. Use 'cswap login' to add the account through the browser, or 'claude setup-token' \
             for a token add-token accepts."
                .into(),
        ));
    }
    if slot.is_some_and(|s| s < 1) {
        return Err(Error::Config("Slot number must be >= 1".into()));
    }
    if let Some(e) = email {
        if !roster::validate_email(e) {
            return Err(Error::Validation(format!("Invalid email format: {e}")));
        }
    }
    let is_api_key = creds::looks_like_api_key(token);
    app.setup_directories()?;
    let _lock = FileLock::acquire(&app.paths.lock_file)?;
    let mut roster = app.roster_migrated()?.unwrap_or_else(Roster::empty);

    let mut target_slot = slot.unwrap_or_else(|| roster.next_number());
    let email = if let Some(email) = email {
        email.to_owned()
    } else {
        let label = if is_api_key { "api-key" } else { "setup-token" };
        loop {
            let name = format!("{label}-{target_slot}{TOKEN_PLACEHOLDER_DOMAIN}");
            let num = target_slot.to_string();
            let other = roster.find_slot(&name, "").filter(|n| n != &num);
            if slot.is_some() && other.is_some() {
                return Err(Error::Validation(format!("{name} belongs to another slot. Supply --email.")));
            }
            if other.is_none() && (slot.is_some() || !roster.has(&num)) {
                break name;
            }
            target_slot = target_slot.checked_add(1).ok_or_else(|| Error::Validation("No free slot".into()))?;
        }
    };
    let existing = roster.find_slot(&email, "");
    if let Some(found) = &existing {
        // Identity is (email, org) only, so two kinds under one email could
        // not be told apart at switch time.
        if roster.is_api_key(found) != is_api_key {
            let label = |api: bool| if api { "API-key" } else { "OAuth" };
            return Err(Error::Validation(format!(
                "'{email}' already exists as an {} account (slot {found}); cannot add it as an {} \
                 account. Pass a distinct --email.",
                label(roster.is_api_key(found)),
                label(is_api_key)
            )));
        }
    }
    let credentials = if is_api_key {
        token.to_string()
    } else {
        json!({"claudeAiOauth": {"accessToken": token, "scopes": ["user:inference"]}}).to_string()
    };
    let config = jsonio::to_pretty(&json!({
        "oauthAccount": {"emailAddress": email, "accountUuid": "", "organizationUuid": null, "organizationName": null}
    }));
    let what = if is_api_key { "API key" } else { "token" };

    if let (None, Some(num)) = (slot, &existing) {
        app.write_account_credentials(num, &email, &credentials)?;
        app.write_config_backup(num, &email, &config)?;
        clear_strike(app, num, &email, "");
        app.save_roster(&mut roster)?;
        crate::out!("{} for Account {num} ({email} {}).", accent(&format!("Updated {what}")), muted("[personal]"));
        return Ok(());
    }

    let num = target_slot.to_string();
    let migrate_from = existing.filter(|old| *old != num);
    if !assume_yes && !confirm_move(&roster, migrate_from.as_deref(), &num) {
        crate::out!("{}", dimmed("Cancelled"));
        return Ok(());
    }
    let mut displace: Option<(String, String)> = None;
    if let Some(record) = roster.account(&num) {
        let same = jsonio::get_str(record, "email") == email && jsonio::get_str(record, "organizationUuid").is_empty();
        if !same {
            let existing_email = roster.email(&num);
            style::warning(&format!("Slot {num} already occupied"));
            crate::out!("{existing_email} {}", tag(&roster, &num));
            if !assume_yes {
                let answer = style::prompt(&format!("Overwrite slot {num}? [y/N] ")).unwrap_or_default().to_lowercase();
                if answer != "y" && answer != "yes" {
                    crate::out!("{}", dimmed("Cancelled"));
                    return Ok(());
                }
            }
            displace = Some((existing_email, roster.org_uuid(&num)));
        }
    }
    let mut carried = Object::new();
    if displace.is_none() {
        if let Some(prior) = roster.account(&num) {
            carried = Roster::carried_settings(prior);
        }
    }
    if let Some(old) = &migrate_from {
        if let Some(prior) = roster.account(old) {
            for (k, v) in Roster::carried_settings(prior) {
                carried.insert(k, v);
            }
        }
    }
    let mut record = Object::new();
    record.insert("email".into(), json!(email));
    record.insert("uuid".into(), json!(""));
    record.insert("organizationUuid".into(), json!(""));
    record.insert("organizationName".into(), json!(""));
    record.insert("added".into(), json!(timefmt::timestamp()));
    if is_api_key {
        record.insert("kind".into(), json!("api_key"));
    }
    for (k, v) in carried {
        record.insert(k, v);
    }
    store_slot(app, &mut roster, &num, record, &credentials, &config, displace, migrate_from)?;
    log::info(format!("Added account {num} from {what}"));
    crate::out!(
        "{} Account {num}: {email} {} {}",
        accent("Added"),
        muted("[personal]"),
        muted(&format!("(from {what})"))
    );
    Ok(())
}

// -- remove ---------------------------------------------------------------------

/// Resolve an identifier typed by a person, asking which account is meant
/// when an email matches several. `Ok(None)` means cancelled.
pub fn resolve_interactive(roster: &Roster, identifier: &str, verb: &str) -> Result<Option<String>> {
    let is_number = identifier.chars().all(|c| c.is_ascii_digit()) && !identifier.is_empty();
    if !is_number {
        let is_alias = roster.find_by_alias(identifier).is_some();
        if !is_alias && !roster::validate_email(identifier) {
            return Err(Error::Validation(format!("Invalid account identifier: {identifier}")));
        }
        let matches = roster.emails_matching(identifier);
        if !is_alias && matches.len() > 1 {
            crate::out!("Multiple accounts found for '{identifier}':");
            for num in &matches {
                crate::out!("  {num}: {identifier} {}", tag(roster, num));
            }
            let choice = style::prompt(&format!("Enter account number to {verb}: ")).unwrap_or_default();
            if !matches.contains(&choice) {
                crate::out!("{}", dimmed("Cancelled"));
                return Ok(None);
            }
            return Ok(Some(choice));
        }
    }
    roster.resolve_existing(identifier).map(Some)
}

/// `cswap remove <NUM|EMAIL|ALIAS>`.
pub fn remove_account(app: &App, identifier: &str, assume_yes: bool) -> Result<()> {
    remove_checked(app, identifier, assume_yes, None)
}

pub fn remove_checked(
    app: &App,
    identifier: &str,
    assume_yes: bool,
    expected: Option<(&str, &str, &str)>,
) -> Result<()> {
    app.refuse_session_shell()?;
    let roster = app.roster_required()?;
    let Some(num) = resolve_interactive(&roster, identifier, "remove")? else {
        return Ok(());
    };
    let email = roster.email(&num);
    if expected.is_some_and(|(email, org, uuid)| {
        roster.email(&num) != email || roster.org_uuid(&num) != org || roster.uuid(&num) != uuid
    }) {
        return Err(Error::Validation("Account changed. Refresh and select it again.".into()));
    }
    let org = roster.org_uuid(&num);
    let uuid = roster.uuid(&num);
    // Its Claude Desktop folder goes with the account, so the removal is
    // refused here, before the question, while that window is open.
    let desktop_dir = desktop::profile_dir(&app.paths, &email, &org);
    desktop::ensure_closed(&desktop_dir)?;
    if app.live_identity_matches(&email, &org) {
        style::warning(&format!("Warning: Account-{num} ({email}) is currently active"));
    }
    if !assume_yes {
        if let Some(note) = desktop::removal_note(&desktop_dir) {
            crate::out!("{note}");
        }
        let answer =
            style::prompt(&format!("Are you sure you want to permanently remove Account-{num} ({email})? [y/N] "))
                .unwrap_or_default();
        if !answer.eq_ignore_ascii_case("y") {
            crate::out!("{}", dimmed("Cancelled"));
            return Ok(());
        }
    }
    let (_lock, mut roster) = lock_roster(app)?;
    if !roster.has(&num) || roster.email(&num) != email || roster.org_uuid(&num) != org || roster.uuid(&num) != uuid {
        return Err(Error::AccountNotFound(format!("Account-{num} does not exist")));
    }
    // The desktop folder goes first: a window opened since the check above
    // stops the removal here, before anything else is deleted. The session
    // check `drop_slot` makes comes ahead of it, so that a removal it refuses
    // has not already cost the account its desktop folder.
    session::ensure_no_live_session(&app.paths, &num, &email, "remove")?;
    desktop::remove_with_account(&desktop_dir, &num)?;
    drop_slot(app, &mut roster, &num, "remove")?;
    app.save_roster(&mut roster)?;
    log::info(format!("Removed account {num}: {email}"));
    crate::out!("{} Account-{num} ({email})", accent("Removed"));
    mappings::prune_account(app, &email, &org);
    Ok(())
}

// -- alias / threshold / priority / disable --------------------------------------

pub fn list_aliases(app: &App) -> Result<()> {
    let roster = app.roster_or_empty()?;
    let mut rows: Vec<(i64, String, String)> = roster
        .numbers()
        .iter()
        .filter(|n| !roster.alias(n).is_empty())
        .map(|n| (n.parse().unwrap_or(0), roster.alias(n), roster.email(n)))
        .collect();
    if rows.is_empty() {
        crate::out!("{}", dimmed("No aliases set"));
        return Ok(());
    }
    rows.sort();
    crate::out!("{}", bold("Aliases:"));
    for (num, alias, email) in rows {
        crate::out!("  {num}: {alias} {}", muted(&format!("({email})")));
    }
    Ok(())
}

pub fn set_alias(app: &App, identifier: &str, alias: Option<&str>) -> Result<()> {
    app.refuse_session_shell()?;
    let (_lock, mut roster) = lock_roster(app)?;
    let num = roster.resolve_existing(identifier)?;
    match alias {
        Some(raw) => {
            let alias = roster::normalize_alias(raw).map_err(Error::Validation)?;
            if let Some(conflict) = roster.alias_in_use(&alias, Some(&num)) {
                return Err(Error::Config(format!("Alias '{alias}' is already used by account {conflict}")));
            }
            if let Some(rec) = roster.account_mut(&num) {
                rec.insert("alias".into(), json!(alias));
            }
            app.save_roster(&mut roster)?;
            crate::out!("{} '{alias}' for Account {num}", accent("Set alias"));
        }
        None => {
            let had = roster.account_mut(&num).is_some_and(|rec| rec.remove("alias").is_some());
            if had {
                app.save_roster(&mut roster)?;
            }
            crate::out!("{} for Account {num}", accent("Removed alias"));
        }
    }
    Ok(())
}

pub fn list_thresholds(app: &App) -> Result<()> {
    let roster = app.roster_or_empty()?;
    let global = AutoSettings::from(&app.settings).threshold;
    crate::out!("{}", bold("Switch-away thresholds:"));
    crate::out!("  {}  {}%", dimmed("global default"), fmt_g(global));
    let mut rows: Vec<(i64, f64)> =
        roster.numbers().iter().filter_map(|n| Some((n.parse().ok()?, roster.policy(n).threshold?))).collect();
    if rows.is_empty() {
        crate::out!("{}", dimmed("  No per-account overrides set"));
        return Ok(());
    }
    rows.sort_by_key(|r| r.0);
    for (num, value) in rows {
        crate::out!("  Account-{num}  {}%", fmt_g(value));
    }
    Ok(())
}

pub fn set_threshold(app: &App, identifier: &str, raw: Option<&str>) -> Result<()> {
    // Validated before anything is read or written.
    let value = raw.map(roster::normalize_account_threshold).transpose().map_err(Error::Validation)?;
    let (_lock, mut roster) = lock_roster(app)?;
    let num = roster.resolve_existing(identifier)?;
    let email = roster.email(&num);
    let current = roster.policy(&num).threshold;
    match value {
        Some(v) => {
            if current == Some(v) {
                crate::out!("{}", dimmed(&format!("Account-{num} ({email}) is already at {}%.", fmt_g(v))));
                return Ok(());
            }
            if let Some(rec) = roster.account_mut(&num) {
                rec.insert("threshold".into(), json!(v));
            }
            app.save_roster(&mut roster)?;
            crate::out!("{} Account-{num} ({email}) threshold to {}%.", accent("Set"), fmt_g(v));
        }
        None => {
            let had = roster.account_mut(&num).is_some_and(|rec| rec.remove("threshold").is_some());
            if !had {
                crate::out!(
                    "{}",
                    dimmed(&format!(
                        "Account-{num} ({email}) has no threshold override — already using the global default."
                    ))
                );
                return Ok(());
            }
            app.save_roster(&mut roster)?;
            crate::out!("{} threshold for Account-{num} ({email}) — now using the global default.", accent("Cleared"));
        }
    }
    Ok(())
}

pub fn list_priorities(app: &App) -> Result<()> {
    let roster = app.roster_or_empty()?;
    crate::out!("{}", bold("Account priorities (higher first; default 0):"));
    for n in roster.sequence() {
        let num = n.to_string();
        crate::out!("  Account-{num}  {}  {}", roster.email(&num), roster.policy(&num).priority);
    }
    crate::out!("{}", dimmed("Used only by: cswap auto --strategy priority-consume-first"));
    Ok(())
}

pub fn set_priority(app: &App, identifier: &str, raw: Option<&str>) -> Result<()> {
    let value = raw.map(roster::normalize_account_priority).transpose().map_err(Error::Validation)?.unwrap_or(0);
    let (_lock, mut roster) = lock_roster(app)?;
    let num = roster.resolve_existing(identifier)?;
    let email = roster.email(&num);
    if roster.policy(&num).priority != value {
        if let Some(rec) = roster.account_mut(&num) {
            // Stored only when non-zero.
            if value == 0 {
                rec.remove("priority");
            } else {
                rec.insert("priority".into(), json!(value));
            }
        }
        app.save_roster(&mut roster)?;
    }
    crate::out!("Account-{num} ({email}) priority: {value} (used by priority-consume-first).");
    Ok(())
}

pub fn set_disabled(app: &App, identifier: &str, disabled: bool) -> Result<()> {
    set_disabled_checked(app, identifier, disabled, None)
}

pub fn set_disabled_checked(
    app: &App,
    identifier: &str,
    disabled: bool,
    expected: Option<(&str, &str, &str)>,
) -> Result<()> {
    let (_lock, mut roster) = lock_roster(app)?;
    let num = roster.resolve_existing(identifier)?;
    if expected.is_some_and(|(email, org, uuid)| {
        roster.email(&num) != email || roster.org_uuid(&num) != org || roster.uuid(&num) != uuid
    }) {
        return Err(Error::Validation("Account changed. Refresh and select it again.".into()));
    }
    let email = roster.email(&num);
    if roster.disabled(&num) == disabled {
        crate::out!(
            "{}",
            dimmed(&format!("Account-{num} ({email}) is already {}.", if disabled { "disabled" } else { "enabled" }))
        );
        return Ok(());
    }
    if let Some(rec) = roster.account_mut(&num) {
        if disabled {
            rec.insert("disabled".into(), json!(true));
        } else {
            rec.remove("disabled");
        }
    }
    app.save_roster(&mut roster)?;
    drop(_lock);
    if disabled {
        crate::out!("{} Account-{num} ({email}).", accent("Disabled"));
        if roster.active_number().map(|n| n.to_string()).as_deref() == Some(num.as_str()) {
            crate::out!(
                "{}",
                dimmed(
                    "  It is the active account — it stays live until you switch away; it just won't \
                     be an automatic switch target."
                )
            );
        }
        if roster.numbers().iter().all(|n| roster.disabled(n)) {
            style::warning(
                "  No accounts remain in rotation — auto-switch and bare switch have nothing to pick. \
                 Re-enable one with cswap enable <num|email>.",
            );
        }
    } else {
        crate::out!("{} Account-{num} ({email}).", accent("Enabled"));
        crate::out!("{}", dimmed("  It is back in the rotation."));
    }
    Ok(())
}

// -- swap / move ------------------------------------------------------------------

struct SlotData {
    email: String,
    org: String,
    credentials: String,
    config: String,
    record: Object,
}

fn read_slot(app: &App, roster: &Roster, num: &str, action: &str) -> Result<SlotData> {
    let email = roster.email(num);
    let org = roster.org_uuid(num);
    session::ensure_no_live_session(&app.paths, num, &email, action)?;
    refresh::ensure_no_refresh_in_flight(app, num, action)?;
    // An exited session may have rotated past the backup. Its profile is
    // about to lose its credential (the Keychain item is named after the
    // path), so capture that generation first or it is gone for good.
    if session::adopt_session_credential_locked(app, num, &email, &org, None).is_none()
        && session::profile_ahead(app, num, &email, &org).is_some()
    {
        return Err(Error::Session(format!(
            "Account-{num} ({email}) has a session profile whose credential is newer than the stored backup, \
             and it could not be captured. Nothing was changed. Re-login inside the profile ('cswap run \
             {num}', then /login) so its identity is rewritten, or, if that run stops at the profile, sign \
             in again with {}. Then retry {action}.",
            session::sign_in_remedy(num, &email)
        )));
    }
    let (mut credentials, unreadable) = app.store.read_backup_ex(num, &email);
    if unreadable {
        return Err(Error::CredentialRead(format!(
            "Account-{num}'s stored credential is unreadable right now (Keychain locked?). Nothing \
             was changed; retry from a GUI terminal."
        )));
    }
    // A refresh that could not store its successor set it aside under this
    // slot number. Nothing would look for it there once the account has
    // moved, so it is taken in first and is what moves.
    match refresh::adopt_stashed_successor(app, num, &email, &mut credentials) {
        Ok(()) => {}
        Err(refresh::AdoptError::Unreadable) => {
            return Err(Error::Config(format!(
                "The logins set aside by earlier refreshes could not be read, so whether Account-{num} has a newer \
                 login waiting cannot be told. Nothing was changed. Retry once they are readable again, or see \
                 `cswap unclaimed`."
            )))
        }
        Err(refresh::AdoptError::WriteFailed) => {
            return Err(Error::Config(format!(
                "A login set aside for Account-{num} by an earlier refresh could not be saved to it. Nothing was \
                 changed. Fix the storage failure, then retry."
            )))
        }
    }
    Ok(SlotData {
        credentials,
        config: app.read_config_backup(num, &email),
        record: roster.account(num).cloned().unwrap_or_default(),
        email,
        org,
    })
}

/// Clear a slot key completely, including its session profile's credential.
fn clear_slot_key(app: &App, num: &str, email: &str) -> Result<()> {
    app.store.delete_backup_strict(num, email)?;
    app.delete_config_backup(num, email);
    Ok(())
}

fn write_slot(app: &App, num: &str, data: &SlotData) -> Result<()> {
    if !data.credentials.is_empty() {
        app.store.write_backup(num, &data.email, &data.credentials)?;
        // The key's history stops belonging to its account: recovery must
        // never resurrect a displaced generation onto the new owner.
        app.store.delete_previous_backup(num, &data.email);
    }
    if !data.config.is_empty() {
        app.write_config_backup(num, &data.email, &data.config)?;
    }
    Ok(())
}

/// Move a session profile directory with its account. The profile's
/// Keychain item is named after its path, so the credential is dropped and
/// the next `cswap run` re-seeds it; history and settings links survive.
fn relocate_session(app: &App, from: &str, to: &str, email: &str) {
    let old = session::session_dir(&app.paths, from, email);
    if !old.is_dir() {
        return;
    }
    let _ = session::invalidate_session_credentials(&app.store, &old);
    let new = session::session_dir(&app.paths, to, email);
    if new.exists() {
        session::delete_session_profile(&app.store, &new);
    }
    if let Err(e) = std::fs::rename(&old, &new) {
        log::warn(format!("Could not move session profile {} → {}: {e}", old.display(), new.display()));
    }
}

/// Exchange two slots' stored logins and records. Auto-switch quarantine
/// entries key on the slot number and are not moved here: the engine's
/// next pass carries each bar to the slot its account moved to. It releases
/// a bar when no slot, or more than one, can be named as its account's (a
/// dead account is then caught again by freshen-before-activate), or when
/// the stored login has been replaced (for an identity conflict, by one of
/// the slot's own account).
fn swap_locked(app: &App, roster: &mut Roster, a: &str, b: &str) -> Result<()> {
    // Adoption may update a profile. Check both slots before touching either.
    for num in [a, b] {
        session::ensure_no_live_session(&app.paths, num, &roster.email(num), "swap")?;
        refresh::ensure_no_refresh_in_flight(app, num, "swap")?;
    }
    // Capture what exited sessions rotated before the backups move.
    let da = read_slot(app, roster, a, "swap")?;
    let db = read_slot(app, roster, b, "swap")?;
    let restore = |app: &App| {
        let _ = clear_slot_key(app, a, &db.email);
        let _ = clear_slot_key(app, b, &da.email);
        let _ = write_slot(app, a, &da);
        let _ = write_slot(app, b, &db);
    };
    let result = (|| -> Result<()> {
        clear_slot_key(app, a, &da.email)?;
        clear_slot_key(app, b, &db.email)?;
        write_slot(app, b, &da)?;
        write_slot(app, a, &db)?;
        Ok(())
    })();
    if let Err(e) = result {
        restore(app);
        return Err(Error::Switch(format!("Swap failed and was rolled back: {e}")));
    }
    // Session profiles follow their accounts. Staged through a temporary
    // name when both accounts share an email slug.
    let tmp = format!("swap-{}", std::process::id());
    relocate_session(app, a, &tmp, &da.email);
    relocate_session(app, b, a, &db.email);
    relocate_session(app, &tmp, b, &da.email);
    roster.accounts_mut().insert(a.to_string(), Value::Object(db.record.clone()));
    roster.accounts_mut().insert(b.to_string(), Value::Object(da.record.clone()));
    let (na, nb) = (a.parse::<i64>().ok(), b.parse::<i64>().ok());
    match roster.active_number() {
        Some(active) if Some(active) == na => nb.into_iter().for_each(|n| roster.set_active(n)),
        Some(active) if Some(active) == nb => na.into_iter().for_each(|n| roster.set_active(n)),
        _ => {}
    }
    app.save_roster(roster)?;
    let _ = (da.org, db.org);
    Ok(())
}

/// After the swap: `a` now holds what `b` held. Wording shared with the
/// Python tool, whose token ledger reads these lines.
fn log_swapped(roster: &Roster, a: &str, b: &str) {
    log::info(format!("Swapped slots: {a} ({}) <-> {b} ({})", roster.email(b), roster.email(a)));
}

fn print_swapped(roster: &Roster, a: &str, b: &str) {
    crate::out!("{} Account {a} and Account {b}:", accent("Swapped"));
    let mut slots = [a.to_string(), b.to_string()];
    slots.sort_by_key(|s| s.parse::<i64>().unwrap_or(0));
    for slot in slots {
        crate::out!("  {slot}: {}", roster.email(&slot));
    }
}

/// `cswap swap A B`: exchange two accounts' slot numbers.
pub fn swap_accounts(app: &App, first: &str, second: &str) -> Result<()> {
    app.refuse_session_shell()?;
    let (_lock, mut roster) = lock_roster(app)?;
    let a = roster.resolve_existing(first)?;
    let b = roster.resolve_existing(second)?;
    if a == b {
        return Err(Error::Validation("Cannot swap an account with itself".into()));
    }
    swap_locked(app, &mut roster, &a, &b)?;
    log_swapped(&roster, &a, &b);
    print_swapped(&roster, &a, &b);
    Ok(())
}

/// `cswap move A SLOT`: assign an account to a slot, swapping if it is taken.
pub fn move_account(app: &App, account: &str, target: &str) -> Result<()> {
    app.refuse_session_shell()?;
    let target_num: i64 = target
        .trim()
        .parse()
        .ok()
        .filter(|n| *n >= 1 && target.trim().chars().all(|c| c.is_ascii_digit()))
        .ok_or_else(|| {
            Error::Validation(format!(
                "Target slot must be a positive slot number, got: '{target}' (use `swap` to trade two \
                 accounts by identifier)"
            ))
        })?;
    let (_lock, mut roster) = lock_roster(app)?;
    let source = roster.resolve_existing(account)?;
    let highest = roster.numbers().iter().filter_map(|n| n.parse::<i64>().ok()).max().unwrap_or(0);
    let cap = highest.max(99);
    if target_num > cap {
        return Err(Error::Validation(format!(
            "Target slot {target_num} is out of range (1-{cap}): new accounts are numbered from the \
             highest slot, so a large target would inflate future account numbers"
        )));
    }
    let target = target_num.to_string();
    let email = roster.email(&source);
    if source == target {
        crate::out!("{} slot {target}: {email}", dimmed("Already in"));
        return Ok(());
    }
    if roster.has(&target) {
        swap_locked(app, &mut roster, &source, &target)?;
        log_swapped(&roster, &source, &target);
        print_swapped(&roster, &source, &target);
        return Ok(());
    }
    let data = read_slot(app, &roster, &source, "move")?;
    if let Err(e) = write_slot(app, &target, &data) {
        let _ = clear_slot_key(app, &target, &data.email);
        return Err(Error::Switch(format!("Move failed and was rolled back: {e}")));
    }
    if let Err(e) = clear_slot_key(app, &source, &data.email) {
        log::warn(format!("Moved account {source} → {target}, but its old key could not be cleared: {e}"));
    }
    relocate_session(app, &source, &target, &data.email);
    roster.accounts_mut().remove(&source);
    roster.accounts_mut().insert(target.clone(), Value::Object(data.record));
    if let Ok(n) = source.parse::<i64>() {
        roster.remove_from_sequence(n);
        if roster.active_number() == Some(n) {
            roster.set_active(target_num);
        }
    }
    roster.add_to_sequence(target_num);
    app.save_roster(&mut roster)?;
    // Wording shared with the Python tool: `cswap tokens` reads these lines
    // to know when slot numbers changed hands.
    log::info(format!("Moved slot: {source} ({email}) -> {target}"));
    crate::out!("{} {email} to slot {target}", accent("Moved"));
    Ok(())
}

// -- unclaimed --------------------------------------------------------------------

/// `cswap unclaimed [--purge ID]`: list or drop stashed credential entries.
pub fn unclaimed(app: &App, purge: Option<&str>) -> Result<()> {
    let entries = app.store.list_unclaimed();
    if let Some(id) = purge {
        if !entries.contains_key(id) {
            return Err(Error::Validation(format!("no unclaimed entry {id}")));
        }
        app.store.remove_unclaimed(id)?;
        crate::out!("{} {id}", accent("Purged"));
        return Ok(());
    }
    if entries.is_empty() {
        crate::out!("{}", dimmed("No unclaimed credential entries"));
        return Ok(());
    }
    let mut ids: Vec<&String> = entries.keys().collect();
    ids.sort();
    for id in ids {
        let row = entries[id].as_object();
        let slot = row.and_then(|r| r.get("configSlot")).and_then(Value::as_str).unwrap_or("?");
        let reason = row.and_then(|r| r.get("reason")).and_then(Value::as_str).unwrap_or("orphaned (no manifest row)");
        crate::out!("{id}  slot {slot}  {reason}");
    }
    Ok(())
}

// -- purge ------------------------------------------------------------------------

/// `cswap purge`: remove all cswap data. Never touches Claude Code's own
/// login.
pub fn purge(app: &App, assume_yes: bool) -> Result<()> {
    app.refuse_session_shell()?;
    let session_dirs = session::all_session_dirs(&app.paths);
    let mut live = Vec::new();
    let mut unreadable = Vec::new();
    for dir in &session_dirs {
        let (sessions, bad) = session::scan_live_sessions(dir);
        let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if !sessions.is_empty() {
            let pids: Vec<String> = sessions.iter().map(|s| s.pid.to_string()).collect();
            live.push(format!("{name} (PID {})", pids.join(", ")));
        } else if bad > 0 {
            unreadable.push(format!("{name} ({bad} record(s))"));
        }
    }
    if !live.is_empty() {
        return Err(Error::Session(format!(
            "Live session-mode Claude instance(s) found: {}. Exit them first, then retry purge.",
            live.join("; ")
        )));
    }
    if !unreadable.is_empty() {
        return Err(Error::Session(format!(
            "Session records that could not be read: {}. Whether a Claude instance is live cannot be \
             determined, and purging would pull a live profile out from under it. Repair or remove \
             them, then retry purge.",
            unreadable.join("; ")
        )));
    }
    // The same for Claude Desktop windows opened with `cswap desktop`: their
    // data folders sit in the data directory.
    desktop::ensure_none_open(&app.paths)?;
    let desktop_dirs = desktop::folder_names(&app.paths);
    let legacy = paths::legacy_backup_root();
    let legacy_distinct = legacy != app.paths.root && legacy.exists();
    style::warning("This will remove ALL cswap / claude-swap data from your system:");
    crate::out!("  - Backup directory: {}", app.paths.root.display());
    if legacy_distinct {
        crate::out!("  - Legacy backup directory: {}", legacy.display());
    }
    if app.platform.is_macos() {
        crate::out!("  - All stored account credentials (macOS Keychain and/or files)");
    } else {
        crate::out!("  - All stored account credential files");
    }
    if !session_dirs.is_empty() {
        crate::out!("  - All session profiles and their Keychain entries");
    }
    if !desktop_dirs.is_empty() {
        crate::out!(
            "  - Claude Desktop folders (each window's sign-in and its list of conversations): {}",
            desktop_dirs.join(", ")
        );
    }
    crate::out!();
    crate::out!("{}", dimmed("Note: This does NOT affect your current Claude Code login."));
    crate::out!();
    if !assume_yes {
        let answer = style::prompt("Are you sure you want to purge all data? [y/N] ").unwrap_or_default();
        if !answer.eq_ignore_ascii_case("y") {
            crate::out!("{}", dimmed("Cancelled"));
            return Ok(());
        }
    }
    // Window starts wait from this last look for an open window until the
    // data directory is gone: one started in between would have its folder
    // deleted under it. A window opened while the question waited stops the
    // purge here, before anything is deleted.
    let starts_held = desktop::starts_held()?;
    desktop::ensure_none_open(&app.paths)?;
    let mut removed: Vec<String> = Vec::new();
    if let Ok(Some(roster)) = app.roster() {
        for num in roster.numbers() {
            let email = roster.email(&num);
            for n in [num.as_str(), "None"] {
                let enc = app.paths.enc_backup(n, &email);
                if enc.exists() && std::fs::remove_file(&enc).is_ok() {
                    removed.push(format!(
                        "Credential file: {}",
                        enc.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()
                    ));
                }
            }
            if app.platform.is_macos() {
                app.store.purge_keychain_items(&num, &email);
                removed.push(format!("Credential: {SECURITY_SERVICE} account-{num}-{email}"));
            }
        }
    }
    if !session_dirs.is_empty() {
        let mut names = Vec::new();
        for dir in &session_dirs {
            app.store.delete_profile_keychain_entry(&dir.display().to_string());
            names.push(dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
        }
        removed.push(format!("Session profiles: {}", names.join(", ")));
    }
    if app.paths.root.exists() && std::fs::remove_dir_all(&app.paths.root).is_ok() {
        removed.push(format!("Directory: {}", app.paths.root.display()));
    }
    drop(starts_held);
    if legacy_distinct && std::fs::remove_dir_all(&legacy).is_ok() {
        removed.push(format!("Legacy directory: {}", legacy.display()));
    }
    if removed.is_empty() {
        crate::out!("\n{}", dimmed("No cswap data found to remove."));
    } else {
        crate::out!("\n{}", accent("Removed:"));
        for item in removed {
            crate::out!("  {} {item}", dimmed("-"));
        }
    }
    crate::out!("\n{}", accent("Purge complete."));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap as StdHashMap;

    fn test_app(dir: &std::path::Path) -> App {
        let paths = crate::paths::DataPaths::new(dir.join("data"));
        App {
            platform: crate::platform::Platform::Linux,
            store: crate::store::CredentialStore::new(
                crate::platform::Platform::Linux,
                paths.clone(),
                Box::new(crate::keychain::DirKeychain::new(&dir.join("kc"))),
            ),
            usage: crate::usage_store::UsageStore::new(&paths.cache_dir),
            settings: crate::settings::Settings::load(&paths.root),
            paths,
            verdicts: std::sync::Mutex::new(StdHashMap::new()),
            session_login_looks: std::sync::Mutex::new(StdHashMap::new()),
            ignored_logins: Default::default(),
            snapshot_cache: Default::default(),
        }
    }

    fn login(token: &str) -> String {
        json!({"claudeAiOauth": {"accessToken": format!("at-{token}"), "refreshToken": format!("rt-{token}"), "expiresAt": 9999999999000i64}})
            .to_string()
    }

    fn store_record(email: &str, org: &str) -> Object {
        let mut record = Object::new();
        record.insert("email".into(), json!(email));
        record.insert("uuid".into(), json!(""));
        record.insert("organizationUuid".into(), json!(org));
        record.insert("organizationName".into(), json!(""));
        record.insert("added".into(), json!(timefmt::timestamp()));
        record
    }

    fn managing(app: &App, slots: &[(&str, &str, &str, &str)]) -> Roster {
        // (num, token, email, org): seed roster rows and backups.
        app.setup_directories().unwrap();
        let mut roster = Roster::empty();
        for (num, token, email, org) in slots {
            roster.accounts_mut().insert(
                num.to_string(),
                json!({"email": email, "uuid": "", "organizationUuid": org, "organizationName": ""}),
            );
            app.write_account_credentials(num, email, &login(token)).unwrap();
            app.write_config_backup(num, email, "{}").unwrap();
        }
        let seq: Vec<i64> = slots.iter().filter_map(|(n, ..)| n.parse().ok()).collect();
        roster.set_sequence(seq);
        app.save_roster(&mut roster).unwrap();
        roster
    }

    fn access(app: &App, num: &str, email: &str) -> String {
        creds::extract_access_token(&app.store.read_backup(num, email)).unwrap_or_default()
    }

    #[test]
    fn an_occupant_that_differs_only_in_letter_case_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let mut roster = managing(&app, &[("1", "a", "a@x.com", ""), ("2", "b", "B@x.com", "")]);
        let err = store_slot(
            &app,
            &mut roster,
            "2",
            store_record("b@x.com", ""),
            &login("c"),
            "{}",
            Some(("B@x.com".to_string(), String::new())),
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("only in letter case"), "{err}");
        // Nothing was changed.
        assert_eq!(access(&app, "2", "B@x.com"), "at-b");
        let on_disk = app.roster().unwrap().unwrap();
        assert_eq!(on_disk.email("2"), "B@x.com");
    }

    #[test]
    fn a_successful_move_empties_the_old_slot_and_the_occupants_files() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let mut roster = managing(&app, &[("1", "a", "a@x.com", ""), ("2", "b", "b@x.com", "")]);
        store_slot(
            &app,
            &mut roster,
            "2",
            store_record("a@x.com", ""),
            &login("a2"),
            "{}",
            Some(("b@x.com".to_string(), String::new())),
            Some("1".to_string()),
        )
        .unwrap();
        let on_disk = app.roster().unwrap().unwrap();
        assert!(!on_disk.has("1"));
        assert_eq!(on_disk.email("2"), "a@x.com");
        assert_eq!(on_disk.sequence(), vec![2]);
        assert_eq!(access(&app, "2", "a@x.com"), "at-a2");
        assert_eq!(app.store.read_backup("1", "a@x.com"), "");
        assert_eq!(app.store.read_backup("2", "b@x.com"), "");
    }

    #[test]
    fn nothing_of_a_same_email_occupant_stays_under_the_new_login() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let mut roster = managing(&app, &[("1", "a", "a@x.com", ""), ("2", "b", "a@x.com", "org-two")]);
        let profile = session::session_dir(&app.paths, "2", "a@x.com");
        std::fs::create_dir_all(&profile).unwrap();
        store_slot(
            &app,
            &mut roster,
            "2",
            store_record("a@x.com", ""),
            &login("a2"),
            "{}",
            Some(("a@x.com".to_string(), "org-two".to_string())),
            Some("1".to_string()),
        )
        .unwrap();
        assert_eq!(access(&app, "2", "a@x.com"), "at-a2");
        assert_eq!(app.store.read_previous_backup("2", "a@x.com"), "");
        assert!(!profile.exists());
        assert_eq!(app.read_config_backup("1", "a@x.com"), "");
    }

    #[test]
    fn a_same_email_occupant_with_an_undecodable_config_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let mut roster = managing(&app, &[("1", "a", "a@x.com", ""), ("2", "b", "a@x.com", "org-two")]);
        let path = app.paths.config_backup("2", "a@x.com");
        std::fs::write(&path, [0xffu8]).unwrap();
        let err = store_slot(
            &app,
            &mut roster,
            "2",
            store_record("a@x.com", ""),
            &login("a2"),
            "{}",
            Some(("a@x.com".to_string(), "org-two".to_string())),
            Some("1".to_string()),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("could not be read"), "{err}");
        assert_eq!(access(&app, "2", "a@x.com"), "at-b");
        assert_eq!(std::fs::read(&path).unwrap(), vec![0xffu8]);
    }

    #[test]
    fn an_undecodable_leftover_config_does_not_stop_an_add() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let mut roster = managing(&app, &[("1", "a", "a@x.com", ""), ("2", "b", "b@x.com", "")]);
        std::fs::create_dir_all(&app.paths.configs_dir).unwrap();
        std::fs::write(app.paths.config_backup("5", "c@x.com"), [0xffu8]).unwrap();
        store_slot(&app, &mut roster, "5", store_record("c@x.com", ""), &login("c"), "{}", None, None).unwrap();
        assert_eq!(access(&app, "5", "c@x.com"), "at-c");
    }

    #[test]
    fn restore_puts_the_previous_login_back_or_leaves_an_unread_one() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let _roster = managing(&app, &[("2", "b", "a@x.com", "org-two")]);
        let previous = app.store.read_backup("2", "a@x.com");
        // A failed add overwrote the key; restore puts the occupant back.
        app.write_account_credentials("2", "a@x.com", &login("a2")).unwrap();
        app.write_config_backup("2", "a@x.com", "{\"new\":1}").unwrap();
        restore_slot_key(&app, "2", "a@x.com", &previous, false, "{}", true);
        assert_eq!(access(&app, "2", "a@x.com"), "at-b");

        // Unreadable before the add: the new login stays, the config is removed.
        app.write_account_credentials("2", "a@x.com", &login("a2")).unwrap();
        app.write_config_backup("2", "a@x.com", "{\"new\":1}").unwrap();
        restore_slot_key(&app, "2", "a@x.com", "", true, "", false);
        assert_eq!(access(&app, "2", "a@x.com"), "at-a2");
        assert_eq!(app.read_config_backup("2", "a@x.com"), "");
    }

    fn roster_with(records: &[(&str, Value)]) -> Roster {
        let mut roster = Roster::empty();
        for (num, record) in records {
            roster.accounts_mut().insert(num.to_string(), record.clone());
        }
        roster
    }

    fn record(email: &str, org: &str, uuid: &str) -> Value {
        json!({"email": email, "organizationUuid": org, "uuid": uuid, "organizationName": ""})
    }

    #[test]
    fn a_slot_that_still_holds_what_it_did_is_no_refusal() {
        let then = roster_with(&[("2", record("b@x.com", "", "uuid-2"))]);
        // Unchanged, and a uuid filled in since on either side.
        assert!(reject_changed_slot(Some(&then), &then, "2").is_ok());
        let backfilled = roster_with(&[("2", record("b@x.com", "", ""))]);
        assert!(reject_changed_slot(Some(&backfilled), &then, "2").is_ok());
        assert!(reject_changed_slot(Some(&then), &backfilled, "2").is_ok());
        // Empty then, empty now (and no list at all then).
        assert!(reject_changed_slot(None, &Roster::empty(), "5").is_ok());
    }

    #[test]
    fn a_slot_swapped_emptied_or_filled_since_is_refused() {
        let then = roster_with(&[("2", record("b@x.com", "", "uuid-2"))]);
        let swapped = roster_with(&[("2", record("c@x.com", "", "uuid-3"))]);
        let err = reject_changed_slot(Some(&then), &swapped, "2").unwrap_err().to_string();
        assert!(err.contains("Slot 2 now holds c@x.com"), "{err}");
        assert!(err.contains("This command changed nothing"), "{err}");

        let err = reject_changed_slot(Some(&then), &Roster::empty(), "2").unwrap_err().to_string();
        assert!(err.contains("Slot 2 now holds no account"), "{err}");

        let err = reject_changed_slot(None, &then, "2").unwrap_err().to_string();
        assert!(err.contains("it held no account"), "{err}");

        // Same email and org, another account under them: the id tells apart.
        let other_uuid = roster_with(&[("2", record("b@x.com", "", "uuid-9"))]);
        let err = reject_changed_slot(Some(&then), &other_uuid, "2").unwrap_err().to_string();
        assert!(err.contains("(account id uuid-9)"), "{err}");

        // Same email, another organization with the same name: its id does.
        let other_org = roster_with(&[("2", record("b@x.com", "org-9", "uuid-2"))]);
        let err = reject_changed_slot(Some(&then), &other_org, "2").unwrap_err().to_string();
        assert!(err.contains("(organization id org-9)"), "{err}");
    }
}
