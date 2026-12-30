//! `cswap list` and `cswap status`: human rendering and the `--json`
//! payloads.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::accounts;
use crate::app::App;
use crate::collect::{self, Collected, Scope};
use crate::creds;
use crate::error::Result;
use crate::jsonio::{self, Object};
use crate::limitwatch;
use crate::paths;
use crate::plans::{self, PlanStore};
use crate::roster::{org_tag_shown, Roster};
use crate::session;
use crate::style::{self, accent, bold, bold_accent, dimmed, muted, yellow};
use crate::timefmt;
use crate::usage::{self, compute_pace};
use crate::usage_store::{Decision, ReserveMode, UsageEntry, SERVE_TTL_S};

/// How far ahead a stored login's expiry is worth showing.
pub(crate) const LOGIN_DUE_WITHIN_S: f64 = 7.0 * 86400.0;
/// A plan label not refreshed for this long is shown with its age.
pub(crate) const PLAN_STALE_S: f64 = 12.0 * 3600.0;

/// The terminal layout of the same views. A child module, so that it words
/// its lines with the helpers below.
#[path = "bars.rs"]
pub(crate) mod bars;

pub(crate) fn ago(seconds: f64) -> String {
    let s = seconds.max(0.0) as i64;
    if s < 60 {
        "just now".into()
    } else if s < 3600 {
        format!("{}m ago", s / 60)
    } else if s < 86400 {
        format!("{}h ago", s / 3600)
    } else {
        format!("{}d ago", s / 86400)
    }
}

pub(crate) fn money(value: f64) -> String {
    let cents = (value * 100.0).round() as i64;
    let whole = (cents / 100).abs().to_string();
    let mut grouped = String::new();
    for (i, c) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(c);
    }
    format!("{}${grouped}.{:02}", if cents < 0 { "-" } else { "" }, (cents % 100).abs())
}

fn pct_cell(pct: Option<f64>) -> String {
    match pct {
        Some(p) => format!("{p:>3.0}%"),
        None => "   ?".into(),
    }
}

/// `(countdown, clock)` recomputed now from a window's reset time.
fn reset_strings(window: &Object, now: f64) -> Option<(String, String, bool)> {
    let ts = timefmt::parse_iso(jsonio::get_str(window, "resets_at"))?;
    Some((timefmt::format_countdown(ts - now), timefmt::clock_string(ts, now), ts <= now))
}

fn window_body(window: &Object, marker: &str, now: f64) -> String {
    let pct = window.get("pct").and_then(Value::as_f64);
    match reset_strings(window, now) {
        // The window has reset since the numbers were read: the old
        // percentage says nothing about the new one.
        Some((_, clock, true)) => format!("   ?   {:<6} {clock}", "reset"),
        Some((countdown, clock, false)) => format!("{}   resets {clock:<12}  in {countdown}{marker}", pct_cell(pct)),
        None => format!("{}{marker}", pct_cell(pct)),
    }
}

/// The `(label, body)` rows of a usage reading.
fn usage_rows(usage: &Value, fetched_at: Option<f64>, now: f64) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    let Some(map) = usage.as_object() else { return rows };
    if let Some(spend) = map.get("spend").and_then(Value::as_object) {
        let pct = pct_cell(spend.get("pct").and_then(Value::as_f64));
        let amounts = format!(
            "{} / {}",
            money(spend.get("used").and_then(Value::as_f64).unwrap_or(0.0)),
            money(spend.get("limit").and_then(Value::as_f64).unwrap_or(0.0))
        );
        rows.push((
            "$$".to_string(),
            match reset_strings(spend, now) {
                Some((_, clock, _)) => format!("{pct}   resets {clock:<12}  {amounts}"),
                None => format!("{pct}   {amounts}"),
            },
        ));
    }
    if let Some(w) = map.get("five_hour").and_then(Value::as_object) {
        rows.push(("5h".into(), window_body(w, "", now)));
    }
    if let Some(w) = map.get("seven_day").and_then(Value::as_object) {
        let ahead = compute_pace(&Value::Object(w.clone()), fetched_at).is_some_and(|p| p.ahead);
        rows.push(("7d".into(), window_body(w, if ahead { "  (ahead of pace)" } else { "" }, now)));
    }
    for row in map.get("scoped").and_then(Value::as_array).into_iter().flatten() {
        let Some(w) = row.as_object() else { continue };
        let name = jsonio::get_str(w, "name");
        if name.is_empty() {
            continue;
        }
        let marker = if w.get("pct").and_then(Value::as_f64).is_some_and(|p| p >= 100.0) {
            "  (!)"
        } else if compute_pace(row, fetched_at).is_some_and(|p| p.ahead) {
            "  (ahead of pace)"
        } else {
            ""
        };
        rows.push((name.to_string(), window_body(w, marker, now)));
    }
    if let Some(rejected) = map.get("rejected").and_then(Value::as_object) {
        rows.push((
            "probe".into(),
            match reset_strings(rejected, now) {
                Some((countdown, clock, false)) => format!("rejected   until {clock:<12}  in {countdown}"),
                _ => "rejected".into(),
            },
        ));
    }
    rows
}

/// The `login` row, while a stored login is close to needing a new sign-in.
fn login_row(login_expires_at: Option<f64>, quarantined: bool, now: f64) -> Option<(String, String)> {
    let expires = login_expires_at.filter(|_| !quarantined)?;
    let remaining = expires - now;
    if remaining > LOGIN_DUE_WITHIN_S {
        return None;
    }
    let clock = timefmt::clock_string(expires, now);
    let body = if remaining > 0.0 {
        format!("      expires {clock:<12}  in {}", timefmt::format_countdown(remaining))
    } else {
        format!("      expired {clock:<12}  re-login needed")
    };
    Some(("login".into(), body))
}

