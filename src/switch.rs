//! Switching the live login between managed accounts.
//!
//! A switch is a small transaction over three stores with independent
//! writers (the live credential, `~/.claude.json`, and the roster):
//!
//! 1. Back up the outgoing account, but only after establishing whose bytes
//!    the live credential holds. The config names a slot; the credential
//!    blob carries no identity. Bytes that are not provably the outgoing
//!    slot's are preserved in a safety copy and never written into it.
//! 2. Activate the target's stored credential, composed with the machine's
//!    current MCP/plugin OAuth state.
//! 3. Splice the target's `oauthAccount` into the config, leaving every
//!    other key alone.
//! 4. Record the new active slot.
//!
//! Everything runs under cswap's lock and Claude Code's own credential and
//! config locks, and a failure part-way rolls the earlier steps back.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::accounts;
use crate::app::App;
use crate::collect::{self, Scope};
use crate::creds;
use crate::display;
use crate::error::{Error, Result};
use crate::fsutil;
use crate::jsonio::{self, JsonRead, Object};
use crate::lock::{self, FileLock};
use crate::log;
use crate::oauth::{self, Identity};
use crate::paths;
use crate::roster::Roster;
use crate::session;
use crate::style::{self, accent, dimmed};
use crate::timefmt;
use crate::usage;
use crate::usage_store::{Decision, ReserveMode, SERVE_TTL_S};

#[derive(Debug, Clone, PartialEq)]
pub struct AccountRef {
    pub number: Option<i64>,
    pub email: String,
}

impl AccountRef {
    pub fn new(num: &str, email: &str) -> Self {
        AccountRef { number: num.parse().ok(), email: email.to_string() }
    }

    pub fn to_json(&self) -> Value {
        json!({"number": self.number, "email": self.email})
    }
}

/// What a completed switch did.
pub struct SwitchOp {
    pub from: Option<AccountRef>,
    pub to: AccountRef,
    pub warnings: Vec<String>,
}

/// The outcome reported to scripts (`switch --json`) and to the auto-switch
/// engine.
#[derive(Debug, Clone)]
pub struct SwitchResult {
    pub switched: bool,
    pub from: Option<AccountRef>,
    pub to: Option<AccountRef>,
    pub strategy: String,
    pub reason: String,
    pub message: String,
    pub warnings: Vec<String>,
}

impl SwitchResult {
    fn from_op(op: SwitchOp, strategy: &str, mut warnings: Vec<String>) -> Self {
        warnings.extend(op.warnings);
        let switched = op.from.as_ref() != Some(&op.to);
        let to = op.to;
        let (reason, message) = if switched {
            ("switched", format!("Switched to Account-{} ({})", to.number.unwrap_or(0), to.email))
        } else {
            ("already-active", format!("Already on Account-{} ({})", to.number.unwrap_or(0), to.email))
        };
        SwitchResult {
            switched,
            from: op.from,
            to: Some(to),
            strategy: strategy.into(),
            reason: reason.into(),
            message,
            warnings,
        }
    }

    fn noop(
        strategy: &str,
        reason: &str,
        from: Option<AccountRef>,
        to: Option<AccountRef>,
        message: String,
        warnings: Vec<String>,
    ) -> Self {
        SwitchResult { switched: false, from, to, strategy: strategy.into(), reason: reason.into(), message, warnings }
    }

    pub fn to_json(&self, models: &[String], model_source: Option<&str>) -> Value {
        let mut out = Object::new();
        out.insert("schemaVersion".into(), json!(1));
        out.insert("switched".into(), json!(self.switched));
        out.insert("from".into(), self.from.as_ref().map_or(Value::Null, AccountRef::to_json));
        out.insert("to".into(), self.to.as_ref().map_or(Value::Null, AccountRef::to_json));
        out.insert("strategy".into(), json!(self.strategy));
        out.insert("reason".into(), json!(self.reason));
        out.insert("message".into(), json!(self.message));
        out.insert("warnings".into(), json!(self.warnings));
        if !models.is_empty() && self.strategy != "rotation" && self.strategy != "direct" {
            out.insert("models".into(), json!(models));
            if let Some(source) = model_source {
                out.insert("modelSource".into(), json!(source));
            }
        }
        Value::Object(out)
    }
}

/// What was learned about the live credential's owner before the locks.
#[derive(Default, Clone)]
pub struct Provenance {
    pub live: Option<String>,
    pub resolved: Option<Identity>,
}

