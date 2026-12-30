//! One collect pass: read every account's stored credential, decide which
//! usage readings are due, fetch those concurrently, and record the results.
//!
//! Everything a surface shows (list, status, the dashboard, switch
//! strategies, the auto-switch loop) comes from one pass, so the account
//! list and the usage table can never disagree.

use std::collections::{HashMap, HashSet};
use std::thread;
use std::time::Duration;

use serde_json::Value;

use crate::app::App;
use crate::creds;
use crate::log;
use crate::oauth::{self, FetchError};
use crate::plans::{self, PlanResult, PlanStore};
use crate::refresh::{self, ActiveRefresh};
use crate::roster::Roster;
use crate::session;
use crate::settings::AutoSettings;
use crate::store::ActiveCredentials;
use crate::timefmt;
use crate::usage;
use crate::usage_store::{
    self, FetchRecord, Identities, PollInputs, ReserveMode, UsageEntry, SENTINEL_API_KEY, SENTINEL_FOREIGN,
    SENTINEL_KEYCHAIN_UNAVAILABLE, SENTINEL_NO_CREDENTIALS, SENTINEL_RELOGIN, SENTINEL_TOKEN_EXPIRED,
};

/// Fetches in one pass start this far apart, so a first run over many
/// accounts does not hit the endpoint as a single burst.
const FETCH_STAGGER: Duration = Duration::from_millis(100);

/// Which accounts a pass may fetch.
#[derive(Debug, Clone)]
pub enum Scope {
    All,
    Only(HashSet<String>),
    /// Read the store only.
    None,
}

/// Everything one pass learned.
#[derive(Clone)]
pub struct Collected {
    pub entries: HashMap<String, UsageEntry>,
    /// The slot of the live login, if it is managed.
    pub active_num: Option<String>,
    /// The credential read for each slot: the live one for the active slot,
    /// the stored backup otherwise. Empty when missing or unreadable.
    pub stored: HashMap<String, String>,
    /// Stored subscription plans, keyed as in the plan file.
    pub plans: crate::jsonio::Object,
    pub taken_at: f64,
}

impl Collected {
    pub fn entry(&self, num: &str) -> UsageEntry {
        self.entries.get(num).cloned().unwrap_or_default()
    }
}

/// The poll-plan inputs for the current settings: the lowest effective
/// switch line in the fleet decides how eagerly accounts are polled.
pub fn poll_inputs(app: &App, roster: &Roster) -> PollInputs {
    let auto = AutoSettings::from(&app.settings);
    let lowest = roster.numbers().iter().filter_map(|n| roster.policy(n).threshold).fold(auto.threshold, f64::min);
    PollInputs {
        threshold: lowest,
        weekly: auto.weekly_threshold,
        models: auto.models(),
        near_limit_interval: auto.near_limit_interval_seconds,
        busy: auto.near_limit_interval_seconds > 0.0 && claude_is_busy(),
    }
}

/// Whether Claude Code is working right now on the login this process
/// manages. Unknown (records without a status) counts as busy: polling a
/// little too eagerly is the smaller mistake.
pub fn claude_is_busy() -> bool {
    let (sessions, _) = session::scan_live_sessions(&crate::paths::claude_config_home());
    session::any_busy(&sessions).unwrap_or(true)
}

fn is_setup_token(credentials: &str) -> bool {
    creds::extract_refresh_token(credentials).is_none() && creds::scopes(credentials) == ["user:inference"]
}

fn log_request(app: &App, num: &str, token: &str, outcome: &str) {
    if app.settings.get_bool("usage.requestLog") {
        log::info(format!(
            "Usage request: {outcome} token {} slot {num} pid {}",
            creds::token_tag(token),
            std::process::id()
        ));
    }
}

fn get_usage(app: &App, num: &str, token: &str) -> Result<Option<Value>, FetchError> {
    let result = oauth::fetch_usage_raw(token);
    log_request(
        app,
        num,
        token,
        match &result {
            Ok(_) => "http-200",
            Err(e) => e.kind.as_str(),
        },
    );
    usage::build_usage_result(&result?, timefmt::now_epoch())
}

fn record_error(num: &str, error: FetchError) -> FetchRecord {
    let mut line = format!("Usage fetch failed for account {num}: {}", error.kind);
    if let Some(wait) = error.retry_after_s {
        line.push_str(&format!(", retry-after {wait:.0}s"));
    }
    if error.kind == "http-429" {
        line.push_str(" (usage-endpoint budget reached; backing off)");
    }
    log::warn(line);
    FetchRecord { error: Some(error.kind), retry_after_s: error.retry_after_s, ..Default::default() }
}

const DEAD: [&str; 2] = ["invalid_grant", "no_refresh_token"];
const DETERMINISTIC: [&str; 7] = [
    "store-unmirrored",
    "invalid_client",
    "consume-busy",
    "stash-unreadable",
    "stash-write-failed",
    "foreign-lineage",
    "live-login",
];