fn render_rows(rows: &[(String, String)]) -> Vec<String> {
    let width = rows.iter().map(|(label, _)| label.chars().count()).max().unwrap_or(0) + 1;
    rows.iter()
        .enumerate()
        .map(|(i, (label, body))| {
            let branch = if i + 1 == rows.len() { "└" } else { "├" };
            let text = format!("{:<width$} {body}", format!("{label}:"));
            format!("{} {}", dimmed(branch), muted(&text))
        })
        .collect()
}

fn error_note(kind: &str) -> String {
    match kind {
        "store-unmirrored" => "CLAUDE_SECURESTORAGE_CONFIG_DIR set — unset it or run from a normal shell".into(),
        "invalid_client" => "cswap's OAuth client was rejected — systemic, not this account".into(),
        "consume-busy" => "another cswap surface holds the slot — retries next pass".into(),
        "stash-unreadable" => "this slot's stashed successor is unreadable — unlock the keychain or fix the file, \
                               then retry; `cswap unclaimed` inspects it"
            .into(),
        "stash-write-failed" => "a refreshed login set aside for this slot could not be written back; fix the \
                                 storage failure, then retry"
            .into(),
        "live-login" => {
            "the live login is this account's, so Claude Code renews it — switch to this account to realign".into()
        }
        "oauth_not_allowed_for_organization" => "this account's organization does not allow OAuth sign-in (a lapsed \
                                                 plan or an org policy), so its usage cannot be read — renewing the \
                                                 plan restores it"
            .into(),
        "tls-cert" => "the TLS certificate was refused — if a proxy re-signs traffic, trust its CA in the OS \
                       certificate store; otherwise check for a captive portal or a wrong system clock"
            .into(),
        "setup-token" => "setup-tokens cannot read the usage endpoint".into(),
        other => other.to_string(),
    }
}

fn sentinel_note(sentinel: &str, num: &str) -> String {
    match sentinel {
        "token expired" => "token expired — refresh deferred this pass; retries automatically".into(),
        "foreign credential" => "live credential belongs to another account — a switch repairs it".into(),
        "api key" => "API key (no quota)".into(),
        "keychain unavailable" => "keychain unavailable — locked or in use; try again".into(),
        "re-login needed" => format!("re-login needed — refresh token dead; run: cswap login {num}"),
        other => other.to_string(),
    }
}

/// The rows for limits Claude Code itself reported on an account.
fn limit_hit_rows(hits: &[(String, f64)], now: f64) -> Vec<(String, String)> {
    hits.iter()
        .map(|(limit_type, resets_at)| {
            (
                "limit".to_string(),
                format!(
                    "{} limit hit   resets {:<12}  in {}",
                    limitwatch::limit_label(limit_type),
                    timefmt::clock_string(*resets_at, now),
                    timefmt::format_countdown(resets_at - now)
                ),
            )
        })
        .collect()
}

/// The usage block under one account, without indentation.
fn usage_entry_lines(
    entry: &UsageEntry,
    num: &str,
    login_expires_at: Option<f64>,
    hits: &[(String, f64)],
    now: f64,
) -> Vec<String> {
    let age = entry.age_s(now);
    if let Some(sentinel) = &entry.sentinel {
        let mut lines = vec![dimmed(&sentinel_note(sentinel, num))];
        let mut rows: Vec<(String, String)> = Vec::new();
        let mut children: Vec<String> = Vec::new();
        if sentinel != "api key" {
            if let (Some(last), Some(age)) = (&entry.last_good, age) {
                if let Some(headroom) = usage::account_headroom(last, &[]) {
                    children.push(format!("last seen {:.0}% used · {}", 100.0 - headroom, ago(age)));
                }
            }
        }
        if let Some(row) = login_row(login_expires_at, sentinel == "re-login needed", now) {
            rows.push(row);
        }
        let total = children.len() + rows.len();
        for (i, child) in children.iter().enumerate() {
            let branch = if i + 1 == total { "└" } else { "├" };
            lines.push(format!("{} {}", dimmed(branch), muted(child)));
        }
        if let Some((label, body)) = rows.first() {
            lines.push(format!("{} {}", dimmed("└"), muted(&format!("{label}: {body}"))));
        }
        return lines;
    }
    let Some(last) = &entry.last_good else {
        let mut lines = vec![dimmed(&match &entry.last_error {
            Some(kind) => format!("usage unavailable ({})", error_note(kind)),
            None => "usage unavailable".to_string(),
        })];
        let mut rows = limit_hit_rows(hits, now);
        rows.extend(login_row(login_expires_at, false, now));
        lines.extend(render_rows(&rows));
        return lines;
    };
    let mut lines = Vec::new();
    let mut rows = usage_rows(last, entry.fetched_at, now);
    if let Some(age) = age.filter(|a| *a > SERVE_TTL_S) {
        let decision_grade = matches!(entry.decision(now), Decision::Usage(_));
        if let Some(kind) = &entry.last_error {
            lines.push(dimmed(&format!("last read {} ({})", ago(age), error_note(kind))));
        } else if !decision_grade {
            lines.push(dimmed(&format!("last read {}", ago(age))));
        } else if let Some(last_row) = rows.last_mut() {
            last_row.1.push_str(&format!(" · {}", ago(age)));
        }
    }
    rows.extend(limit_hit_rows(hits, now));
    if let Some(row) = login_row(login_expires_at, false, now) {
        rows.push(row);
    }
    lines.extend(render_rows(&rows));
    lines
}

fn token_status(credentials: &str, now: f64) -> String {
    let refresh = if creds::extract_refresh_token(credentials).is_some() { "yes" } else { "no" };
    match creds::access_token_expires_at_ms(credentials) {
        Some(ms) => {
            let at = ms as f64 / 1000.0;
            format!(
                "{}, refresh token {refresh}, expires {} in {}",
                if creds::is_access_token_expired(credentials) { "expired" } else { "fresh" },
                timefmt::clock_string(at, now),
                timefmt::format_countdown(at - now)
            )
        }
        None => format!("unknown expiry, refresh token {refresh}"),
    }
}

