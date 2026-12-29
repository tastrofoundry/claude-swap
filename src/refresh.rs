//! Spending refresh tokens safely.
//!
//! A refresh token is single-use: the server retires it the moment it
//! issues the successor. So a refresh is never a casual retry. It is a
//! coordinated transition in which exactly one party spends the grant and
//! the successor is persisted (or, failing that, preserved in the stash)
//! before anything else happens. Two rules follow:
//!
//! - **Inactive slots** refresh only through [`consume_backup_grant`], under
//!   a per-slot lock, with a compare-and-swap on the lineage fingerprint so a
//!   concurrent writer is never overwritten.
//! - **The active login** is refreshed only when it is expired or the server
//!   refused it, and only while holding Claude Code's own credential locks,
//!   so cswap and a running Claude Code never both spend the same grant.

use serde_json::{json, Value};

use crate::app::App;
use crate::creds;
use crate::jsonio::Object;
use crate::lock::{self, FileLock};
use crate::log;
use crate::oauth::{self, RefreshOutcome};
use crate::roster::Roster;
use crate::session;

fn fp(credentials: &str) -> Option<String> {
    creds::credential_fingerprint(credentials)
}

fn fp19(fingerprint: &Option<String>) -> String {
    fingerprint.as_deref().unwrap_or("").chars().take(19).collect()
}

fn has_both_tokens(credentials: &str) -> bool {
    creds::extract_access_token(credentials).is_some() && creds::extract_refresh_token(credentials).is_some()
}

fn consume_lock_path(app: &App, num: &str) -> std::path::PathBuf {
    app.paths.credentials_dir.join(format!(".consume-{num}.lock"))
}

fn consume_lock(app: &App, num: &str) -> Option<FileLock> {
    FileLock::acquire(&consume_lock_path(app, num)).ok()
}

/// Refuse to renumber a slot while its stored login is being refreshed.
///
/// The consume gate saves its successor under the slot number it started
/// with, behind a compare-and-swap on that slot's stored lineage. A swap or
/// move landing in between would leave the successor set aside under the old
/// number, where nothing adopts it, and the account's new slot holding a
/// spent refresh token.
///
/// One try is enough, and waiting would deadlock: a refresh holds this lock
/// from before it reads the stored login until it has handled the reply, and
/// reads under cswap's lock, which the caller holds. So a free lock here
/// means a refresh starting now reads the slot only after the relocation.
pub fn ensure_no_refresh_in_flight(app: &App, num: &str, action: &str) -> crate::error::Result<()> {
    use crate::error::Error;
    match FileLock::acquire_timeout(&consume_lock_path(app, num), std::time::Duration::ZERO) {
        Ok(Some(_released_at_once)) => Ok(()),
        Ok(None) => Err(Error::Lock(format!(
            "Account-{num}'s stored login is being refreshed right now. Nothing was changed; retry {action} in a \
             moment."
        ))),
        Err(e) => {
            let detail = match &e {
                Error::Io(io) => io.to_string(),
                other => other.to_string(),
            };
            Err(Error::Config(format!(
                "Account-{num}'s refresh lock could not be opened ({detail}), so whether its stored login is being \
                 refreshed cannot be told. Nothing was changed."
            )))
        }
    }
}

/// Preserve a successor that could not be stored. Returns whether the stash
/// write succeeded.
fn stash_successor(app: &App, num: &str, successor: &str, reason: &str, consumed_fp: &Option<String>) -> bool {
    let mut context = Object::new();
    context.insert("reason".into(), json!(reason));
    context.insert("configSlot".into(), json!(num));
    context.insert("consumedFp".into(), json!(consumed_fp));
    context.insert("fingerprint".into(), json!(fp(successor)));
    match app.store.write_unclaimed(successor, context) {
        Ok(id) => {
            log::warn(format!("Refresh for account {num} could not be stored ({reason}); successor stashed as {id}"));
            true
        }
        Err(e) => {
            log::error(format!(
                "Refresh for account {num} could not be stored ({reason}) NOR stashed ({e}); the \
                 successor is lost and the slot will need a new login"
            ));
            false
        }
    }
}

/// Why a stashed successor could not be adopted. The distinction is the
/// remedy: an unreadable stash wants the Keychain unlocked or the file
/// fixed, a failed write-back wants the storage failure fixed — and the
/// successor stays stashed either way.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AdoptError {
    Unreadable,
    WriteFailed,
}