/// Fetch usage with a credential. `refreshable` lets a token the server
/// refused be renewed through the slot's consume gate.
fn try_fetch(app: &App, num: &str, email: &str, credentials: &str, refreshable: bool) -> FetchRecord {
    let Some(token) = creds::extract_access_token(credentials) else {
        return FetchRecord::error("no-access-token");
    };
    if is_setup_token(credentials) {
        // A setup-token can run inference but cannot read the usage endpoint.
        return FetchRecord::error("setup-token");
    }
    let has_refresh = creds::extract_refresh_token(credentials).is_some();
    let struck = |outcome: &oauth::RefreshOutcome| {
        outcome.consumed_fp.clone().or_else(|| creds::credential_fingerprint(credentials))
    };
    let refused = |outcome: &oauth::RefreshOutcome, fallback: &str| -> FetchRecord {
        match outcome.error.as_deref() {
            Some(kind) if DEAD.contains(&kind) => {
                FetchRecord { error: Some(kind.to_string()), struck_fp: struck(outcome), ..Default::default() }
            }
            Some(kind) if DETERMINISTIC.contains(&kind) => FetchRecord::error(kind),
            _ => FetchRecord::error(fallback),
        }
    };
    // The usage request always goes first, whether or not the stored expiry
    // has passed, and the refresh token is spent only on the server's own
    // 401. A refresh token is gone once sent: spending it ahead of a request
    // that then times out, or on a network that is failing, loses the login
    // for nothing. A timeout, a network error, a 429 or a 5xx spends nothing.
    match get_usage(app, num, &token) {
        Ok(usage) => FetchRecord::ok(usage),
        Err(error) if error.kind == "http-401" && refreshable && has_refresh => {
            // One refresh, one retry; never a second refresh.
            let outcome = refresh::consume_backup_grant(app, num, email, credentials);
            match outcome.credentials.as_deref().and_then(creds::extract_access_token) {
                None => refused(&outcome, "refresh-failed"),
                Some(fresh) => match get_usage(app, num, &fresh) {
                    Ok(usage) => FetchRecord::ok(usage),
                    Err(error) => record_error(num, error),
                },
            }
        }
        Err(error) => record_error(num, error),
    }
}

/// Fetch with a credential cswap may not refresh (a live session's, or the
/// default login seen from another profile). A refused token is remembered
/// so it is not sent again until its holder renews it.
fn read_only_fetch(app: &App, num: &str, email: &str, credentials: &str, entry: &UsageEntry) -> FetchRecord {
    let stamp = creds::access_token_fingerprint(credentials);
    if stamp.is_some() && stamp == entry.rejected_fingerprint {
        return FetchRecord::sentinel(SENTINEL_TOKEN_EXPIRED);
    }
    if creds::is_access_token_expired(credentials) {
        return FetchRecord::sentinel(SENTINEL_TOKEN_EXPIRED);
    }
    let record = try_fetch(app, num, email, credentials, false);
    if record.error.as_deref() == Some("http-401") {
        return FetchRecord {
            sentinel: Some(SENTINEL_TOKEN_EXPIRED.into()),
            rejected_fp: stamp,
            sent: true,
            ..Default::default()
        };
    }
    record
}

fn fetch_inactive(
    app: &App,
    num: &str,
    email: &str,
    org_uuid: &str,
    backup: &str,
    entry: &UsageEntry,
) -> (FetchRecord, String) {
    let dir = session::session_dir(&app.paths, num, email);
    let mut credentials = backup.to_string();
    let mut session_creds = session::read_session_credentials(&app.store, &dir);
    let mut live = !session::scan_live_sessions(&dir).0.is_empty();
    if session_creds.is_some() {
        if let Some((profile_email, profile_org)) = session::read_session_identity(&dir) {
            if profile_email != email || (!profile_org.is_empty() && !org_uuid.is_empty() && profile_org != org_uuid) {
                // The profile holds some other account's login: ignore it.
                session_creds = None;
                live = false;
            }
        }
    }
    if let (Some(profile), false) = (&session_creds, live) {
        // The session exited: capture what it rotated before using the slot.
        match session::adopt_session_credential(app, num, email, org_uuid) {
            Some(true) => {
                credentials = profile.clone();
                session_creds = None;
            }
            Some(false) => session_creds = None,
            None => {}
        }
    }
    if let Some(profile) = session_creds.filter(|c| creds::extract_access_token(c).is_some()) {
        // A session holds the live generation; only it may refresh.
        return (read_only_fetch(app, num, email, &profile, entry), profile);
    }
    if live || app.is_default_login_from_another_profile(email, org_uuid) {
        return (read_only_fetch(app, num, email, &credentials, entry), credentials);
    }
    (try_fetch(app, num, email, &credentials, true), credentials)
}