fn token_status_lines(app: &App, roster: &Roster, num: &str, collected: &Collected, now: f64) -> Vec<String> {
    if roster.is_api_key(num) {
        return Vec::new();
    }
    let stored = collected.stored.get(num).map(String::as_str).unwrap_or("");
    let mut lines = Vec::new();
    if Some(num) == collected.active_num.as_deref() {
        lines.push(format!("active profile: {}", token_status(stored, now)));
    } else {
        let email = roster.email(num);
        let dir = session::session_dir(&app.paths, num, &email);
        if let Some(profile) = session::read_session_credentials(&app.store, &dir) {
            let same = session::read_session_identity(&dir).is_none_or(|(e, _)| e == email);
            lines.push(if same {
                format!("session profile: {}", token_status(&profile, now))
            } else {
                "session profile: ignored (different account)".to_string()
            });
        }
        lines.push(format!("stored backup: {}", token_status(stored, now)));
    }
    lines.into_iter().map(|l| format!("{} {}", dimmed("•"), muted(&l))).collect()
}

fn plan_marker(collected: &Collected, roster: &Roster, num: &str, now: f64) -> String {
    let Some(record) = PlanStore::record(&collected.plans, &roster.email(num), &roster.org_uuid(num)) else {
        return String::new();
    };
    let Some(plan) = record.get("plan").and_then(Value::as_object) else {
        return String::new();
    };
    let label = plans::label(plan);
    let styled = if plans::expired(plan) { yellow(&label) } else { muted(&label) };
    let mut out = format!(" {} {styled}", muted("·"));
    if let Some(fetched) = record.get("fetchedAt").and_then(Value::as_f64) {
        if now - fetched >= PLAN_STALE_S {
            out.push_str(&format!(" {}", dimmed(&format!("({})", ago(now - fetched)))));
        }
    }
    out
}

fn login_expiry(collected: &Collected, num: &str) -> Option<f64> {
    collected.stored.get(num).and_then(|c| creds::login_expires_at_epoch(c))
}

/// Two slots holding the same credential: one backup was overwritten.
/// `order` is the order the accounts are listed in.
fn duplicate_warnings(roster: &Roster, collected: &Collected, order: &[i64]) -> Vec<String> {
    let mut seen: HashMap<String, String> = HashMap::new();
    let mut out = Vec::new();
    for n in order {
        let num = n.to_string();
        let Some(credentials) = collected.stored.get(&num).filter(|c| !c.is_empty()) else { continue };
        let Some(fp) = creds::credential_fingerprint(credentials) else { continue };
        if let Some(first) = seen.get(&fp) {
            out.push(format!(
                "Account-{first} and Account-{num} hold the same credential ({}) — one slot's backup was \
                 overwritten. Sign the missing account in again: cswap login N",
                roster.email(&num)
            ));
        } else {
            seen.insert(fp, num);
        }
    }
    out
}

/// Two accounts reporting identical usage and reset times are probably one.
fn lockstep_warnings(collected: &Collected, order: &[i64]) -> Vec<String> {
    let now = collected.taken_at;
    let signature = |num: &str| -> Option<(f64, f64, f64, f64)> {
        let entry = collected.entry(num);
        let Decision::Usage(u) = entry.decision(now) else { return None };
        let window = |key: &str| -> Option<(f64, f64)> {
            let w = u.get(key)?.as_object()?;
            Some((w.get("pct")?.as_f64()?, timefmt::parse_iso(w.get("resets_at")?.as_str()?)?))
        };
        let (p5, r5) = window("five_hour")?;
        let (p7, r7) = window("seven_day")?;
        Some((p5, r5, p7, r7))
    };
    let nums: Vec<String> = order.iter().map(|n| n.to_string()).collect();
    let mut out = Vec::new();
    for (i, a) in nums.iter().enumerate() {
        for b in &nums[i + 1..] {
            if let (Some(x), Some(y)) = (signature(a), signature(b)) {
                if x.0 == y.0 && x.2 == y.2 && (x.1 - y.1).abs() <= 5.0 && (x.3 - y.3).abs() <= 5.0 {
                    out.push(format!(
                        "Account-{a} and Account-{b} report identical usage and matching reset times — they \
                         may be the same account. If it persists, sign the missing account in again: cswap login N"
                    ));
                }
            }
        }
    }
    out
}

/// The live Claude instances, counted per `(label, folder)`.
fn instance_groups() -> Vec<((String, String), usize)> {
    let (sessions, _) = session::scan_live_sessions(&paths::default_claude_config_home());
    let home = paths::home_dir().display().to_string();
    let mut groups: Vec<((String, String), usize)> = Vec::new();
    for s in sessions {
        let label = match s.entrypoint.as_str() {
            "cli" | "" => "CLI",
            "claude-vscode" => "VS Code",
            "claude-desktop" => "Desktop",
            "sdk-cli" | "sdk-ts" | "sdk-py" => "SDK",
            "mcp" => "MCP",
            "local-agent" => "Agent",
            "remote" => "Remote",
            other => other,
        }
        .to_string();
        let folder = match s.cwd.strip_prefix(&home) {
            Some(rest) => format!("~{rest}"),
            None => s.cwd.clone(),
        };
        let key = (label, folder);
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, count)) => *count += 1,
            None => groups.push((key, 1)),
        }
    }
    groups
}

fn running_instances() -> Vec<String> {
    instance_groups()
        .into_iter()
        .map(|((label, folder), n)| {
            format!(
                "  {} {}   {}  {}",
                dimmed("●"),
                muted(&label),
                muted(&folder),
                dimmed(&format!("({n} session{})", if n == 1 { "" } else { "s" }))
            )
        })
        .collect()
}