/// Adopt a successor a previous pass spent a grant for but could not store.
/// On error the caller must not POST (or move the slot), since the stashed
/// bytes may be the only copy of the live generation. The caller holds
/// cswap's lock.
pub fn adopt_stashed_successor(app: &App, num: &str, email: &str, current: &mut String) -> Result<(), AdoptError> {
    if current.is_empty() {
        // An empty backup names no generation a stashed login could follow.
        return Ok(());
    }
    let entries = app.store.list_unclaimed_strict().map_err(|_| AdoptError::Unreadable)?;
    for (id, row) in &entries {
        let Some(row) = row.as_object() else { continue };
        if row.get("configSlot").and_then(Value::as_str) != Some(num) {
            continue;
        }
        let reason = row.get("reason").and_then(Value::as_str).unwrap_or("");
        if !reason.starts_with("consume-gate-") {
            continue;
        }
        let consumed = row.get("consumedFp").and_then(Value::as_str);
        if consumed.is_some() && consumed == fp(current).as_deref() {
            let bytes = match app.store.read_unclaimed_strict(id) {
                Ok(bytes) => bytes,
                Err(_) => return Err(AdoptError::Unreadable),
            };
            if bytes.is_empty() {
                // A row whose bytes are gone can never be adopted.
                let _ = app.store.remove_unclaimed(id);
                continue;
            }
            if app.write_account_credentials(num, email, &bytes).is_err() {
                return Err(AdoptError::WriteFailed);
            }
            let _ = app.store.remove_unclaimed(id);
            log::info(format!("Adopted account {num}'s stashed successor {id} into its backup"));
            *current = bytes;
        } else if reason == "consume-gate-cas-conflict" {
            // Superseded: the store moved on past the generation it followed.
            let _ = app.store.remove_unclaimed(id);
        }
    }
    Ok(())
}

