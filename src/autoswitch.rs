//! The auto-switch engine (`cswap auto`).
//!
//! Each tick reads usage, decides whether the active account must be left,
//! ranks the candidates under the configured strategy, freshens the target's
//! token and switches. The rules, in one place:
//!
//! - Every window is compared to its own switch line: the account's (or the
//!   global) `threshold` for the 5-hour window, `weeklyThreshold` for the
//!   7-day and per-model windows when it is set.
//! - Thresholds are switch-away lines, not hard caps: an account at its
//!   limit, or unreadable for several ticks, escapes to wherever there is
//!   room, bypassing the cooldown.
//! - A cooldown and a hysteresis margin stop it flip-flopping near a line,
//!   and a no-return bar refuses to undo its own last move until the account
//!   it left has actually recovered.
//! - A target whose refresh token has died is quarantined and reported.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{json, Value};

use crate::app::App;
use crate::collect::{self, Collected, Scope};
use crate::creds;
use crate::error::Result;
use crate::jsonio::{self, Object};
use crate::limitwatch::{self, LimitHit, LimitWatch};
use crate::lock::FileLock;
use crate::log;
use crate::refresh;
use crate::roster::Roster;
use crate::session;
use crate::settings::AutoSettings;
use crate::style::{accent, dimmed, yellow};
use crate::switch;
use crate::timefmt;
use crate::usage::{self, fmt_g, Binding, Lines, Window};
use crate::usage_store::{
    random_unit, Decision, PollInputs, ReserveMode, UsageEntry, ESCALATION_MARGIN_PCT, RESET_SLACK_S, SERVE_TTL_S,
    STALE_OK_S,
};

const STATE_FILENAME: &str = "autoswitch_state.json";
/// Refresh the target's token if it expires within this window.
const FRESHEN_BUFFER_MS: i64 = 600_000;
const MAX_SLEEP_S: f64 = 600.0;
const NO_RESET_FALLBACK_S: f64 = 300.0;
/// How long an expired token on an idle machine is waited out.
const IDLE_HOLD_MAX_S: f64 = 1800.0;
const RECOVERY_HYSTERESIS_S: f64 = 300.0;
const RECOVERY_HORIZON_S: f64 = 14_400.0;
const HORIZON_HEADROOM_RATIO: f64 = 2.0;
const SPENT_HEADROOM_PCT: f64 = 3.0;
/// After a switch, sessions can still be refused on the previous login (a
/// request in flight, or Claude Code's ~30 s Keychain cache). A refusal
/// logged inside this window says nothing about the new account.
const ATTRIBUTION_MARGIN_S: f64 = 45.0;
/// How often the transcripts are looked at between ticks. Local file reads
/// only: no request is made.
const LIMIT_WATCH_EVERY: Duration = Duration::from_secs(5);

/// The result of one tick, which is also the exit code of `auto --once`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Outcome {
    Switched = 0,
    Error = 1,
    NoAction = 2,
    Blocked = 3,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Trigger {
    Proactive,
    AtLimit,
    Failover,
    ConsumeFirst,
    Priority,
    ActiveStale,
}

impl Trigger {
    fn name(self) -> &'static str {
        match self {
            Trigger::Proactive => "proactive",
            Trigger::AtLimit => "at-limit",
            Trigger::Failover => "failover",
            Trigger::ConsumeFirst => "consume-first",
            Trigger::Priority => "priority",
            Trigger::ActiveStale => "active-stale",
        }
    }

    /// Escapes bypass the cooldown, the landing rule and the no-return bar.
    fn is_escape(self) -> bool {
        matches!(self, Trigger::AtLimit | Trigger::Failover)
    }
}

/// One account as the ranking sees it this tick.
#[derive(Debug, Clone, Default)]
struct Reading {
    windows: Vec<Window>,
    /// Raw headroom, `100 - max pct`.
    headroom: Option<f64>,
    binding: Option<Binding>,
    lines: Option<Lines>,
    seven_day_reset: Option<f64>,
}

impl Reading {
    fn over(&self) -> bool {
        self.binding.as_ref().is_some_and(|b| b.over)
    }

    /// Headroom measured against the account's own lines.
    fn line_headroom(&self) -> Option<f64> {
        self.binding.as_ref().map(|b| b.line_headroom).or(self.headroom)
    }

    fn room(&self) -> Option<f64> {
        let lines = self.lines.as_ref()?;
        usage::room(&self.windows, lines).or_else(|| self.headroom.map(|h| lines.threshold - (100.0 - h)))
    }

    /// When the binding window resets. Infinity when unknown or past.
    fn recovery_ts(&self, with_lines: bool, now: f64) -> f64 {
        let reset = if with_lines && self.lines.is_some_and(|l| l.weekly.is_some()) {
            self.binding.as_ref().and_then(|b| b.resets_at.clone())
        } else {
            // The first window at the maximum percentage.
            let max = self.windows.iter().map(|w| w.pct).fold(f64::NEG_INFINITY, f64::max);
            self.windows.iter().find(|w| w.pct == max).and_then(|w| w.resets_at.clone())
        };
        reset.as_deref().and_then(timefmt::parse_iso).filter(|t| *t > now).unwrap_or(f64::INFINITY)
    }
}

pub struct Engine<'a> {
    app: &'a App,
    settings: AutoSettings,
    dry_run: bool,
    live_lock: Option<FileLock>,
    standby: bool,
    dashboard: bool,
    last_event: Option<std::cell::RefCell<String>>,
    json: bool,
    unhealthy_ticks: i64,
    idle_hold_since: Option<f64>,
    health_account: Option<String>,
    sleep_until: Option<f64>,
    blocked_wait_long: bool,
    idle_hold_slow: bool,
    model_checked: bool,
    active_next_poll: Option<f64>,
    limit_watch: Option<LimitWatch>,
    /// Refusals noticed between ticks, waiting to be attributed.
    pending_hits: Vec<LimitHit>,
    /// Unexpired refusals per account: `{slot: {limitType: {resetsAt, at}}}`.
    hits: Object,
    /// Refusals logged before this moment belong to a previous login.
    attribution_floor: f64,
    /// Fingerprint of the login the last freshen judged, for the record of
    /// a refusal: the successor it produced, or the spent login the slot
    /// still holds when that successor could only be set aside.
    refused_fp: Option<String>,
    /// Fingerprint of a set-aside successor the last freshen judged, which
    /// a later pass may adopt into the slot with no identity to check.
    set_aside_fp: Option<String>,
}

// A closed output pipe should stop the engine between switches, without
// panicking while it still owns a lock.
fn write_event(line: std::fmt::Arguments<'_>) {
    use std::io::Write;
    if writeln!(std::io::stdout().lock(), "{line}").is_err() {
        STOP.store(true, Ordering::SeqCst);
    }
}

static STOP: AtomicBool = AtomicBool::new(false);
static SCREEN_ACTIVE: AtomicBool = AtomicBool::new(false);
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn on_signal(signal: libc::c_int) {
    if signal == libc::SIGINT && INTERRUPTED.swap(true, Ordering::SeqCst) && !SCREEN_ACTIVE.load(Ordering::Relaxed) {
        // A second Ctrl-C while a tick is still in flight: leave now.
        // SAFETY: _exit is async-signal-safe.
        unsafe { libc::_exit(130) };
    }
    STOP.store(true, Ordering::SeqCst);
    crate::terminal::wake();
}

#[cfg(unix)]
pub fn start_dashboard() {
    SCREEN_ACTIVE.store(true, Ordering::Relaxed);
    install_signal_handlers();
}

#[cfg(unix)]
pub fn stopping() -> bool {
    STOP.load(Ordering::SeqCst)
}

fn install_signal_handlers() {
    #[cfg(unix)]
    // SAFETY: the handler only touches atomics and calls _exit.
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
    }
}

fn num_or_none(v: Option<f64>) -> Value {
    v.map_or(Value::Null, |x| json!(x))
}

impl<'a> Engine<'a> {
    pub fn new(app: &'a App, settings: AutoSettings, dry_run: bool, json: bool) -> Self {
        Engine {
            app,
            settings,
            dry_run,
            live_lock: None,
            standby: false,
            dashboard: false,
            last_event: None,
            json,
            unhealthy_ticks: 0,
            idle_hold_since: None,
            health_account: None,
            sleep_until: None,
            blocked_wait_long: false,
            idle_hold_slow: false,
            model_checked: false,
            active_next_poll: None,
            limit_watch: None,
            pending_hits: Vec::new(),
            hits: Object::new(),
            attribution_floor: f64::INFINITY,
            refused_fp: None,
            set_aside_fp: None,
        }
        .with_limit_watch()
    }

    fn with_limit_watch(mut self) -> Self {
        if self.settings.limit_watch {
            self.limit_watch = Some(LimitWatch::new());
        }
        self
    }

    // -- state file -------------------------------------------------------------

    fn state_path(&self) -> std::path::PathBuf {
        self.app.paths.root.join(STATE_FILENAME)
    }

    fn state_lock(&self) -> Result<FileLock> {
        FileLock::acquire(&self.app.paths.root.join(".autoswitch_state.lock"))
    }

    fn read_state(&self) -> Object {
        jsonio::read_object_lenient(&self.state_path()).unwrap_or_default()
    }

    /// Read-modify-write the state file under its lock.
    fn update_state(&self, mutate: impl FnOnce(&mut Object)) -> Result<()> {
        let _lock = self.state_lock()?;
        let mut state = self.read_state();
        mutate(&mut state);
        state.insert("schemaVersion".into(), json!(1));
        jsonio::write_object(&self.state_path(), &state)
    }

    fn in_cooldown(&self, state: &Object, now: f64) -> bool {
        state.get("lastSwitchAt").and_then(Value::as_f64).is_some_and(|at| now - at < self.settings.cooldown_seconds)
    }

    // -- events -----------------------------------------------------------------

    fn emit(&self, kind: &str, fields: Object) {
        if self.json {
            let mut event = Object::new();
            event.insert("schemaVersion".into(), json!(1));
            event.insert("event".into(), json!(kind));
            event.insert("ts".into(), json!(timefmt::timestamp()));
            for (k, v) in fields {
                event.insert(k, v);
            }
            write_event(format_args!("{}", Value::Object(event)));
            return;
        }
        let text = |key: &str| fields.get(key).and_then(Value::as_str).unwrap_or("").to_string();
        let line = match kind {
            "poll" => dimmed(&self.poll_line(&fields)),
            "switch" => {
                let slot = |key: &str| fields.get(key).and_then(|r| r.get("number")).and_then(Value::as_i64);
                let from = slot("from").map_or("(none)".to_string(), |n| format!("Account-{n}"));
                let to = slot("to").map_or("?".to_string(), |n| format!("Account-{n}"));
                let email = fields.get("to").and_then(|r| r.get("email")).and_then(Value::as_str).unwrap_or("");
                let verb = if fields.get("dryRun") == Some(&Value::Bool(true)) {
                    "[dry-run] would switch"
                } else {
                    "Switched"
                };
                accent(&format!("{verb} {from} -> {to} ({email}) ({})", text("trigger")))
            }
            "no-switch" => {
                let detail = text("detail");
                dimmed(&if detail.is_empty() {
                    format!("no switch: {}", text("reason"))
                } else {
                    format!("no switch: {} ({detail})", text("reason"))
                })
            }
            "account-quarantined" => yellow(&format!(
                "Account-{} ({}) quarantined: {}. Sign it in again with 'cswap login {}' to recover.",
                text("number"),
                text("email"),
                text("reason"),
                text("number")
            )),
            "limit-hit" => yellow(&format!(
                "Account-{} ({}) hit its {} limit (reported by Claude Code); resets {}",
                text("number"),
                text("email"),
                limitwatch::limit_label(&text("limitType")),
                text("resetsAt")
            )),
            "account-unquarantined" => {
                format!("Account-{} ({}) back in rotation ({})", text("number"), text("email"), text("reason"))
            }
            "all-exhausted" => match fields.get("earliestResetAt").and_then(Value::as_str) {
                Some(at) => format!("all accounts exhausted; earliest reset {at}"),
                None => "all accounts exhausted; no reset time known".to_string(),
            },
            "sleep" => dimmed(&format!(
                "sleeping {:.0}m (until {})",
                fields.get("seconds").and_then(Value::as_f64).unwrap_or(0.0) / 60.0,
                text("until")
            )),
            "error" => yellow(&format!(
                "error: {}{}",
                text("message"),
                if fields.get("transient") == Some(&Value::Bool(true)) { " (will retry)" } else { "" }
            )),
            "config-warning" => format!("warning: {}", text("message")),
            other => other.to_string(),
        };
        if let Some(event) = &self.last_event {
            *event.borrow_mut() = line;
            return;
        }
        write_event(format_args!("{}  {line}", chrono::Local::now().format("%H:%M:%S")));
    }