fn account_line(app: &App, roster: &Roster, collected: &Collected, num: &str, emails: &[String], now: f64) -> String {
    let email = roster.email(num);
    let alias = roster.alias(num);
    let mut line = if alias.is_empty() { email.clone() } else { format!("{} ({email})", accent(&alias)) };
    if org_tag_shown(&app.settings.get_string("ui.orgTag"), &email, emails) {
        line.push_str(&format!(" {}", muted(&format!("[{}]", roster.display_tag(num)))));
    }
    if Some(num) == collected.active_num.as_deref() {
        line.push_str(&format!(" {}", bold_accent("(active)")));
    }
    if roster.disabled(num) {
        line.push_str(&format!(" {}", muted("(disabled)")));
    }
    line.push_str(&plan_marker(collected, roster, num, now));
    format!("  {num}: {line}")
}

fn collect_all(app: &App, roster: &Roster, scope: Scope) -> Collected {
    let inputs = collect::poll_inputs(app, roster);
    collect::collect(app, roster, &scope, ReserveMode::OnDemand, &inputs)
}

/// A pass over one account only (`status`).
fn collect_one(app: &App, roster: &Roster, num: &str, cached: bool, known: collect::KnownActive) -> Collected {
    let inputs = collect::poll_inputs(app, roster);
    let scope = scope_for(cached, Scope::All);
    collect::collect_accounts(app, roster, vec![num.to_string()], &scope, ReserveMode::OnDemand, &inputs, Some(known))
}

/// What `status` reports on.
enum StatusSubject {
    /// The slot whose login is live, and the read that decided it.
    Slot(Roster, String, collect::KnownActive),
    /// The config names a managed account, but the login in the live store
    /// carries the ids of none.
    LoginNotManaged,
    NotManaged,
}

fn status_subject(app: &App, identity: &crate::app::LiveIdentity, cached: bool) -> Result<StatusSubject> {
    let Some(roster) = roster_for(app, cached)? else { return Ok(StatusSubject::NotManaged) };
    let (slot, active) = app.active_slot(&roster, identity, true);
    Ok(match slot {
        Some(num) => StatusSubject::Slot(roster, num.clone(), (Some(num), active)),
        None if roster.find_slot(&identity.email, &identity.org_uuid).is_some() => StatusSubject::LoginNotManaged,
        None => StatusSubject::NotManaged,
    })
}

/// Each slot's availability, judged as the usage-aware switch strategies
/// judge it: over the gating windows of the reading a decision may use, with
/// the limits Claude Code itself reported folded in. A reading too old to
/// act on leaves only those reported limits to judge by.
fn availability_by_slot(
    app: &App,
    roster: &Roster,
    collected: &Collected,
    reported: &Object,
) -> HashMap<String, usage::Availability> {
    let now = collected.taken_at;
    let models = crate::settings::AutoSettings::from(&app.settings).models();
    let judge = |n: i64| {
        let num = n.to_string();
        let entry = collected.entry(&num);
        let decision = entry.decision(now);
        if decision.sentinel().is_some() {
            // No login to use (API key, expired, re-login needed): a limit
            // ending does not make such an account usable.
            return (num, usage::Availability::Unknown);
        }
        let mut windows = decision.usage().map(|u| usage::relevant_windows(u, &models)).unwrap_or_default();
        limitwatch::apply_hits(reported, &num, &entry, &mut windows, now);
        let availability = usage::account_availability(&windows, now);
        (num, availability)
    };
    roster.sequence().into_iter().map(judge).collect()
}

/// The order accounts are listed in: the roster's, or with `usable_first`
/// by when each can serve requests. The sort is stable, so accounts that tie
/// keep the roster's order.
fn listing_order(roster: &Roster, availability: &HashMap<String, usage::Availability>, usable_first: bool) -> Vec<i64> {
    let mut order = roster.sequence();
    if usable_first {
        let of = |n: &i64| availability.get(&n.to_string()).unwrap_or(&usage::Availability::Unknown);
        order.sort_by(|a, b| of(a).order(of(b)));
    }
    order
}

/// The usage block under one account in the view's layout: bars when one
/// applies, else the plain rows.
fn entry_block(layout: Option<&bars::Layout>, block: &bars::Block, num: &str, now: f64) -> Vec<String> {
    match layout {
        Some(layout) => layout.entry_lines(block, num, now),
        None => usage_entry_lines(&block.entry, num, block.login_expires_at, &block.hits, now),
    }
}

/// The text of `cswap list`, without printing it. Shared with `watch`.
pub fn render_list(app: &App, roster: &Roster, token_status: bool, scope: Scope) -> Vec<String> {
    render_list_ordered(app, roster, token_status, scope, false)
}

/// `render_list`. With `usable_first` the accounts come in the order of
/// `listing_order`, and one at a limit is headed by when it is usable again.
fn render_list_ordered(
    app: &App,
    roster: &Roster,
    token_status: bool,
    scope: Scope,
    usable_first: bool,
) -> Vec<String> {
    let collected = collect_all(app, roster, scope);
    let now = collected.taken_at;
    let emails = roster.all_emails();
    let reported = limitwatch::recorded_hits(&app.paths.root);
    let mut out = vec![bold("Accounts:")];
    let availability =
        if usable_first { availability_by_slot(app, roster, &collected, &reported) } else { HashMap::new() };
    let order = listing_order(roster, &availability, usable_first);
    let sequence: Vec<String> = order.iter().map(|n| n.to_string()).collect();
    let blocks: Vec<bars::Block> = sequence
        .iter()
        .map(|num| {
            let entry = collected.entry(num);
            let hits = limitwatch::standing_hits(&reported, num, &entry, now);
            bars::Block { entry, login_expires_at: login_expiry(&collected, num), hits }
        })
        .collect();
    let layout = bars::layout(app, 5, &blocks, now);
    for (i, (num, block)) in sequence.iter().zip(&blocks).enumerate() {
        if i > 0 {
            out.push(String::new());
        }
        let usable_in = availability.get(num).and_then(|a| a.resets_ts()).map(|ts| timefmt::format_countdown(ts - now));
        out.push(match &layout {
            Some(layout) => {
                let active = Some(num.as_str()) == collected.active_num.as_deref();
                let marks = bars::Marks { active, usable_in: usable_in.as_deref() };
                layout.account_header(app, roster, &collected, num, &emails, &marks)
            }
            None => {
                let mut line = account_line(app, roster, &collected, num, &emails, now);
                if let Some(countdown) = &usable_in {
                    line.push_str(&format!(" {}", muted(&format!("· usable in {countdown}"))));
                }
                line
            }
        });
        for line in
            entry_block(layout.as_ref().map(|l| l.for_account(roster.policy(num).threshold)).as_ref(), block, num, now)
        {
            out.push(format!("     {line}"));
        }
        if token_status {
            for line in token_status_lines(app, roster, num, &collected, now) {
                out.push(format!("     {line}"));
            }
        }
    }
    let warnings: Vec<String> = duplicate_warnings(roster, &collected, &order)
        .into_iter()
        .chain(lockstep_warnings(&collected, &order))
        .collect();
    if !warnings.is_empty() {
        out.push(String::new());
        out.extend(warnings.iter().map(|w| yellow(w)));
    }
    let instances = match &layout {
        Some(layout) => layout.instance_lines(&instance_groups()),
        None => running_instances(),
    };
    if !instances.is_empty() {
        out.push(String::new());
        out.push(bold("Running instances:"));
        out.extend(instances);
    }
    out
}