/// Refresh an inactive slot's stored credential.
///
/// `snapshot` is the credential the caller read; the gate re-reads the
/// backup under its lock and refreshes whatever is current. On success the
/// returned credentials are the ones now stored.
pub fn consume_backup_grant(app: &App, num: &str, email: &str, snapshot: &str) -> RefreshOutcome {
    // With a secure-storage override the live store this process sees is not
    // the one Claude Code refreshes, so "does the live login hold this
    // grant" cannot be answered.
    if std::env::var_os("CLAUDE_SECURESTORAGE_CONFIG_DIR").is_some() {
        return RefreshOutcome::failed("store-unmirrored");
    }
    let Some(_consume) = consume_lock(app, num) else {
        return RefreshOutcome::failed("consume-busy");
    };

    // Local reads under cswap's lock; never the POST.
    let (refresh_input, consumed_fp, condemned) = {
        let Ok(_lock) = FileLock::acquire(&app.paths.lock_file) else {
            return RefreshOutcome::failed("transient");
        };
        let (mut current, unreadable) = app.store.read_backup_ex(num, email);
        if unreadable {
            return RefreshOutcome::failed("transient");
        }
        match adopt_stashed_successor(app, num, email, &mut current) {
            Ok(()) => {}
            Err(AdoptError::Unreadable) => return RefreshOutcome::failed("stash-unreadable"),
            // Distinct from the read failure above: the successor IS
            // readable, it just could not be written back to the store. A
            // keychain-unlock remedy would be the wrong advice here.
            Err(AdoptError::WriteFailed) => return RefreshOutcome::failed("stash-write-failed"),
        }
        if current.is_empty() {
            return RefreshOutcome::failed("transient"); // slot removed meanwhile
        }
        let Ok(roster) = app.roster_required() else { return RefreshOutcome::failed("transient") };
        if roster.email(num) != email {
            return RefreshOutcome::failed("wrong-account");
        }
        let fits = |login: &str| {
            creds::login_account_ids(login).is_none_or(|(id, org)| roster.login_ids_fit(num, &id, &org) != Some(false))
        };
        let mut input = current.clone();
        // An exited session may have rotated past the backup: its profile
        // then holds the live generation.
        let dir = session::session_dir(&app.paths, num, email);
        if dir.is_dir() && session::quiescent(&dir) && !session::is_session_stale(&dir) {
            if let Some(profile) = session::read_session_credentials(&app.store, &dir) {
                let identity_ok = session::read_session_identity(&dir)
                    .is_some_and(|(e, org)| e == email && org == roster.org_uuid(num))
                    && fits(&profile);
                let newer = creds::access_token_expires_at_ms(&profile).unwrap_or(0)
                    > creds::access_token_expires_at_ms(&current).unwrap_or(0);
                if identity_ok && has_both_tokens(&profile) && fp(&profile) != fp(&current) && newer {
                    if app.write_account_credentials(num, email, &profile).is_err() {
                        return RefreshOutcome::failed("transient");
                    }
                    input = profile;
                }
            }
        }
        if !fits(&input) {
            return RefreshOutcome::failed("wrong-account");
        }
        let consumed = fp(&input);
        // A lineage an identity lookup in this process already confirmed is
        // another account's is never spent: spending it would log that
        // account out to renew a login this slot must not hold.
        let condemned = app.confirmed_foreign(&roster, num, email, &App::fp(&input));
        (input, consumed, condemned)
    };

    // Someone already refreshed since the caller's read: use that, no POST.
    let input_token = creds::extract_access_token(&refresh_input);
    let snapshot_token = creds::extract_access_token(snapshot);
    if input_token.is_some()
        && snapshot_token.is_some()
        && input_token != snapshot_token
        && !creds::is_access_token_expired(&refresh_input)
    {
        return RefreshOutcome { credentials: Some(refresh_input), consumed_fp, ..Default::default() };
    }

    // If Claude Code's live login holds this same grant, Claude Code renews
    // it; spending it here would log the user out.
    let live = app.store.read_active();
    match &live.value {
        None => return RefreshOutcome::failed("transient"),
        Some(_) if live.keychain_unavailable || live.degraded => return RefreshOutcome::failed("transient"),
        Some(value) if !value.is_empty() && fp(value) == consumed_fp => {
            return RefreshOutcome { error: Some("live-login".into()), consumed_fp, ..Default::default() };
        }
        _ => {}
    }

    if condemned {
        return RefreshOutcome { error: Some("foreign-lineage".into()), consumed_fp, ..Default::default() };
    }

    log::info(format!("Refresh starting for account {num} ({}).", fp19(&consumed_fp)));
    let mut outcome = oauth::refresh(&refresh_input, oauth::GATE_REFRESH_TIMEOUT, Some(num));
    outcome.consumed_fp = consumed_fp.clone();
    let Some(successor) = outcome.credentials.clone() else {
        return outcome;
    };

    // Persist with a compare-and-swap on the lineage: never overwrite a
    // store that moved while the POST was in flight.
    let reason: Option<&str> = match FileLock::acquire(&app.paths.lock_file) {
        Err(_) => Some("consume-gate-persist-lock-failed"),
        Ok(_lock) => {
            let (stored, unreadable) = app.store.read_backup_ex(num, email);
            if unreadable {
                Some("consume-gate-store-unreadable")
            } else if stored.is_empty() {
                Some("consume-gate-slot-removed")
            } else if fp(&stored) != consumed_fp {
                outcome.credentials = Some(stored);
                Some("consume-gate-cas-conflict")
            } else {
                match app.write_account_credentials(num, email, &successor) {
                    Ok(()) => {
                        log::info(format!(
                            "Refresh for account {num} saved its successor ({}).",
                            fp19(&fp(&successor))
                        ));
                        None
                    }
                    Err(_) => Some("consume-gate-persist-failed"),
                }
            }
        }
    };
    let slot_took_successor = reason.is_none();
    if let Some(reason) = reason {
        let mut stashed = stash_successor(app, num, &successor, reason, &consumed_fp);
        if !stashed {
            // Neither the slot nor the stash holds the successor: set it
            // aside once more on the way out before giving up on it. The
            // grant is spent either way, so losing these bytes strands the
            // account.
            stashed = stash_successor(app, num, &successor, "consume-gate-interrupted", &consumed_fp);
            if !stashed {
                log::error(format!(
                    "Account {num}'s consumed successor could not be stashed. Run `cswap login {num}` if the slot \
                     strikes."
                ));
            }
        }
        let storage_failed = matches!(
            reason,
            "consume-gate-persist-failed" | "consume-gate-persist-lock-failed" | "consume-gate-store-unreadable"
        );
        if storage_failed || !stashed {
            outcome.error = Some("transient".into());
            outcome.stashed = stashed;
        }
    }
    if !slot_took_successor {
        mark_profile_spent(app, num, email, &successor, &consumed_fp);
    }
    outcome
}

