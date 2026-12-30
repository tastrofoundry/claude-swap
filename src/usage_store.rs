//! The shared usage cache (`cache/usage.json`) and its polling discipline.
//!
//! The usage endpoint allows only a few dozen reads an hour, shared by every
//! process holding the same login. So readings are cached on disk, every
//! fetch is leased (`reserve`) before it is made and fenced when it is
//! recorded, failures back off, and each account carries its own poll plan.
//! The file format (schema 2) is the Python tool's, so a dashboard in one
//! tool and an auto-switcher in the other share one budget.
//!
//! Reads are lock-free; every write is read-modify-write under
//! `cache/.usage.lock`. Network is never performed while that lock is held.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::error::Result;
use crate::fsutil;
use crate::jsonio::{self, JsonRead, Object};
use crate::lock::FileLock;
use crate::usage::{self, Lines};

/// A reading this fresh is served without a fetch.
pub const SERVE_TTL_S: f64 = 180.0;
/// A reading this fresh is trusted for switch decisions.
pub const STALE_OK_S: f64 = 300.0;
const TRUST_MAX_AGE_S: f64 = 3600.0;
const RATE_LIMIT_TRUST_MAX_AGE_S: f64 = 7200.0;
const CLAIM_TTL_S: f64 = 90.0;
const LEGACY_CLAIM_TTL_S: f64 = 10.0;
const BACKOFF_BASE_S: f64 = 30.0;
pub const NO_PLAN: &str = "oauth_not_allowed_for_organization";
const BACKOFF_CAP_S: f64 = 600.0;
const BACKOFF_MAX_SHIFT: i64 = 32;
const EDGE_BACKOFF_S: f64 = 300.0;
const RETRY_AFTER_MARGIN_S: f64 = 900.0;
const RETRY_AFTER_FLOOR_CAP_S: f64 = 4500.0;
/// One permanent refresh failure quarantines a slot.
pub const AUTH_DEAD_STRIKES: i64 = 1;
/// Cap on fetch attempts per identity per trailing hour, on top of every
/// cadence and backoff rule, so no caller can push a burst past what the
/// endpoint admits (30 from a rested identity). The steady cadence stays
/// well under it.
pub const ATTEMPTS_PER_HOUR_MAX: usize = 28;
pub const ATTEMPT_WINDOW_S: f64 = 3600.0;
const SCHEMA_VERSION: i64 = 2;

pub const SENTINEL_NO_CREDENTIALS: &str = "no credentials";
pub const SENTINEL_TOKEN_EXPIRED: &str = "token expired";
pub const SENTINEL_API_KEY: &str = "api key";
pub const SENTINEL_KEYCHAIN_UNAVAILABLE: &str = "keychain unavailable";
pub const SENTINEL_RELOGIN: &str = "re-login needed";
pub const SENTINEL_FOREIGN: &str = "foreign credential";

/// `(email, organizationUuid)` per slot: a row is only valid for the account
/// it was recorded for, so a slot reused for another account starts clean.
pub type Identities = HashMap<String, (String, String)>;

/// What a decision may use for an account.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// A derived state that replaces the numbers entirely.
    Sentinel(String),
    Usage(Value),
    /// No reading fresh enough to act on.
    Unknown,
}

impl Decision {
    pub fn usage(&self) -> Option<&Value> {
        match self {
            Decision::Usage(v) => Some(v),
            _ => None,
        }
    }

    pub fn sentinel(&self) -> Option<&str> {
        match self {
            Decision::Sentinel(s) => Some(s),
            _ => None,
        }
    }
}

/// The read model of one account's row.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageEntry {
    pub sentinel: Option<String>,
    pub last_good: Option<Value>,
    pub fetched_at: Option<f64>,
    pub last_attempt_at: Option<f64>,
    pub consecutive_failures: i64,
    pub last_error: Option<String>,
    pub backoff_until: Option<f64>,
    pub next_poll_at: Option<f64>,
    pub poll_interval_s: Option<f64>,
    pub last_429_at: Option<f64>,
    pub auth_dead_strikes: i64,
    pub struck_fingerprint: Option<String>,
    pub rejected_fingerprint: Option<String>,
    pub trust_extended: bool,
    pub live_claim: bool,
    pub held_until: Option<f64>,
    /// Attempts still inside the trailing hour (the count reserve refuses
    /// on at [`ATTEMPTS_PER_HOUR_MAX`]), so a read-model consumer can honour
    /// the same cap without a second copy of the count.
    pub attempts_in_window: usize,
    /// Usage requests this tool made for the account in the trailing hour.
    pub requests_last_hour: usize,
    /// Whether a row exists for this identity at all.
    pub exists: bool,
}

impl UsageEntry {
    pub fn age_s(&self, now: f64) -> Option<f64> {
        self.fetched_at.map(|t| now - t)
    }

    pub fn held(&self, now: f64) -> bool {
        self.held_until.is_some_and(|t| now < t)
    }

    pub fn in_backoff(&self, now: f64) -> bool {
        self.backoff_until.is_some_and(|t| now < t)
    }

    /// Sentinel if any; else the last reading while it is fresh or its trust
    /// is extended; else unknown.
    pub fn decision(&self, now: f64) -> Decision {
        if let Some(s) = &self.sentinel {
            return Decision::Sentinel(s.clone());
        }
        match (&self.last_good, self.age_s(now)) {
            (Some(usage), Some(age)) if age <= STALE_OK_S || self.trust_extended => Decision::Usage(usage.clone()),
            _ => Decision::Unknown,
        }
    }

    /// A 429 was seen within the last hour (measured from the end of its
    /// backoff when that is later).
    pub fn recent_429(&self, now: f64) -> bool {
        let Some(last) = self.last_429_at else { return false };
        let anchor = match self.backoff_until {
            Some(b) if self.last_error.as_deref() == Some("http-429") && b > last => b,
            _ => last,
        };
        now < anchor + 3600.0
    }

    /// Whether the dead-token strike binds a credential with this lineage. A
    /// strike recorded without a fingerprint binds unconditionally; one
    /// recorded for a different generation does not.
    pub fn token_dead(&self, stored_fp: Option<&str>) -> bool {
        if self.auth_dead_strikes < AUTH_DEAD_STRIKES {
            return false;
        }
        !matches!((stored_fp, self.struck_fingerprint.as_deref()), (Some(a), Some(b)) if a != b)
    }
}

/// The outcome of one fetch, to be recorded.
#[derive(Debug, Clone, Default)]
pub struct FetchRecord {
    pub usage: Option<Value>,
    pub error: Option<String>,
    pub retry_after_s: Option<f64>,
    /// A derived state for this pass; never persisted.
    pub sentinel: Option<String>,
    /// On a sentinel: did the pass send a request for this account? One
    /// that sent none gives its attempt back to the hourly cap.
    pub sent: bool,
    /// Lineage of the blob whose refresh was permanently refused.
    pub struck_fp: Option<String>,
    /// Access token the server refused for a credential cswap may not refresh.
    pub rejected_fp: Option<String>,
}

impl FetchRecord {
    pub fn ok(usage: Option<Value>) -> Self {
        FetchRecord { usage, ..Default::default() }
    }