fn fetch_active(
    app: &App,
    roster: &Roster,
    num: &str,
    email: &str,
    org_uuid: &str,
    active: &ActiveCredentials,
) -> (FetchRecord, String) {
    let seen = active.value.clone().unwrap_or_default();
    // Whether this pass has sent a request for the account, for the usage
    // store's attempt accounting on sentinel outcomes.
    let mut sent = false;
    let mut forced: Option<FetchRecord> = None;
    if !creds::is_access_token_expired(&seen) {
        let record = try_fetch(app, num, email, &seen, false);
        if record.error.as_deref() != Some("http-401") {
            if record.error.is_none() && !active.degraded {
                // The server accepted this credential: keep the backup on
                // its lineage, and notice a login that is not this slot's.
                if refresh::resync_rotated_backup(app, roster, num, email, org_uuid, &seen) == Some(false) {
                    return (
                        FetchRecord { sentinel: Some(SENTINEL_FOREIGN.into()), sent: true, ..Default::default() },
                        seen,
                    );
                }
            } else if record.usage.is_some() && active.degraded {
                app.log_ignored_degraded_login(num, email, &seen);
            }
            return (record, seen);
        }
        forced = Some(record);
        sent = true;
    }
    let defer = |forced: Option<FetchRecord>, sent: bool| {
        forced.unwrap_or_else(|| FetchRecord {
            sentinel: Some(SENTINEL_TOKEN_EXPIRED.into()),
            sent,
            ..Default::default()
        })
    };
    if active.degraded {
        // The bytes may be a stale generation: never spend their grant.
        return (forced.unwrap_or_else(|| FetchRecord::sentinel(SENTINEL_KEYCHAIN_UNAVAILABLE)), seen);
    }
    match refresh::refresh_active(app, roster, num, email, org_uuid, &seen, forced.is_some()) {
        ActiveRefresh::Working(working) => {
            let record = try_fetch(app, num, email, &working, false);
            (record, working)
        }
        ActiveRefresh::Defer => (defer(forced, sent), seen),
        ActiveRefresh::KeychainUnavailable => {
            (forced.unwrap_or_else(|| FetchRecord::sentinel(SENTINEL_KEYCHAIN_UNAVAILABLE)), seen)
        }
        ActiveRefresh::Foreign => {
            (FetchRecord { sentinel: Some(SENTINEL_FOREIGN.into()), sent, ..Default::default() }, seen)
        }
        ActiveRefresh::LiveWriteFailed { posted } => (
            FetchRecord { sentinel: Some(SENTINEL_TOKEN_EXPIRED.into()), sent: sent || posted, ..Default::default() },
            seen,
        ),
        ActiveRefresh::Error { kind, struck_fp } => {
            (FetchRecord { error: Some(kind), struck_fp, ..Default::default() }, seen)
        }
    }
}

/// Fingerprint-bound dead verdict against EVERY stored source.
///
/// `Some(true)`: confirmed dead. `Some(false)`: confirmed not dead. `None`:
/// could not determine — when no stored source could be examined (backup
/// unreadable, or the live bytes withheld by a degraded active read),
/// "still struck" and "healed by a re-login we cannot see" are
/// observationally identical. Guessing either way is wrong for the other
/// case: `true` condemns an already-healed slot, `false` lets a caller's
/// heal branch erase a strike that may still hold. Callers treat `None` as
/// neither.
///
/// For an idle slot `stored` is the backup, the only source a strike can
/// bind to. The active slot has two: `stored` is the live credential, but
/// the fetch path's recovery can save and spend the BACKUP, so the strike
/// holds while ANY stored source still matches the struck generation.
/// Holding needs no read beyond `stored`; healing always re-reads the
/// backup fresh, because `stored` may be display-cached and a stale
/// fingerprint may only ever over-hold, never heal. A degraded read is not
/// "no source" — it is a source nobody looked at — so the degraded guard
/// stays above the no-source closing branch.
pub(crate) fn entry_token_dead(
    app: &App,
    entry: &UsageEntry,
    num: &str,
    email: &str,
    stored: &str,
    is_active: bool,
    active_read_degraded: bool,
) -> Option<bool> {
    if !entry.token_dead(None) {
        return Some(false);
    }
    // A degraded active read's bytes may be a superseded generation, so
    // they are not examined at all. Empty live bytes confirm nothing
    // either: their fingerprint is `None`, which binds unconditionally.
    // An idle slot's empty backup keeps confirming — there `stored` IS the
    // only source, and nothing is at stake in replacing it.
    if (!stored.is_empty() || !is_active)
        && !(is_active && active_read_degraded)
        && entry.token_dead(creds::credential_fingerprint(stored).as_deref())
    {
        return Some(true);
    }
    let (backup, unreadable) = app.store.read_backup_ex(num, email);
    if unreadable {
        return None;
    }
    // The backup was read successfully and is not the degraded bytes, so a
    // match here confirms dead on its own, before any ambiguity verdict.
    if !backup.is_empty() && entry.token_dead(creds::credential_fingerprint(&backup).as_deref()) {
        return Some(true);
    }
    if is_active && active_read_degraded {
        return None;
    }
    if stored.is_empty() && backup.is_empty() {
        // No stored source exists: both reads succeeded and found nothing,
        // so answer the raw strike count.
        return Some(true);
    }
    Some(false)
}