/// The slot missed its successor, and `cswap run` checks a session profile
/// for reuse before the gate that would adopt the set-aside login. A
/// quiescent profile still holding the grant this refresh just spent must
/// not pass that check, so it is marked stale; a mark that cannot be
/// written is an error worth shouting about, since nothing else keeps the
/// next launch off the spent token.
fn mark_profile_spent(app: &App, num: &str, email: &str, successor: &str, consumed_fp: &Option<String>) {
    if fp(successor) == *consumed_fp {
        return; // no newer generation was issued; the profile's grant is unspent
    }
    let dir = session::session_dir(&app.paths, num, email);
    if !dir.is_dir() || !session::quiescent(&dir) {
        return;
    }
    // Strict, as everywhere a profile is compared with the backup: an
    // unreadable Keychain item must not let a plaintext seed answer for it.
    let unmarked = match app.store.read_config_dir_credentials(&dir.display().to_string(), true, None) {
        Ok(profile) => fp(&profile) == *consumed_fp && !session::mark_session_stale(&dir),
        Err(_) => true,
    };
    if unmarked {
        log::error(format!(
            "Account {num}'s session profile could not be marked stale; it may be reused on a spent grant."
        ));
    }
}

/// What a locked refresh of the active login produced.
pub enum ActiveRefresh {
    /// A working credential is now in place: fetch with it.
    Working(String),
    /// Nothing could be decided safely this pass.
    Defer,
    /// The live credential provably belongs to another account.
    Foreign,
    /// The refresh failed; `struck_fp` is set when the lineage is dead.
    Error { kind: String, struck_fp: Option<String> },
    /// The successor reached the backup but not the live store. `posted`
    /// says whether this pass sent the refresh POST (false for a plain
    /// backup restore), for the usage store's attempt accounting.
    LiveWriteFailed { posted: bool },
    /// The live store could not be read for certain under the locks, so
    /// nothing was spent.
    KeychainUnavailable,
}

/// Whether the live login is this slot's, asked under the locks before its
/// refresh token is spent. The ids the login carries decide when they can;
/// the account the config names decides only when they settle nothing (a
/// login without ids, an empty or non-OAuth live store, a slot with no
/// recorded uuid). The config alone is not enough: another host can relabel
/// it while this login stays.
fn live_login_is_slots(app: &App, live: &str, num: &str, email: &str, org_uuid: &str) -> bool {
    if let Some((account, org)) = creds::login_account_ids(live) {
        // A fresh read: the pass's roster may predate a swap or move.
        if let Ok(Some(roster)) = app.roster() {
            if let Some(owner) = roster.slot_for_login_ids(&account, &org) {
                return owner == num;
            }
            if roster.login_ids_fit(num, &account, &org) == Some(false) {
                return false;
            }
        }
    }
    app.live_identity_matches(email, org_uuid)
}