/// Resolve the live credential's owner before any lock is taken (the lookup
/// is a network call). When the live bytes match the slot's backup, no
/// lookup is needed. `resolved` is only trusted while the live bytes have
/// not moved; the classifier re-checks that under the lock.
fn prefetch_live_identity(app: &App) -> Provenance {
    let mut out = Provenance::default();
    let Some(live) = app.store.read_active().value else { return out };
    out.live = Some(live.clone());
    if live.is_empty() {
        return out;
    }
    let Some(identity) = app.live_identity() else { return out };
    let Ok(Some(roster)) = app.roster() else { return out };
    let Some(slot) = roster.find_slot(&identity.email, &identity.org_uuid) else { return out };
    let backup = app.store.read_backup(&slot, &identity.email);
    if creds::same_lineage(&live, &backup) {
        return out; // provenance already established locally
    }
    if let Some(token) = creds::extract_access_token(&live) {
        out.resolved = oauth::fetch_identity(&token);
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Outgoing {
    /// Byte-identical to the slot's backup: nothing to capture.
    OwnBytes,
    /// Same refresh lineage (access token rotated): back up normally.
    OwnFamily,
    /// Fully rotated, but the API resolved it to this slot: back up normally.
    OwnRotated,
    /// Resolved to another managed slot holding a different lineage.
    Foreign,
    /// Another slot's backup already holds this exact lineage.
    ForeignSynced,
    /// An OAuth blob whose tokens Claude Code emptied after a refused refresh.
    Wiped,
    /// No login in the live store while the slot's backup has one.
    OauthAbsent,
    /// The slot stores an API key and the live bytes are not one.
    ApiKeyMismatch,
    /// A complete identity that matches no managed slot.
    Alien,
    /// Already proven foreign earlier in this process.
    KnownForeign,
    /// Ownership could not be established: fail open, exact backup.
    Unresolved,
}

/// When the owner could not be resolved: has another slot already stored
/// this login? A match says where it is stored, not whose it is.
fn verdict_without_identity(app: &App, roster: &Roster, current: &str, live: &str) -> (Outgoing, Option<String>) {
    for num in roster.numbers() {
        if num == current {
            continue;
        }
        let backup = app.store.read_backup(&num, &roster.email(&num));
        if creds::same_lineage(live, &backup) {
            return (Outgoing::ForeignSynced, Some(num));
        }
    }
    (Outgoing::Unresolved, None)
}

/// A login that carries another slot's ids: stored there already, or not.
fn foreign_verdict(app: &App, roster: &Roster, owner: &str, live: &str) -> (Outgoing, Option<String>) {
    let backup = app.store.read_backup(owner, &roster.email(owner));
    if creds::same_lineage(live, &backup) {
        (Outgoing::ForeignSynced, Some(owner.to_string()))
    } else {
        (Outgoing::Foreign, Some(owner.to_string()))
    }
}

/// The verdict when the identity lookup gave no answer (an expired access
/// token gets a 401), or answered for bytes the store no longer holds. The
/// account ids the login itself carries are asked first: without them, a
/// config naming slot A over slot B's login ended in `Unresolved`, and the
/// fail-open backup wrote B's login into A, destroying A's only refresh
/// token.
///
/// The order is load-bearing. Ids naming another slot beat a remembered
/// "not this slot's" verdict, so the owner's backup can still move on; that
/// verdict in turn beats ids naming the outgoing slot; and a stored copy in
/// a slot that records no uuid beats "ruled out, so alien". Only a login
/// that no other slot stores, and that the ids do not rule this slot out
/// for, can be `OwnRotated` on the stamps
/// ([`creds::live_is_newer_generation`]); one without ids that fails that
/// test here and passes it for another slot is that slot's `Foreign`,
/// unless a lookup in this process ruled that slot out.
fn verdict_without_lookup(
    app: &App,
    roster: &Roster,
    current: &str,
    current_email: &str,
    live: &str,
    backup: &str,
) -> (Outgoing, Option<String>) {
    let ids = creds::login_account_ids(live);
    let owner = ids.as_ref().and_then(|(account, org)| roster.slot_for_login_ids(account, org));
    if let Some(owner) = owner.as_deref().filter(|owner| *owner != current) {
        return foreign_verdict(app, roster, owner, live);
    }
    if app.verdict(&app.lineage_key(roster, current, current_email, &App::fp(live))) == Some(false) {
        return (Outgoing::KnownForeign, None);
    }
    if owner.is_some() {
        return (Outgoing::OwnRotated, None);
    }
    let (kind, slot) = verdict_without_identity(app, roster, current, live);
    if kind != Outgoing::Unresolved {
        return (kind, slot);
    }
    if let Some((account, org)) = &ids {
        if roster.login_ids_fit(current, account, org) == Some(false) {
            return (Outgoing::Alien, None);
        }
    }
    // Last: the stamps are weaker evidence than any answer above.
    let Some(live_oauth) = creds::extract_oauth_data(live) else { return (kind, slot) };
    let mut reads: std::collections::HashMap<String, (String, bool)> = std::collections::HashMap::new();
    for num in roster.numbers() {
        let read = if num == current {
            (backup.to_string(), false)
        } else {
            app.store.read_backup_ex(&num, &roster.email(&num))
        };
        reads.insert(num, read);
    }
    let others: Vec<(&str, bool)> =
        reads.iter().filter(|(num, _)| num.as_str() != current).map(|(_, (b, u))| (b.as_str(), *u)).collect();
    if creds::live_is_newer_generation(&live_oauth, backup, &others) {
        return (Outgoing::OwnRotated, None);
    }
    if ids.is_none() {
        if let Some(named) = app.stamp_slot(roster, live, &reads, Some(current)) {
            return (Outgoing::Foreign, Some(named));
        }
    }
    (kind, slot)
}

/// Advance the owning slot's backup when the displaced live login is its
/// newer generation. Returns whether the backup was written.
///
/// A `Foreign` verdict says the login is `owner`'s — by a lookup, its
/// account ids, or, when the ids are absent, the stamps — and that slot's
/// stored lineage differs. Ownership alone never licenses a write: the live bytes
/// could be an older generation, or another machine's. The generation order
/// supplies the missing half: `expiresAt` moves forward on every refresh and
/// every login, so when the live access token was issued after the stored
/// one, the stored refresh token is the consumed predecessor, and keeping it
/// strands the slot while its only valid successor sits in the safety copy.
/// That is what a rotation under a relabelled config produces.
///
/// Strictly newer and a full token pair only. A stored login with no expiry
/// to compare (a setup token) stays. The caller has already written the
/// safety copy, so this never removes the only copy of anything.
fn rescue_foreign_successor(app: &App, roster: &Roster, owner: &str, live: &str) -> bool {
    if !creds::has_oauth_token_pair(live) {
        return false;
    }
    let email = roster.email(owner);
    let (backup, unreadable) = app.store.read_backup_ex(owner, &email);
    if unreadable {
        return false;
    }
    let stored_has_login =
        creds::extract_access_token(&backup).is_some() || creds::extract_refresh_token(&backup).is_some();
    let stored_expiry = creds::access_token_expires_at_ms(&backup);
    if stored_has_login && stored_expiry.is_none() {
        return false;
    }
    let Some(live_expiry) = creds::access_token_expires_at_ms(live) else { return false };
    if live_expiry <= stored_expiry.unwrap_or(0) {
        return false;
    }
    match app.write_account_credentials(owner, &email, live) {
        Ok(()) => {
            log::info(format!(
                "Resynced account {owner}'s backup to its newer live credential (found under another account's \
                 config label; the safety copy is kept)."
            ));
            true
        }
        Err(e) => {
            log::warn(format!(
                "Could not advance account {owner}'s backup to its newer live credential ({e}); the safety copy \
                 keeps it."
            ));
            false
        }
    }
}

fn attribute_live_credential(
    app: &App,
    roster: &Roster,
    current: &str,
    current_email: &str,
    live: &str,
    provenance: &Provenance,
) -> (Outgoing, Option<String>) {
    let backup = app.store.read_backup(current, current_email);
    if !backup.is_empty() && backup == live {
        return (Outgoing::OwnBytes, None);
    }
    if creds::same_lineage(live, &backup) {
        return (Outgoing::OwnFamily, None);
    }
    if creds::is_wiped(live) {
        return (Outgoing::Wiped, None);
    }
    if creds::extract_oauth_data(live).is_none() && creds::extract_oauth_data(&backup).is_some() {
        return (Outgoing::OauthAbsent, None);
    }
    let resolved = match (&provenance.resolved, provenance.live.as_deref() == Some(live)) {
        (Some(resolved), true) => resolved,
        _ => return verdict_without_lookup(app, roster, current, current_email, live, &backup),
    };
    let r_email = resolved.email.clone().unwrap_or_default();
    let r_org = resolved.organization_uuid.clone().unwrap_or_default();
    let r_uuid = resolved.uuid.trim().to_string();
    let own_uuid = roster.uuid(current);
    let own_org = roster.org_uuid(current);
    // The slot's own uuid first: robust to a partial reply and to an account
    // whose email changed. The org only has to agree when both record one.
    if !r_uuid.is_empty() && r_uuid == own_uuid && (r_org.is_empty() || own_org.is_empty() || r_org == own_org) {
        return (Outgoing::OwnRotated, None);
    }
    let mut slot = if r_email.is_empty() { None } else { roster.find_slot(&r_email, &r_org) };
    if let Some(found) = &slot {
        // An email+org match with a conflicting uuid is a different account
        // wearing a recycled address.
        let stored = roster.uuid(found);
        if !r_uuid.is_empty() && !stored.is_empty() && stored != r_uuid {
            slot = None;
        }
    }
    if slot.is_none() && !r_uuid.is_empty() {
        slot = roster.numbers().into_iter().find(|n| roster.uuid(n) == r_uuid && roster.org_uuid(n) == r_org);
    }
    match slot {
        Some(found) if found == current => (Outgoing::OwnRotated, None),
        None => {
            // "Alien" needs a structurally complete identity; a partial one
            // is indistinguishable from schema drift and fails open.
            if !r_email.is_empty() && resolved.organization_uuid.is_some() {
                (Outgoing::Alien, None)
            } else {
                verdict_without_identity(app, roster, current, live)
            }
        }
        Some(found) => {
            // Naming another slot needs uuid-positive evidence.
            if r_uuid.is_empty() || roster.uuid(&found) != r_uuid {
                return (Outgoing::Alien, None);
            }
            let foreign_backup = app.store.read_backup(&found, &roster.email(&found));
            if creds::same_lineage(live, &foreign_backup) {
                (Outgoing::ForeignSynced, Some(found))
            } else {
                (Outgoing::Foreign, Some(found))
            }
        }
    }
}

fn classify_outgoing(
    app: &App,
    roster: &Roster,
    current: &str,
    current_email: &str,
    live: &str,
    provenance: &Provenance,
) -> (Outgoing, Option<String>) {
    let (kind, slot) = attribute_live_credential(app, roster, current, current_email, live, provenance);
    if matches!(kind, Outgoing::OwnFamily | Outgoing::OwnRotated | Outgoing::Unresolved)
        && roster.is_api_key(current)
        && !creds::looks_like_api_key(live)
    {
        return (Outgoing::ApiKeyMismatch, None);
    }
    (kind, slot)
}

/// Preserve a live credential before it is overwritten. An error here aborts
/// the switch: a successful stash is the license to overwrite the live store.
fn stash_live_credential(
    app: &App,
    live: &str,
    reason: &str,
    slot: &str,
    resolved: Option<&Identity>,
) -> Result<String> {
    let mut context = Object::new();
    context.insert("reason".into(), json!(reason));
    context.insert("configSlot".into(), json!(slot));
    context.insert("fingerprint".into(), json!(creds::credential_fingerprint(live)));
    context.insert(
        "liveOauthAccount".into(),
        jsonio::read_object_lenient(&app.config_path())
            .and_then(|c| c.get("oauthAccount").cloned())
            .unwrap_or(Value::Null),
    );
    context.insert(
        "resolvedIdentity".into(),
        resolved.map_or(
            Value::Null,
            |r| json!({"uuid": r.uuid, "email": r.email, "organizationUuid": r.organization_uuid}),
        ),
    );
    let mtime = std::fs::metadata(paths::credentials_path())
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| timefmt::iso_z(d.as_secs_f64()));
    context.insert("credentialsMtime".into(), json!(mtime));
    let id = app.store.write_unclaimed(live, context)?;
    log::warn(format!(
        "Live credential does not belong to Account-{slot} ({reason}): stashed as {id}. Something \
         outside cswap rewrote the live login after the last switch."
    ));
    Ok(id)
}

/// Copy an unreadable config aside before it is replaced, so its bytes
/// survive and the user is told.
fn salvage_unreadable(path: &std::path::Path, emit: bool, warnings: &mut Vec<String>) -> Result<()> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let stem = format!("{name}.unreadable-{}", timefmt::now_epoch() as i64);
    let mut salvage = path.with_file_name(&stem);
    let mut n = 1;
    while salvage.exists() {
        salvage = path.with_file_name(format!("{stem}.{n}"));
        n += 1;
    }
    let bytes = std::fs::read(path).and_then(|b| fsutil::atomic_write(&salvage, &b, false)).map_err(|e| {
        Error::Switch(format!(
            "{} could not be parsed and the salvage copy failed ({e}); aborting rather than destroying it",
            path.display()
        ))
    });
    bytes?;
    let msg = format!(
        "{name} could not be parsed — a copy was kept at {}",
        salvage.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    );
    log::warn(&msg);
    if emit {
        style::warning(&msg);
    }
    warnings.push(msg);
    Ok(())
}