/// Whether a quarantined active slot's live login is a usable credential of
/// another generation than the struck one. Such a slot is offered a fetch
/// despite its strike; the fetch saves the new login to the backup first.
/// False for an incomplete, expired or expiry-less live credential, for a
/// degraded read, and for a strike recorded without a fingerprint.
fn active_login_replaced(entry: &UsageEntry, live: &str, degraded: bool) -> bool {
    if degraded || !creds::has_oauth_token_pair(live) {
        return false;
    }
    if creds::access_token_expires_at_ms(live).is_none() || creds::is_access_token_expired(live) {
        return false;
    }
    !entry.token_dead(creds::credential_fingerprint(live).as_deref())
}

/// A look at a quarantined slot's session profile is reused this long,
/// whichever way it went.
const SESSION_LOGIN_RECHECK: Duration = Duration::from_secs(60);

/// Whether a quarantined slot's quiescent session profile holds a complete
/// login that is ahead of the backup and is not the struck generation. No
/// lock, no write.
fn session_login_waiting(app: &App, num: &str, email: &str, org_uuid: &str, entry: &UsageEntry) -> bool {
    let dir = session::session_dir(&app.paths, num, email);
    if !dir.is_dir() || !session::quiescent(&dir) {
        return false;
    }
    let Some(profile) = session::profile_ahead(app, num, email, org_uuid) else { return false };
    if session::read_session_identity(&dir).is_none() {
        return false;
    }
    !entry.token_dead(creds::credential_fingerprint(&profile).as_deref())
}

/// Take a renewed login from a quarantined slot's session profile into its
/// backup. Returns the backup now stored, for the caller to lift the
/// quarantine and fetch with; `None` leaves the slot quarantined with
/// nothing written.
fn take_up_session_login(app: &App, roster: &Roster, num: &str, entry: &UsageEntry) -> Option<String> {
    let email = roster.email(num);
    let org = roster.org_uuid(num);
    let key = (num.to_string(), email.clone());
    let recent = app
        .session_login_looks
        .lock()
        .ok()
        .and_then(|looks| looks.get(&key).copied())
        .filter(|(at, _)| at.elapsed() < SESSION_LOGIN_RECHECK);
    let waiting = match recent {
        Some((_, waiting)) => waiting,
        None => {
            let waiting = session_login_waiting(app, num, &email, &org, entry);
            if let Ok(mut looks) = app.session_login_looks.lock() {
                looks.insert(key.clone(), (std::time::Instant::now(), waiting));
            }
            waiting
        }
    };
    if !waiting {
        return None;
    }
    // The profile is re-read under the lock, so the reused look ends here
    // whatever happens: a failed attempt is not repeated every pass.
    if let Ok(mut looks) = app.session_login_looks.lock() {
        looks.insert(key, (std::time::Instant::now(), false));
    }
    let adopted = match crate::lock::FileLock::acquire(&app.paths.lock_file) {
        Ok(_lock) => session::adopt_session_credential_locked(app, num, &email, &org, Some(entry)),
        Err(_) => None,
    };
    let fresh = (adopted == Some(true))
        .then(|| app.store.read_backup_ex(num, &email))
        .filter(|(fresh, unreadable)| {
            !unreadable
                && creds::has_oauth_token_pair(fresh)
                && !entry.token_dead(creds::credential_fingerprint(fresh).as_deref())
        })
        .map(|(fresh, _)| fresh);
    if fresh.is_none() {
        log::info(format!(
            "Account {num}'s renewed session profile was not taken up this pass (incomplete or struck \
             credential, live session, or store busy); it is looked at again in a minute."
        ));
    }
    fresh
}

/// Fetch a subscription plan with a token that is already valid.
fn fetch_plan(credentials: &str, slot_uuid: &str, slot_org: &str) -> Option<PlanResult> {
    if creds::is_access_token_expired(credentials) || is_setup_token(credentials) {
        return None;
    }
    let token = creds::extract_access_token(credentials)?;
    Some(match oauth::fetch_plan(&token) {
        Ok(answer) if plans::answer_matches(&answer, slot_uuid, slot_org) => PlanResult::Plan(answer.plan),
        Ok(_) => PlanResult::Failed { retry_after_s: None },
        Err(retry_after_s) => PlanResult::Failed { retry_after_s },
    })
}

/// Run one collect pass over every account.
pub fn collect(app: &App, roster: &Roster, scope: &Scope, mode: ReserveMode, inputs: &PollInputs) -> Collected {
    collect_accounts(app, roster, roster.numbers(), scope, mode, inputs, None)
}