    fn poll_line(&self, fields: &Object) -> String {
        let Some(active) = fields.get("active").and_then(Value::as_object) else {
            return "poll: no active account".into();
        };
        let num = active.get("number").and_then(Value::as_i64).unwrap_or(0).to_string();
        let threshold = fields.get("threshold").and_then(Value::as_f64).unwrap_or(self.settings.threshold);
        let weekly = fields.get("weeklyThreshold").and_then(Value::as_f64);
        let lines = Lines { threshold, weekly, scale: threshold };
        let windows_of = |n: &str| -> Vec<Window> {
            fields
                .get("windowsPct")
                .and_then(|w| w.get(n))
                .and_then(Value::as_object)
                .map(|m| {
                    m.iter()
                        .filter_map(|(label, pct)| {
                            Some(Window { label: label.clone(), pct: pct.as_f64()?, resets_at: None })
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let headroom_of = |n: &str| fields.get("headroomPct").and_then(|h| h.get(n)).and_then(Value::as_f64);
        let error_of = |n: &str| fields.get("fetchErrors").and_then(|e| e.get(n)).and_then(Value::as_str);
        let (used, line) = match usage::binding_window(&windows_of(&num), &lines) {
            Some(b) => (format!("{} {:.0}% used", b.label, b.pct), b.line),
            None => match (headroom_of(&num), error_of(&num)) {
                (Some(h), _) => (format!("{:.0}% used", 100.0 - h), threshold),
                (None, Some(err)) => (format!("usage unknown ({err})"), threshold),
                (None, None) => ("usage unknown".to_string(), threshold),
            },
        };
        let mut out = format!(
            "Account-{num} ({}): {used} (switch at {}%)",
            active.get("email").and_then(Value::as_str).unwrap_or(""),
            fmt_g(line)
        );
        let others: Vec<String> = fields
            .get("headroomPct")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|m| m.keys())
            .filter(|n| **n != num)
            .map(|n| {
                let windows = windows_of(n);
                let desc = if !windows.is_empty() {
                    windows.iter().map(|w| format!("{} {:.0}%", w.label, w.pct)).collect::<Vec<_>>().join(" · ")
                } else {
                    match (headroom_of(n), error_of(n)) {
                        (Some(h), _) => format!("{:.0}%", 100.0 - h),
                        (None, Some(err)) => format!("? ({err})"),
                        (None, None) => "?".to_string(),
                    }
                };
                format!("#{n}: {desc}")
            })
            .collect();
        if !others.is_empty() {
            out.push_str(&format!(" | others: {}", others.join(", ")));
        }
        out
    }

    fn no_switch(&self, reason: &str, detail: impl Into<String>) {
        let mut fields = Object::new();
        fields.insert("reason".into(), json!(reason));
        fields.insert("detail".into(), json!(detail.into()));
        self.emit("no-switch", fields);
    }

    // -- quarantine -------------------------------------------------------------

    fn stored_fingerprint(&self, roster: &Roster, num: &str) -> Option<String> {
        creds::credential_fingerprint(&self.app.store.read_backup(num, &roster.email(num)))
    }

    fn quarantine(
        &self,
        roster: &Roster,
        num: &str,
        reason: &str,
        fingerprint: Option<String>,
        set_aside: Option<String>,
    ) {
        let email = roster.email(num);
        // The freshen's own record wins: the store may be unreadable now,
        // or hold the spent login while the refused one sits in the stash.
        let fingerprint = fingerprint.or_else(|| self.stored_fingerprint(roster, num));
        // `roster` is the tick's migrated roster, read before the state
        // lock below: a pre-org row's backfilled organization is already in
        // it, so the account does not read as moved on a later pass. An
        // address alone is not an account (a personal and an organization
        // slot can share one); a record on disk may lack this key.
        let mut entry = json!({
            "email": email, "organizationUuid": roster.org_uuid(num), "reason": reason, "at": timefmt::timestamp(), "refreshTokenFingerprint": fingerprint,
        });
        if let Some(set_aside) = set_aside {
            if let Some(obj) = entry.as_object_mut() {
                obj.insert("setAsideFingerprint".into(), json!(set_aside));
            }
        }
        let key = num.to_string();
        if let Err(e) = self.update_state(|state| {
            let mut q = state.get("quarantine").and_then(Value::as_object).cloned().unwrap_or_default();
            q.insert(key, entry);
            state.insert("quarantine".into(), Value::Object(q));
        }) {
            log::warn(format!("Could not record the quarantine of account {num}: {e}"));
        }
        let mut fields = Object::new();
        fields.insert("number".into(), json!(num));
        fields.insert("email".into(), json!(email));
        fields.insert("reason".into(), json!(reason));
        self.emit("account-quarantined", fields);
    }

    /// Whether the login in a slot set aside for an identity conflict is
    /// the slot's own account, judged locally from the ids the login
    /// carries. `Some(false)`: they name another account. `None`: not
    /// shown — judged again at a later tick, never released on a guess.
    fn holds_own_login(&self, roster: &Roster, num: &str, creds: &str) -> Option<bool> {
        if creds.is_empty() {
            return None;
        }
        let Some(data) = creds::extract_oauth_data(creds) else {
            // An API-key slot holds a bare key. Anything else is not a login.
            return if roster.is_api_key(num) { Some(true) } else { None };
        };
        let token = |key: &str| data.get(key).and_then(Value::as_str).is_some_and(|s| !s.is_empty());
        if !token("refreshToken") {
            // A person stored it: no renewal makes one. Both empty is no login.
            return if token("accessToken") { Some(true) } else { None };
        }
        let (account, org) = creds::login_account_ids(creds)?;
        // One account has one uuid in every organisation, so ids naming no
        // organization do not settle a slot that records one.
        if org.is_empty() && !roster.org_uuid(num).is_empty() {
            return None;
        }
        roster.login_ids_fit(num, &account, &org)
    }

    /// Return quarantined accounts to rotation once their credential (or
    /// the account in the slot) has been replaced. A changed refresh-token
    /// fingerprint means the dead lineage is gone; an identity conflict
    /// needs a login of the slot's own account, because the refused login
    /// works and a renewal changes its fingerprint too. A bar whose
    /// account moved to another slot (`swap`, `move`) is moved there with
    /// it.
    fn release_recovered_quarantines(&self, roster: &Roster, state: &Object) {
        let Some(quarantine) = state.get("quarantine").and_then(Value::as_object) else { return };
        if quarantine.is_empty() {
            return;
        }
        let identity = |num: &str| roster.has(num).then(|| (roster.email(num), roster.org_uuid(num)));
        let recorded = |entry: &Value| {
            (
                entry.get("email").and_then(Value::as_str).unwrap_or("").to_string(),
                match entry.get("organizationUuid") {
                    Some(Value::String(s)) => Some(s.clone()),
                    _ => None,
                },
            )
        };
        // A record with no organization can only match on the address.
        let is_recorded = |now: &Option<(String, String)>, rec: &(String, Option<String>)| -> bool {
            let Some(now) = now else { return false };
            if rec.0.is_empty() {
                return false;
            }
            match &rec.1 {
                None => now.0 == rec.0,
                Some(org) => now.0 == rec.0 && &now.1 == org,
            }
        };
        let mut to_release: Vec<(String, Value, String, &str)> = Vec::new();
        let mut to_rekey: Vec<(String, Value, String)> = Vec::new();
        let mut refused: Vec<(String, Value, Option<String>)> = Vec::new();
        for (num, entry) in quarantine {
            let account = recorded(entry);
            let barred_email = account.0.clone();
            if !is_recorded(&identity(num), &account) {
                // Swap and move take the login to another slot, so a release
                // here would put a refused login back in rotation unchecked.
                // Carry only to the one slot that holds the account: two is
                // a guess. A record with no organization names an address,
                // not an account, so it is never carried.
                let elsewhere: Vec<String> = if account.1.is_none() {
                    Vec::new()
                } else {
                    roster.numbers().into_iter().filter(|n| is_recorded(&identity(n), &account)).collect()
                };
                if !barred_email.is_empty() && elsewhere.len() == 1 {
                    to_rekey.push((num.clone(), entry.clone(), elsewhere.into_iter().next().unwrap()));
                    continue;
                }
                to_release.push((num.clone(), entry.clone(), barred_email, "account-replaced"));
                continue;
            }
            // A failed read is not a new login: judge nothing from it.
            let (creds, unreadable) = self.app.store.read_backup_ex(num, &barred_email);
            if unreadable {
                continue;
            }
            let fingerprint = if creds.is_empty() { None } else { creds::credential_fingerprint(&creds) };
            let recorded_fp = entry.get("refreshTokenFingerprint").and_then(Value::as_str);
            let set_aside = entry.get("setAsideFingerprint").and_then(Value::as_str).or(recorded_fp);
            // Still a refused login — the one in the slot, or the set-aside
            // one since adopted into it — or none either time.
            if fingerprint.as_deref() == recorded_fp || fingerprint.as_deref() == set_aside {
                continue;
            }
            if entry.get("reason").and_then(Value::as_str) == Some("identity-conflict") {
                match self.holds_own_login(roster, num, &creds) {
                    Some(true) => {}
                    Some(false) => {
                        refused.push((num.clone(), entry.clone(), fingerprint));
                        continue;
                    }
                    None => continue,
                }
            }
            to_release.push((num.clone(), entry.clone(), barred_email, "credentials-replaced"));
        }
        if to_release.is_empty() && to_rekey.is_empty() && refused.is_empty() {
            return;
        }
        let mut released: Vec<(String, String, &str)> = Vec::new();
        let _ = self.update_state(|state| {
            let empty = {
                let Some(Value::Object(q)) = state.get_mut("quarantine") else { return };
                // Only an entry still the one judged: judging can take time,
                // and another engine may act meanwhile. Releases first: a
                // released slot can be a carry target.
                for (num, entry, email, reason) in &to_release {
                    if q.get(num) == Some(entry) {
                        q.remove(num);
                        released.push((num.clone(), email.clone(), *reason));
                    }
                }
                // Pop every source before writing a target: two slots that
                // exchanged are each other's target.
                let mut carried: HashMap<String, Value> = HashMap::new();
                for (num, entry, target) in &to_rekey {
                    if q.get(num) == Some(entry) {
                        if let Some(record) = q.remove(num) {
                            carried.insert(target.clone(), record);
                        }
                    }
                }
                // A slot's own record wins over a carried one.
                for (target, record) in carried {
                    q.entry(target).or_insert(record);
                }
                for (num, entry, fingerprint) in &refused {
                    if q.get(num) == Some(entry) {
                        let mut updated = entry.clone();
                        if let Some(obj) = updated.as_object_mut() {
                            obj.insert("refreshTokenFingerprint".into(), json!(fingerprint));
                        }
                        q.insert(num.clone(), updated);
                    }
                }
                q.is_empty()
            };
            if empty {
                state.remove("quarantine");
            }
        });
        for (num, email, reason) in released {
            let mut fields = Object::new();
            fields.insert("number".into(), json!(num));
            fields.insert("email".into(), json!(email));
            fields.insert("reason".into(), json!(reason));
            self.emit("account-unquarantined", fields);
        }
    }

    // -- health counters ----------------------------------------------------------

    fn load_health(&mut self, state: &Object, current: &str, now: f64) {
        let fresh = state.get("healthAccount").and_then(Value::as_str) == Some(current)
            && state.get("healthTickAt").and_then(Value::as_f64).is_some_and(|at| (0.0..=3600.0).contains(&(now - at)));
        self.unhealthy_ticks =
            if fresh { state.get("unhealthyTicks").and_then(Value::as_i64).filter(|n| *n > 0).unwrap_or(0) } else { 0 };
        self.idle_hold_since = if fresh { state.get("idleHoldSince").and_then(Value::as_f64) } else { None };
        self.health_account = Some(current.to_string());
    }

    fn persist_health(&self, now: f64) {
        if self.dry_run {
            return;
        }
        let has_counters = self.unhealthy_ticks > 0 || self.idle_hold_since.is_some();
        if !has_counters && !self.read_state().contains_key("healthAccount") {
            return;
        }
        let account = self.health_account.clone();
        let (ticks, since) = (self.unhealthy_ticks, self.idle_hold_since);
        let _ = self.update_state(|state| match account {
            Some(account) if has_counters => {
                state.insert("unhealthyTicks".into(), json!(ticks));
                state.insert("idleHoldSince".into(), num_or_none(since));
                state.insert("healthAccount".into(), json!(account));
                state.insert("healthTickAt".into(), json!(now));
            }
            _ => {
                for key in ["unhealthyTicks", "idleHoldSince", "healthAccount", "healthTickAt"] {
                    state.remove(key);
                }
            }
        });
    }

    // -- readings -----------------------------------------------------------------

    fn lines_for(&self, roster: &Roster, num: &str) -> Lines {
        Lines {
            threshold: roster.policy(num).threshold.unwrap_or(self.settings.threshold),
            weekly: self.settings.weekly_threshold,
            // Headroom under different lines is compared on the global scale.
            scale: self.settings.threshold,
        }
    }

    fn reading(
        &self,
        roster: &Roster,
        num: &str,
        decision: Option<&Decision>,
        entry: &UsageEntry,
        now: f64,
    ) -> Reading {
        let lines = self.lines_for(roster, num);
        let usage = decision.and_then(Decision::usage);
        let mut windows = usage.map(|u| usage::relevant_windows(u, &self.settings.models())).unwrap_or_default();
        limitwatch::apply_hits(&self.hits, num, entry, &mut windows, now);
        if windows.is_empty() {
            return Reading { lines: Some(lines), ..Default::default() };
        }
        Reading {
            headroom: usage::headroom_of(&windows),
            binding: usage::binding_window(&windows, &lines),
            seven_day_reset: usage
                .and_then(|u| usage::future_reset(u.pointer("/seven_day/resets_at").and_then(Value::as_str), now)),
            windows,
            lines: Some(lines),
        }
    }

    /// Attribute the refusals Claude Code has logged since the last look to
    /// the active account, and forget the ones whose limit has reset.
    fn absorb_limit_hits(&mut self, roster: &Roster, current: &str, state: &Object, now: f64) {
        let mut hits = state.get("limitHits").and_then(Value::as_object).cloned().unwrap_or_default();
        if self.dry_run {
            // A dry run writes no state, so it carries its own findings.
            for (num, per_type) in &self.hits {
                hits.entry(num.clone()).or_insert_with(|| per_type.clone());
            }
        }
        let stored = hits.clone();
        for per_type in hits.values_mut() {
            if let Value::Object(map) = per_type {
                map.retain(|_, r| r.get("resetsAt").and_then(Value::as_f64).is_some_and(|t| t > now));
            }
        }
        hits.retain(|_, per_type| per_type.as_object().is_some_and(|m| !m.is_empty()));

        let last_switch = state.get("lastSwitchAt").and_then(Value::as_f64).unwrap_or(0.0);
        let roster_changed = timefmt::parse_iso(jsonio::get_str(&roster.data, "lastUpdated")).unwrap_or(0.0);
        self.attribution_floor = last_switch.max(roster_changed) + ATTRIBUTION_MARGIN_S;

        let mut fresh = std::mem::take(&mut self.pending_hits);
        if let Some(watch) = self.limit_watch.as_mut() {
            fresh.extend(watch.poll(&crate::paths::claude_config_home(), self.attribution_floor, now));
        }
        let mut announce: Vec<LimitHit> = Vec::new();
        if !roster.is_api_key(current) {
            for hit in fresh {
                if hit.at <= self.attribution_floor || hit.resets_at <= now {
                    continue;
                }
                let per_type = hits.entry(current.to_string()).or_insert_with(|| json!({}));
                let Some(map) = per_type.as_object_mut() else { continue };
                let known = map.get(&hit.limit_type).and_then(|r| r.get("resetsAt")).and_then(Value::as_f64);
                map.insert(hit.limit_type.clone(), json!({"resetsAt": hit.resets_at, "at": hit.at}));
                if known != Some(hit.resets_at) && !announce.iter().any(|a| a.limit_type == hit.limit_type) {
                    announce.push(hit);
                }
            }
        }
        if hits != stored && !self.dry_run {
            let snapshot = hits.clone();
            if let Err(e) = self.update_state(move |state| {
                if snapshot.is_empty() {
                    state.remove("limitHits");
                } else {
                    state.insert("limitHits".into(), Value::Object(snapshot));
                }
            }) {
                log::warn(format!("Could not record limit hits: {e}"));
            }
        }
        self.hits = hits;
        for hit in announce {
            log::info(format!("Claude Code reported a {} limit on account {current}", hit.label()));
            let mut fields = Object::new();
            fields.insert("number".into(), json!(current));
            fields.insert("email".into(), json!(roster.email(current)));
            fields.insert("limitType".into(), json!(hit.limit_type));
            fields.insert("resetsAt".into(), json!(timefmt::iso_z(hit.resets_at)));
            self.emit("limit-hit", fields);
        }
    }

    fn readings(
        &self,
        roster: &Roster,
        collected: &Collected,
    ) -> (HashMap<String, Decision>, HashMap<String, Reading>) {
        let numbers = roster.numbers();
        let decisions = collect::decisions(collected, &numbers);
        let readings = numbers
            .iter()
            .map(|n| (n.clone(), self.reading(roster, n, decisions.get(n), &collected.entry(n), collected.taken_at)))
            .collect();
        (decisions, readings)
    }

    /// The active reading is behind a 429 with nothing recent to go on.
    fn reading_blind(entry: Option<&UsageEntry>, now: f64) -> bool {
        entry.is_some_and(|e| {
            e.exists
                && e.sentinel.is_none()
                && e.last_error.as_deref() == Some("http-429")
                && e.age_s(now).is_none_or(|age| age > STALE_OK_S)
                && !e.held(now)
        })
    }

    // -- collection ---------------------------------------------------------------

    fn poll_inputs(&self, roster: &Roster) -> PollInputs {
        let lowest = self
            .app
            .switchable_numbers(roster)
            .iter()
            .map(|n| roster.policy(n).threshold.unwrap_or(self.settings.threshold))
            .fold(self.settings.threshold, f64::min);
        PollInputs {
            threshold: lowest,
            weekly: self.settings.weekly_threshold,
            models: self.settings.models(),
            near_limit_interval: self.settings.near_limit_interval_seconds,
            busy: self.settings.near_limit_interval_seconds > 0.0 && collect::claude_is_busy(),
        }
    }

    fn fetch(&self, roster: &Roster, nums: HashSet<String>, mode: ReserveMode) -> Collected {
        collect::collect(self.app, roster, &Scope::Only(nums), mode, &self.poll_inputs(roster))
    }

    /// Whether a candidate's scheduled read is due.
    fn due(entry: &UsageEntry, now: f64) -> bool {
        let stale = entry.fetched_at.is_none_or(|t| now - t > SERVE_TTL_S);
        let poll_due = entry.next_poll_at.is_some_and(|t| now >= t);
        let interval = entry.poll_interval_s.unwrap_or(600.0).max(600.0);
        let overslept = entry.next_poll_at.is_some_and(|t| t > now + interval * 1.1 + 60.0);
        poll_due || (stale && (entry.next_poll_at.is_none() || overslept))
    }

    /// Every due candidate, least recently attempted or measured first.
    /// A row at its hourly attempt cap is skipped: reserve would refuse it.
    fn due_candidates(pool: &[String], entries: &HashMap<String, UsageEntry>, now: f64) -> Vec<String> {
        let mut due: Vec<(f64, String)> = pool
            .iter()
            .filter_map(|n| {
                let entry = entries.get(n).cloned().unwrap_or_default();
                if entry.sentinel.is_some()
                    || entry.attempts_in_window >= crate::usage_store::ATTEMPTS_PER_HOUR_MAX
                    || entry.token_dead(None)
                    || entry.in_backoff(now)
                    || entry.held(now)
                {
                    return None;
                }
                if entry.exists && !Self::due(&entry, now) {
                    return None;
                }
                let last = entry.fetched_at.unwrap_or(0.0).max(entry.last_attempt_at.unwrap_or(0.0));
                Some((last, n.clone()))
            })
            .collect();
        due.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.1.cmp(&b.1)));
        due.into_iter().map(|(_, n)| n).collect()
    }

    /// The baseline read of a tick: the active account when due plus every
    /// due alternate, escalating to every candidate only when a decision
    /// is close.
    fn collect_scheduled(
        &self,
        roster: &Roster,
        current: &str,
        candidates: &[String],
        quarantined: &HashSet<String>,
    ) -> Collected {
        let pre = collect::collect(self.app, roster, &Scope::None, ReserveMode::Scheduled, &self.poll_inputs(roster));
        let now = pre.taken_at;
        let mut nominated: HashSet<String> = HashSet::from([current.to_string()]);
        if self.idle_hold_since.is_none_or(|t| now - t > IDLE_HOLD_MAX_S) {
            let mut due = Self::due_candidates(candidates, &pre.entries, now);
            if due.is_empty() {
                // Disabled accounts are never ranked; one is polled per
                // tick, and only when no switchable candidate is due, for
                // the store-only display surfaces.
                let disabled: Vec<String> = roster
                    .numbers()
                    .into_iter()
                    .filter(|n| n != current && roster.disabled(n) && !quarantined.contains(n))
                    .collect();
                due = Self::due_candidates(&disabled, &pre.entries, now).into_iter().take(1).collect();
            }
            nominated.extend(due);
        }
        let collected = self.fetch(roster, nominated, ReserveMode::Scheduled);
        let now = collected.taken_at;
        let active_entry = collected.entry(current);
        let active_decision = active_entry.decision(now);
        let active = self.reading(roster, current, Some(&active_decision), &active_entry, now);
        let lines = self.lines_for(roster, current);
        let near_a_line = active.windows.iter().any(|w| w.pct >= lines.line_for(&w.label) - ESCALATION_MARGIN_PCT);
        let waiting_blind = Self::reading_blind(Some(&active_entry), now) && !active.over();
        let unknown_not_idle =
            active.headroom.is_none() && active_decision.sentinel() != Some(crate::usage_store::SENTINEL_TOKEN_EXPIRED);
        let escalate = !candidates.is_empty()
            && !waiting_blind
            && (unknown_not_idle || (active.headroom.is_some() && near_a_line));
        if !escalate {
            return collected;
        }
        let mut wanted: HashSet<String> = HashSet::from([current.to_string()]);
        for n in candidates {
            let entry = collected.entry(n);
            let spent = entry
                .decision(now)
                .usage()
                .and_then(|u| usage::account_headroom(u, &self.settings.models()))
                .is_some_and(|h| h <= 0.0);
            // A spent account with a long plan is waiting for its reset.
            let parked = entry.next_poll_at.is_some_and(|t| t > now)
                && entry.poll_interval_s.is_some_and(|i| i >= 600.0)
                && spent;
            if !parked {
                wanted.insert(n.clone());
            }
        }
        self.fetch(roster, wanted, ReserveMode::Urgent)
    }

    // -- ranking ------------------------------------------------------------------

    fn sort_by_key(mut scored: Vec<(Vec<f64>, String)>) -> Vec<String> {
        // Stable: sequence order breaks ties.
        scored.sort_by(|a, b| {
            a.0.iter()
                .zip(b.0.iter())
                .map(|(x, y)| x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal))
                .find(|o| *o != std::cmp::Ordering::Equal)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        scored.into_iter().map(|(_, n)| n).collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn rank_candidates(
        &self,
        trigger: Trigger,
        current: &str,
        candidates: &[String],
        readings: &HashMap<String, Reading>,
        no_return: Option<&str>,
        now: f64,
    ) -> (Vec<String>, bool, Option<f64>) {
        let cf = self.settings.strategy == "consume-first";
        let wf = self.settings.strategy == "weekly-first";
        let hysteresis = self.settings.hysteresis_pct;
        let empty = Reading::default();
        let active = readings.get(current).unwrap_or(&empty);
        let active_reset = if cf { active.seven_day_reset } else { None };
        let active_lh = active.line_headroom();
        let bound: Vec<&Reading> =
            candidates.iter().filter_map(|n| readings.get(n)).filter(|r| r.binding.is_some()).collect();
        let candidates_all_over = !bound.is_empty() && bound.iter().all(|r| r.over());
        // Nothing is under its lines: rank by raw headroom instead.
        let all_above = if trigger.is_escape() { candidates_all_over } else { active.over() && candidates_all_over };
        let mut any_known = false;
        let mut scored: Vec<(Vec<f64>, String)> = Vec::new();
        for num in candidates {
            let Some(r) = readings.get(num) else { continue };
            let Some(h) = r.headroom else { continue };
            any_known = true;
            if h <= 0.0 || Some(num.as_str()) == no_return {
                continue; // exhausted is never a target
            }
            let lh = r.line_headroom().unwrap_or(h);
            let room = r.room().unwrap_or(0.0);
            let over = r.over();
            let reset = if cf || wf { r.seven_day_reset } else { None };
            if matches!(trigger, Trigger::Proactive | Trigger::ConsumeFirst) {
                if over && !all_above {
                    continue; // a normal landing is under all its own lines
                }
                if all_above {
                    let a = active.headroom.unwrap_or(0.0);
                    if h < (a * HORIZON_HEADROOM_RATIO).min(a + SPENT_HEADROOM_PCT) {
                        continue;
                    }
                } else if cf {
                    if trigger == Trigger::ConsumeFirst {
                        match (reset, active_reset) {
                            (Some(r), Some(a)) if r < a => {}
                            _ => continue, // must reset strictly sooner
                        }
                        if room < hysteresis {
                            continue;
                        }
                    }
                } else if let Some(active_lh) = active_lh {
                    if lh - active_lh < hysteresis {
                        continue;
                    }
                }
            }
            let flag = |b: bool| if b { 1.0 } else { 0.0 };
            let mut key: Vec<f64> = if all_above {
                vec![-h, r.recovery_ts(false, now)]
            } else if cf || wf {
                let tight = trigger == Trigger::Proactive && room < hysteresis;
                vec![flag(tight), reset.unwrap_or(f64::INFINITY), -lh]
            } else {
                vec![-lh]
            };
            if trigger.is_escape() && !all_above {
                // Leaving an exhausted account: the weekly strategies still
                // land on the soonest reset among accounts with real room,
                // and only then fall back to whoever has the most left.
                key = if !(cf || wf) {
                    [vec![flag(over)], key].concat()
                } else if !over && room >= hysteresis {
                    [vec![0.0], key].concat()
                } else {
                    vec![1.0, flag(over), -h, r.recovery_ts(false, now)]
                };
            }
            scored.push((key, num.clone()));
        }
        (Self::sort_by_key(scored), any_known, active_reset)
    }

    fn priority_ready(r: &Reading) -> bool {
        r.headroom.is_some_and(|h| h > 0.0) && r.binding.as_ref().is_some_and(|b| !b.over)
    }

    /// `priority-consume-first`: the highest tier that is usable, then the
    /// soonest weekly reset. Never lands at or over a line.
    fn rank_priority(
        &self,
        roster: &Roster,
        current: &str,
        current_switchable: bool,
        candidates: &[String],
        readings: &HashMap<String, Reading>,
    ) -> (Vec<String>, bool, Option<f64>) {
        let key = |num: &str, r: &Reading| {
            vec![-(roster.policy(num).priority as f64), r.seven_day_reset.unwrap_or(f64::INFINITY)]
        };
        let empty = Reading::default();
        let active = readings.get(current).unwrap_or(&empty);
        let active_key = (current_switchable && Self::priority_ready(active)).then(|| key(current, active));
        let mut scored = Vec::new();
        for num in candidates {
            let Some(r) = readings.get(num) else { continue };
            if !Self::priority_ready(r) {
                continue;
            }
            let k = key(num, r);
            // Equal keys never displace a ready active account.
            if active_key.as_ref().is_some_and(|a| k.partial_cmp(a) != Some(std::cmp::Ordering::Less)) {
                continue;
            }
            scored.push((k, num.clone()));
        }
        let any_known = candidates.iter().any(|n| readings.get(n).is_some_and(|r| r.headroom.is_some()));
        (Self::sort_by_key(scored), any_known, active.seven_day_reset)
    }

    /// Landings for an active account that cannot be read behind a 429: only
    /// candidates with a verified, recent reading and real room.
    fn rank_verified(
        &self,
        roster: &Roster,
        candidates: &[String],
        readings: &HashMap<String, Reading>,
        entries: &HashMap<String, UsageEntry>,
        now: f64,
    ) -> Vec<String> {
        let mut scored = Vec::new();
        for num in candidates {
            let (Some(r), Some(entry)) = (readings.get(num), entries.get(num)) else { continue };
            let verified = entry.exists
                && entry.sentinel.is_none()
                && entry.consecutive_failures == 0
                && entry.fetched_at.is_some_and(|t| now - t <= SERVE_TTL_S);
            let room = r.room().unwrap_or(0.0);
            if !r.headroom.is_some_and(|h| h > 0.0) || !verified || room <= 0.0 || room < self.settings.hysteresis_pct {
                continue;
            }
            let lh = r.line_headroom().unwrap_or(0.0);
            let reset = r.seven_day_reset.unwrap_or(f64::INFINITY);
            let key = match self.settings.strategy.as_str() {
                "priority-consume-first" => vec![-(roster.policy(num).priority as f64), reset],
                "consume-first" | "weekly-first" => vec![reset, -lh],
                _ => vec![-lh],
            };
            scored.push((key, num.clone()));
        }
        Self::sort_by_key(scored)
    }

    /// Whether the account the engine last left has actually recovered.
    fn left_account_recovered(
        &self,
        state: &Object,
        current: &str,
        readings: &HashMap<String, Reading>,
        entries: &HashMap<String, UsageEntry>,
        now: f64,
    ) -> bool {
        let Some(barred) = state.get("lastSwitchFrom").filter(|v| !v.is_null()).map(value_to_slot) else {
            return true;
        };
        if !state.contains_key("leftHeadroom") {
            return true;
        }
        let empty = Reading::default();
        let left = readings.get(&barred).unwrap_or(&empty);
        let active = readings.get(current).unwrap_or(&empty);
        let left_trigger = state.get("leftTrigger").and_then(Value::as_str);
        let left_headroom = state.get("leftHeadroom").and_then(Value::as_f64);
        let left_recovery = state.get("leftRecoveryAt").and_then(Value::as_f64);
        if left_trigger == Some("active-stale")
            && entries.get(&barred).is_none_or(|e| !e.exists || e.consecutive_failures > 0)
        {
            return false;
        }
        let failover_snapshot = match left_trigger {
            Some(t) => t == "failover" || t == "active-stale",
            None => left_headroom.is_none() && left_recovery.is_none(),
        };
        let under_lines = left.binding.as_ref().is_some_and(|b| !b.over);
        if failover_snapshot {
            if under_lines {
                return true;
            }
            let p = left.recovery_ts(true, now);
            let a = active.recovery_ts(true, now);
            return (a.is_finite() || p - now <= RECOVERY_HORIZON_S) && p < a - RECOVERY_HYSTERESIS_S;
        }
        if let Some(h) = left.headroom {
            match active.headroom {
                Some(ah) if h > ah * HORIZON_HEADROOM_RATIO + SPENT_HEADROOM_PCT => return true,
                None if under_lines => return true,
                _ => {}
            }
            if left_headroom.is_some_and(|was| h >= (was + SPENT_HEADROOM_PCT).min(100.0)) {
                return true;
            }
        }
        left.recovery_ts(true, now) < left_recovery.unwrap_or(f64::INFINITY) - RECOVERY_HYSTERESIS_S
    }

    /// The account the engine may not switch back to yet (anti-flap).
    fn no_return_account(
        &self,
        state: &Object,
        trigger: Trigger,
        current: &str,
        recovered: bool,
        readings: &HashMap<String, Reading>,
    ) -> Option<String> {
        if !matches!(trigger, Trigger::Proactive | Trigger::ConsumeFirst) {
            return None;
        }
        let barred = state.get("lastSwitchFrom").filter(|v| !v.is_null()).map(value_to_slot)?;
        // The user moved by hand since: the bar no longer describes anything.
        if state.get("lastSwitchTo").filter(|v| !v.is_null()).is_some_and(|to| value_to_slot(to) != current) {
            return None;
        }
        if !recovered {
            return Some(barred);
        }
        let empty = Reading::default();
        let left = readings.get(&barred).unwrap_or(&empty);
        if let Some(l) = left.headroom {
            match readings.get(current).and_then(|r| r.headroom) {
                Some(ah) if l >= (ah * HORIZON_HEADROOM_RATIO).min(ah + SPENT_HEADROOM_PCT) => return None,
                None if left.binding.as_ref().is_some_and(|b| !b.over) => return None,
                _ => {}
            }
        }
        Some(barred)
    }

    // -- freshen and switch ---------------------------------------------------------

    /// Whether the account a refresh reply names is not this slot's: a
    /// different organization whenever both sides record one (compared
    /// first), else a different account uuid.
    fn token_identity_conflicts(roster: &Roster, num: &str, account: &crate::oauth::Identity) -> bool {
        let slot_org = roster.org_uuid(num);
        let slot_uuid = roster.uuid(num);
        match account.organization_uuid.as_deref() {
            Some(org) if !org.is_empty() && !slot_org.is_empty() => org != slot_org,
            _ => !slot_uuid.is_empty() && !account.uuid.is_empty() && account.uuid != slot_uuid,
        }
    }

    /// Make sure the target's stored token will work once it is live.
    ///
    /// Returns `"ok"`, `"invalid_grant"` (dead lineage — quarantine),
    /// `"identity-conflict"` (alive but authenticates as a different
    /// account: quarantine, do not activate, also when the gate could only
    /// set the new token aside), a systemic gate kind, `"transient"`
    /// (network trouble — try again next tick), `"skip-live-session"` or
    /// `"skip-live-login"`.
    fn freshen(&mut self, roster: &Roster, num: &str) -> String {
        self.refused_fp = None;
        self.set_aside_fp = None;
        if roster.is_api_key(num) {
            return "ok".into();
        }
        let email = roster.email(num);
        let dir = session::session_dir(&self.app.paths, num, &email);
        if !session::quiescent(&dir) {
            // A running `cswap run` session owns this slot's live generation.
            return "skip-live-session".into();
        }
        let stored = self.app.store.read_backup(num, &email);
        if stored.is_empty() {
            return "transient".into();
        }
        if creds::extract_oauth_data(&stored).is_none() {
            return "invalid_grant".into();
        }
        match creds::access_token_expires_at_ms(&stored) {
            Some(expires) if creds::now_ms() + FRESHEN_BUFFER_MS >= expires => {}
            _ => return "ok".into(),
        }
        let outcome = refresh::consume_backup_grant(self.app, num, &email, &stored);
        self.freshen_outcome(roster, num, &outcome)
    }

    /// Judge a freshen's gate outcome. Split out so the judgement can be
    /// exercised without spending a grant.
    fn freshen_outcome(&mut self, roster: &Roster, num: &str, outcome: &crate::oauth::RefreshOutcome) -> String {
        self.refused_fp = outcome
            .credentials
            .as_deref()
            .and_then(creds::credential_fingerprint)
            .or_else(|| outcome.consumed_fp.clone());
        if outcome.error.is_some() && outcome.token_account.is_some() {
            // Set aside: the slot keeps the spent login, and the pass that
            // adopts the new one gets no account to judge. Both are
            // recorded, from the outcome, as the store may be unreadable.
            self.set_aside_fp = self.refused_fp.take();
            self.refused_fp.clone_from(&outcome.consumed_fp);
        }
        if outcome.token_account.as_ref().is_some_and(|account| Self::token_identity_conflicts(roster, num, account)) {
            // The slot's login, stored or still to be adopted, authenticates
            // as a *different* account: activating it would put the user on
            // the wrong account with every gauge reading normal. Not a
            // viable target; the caller quarantines it (released once the
            // slot holds its own account's login again).
            return "identity-conflict".into();
        }
        match (outcome.credentials.is_some(), outcome.error.as_deref()) {
            (true, None) => "ok".into(),
            (_, Some("invalid_grant" | "no_refresh_token")) => "invalid_grant".into(),
            (_, Some("live-login")) => "skip-live-login".into(),
            (
                _,
                Some(
                    kind @ ("store-unmirrored" | "invalid_client" | "stash-unreadable" | "stash-write-failed"
                    | "foreign-lineage" | "consume-busy"),
                ),
            ) => kind.into(),
            _ => "transient".into(),
        }
    }

    fn perform(
        &self,
        roster: &Roster,
        trigger: Trigger,
        current: &str,
        target: &str,
        left: (Option<f64>, f64),
        now: f64,
    ) -> Outcome {
        let reference = |num: &str| json!({"number": num.parse::<i64>().ok(), "email": roster.email(num)});
        if self.dry_run {
            let mut fields = Object::new();
            fields.insert("trigger".into(), json!(trigger.name()));
            fields.insert("from".into(), reference(current));
            fields.insert("to".into(), reference(target));
            fields.insert("warnings".into(), json!([]));
            fields.insert("dryRun".into(), json!(true));
            self.emit("switch", fields);
            return Outcome::Switched;
        }
        // The cooldown is checked again under the lock: another cswap may
        // have switched while this tick was reading usage.
        let lock = match self.state_lock() {
            Ok(lock) => lock,
            Err(e) => {
                self.error(&e.to_string(), true);
                return Outcome::Error;
            }
        };
        let state = self.read_state();
        if !trigger.is_escape() && self.in_cooldown(&state, now) {
            self.no_switch("cooldown", "");
            return Outcome::NoAction;
        }
        // A `cswap run` session may have started on the target since it was
        // freshened: making it the default login too would put one rotating
        // refresh token in two places.
        if !roster.is_api_key(target) {
            let dir = session::session_dir(&self.app.paths, target, &roster.email(target));
            if !session::quiescent(&dir) {
                self.no_switch("live-session", format!("account {target}"));
                return Outcome::NoAction;
            }
        }
        if STOP.load(Ordering::SeqCst) {
            return Outcome::NoAction;
        }
        let result = match switch::switch_to(self.app, target, false, false, false) {
            Ok(Some(result)) => result,
            Ok(None) => {
                self.no_switch("already-active", "");
                return Outcome::NoAction;
            }
            Err(e) => {
                self.error(&e.to_string(), true);
                return Outcome::Error;
            }
        };
        if !result.switched {
            self.no_switch("already-active", result.reason.clone());
            return Outcome::NoAction;
        }
        let mut state = self.read_state();
        state.insert("schemaVersion".into(), json!(1));
        state.insert("lastSwitchAt".into(), json!(timefmt::now_epoch()));
        state.insert("lastSwitchTo".into(), json!(target));
        state.insert(
            "lastSwitchFrom".into(),
            result.from.as_ref().and_then(|f| f.number).map_or(Value::Null, |n| json!(n)),
        );
        state.insert("leftHeadroom".into(), num_or_none(left.0));
        state.insert("leftRecoveryAt".into(), num_or_none(Some(left.1).filter(|t| t.is_finite())));
        state.insert("leftTrigger".into(), json!(trigger.name()));
        if let Err(e) = jsonio::write_object(&self.state_path(), &state) {
            log::warn(format!("Could not write the auto-switch state: {e}"));
        }
        drop(lock);
        let mut fields = Object::new();
        fields.insert("trigger".into(), json!(trigger.name()));
        fields.insert("from".into(), result.from.as_ref().map_or(Value::Null, switch::AccountRef::to_json));
        fields.insert("to".into(), result.to.as_ref().map_or(Value::Null, switch::AccountRef::to_json));
        fields.insert("warnings".into(), json!(result.warnings));
        fields.insert("dryRun".into(), json!(false));
        self.emit("switch", fields);
        Outcome::Switched
    }

    fn error(&self, message: &str, transient: bool) {
        let mut fields = Object::new();
        fields.insert("message".into(), json!(message));
        fields.insert("transient".into(), json!(transient));
        self.emit("error", fields);
    }

    // -- the tick -------------------------------------------------------------------

    /// Take (or retake) the LIVE lock: only one live engine per machine,
    /// since at-limit and failover switches skip the cooldown and a second
    /// engine would undo the first's switch. A held lock puts this engine
    /// on standby — switching nothing, announced once — until a later tick
    /// finds it free and promotes. `Some(outcome)` ends the tick. The OS
    /// drops the lock of a killed holder.
    fn try_live(&mut self) -> Option<Outcome> {
        if self.dry_run || self.live_lock.is_some() {
            return None;
        }
        match FileLock::acquire_timeout(&self.app.paths.root.join(".auto-live.lock"), Duration::ZERO) {
            Ok(Some(lock)) => {
                self.live_lock = Some(lock);
                if self.standby {
                    self.standby = false;
                    let mut fields = Object::new();
                    fields
                        .insert("message".into(), json!("the LIVE auto-switch lock is free: this engine is now LIVE"));
                    self.emit("config-warning", fields);
                }
                None
            }
            Ok(None) => {
                if !self.standby {
                    self.standby = true;
                    self.no_switch("standby", "another auto-switch engine is live");
                }
                Some(Outcome::Blocked)
            }
            Err(e) => {
                self.error(&e.to_string(), true);
                Some(Outcome::Error)
            }
        }
    }

    /// One check-and-switch pass. Never fails: an error becomes an `error`
    /// event and `Outcome::Error`.
    pub fn tick(&mut self) -> Outcome {
        self.sleep_until = None;
        self.blocked_wait_long = false;
        self.idle_hold_slow = false;
        if let Some(outcome) = self.try_live() {
            return outcome;
        }
        let outcome = match self.tick_inner() {
            Ok(outcome) => outcome,
            Err(e) => {
                self.error(&e.to_string(), true);
                Outcome::Error
            }
        };
        self.persist_health(timefmt::now_epoch());
        outcome
    }

    fn tick_inner(&mut self) -> Result<Outcome> {
        let priority_mode = self.settings.strategy == "priority-consume-first";
        let models = self.settings.models();
        let state = self.read_state();
        let Some(roster) = self.app.roster_migrated()? else {
            self.no_switch("no-active-account", "log in and run 'cswap add' first");
            return Ok(Outcome::NoAction);
        };
        if !self.dry_run {
            self.release_recovered_quarantines(&roster, &state);
        }
        let state = self.read_state();
        let quarantined: HashSet<String> =
            state.get("quarantine").and_then(Value::as_object).map(|q| q.keys().cloned().collect()).unwrap_or_default();

        // The slot whose login is live, not merely the one the config names:
        // under a config another host relabelled, the engine judges (and
        // leaves) the account actually in use, and a login that is no
        // managed account's is never touched.
        let live = self.app.live_identity();
        let Some(current) = live.as_ref().and_then(|id| self.app.active_slot(&roster, id, true).0) else {
            let mut fields = Object::new();
            fields.insert("active".into(), Value::Null);
            fields.insert("headroomPct".into(), json!({}));
            fields.insert("threshold".into(), json!(self.settings.threshold));
            if let Some(weekly) = self.settings.weekly_threshold {
                fields.insert("weeklyThreshold".into(), json!(weekly));
            }
            self.emit("poll", fields);
            if live.is_some() {
                self.no_switch("unmanaged-active-account", "run 'cswap add' to include it in rotation");
            } else {
                self.no_switch("no-active-account", "log in and run 'cswap add' first");
            }
            return Ok(Outcome::NoAction);
        };
        let now = timefmt::now_epoch();
        if self.health_account.as_deref() != Some(current.as_str()) {
            self.load_health(&state, &current, now);
        }
        self.absorb_limit_hits(&roster, &current, &state, now);

        let switchable = self.app.switchable_numbers(&roster);
        let mut candidates: Vec<String> =
            switchable.iter().filter(|n| **n != current && !quarantined.contains(*n)).cloned().collect();
        let mut oauth_c: Vec<String> = candidates.iter().filter(|n| !roster.is_api_key(n)).cloned().collect();
        let apikey_c: Vec<String> = if self.settings.include_api_key_accounts {
            candidates.iter().filter(|n| roster.is_api_key(n)).cloned().collect()
        } else {
            Vec::new()
        };

        let mut collected = self.collect_scheduled(&roster, &current, &oauth_c, &quarantined);
        // An ended login is no target. The live one is not judged by its
        // copy. Ended logins are still polled above: a poll takes over one
        // renewed in a session, which is why this is asked only now.
        let ended = self.app.ended_login_numbers(&roster);
        oauth_c.retain(|n| !ended.contains(n));
        candidates.retain(|n| !ended.contains(n));
        let (mut decisions, mut readings) = self.readings(&roster, &collected);
        // At its hourly cap the row cannot be fetched, so its past plan
        // would hold every sleep at the floor.
        let active_entry = collected.entry(&current);
        self.active_next_poll = active_entry
            .next_poll_at
            .filter(|_| active_entry.attempts_in_window < crate::usage_store::ATTEMPTS_PER_HOUR_MAX);
        let current_lines = self.lines_for(&roster, &current);

        // The poll event: raw percentages for every managed slot.
        let mut headroom_pct = Object::new();
        let mut fetch_errors = Object::new();
        let mut windows_pct = Object::new();
        for n in roster.sequence() {
            let num = n.to_string();
            let r = readings.get(&num).cloned().unwrap_or_default();
            headroom_pct.insert(num.clone(), num_or_none(r.headroom));
            let entry = collected.entry(&num);
            if let (None, Some(err)) = (r.headroom, &entry.last_error) {
                if decisions.get(&num).and_then(Decision::sentinel).is_none() {
                    fetch_errors.insert(num.clone(), json!(err));
                }
            }
            if !r.windows.is_empty() {
                let w: Object = r.windows.iter().map(|w| (w.label.clone(), json!(w.pct))).collect();
                windows_pct.insert(num, Value::Object(w));
            }
        }
        let mut fields = Object::new();
        fields.insert("active".into(), json!({"number": current.parse::<i64>().ok(), "email": roster.email(&current)}));
        fields.insert("headroomPct".into(), Value::Object(headroom_pct));
        fields.insert("threshold".into(), json!(current_lines.threshold));
        if let Some(weekly) = self.settings.weekly_threshold {
            fields.insert("weeklyThreshold".into(), json!(weekly));
        }
        if !fetch_errors.is_empty() {
            fields.insert("fetchErrors".into(), Value::Object(fetch_errors));
        }
        if !windows_pct.is_empty() {
            fields.insert("windowsPct".into(), Value::Object(windows_pct));
        }
        self.emit("poll", fields);
        self.check_model_names(&roster, &oauth_c, &decisions, &models);

        if roster.is_api_key(&current) && !self.settings.include_api_key_accounts {
            self.no_switch("active-api-key", "API-key accounts have no quota to watch");
            return Ok(Outcome::NoAction);
        }

        // -- what, if anything, forces a move -----------------------------------
        let active = readings.get(&current).cloned().unwrap_or_default();
        let ah = active.headroom;
        let below = match (&active.binding, ah) {
            (Some(b), _) => !b.over,
            (None, Some(h)) => 100.0 - h < current_lines.threshold,
            (None, None) => false,
        };
        let below_detail = match (&active.binding, ah) {
            (Some(b), _) => format!("{} {}% < {}%", b.label, fmt_g(b.pct), fmt_g(b.line)),
            (None, Some(h)) => format!("{}% < {}%", fmt_g(100.0 - h), fmt_g(current_lines.threshold)),
            (None, None) => String::new(),
        };
        let active_entry = collected.entry(&current);
        let blind = Self::reading_blind(Some(&active_entry), now);
        let blind_detail = match (&active.binding, active_entry.age_s(now)) {
            (Some(b), Some(age)) => {
                format!("{} {}% read {:.0}m ago, usage refresh rate-limited", b.label, fmt_g(b.pct), age / 60.0)
            }
            _ => "no current reading, usage refresh rate-limited".to_string(),
        };
        let needed = self.settings.unhealthy_ticks;
        let trigger = if (ah.is_none() || below) && blind {
            self.idle_hold_since = None;
            self.unhealthy_ticks += 1;
            if self.unhealthy_ticks < needed {
                self.no_switch(
                    "active-usage-stale",
                    format!(
                        "{blind_detail}; {}/{needed} before moving to an account with a recent reading",
                        self.unhealthy_ticks
                    ),
                );
                return Ok(Outcome::NoAction);
            }
            Trigger::ActiveStale
        } else if let Some(h) = ah {
            self.unhealthy_ticks = 0;
            self.idle_hold_since = None;
            if below {
                if !matches!(self.settings.strategy.as_str(), "consume-first" | "priority-consume-first") {
                    self.no_switch("below-threshold", below_detail);
                    return Ok(Outcome::NoAction);
                }
                if priority_mode {
                    Trigger::Priority
                } else {
                    Trigger::ConsumeFirst
                }
            } else if h <= 0.0 {
                Trigger::AtLimit
            } else {
                Trigger::Proactive
            }
        } else {
            if decisions.get(&current).and_then(Decision::sentinel) == Some(crate::usage_store::SENTINEL_TOKEN_EXPIRED)
            {
                // Claude Code is idle, so nothing renews the token: wait
                // rather than fail over from an account that is not in use.
                let since = *self.idle_hold_since.get_or_insert(now);
                if now - since <= IDLE_HOLD_MAX_S {
                    self.unhealthy_ticks = 0;
                    self.idle_hold_slow = true;
                    self.no_switch("active-idle", "token expired while Claude Code is idle; resumes on next use");
                    return Ok(Outcome::NoAction);
                }
            } else {
                self.idle_hold_since = None;
            }
            self.unhealthy_ticks += 1;
            if self.unhealthy_ticks < needed {
                self.no_switch("active-usage-unknown", format!("{}/{needed} before failover", self.unhealthy_ticks));
                return Ok(Outcome::NoAction);
            }
            Trigger::Failover
        };
        if !trigger.is_escape() && self.in_cooldown(&state, now) {
            self.no_switch("cooldown", "");
            return Ok(Outcome::NoAction);
        }

        // -- candidates -----------------------------------------------------------
        let stay_blind = |engine: &Self| {
            engine.no_switch(
                "no-verified-target",
                format!("{blind_detail}; staying: no other account has a recent reading with room to spare"),
            );
            Ok(Outcome::NoAction)
        };
        if trigger == Trigger::ActiveStale && oauth_c.is_empty() {
            return stay_blind(self);
        }
        if matches!(trigger, Trigger::ConsumeFirst | Trigger::Priority) && oauth_c.is_empty() && ah.is_some() {
            self.no_switch("below-threshold", below_detail);
            return Ok(Outcome::NoAction);
        }
        if oauth_c.is_empty() && apikey_c.is_empty() {
            self.blocked_wait_long = true;
            self.no_switch("no-candidates", "");
            return Ok(Outcome::Blocked);
        }
        if trigger == Trigger::ActiveStale {
            // Read every candidate; the active one is left to its backoff.
            collected = self.fetch(&roster, oauth_c.iter().cloned().collect(), ReserveMode::Urgent);
            if !Self::reading_blind(Some(&collected.entry(&current)), collected.taken_at) {
                self.unhealthy_ticks = 0;
                self.no_switch("active-usage-refreshed", "read again during this check");
                return Ok(Outcome::NoAction);
            }
            (decisions, readings) = self.readings(&roster, &collected);
        }
        let current_switchable = switchable.contains(&current);
        let rank =
            |engine: &Self, readings: &HashMap<String, Reading>, entries: &HashMap<String, UsageEntry>, at: f64| {
                if trigger == Trigger::ActiveStale {
                    return (engine.rank_verified(&roster, &oauth_c, readings, entries, at), true, None);
                }
                if priority_mode {
                    return engine.rank_priority(&roster, &current, current_switchable, &oauth_c, readings);
                }
                let recovered = engine.left_account_recovered(&state, &current, readings, entries, at);
                let bar = engine.no_return_account(&state, trigger, &current, recovered, readings);
                let ranked = engine.rank_candidates(trigger, &current, &oauth_c, readings, bar.as_deref(), at);
                if bar.is_some() && ranked.0.is_empty() && recovered {
                    let unbarred = engine.rank_candidates(trigger, &current, &oauth_c, readings, None, at);
                    if !unbarred.0.is_empty() {
                        return unbarred;
                    }
                }
                ranked
            };
        let mut decided_now = collected.taken_at;
        let (mut ordered, mut any_known, mut active_reset) = rank(self, &readings, &collected.entries, decided_now);
        if trigger == Trigger::ActiveStale && ordered.is_empty() {
            return stay_blind(self);
        }
        if trigger != Trigger::ActiveStale && (trigger == Trigger::ConsumeFirst || priority_mode) && !ordered.is_empty()
        {
            // A voluntary move below the line is decided twice: once on the
            // stored numbers, once on fresh ones.
            let mut everyone: HashSet<String> = candidates.iter().cloned().collect();
            everyone.insert(current.clone());
            collected = self.fetch(&roster, everyone, ReserveMode::Urgent);
            (decisions, readings) = self.readings(&roster, &collected);
            decided_now = collected.taken_at;
            (ordered, any_known, active_reset) = rank(self, &readings, &collected.entries, decided_now);
        }
        let active = readings.get(&current).cloned().unwrap_or_default();
        let prio_ready = priority_mode && current_switchable && Self::priority_ready(&active);
        if ordered.is_empty()
            && !apikey_c.is_empty()
            && !matches!(trigger, Trigger::ConsumeFirst | Trigger::Priority)
            && !prio_ready
        {
            ordered = apikey_c.clone(); // last resort, in sequence order
        }

        // -- nothing to switch to ---------------------------------------------------
        if ordered.is_empty() {
            if prio_ready {
                self.no_switch(
                    "already-consuming-priority",
                    "no usable account has higher priority or an earlier weekly reset in this tier",
                );
                return Ok(Outcome::NoAction);
            }
            if priority_mode {
                self.no_switch(
                    "no-qualifying-candidate",
                    "no candidate is below every switch line with readable usage; waiting for recovery",
                );
                return Ok(Outcome::Blocked);
            }
            if !any_known {
                self.no_switch("no-comparison", "no candidate has readable usage");
                return Ok(Outcome::Blocked);
            }
            if trigger == Trigger::ConsumeFirst {
                if active_reset.is_none() {
                    self.no_switch(
                        "reset-unknown",
                        "active account's weekly reset time is unknown; consume-first is idle until it is reported",
                    );
                } else {
                    self.no_switch("already-consuming-soonest", "no sooner-resetting account with room to spare");
                }
                return Ok(Outcome::NoAction);
            }
            let all_spent = oauth_c.iter().all(|n| readings.get(n).and_then(|r| r.headroom).is_some_and(|h| h <= 0.0));
            if !all_spent {
                self.no_switch(
                    "no-qualifying-candidate",
                    "no candidate is below its switch lines and better than the active account by the \
                     hysteresis margin, or usage is unreadable this tick",
                );
                return Ok(Outcome::Blocked);
            }
            self.blocked_wait_long = true;
            let earliest = Self::earliest_recovery(&decisions, &models, decided_now);
            self.sleep_until = earliest.map(|t| t + RESET_SLACK_S);
            let mut fields = Object::new();
            fields.insert("earliestResetAt".into(), earliest.map_or(Value::Null, |t| json!(timefmt::iso_z(t))));
            self.emit("all-exhausted", fields);
            return Ok(Outcome::Blocked);
        }

        // -- freshen and switch -------------------------------------------------------
        let left = (active.headroom, active.recovery_ts(true, decided_now));
        let mut transient = false;
        let mut systemic: Option<&'static str> = None;
        // Freshen refusals that are not network trouble, most actionable
        // first. The tick reports only one of them, and the order decides
        // which, because reporting the wrong one is how a cause needing a
        // human hides behind one that clears itself.
        const SYSTEMIC: [(&str, &str); 6] = [
            ("store-unmirrored", "CLAUDE_SECURESTORAGE_CONFIG_DIR is set — unset it or run cswap from a normal shell"),
            ("invalid_client", "cswap's OAuth client was rejected — systemic, not this account"),
            (
                "stash-unreadable",
                "a stashed successor is unreadable — unlock the keychain or fix the file, then retry; `cswap \
                 unclaimed` inspects it",
            ),
            (
                "stash-write-failed",
                "a set-aside refreshed login could not be written back; fix the storage failure, then retry",
            ),
            (
                "foreign-lineage",
                "a slot's stored login is confirmed another account's: log in to that slot's account, then run \
                 `cswap add --slot` with its number",
            ),
            ("consume-busy", "another cswap surface holds the slot — retries next pass"),
        ];
        for target in &ordered {
            if trigger == Trigger::ConsumeFirst || (priority_mode && oauth_c.contains(target)) {
                let fresh = collected.entries.get(target).is_some_and(|e| {
                    e.held(decided_now) || e.fetched_at.is_some_and(|t| decided_now - t <= SERVE_TTL_S)
                });
                if !fresh {
                    self.no_switch(
                        "stale-usage",
                        format!(
                            "account {target} usage could not be refreshed this tick (backoff or a concurrent \
                             poller); retrying"
                        ),
                    );
                    if priority_mode && !prio_ready {
                        continue;
                    }
                    return Ok(Outcome::NoAction);
                }
            }
            if self.dry_run {
                return Ok(self.perform(&roster, trigger, &current, target, left, decided_now));
            }
            match self.freshen(&roster, target).as_str() {
                "ok" => return Ok(self.perform(&roster, trigger, &current, target, left, decided_now)),
                "identity-conflict" => self.quarantine(
                    &roster,
                    target,
                    "identity-conflict",
                    self.refused_fp.clone(),
                    self.set_aside_fp.clone(),
                ),
                "invalid_grant" => self.quarantine(&roster, target, "invalid_grant", self.refused_fp.clone(), None),
                "transient" => transient = true,
                "skip-live-session" | "skip-live-login" => {}
                status => {
                    // Keep the highest-precedence systemic status.
                    let rank_of = |s: &str| SYSTEMIC.iter().position(|(k, _)| *k == s).unwrap_or(usize::MAX);
                    if systemic.is_none_or(|s| rank_of(status) < rank_of(s)) {
                        systemic = SYSTEMIC.iter().find(|(k, _)| *k == status).map(|(k, _)| *k);
                    }
                }
            }
        }
        if let Some(status) = systemic {
            let message = SYSTEMIC.iter().find(|(k, _)| *k == status).map_or("", |(_, m)| m);
            self.error(&format!("could not freshen: {message}"), true);
            return Ok(Outcome::Error);
        }
        if transient {
            self.error("could not freshen any candidate (network?)", true);
            return Ok(Outcome::Error);
        }
        self.no_switch("no-viable-target", "");
        Ok(Outcome::Blocked)
    }

    /// When the first exhausted account becomes usable again, if every
    /// exhausted account has a known future reset.
    fn earliest_recovery(decisions: &HashMap<String, Decision>, models: &[String], now: f64) -> Option<f64> {
        let mut earliest: Option<f64> = None;
        for decision in decisions.values() {
            let Some(usage) = decision.usage() else { continue };
            let spent: Vec<Window> =
                usage::relevant_windows(usage, models).into_iter().filter(|w| w.pct >= 100.0).collect();
            if spent.is_empty() {
                continue;
            }
            let mut usable_at: Option<f64> = None;
            for w in &spent {
                let reset = w.resets_at.as_deref().and_then(timefmt::parse_iso).filter(|t| *t > now)?;
                usable_at = Some(usable_at.map_or(reset, |u| u.max(reset)));
            }
            let usable_at = usable_at?;
            earliest = Some(earliest.map_or(usable_at, |e| e.min(usable_at)));
        }
        earliest
    }

    /// One-shot typo guard: a configured model name that no account reports
    /// gates nothing while looking active.
    fn check_model_names(
        &mut self,
        roster: &Roster,
        oauth_c: &[String],
        decisions: &HashMap<String, Decision>,
        models: &[String],
    ) {
        let wanted: Vec<&String> = models.iter().filter(|m| !m.eq_ignore_ascii_case("all")).collect();
        if self.model_checked || wanted.is_empty() {
            return;
        }
        let _ = roster;
        if oauth_c.iter().any(|n| decisions.get(n).and_then(Decision::usage).is_none()) {
            return; // an unreadable account could be the one carrying it
        }
        self.model_checked = true;
        let seen: Vec<String> = decisions
            .values()
            .filter_map(Decision::usage)
            .filter_map(|u| u.get("scoped").and_then(Value::as_array))
            .flatten()
            .filter_map(|row| row.get("name").and_then(Value::as_str))
            .map(str::to_lowercase)
            .collect();
        let missing: Vec<&str> =
            wanted.iter().filter(|m| !seen.contains(&m.to_lowercase())).map(|m| m.as_str()).collect();
        if missing.is_empty() {
            return;
        }
        let mut fields = Object::new();
        fields.insert(
            "message".into(),
            json!(format!(
                "autoswitch.model: {} matches no account's usage windows — only the 5h/7d limits are being \
                 watched for it (typo?)",
                missing.join(", ")
            )),
        );
        self.emit("config-warning", fields);
    }

    // -- the loop ---------------------------------------------------------------------

    fn next_delay(&self, outcome: Outcome, now: f64) -> f64 {
        let interval = self.settings.interval_seconds;
        if outcome == Outcome::Blocked {
            if let Some(until) = self.sleep_until {
                return (until - now).max(interval).min(MAX_SLEEP_S);
            }
            if self.blocked_wait_long {
                return interval.max(NO_RESET_FALLBACK_S);
            }
        }
        if outcome == Outcome::NoAction && self.idle_hold_slow {
            return interval.max(NO_RESET_FALLBACK_S);
        }
        let mut delay = interval * (0.9 + 0.2 * random_unit());
        if let Some(next) = self.active_next_poll {
            // Wake for the active account's next scheduled read, which near
            // a switch line comes sooner than the loop interval.
            delay = delay.min((next - now).max(15.0));
        }
        delay
    }

    /// Let the first interrupt finish any switch already underway.
    pub fn once(&mut self) -> Outcome {
        install_signal_handlers();
        self.tick()
    }

    pub fn dashboard(&mut self) -> i32 {
        self.dashboard = true;
        self.run_loop()
    }

    #[cfg(unix)]
    pub fn set_dashboard_threshold(&mut self, pct: f64) {
        self.settings.threshold = pct;
    }

    #[cfg(unix)]
    pub fn screen_tick(&mut self) -> (String, Duration) {
        self.last_event = Some(std::cell::RefCell::new(String::new()));
        let outcome = self.tick();
        let delay =
            if self.standby { self.settings.interval_seconds } else { self.next_delay(outcome, timefmt::now_epoch()) };
        (self.last_event.take().unwrap().into_inner(), Duration::from_secs_f64(delay.max(0.0)))
    }

    pub fn watch_interval(&self) -> Option<Duration> {
        (self.limit_watch.is_some() && !self.standby).then_some(LIMIT_WATCH_EVERY)
    }

    pub fn limit_hit(&mut self) -> bool {
        let Some(watch) = self.limit_watch.as_mut() else { return false };
        self.pending_hits.extend(watch.poll(
            &crate::paths::claude_config_home(),
            self.attribution_floor,
            timefmt::now_epoch(),
        ));
        !self.pending_hits.is_empty()
    }

    pub fn run_loop(&mut self) -> i32 {
        #[cfg(unix)]
        let mut events = crate::terminal::Events::new().ok();
        install_signal_handlers();
        // Settle LIVE vs standby before the banner says which this is; the
        // first tick then finds the lock already held (or retries).
        let _ = self.try_live();
        if !self.json {
            let weekly = self.settings.weekly_threshold.map(|w| format!(", weekly {}%", fmt_g(w))).unwrap_or_default();
            write_event(format_args!(
                "{}",
                dimmed(&format!(
                    "Auto-switch running: threshold {}%{weekly}, every {:.0}s{}{} — Ctrl-C to stop",
                    fmt_g(self.settings.threshold),
                    self.settings.interval_seconds,
                    if self.standby { " (standby)" } else { "" },
                    if self.dry_run { " (dry-run)" } else { "" }
                ))
            ));
            // Unattended switching is what this loop is for, and it is
            // exactly where a session that stops to ask goes unanswered.
            if !self.dry_run {
                if let Some(hint) = crate::settings::account_dialog_hint(&self.app.settings) {
                    eprintln!("{}", crate::style::muted(hint));
                }
            }
        }
        loop {
            if STOP.load(Ordering::SeqCst) {
                break;
            }
            if self.dashboard {
                write_event(format_args!("\x1b[2J\x1b[HAuto-switch · Ctrl-C to stop"));
            }
            let outcome = self.tick();
            if self.dashboard {
                if let Ok(Some(roster)) = self.app.roster() {
                    for line in crate::display::render_list(self.app, &roster, false, Scope::None) {
                        write_event(format_args!("{line}"));
                    }
                }
            }
            let now = timefmt::now_epoch();
            let delay = if self.standby { self.settings.interval_seconds } else { self.next_delay(outcome, now) };
            if delay > self.settings.interval_seconds * 1.5 {
                let mut fields = Object::new();
                fields.insert("seconds".into(), json!((delay * 10.0).round() / 10.0));
                fields.insert("until".into(), json!(timefmt::iso_z(now + delay)));
                self.emit("sleep", fields);
            }
            let deadline = std::time::Instant::now() + Duration::from_secs_f64(delay.max(0.0));
            let mut next_look = self.watch_interval().map(|interval| std::time::Instant::now() + interval);
            while std::time::Instant::now() < deadline && !STOP.load(Ordering::SeqCst) {
                let wake = next_look.unwrap_or(deadline).min(deadline);
                #[cfg(unix)]
                let waited = events.as_mut().is_some_and(|events| events.wait(false, Some(wake)).is_ok());
                #[cfg(not(unix))]
                let waited = false;
                if !waited {
                    std::thread::sleep(
                        wake.saturating_duration_since(std::time::Instant::now()).min(Duration::from_secs(1)),
                    );
                }
                if next_look.is_some_and(|at| at <= std::time::Instant::now()) && !STOP.load(Ordering::SeqCst) {
                    if self.limit_hit() {
                        break;
                    }
                    next_look = self.watch_interval().map(|interval| std::time::Instant::now() + interval);
                }
            }
        }
        if INTERRUPTED.load(Ordering::SeqCst) {
            if self.json {
                eprintln!("\nAuto-switch stopped");
            } else {
                write_event(format_args!("\nAuto-switch stopped"));
            }
            return 130;
        }
        0
    }
}

/// A slot stored as either a number or a string.
fn value_to_slot(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(label: &str, pct: f64, reset_in: Option<f64>, now: f64) -> Window {
        Window { label: label.into(), pct, resets_at: reset_in.map(|s| timefmt::iso_z(now + s)) }
    }

    fn reading(windows: Vec<Window>, lines: Lines, now: f64) -> Reading {
        Reading {
            headroom: usage::headroom_of(&windows),
            binding: usage::binding_window(&windows, &lines),
            seven_day_reset: windows
                .iter()
                .find(|w| w.label == "7d")
                .and_then(|w| usage::future_reset(w.resets_at.as_deref(), now)),
            windows,
            lines: Some(lines),
        }
    }

    const LINES: Lines = Lines { threshold: 90.0, weekly: None, scale: 90.0 };

    fn engine_with<'a>(app: &'a App, strategy: &str) -> Engine<'a> {
        let mut settings = AutoSettings::from(&app.settings);
        settings.strategy = strategy.to_string();
        Engine::new(app, settings, true, true)
    }

    fn test_app(dir: &std::path::Path) -> App {
        use crate::keychain::DirKeychain;
        use crate::paths::DataPaths;
        use crate::platform::Platform;
        use crate::settings::Settings;
        use crate::store::CredentialStore;
        use crate::usage_store::UsageStore;
        let paths = DataPaths::new(dir.join("data"));
        App {
            platform: Platform::Linux,
            store: CredentialStore::new(Platform::Linux, paths.clone(), Box::new(DirKeychain::new(&dir.join("kc")))),
            usage: UsageStore::new(&paths.cache_dir),
            settings: Settings::load(&paths.root),
            paths,
            verdicts: std::sync::Mutex::new(HashMap::new()),
            session_login_looks: std::sync::Mutex::new(HashMap::new()),
            ignored_logins: Default::default(),
            snapshot_cache: Default::default(),
        }
    }

    fn fleet(now: f64, rows: &[(&str, f64, f64, f64)]) -> (Vec<String>, HashMap<String, Reading>) {
        // (num, 5h pct, 7d pct, 7d reset in seconds)
        let mut readings = HashMap::new();
        let mut order = Vec::new();
        for (num, five, seven, reset) in rows {
            order.push(num.to_string());
            readings.insert(
                num.to_string(),
                reading(
                    vec![window("5h", *five, Some(3600.0), now), window("7d", *seven, Some(*reset), now)],
                    LINES,
                    now,
                ),
            );
        }
        (order, readings)
    }

    #[test]
    fn best_picks_the_most_headroom_and_respects_hysteresis() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let engine = engine_with(&app, "best");
        let now = 1_000_000.0;
        let (order, readings) = fleet(
            now,
            &[
                ("1", 92.0, 10.0, 86400.0),
                ("2", 50.0, 10.0, 86400.0),
                ("3", 20.0, 10.0, 86400.0),
                ("4", 88.0, 10.0, 86400.0),
            ],
        );
        let (ranked, any_known, _) = engine.rank_candidates(Trigger::Proactive, "1", &order[1..], &readings, None, now);
        assert!(any_known);
        // 4 is barely better than the active account: inside the hysteresis.
        assert_eq!(ranked, vec!["3", "2"]);
    }

    #[test]
    fn a_candidate_over_its_own_line_is_not_a_normal_landing() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let engine = engine_with(&app, "best");
        let now = 1_000_000.0;
        let (order, readings) =
            fleet(now, &[("1", 95.0, 10.0, 86400.0), ("2", 91.0, 10.0, 86400.0), ("3", 60.0, 10.0, 86400.0)]);
        let (ranked, _, _) = engine.rank_candidates(Trigger::Proactive, "1", &order[1..], &readings, None, now);
        assert_eq!(ranked, vec!["3"]);
    }