/// Splice `oauthAccount` into the live config, preserving everything else.
/// A config that exists but cannot be parsed is copied aside first.
fn write_live_config(target_config: &Object, emit: bool, warnings: &mut Vec<String>) -> Result<()> {
    let path = paths::global_config_path();
    let oauth = target_config
        .get("oauthAccount")
        .filter(|v| crate::roster::truthy(v))
        .ok_or_else(|| Error::Switch("Invalid oauthAccount in backup".into()))?;
    match jsonio::read_object(&path) {
        JsonRead::Ok(mut existing) => {
            existing.insert("oauthAccount".into(), oauth.clone());
            jsonio::write_object(&path, &existing)
        }
        JsonRead::Absent => jsonio::write_object(&path, target_config),
        JsonRead::Unreadable(_) => {
            salvage_unreadable(&path, emit, warnings)?;
            jsonio::write_object(&path, target_config)
        }
    }
}

fn read_target(app: &App, roster: &Roster, num: &str, email: &str) -> Result<(String, Object)> {
    let (credentials, unreadable) = app.store.read_backup_ex(num, email);
    if credentials.is_empty() {
        return Err(Error::Switch(if unreadable {
            format!(
                "Account-{num}'s stored credential is unreadable right now (Keychain locked or no GUI \
                 session). Retry from a GUI terminal; do not re-add."
            )
        } else {
            format!("Account-{num} has no stored credentials. Re-add with: cswap login {num}")
        }));
    }
    if creds::login_account_ids(&credentials)
        .is_some_and(|(id, org)| roster.login_ids_fit(num, &id, &org) == Some(false))
    {
        return Err(Error::Switch(format!("Account-{num} holds another account's login. Run cswap login {num}.")));
    }
    let config_text = app.read_config_backup(num, email);
    if config_text.is_empty() {
        return Err(Error::Switch(format!(
            "Account-{num} has no stored config backup. Re-add with: cswap add --slot {num}"
        )));
    }
    let config = match serde_json::from_str::<Value>(&config_text) {
        Ok(Value::Object(map)) => map,
        Ok(_) => return Err(Error::Switch("Invalid backup config: not a JSON object".into())),
        Err(e) => return Err(Error::Switch(format!("Invalid backup config: {e}"))),
    };
    if !config.get("oauthAccount").is_some_and(crate::roster::truthy) {
        return Err(Error::Switch("Invalid oauthAccount in backup".into()));
    }
    Ok((credentials, config))
}

fn print_followup(app: &App) {
    // A restart is never required: Claude Code drops its cached token when
    // the credentials file changes, or when its Keychain cache expires.
    if app.store.active_backend() == "keychain" {
        crate::out!(
            "{}",
            dimmed(
                "Restart Claude Code to apply immediately — otherwise the session can take up to ~30 \
                 seconds to pick up the new account."
            )
        );
    } else {
        crate::out!("{}", dimmed("New account is active on your next message — no restart needed."));
    }
}