/// Refresh the active login under Claude Code's credential locks.
///
/// `seen` is the live credential the caller read. `force` means the server
/// already refused that access token, so an unexpired backup is not enough.
pub fn refresh_active(
    app: &App,
    roster: &Roster,
    num: &str,
    email: &str,
    org_uuid: &str,
    seen: &str,
    force: bool,
) -> ActiveRefresh {
    if std::env::var_os("CLAUDE_SECURESTORAGE_CONFIG_DIR").is_some() {
        return ActiveRefresh::Error { kind: "store-unmirrored".into(), struck_fp: None };
    }
    let backup = app.store.read_backup(num, email);
    let backup_usable = has_both_tokens(&backup);
    let attributable = !backup.is_empty() && creds::same_lineage(seen, &backup);
    if !attributable && !backup_usable {
        return ActiveRefresh::Defer;
    }
    // Lock order: slot consume lock, cswap's lock, then Claude Code's.
    let Some(_consume) = consume_lock(app, num) else { return ActiveRefresh::Defer };
    let Ok(_lock) = FileLock::acquire(&app.paths.lock_file) else { return ActiveRefresh::Defer };
    let Ok(_cc) = lock::claude_credentials_lock() else { return ActiveRefresh::Defer };

    let live_read = app.store.read_active();
    if live_read.keychain_unavailable || live_read.degraded {
        // Nothing is spent, even when a fallback file answered: that file
        // can hold the consumed predecessor, agree with the backup, and
        // carry ids that would pass the identity check below.
        return ActiveRefresh::KeychainUnavailable;
    }
    let Some(live) = live_read.value.clone() else { return ActiveRefresh::Defer };
    if !live_login_is_slots(app, &live, num, email, org_uuid) {
        return ActiveRefresh::Defer;
    }
    // Re-read under the lock: another process may have refreshed already.
    let (backup, unreadable) = app.store.read_backup_ex(num, email);
    if unreadable {
        return ActiveRefresh::Defer;
    }
    let backup_usable = has_both_tokens(&backup);
    let verdict_for = |credential: &str| app.verdict(&app.lineage_key(roster, num, email, &App::fp(credential)));

    if live != seen && has_both_tokens(&live) && !creds::is_access_token_expired(&live) {
        // Claude Code refreshed while we waited: adopt, no POST.
        let verdict = verdict_for(&live);
        if verdict == Some(false) {
            return ActiveRefresh::Foreign;
        }
        if verdict == Some(true) || creds::same_lineage(&live, &backup) {
            let _ = app.write_account_credentials(num, email, &live);
        }
        return ActiveRefresh::Working(live);
    }

    let backup_or_seen = || if backup_usable { backup.clone() } else { seen.to_string() };
    let refresh_input: String = if !live.is_empty() && !backup.is_empty() && creds::same_lineage(&live, &backup) {
        if creds::extract_refresh_token(&live).is_some() {
            live.clone()
        } else {
            backup_or_seen()
        }
    } else if live.is_empty() {
        backup_or_seen()
    } else if live == seen {
        // The live blob is on a lineage the backup does not know.
        let newer = creds::extract_refresh_token(&live).is_some()
            && creds::access_token_expires_at_ms(&live).unwrap_or(0)
                > creds::access_token_expires_at_ms(&backup).unwrap_or(0);
        if newer {
            // A newer live credential nobody has attributed to this account
            // is never POSTed: it may be another account's only grant.
            if verdict_for(&live) == Some(true) {
                live.clone()
            } else {
                return ActiveRefresh::Defer;
            }
        } else {
            backup_or_seen()
        }
    } else {
        return ActiveRefresh::Defer; // moved mid-flight
    };

    // The live store is about to receive a login from a different lineage
    // than the one it holds. Those bytes may be the only copy of some
    // account's refresh token, so they are preserved first, and nothing is
    // spent or overwritten if they cannot be.
    if !live.is_empty() && !creds::same_lineage(&live, &refresh_input) {
        let mut context = Object::new();
        context.insert("reason".into(), json!("displaced-live-login"));
        context.insert("configSlot".into(), json!(num));
        context.insert("fingerprint".into(), json!(fp(&live)));
        match app.store.write_unclaimed(&live, context) {
            Ok(id) => log::warn(format!(
                "The live login is not on Account-{num}'s stored lineage; kept a safety copy ({id}) before \
                 replacing it from the stored login"
            )),
            Err(e) => {
                log::warn(format!("Could not preserve the live login before replacing it ({e}); leaving it alone"));
                return ActiveRefresh::Defer;
            }
        }
    }

    let input_is_backup = refresh_input == backup;
    let (working, restore) = if input_is_backup && backup_usable && !creds::is_access_token_expired(&backup) && !force {
        // The backup is still good: restore it over the live store, no POST.
        (backup.clone(), true)
    } else {
        let input_fp = fp(&refresh_input);
        if app.confirmed_foreign(roster, num, email, &App::fp(&refresh_input)) {
            return ActiveRefresh::Error { kind: "foreign-lineage".into(), struck_fp: None };
        }
        log::info(format!("Refresh starting for active account {num} ({}).", fp19(&input_fp)));
        let outcome = oauth::refresh(&refresh_input, oauth::ACTIVE_REFRESH_TIMEOUT, Some(num));
        match (outcome.credentials, outcome.error.as_deref()) {
            (Some(successor), _) => {
                app.set_verdict(app.lineage_key(roster, num, email, &App::fp(&successor)), true);
                (successor, false)
            }
            (None, Some(kind @ ("invalid_grant" | "no_refresh_token"))) => {
                return ActiveRefresh::Error { kind: kind.to_string(), struck_fp: input_fp };
            }
            (None, Some(kind @ "invalid_client")) => {
                return ActiveRefresh::Error { kind: kind.to_string(), struck_fp: None };
            }
            (None, _) => return ActiveRefresh::Error { kind: "refresh-failed".into(), struck_fp: None },
        }
    };

    // Backup first, then the live store. Either may fail alone.
    let mut backup_ok = true;
    if !restore {
        if let Err(e) = app.write_account_credentials(num, email, &working) {
            backup_ok = false;
            log::error(format!("Refreshed active account {num} but could not store its backup: {e}"));
        }
    }
    // Claude Code saves a sign-in under its own storage lock, which this
    // path does not hold, so one can land while the POST is out. The live
    // store is therefore read again, under the config lock that also covers
    // the write, and left alone when it moved to another lineage or cannot
    // be seen for certain. That is only affordable while the successor is
    // safe in the backup: when the backup write failed, the successor of a
    // spent grant has to exist somewhere, so the live store takes it unseen.
    enum LiveStore {
        Written(String),
        WriteFailed,
        Replaced,
        Unseen,
    }
    let outcome = match lock::claude_config_lock() {
        Err(_) => LiveStore::WriteFailed,
        Ok(_cfg) => {
            let mut current = Some(live.clone());
            if backup_ok {
                let second = app.store.read_active();
                current = match second.value {
                    Some(value) if !second.keychain_unavailable && !second.degraded => Some(value),
                    _ => None,
                };
            }
            match current {
                None => LiveStore::Unseen,
                Some(current) if fp(&current) != fp(&live) => LiveStore::Replaced,
                Some(current) => {
                    let to_write = if refresh_input == current {
                        working.clone()
                    } else {
                        // Keep the machine's current MCP state, as the second
                        // read shows it: an MCP sign-in saved meanwhile
                        // changes the bytes but not the lineage.
                        creds::prepare_for_activation(&working, Some(&current))
                    };
                    match app.store.write_active(&to_write) {
                        Ok(()) => LiveStore::Written(to_write),
                        Err(_) => LiveStore::WriteFailed,
                    }
                }
            }
        }
    };
    match outcome {
        LiveStore::Written(written) => ActiveRefresh::Working(written),
        LiveStore::Replaced => {
            log::info(format!(
                "The live login changed while account {num}'s was being renewed; it was left alone and the \
                 renewed login is in the slot's backup."
            ));
            ActiveRefresh::Working(working)
        }
        LiveStore::Unseen => {
            log::warn(format!(
                "The live store could not be read again before account {num}'s renewed login was written to \
                 it; it was left alone and the renewed login is in the slot's backup."
            ));
            ActiveRefresh::LiveWriteFailed { posted: !restore }
        }
        LiveStore::WriteFailed => {
            log::error(format!("Refreshed active account {num} but could not write the live login"));
            ActiveRefresh::LiveWriteFailed { posted: !restore }
        }
    }
}