/// The roster for a read: with `cached`, exactly as stored (no backfill
/// write).
fn roster_for(app: &App, cached: bool) -> Result<Option<Roster>> {
    if cached {
        app.roster()
    } else {
        app.roster_migrated()
    }
}

fn scope_for(cached: bool, live: Scope) -> Scope {
    if cached {
        Scope::None
    } else {
        live
    }
}

/// `cswap list [--token-status] [--cached]`. With `cached` nothing is
/// fetched, refreshed or written: stored readings only.
pub fn list_accounts(app: &App, token_status: bool, cached: bool) -> Result<()> {
    list_accounts_ordered(app, token_status, cached, false)
}

/// `cswap list [--token-status] [--cached] [--usable-first]`.
pub fn list_accounts_ordered(app: &App, token_status: bool, cached: bool, usable_first: bool) -> Result<()> {
    let Some(roster) = roster_for(app, cached)? else {
        crate::out!("{}", dimmed("No accounts are managed yet."));
        return if cached { Ok(()) } else { first_run_setup(app) };
    };
    for line in render_list_ordered(app, &roster, token_status, scope_for(cached, Scope::All), usable_first) {
        crate::out!("{line}");
    }
    Ok(())
}

fn first_run_setup(app: &App) -> Result<()> {
    let Some(identity) = app.live_identity() else {
        crate::out!("{}", dimmed("No active Claude account found. Please log in first."));
        return Ok(());
    };
    if !style::stdin_is_tty() {
        return Ok(());
    }
    let answer = style::prompt(&format!(
        "No managed accounts found. Add current account ({}) to managed list? [Y/n] ",
        identity.email
    ))
    .unwrap_or_default();
    if answer.eq_ignore_ascii_case("n") {
        crate::out!("{}", dimmed("Setup cancelled. You can run 'cswap add' later."));
        return Ok(());
    }
    accounts::add_account(app, None, false, None)
}

// -- JSON -------------------------------------------------------------------------

fn window_json(window: &Object, fetched_at: Option<f64>, with_pace: bool, now: f64) -> Object {
    let mut out = Object::new();
    out.insert("pct".into(), window.get("pct").cloned().unwrap_or(Value::Null));
    if let Some(text) = window.get("resets_at").and_then(Value::as_str) {
        out.insert("resetsAt".into(), json!(text));
        if let Some((countdown, clock, _)) = reset_strings(window, now) {
            out.insert("countdown".into(), json!(countdown));
            out.insert("clock".into(), json!(clock));
        }
    }
    if with_pace {
        if let Some(pace) = compute_pace(&Value::Object(window.clone()), fetched_at) {
            out.insert("expectedPct".into(), json!((pace.expected_pct * 10.0).round() / 10.0));
            out.insert("aheadOfPace".into(), json!(pace.ahead));
            if let Some(at) = fetched_at.and_then(|f| pace.projected_exhaustion(f)) {
                out.insert("projectedExhaustionAt".into(), json!(timefmt::iso_z(at)));
            }
            if let Some(lasts) = pace.will_last_to_reset() {
                out.insert("willLastToReset".into(), json!(lasts));
            }
        }
    }
    out
}

/// Project a stored reading to the camelCase `--json` shape.
pub fn usage_json(usage: &Value, fetched_at: Option<f64>, now: f64) -> Value {
    let Some(map) = usage.as_object() else { return Value::Null };
    let mut out = Object::new();
    if let Some(w) = map.get("five_hour").and_then(Value::as_object) {
        out.insert("fiveHour".into(), Value::Object(window_json(w, fetched_at, false, now)));
    }
    if let Some(w) = map.get("seven_day").and_then(Value::as_object) {
        out.insert("sevenDay".into(), Value::Object(window_json(w, fetched_at, true, now)));
    }
    if let Some(spend) = map.get("spend").and_then(Value::as_object) {
        let mut s = Object::new();
        for key in ["used", "limit", "pct", "currency"] {
            s.insert(key.into(), spend.get(key).cloned().unwrap_or(Value::Null));
        }
        let resets = window_json(spend, None, false, now);
        for key in ["resetsAt", "countdown", "clock"] {
            if let Some(v) = resets.get(key) {
                s.insert(key.into(), v.clone());
            }
        }
        out.insert("spend".into(), Value::Object(s));
    }
    let scoped: Vec<Value> = map
        .get("scoped")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .map(|row| {
            let mut item = window_json(row, fetched_at, true, now);
            item.insert("name".into(), row.get("name").cloned().unwrap_or(Value::Null));
            if let Some(after) = row.get("probe_after").and_then(Value::as_str) {
                item.insert("probeAfter".into(), json!(after));
            }
            Value::Object(item)
        })
        .collect();
    if !scoped.is_empty() {
        out.insert("scoped".into(), Value::Array(scoped));
    }
    if map.get("source").and_then(Value::as_str) == Some("headers") {
        out.insert("source".into(), json!("headers"));
    }
    if let Some(rejected) = map.get("rejected").and_then(Value::as_object) {
        out.insert(
            "rejected".into(),
            json!({
                "retryAfterS": rejected.get("retry_after_s").cloned().unwrap_or(Value::Null),
                "resetsAt": rejected.get("resets_at").cloned().unwrap_or(Value::Null),
            }),
        );
    }
    Value::Object(out)
}