/// Give the newly active account the active polling cadence.
fn replan_new_active(app: &App, roster: &Roster, num: &str) {
    let identity = (roster.email(num), roster.org_uuid(num));
    let ids = HashMap::from([(num.to_string(), identity.clone())]);
    let now = timefmt::now_epoch();
    let fetched = app.usage.entries(&ids, &[], now).get(num).and_then(|e| e.fetched_at);
    let next = fetched.map_or(now, |f| now.max(f + SERVE_TTL_S));
    let _ = app.usage.pull_poll_plan(num, &identity, next, SERVE_TTL_S);
}

/// Write a slot's stored login over the live one without first backing the
/// live one up into a slot: a fresh machine, an unmanaged live login, or
/// `--force`. The replaced credential is kept in a safety copy.
#[allow(clippy::too_many_arguments)]
fn activate_stored_login(
    app: &App,
    roster: &mut Roster,
    target: &str,
    from: Option<AccountRef>,
    current_slot: Option<&str>,
    force: bool,
    emit: bool,
    mut warnings: Vec<String>,
) -> Result<SwitchOp> {
    let target_email = roster.email(target);
    let (target_creds, target_config) = read_target(app, roster, target, &target_email)?;
    let config_path = paths::global_config_path();
    let rollback_creds = app
        .store
        .read_active()
        .value
        .ok_or_else(|| Error::CredentialRead("Cannot snapshot live credentials before activation".into()))?;
    let rollback_config = fsutil::read_optional(&config_path)
        .map_err(|e| Error::Config(format!("Cannot snapshot live config before activation: {e}")))?;

    // This path skips the backup step, so the live credential it replaces
    // would otherwise have no surviving copy.
    if !rollback_creds.is_empty() && rollback_creds != target_creds {
        if let Err(e) = stash_live_credential(
            app,
            &rollback_creds,
            "displaced-live-login",
            current_slot.unwrap_or("unmanaged"),
            None,
        ) {
            if !force {
                return Err(Error::Switch(format!(
                    "Could not preserve the live credential before activation (safety-copy write \
                     failed: {e}); aborting rather than destroying it"
                )));
            }
            let msg = format!(
                "Could not preserve the replaced live credential (safety-copy write failed: {e}) — \
                 proceeding because --force explicitly rewrites the live login."
            );
            if emit {
                style::warning(&msg);
            }
            warnings.push(msg);
        }
    }

    let live_for_merge = Some(rollback_creds.as_str()).filter(|c| !c.is_empty());
    let mut creds_written = false;
    let mut config_written = false;
    let result = (|| -> Result<()> {
        app.store.write_active(&creds::prepare_for_activation(&target_creds, live_for_merge))?;
        creds_written = true;
        write_live_config(&target_config, emit, &mut warnings)?;
        config_written = true;
        if let Ok(n) = target.parse::<i64>() {
            roster.set_active(n);
        }
        app.save_roster(roster)
    })();
    if let Err(e) = result {
        if config_written {
            if let Some(bytes) = &rollback_config {
                // By rename, never in place: a running Claude Code watches
                // this file and treats a truncated read as corruption.
                if let Err(e) = fsutil::atomic_write(&config_path, bytes, true) {
                    log::error(format!("Failed to rollback config: {e}"));
                }
            }
        }
        if creds_written && !rollback_creds.is_empty() {
            if let Err(e) = app.store.write_active(&rollback_creds) {
                log::error(format!("Failed to rollback credentials: {e}"));
            }
        }
        return Err(e);
    }
    log::info(format!("Activated account {target}"));
    if emit {
        crate::out!("{} Account-{target} ({target_email})", accent("Activated"));
        crate::out!();
        print_followup(app);
        crate::out!();
    }
    replan_new_active(app, roster, target);
    Ok(SwitchOp { from, to: AccountRef::new(target, &target_email), warnings })
}