/// The active slot as a caller already established it with
/// [`App::active_slot`], and the read of the live store that decided it.
pub type KnownActive = (Option<String>, Option<ActiveCredentials>);

/// Run one collect pass over just `numbers`: for a surface that shows a
/// single account, reading every other account's credential is wasted work.
/// Such a surface has to know the active slot before it can name the
/// account, and hands its answer over as `known` so the live store is not
/// read (and attributed) a second time.
pub fn collect_accounts(
    app: &App,
    roster: &Roster,
    numbers: Vec<String>,
    scope: &Scope,
    mode: ReserveMode,
    inputs: &PollInputs,
    known: Option<KnownActive>,
) -> Collected {
    let now = timefmt::now_epoch();
    let identities: Identities = app.identities(roster);
    let (known_slot, known_active) = match known {
        Some((slot, active)) => (Some(slot), active),
        None => (None, None),
    };
    let label = if known_slot.is_some() { None } else { app.live_identity() };
    let read_live = known_active.is_none() && (label.is_some() || matches!(known_slot, Some(Some(_))));

    // Read every stored credential concurrently, the live one included: on
    // macOS each read is a `security` spawn, and a dozen in sequence is a
    // third of a second. Which slot is active is only known once the live
    // login has been read, so every slot's backup is read here; the active
    // one's is then simply not used (and, served from the read cache, is
    // what the attribution below consults when the login carries no ids).
    let (active, backups): (Option<ActiveCredentials>, HashMap<String, (String, bool)>) = if !app.platform.is_macos() {
        // A local file read costs less than creating a worker per account.
        let active = read_live.then(|| app.store.read_active());
        let backups = numbers.iter().map(|n| (n.clone(), app.store.read_backup_cached(n, &roster.email(n)))).collect();
        (active, backups)
    } else {
        thread::scope(|scope| {
            let live = read_live.then(|| scope.spawn(|| app.store.read_active()));
            let handles: Vec<_> = numbers
                .iter()
                .map(|n| {
                    let email = roster.email(n);
                    (n.clone(), scope.spawn(move || app.store.read_backup_cached(n, &email)))
                })
                .collect();
            let backups = handles.into_iter().map(|(n, h)| (n, h.join().unwrap_or_default())).collect();
            (live.and_then(|h| h.join().ok()), backups)
        })
    };
    // The active slot is the one whose login the live store holds, and its
    // credentials are that same read of the live store.
    let active = known_active.or(active);
    let active_num = match known_slot {
        Some(slot) => slot,
        None => match (&label, &active) {
            (Some(label), Some(active)) => app.slot_of_live_read(roster, label, active, true),
            _ => None,
        },
    };

    let mut stored: HashMap<String, String> = HashMap::new();
    let mut sentinels: HashMap<String, String> = HashMap::new();
    for num in &numbers {
        if roster.is_api_key(num) {
            sentinels.insert(num.clone(), SENTINEL_API_KEY.into());
            continue;
        }
        let (credentials, unreadable) = if Some(num) == active_num.as_ref() {
            match active.as_ref() {
                Some(a) => (a.value.clone().unwrap_or_default(), a.keychain_unavailable || a.value.is_none()),
                None => (String::new(), true),
            }
        } else {
            backups.get(num).cloned().unwrap_or_default()
        };
        if creds::login_account_ids(&credentials)
            .is_some_and(|(id, org)| roster.login_ids_fit(num, &id, &org) == Some(false))
        {
            sentinels.insert(num.clone(), SENTINEL_FOREIGN.into());
        } else if creds::extract_access_token(&credentials).is_none() {
            let sentinel = if creds::looks_like_api_key(&credentials) {
                SENTINEL_API_KEY
            } else if unreadable {
                SENTINEL_KEYCHAIN_UNAVAILABLE
            } else {
                SENTINEL_NO_CREDENTIALS
            };
            sentinels.insert(num.clone(), sentinel.into());
        }
        stored.insert(num.clone(), credentials);
    }

    let mut entries = app.usage.entries(&identities, &inputs.models, now);

    // Dead refresh tokens: quarantined until the credential is replaced.
    let active_degraded = active.as_ref().is_some_and(|a| a.keychain_unavailable || a.degraded);
    let mut healed: Identities = HashMap::new();
    let mut relogged: HashSet<String> = HashSet::new();
    for num in &numbers {
        if sentinels.contains_key(num) {
            continue;
        }
        let entry = entries.get(num).cloned().unwrap_or_default();
        if entry.auth_dead_strikes < usage_store::AUTH_DEAD_STRIKES {
            continue;
        }
        let credentials = stored.get(num).map(String::as_str).unwrap_or("");
        let is_active = Some(num) == active_num.as_ref();
        match entry_token_dead(app, &entry, num, &roster.email(num), credentials, is_active, active_degraded) {
            Some(true) => {
                if is_active && active_login_replaced(&entry, credentials, active_degraded) {
                    // A new live login is waiting to be saved for this slot:
                    // offered a fetch despite its strike below.
                    relogged.insert(num.clone());
                    continue;
                }
                // A `/login` or a refresh inside the slot's session profile
                // leaves the profile holding a good login while the backup stays
                // struck. Nothing else would ever look: a quarantined slot never
                // reaches the fetch path, where profiles are normally adopted.
                let may_fetch = match scope {
                    Scope::All => true,
                    Scope::Only(set) => set.contains(num),
                    Scope::None => false,
                };
                let renewed =
                    (may_fetch && !is_active).then(|| take_up_session_login(app, roster, num, &entry)).flatten();
                match (renewed, identities.get(num)) {
                    (Some(fresh), Some(identity)) => {
                        stored.insert(num.clone(), fresh);
                        healed.insert(num.clone(), identity.clone());
                    }
                    _ => {
                        sentinels.insert(num.clone(), SENTINEL_RELOGIN.into());
                    }
                }
            }
            // Cannot determine: do not confirm the strike (it condemns an
            // already-healed slot) and do not heal it (it erases one that may
            // still hold). A new live login waits too, because an unreadable
            // backup is not written over. No sentinel, so the last-good
            // reading keeps serving; recovery is the next readable backup
            // read (after a degraded live read, the next clean one).
            None => {}
            Some(false) => {
                // Struck, but no stored source still matches the condemned
                // generation: the fingerprint healed the verdict. Clear the
                // stale strike row too, strike-only and re-checked under the
                // store lock, so display and fetch eligibility agree. This
                // observes a heal, it does not cause one, so it also runs on
                // a store-only pass; a row under another collector's lease is
                // left to it (empty `claims`).
                if let Some(identity) = identities.get(num) {
                    let one: Identities = HashMap::from([(num.clone(), identity.clone())]);
                    let expected = HashMap::from([(num.clone(), entry.struck_fingerprint.clone())]);
                    if app.usage.clear_dead_token_ex(&one, true, Some(&expected), Some(&HashMap::new()), now).is_ok() {
                        entries = app.usage.entries(&identities, &inputs.models, now);
                    }
                }
            }
        }
    }
    // A session login taken up above was saved by this pass, which no
    // store-only pass does.
    if !healed.is_empty() && !matches!(scope, Scope::None) && app.usage.clear_dead_token(&healed).is_ok() {
        entries = app.usage.entries(&identities, &inputs.models, now);
    }

    let requested: Vec<String> = numbers
        .iter()
        .filter(|n| !sentinels.contains_key(*n))
        .filter(|n| match scope {
            Scope::All => true,
            Scope::Only(set) => set.contains(*n),
            Scope::None => false,
        })
        .cloned()
        .collect();
    let claims = app.usage.reserve(&requested, &identities, mode, &relogged, now).unwrap_or_else(|e| {
        log::warn(format!("Could not reserve usage fetches: {e}"));
        HashMap::new()
    });

    // The active login is expired and nothing will refresh it this pass.
    if let Some(num) = &active_num {
        let entry = entries.get(num).cloned().unwrap_or_default();
        if !sentinels.contains_key(num)
            && !claims.contains_key(num)
            && !entry.held(now)
            && entry.last_error.as_deref() != Some(crate::usage_store::NO_PLAN)
            && stored.get(num).is_some_and(|c| creds::is_access_token_expired(c))
        {
            sentinels.insert(num.clone(), SENTINEL_TOKEN_EXPIRED.into());
            if active.as_ref().is_some_and(|a| a.degraded) {
                if let Some(live) = stored.get(num) {
                    app.log_ignored_degraded_login(num, &roster.email(num), live);
                }
            }
        }
    }

    let plan_store = PlanStore::new(&app.paths.cache_dir);
    let mut plan_table = plan_store.load();

    if !claims.is_empty() {
        let mut claimed: Vec<&String> = numbers.iter().filter(|n| claims.contains_key(*n)).collect();
        // The active account first: it is the one a decision waits on.
        claimed.sort_by_key(|n| Some(*n) != active_num.as_ref());
        let results: Vec<(String, FetchRecord, Option<PlanResult>, f64)> = thread::scope(|scope| {
            let handles: Vec<_> = claimed
                .iter()
                .enumerate()
                .map(|(i, num)| {
                    let num = (*num).clone();
                    let email = roster.email(&num);
                    let org = roster.org_uuid(&num);
                    let uuid = roster.uuid(&num);
                    let is_active = Some(&num) == active_num.as_ref();
                    let credentials = stored.get(&num).cloned().unwrap_or_default();
                    let entry = entries.get(&num).cloned().unwrap_or_default();
                    let plan_due = PlanStore::is_due(PlanStore::record(&plan_table, &email, &org), now);
                    let active_ref = active.as_ref();
                    scope.spawn(move || {
                        thread::sleep(FETCH_STAGGER * i as u32);
                        let started = timefmt::now_epoch();
                        let (record, working) = match (is_active, active_ref) {
                            (true, Some(active)) => fetch_active(app, roster, &num, &email, &org, active),
                            _ => fetch_inactive(app, &num, &email, &org, &credentials, &entry),
                        };
                        let plan = if plan_due && record.error.is_none() && record.sentinel.is_none() {
                            fetch_plan(&working, &uuid, &org)
                        } else {
                            None
                        };
                        (num, record, plan, started)
                    })
                })
                .collect();
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        });

        let mut records: HashMap<String, FetchRecord> = HashMap::new();
        let mut poll_plans: HashMap<String, (f64, f64)> = HashMap::new();
        let mut plan_results = Vec::new();
        let done = timefmt::now_epoch();
        for (num, record, plan, started) in results {
            if record.error.is_none() && record.sentinel.is_none() {
                let entry = entries.get(&num).cloned().unwrap_or_default();
                poll_plans.insert(
                    num.clone(),
                    usage_store::plan_after_fetch(
                        &usage_store::Polled {
                            prev_interval: entry.poll_interval_s,
                            prev_usage: entry.last_good.as_ref(),
                            new_usage: record.usage.as_ref(),
                            is_active: Some(&num) == active_num.as_ref(),
                            recent_429: entry.recent_429(done),
                            requests_last_hour: entry.requests_last_hour,
                        },
                        inputs,
                        done,
                    ),
                );
            }
            if let Some(plan) = plan {
                plan_results.push((roster.email(&num), roster.org_uuid(&num), started, plan));
            }
            records.insert(num, record);
        }
        if !plan_results.is_empty() {
            plan_store.merge(plan_results);
            plan_table = plan_store.load();
        }
        let accepted = app.usage.record(&records, &identities, &claims, &poll_plans, done).unwrap_or_else(|e| {
            log::warn(format!("Could not record usage: {e}"));
            HashSet::new()
        });
        entries = app.usage.entries(&identities, &inputs.models, done);
        for (num, record) in &records {
            if !accepted.contains(num) {
                continue;
            }
            if let Some(sentinel) = &record.sentinel {
                sentinels.insert(num.clone(), sentinel.clone());
            } else if record.error.as_deref().is_some_and(|k| DEAD.contains(&k)) {
                sentinels.insert(num.clone(), SENTINEL_RELOGIN.into());
            }
        }
        // A fetch that just returned invalid_grant advances the strike to
        // the threshold, which the pre-fetch scan could not see: surface
        // "re-login needed" in this pass. A `None` verdict (unreadable
        // backup on a struck active slot) sets no sentinel.
        for num in &accepted {
            let Some(entry) = entries.get(num) else { continue };
            if entry.auth_dead_strikes < usage_store::AUTH_DEAD_STRIKES {
                continue;
            }
            let creds_now = stored.get(num).map(String::as_str).unwrap_or("");
            let is_active = Some(num) == active_num.as_ref();
            if entry_token_dead(app, entry, num, &roster.email(num), creds_now, is_active, active_degraded)
                == Some(true)
            {
                sentinels.insert(num.clone(), SENTINEL_RELOGIN.into());
            }
        }
        // A re-logged slot with no recorded attempt this pass (not due, in
        // backoff, another collector's lease) is still quarantined.
        for num in relogged.difference(&accepted) {
            sentinels.insert(num.clone(), SENTINEL_RELOGIN.into());
        }
    } else {
        for num in &relogged {
            sentinels.insert(num.clone(), SENTINEL_RELOGIN.into());
        }
    }

    for (num, sentinel) in sentinels {
        entries.entry(num).or_default().sentinel = Some(sentinel);
    }
    Collected { entries, active_num, stored, plans: plan_table, taken_at: timefmt::now_epoch() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keychain::DirKeychain;
    use crate::paths::DataPaths;
    use crate::platform::Platform;
    use crate::settings::Settings;
    use crate::store::CredentialStore;
    use crate::usage_store::UsageStore;
    use serde_json::json;
    use std::fs;
    use std::path::Path;

    fn cred(name: &str) -> String {
        json!({"claudeAiOauth": {
            "accessToken": format!("sk-{name}"), "refreshToken": format!("rt-{name}"),
            "expiresAt": 9999999999000_i64}})
        .to_string()
    }

    fn app_at(root: &Path, platform: Platform) -> App {
        let paths = DataPaths::new(root.join("data"));
        fs::create_dir_all(&paths.root).unwrap();
        App {
            platform,
            store: CredentialStore::new(platform, paths.clone(), Box::new(DirKeychain::new(&root.join("kc")))),
            usage: UsageStore::new(&paths.cache_dir),
            settings: Settings::load(&paths.root),
            paths,
            verdicts: Default::default(),
            session_login_looks: Default::default(),
            ignored_logins: Default::default(),
            snapshot_cache: Default::default(),
        }
    }

    fn struck_on(credentials: &str) -> UsageEntry {
        UsageEntry {
            auth_dead_strikes: usage_store::AUTH_DEAD_STRIKES,
            struck_fingerprint: creds::credential_fingerprint(credentials),
            ..UsageEntry::default()
        }
    }

    #[test]
    fn an_unreadable_backup_cannot_determine_the_verdict() {
        let root = tempfile::tempdir().unwrap();
        let app = app_at(root.path(), Platform::MacOs);
        app.store.write_backup("2", "b@example.com", &cred("old")).unwrap();
        fs::write(root.path().join("kc/LOCKED"), "").unwrap();
        assert_eq!(app.store.read_backup_ex("2", "b@example.com"), (String::new(), true));
        let entry = struck_on(&cred("old"));
        assert_eq!(entry_token_dead(&app, &entry, "2", "b@example.com", &cred("live"), true, false), None);
    }

    #[test]
    fn a_degraded_read_leaves_the_verdict_to_the_backup() {
        let root = tempfile::tempdir().unwrap();
        let app = app_at(root.path(), Platform::MacOs);
        // The degraded read serves the struck generation while the backup
        // holds a new one: nothing examined can confirm or heal.
        app.store.write_backup("2", "b@example.com", &cred("new")).unwrap();
        let entry = struck_on(&cred("old"));
        assert_eq!(entry_token_dead(&app, &entry, "2", "b@example.com", &cred("old"), true, true), None);
        // The flag says nothing about an idle slot's backup.
        assert_eq!(entry_token_dead(&app, &entry, "2", "b@example.com", &cred("new"), false, true), Some(false));
        // A backup still holding the struck generation confirms on its own.
        app.store.write_backup("2", "b@example.com", &cred("old")).unwrap();
        assert_eq!(entry_token_dead(&app, &entry, "2", "b@example.com", &cred("old"), true, true), Some(true));
    }

    #[test]
    fn an_empty_live_credential_does_not_confirm_a_strike() {
        let root = tempfile::tempdir().unwrap();
        let app = app_at(root.path(), Platform::MacOs);
        app.store.write_backup("2", "b@example.com", &cred("new")).unwrap();
        let entry = struck_on(&cred("old"));
        assert_eq!(entry_token_dead(&app, &entry, "2", "b@example.com", "", true, false), Some(false));
        // With no stored source at all, the strike count answers.
        app.store.delete_backup("2", "b@example.com");
        assert_eq!(entry_token_dead(&app, &entry, "2", "b@example.com", "", true, false), Some(true));
    }

    #[test]
    fn a_store_only_pass_heals_the_strike_and_keeps_the_backoff() {
        let root = tempfile::tempdir().unwrap();
        let app = app_at(root.path(), Platform::Linux);
        let mut roster = Roster::empty();
        roster.set_sequence(vec![2]);
        roster
            .accounts_mut()
            .insert("2".into(), json!({"email": "b@example.com", "uuid": "u2", "organizationUuid": ""}));
        app.store.write_backup("2", "b@example.com", &cred("old")).unwrap();
        let ids: Identities = HashMap::from([("2".to_string(), ("b@example.com".to_string(), String::new()))]);
        let now = timefmt::now_epoch();
        let claims = app.usage.reserve(&["2".to_string()], &ids, ReserveMode::OnDemand, &HashSet::new(), now).unwrap();
        let mut dead = FetchRecord::error("invalid_grant");
        dead.struck_fp = creds::credential_fingerprint(&cred("old"));
        dead.retry_after_s = Some(1800.0);
        app.usage.record(&HashMap::from([("2".to_string(), dead)]), &ids, &claims, &HashMap::new(), now).unwrap();
        let deadline = app.usage.entries(&ids, &[], now)["2"].backoff_until;
        assert!(deadline.is_some());

        // The login was replaced elsewhere; a store-only pass observes it.
        app.store.write_backup("2", "b@example.com", &cred("new")).unwrap();
        let inputs = poll_inputs(&app, &roster);
        let collected =
            collect_accounts(&app, &roster, vec!["2".to_string()], &Scope::None, ReserveMode::OnDemand, &inputs, None);
        assert_ne!(collected.entry("2").sentinel.as_deref(), Some(SENTINEL_RELOGIN));
        let row = &app.usage.entries(&ids, &[], timefmt::now_epoch())["2"];
        assert_eq!(row.auth_dead_strikes, 0);
        assert_eq!(row.backoff_until, deadline);
        assert_eq!(row.last_error.as_deref(), Some("invalid_grant"));
    }
}

/// The decision value of every account: the map switch strategies and the
/// auto-switch engine reason over.
pub fn decisions(collected: &Collected, numbers: &[String]) -> HashMap<String, usage_store::Decision> {
    let now = collected.taken_at;
    numbers.iter().map(|n| (n.clone(), collected.entry(n).decision(now))).collect()
}