/// After the server accepted the live credential, bring the backup onto its
/// lineage if Claude Code has rotated past it. Best-effort.
///
/// Position in `~/.claude.json` says which slot is active, but only the API
/// can say whose token the live bytes are, so the identity is checked before
/// the backup is replaced. Returns the ownership verdict when one is known.
pub fn resync_rotated_backup(
    app: &App,
    roster: &Roster,
    num: &str,
    email: &str,
    org_uuid: &str,
    live: &str,
) -> Option<bool> {
    if !has_both_tokens(live) {
        return None;
    }
    let backup = app.store.read_backup(num, email);
    if !backup.is_empty() && creds::same_lineage(live, &backup) {
        return Some(true);
    }
    let key = app.lineage_key(roster, num, email, &App::fp(live));
    let verdict = match app.verdict(&key) {
        Some(v) => Some(v),
        None => {
            let token = creds::extract_access_token(live)?;
            let resolved = oauth::fetch_identity(&token)?; // no lock held
            let v = app.resolved_matches_slot(roster, num, &resolved);
            if let Some(v) = v {
                app.set_verdict(key.clone(), v);
            }
            v
        }
    };
    if verdict != Some(true) {
        return verdict;
    }
    let Ok(_lock) = FileLock::acquire(&app.paths.lock_file) else { return verdict };
    let Ok(_cc) = lock::claude_credentials_lock() else { return verdict };
    if !app.live_identity_matches(email, org_uuid) {
        return verdict;
    }
    let reread = app.store.read_active();
    let Some(current) = reread.value.filter(|v| !v.is_empty()) else { return verdict };
    if reread.degraded || !has_both_tokens(&current) || fp(&current) != fp(live) {
        return verdict;
    }
    match app.write_account_credentials(num, email, &current) {
        Ok(()) => log::info(format!("Re-synced account {num}'s backup to the rotated live credential")),
        Err(e) => log::warn(format!("Could not re-sync account {num}'s backup: {e}")),
    }
    verdict
}