/// Perform the switch to `target`.
pub fn perform_switch(
    app: &App,
    target: &str,
    emit: bool,
    force: bool,
    provenance: Option<Provenance>,
    expected: Option<(&str, &str, &str)>,
) -> Result<SwitchOp> {
    app.refuse_session_shell()?;
    let mut warnings: Vec<String> = Vec::new();
    let warn = |msg: String, warnings: &mut Vec<String>| {
        if emit {
            style::warning(&msg);
        } else {
            warnings.push(msg);
        }
    };

    // Session-mode drift. A session profile that has rotated past the stored
    // backup makes that backup a consumed generation: activating it is
    // certain to fail on its first refresh.
    let pre = app.roster_required()?;
    if !pre.has(target) {
        return Err(Error::AccountNotFound(format!("Account-{target} does not exist")));
    }
    let pre_email = pre.email(target);
    let pre_org = pre.org_uuid(target);
    let pre_uuid = pre.uuid(target);
    if expected.is_some_and(|id| id != (&pre_email, &pre_org, &pre_uuid)) {
        return Err(Error::Switch("The selected account changed. Refresh and try again.".into()));
    }
    let dir = session::session_dir(&app.paths, target, &pre_email);
    let (sessions, unreadable) = session::scan_live_sessions(&dir);
    let pids: Vec<String> = sessions.iter().map(|s| s.pid.to_string()).collect();
    if !pids.is_empty() || unreadable > 0 {
        if session::profile_ahead(app, target, &pre_email, &pre_org).is_some() {
            let who = if pids.is_empty() {
                format!("{unreadable} session record(s) that could not be read")
            } else {
                format!("a live session-mode Claude instance (PID {})", pids.join(", "))
            };
            return Err(Error::Switch(format!(
                "Account-{target} ({pre_email}) has {who}, and its session profile's credential has \
                 rotated past the stored backup: the backup is a consumed generation, and activating \
                 it would fail with invalid_grant on its first refresh. Exit the session (its \
                 credential is adopted into the backup once nothing runs against it), re-login \
                 inside the profile ('cswap run {target}', then /login) so its identity is \
                 rewritten (if that run stops at the profile, sign in again with {}), or switch \
                 to another account.",
                session::sign_in_remedy(target, &pre_email)
            )));
        }
        if !pids.is_empty() {
            warn(
                format!(
                    "Account-{target} ({pre_email}) has a live session-mode Claude instance (PID {}). \
                     Running the same account as both the default login and a session can make one \
                     copy's token go stale if the server rotates it. If the session later fails to \
                     authenticate, exit it and re-run 'cswap run {target}'.",
                    pids.join(", ")
                ),
                &mut warnings,
            );
        }
    } else if session::adopt_session_credential(app, target, &pre_email, &pre_org).is_none()
        && session::profile_ahead(app, target, &pre_email, &pre_org).is_some()
    {
        return Err(Error::Switch(format!(
            "Account-{target} ({pre_email}) has a session profile whose credential has rotated past \
             the stored backup, and it could not be adopted into the backup. The backup is a consumed \
             generation, and activating it would fail with invalid_grant on its first refresh. \
             Re-login inside the profile ('cswap run {target}', then /login) so its identity is \
             rewritten (if that run stops at the profile, sign in again with {}), or switch to \
             another account.",
            session::sign_in_remedy(target, &pre_email)
        )));
    }

    // Owner resolution may hit the network, so it happens before the locks.
    let provenance = match provenance {
        Some(p) => p,
        None if force => Provenance::default(),
        None => prefetch_live_identity(app),
    };

    let op = {
        let _lock = FileLock::acquire(&app.paths.lock_file)?;
        let _credentials = lock::claude_credentials_lock()?;
        let _config = lock::claude_config_lock()?;

        let mut roster = app.roster_required()?;
        if !roster.has(target) {
            return Err(Error::AccountNotFound(format!("Account-{target} does not exist")));
        }
        let target_email = roster.email(target);
        if target_email != pre_email || roster.org_uuid(target) != pre_org || roster.uuid(target) != pre_uuid {
            return Err(Error::Switch("The selected account changed. Refresh and try again.".into()));
        }
        let live_identity = app.live_identity();
        let current = live_identity.as_ref().and_then(|id| roster.find_slot(&id.email, &id.org_uuid));
        let mut from = live_identity
            .as_ref()
            .map(|id| AccountRef { number: current.as_ref().and_then(|c| c.parse().ok()), email: id.email.clone() });

        let (Some(current), Some(identity), false) = (current.clone(), live_identity.clone(), force) else {
            return activate_stored_login(app, &mut roster, target, from, current.as_deref(), force, emit, warnings);
        };

        let original = app
            .store
            .read_active()
            .value
            .ok_or_else(|| Error::CredentialRead("Failed to read current credentials".into()))?;
        if original.is_empty() {
            // An empty read must never be written over the departing
            // account's backup.
            return Err(Error::CredentialRead(
                "Current account credential is empty (Keychain unreadable?); refusing to overwrite its backup".into(),
            ));
        }
        let config_path = paths::global_config_path();
        let original_config = fsutil::read_optional_string(&config_path)
            .map_err(|e| Error::Config(format!("Could not read the Claude config: {e}")))?
            .ok_or_else(|| Error::Config("Claude config file not found".into()))?;

        let mut creds_written = false;
        let mut config_written = false;
        let mut roster_written = false;
        let result = (|| -> Result<()> {
            // Step 1: back up the outgoing account, according to whose bytes
            // the live credential holds.
            let (kind, foreign_slot) =
                classify_outgoing(app, &roster, &current, &identity.email, &original, &provenance);
            if let Some(owner) = &foreign_slot {
                // The login being left is that slot's, whichever account the
                // config names.
                from = Some(AccountRef::new(owner, &roster.email(owner)));
            }
            let config_only = |why: &str| -> Result<()> {
                app.write_config_backup(&current, &identity.email, &original_config)?;
                log::info(format!("Backed up account {current} (config only; {why})"));
                Ok(())
            };
            match kind {
                Outgoing::Foreign | Outgoing::Alien | Outgoing::KnownForeign => {
                    let reason = match kind {
                        Outgoing::Foreign => "foreign",
                        Outgoing::Alien => "alien",
                        _ => "known-foreign",
                    };
                    stash_live_credential(app, &original, reason, &current, provenance.resolved.as_ref())?;
                    let rescued = match (kind, &foreign_slot) {
                        (Outgoing::Foreign, Some(owner)) => rescue_foreign_successor(app, &roster, owner, &original),
                        _ => false,
                    };
                    let msg = match (kind, &foreign_slot) {
                        (Outgoing::Foreign, Some(owner)) if rescued => format!(
                            "Credential ownership mismatch detected. The live credential belongs to \
                             Account-{owner} and is newer than its stored backup, so Account-{owner}'s backup \
                             was updated to it (a safety copy is kept). Nothing was written into \
                             Account-{current}."
                        ),
                        (Outgoing::Foreign, Some(owner)) => format!(
                            "Credential ownership mismatch detected. The live credential was preserved \
                             and was not written into Account-{current}. If Account-{owner} later \
                             cannot authenticate, run: cswap login {owner}"
                        ),
                        (Outgoing::KnownForeign, _) => format!(
                            "The live credential was previously identified as another account's. It \
                             was preserved and not written into Account-{current}. If the owning \
                             account later cannot authenticate, sign it in again with: cswap login"
                        ),
                        _ => format!(
                            "The live login does not match a managed account. It was preserved and \
                             not written into Account-{current}. If you need that account, add it \
                             with: cswap login"
                        ),
                    };
                    warn(msg, &mut warnings);
                }
                Outgoing::ForeignSynced => warn(
                    format!(
                        "Credential ownership mismatch detected. The live credential already matches \
                         Account-{}'s stored backup, so nothing was written into Account-{current}.",
                        foreign_slot.as_deref().unwrap_or("?")
                    ),
                    &mut warnings,
                ),
                Outgoing::ApiKeyMismatch => {
                    if creds::extract_access_token(&original).is_some()
                        || creds::extract_refresh_token(&original).is_some()
                    {
                        stash_live_credential(
                            app,
                            &original,
                            "api-key-mismatch",
                            &current,
                            provenance.resolved.as_ref(),
                        )?;
                        warn(
                            format!(
                                "The live store holds a Claude login instead of Account-{current}'s API \
                                 key. The stored key was kept and the login was preserved, not written \
                                 into Account-{current}. If you need that account, add it with: cswap login"
                            ),
                            &mut warnings,
                        );
                    }
                    config_only("the live credentials are not an API key")?;
                }
                Outgoing::Wiped | Outgoing::OauthAbsent => {
                    // Nothing to preserve on the live side, and writing it
                    // would replace the slot's only surviving refresh token.
                    config_only("live credential holds no login")?;
                    let cause = if kind == Outgoing::Wiped {
                        "The live credential's tokens were wiped (Claude Code clears them when a refresh is rejected)."
                    } else {
                        "The live credential holds no Claude login (an API key, or an emptied credentials store)."
                    };
                    warn(
                        format!(
                            "{cause} Account-{current}'s stored backup was kept. If the account cannot \
                             authenticate after switching back, run: cswap login {current}"
                        ),
                        &mut warnings,
                    );
                }
                Outgoing::OwnBytes => config_only("credentials unchanged")?,
                Outgoing::OwnFamily | Outgoing::OwnRotated | Outgoing::Unresolved => {
                    // Unresolved fails open with the exact backup: most such
                    // divergences are the account's own rotation, and the
                    // retained `.prev` generation cushions a wrong call.
                    let saved = app.store.read_backup(&current, &identity.email);
                    let newer = creds::has_oauth_token_pair(&saved)
                        && creds::access_token_expires_at_ms(&saved)
                            .zip(creds::access_token_expires_at_ms(&original))
                            .is_some_and(|(a, b)| a > b);
                    if !newer {
                        app.write_account_credentials(&current, &identity.email, &original)?;
                    }
                    app.write_config_backup(&current, &identity.email, &original_config)?;
                    if kind == Outgoing::OwnRotated && roster.uuid(&current).is_empty() {
                        if let (Some(resolved), Some(rec)) = (&provenance.resolved, roster.account_mut(&current)) {
                            rec.insert("uuid".into(), json!(resolved.uuid));
                        }
                    }
                    log::info(format!("Backed up account {current}"));
                }
            }

            // Step 2: the target's stored login.
            let (target_creds, target_config) = read_target(app, &roster, target, &target_email)?;

            // Step 3: activate it, keeping the machine's shared OAuth state.
            app.store.write_active(&creds::prepare_for_activation(&target_creds, Some(&original)))?;
            creds_written = true;

            // Step 4: the config's oauthAccount.
            write_live_config(&target_config, emit, &mut warnings)?;
            config_written = true;

            // Step 5: the roster.
            if let Ok(n) = target.parse::<i64>() {
                roster.set_active(n);
            }
            app.save_roster(&mut roster)?;
            roster_written = true;
            log::info(format!("Switched from account {current} to {target}"));
            Ok(())
        })();

        if let Err(e) = result {
            log::error(format!("Switch failed: {e}, attempting rollback"));
            if !(creds_written || config_written || roster_written) {
                return Err(e);
            }
            let mut ok = true;
            if roster_written {
                if let (Ok(Some(mut r)), Ok(n)) = (app.roster(), current.parse::<i64>()) {
                    r.set_active(n);
                    ok &= app.save_roster(&mut r).is_ok();
                }
            }
            if config_written {
                ok &= fsutil::atomic_write_text(&config_path, &original_config).is_ok();
            }
            if creds_written {
                ok &= app.store.write_active(&original).is_ok();
            }
            return Err(Error::Switch(if ok {
                format!("Switch failed and was rolled back: {e}")
            } else {
                format!("Switch failed and rollback also failed: {e}. Manual recovery may be needed.")
            }));
        }
        replan_new_active(app, &roster, target);
        SwitchOp { from, to: AccountRef::new(target, &target_email), warnings }
    };

    // Locks released: safe to do network I/O for the summary.
    if emit {
        crate::out!("{} Account-{target} ({})", accent("Switched to"), op.to.email);
        if let Err(e) = display::list_accounts(app, false, false) {
            log::warn(format!("Post-switch usage display failed: {e}"));
            crate::out!("{}", dimmed("  (usage display unavailable — run `cswap list` to retry)"));
        }
        crate::out!();
        print_followup(app);
        crate::out!();
    }
    Ok(op)
}