    pub fn error(kind: &str) -> Self {
        FetchRecord { error: Some(kind.to_string()), ..Default::default() }
    }

    pub fn sentinel(s: &str) -> Self {
        FetchRecord { sentinel: Some(s.to_string()), ..Default::default() }
    }
}

/// Which accounts a pass may fetch.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ReserveMode {
    /// On-demand surfaces (`list`, `status`, dashboards): only a stale
    /// reading whose plan is due. Opening five dashboards costs nothing.
    OnDemand,
    /// The auto-switch loop's baseline tick.
    Scheduled,
    /// A decision is imminent: anything due or stale.
    Urgent,
}

pub struct UsageStore {
    dir: PathBuf,
}

fn f(row: &Object, key: &str) -> Option<f64> {
    row.get(key).and_then(Value::as_f64)
}

fn s(row: &Object, key: &str) -> Option<String> {
    row.get(key).and_then(Value::as_str).map(str::to_string)
}

fn i(row: &Object, key: &str) -> i64 {
    row.get(key).and_then(Value::as_i64).unwrap_or(0)
}

/// The row's `attempts` ledger, filtered to timestamps still inside the
/// trailing hour. A row with no ledger (stored without one, or never
/// fetched) reads as empty rather than refusing it. A stamp from a clock
/// that ran ahead does not count.
fn pruned_attempts(row: &Object, now: f64) -> Vec<f64> {
    let cutoff = now - ATTEMPT_WINDOW_S;
    row.get("attempts")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_f64).filter(|t| cutoff < *t && *t <= now).collect())
        .unwrap_or_default()
}

/// When this tool's usage requests for a row went out, within the trailing
/// hour. Kept so that urgent polling can stop short of the endpoint's budget.
fn request_times(row: &Object, now: f64) -> Vec<f64> {
    row.get("requestTimes")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_f64).filter(|t| now - t < 3600.0 && *t <= now + 60.0).collect())
        .unwrap_or_default()
}

fn row_matches(row: &Object, identity: &(String, String)) -> bool {
    jsonio::get_str(row, "email") == identity.0 && jsonio::get_str(row, "organizationUuid") == identity.1
}

fn fresh_row(identity: &(String, String)) -> Object {
    let mut row = Object::new();
    row.insert("email".into(), json!(identity.0));
    row.insert("organizationUuid".into(), json!(identity.1));
    row
}

fn live_claim(row: &Object, now: f64) -> bool {
    match row.get("claimUntil") {
        Some(v) if !v.is_null() => v.as_f64().is_some_and(|until| now < until),
        _ => f(row, "lastAttemptAt").is_some_and(|at| now - at < LEGACY_CLAIM_TTL_S),
    }
}