    #[test]
    fn at_limit_escapes_to_anything_with_room_and_never_to_an_exhausted_account() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let engine = engine_with(&app, "best");
        let now = 1_000_000.0;
        let (order, readings) = fleet(
            now,
            &[
                ("1", 100.0, 10.0, 86400.0),
                ("2", 100.0, 10.0, 86400.0),
                ("3", 96.0, 10.0, 86400.0),
                ("4", 93.0, 10.0, 86400.0),
            ],
        );
        let (ranked, _, _) = engine.rank_candidates(Trigger::AtLimit, "1", &order[1..], &readings, None, now);
        // Everything is over its line: rank by raw headroom; 2 is spent.
        assert_eq!(ranked, vec!["4", "3"]);
    }

    #[test]
    fn the_no_return_bar_blocks_an_immediate_bounce() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let engine = engine_with(&app, "best");
        let now = 1_000_000.0;
        let (order, readings) = fleet(now, &[("1", 91.0, 10.0, 86400.0), ("2", 40.0, 10.0, 86400.0)]);
        let (ranked, _, _) = engine.rank_candidates(Trigger::Proactive, "1", &order[1..], &readings, Some("2"), now);
        assert!(ranked.is_empty());
        let mut state = Object::new();
        state.insert("lastSwitchFrom".into(), json!(2));
        state.insert("lastSwitchTo".into(), json!("1"));
        state.insert("leftHeadroom".into(), json!(5.0));
        state.insert("leftRecoveryAt".into(), Value::Null);
        state.insert("leftTrigger".into(), json!("proactive"));
        // 2 has far more headroom than the active account now: recovered.
        let recovered = engine.left_account_recovered(&state, "1", &readings, &HashMap::new(), now);
        assert!(recovered);
        assert_eq!(engine.no_return_account(&state, Trigger::Proactive, "1", recovered, &readings), None);
        // Had the user moved by hand, the bar would not apply at all.
        state.insert("lastSwitchTo".into(), json!("9"));
        assert_eq!(engine.no_return_account(&state, Trigger::Proactive, "1", false, &readings), None);
    }

    #[test]
    fn weekly_first_lands_on_the_soonest_reset_when_leaving_a_spent_account() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let engine = engine_with(&app, "weekly-first");
        let now = 1_000_000.0;
        // (num, 5h, 7d, weekly reset). 2 resets soonest but is nearly spent;
        // 3 resets next and has room; 4 has the most left but resets last.
        let (order, readings) = fleet(
            now,
            &[
                ("1", 100.0, 100.0, 86400.0),
                ("2", 0.0, 85.0, 3600.0),
                ("3", 0.0, 40.0, 86400.0),
                ("4", 0.0, 5.0, 6.0 * 86400.0),
            ],
        );
        let (ranked, _, _) = engine.rank_candidates(Trigger::AtLimit, "1", &order[1..], &readings, None, now);
        // Roomy accounts by soonest reset, then the tight one.
        assert_eq!(ranked, vec!["3", "4", "2"]);
        // `best` would simply take the most headroom.
        let best = engine_with(&app, "best");
        let (ranked, _, _) = best.rank_candidates(Trigger::AtLimit, "1", &order[1..], &readings, None, now);
        assert_eq!(ranked, vec!["4", "3", "2"]);
    }

    #[test]
    fn a_reported_limit_reads_as_a_full_window_until_it_resets_or_is_overruled() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let mut engine = engine_with(&app, "weekly-first");
        let now = 1_000_000.0;
        let mut roster = Roster::empty();
        roster.accounts_mut().insert("1".into(), json!({"email": "a@x.com", "organizationUuid": ""}));
        let usage = json!({"seven_day": {"pct": 99.0, "resets_at": timefmt::iso_z(now + 86400.0)}});
        let decision = Decision::Usage(usage.clone());
        let fresh = UsageEntry {
            last_good: Some(usage.clone()),
            fetched_at: Some(now - 10.0),
            exists: true,
            ..Default::default()
        };
        // No refusal recorded: one point of room left.
        assert_eq!(engine.reading(&roster, "1", Some(&decision), &fresh, now).headroom, Some(1.0));
        // Claude Code was refused a minute ago: the week is spent.
        engine.hits =
            json!({"1": {"seven_day": {"resetsAt": now + 86400.0, "at": now - 60.0}}}).as_object().cloned().unwrap();
        assert_eq!(engine.reading(&roster, "1", Some(&decision), &fresh, now).headroom, Some(0.0));
        // Even with no usage reading at all.
        assert_eq!(engine.reading(&roster, "1", None, &UsageEntry::default(), now).headroom, Some(0.0));
        // A reading taken well after the refusal that shows room overrules it.
        let later =
            UsageEntry { last_good: Some(usage.clone()), fetched_at: Some(now), exists: true, ..Default::default() };
        engine.hits =
            json!({"1": {"seven_day": {"resetsAt": now + 86400.0, "at": now - 400.0}}}).as_object().cloned().unwrap();
        assert_eq!(engine.reading(&roster, "1", Some(&decision), &later, now).headroom, Some(1.0));
        // A model-specific refusal stands until its reset: the usage
        // endpoint may not report that bucket at all.
        engine.hits = json!({"1": {"seven_day_fable": {"resetsAt": now + 86400.0, "at": now - 4000.0}}})
            .as_object()
            .cloned()
            .unwrap();
        assert_eq!(engine.reading(&roster, "1", Some(&decision), &later, now).headroom, Some(0.0));
        // And every refusal lapses at its reset.
        engine.hits = json!({"1": {"seven_day_fable": {"resetsAt": now - 1.0, "at": now - 4000.0}}})
            .as_object()
            .cloned()
            .unwrap();
        assert_eq!(engine.reading(&roster, "1", Some(&decision), &later, now).headroom, Some(1.0));
    }

    #[test]
    fn consume_first_moves_to_the_soonest_weekly_reset() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let engine = engine_with(&app, "consume-first");
        let now = 1_000_000.0;
        let (order, readings) = fleet(
            now,
            &[
                ("1", 30.0, 30.0, 5.0 * 86400.0),
                ("2", 10.0, 10.0, 2.0 * 86400.0),
                ("3", 10.0, 10.0, 86400.0),
                ("4", 10.0, 10.0, 6.0 * 86400.0),
            ],
        );
        let (ranked, _, active_reset) =
            engine.rank_candidates(Trigger::ConsumeFirst, "1", &order[1..], &readings, None, now);
        assert!(active_reset.is_some());
        // 4 resets later than the active account, so it is not a target.
        assert_eq!(ranked, vec!["3", "2"]);
    }

    #[test]
    fn priority_never_displaces_a_ready_active_account_of_the_same_tier() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let engine = engine_with(&app, "priority-consume-first");
        let now = 1_000_000.0;
        let (order, readings) =
            fleet(now, &[("1", 30.0, 30.0, 86400.0), ("2", 10.0, 10.0, 86400.0), ("3", 95.0, 10.0, 3600.0)]);
        let mut roster = Roster::empty();
        for n in ["1", "2", "3"] {
            roster.accounts_mut().insert(n.into(), json!({"email": format!("{n}@x.com"), "organizationUuid": ""}));
        }
        let (ranked, _, _) = engine.rank_priority(&roster, "1", true, &order[1..], &readings);
        // Same tier, same reset: stay. 3 is over its line: never a landing.
        assert!(ranked.is_empty());
        roster.account_mut("2").unwrap().insert("priority".into(), json!(10));
        let (ranked, _, _) = engine.rank_priority(&roster, "1", true, &order[1..], &readings);
        assert_eq!(ranked, vec!["2"]);
    }

    #[test]
    fn weekly_line_binds_the_seven_day_window() {
        let now = 1_000_000.0;
        let lines = Lines { threshold: 90.0, weekly: Some(97.0), scale: 90.0 };
        let r = reading(vec![window("5h", 50.0, None, now), window("7d", 95.0, Some(86400.0), now)], lines, now);
        // 95% of the week is under a 97% weekly line.
        assert!(!r.over());
        let strict = reading(vec![window("5h", 50.0, None, now), window("7d", 95.0, Some(86400.0), now)], LINES, now);
        assert!(strict.over());
    }

    #[test]
    fn earliest_recovery_needs_every_spent_account_to_have_a_reset() {
        let now = 1_000_000.0;
        let spent = |reset: Option<f64>| {
            Decision::Usage(json!({"five_hour": {"pct": 100.0, "resets_at": reset.map(|s| timefmt::iso_z(now + s))}}))
        };
        let both = HashMap::from([("1".to_string(), spent(Some(600.0))), ("2".to_string(), spent(Some(1200.0)))]);
        assert_eq!(Engine::earliest_recovery(&both, &[], now), Some(now + 600.0));
        let unknown = HashMap::from([("1".to_string(), spent(Some(600.0))), ("2".to_string(), spent(None))]);
        assert_eq!(Engine::earliest_recovery(&unknown, &[], now), None);
    }

    fn roster_slot_two() -> Roster {
        let mut roster = Roster::empty();
        roster
            .accounts_mut()
            .insert("2".into(), json!({"email": "b@example.com", "uuid": "uuid-2", "organizationUuid": ""}));
        roster
    }

    fn login(token: &str) -> String {
        json!({"claudeAiOauth": {
            "accessToken": format!("sk-{token}"), "refreshToken": format!("rt-{token}"),
            "expiresAt": 99_999_999_999_000i64, "accountUuid": "uuid-2",
        }})
        .to_string()
    }

    fn other_account() -> crate::oauth::Identity {
        crate::oauth::Identity {
            uuid: "uuid-somebody-else".into(),
            email: Some("z@example.com".into()),
            organization_uuid: Some(String::new()),
        }
    }

    #[test]
    fn a_set_aside_token_of_another_account_is_judged_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let mut engine = engine_with(&app, "best");
        let roster = roster_slot_two();
        let spent = login("2");
        let renewed = login("2f");

        // Saved in the slot: the reply already names another account.
        let outcome = crate::oauth::RefreshOutcome {
            credentials: Some(renewed.clone()),
            token_account: Some(other_account()),
            consumed_fp: creds::credential_fingerprint(&spent),
            ..Default::default()
        };
        assert_eq!(engine.freshen_outcome(&roster, "2", &outcome), "identity-conflict");
        assert_eq!(engine.refused_fp, creds::credential_fingerprint(&renewed));
        assert_eq!(engine.set_aside_fp, None);

        // Set aside (the save failed, so the gate kept the successor out of
        // the slot): still judged now, and both logins are named — the
        // spent one in the slot, the refused one waiting to be adopted.
        let mut engine = engine_with(&app, "best");
        let outcome = crate::oauth::RefreshOutcome {
            credentials: Some(renewed.clone()),
            error: Some("transient".into()),
            token_account: Some(other_account()),
            consumed_fp: creds::credential_fingerprint(&spent),
            stashed: true,
        };
        assert_eq!(engine.freshen_outcome(&roster, "2", &outcome), "identity-conflict");
        assert_eq!(engine.refused_fp, creds::credential_fingerprint(&spent));
        assert_eq!(engine.set_aside_fp, creds::credential_fingerprint(&renewed));

        // The slot's own account, set aside: no conflict, the gate's error
        // stands as it was.
        let mut engine = engine_with(&app, "best");
        let outcome = crate::oauth::RefreshOutcome {
            token_account: Some(crate::oauth::Identity {
                uuid: "uuid-2".into(),
                email: Some("b@example.com".into()),
                organization_uuid: Some(String::new()),
            }),
            ..outcome
        };
        assert_eq!(engine.freshen_outcome(&roster, "2", &outcome), "transient");
    }

    #[test]
    fn a_failed_write_back_is_not_reported_as_network_trouble() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let mut engine = engine_with(&app, "best");
        let roster = roster_slot_two();
        let outcome = crate::oauth::RefreshOutcome::failed("stash-write-failed");
        assert_eq!(engine.freshen_outcome(&roster, "2", &outcome), "stash-write-failed");
    }

    #[test]
    fn every_due_candidate_is_polled_stalest_first_and_a_capped_row_is_skipped() {
        let now = 1_000_000.0;
        let due_entry = |last: f64, attempts: usize| UsageEntry {
            fetched_at: Some(last),
            next_poll_at: Some(now - 1.0),
            attempts_in_window: attempts,
            exists: true,
            ..Default::default()
        };
        let entries =
            HashMap::from([("2".to_string(), due_entry(now - 100.0, 0)), ("3".to_string(), due_entry(now - 300.0, 0))]);
        let pool = vec!["2".to_string(), "3".to_string()];
        assert_eq!(Engine::due_candidates(&pool, &entries, now), vec!["3".to_string(), "2".to_string()]);
        // At the hourly cap reserve would refuse the row, so no poll is spent on it.
        let capped = HashMap::from([
            ("2".to_string(), due_entry(now - 100.0, 0)),
            ("3".to_string(), due_entry(now - 300.0, crate::usage_store::ATTEMPTS_PER_HOUR_MAX)),
        ]);
        assert_eq!(Engine::due_candidates(&pool, &capped, now), vec!["2".to_string()]);
    }

    #[test]
    fn a_login_of_another_account_is_not_reported_as_network_trouble() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let mut engine = engine_with(&app, "best");
        let roster = roster_slot_two();
        let outcome = crate::oauth::RefreshOutcome::failed("foreign-lineage");
        assert_eq!(engine.freshen_outcome(&roster, "2", &outcome), "foreign-lineage");
    }

    #[test]
    fn a_set_aside_quarantine_holds_when_the_token_reaches_the_slot() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let engine = engine_with(&app, "best");
        let roster = roster_slot_two();
        let spent = login("2");
        let renewed = login("2f");
        app.write_account_credentials("2", "b@example.com", &spent).unwrap();
        engine.quarantine(
            &roster,
            "2",
            "identity-conflict",
            creds::credential_fingerprint(&spent),
            creds::credential_fingerprint(&renewed),
        );
        let state = engine.read_state();
        let entry = &state["quarantine"]["2"];
        assert_eq!(entry["reason"], "identity-conflict");
        assert_eq!(entry["setAsideFingerprint"], json!(creds::credential_fingerprint(&renewed).unwrap()));

        // A later pass adopts the set-aside token into the slot: still the
        // refused login, so the quarantine holds.
        app.write_account_credentials("2", "b@example.com", &renewed).unwrap();
        engine.release_recovered_quarantines(&roster, &engine.read_state());
        assert!(engine.read_state()["quarantine"].get("2").is_some(), "{:?}", engine.read_state());

        // A new sign-in stored in the slot releases it.
        app.write_account_credentials("2", "b@example.com", &login("2b")).unwrap();
        engine.release_recovered_quarantines(&roster, &engine.read_state());
        assert!(engine.read_state().get("quarantine").is_none(), "{:?}", engine.read_state());
    }

    fn roster_of(rows: &[(&str, &str, &str, &str)]) -> Roster {
        let mut roster = Roster::empty();
        for (num, email, org, uuid) in rows {
            roster
                .accounts_mut()
                .insert(num.to_string(), json!({"email": email, "uuid": uuid, "organizationUuid": org}));
        }
        roster
    }

    fn bar_on(engine: &Engine, num: &str, entry: Value) {
        let key = num.to_string();
        engine
            .update_state(|state| {
                let mut q = state.get("quarantine").and_then(Value::as_object).cloned().unwrap_or_default();
                q.insert(key, entry);
                state.insert("quarantine".into(), Value::Object(q));
            })
            .unwrap();
    }

    fn bar_entry(email: &str, org: Option<&str>, fp: &str) -> Value {
        let mut entry = json!({
            "email": email, "reason": "invalid_grant", "at": "2026-01-01T00:00:00Z",
            "refreshTokenFingerprint": fp,
        });
        if let Some(org) = org {
            entry.as_object_mut().unwrap().insert("organizationUuid".into(), json!(org));
        }
        entry
    }

    #[test]
    fn a_swap_carries_the_bar_to_the_accounts_new_slot() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let engine = engine_with(&app, "best");
        let before = roster_of(&[("2", "b@example.com", "org-b", "uuid-2"), ("3", "c@example.com", "org-c", "uuid-3")]);
        let fp = creds::credential_fingerprint(&login("2"));
        engine.quarantine(&before, "2", "invalid_grant", fp.clone(), None);
        assert_eq!(engine.read_state()["quarantine"]["2"]["organizationUuid"], "org-b");

        let after = roster_of(&[("2", "c@example.com", "org-c", "uuid-3"), ("3", "b@example.com", "org-b", "uuid-2")]);
        engine.release_recovered_quarantines(&after, &engine.read_state());
        let q = &engine.read_state()["quarantine"];
        assert!(q.get("2").is_none(), "{q}");
        assert_eq!(q["3"]["email"], "b@example.com");
        assert_eq!(q["3"]["refreshTokenFingerprint"], json!(fp.unwrap()));
    }

    #[test]
    fn two_barred_slots_that_exchanged_keep_both_bars() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let engine = engine_with(&app, "best");
        let before = roster_of(&[("2", "b@example.com", "org-b", "uuid-2"), ("3", "c@example.com", "org-c", "uuid-3")]);
        engine.quarantine(&before, "2", "invalid_grant", creds::credential_fingerprint(&login("2")), None);
        engine.quarantine(&before, "3", "invalid_grant", creds::credential_fingerprint(&login("3")), None);

        let after = roster_of(&[("2", "c@example.com", "org-c", "uuid-3"), ("3", "b@example.com", "org-b", "uuid-2")]);
        // The same decision made twice, from the one snapshot, keeps both:
        // the second settle finds neither source still holding the entry it
        // judged and leaves the carried bars alone.
        let snapshot = engine.read_state();
        engine.release_recovered_quarantines(&after, &snapshot);
        engine.release_recovered_quarantines(&after, &snapshot);
        let q = &engine.read_state()["quarantine"];
        assert_eq!(q["2"]["email"], "c@example.com", "{q}");
        assert_eq!(q["3"]["email"], "b@example.com", "{q}");
    }

    #[test]
    fn a_slots_own_record_wins_over_a_carried_one() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let engine = engine_with(&app, "best");
        let own = login("own");
        let roster = roster_of(&[("2", "c@example.com", "org-c", "uuid-3"), ("3", "b@example.com", "org-b", "uuid-2")]);
        app.write_account_credentials("3", "b@example.com", &own).unwrap();
        bar_on(&engine, "3", bar_entry("b@example.com", Some("org-b"), &creds::credential_fingerprint(&own).unwrap()));
        bar_on(&engine, "2", bar_entry("b@example.com", Some("org-b"), "sha256:carried"));
        engine.release_recovered_quarantines(&roster, &engine.read_state());
        let q = &engine.read_state()["quarantine"];
        assert!(q.get("2").is_none(), "{q}");
        assert_eq!(q["3"]["refreshTokenFingerprint"], json!(creds::credential_fingerprint(&own).unwrap()));
    }

    #[test]
    fn a_legacy_record_is_released_not_carried() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let engine = engine_with(&app, "best");
        bar_on(&engine, "2", bar_entry("b@example.com", None, "sha256:old"));
        let after = roster_of(&[("2", "c@example.com", "org-c", "uuid-3"), ("3", "b@example.com", "org-b", "uuid-2")]);
        engine.release_recovered_quarantines(&after, &engine.read_state());
        assert!(engine.read_state().get("quarantine").is_none(), "{:?}", engine.read_state());
    }

    #[test]
    fn a_release_does_not_eat_a_bar_carried_onto_the_same_slot() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let engine = engine_with(&app, "best");
        // Slot 2's bar is for an account no slot holds (released); slot 3's
        // bar is for the account slot 2 now holds (carried onto it).
        bar_on(&engine, "2", bar_entry("gone@example.com", Some("org-g"), "sha256:gone"));
        bar_on(&engine, "3", bar_entry("b@example.com", Some("org-b"), "sha256:kept"));
        let after = roster_of(&[("2", "b@example.com", "org-b", "uuid-2"), ("3", "c@example.com", "org-c", "uuid-3")]);
        engine.release_recovered_quarantines(&after, &engine.read_state());
        let q = &engine.read_state()["quarantine"];
        assert!(q.get("3").is_none(), "{q}");
        assert_eq!(q["2"]["refreshTokenFingerprint"], "sha256:kept", "{q}");
    }

    #[test]
    fn only_one_engine_is_live_and_standby_promotes() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let mut first = Engine::new(&app, AutoSettings::from(&app.settings), false, true);
        let mut second = Engine::new(&app, AutoSettings::from(&app.settings), false, true);
        assert_eq!(first.try_live(), None);
        assert_eq!(second.try_live(), Some(Outcome::Blocked));
        assert!(second.standby);
        // The holder goes away (its lock drops with it): standby takes over.
        first.live_lock = None;
        assert_eq!(second.try_live(), None);
        assert!(!second.standby);
    }
}