/// How to treat a switch that targets the already-active slot.
enum SelfSwitch {
    /// Live matches the slot's backup, or the divergence cannot be
    /// classified: leave everything untouched.
    Noop,
    /// Live diverged and its owner was resolved: run the switch so the
    /// classifier can re-sync or preserve the live bytes.
    Reconcile(Provenance),
}

fn self_switch_action(app: &App, slot: &str, email: &str) -> SelfSwitch {
    let live = app.store.read_active().value.unwrap_or_default();
    if live.is_empty() {
        return SelfSwitch::Noop;
    }
    let backup = app.store.read_backup(slot, email);
    if !backup.is_empty() && creds::same_lineage(&live, &backup) {
        return SelfSwitch::Noop;
    }
    let provenance = prefetch_live_identity(app);
    if provenance.resolved.is_none() {
        // Activating the stored backup over an unverified live credential
        // could replace a freshly rotated token with its consumed ancestor.
        log::info(format!(
            "Live credential diverges from Account-{slot}'s stored backup and ownership could not be \
             verified; self-switch left everything untouched."
        ));
        return SelfSwitch::Noop;
    }
    SelfSwitch::Reconcile(provenance)
}

/// What is known about every account's usage: the readings, plus the
/// limits Claude Code itself has reported (see `limitwatch`).
#[derive(Default)]
pub struct UsageView {
    decisions: HashMap<String, Decision>,
    entries: HashMap<String, crate::usage_store::UsageEntry>,
    hits: crate::jsonio::Object,
    now: f64,
}

impl UsageView {
    /// The windows that gate an account, a reported limit reading as 100%.
    fn windows(&self, num: &str, models: &[String]) -> Vec<usage::Window> {
        let mut windows = self
            .decisions
            .get(num)
            .and_then(Decision::usage)
            .map(|u| usage::relevant_windows(u, models))
            .unwrap_or_default();
        let entry = self.entries.get(num).cloned().unwrap_or_default();
        crate::limitwatch::apply_hits(&self.hits, num, &entry, &mut windows, self.now);
        windows
    }

    fn headroom(&self, num: &str, models: &[String]) -> Option<f64> {
        usage::headroom_of(&self.windows(num, models))
    }
}

/// Every account's usage, fetching what is due.
pub fn usage_by_account(app: &App, roster: &Roster) -> UsageView {
    let inputs = collect::poll_inputs(app, roster);
    let collected = collect::collect(app, roster, &Scope::All, ReserveMode::OnDemand, &inputs);
    UsageView {
        decisions: collect::decisions(&collected, &roster.numbers()),
        hits: crate::limitwatch::recorded_hits(&app.paths.root),
        now: collected.taken_at,
        entries: collected.entries,
    }
}

/// The `best` strategy: only recommend a switch that provably lands on
/// strictly more headroom. Ties, and anything unverifiable, stay put.
fn select_best(
    app: &App,
    roster: &Roster,
    current: Option<&str>,
    models: &[String],
    view: &UsageView,
) -> (Option<String>, &'static str) {
    let others: Vec<String> = app
        .switchable_numbers(roster)
        .into_iter()
        .filter(|n| Some(n.as_str()) != current && !app.login_ended(roster, n))
        .collect();
    if others.is_empty() {
        return (None, "none");
    }
    let Some(current_headroom) = current.and_then(|c| view.headroom(c, models)) else {
        return (None, "current-unavailable");
    };
    let scored: Vec<(Option<f64>, &String)> = others.iter().map(|n| (view.headroom(n, models), n)).collect();
    let mut best: Option<(f64, &String)> = None;
    for (h, num) in &scored {
        if let Some(h) = h {
            if best.is_none_or(|(b, _)| *h > b) {
                best = Some((*h, num));
            }
        }
    }
    let Some((best_headroom, best_num)) = best else {
        return (None, "no-comparison");
    };
    if best_headroom > current_headroom {
        return (Some(best_num.clone()), "");
    }
    if scored.iter().any(|(h, _)| h.is_none()) {
        return (None, "incomplete-comparison");
    }
    if current_headroom <= 0.0 {
        return (None, "exhausted");
    }
    (None, "stay")
}

/// A configured model name that no account reports gates nothing while
/// looking active. Only claimed when every account's usage is readable.
fn warn_inert_models(view: &UsageView, models: &[String], json: bool, warnings: &mut Vec<String>) {
    let decisions = &view.decisions;
    let wanted: Vec<&String> = models.iter().filter(|m| !m.eq_ignore_ascii_case("all")).collect();
    if wanted.is_empty() || decisions.is_empty() || decisions.values().any(|d| d.usage().is_none()) {
        return;
    }
    let seen: Vec<String> = decisions
        .values()
        .filter_map(Decision::usage)
        .filter_map(|u| u.get("scoped").and_then(Value::as_array))
        .flatten()
        .filter_map(|row| row.get("name").and_then(Value::as_str))
        .map(str::to_lowercase)
        .collect();
    let missing: Vec<&str> = wanted.iter().filter(|m| !seen.contains(&m.to_lowercase())).map(|m| m.as_str()).collect();
    if missing.is_empty() {
        return;
    }
    let msg = format!("model(s) {} match no account's usage windows (typo?)", missing.join(", "));
    if json {
        warnings.push(msg);
    } else {
        style::warning(&msg);
    }
}