/// How long to stay away after the n-th consecutive failure.
pub fn failure_backoff(failures: i64, retry_after_s: Option<f64>, rate_limited: bool) -> f64 {
    let shift = (failures - 1).clamp(0, BACKOFF_MAX_SHIFT);
    let computed = (BACKOFF_BASE_S * 2f64.powi(shift as i32)).min(BACKOFF_CAP_S);
    match retry_after_s {
        None => computed,
        Some(0.0) => {
            if rate_limited {
                computed.clamp(EDGE_BACKOFF_S, BACKOFF_CAP_S)
            } else {
                computed
            }
        }
        Some(ra) => {
            let mut asked = ra;
            if ra > BACKOFF_CAP_S && rate_limited {
                asked = ra + RETRY_AFTER_MARGIN_S;
            }
            asked = asked.min(if rate_limited { RETRY_AFTER_FLOOR_CAP_S } else { 3600.0 });
            asked.max(computed)
        }
    }
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    let _ = getrandom::fill(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

impl UsageStore {
    pub fn new(cache_dir: &Path) -> Self {
        UsageStore { dir: cache_dir.to_path_buf() }
    }

    fn file(&self) -> PathBuf {
        self.dir.join("usage.json")
    }

    fn lock(&self) -> Result<FileLock> {
        FileLock::acquire(&self.dir.join(".usage.lock"))
    }

    /// The accounts table. Unreadable or another schema reads as empty.
    fn read_accounts(&self) -> Object {
        match jsonio::read_object(&self.file()) {
            JsonRead::Ok(doc) if doc.get("schemaVersion").and_then(Value::as_i64) == Some(SCHEMA_VERSION) => {
                doc.get("accounts").and_then(Value::as_object).cloned().unwrap_or_default()
            }
            _ => Object::new(),
        }
    }

    fn write_accounts(&self, accounts: Object) -> Result<()> {
        fsutil::create_private_dir(&self.dir)?;
        let mut doc = Object::new();
        doc.insert("schemaVersion".into(), json!(SCHEMA_VERSION));
        doc.insert("accounts".into(), Value::Object(accounts));
        jsonio::write_object(&self.file(), &doc)
    }

    fn entry_from(row: &Object, models: &[String], now: f64) -> UsageEntry {
        let last_good = row.get("lastGood").filter(|v| v.is_object()).cloned();
        let fetched_at = f(row, "fetchedAt");
        let last_error = s(row, "lastError");
        let consecutive_failures = i(row, "consecutiveFailures");
        let next_poll_at = f(row, "nextPollAt");
        let held_until = f(row, "heldUntil");
        let claim = live_claim(row, now);
        let age = fetched_at.map(|t| now - t);
        let within_ceiling = match (age, fetched_at) {
            (Some(age), Some(fetched)) => {
                if last_error.as_deref() == Some("http-429") {
                    // Behind a 429 the numbers stay trusted until the first
                    // window resets, or two hours, whichever comes first.
                    let ceiling = fetched + RATE_LIMIT_TRUST_MAX_AGE_S;
                    let limit = last_good
                        .as_ref()
                        .and_then(|u| usage::earliest_reset(u, models))
                        .map_or(ceiling, |reset| reset.min(ceiling));
                    now < limit
                } else {
                    age <= TRUST_MAX_AGE_S
                }
            }
            _ => false,
        };
        // At nextPollAt the entry is due, but a tick can be minutes away:
        // its staleness stays scheduler-chosen until the poll was attempted
        // or one poll interval has passed, so a declined row does not hold
        // off the unknown-path takeover.
        let poll_interval_s = f(row, "pollIntervalS");
        let last_attempt_at = f(row, "lastAttemptAt");
        let poll_grace_s = poll_interval_s.unwrap_or(0.0).max(POST_429_MIN_INTERVAL_S);
        let poll_untried =
            next_poll_at.is_some_and(|t| now < t + poll_grace_s && last_attempt_at.is_none_or(|a| a < t));
        let trust_extended = within_ceiling
            && (consecutive_failures > 0
                || next_poll_at.is_some_and(|t| now < t)
                || poll_untried
                || claim
                || held_until.is_some_and(|t| now < t));
        UsageEntry {
            sentinel: None,
            last_good,
            fetched_at,
            last_attempt_at,
            consecutive_failures,
            last_error,
            backoff_until: f(row, "backoffUntil"),
            next_poll_at,
            poll_interval_s,
            last_429_at: f(row, "last429At"),
            auth_dead_strikes: i(row, "authDeadStrikes"),
            struck_fingerprint: s(row, "struckFingerprint"),
            rejected_fingerprint: s(row, "rejectedFingerprint"),
            trust_extended,
            live_claim: claim,
            held_until,
            attempts_in_window: pruned_attempts(row, now).len(),
            requests_last_hour: request_times(row, now).len(),
            exists: true,
        }
    }

    /// Read every requested account's entry. Lock-free.
    pub fn entries(&self, identities: &Identities, models: &[String], now: f64) -> HashMap<String, UsageEntry> {
        let accounts = self.read_accounts();
        identities
            .iter()
            .map(|(num, identity)| {
                let entry = accounts
                    .get(num)
                    .and_then(Value::as_object)
                    .filter(|row| row_matches(row, identity))
                    .map(|row| Self::entry_from(row, models, now))
                    .unwrap_or_default();
                (num.clone(), entry)
            })
            .collect()
    }

    /// Lease the accounts this pass may fetch: `{num: claim_id}`. One locked
    /// pass, so two processes never fetch the same account at once.
    pub fn reserve(
        &self,
        nums: &[String],
        identities: &Identities,
        mode: ReserveMode,
        struck_ok: &HashSet<String>,
        now: f64,
    ) -> Result<HashMap<String, String>> {
        if nums.is_empty() {
            return Ok(HashMap::new());
        }
        fsutil::create_private_dir(&self.dir)?;
        let _lock = self.lock()?;
        let mut accounts = self.read_accounts();
        let mut claims = HashMap::new();
        for num in nums {
            let Some(identity) = identities.get(num) else { continue };
            let existing = accounts.get(num).and_then(Value::as_object).filter(|row| row_matches(row, identity));
            let eligible = match existing {
                // A missing or mismatched row is a fresh start: always fetch.
                None => true,
                Some(row) => {
                    // The hourly attempt cap binds in every mode, forced or
                    // scheduled: a row that already spent its budget this
                    // trailing hour is ineligible however due or stale it
                    // looks.
                    let dead = !struck_ok.contains(num) && i(row, "authDeadStrikes") >= AUTH_DEAD_STRIKES;
                    let blocked = pruned_attempts(row, now).len() >= ATTEMPTS_PER_HOUR_MAX
                        || dead
                        || f(row, "backoffUntil").is_some_and(|t| now < t)
                        || f(row, "heldUntil").is_some_and(|t| now < t)
                        || live_claim(row, now);
                    if blocked {
                        false
                    } else {
                        let fetched = f(row, "fetchedAt");
                        let next = f(row, "nextPollAt");
                        let stale = fetched.is_none_or(|t| now - t > SERVE_TTL_S);
                        let poll_due = next.is_some_and(|t| now >= t);
                        // A plan far in the future relative to its own
                        // interval was written by a process that then slept.
                        let interval = f(row, "pollIntervalS").unwrap_or(600.0).max(600.0);
                        let overslept = next.is_some_and(|t| t > now + interval * 1.1 + 60.0);
                        match mode {
                            ReserveMode::OnDemand => stale && (poll_due || next.is_none() || overslept),
                            ReserveMode::Scheduled => poll_due || (stale && (next.is_none() || overslept)),
                            ReserveMode::Urgent => poll_due || stale,
                        }
                    }
                }
            };
            if !eligible {
                continue;
            }
            let mut row = existing.cloned().unwrap_or_else(|| fresh_row(identity));
            let claim_id = random_hex(16);
            row.insert("lastAttemptAt".into(), json!(now));
            let mut attempts = pruned_attempts(&row, now);
            attempts.push(now);
            row.insert("attempts".into(), json!(attempts));
            row.insert("claimId".into(), json!(claim_id));
            row.insert("claimUntil".into(), json!(now + CLAIM_TTL_S));
            accounts.insert(num.clone(), Value::Object(row));
            claims.insert(num.clone(), claim_id);
        }
        if !claims.is_empty() {
            self.write_accounts(accounts)?;
        }
        Ok(claims)
    }

    /// Record fetch outcomes. Fenced by the claim each fetch was leased
    /// under: a row whose claim has moved on belongs to another process and
    /// is left alone. Returns the slots whose outcome was accepted.
    pub fn record(
        &self,
        outcomes: &HashMap<String, FetchRecord>,
        identities: &Identities,
        claims: &HashMap<String, String>,
        plans: &HashMap<String, (f64, f64)>,
        now: f64,
    ) -> Result<HashSet<String>> {
        let mut accepted = HashSet::new();
        if outcomes.is_empty() {
            return Ok(accepted);
        }
        fsutil::create_private_dir(&self.dir)?;
        let _lock = self.lock()?;
        let mut accounts = self.read_accounts();
        for (num, outcome) in outcomes {
            let (Some(identity), Some(claim)) = (identities.get(num), claims.get(num)) else { continue };
            let Some(mut row) = accounts
                .get(num)
                .and_then(Value::as_object)
                .filter(|row| row_matches(row, identity))
                .filter(|row| row.get("claimId").and_then(Value::as_str) == Some(claim.as_str()))
                .cloned()
            else {
                continue;
            };
            row.insert("claimId".into(), Value::Null);
            row.insert("claimUntil".into(), json!(0.0));
            if outcome.sentinel.is_some() {
                if let Some(fp) = &outcome.rejected_fp {
                    row.insert("rejectedFingerprint".into(), json!(fp));
                }
                // The cap is on requests. A fenced outcome that sent none
                // takes back the stamp its reserve wrote.
                if !outcome.sent {
                    let last = f(&row, "lastAttemptAt");
                    let kept: Vec<f64> = pruned_attempts(&row, now).into_iter().filter(|t| Some(*t) != last).collect();
                    row.insert("attempts".into(), json!(kept));
                }
            } else {
                row.insert("lastAttemptAt".into(), json!(now));
                let mut sent = request_times(&row, now);
                sent.push(now);
                let keep = sent.len().saturating_sub(64);
                row.insert("requestTimes".into(), json!(sent[keep..]));
                match &outcome.error {
                    None => {
                        row.insert("lastGood".into(), outcome.usage.clone().unwrap_or(Value::Null));
                        row.insert("fetchedAt".into(), json!(now));
                        if let Some((next, interval)) = plans.get(num) {
                            row.insert("nextPollAt".into(), json!(next));
                            row.insert("pollIntervalS".into(), json!(interval));
                        }
                        row.insert("consecutiveFailures".into(), json!(0));
                        row.insert("lastError".into(), Value::Null);
                        row.insert("rejectedFingerprint".into(), Value::Null);
                        row.insert("authDeadStrikes".into(), json!(0));
                        let rejected_wait = outcome
                            .usage
                            .as_ref()
                            .and_then(|u| u.pointer("/rejected/retry_after_s"))
                            .and_then(Value::as_f64)
                            .filter(|w| *w > 0.0);
                        row.insert(
                            "backoffUntil".into(),
                            rejected_wait.map_or(Value::Null, |w| json!(now + w.min(RETRY_AFTER_FLOOR_CAP_S))),
                        );
                    }
                    Some(kind) => {
                        // A failure never touches lastGood / fetchedAt: the
                        // last-known numbers keep being served while trusted.
                        let failures = i(&row, "consecutiveFailures") + 1;
                        row.insert("consecutiveFailures".into(), json!(failures));
                        row.insert("lastError".into(), json!(kind));
                        let rate_limited = kind == "http-429";
                        if rate_limited {
                            row.insert("last429At".into(), json!(now));
                        }
                        row.insert(
                            "backoffUntil".into(),
                            json!(
                                now + if kind == NO_PLAN {
                                    86400.0
                                } else {
                                    failure_backoff(failures, outcome.retry_after_s, rate_limited)
                                }
                            ),
                        );
                        if kind == "invalid_grant" || kind == "no_refresh_token" {
                            row.insert("authDeadStrikes".into(), json!(i(&row, "authDeadStrikes") + 1));
                            row.insert(
                                "struckFingerprint".into(),
                                outcome.struck_fp.as_ref().map_or(Value::Null, |fp| json!(fp)),
                            );
                        }
                    }
                }
            }
            accounts.insert(num.clone(), Value::Object(row));
            accepted.insert(num.clone());
        }
        self.write_accounts(accounts)?;
        Ok(accepted)
    }

    /// A refusal outside the usage polling loop also binds this generation.
    pub fn record_rejection(&self, num: &str, identity: &(String, String), fingerprint: &str) -> Result<()> {
        fsutil::create_private_dir(&self.dir)?;
        let _lock = self.lock()?;
        let mut accounts = self.read_accounts();
        let mut row = accounts.get(num).and_then(Value::as_object).cloned().unwrap_or_else(|| fresh_row(identity));
        if !row_matches(&row, identity) {
            return Ok(());
        }
        row.insert("authDeadStrikes".into(), json!(AUTH_DEAD_STRIKES));
        row.insert("struckFingerprint".into(), json!(fingerprint));
        row.insert("lastError".into(), json!("invalid_grant"));
        accounts.insert(num.into(), Value::Object(row));
        self.write_accounts(accounts)
    }

    /// Lift a slot’s quarantine when its login is replaced.
    pub fn clear_dead_token(&self, identities: &Identities) -> Result<()> {
        self.clear_dead_token_ex(identities, false, None, None, crate::timefmt::now_epoch()).map(|_| ())
    }

    /// [`clear_dead_token`](Self::clear_dead_token) with the collector's
    /// guards. `strike_only` keeps `consecutiveFailures`/`lastError`/
    /// `backoffUntil`: a fingerprint that stopped matching is no evidence
    /// the server's 429 throttle lifted. `expected_fingerprints` re-checks
    /// `struckFingerprint` under this method's lock against what a lock-free
    /// read saw; a row that no longer matches is left alone. Without
    /// `claims` the row's lease goes with the strike (the caller replaced
    /// the credential itself); with `claims`, a named slot clears only while
    /// that lease is still its row's (and keeps it), and any other slot
    /// clears only while it still carries a strike and no live lease.
    /// Returns the slots cleared.
    pub fn clear_dead_token_ex(
        &self,
        identities: &Identities,
        strike_only: bool,
        expected_fingerprints: Option<&std::collections::HashMap<String, Option<String>>>,
        claims: Option<&std::collections::HashMap<String, String>>,
        now: f64,
    ) -> Result<std::collections::HashSet<String>> {
        let mut cleared = std::collections::HashSet::new();
        if identities.is_empty() || !self.file().exists() {
            return Ok(cleared);
        }
        let _lock = self.lock()?;
        let mut accounts = self.read_accounts();
        let mut changed = false;
        for (num, identity) in identities {
            let Some(Value::Object(row)) = accounts.get_mut(num) else { continue };
            if !row_matches(row, identity) {
                continue;
            }
            if let Some(expected) = expected_fingerprints {
                let want = expected.get(num).cloned().unwrap_or(None);
                if s(row, "struckFingerprint") != want {
                    continue; // the row moved since the caller's lock-free read
                }
            }
            match claims {
                None => {
                    row.insert("claimId".into(), Value::Null);
                    row.insert("claimUntil".into(), json!(0.0));
                }
                Some(map) if map.contains_key(num) => {
                    if s(row, "claimId").as_deref() != map.get(num).map(String::as_str) {
                        continue;
                    }
                }
                Some(_) => {
                    if i(row, "authDeadStrikes") == 0 || live_claim(row, now) {
                        continue;
                    }
                }
            }
            // Only a struck row speaks: every re-login and add calls this on
            // unstruck rows, and a line per call would bury the transitions.
            // Store-fact wording: this method never reads a credential, so it
            // claims no comparison it did not make.
            if i(row, "authDeadStrikes") >= AUTH_DEAD_STRIKES {
                crate::log::info(format!(
                    "Account {num} ({}) is out of quarantine: its dead-token strike was cleared, \
                     so it can be fetched again once any backoff ends.",
                    identity.0
                ));
            }
            cleared.insert(num.clone());
            row.insert("authDeadStrikes".into(), json!(0));
            row.insert("struckFingerprint".into(), Value::Null);
            if !strike_only {
                row.insert("consecutiveFailures".into(), json!(0));
                row.insert("lastError".into(), Value::Null);
                row.insert("backoffUntil".into(), Value::Null);
            }
            changed = true;
        }
        if changed {
            self.write_accounts(accounts)?;
        }
        Ok(cleared)
    }

    /// Pull a slot's next poll earlier (never later): used when an account
    /// becomes the active one and deserves the active cadence.
    pub fn pull_poll_plan(&self, num: &str, identity: &(String, String), next: f64, interval: f64) -> Result<()> {
        if !self.file().exists() {
            return Ok(());
        }
        let _lock = self.lock()?;
        let mut accounts = self.read_accounts();
        let Some(Value::Object(row)) = accounts.get_mut(num) else { return Ok(()) };
        if !row_matches(row, identity) || f(row, "nextPollAt").is_none_or(|t| t <= next) {
            return Ok(());
        }
        row.insert("nextPollAt".into(), json!(next));
        row.insert("pollIntervalS".into(), json!(interval));
        self.write_accounts(accounts)
    }

    /// Adopt a reading another machine took (`import-usage`). Returns whether
    /// the reading replaced the stored one (false: the local one is newer).
    pub fn adopt(
        &self,
        num: &str,
        identity: &(String, String),
        usage: &Value,
        age_s: f64,
        hold_s: Option<f64>,
        now: f64,
    ) -> Result<bool> {
        fsutil::create_private_dir(&self.dir)?;
        let _lock = self.lock()?;
        let mut accounts = self.read_accounts();
        let mut row = accounts
            .get(num)
            .and_then(Value::as_object)
            .filter(|row| row_matches(row, identity))
            .cloned()
            .unwrap_or_else(|| fresh_row(identity));
        let fetched_at = now - age_s;
        let adopted = f(&row, "fetchedAt").is_none_or(|stored| fetched_at > stored);
        if adopted {
            row.insert("lastGood".into(), usage.clone());
            row.insert("fetchedAt".into(), json!(fetched_at));
        }
        if let Some(hold) = hold_s {
            let stored_fetched = f(&row, "fetchedAt").unwrap_or(fetched_at);
            let mut until = (now + hold).min(stored_fetched + 3600.0);
            let all = vec!["all".to_string()];
            if let Some(reset) = row.get("lastGood").and_then(|u| usage::earliest_reset(u, &all)) {
                until = until.min(reset);
            }
            if until > now {
                row.insert("heldUntil".into(), json!(until));
            } else {
                row.remove("heldUntil");
            }
        }
        accounts.insert(num.to_string(), Value::Object(row));
        self.write_accounts(accounts)?;
        Ok(adopted)
    }
}

// -- poll plan ------------------------------------------------------------------

const MIN_INTERVAL_S: f64 = 180.0;
const URGENT_INTERVAL_S: f64 = 60.0;
const ACTIVE_MAX_INTERVAL_S: f64 = 300.0;
const CANDIDATE_DEFAULT_INTERVAL_S: f64 = 300.0;
const CANDIDATE_MAX_INTERVAL_S: f64 = 600.0;
const EXHAUSTED_INTERVAL_S: f64 = 600.0;
const MOVEMENT_DELTA_PCT: f64 = 1.0;
const JITTER_FRAC: f64 = 0.1;
const POST_429_MIN_INTERVAL_S: f64 = 360.0;
const POST_429_BACKOFF_MULT: f64 = 1.5;
const POST_429_MAX_INTERVAL_S: f64 = 1800.0;
/// Within this many points below a switch line an account is polled eagerly.
pub const ESCALATION_MARGIN_PCT: f64 = 15.0;
/// Slack added after a known reset before polling again.
pub const RESET_SLACK_S: f64 = 60.0;

/// The inputs the poll plan needs from the auto-switch settings.
#[derive(Debug, Clone, PartialEq)]
pub struct PollInputs {
    /// The lowest effective switch line in the fleet.
    pub threshold: f64,
    pub weekly: Option<f64>,
    pub models: Vec<String>,
    /// The tightest interval for the active account right under its line.
    pub near_limit_interval: f64,
    /// Whether Claude Code is working right now (quota is being spent).
    pub busy: bool,
}

/// Urgent polling stops once this many of this tool's own requests for an
/// account are inside the trailing hour. The endpoint admits roughly 28-30
/// per account per hour, and capacity only returns as requests age out, so
/// overrunning it blinds every surface for up to an hour.
const URGENT_BUDGET_PER_HOUR: usize = 22;
/// Within this many points of a switch line the active account is polled at
/// the near-limit interval; within the wider band, at twice that.
const NEAR_LINE_PCT: f64 = 2.0;
const NEAR_LINE_WIDE_PCT: f64 = 5.0;

pub fn random_unit() -> f64 {
    let mut b = [0u8; 8];
    if getrandom::fill(&mut b).is_err() {
        return 0.5;
    }
    (u64::from_le_bytes(b) >> 11) as f64 / (1u64 << 53) as f64
}

/// What is known about an account at the moment its reading came back.
pub struct Polled<'a> {
    pub prev_interval: Option<f64>,
    pub prev_usage: Option<&'a Value>,
    pub new_usage: Option<&'a Value>,
    pub is_active: bool,
    pub recent_429: bool,
    /// This tool's own usage requests for the account in the trailing hour.
    pub requests_last_hour: usize,
}

/// When to read an account again after a successful fetch:
/// `(next_poll_at, interval_s)`.
///
/// An account whose numbers are moving is read more often, an idle one less;
/// the active account near its switch line is read every minute; an
/// exhausted one waits for its reset.
pub fn plan_after_fetch(polled: &Polled, inputs: &PollInputs, now: f64) -> (f64, f64) {
    let Polled { prev_interval, prev_usage, new_usage, is_active, recent_429, requests_last_hour } = *polled;
    let default = if is_active { MIN_INTERVAL_S } else { CANDIDATE_DEFAULT_INTERVAL_S };
    let ceiling = if is_active { ACTIVE_MAX_INTERVAL_S } else { CANDIDATE_MAX_INTERVAL_S };
    let base = prev_interval.filter(|v| *v > 0.0).unwrap_or(default);
    let windows_of = |u: Option<&Value>| u.map(|u| usage::relevant_windows(u, &inputs.models)).unwrap_or_default();
    let prev_windows = windows_of(prev_usage);
    let new_windows = windows_of(new_usage);
    let binding_pct = |w: &[usage::Window]| usage::headroom_of(w).map(|h| 100.0 - h);
    let mut interval = match (binding_pct(&prev_windows), binding_pct(&new_windows)) {
        (Some(prev), Some(new)) if (new - prev).abs() >= MOVEMENT_DELTA_PCT => (base / 2.0).max(MIN_INTERVAL_S),
        (Some(_), Some(_)) => (base * 1.5).max(MIN_INTERVAL_S).min(ceiling),
        _ => default,
    };
    let lines = Lines { threshold: inputs.threshold, weekly: inputs.weekly, scale: inputs.threshold };
    let rising_in_band = new_windows.iter().any(|w| {
        prev_windows.iter().find(|p| p.label == w.label).is_some_and(|p| {
            w.pct - p.pct >= MOVEMENT_DELTA_PCT && w.pct >= lines.line_for(&w.label) - ESCALATION_MARGIN_PCT
        })
    });
    let may_hurry = is_active && !recent_429 && requests_last_hour < URGENT_BUDGET_PER_HOUR;
    if may_hurry && rising_in_band {
        interval = URGENT_INTERVAL_S;
    }
    // Right under a switch line while Claude Code is working, the crossing
    // can come at any moment: read as often as the budget allows.
    if may_hurry && inputs.busy {
        match usage::room(&new_windows, &lines) {
            Some(room) if room <= NEAR_LINE_PCT => interval = interval.min(inputs.near_limit_interval),
            Some(room) if room <= NEAR_LINE_WIDE_PCT => interval = interval.min(inputs.near_limit_interval * 2.0),
            _ => {}
        }
    }
    if recent_429 {
        interval =
            interval.max((base * POST_429_BACKOFF_MULT).max(POST_429_MIN_INTERVAL_S)).min(POST_429_MAX_INTERVAL_S);
    }
    let headroom = usage::headroom_of(&new_windows);
    let exhausted = headroom.is_some_and(|h| h <= 0.0);
    if exhausted {
        interval = interval.max(EXHAUSTED_INTERVAL_S);
    }
    let mut next = now + interval * (1.0 + JITTER_FRAC * (2.0 * random_unit() - 1.0));
    let resets = |filter: &dyn Fn(&usage::Window) -> bool| -> Vec<f64> {
        new_windows
            .iter()
            .filter(|w| filter(w))
            .filter_map(|w| w.resets_at.as_deref().and_then(crate::timefmt::parse_iso))
            .collect()
    };
    if exhausted {
        // Wait for the last of the spent windows to reset.
        if let Some(latest) =
            resets(&|w| w.pct >= 100.0).into_iter().fold(None, |a: Option<f64>, t| Some(a.map_or(t, |x| x.max(t))))
        {
            if latest > now {
                next = next.min(latest + RESET_SLACK_S);
            }
        }
    } else if let Some(earliest) = resets(&|_| true)
        .into_iter()
        .filter(|t| *t > now)
        .fold(None, |a: Option<f64>, t| Some(a.map_or(t, |x| x.min(t))))
    {
        next = next.min(earliest + RESET_SLACK_S);
    }
    (next, interval)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids() -> Identities {
        HashMap::from([("1".to_string(), ("a@x.com".to_string(), String::new()))])
    }

    fn usage(pct: f64) -> Value {
        json!({"five_hour": {"pct": pct}, "seven_day": {"pct": 10.0}})
    }

    fn reserve_one(store: &UsageStore, mode: ReserveMode, now: f64) -> HashMap<String, String> {
        store.reserve(&["1".to_string()], &ids(), mode, &HashSet::new(), now).unwrap()
    }

    fn seed_row(dir: &std::path::Path, num: &str, email: &str, fields: Value) {
        let path = dir.join("usage.json");
        let mut accounts = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|d| d.get("accounts").and_then(Value::as_object).cloned())
            .unwrap_or_default();
        let mut row = json!({"email": email, "organizationUuid": ""});
        for (k, v) in fields.as_object().unwrap() {
            row[k] = v.clone();
        }
        accounts.insert(num.to_string(), row);
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(&path, json!({"schemaVersion": 2, "accounts": accounts}).to_string()).unwrap();
    }

    #[test]
    fn at_the_hourly_cap_reserve_refuses_in_every_mode() {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::new(dir.path());
        let now = 1_000_000.0;
        let attempts: Vec<f64> = (0..ATTEMPTS_PER_HOUR_MAX).map(|i| now - i as f64 * 10.0).collect();
        seed_row(
            dir.path(),
            "1",
            "a@x.com",
            json!({"fetchedAt": now - SERVE_TTL_S - 1.0, "nextPollAt": now - 1.0, "attempts": attempts}),
        );
        assert_eq!(store.entries(&ids(), &[], now)["1"].attempts_in_window, ATTEMPTS_PER_HOUR_MAX);
        for mode in [ReserveMode::OnDemand, ReserveMode::Scheduled, ReserveMode::Urgent] {
            assert!(reserve_one(&store, mode, now).is_empty(), "{mode:?}");
        }
    }

    #[test]
    fn an_aged_out_attempt_frees_a_slot_and_the_new_stamp_is_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::new(dir.path());
        let now = 1_000_000.0;
        let mut attempts = vec![now - ATTEMPT_WINDOW_S - 1.0];
        attempts.extend((0..ATTEMPTS_PER_HOUR_MAX - 1).map(|i| now - i as f64 * 10.0));
        seed_row(
            dir.path(),
            "1",
            "a@x.com",
            json!({"fetchedAt": now - SERVE_TTL_S - 1.0, "nextPollAt": now - 1.0, "attempts": attempts}),
        );
        assert_eq!(reserve_one(&store, ReserveMode::OnDemand, now).len(), 1);
        let doc: Value = serde_json::from_slice(&std::fs::read(dir.path().join("usage.json")).unwrap()).unwrap();
        let recorded: Vec<f64> =
            doc["accounts"]["1"]["attempts"].as_array().unwrap().iter().filter_map(Value::as_f64).collect();
        assert!(recorded.contains(&now));
        assert!(recorded.iter().all(|t| *t > now - ATTEMPT_WINDOW_S), "{recorded:?}");
    }

    #[test]
    fn stamps_ahead_of_the_clock_do_not_count() {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::new(dir.path());
        let now = 1_000_000.0;
        let attempts: Vec<f64> = (0..ATTEMPTS_PER_HOUR_MAX).map(|i| now + 100.0 + i as f64).collect();
        seed_row(dir.path(), "1", "a@x.com", json!({"attempts": attempts}));
        assert_eq!(store.entries(&ids(), &[], now)["1"].attempts_in_window, 0);
        assert_eq!(reserve_one(&store, ReserveMode::Urgent, now).len(), 1);
    }

    #[test]
    fn a_row_without_an_attempts_ledger_remains_eligible() {
        // Rows written before the ledger existed (by either tool) carry no
        // `attempts` field: they read as no attempts, never as capped.
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::new(dir.path());
        let now = 1_000_000.0;
        seed_row(
            dir.path(),
            "1",
            "a@x.com",
            json!({"fetchedAt": now - SERVE_TTL_S - 1.0, "nextPollAt": now - 1.0, "lastGood": usage(40.0)}),
        );
        let entry = &store.entries(&ids(), &[], now)["1"];
        assert_eq!(entry.attempts_in_window, 0);
        assert_eq!(reserve_one(&store, ReserveMode::OnDemand, now).len(), 1);
    }

    #[test]
    fn a_sentinel_that_sent_nothing_is_not_counted_but_one_that_sent_is() {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::new(dir.path());
        let mut now = 1_000_000.0;
        for pass in 0..ATTEMPTS_PER_HOUR_MAX + 12 {
            let claims = reserve_one(&store, ReserveMode::Urgent, now);
            assert_eq!(claims.len(), 1, "pass {pass} was refused");
            let outcomes = HashMap::from([("1".to_string(), FetchRecord::sentinel(SENTINEL_TOKEN_EXPIRED))]);
            store.record(&outcomes, &ids(), &claims, &HashMap::new(), now).unwrap();
            now += 60.0;
        }
        assert_eq!(store.entries(&ids(), &[], now)["1"].attempts_in_window, 0);
        let claims = reserve_one(&store, ReserveMode::Urgent, now);
        let mut sent = FetchRecord::sentinel(SENTINEL_TOKEN_EXPIRED);
        sent.sent = true;
        store.record(&HashMap::from([("1".to_string(), sent)]), &ids(), &claims, &HashMap::new(), now).unwrap();
        assert_eq!(store.entries(&ids(), &[], now)["1"].attempts_in_window, 1);
    }

    #[test]
    fn a_due_poll_not_yet_attempted_keeps_its_trust_for_one_interval() {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::new(dir.path());
        let now = 1_000_000.0;
        let ids2: Identities = HashMap::from([
            ("1".to_string(), ("a@x.com".to_string(), String::new())),
            ("2".to_string(), ("b@x.com".to_string(), String::new())),
        ]);
        let due = now + 600.0;
        for num in ["1", "2"] {
            let claims = store.reserve(&[num.to_string()], &ids2, ReserveMode::OnDemand, &HashSet::new(), now).unwrap();
            let outcomes = HashMap::from([(num.to_string(), FetchRecord::ok(Some(usage(40.0))))]);
            let plans = HashMap::from([(num.to_string(), (due, 600.0))]);
            store.record(&outcomes, &ids2, &claims, &plans, now).unwrap();
        }
        // Within the plan, past the plain freshness window: trusted.
        assert_eq!(store.entries(&ids2, &[], now + 400.0)["1"].decision(now + 400.0), Decision::Usage(usage(40.0)));
        // Past nextPollAt the poll is due but may not have been tried yet:
        // still scheduler-chosen.
        assert_eq!(store.entries(&ids2, &[], due + 50.0)["1"].decision(due + 50.0), Decision::Usage(usage(40.0)));
        // Once slot 2's poll was attempted and no fresh fetch landed, it is not.
        store.reserve(&["2".to_string()], &ids2, ReserveMode::Urgent, &HashSet::new(), due + 50.0).unwrap();
        let after = due + 50.0 + CLAIM_TTL_S + 1.0;
        let entries = store.entries(&ids2, &[], after);
        assert_eq!(entries["1"].decision(after), Decision::Usage(usage(40.0)));
        assert_eq!(entries["2"].decision(after), Decision::Unknown);
        // Nor does an untried poll outlive one poll interval past its due time.
        assert_eq!(store.entries(&ids2, &[], due + 599.0)["1"].decision(due + 599.0), Decision::Usage(usage(40.0)));
        assert_eq!(store.entries(&ids2, &[], due + 601.0)["1"].decision(due + 601.0), Decision::Unknown);
    }

    #[test]
    fn a_fetch_is_leased_recorded_and_then_served_from_cache() {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::new(dir.path());
        let now = 1_000_000.0;
        let claims = reserve_one(&store, ReserveMode::OnDemand, now);
        assert_eq!(claims.len(), 1);
        // A second process cannot lease the same account while the claim lives.
        assert!(reserve_one(&store, ReserveMode::Urgent, now + 1.0).is_empty());
        let outcomes = HashMap::from([("1".to_string(), FetchRecord::ok(Some(usage(40.0))))]);
        let plans = HashMap::from([("1".to_string(), (now + 300.0, 300.0))]);
        let accepted = store.record(&outcomes, &ids(), &claims, &plans, now + 2.0).unwrap();
        assert!(accepted.contains("1"));
        let entry = &store.entries(&ids(), &[], now + 10.0)["1"];
        assert_eq!(entry.decision(now + 10.0), Decision::Usage(usage(40.0)));
        // Fresh: nothing to fetch on demand.
        assert!(reserve_one(&store, ReserveMode::OnDemand, now + 10.0).is_empty());
        // Stale and the plan is due: fetch again.
        assert_eq!(reserve_one(&store, ReserveMode::OnDemand, now + 400.0).len(), 1);
    }

    #[test]
    fn a_stale_claim_cannot_record() {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::new(dir.path());
        let now = 1_000_000.0;
        let old = reserve_one(&store, ReserveMode::OnDemand, now);
        // The lease expires and another process takes over.
        let new = reserve_one(&store, ReserveMode::Urgent, now + 200.0);
        assert_eq!(new.len(), 1);
        let outcomes = HashMap::from([("1".to_string(), FetchRecord::ok(Some(usage(99.0))))]);
        let accepted = store.record(&outcomes, &ids(), &old, &HashMap::new(), now + 201.0).unwrap();
        assert!(accepted.is_empty());
    }

    #[test]
    fn organization_without_plan_waits_one_day() {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::new(dir.path());
        let now = 1_000_000.0;
        let claims = reserve_one(&store, ReserveMode::OnDemand, now);
        let errors = HashMap::from([("1".to_owned(), FetchRecord::error(NO_PLAN))]);
        store.record(&errors, &ids(), &claims, &HashMap::new(), now).unwrap();
        assert!(reserve_one(&store, ReserveMode::Urgent, now + 86399.0).is_empty());
        assert_eq!(reserve_one(&store, ReserveMode::Urgent, now + 86400.0).len(), 1);
    }

    #[test]
    fn failures_back_off_and_keep_the_last_reading() {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::new(dir.path());
        let now = 1_000_000.0;
        let claims = reserve_one(&store, ReserveMode::OnDemand, now);
        let ok = HashMap::from([("1".to_string(), FetchRecord::ok(Some(usage(40.0))))]);
        store.record(&ok, &ids(), &claims, &HashMap::new(), now).unwrap();
        let later = now + 400.0;
        let claims = reserve_one(&store, ReserveMode::Urgent, later);
        let mut failure = FetchRecord::error("http-429");
        failure.retry_after_s = Some(0.0);
        store.record(&HashMap::from([("1".to_string(), failure)]), &ids(), &claims, &HashMap::new(), later).unwrap();
        let entry = &store.entries(&ids(), &[], later + 1.0)["1"];
        assert_eq!(entry.last_error.as_deref(), Some("http-429"));
        assert_eq!(entry.backoff_until, Some(later + 300.0));
        assert!(entry.recent_429(later + 1.0));
        // Still served: a failing account keeps its last-known numbers.
        assert_eq!(entry.decision(later + 1.0), Decision::Usage(usage(40.0)));
        // And is not fetched again inside the backoff.
        assert!(reserve_one(&store, ReserveMode::Urgent, later + 100.0).is_empty());
    }

    #[test]
    fn dead_token_strike_quarantines_until_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::new(dir.path());
        let now = 1_000_000.0;
        let claims = reserve_one(&store, ReserveMode::OnDemand, now);
        let mut dead = FetchRecord::error("invalid_grant");
        dead.struck_fp = Some("sha256:aaa".into());
        store.record(&HashMap::from([("1".to_string(), dead)]), &ids(), &claims, &HashMap::new(), now).unwrap();
        let entry = &store.entries(&ids(), &[], now + 4000.0)["1"];
        assert!(entry.token_dead(Some("sha256:aaa")));
        assert!(entry.token_dead(None));
        // A different generation is not condemned by the old strike.
        assert!(!entry.token_dead(Some("sha256:bbb")));
        assert!(reserve_one(&store, ReserveMode::Urgent, now + 4000.0).is_empty());
        store.clear_dead_token(&ids()).unwrap();
        assert_eq!(reserve_one(&store, ReserveMode::Urgent, now + 4000.0).len(), 1);
    }

    #[test]
    fn a_strike_only_clear_keeps_the_backoff_and_rechecks_the_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::new(dir.path());
        let now = 1_000_000.0;
        let claims = reserve_one(&store, ReserveMode::OnDemand, now);
        let mut dead = FetchRecord::error("invalid_grant");
        dead.struck_fp = Some("sha256:aaa".into());
        dead.retry_after_s = Some(1800.0);
        store.record(&HashMap::from([("1".to_string(), dead)]), &ids(), &claims, &HashMap::new(), now).unwrap();
        let deadline = store.entries(&ids(), &[], now)["1"].backoff_until;
        assert!(deadline.is_some());

        // The row moved since the caller's lock-free read: left alone.
        let moved = HashMap::from([("1".to_string(), Some("sha256:concurrent".to_string()))]);
        let cleared =
            store.clear_dead_token_ex(&ids(), true, Some(&moved), Some(&HashMap::new()), now + 4000.0).unwrap();
        assert!(cleared.is_empty());
        assert!(store.entries(&ids(), &[], now + 4000.0)["1"].token_dead(Some("sha256:aaa")));

        let expected = HashMap::from([("1".to_string(), Some("sha256:aaa".to_string()))]);
        let cleared =
            store.clear_dead_token_ex(&ids(), true, Some(&expected), Some(&HashMap::new()), now + 4000.0).unwrap();
        assert!(cleared.contains("1"));
        let entry = &store.entries(&ids(), &[], now + 4000.0)["1"];
        assert_eq!(entry.auth_dead_strikes, 0);
        assert_eq!(entry.backoff_until, deadline);
        assert_eq!(entry.last_error.as_deref(), Some("invalid_grant"));
    }

    #[test]
    fn a_collector_clear_leaves_a_leased_row_to_its_holder() {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::new(dir.path());
        let now = 1_000_000.0;
        let claims = reserve_one(&store, ReserveMode::OnDemand, now);
        let mut dead = FetchRecord::error("invalid_grant");
        dead.struck_fp = Some("sha256:aaa".into());
        store.record(&HashMap::from([("1".to_string(), dead)]), &ids(), &claims, &HashMap::new(), now).unwrap();
        // Another collector leases the struck row (a re-logged slot).
        let lease = store
            .reserve(
                &["1".to_string()],
                &ids(),
                ReserveMode::Urgent,
                &std::collections::HashSet::from(["1".to_string()]),
                now + 4000.0,
            )
            .unwrap();
        assert_eq!(lease.len(), 1);

        let cleared = store.clear_dead_token_ex(&ids(), true, None, Some(&HashMap::new()), now + 4000.0).unwrap();
        assert!(cleared.is_empty(), "a leased row is the holder's to clear");

        // The holder itself clears, and keeps its lease for its fetch.
        let cleared = store.clear_dead_token_ex(&ids(), true, None, Some(&lease), now + 4000.0).unwrap();
        assert!(cleared.contains("1"));
        assert!(store.entries(&ids(), &[], now + 4000.0)["1"].live_claim);
    }

    #[test]
    fn a_row_for_another_identity_is_invisible() {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::new(dir.path());
        let now = 1_000_000.0;
        let claims = reserve_one(&store, ReserveMode::OnDemand, now);
        let ok = HashMap::from([("1".to_string(), FetchRecord::ok(Some(usage(40.0))))]);
        store.record(&ok, &ids(), &claims, &HashMap::new(), now).unwrap();
        let other: Identities = HashMap::from([("1".to_string(), ("b@x.com".to_string(), String::new()))]);
        assert!(!store.entries(&other, &[], now)["1"].exists);
    }

    #[test]
    fn the_active_account_is_read_more_often_right_under_its_line_while_claude_is_busy() {
        let weekly = |pct: f64| json!({"seven_day": {"pct": pct}});
        let now = 1_000_000.0;
        let mut inputs =
            PollInputs { threshold: 99.9, weekly: None, models: vec![], near_limit_interval: 60.0, busy: true };
        let plan = |inputs: &PollInputs, pct: f64, active: bool, recent_429: bool, sent: usize| {
            plan_after_fetch(Some(300.0), Some(&weekly(pct)), Some(&weekly(pct)), active, inputs, recent_429, sent, now)
                .1
        };
        // Far from the line: the usual relaxed cadence.
        assert_eq!(plan(&inputs, 80.0, true, false, 0), 300.0);
        // Within five points: twice the near-limit interval. Within two: all of it.
        assert_eq!(plan(&inputs, 96.0, true, false, 0), 120.0);
        assert_eq!(plan(&inputs, 99.0, true, false, 0), 60.0);
        inputs.near_limit_interval = 30.0;
        assert_eq!(plan(&inputs, 99.0, true, false, 0), 30.0);
        // Only the account in use is hurried...
        assert_eq!(plan(&inputs, 99.0, false, false, 0), 450.0);
        // ...only while quota is actually being spent...
        inputs.busy = false;
        assert_eq!(plan(&inputs, 99.0, true, false, 0), 300.0);
        inputs.busy = true;
        // ...never after the endpoint pushed back...
        assert!(plan(&inputs, 99.0, true, true, 0) >= 360.0);
        // ...and never past the hourly request budget.
        assert_eq!(plan(&inputs, 99.0, true, false, URGENT_BUDGET_PER_HOUR), 300.0);
        // Already at the limit: wait for the reset instead.
        assert_eq!(plan(&inputs, 100.0, true, false, 0), 600.0);
    }

    #[test]
    fn requests_in_the_trailing_hour_are_counted() {
        let dir = tempfile::tempdir().unwrap();
        let store = UsageStore::new(dir.path());
        let mut now = 1_000_000.0;
        for _ in 0..3 {
            let claims = reserve_one(&store, ReserveMode::Urgent, now);
            let ok = HashMap::from([("1".to_string(), FetchRecord::ok(Some(usage(40.0))))]);
            store.record(&ok, &ids(), &claims, &HashMap::new(), now).unwrap();
            now += 200.0;
        }
        assert_eq!(store.entries(&ids(), &[], now)["1"].requests_last_hour, 3);
        // An hour on, they have aged out.
        assert_eq!(store.entries(&ids(), &[], now + 3600.0)["1"].requests_last_hour, 0);
    }

    #[test]
    fn backoff_curve() {
        assert_eq!(failure_backoff(1, None, false), 30.0);
        assert_eq!(failure_backoff(3, None, false), 120.0);
        assert_eq!(failure_backoff(20, None, false), 600.0);
        assert_eq!(failure_backoff(1, Some(0.0), true), 300.0);
        assert_eq!(failure_backoff(1, Some(0.0), false), 30.0);
        assert_eq!(failure_backoff(1, Some(120.0), true), 120.0);
        // A long Retry-After on a 429 gets a margin, then the cap.
        assert_eq!(failure_backoff(1, Some(700.0), true), 1600.0);
        assert_eq!(failure_backoff(1, Some(9000.0), true), 4500.0);
        assert_eq!(failure_backoff(1, Some(9000.0), false), 3600.0);
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_after_fetch(
        prev_interval: Option<f64>,
        prev_usage: Option<&Value>,
        new_usage: Option<&Value>,
        is_active: bool,
        inputs: &PollInputs,
        recent_429: bool,
        requests_last_hour: usize,
        now: f64,
    ) -> (f64, f64) {
        let polled = Polled { prev_interval, prev_usage, new_usage, is_active, recent_429, requests_last_hour };
        super::plan_after_fetch(&polled, inputs, now)
    }

    #[test]
    fn poll_plan_speeds_up_near_the_line_and_waits_out_exhaustion() {
        let inputs =
            PollInputs { threshold: 90.0, weekly: None, models: vec![], near_limit_interval: 60.0, busy: false };
        let now = 1_000_000.0;
        // Idle candidate: backs off toward its ceiling.
        let (_, interval) =
            plan_after_fetch(Some(300.0), Some(&usage(40.0)), Some(&usage(40.2)), false, &inputs, false, 0, now);
        assert_eq!(interval, 450.0);
        // Moving: halves.
        let (_, interval) =
            plan_after_fetch(Some(300.0), Some(&usage(40.0)), Some(&usage(45.0)), false, &inputs, false, 0, now);
        assert_eq!(interval, 180.0);
        // Active and rising inside the band below its line: every minute.
        let (_, interval) =
            plan_after_fetch(Some(180.0), Some(&usage(78.0)), Some(&usage(80.0)), true, &inputs, false, 0, now);
        assert_eq!(interval, 60.0);
        // ...unless the endpoint just rate-limited us.
        let (_, interval) =
            plan_after_fetch(Some(180.0), Some(&usage(78.0)), Some(&usage(80.0)), true, &inputs, true, 0, now);
        assert_eq!(interval, 360.0);
        // Exhausted with a known reset: next poll right after it.
        let spent = json!({"five_hour": {"pct": 100.0, "resets_at": crate::timefmt::iso_z(now + 120.0)}});
        let (next, interval) =
            plan_after_fetch(Some(180.0), Some(&usage(99.0)), Some(&spent), true, &inputs, false, 0, now);
        assert_eq!(interval, 600.0);
        assert_eq!(next, now + 180.0);
    }
}