fn usage_status(decision: &Decision) -> &'static str {
    match decision {
        Decision::Usage(_) => "ok",
        Decision::Unknown => "unavailable",
        Decision::Sentinel(s) => match s.as_str() {
            "token expired" => "token_expired",
            "api key" => "api_key",
            "keychain unavailable" => "keychain_unavailable",
            "re-login needed" => "relogin_required",
            "foreign credential" => "foreign_credential",
            _ => "no_credentials",
        },
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

/// The usage fields every account row and the status payload share.
fn usage_fields(row: &mut Object, entry: &UsageEntry, now: f64) {
    let decision = entry.decision(now);
    row.insert("usageStatus".into(), json!(usage_status(&decision)));
    match &decision {
        Decision::Usage(usage) => {
            row.insert("usage".into(), usage_json(usage, entry.fetched_at, now));
        }
        _ => {
            row.insert("usage".into(), Value::Null);
        }
    }
}

fn freshness_fields(row: &mut Object, entry: &UsageEntry, now: f64) {
    let decision = entry.decision(now);
    if let (Decision::Usage(_), Some(fetched)) = (&decision, entry.fetched_at) {
        row.insert("usageFetchedAt".into(), json!(timefmt::iso_z(fetched)));
        row.insert("usageAgeSeconds".into(), json!(round1(now - fetched)));
        return;
    }
    if let (Some(last), Some(fetched)) = (&entry.last_good, entry.fetched_at) {
        row.insert("lastGoodUsage".into(), usage_json(last, entry.fetched_at, now));
        row.insert("lastGoodFetchedAt".into(), json!(timefmt::iso_z(fetched)));
        row.insert("lastGoodAgeSeconds".into(), json!(round1(now - fetched)));
    }
    if decision == Decision::Unknown {
        if let Some(kind) = &entry.last_error {
            row.insert("usageError".into(), json!(kind));
            if let Some(until) = entry.backoff_until.filter(|t| *t > now) {
                row.insert("usageRetryAt".into(), json!(timefmt::iso_z(until)));
            }
        }
    }
}

fn plan_json(collected: &Collected, roster: &Roster, num: &str) -> Option<Value> {
    let record = PlanStore::record(&collected.plans, &roster.email(num), &roster.org_uuid(num))?;
    let plan = record.get("plan")?.as_object()?;
    let mut out = Object::new();
    out.insert("label".into(), json!(plans::label(plan)));
    out.insert("tier".into(), plan.get("tier").cloned().unwrap_or(Value::Null));
    for key in ["organizationType", "billingType", "subscriptionStatus"] {
        if let Some(v) = plan.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    if let Some(name) = plan.get("planDisplayName").and_then(Value::as_str).filter(|n| !n.is_empty()) {
        out.insert("planDisplayName".into(), json!(name));
    }
    out.insert("expired".into(), json!(plans::expired(plan)));
    out.insert(
        "fetchedAt".into(),
        record.get("fetchedAt").and_then(Value::as_f64).map_or(Value::Null, |t| json!(timefmt::iso_z(t))),
    );
    Some(Value::Object(out))
}

/// The `cswap list --json` document. With `usable_first` the accounts come
/// in the order of `listing_order`.
pub fn list_payload(app: &App, cached: bool, usable_first: bool) -> Result<Value> {
    snapshot(app, cached, usable_first, false)
}

/// Private snapshots include the UUID to bind a confirmation to the account
/// displayed. Keep it out of the public JSON schema.
pub(crate) fn snapshot(app: &App, cached: bool, usable_first: bool, dashboard: bool) -> Result<Value> {
    let Some(roster) = roster_for(app, cached)? else {
        return Ok(json!({"schemaVersion": 1, "activeAccountNumber": null, "accounts": []}));
    };
    // `cached` is the store-only poll: on a long-lived dashboard it reuses
    // the last collect while the store stamp has not moved (see
    // `App::collect_for_snapshot`); one-shot commands always read.
    let collected = app.collect_for_snapshot(&roster, cached);
    let now = collected.taken_at;
    let reported = limitwatch::recorded_hits(&app.paths.root);
    let availability = availability_by_slot(app, &roster, &collected, &reported);
    let order = listing_order(&roster, &availability, usable_first);
    let mut rows = Vec::new();
    for &n in &order {
        let num = n.to_string();
        let entry = collected.entry(&num);
        let org = roster.org_uuid(&num);
        let mut row = Object::new();
        row.insert("number".into(), json!(n));
        if dashboard {
            row.insert("uuid".into(), json!(roster.uuid(&num)));
            // Retain only the engine's usage input for interactive threshold changes.
            // This private field never goes into list/status JSON.
            if let Some(last) = &entry.last_good {
                row.insert("rotationUsage".into(), last.clone());
            }
        }
        let email = roster.email(&num);
        row.insert("email".into(), json!(if email.is_empty() { "unknown".to_string() } else { email }));
        row.insert("organizationName".into(), json!(roster.org_name(&num)));
        row.insert("organizationUuid".into(), json!(org));
        row.insert("isOrganization".into(), json!(!org.is_empty()));
        row.insert("active".into(), json!(Some(num.as_str()) == collected.active_num.as_deref()));
        usage_fields(&mut row, &entry, now);
        let alias = roster.alias(&num);
        if !alias.is_empty() {
            row.insert("alias".into(), json!(alias));
        }
        if roster.disabled(&num) {
            row.insert("disabled".into(), json!(true));
        }
        if let Some(threshold) = roster.policy(&num).threshold {
            row.insert("threshold".into(), json!(threshold));
        }
        if let Some(expires) = login_expiry(&collected, &num) {
            row.insert("loginExpiresAt".into(), json!(timefmt::iso_z(expires)));
        }
        if let Some(plan) = plan_json(&collected, &roster, &num) {
            row.insert("plan".into(), plan);
        }
        // Whether or not the list is ordered by it.
        if let Some(at) = availability.get(&num).and_then(|a| a.resets_at()) {
            row.insert("usableAt".into(), json!(at));
        }
        freshness_fields(&mut row, &entry, now);
        let hits = limitwatch::standing_hits(&reported, &num, &entry, now);
        if !hits.is_empty() {
            let list: Vec<Value> = hits
                .iter()
                .map(|(limit_type, resets_at)| json!({"limitType": limit_type, "resetsAt": timefmt::iso_z(*resets_at)}))
                .collect();
            row.insert("limitHits".into(), Value::Array(list));
        }
        rows.push(Value::Object(row));
    }
    let mut doc = Object::new();
    doc.insert("schemaVersion".into(), json!(1));
    doc.insert(
        "activeAccountNumber".into(),
        collected.active_num.as_ref().and_then(|n| n.parse::<i64>().ok()).map_or(Value::Null, |n| json!(n)),
    );
    doc.insert("accounts".into(), Value::Array(rows));
    if dashboard {
        return Ok(Value::Object(doc));
    }
    let duplicates = duplicate_warnings(&roster, &collected, &order);
    if !duplicates.is_empty() {
        doc.insert("duplicateAccountWarnings".into(), json!(duplicates));
    }
    let lockstep = lockstep_warnings(&collected, &order);
    if !lockstep.is_empty() {
        doc.insert("lockstepUsageWarnings".into(), json!(lockstep));
    }
    let mut unclaimed: Vec<String> = app.store.list_unclaimed().keys().cloned().collect();
    if !unclaimed.is_empty() {
        unclaimed.sort();
        doc.insert("unclaimedCredentials".into(), json!(unclaimed));
    }
    Ok(Value::Object(doc))
}

/// `cswap status [--cached]`.
pub fn status(app: &App, cached: bool) -> Result<()> {
    let Some(identity) = app.live_identity() else {
        crate::out!("{} {}", bold("Status:"), dimmed("No active Claude account"));
        return Ok(());
    };
    let (roster, num, known) = match status_subject(app, &identity, cached)? {
        StatusSubject::Slot(roster, num, known) => (roster, num, known),
        StatusSubject::LoginNotManaged => {
            crate::out!(
                "{} {} {}",
                bold("Status:"),
                dimmed("the live login is not a managed account"),
                muted(&format!("(.claude.json names {})", identity.email))
            );
            return Ok(());
        }
        StatusSubject::NotManaged => {
            crate::out!("{} {} {}", bold("Status:"), identity.email, dimmed("(not managed)"));
            return Ok(());
        }
    };
    let collected = collect_one(app, &roster, &num, cached, known);
    let now = collected.taken_at;
    // The slot's own record, which a relabelled config does not name.
    let email = roster.email(&num);
    let tag = if org_tag_shown(&app.settings.get_string("ui.orgTag"), &email, &roster.all_emails()) {
        format!(" {}", muted(&format!("[{}]", roster.display_tag(&num))))
    } else {
        String::new()
    };
    crate::out!("{} {} ({email}{tag})", bold("Status:"), accent(&format!("Account-{num}")));
    crate::out!("  {}", dimmed(&format!("Total managed accounts: {}", roster.numbers().len())));
    let entry = collected.entry(&num);
    let hits = limitwatch::standing_hits(&limitwatch::recorded_hits(&app.paths.root), &num, &entry, now);
    let block = bars::Block { entry, login_expires_at: login_expiry(&collected, &num), hits };
    let layout = bars::layout(app, 2, std::slice::from_ref(&block), now);
    for line in entry_block(layout.map(|l| l.for_account(roster.policy(&num).threshold)).as_ref(), &block, &num, now) {
        crate::out!("  {line}");
    }
    Ok(())
}

/// The `cswap status --json` document.
pub fn status_payload(app: &App, cached: bool) -> Result<Value> {
    let Some(identity) = app.live_identity() else {
        return Ok(json!({"schemaVersion": 1, "active": null}));
    };
    let StatusSubject::Slot(roster, num, known) = status_subject(app, &identity, cached)? else {
        return Ok(json!({"schemaVersion": 1, "active": {"email": identity.email, "managed": false}}));
    };
    let collected = collect_one(app, &roster, &num, cached, known);
    let now = collected.taken_at;
    let entry = collected.entry(&num);
    let org = roster.org_uuid(&num);
    let mut active = Object::new();
    active.insert("number".into(), json!(num.parse::<i64>().unwrap_or(0)));
    active.insert("email".into(), json!(roster.email(&num)));
    active.insert("organizationName".into(), json!(roster.org_name(&num)));
    active.insert("organizationUuid".into(), json!(org));
    active.insert("isOrganization".into(), json!(!org.is_empty()));
    active.insert("managed".into(), json!(true));
    usage_fields(&mut active, &entry, now);
    let alias = roster.alias(&num);
    if !alias.is_empty() {
        active.insert("alias".into(), json!(alias));
    }
    freshness_fields(&mut active, &entry, now);
    Ok(json!({"schemaVersion": 1, "active": active, "totalManagedAccounts": roster.numbers().len()}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_and_ages() {
        assert_eq!(money(12.34), "$12.34");
        assert_eq!(money(1234567.5), "$1,234,567.50");
        assert_eq!(money(0.0), "$0.00");
        assert_eq!(ago(10.0), "just now");
        assert_eq!(ago(370.0), "6m ago");
        assert_eq!(ago(7300.0), "2h ago");
        assert_eq!(ago(3.0 * 86400.0), "3d ago");
    }

    #[test]
    fn percent_cells() {
        assert_eq!(pct_cell(Some(45.0)), " 45%");
        assert_eq!(pct_cell(Some(100.0)), "100%");
        assert_eq!(pct_cell(Some(7.4)), "  7%");
        assert_eq!(pct_cell(None), "   ?");
    }

    #[test]
    fn rows_align_on_the_longest_label() {
        let now = 1_000_000.0;
        let usage = json!({
            "five_hour": {"pct": 45.0},
            "seven_day": {"pct": 62.0},
            "scoped": [{"name": "Fable", "pct": 100.0}]
        });
        let rows = usage_rows(&usage, Some(now), now);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2], ("Fable".to_string(), "100%  (!)".to_string()));
        let rendered = render_rows(&rows);
        // NO_COLOR-style plain text in tests: no terminal attached.
        assert!(rendered[0].ends_with("5h:     45%"));
        assert!(rendered[2].starts_with("└"));
        assert!(rendered[2].ends_with("Fable: 100%  (!)"));
    }

    #[test]
    fn a_passed_reset_hides_the_stale_percentage() {
        let now = 1_000_000.0;
        let w = json!({"pct": 80.0, "resets_at": timefmt::iso_z(now - 60.0)});
        let body = window_body(w.as_object().unwrap(), "", now);
        assert!(body.starts_with("   ?   reset "));
    }

    #[test]
    fn usage_json_is_camel_cased() {
        let now = 1_000_000.0;
        let usage = json!({
            "five_hour": {"pct": 25.0, "resets_at": timefmt::iso_z(now + 3600.0)},
            "spend": {"used": 1.5, "limit": 50.0, "pct": 3.0, "currency": "USD"},
            "scoped": [{"name": "Fable", "pct": 10.0}]
        });
        let out = usage_json(&usage, Some(now), now);
        assert_eq!(out["fiveHour"]["pct"].as_f64(), Some(25.0));
        assert_eq!(out["fiveHour"]["countdown"], "1h 0m");
        assert_eq!(out["spend"]["currency"], "USD");
        assert_eq!(out["scoped"][0]["name"], "Fable");
        assert!(out.get("five_hour").is_none());
    }

    #[test]
    fn status_strings() {
        assert_eq!(usage_status(&Decision::Usage(json!({}))), "ok");
        assert_eq!(usage_status(&Decision::Unknown), "unavailable");
        assert_eq!(usage_status(&Decision::Sentinel("re-login needed".into())), "relogin_required");
        assert_eq!(usage_status(&Decision::Sentinel("no credentials".into())), "no_credentials");
    }

    #[test]
    fn usable_first_reorders_the_listing_and_the_pairs_its_warnings_name() {
        let now = 1_000_000.0;
        let mut roster = Roster::empty();
        roster.set_sequence(vec![1, 2, 3]);
        for (num, email) in [("1", "a@x.com"), ("2", "b@x.com"), ("3", "c@x.com")] {
            roster.accounts_mut().insert(num.into(), json!({"email": email}));
        }
        let availability: HashMap<String, usage::Availability> = [
            ("1", usage::Availability::Blocked { until: Some((now + 60.0, timefmt::iso_z(now + 60.0))) }),
            ("2", usage::Availability::Usable),
        ]
        .into_iter()
        .map(|(num, availability)| (num.to_string(), availability))
        .collect();
        assert_eq!(listing_order(&roster, &availability, false), [1, 2, 3]);
        // An account nothing is known about goes last.
        assert_eq!(listing_order(&roster, &availability, true), [2, 1, 3]);

        // Slots 1 and 2 hold one credential and report the same usage.
        let credential = r#"{"claudeAiOauth":{"accessToken":"at","refreshToken":"rt"}}"#;
        let usage = json!({
            "five_hour": {"pct": 20.0, "resets_at": timefmt::iso_z(now + 3600.0)},
            "seven_day": {"pct": 10.0, "resets_at": timefmt::iso_z(now + 86400.0)},
        });
        let entry = UsageEntry { last_good: Some(usage), fetched_at: Some(now), ..UsageEntry::default() };
        let both = |value: &str| HashMap::from([("1".to_string(), value.to_string()), ("2".to_string(), value.into())]);
        let collected = Collected {
            entries: HashMap::from([("1".to_string(), entry.clone()), ("2".to_string(), entry)]),
            active_num: None,
            stored: both(credential),
            plans: Object::new(),
            taken_at: now,
        };
        let duplicates = |order: &[i64]| duplicate_warnings(&roster, &collected, order);
        assert!(duplicates(&[1, 2, 3])[0].starts_with("Account-1 and Account-2 hold the same credential (b@x.com)"));
        assert!(duplicates(&[2, 1, 3])[0].starts_with("Account-2 and Account-1 hold the same credential (a@x.com)"));
        assert!(lockstep_warnings(&collected, &[1, 2, 3])[0].starts_with("Account-1 and Account-2 report identical"));
        assert!(lockstep_warnings(&collected, &[2, 1, 3])[0].starts_with("Account-2 and Account-1 report identical"));
    }

    #[test]
    fn login_row_only_when_due() {
        let now = 1_000_000.0;
        assert!(login_row(Some(now + 30.0 * 86400.0), false, now).is_none());
        assert!(login_row(Some(now + 86400.0), true, now).is_none());
        assert!(login_row(Some(now + 86400.0), false, now).unwrap().1.contains("expires"));
        assert!(login_row(Some(now - 10.0), false, now).unwrap().1.contains("re-login needed"));
    }
}