/// `cswap switch [--strategy best|next-available]`: rotate to the next
/// account, or pick one by remaining quota.
pub fn switch(
    app: &App,
    strategy: Option<&str>,
    json: bool,
    models: &[String],
    model_source: Option<&str>,
) -> Result<Option<SwitchResult>> {
    let label = match strategy {
        Some("best") => "best",
        Some("next-available") => "next-available",
        _ => "rotation",
    };
    let models: &[String] = if label == "rotation" { &[] } else { models };
    let mut warnings: Vec<String> = Vec::new();
    if !models.is_empty() && !json {
        let source = match model_source {
            Some("cli") => " (from --model)".to_string(),
            Some(other) => format!(" (from {other})"),
            None => String::new(),
        };
        crate::out!("{}", dimmed(&format!("Using configured model limits: {}{source}", models.join(", "))));
    }
    let roster = app.roster_migrated()?.ok_or_else(|| Error::Config("No accounts are managed yet".into()))?;
    let sequence: Vec<String> = roster.sequence().iter().map(|n| n.to_string()).collect();
    let skip_note = |num: &str, reason: &str, hint: &str, warnings: &mut Vec<String>| {
        if json {
            warnings.push(format!("Skipped Account-{num} ({reason})"));
        } else {
            crate::out!("{} Account-{num} ({reason}{hint})", accent("Skipping"));
        }
    };
    let readd_hint = |num: &str| format!(", re-add with cswap add --slot {num}");
    let finish = |op: SwitchOp, warnings: Vec<String>| Ok(json.then(|| SwitchResult::from_op(op, label, warnings)));

    let Some(identity) = app.live_identity() else {
        // Fresh machine (e.g. right after an import): activate the recorded
        // active slot, or the first usable one.
        let preferred = roster
            .active_number()
            .filter(|n| *n != 0)
            .map(|n| n.to_string())
            .or_else(|| sequence.first().cloned())
            .ok_or_else(|| Error::Config("No accounts are managed yet".into()))?;
        let mut target = preferred.clone();
        let disabled = roster.disabled(&target);
        let target_switchable = app.account_is_switchable(&roster, &target);
        let target_ended = app.login_ended(&roster, &target);
        if disabled || !target_switchable || target_ended {
            if disabled {
                skip_note(&target, "disabled", "", &mut warnings);
            } else if target_switchable {
                skip_note(&target, &format!("login ended, sign in again with cswap login {target}"), "", &mut warnings);
            } else {
                skip_note(&target, "no stored credentials/config", &readd_hint(&target), &mut warnings);
            }
            let fallback = sequence.iter().find(|n| {
                **n != preferred
                    && !roster.disabled(n)
                    && app.account_is_switchable(&roster, n)
                    && !app.login_ended(&roster, n)
            });
            target = match fallback {
                Some(n) => n.clone(),
                None if sequence
                    .iter()
                    .any(|n| app.account_is_switchable(&roster, n) && !app.login_ended(&roster, n)) =>
                {
                    return Err(Error::Config(
                        "No accounts remain in rotation. Re-enable one with: cswap enable <num|email>".into(),
                    ))
                }
                None => {
                    return Err(Error::Config(
                        "No managed accounts have valid stored credentials/config. Sign in to a slot again \
                         with: cswap login <number>"
                            .into(),
                    ))
                }
            };
        }
        return finish(perform_switch(app, &target, !json, false, None, None)?, warnings);
    };

    let Some(label_slot) = roster.find_slot(&identity.email, &identity.org_uuid) else {
        if json {
            // Never auto-add in JSON mode: a surprising side effect in automation.
            let r = AccountRef { number: None, email: identity.email.clone() };
            return Ok(Some(SwitchResult::noop(
                label,
                "unmanaged-account",
                Some(r.clone()),
                Some(r),
                "Active account is not managed; run cswap add".into(),
                warnings,
            )));
        }
        crate::out!("{} Active account '{}' was not managed.", accent("Notice:"), identity.email);
        accounts::add_account(app, None, false, None)?;
        let added = app.roster_required()?.active_number().unwrap_or(0);
        crate::out!("It has been automatically added as Account-{added}.");
        crate::out!("{}", dimmed("Please run the switch command again to switch to the next account."));
        return Ok(None);
    };
    // Where the user actually is: the slot whose login is live, then the
    // recorded active slot. Usage-aware switching compares against it and
    // rotation starts from it, so neither is thrown off by a config another
    // host relabelled under the login. From here on the email is that
    // slot's own, which a relabelled config does not name.
    let current = app
        .active_slot(&roster, &identity, false)
        .0
        .or_else(|| roster.active_number().map(|n| n.to_string()))
        .unwrap_or(label_slot);
    let current_email = Some(roster.email(&current)).filter(|e| !e.is_empty()).unwrap_or(identity.email.clone());
    let current_ref = AccountRef::new(&current, &current_email);
    let stay = |reason: &str, message: String, warnings: Vec<String>| {
        Ok(Some(SwitchResult::noop(label, reason, None, Some(current_ref.clone()), message, warnings)))
    };

    if sequence.len() < 2 {
        let message = "Only one account is managed. Add more accounts to switch between.".to_string();
        if json {
            return stay("only-one-account", message, warnings);
        }
        crate::out!("{}", dimmed(&message));
        return Ok(None);
    }

    let limits_label = if models.is_empty() { "5h/7d limit" } else { "usage limits" };
    if strategy == Some("best") {
        let view = usage_by_account(app, &roster);
        warn_inert_models(&view, models, json, &mut warnings);
        let (target, note) = select_best(app, &roster, Some(&current), models, &view);
        if let Some(target) = target {
            return finish(perform_switch(app, &target, !json, false, None, None)?, warnings);
        }
        let (reason, message, rotate_hint, emphasis) = match note {
            "current-unavailable" => (
                "usage-unavailable",
                format!("Current account usage is unavailable — staying on Account-{current}."),
                true,
                0,
            ),
            "no-comparison" => (
                "usage-unavailable",
                format!("No other account has usage data to compare — staying on Account-{current}."),
                true,
                0,
            ),
            "incomplete-comparison" => (
                "usage-unavailable",
                format!(
                    "No account with known usage has more remaining quota; some usage is unavailable — \
                     staying on Account-{current}."
                ),
                false,
                0,
            ),
            "stay" => (
                "already-best",
                format!("Already on the account with the most remaining quota (Account-{current})."),
                false,
                1,
            ),
            "exhausted" => (
                "candidates-exhausted",
                format!("All accounts are at their {limits_label} — staying on Account-{current}."),
                false,
                2,
            ),
            _ => ("", String::new(), false, 0),
        };
        if !reason.is_empty() {
            if json {
                return stay(reason, message, warnings);
            }
            match emphasis {
                1 => crate::out!(
                    "{} (Account-{current}).",
                    accent("Already on the account with the most remaining quota")
                ),
                2 => style::warning(&message),
                _ if rotate_hint => crate::out!("{}", dimmed(&format!("{message} Run cswap switch to rotate."))),
                _ => crate::out!("{}", dimmed(&message)),
            }
            return Ok(None);
        }
        // "none": no other switchable account; rotation reports that.
    }

    // Rotation starts from the live account, so it never lands a no-op on
    // the slot the user is already on when the live login has drifted from
    // the recorded active slot.
    let active = roster.active_number().map(|n| n.to_string());
    let index = sequence
        .iter()
        .position(|n| *n == current)
        .or_else(|| active.and_then(|a| sequence.iter().position(|n| *n == a)))
        .unwrap_or(0);
    let view = if strategy == Some("next-available") { usage_by_account(app, &roster) } else { UsageView::default() };
    if strategy == Some("next-available") {
        warn_inert_models(&view, models, json, &mut warnings);
    }
    let mut next: Option<String> = None;
    let mut skipped_exhausted = false;
    for offset in 1..sequence.len() {
        let candidate = &sequence[(index + offset) % sequence.len()];
        if roster.disabled(candidate) {
            skip_note(candidate, "disabled", "", &mut warnings);
            continue;
        }
        if !app.account_is_switchable(&roster, candidate) {
            skip_note(candidate, "no stored credentials/config", &readd_hint(candidate), &mut warnings);
            continue;
        }
        if app.login_ended(&roster, candidate) {
            skip_note(
                candidate,
                &format!("login ended, sign in again with cswap login {candidate}"),
                "",
                &mut warnings,
            );
            continue;
        }
        if strategy == Some("next-available") && view.headroom(candidate, models).is_some_and(|h| h <= 0.0) {
            skipped_exhausted = true;
            // Name what actually binds, so a config-driven skip is never mysterious.
            let at: Vec<String> =
                view.windows(candidate, models).into_iter().filter(|w| w.pct >= 100.0).map(|w| w.label).collect();
            let what = if models.is_empty() || at.is_empty() { "5h/7d".to_string() } else { at.join("/") };
            skip_note(candidate, &format!("at {what} limit"), "", &mut warnings);
            continue;
        }
        next = Some(candidate.clone());
        break;
    }
    let Some(next) = next else {
        if skipped_exhausted {
            let message = format!("All other accounts are at their {limits_label} — staying on Account-{current}.");
            if json {
                return stay("candidates-exhausted", message, warnings);
            }
            style::warning(&message);
            return Ok(None);
        }
        let message = "No other accounts have valid stored credentials/config.".to_string();
        if json {
            return stay("no-valid-target", message, warnings);
        }
        crate::out!("{}", dimmed(&format!("{message}\nRe-add a skipped slot with: cswap add --slot <number>")));
        return Ok(None);
    };

    // A rotation does not pick the slot it starts from, so this guards only
    // a sequence that lists that slot twice; a self-switch would pointlessly
    // rewrite the live credentials.
    let mut provenance = None;
    if next == current {
        match self_switch_action(app, &next, &current_email) {
            SelfSwitch::Reconcile(p) => provenance = Some(p),
            SelfSwitch::Noop => {
                let message = format!("Already on Account-{next} ({current_email})");
                if json {
                    return Ok(Some(SwitchResult::noop(
                        label,
                        "already-active",
                        Some(current_ref.clone()),
                        Some(current_ref.clone()),
                        message,
                        warnings,
                    )));
                }
                crate::out!("{} Account-{next} ({current_email})", accent("Already on"));
                return Ok(None);
            }
        }
    }
    finish(perform_switch(app, &next, !json, false, provenance, None)?, warnings)
}

/// `cswap switch <NUM|EMAIL|ALIAS> [--force]`: switch to a specific account.
/// `emit` controls human output; a result is always returned.
pub fn switch_to(
    app: &App,
    identifier: &str,
    emit: bool,
    interactive: bool,
    force: bool,
) -> Result<Option<SwitchResult>> {
    switch_checked(app, identifier, emit, interactive, force, None)
}

pub fn switch_checked(
    app: &App,
    identifier: &str,
    emit: bool,
    interactive: bool,
    force: bool,
    expected: Option<(&str, &str, &str)>,
) -> Result<Option<SwitchResult>> {
    let roster = app.roster_migrated()?.ok_or_else(|| Error::Config("No accounts are managed yet".into()))?;
    let target = if interactive {
        match accounts::resolve_interactive(&roster, identifier, "switch to")? {
            Some(t) => t,
            None => return Ok(None),
        }
    } else {
        let is_number = !identifier.is_empty() && identifier.chars().all(|c| c.is_ascii_digit());
        if !is_number && roster.find_by_alias(identifier).is_none() && !crate::roster::validate_email(identifier) {
            return Err(Error::Validation(format!("Invalid account identifier: {identifier}")));
        }
        roster.resolve_existing(identifier)?
    };
    let email = roster.email(&target);
    if expected.is_some_and(|(e, o, u)| e != email || o != roster.org_uuid(&target) || u != roster.uuid(&target)) {
        return Err(Error::Switch("The selected account changed. Refresh and try again.".into()));
    }
    let mut provenance = None;
    if !force {
        // A self-switch would back the live credentials up into the target
        // slot (destroying a freshly imported backup with a possibly stale
        // login) and then read them straight back.
        //
        // "Already on" is asked of the login, not of the config's label: a
        // target the config names while another slot's login is live is a
        // real switch, and the classifier keeps that login out of the
        // target's backup.
        if let Some(identity) = app.live_identity() {
            if app.active_slot(&roster, &identity, false).0.as_deref() == Some(target.as_str()) {
                match self_switch_action(app, &target, &email) {
                    SelfSwitch::Reconcile(p) => provenance = Some(p),
                    SelfSwitch::Noop => {
                        let r = AccountRef::new(&target, &email);
                        if emit {
                            crate::out!("{} Account-{target} ({email})", accent("Already on"));
                            crate::out!(
                                "{}",
                                dimmed(&format!(
                                    "To rewrite the live login from the stored backup (e.g. after an \
                                     import), run: cswap switch {target} --force"
                                ))
                            );
                        }
                        return Ok(Some(SwitchResult::noop(
                            "direct",
                            "already-active",
                            Some(r.clone()),
                            Some(r),
                            format!("Already on Account-{target} ({email})"),
                            Vec::new(),
                        )));
                    }
                }
            }
        }
    }
    let org = roster.org_uuid(&target);
    let uuid = roster.uuid(&target);
    let op = perform_switch(app, &target, emit, force, provenance, Some((&email, &org, &uuid)))?;
    let mut result = SwitchResult::from_op(op, "direct", Vec::new());
    if force && !result.switched {
        // A forced self-activation really rewrote the live credentials.
        result.reason = "activated".into();
        result.message = format!("Activated Account-{target} ({email}) from stored backup");
    }
    Ok(Some(result))
}
