//! The normalized usage reading and the arithmetic every decision shares.
//!
//! A reading looks like:
//!
//! ```json
//! { "five_hour": {"pct": 25.0, "resets_at": "..."},
//!   "seven_day": {"pct": 16.0, "resets_at": "..."},
//!   "scoped":    [{"name": "Fable", "pct": 40.0, "resets_at": "..."}],
//!   "spend":     {"used": 1.5, "limit": 50.0, "pct": 3.0, "currency": "USD"} }
//! ```
//!
//! The shape is shared with the Python tool through `cache/usage.json`.

use serde_json::{json, Value};

use crate::jsonio::Object;
use crate::oauth::FetchError;
use crate::timefmt;

fn bad_response() -> FetchError {
    FetchError::kind("bad-response")
}

fn add_reset_fields(out: &mut Object, resets_at: Option<&Value>, now: f64) {
    let Some(text) = resets_at.and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return;
    };
    out.insert("resets_at".into(), json!(text));
    if let Some(ts) = timefmt::parse_iso(text) {
        out.insert("countdown".into(), json!(timefmt::format_countdown(ts - now)));
        out.insert("clock".into(), json!(timefmt::clock_string(ts, now)));
    }
}

/// A 5h/7d window. `Ok(None)`: not reported. A malformed utilization fails
/// the whole reading; `utilization: null` is "unknown" (rendered `?`, never 0).
fn normalize_window(raw: Option<&Value>, now: f64) -> Result<Option<Value>, FetchError> {
    let map = match raw {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Object(map)) if map.is_empty() => return Ok(None),
        Some(Value::Object(map)) => map,
        Some(_) => return Err(bad_response()),
    };
    let pct = match map.get("utilization") {
        None => return Err(bad_response()),
        Some(Value::Null) => Value::Null,
        Some(Value::Number(n)) => match n.as_f64() {
            Some(f) if f.is_finite() && f >= 0.0 => json!(f),
            _ => return Err(bad_response()),
        },
        Some(_) => return Err(bad_response()),
    };
    let mut out = Object::new();
    out.insert("pct".into(), pct);
    add_reset_fields(&mut out, map.get("resets_at"), now);
    Ok(Some(Value::Object(out)))
}

/// Normalize the raw usage endpoint document. `Ok(None)` when it reported
/// nothing at all, which is still a successful read.
pub fn build_usage_result(raw: &Value, now: f64) -> Result<Option<Value>, FetchError> {
    let Some(doc) = raw.as_object() else {
        return Err(bad_response());
    };
    let mut out = Object::new();
    if let Some(w) = normalize_window(doc.get("five_hour"), now)? {
        out.insert("five_hour".into(), w);
    }
    if let Some(w) = normalize_window(doc.get("seven_day"), now)? {
        out.insert("seven_day".into(), w);
    }
    if let Some(extra) = doc.get("extra_usage").and_then(Value::as_object) {
        let enabled = extra.get("is_enabled").and_then(Value::as_bool).unwrap_or(false);
        let used = extra.get("used_credits").and_then(Value::as_f64);
        let limit = extra.get("monthly_limit").and_then(Value::as_f64);
        let pct = match extra.get("utilization") {
            None | Some(Value::Null) => used
                .zip(limit)
                .filter(|(_, limit)| *limit > 0.0)
                .map(|(used, limit)| used / limit * 100.0)
                .filter(|pct| pct.is_finite()),
            Some(value) => value.as_f64(),
        };
        if let (true, Some(used), Some(limit), Some(pct)) = (enabled, used, limit, pct) {
            let mut spend = Object::new();
            // The API reports cents.
            spend.insert("used".into(), json!(used / 100.0));
            spend.insert("limit".into(), json!(limit / 100.0));
            spend.insert("pct".into(), json!(pct));
            spend.insert("currency".into(), json!(extra.get("currency").and_then(Value::as_str).unwrap_or("USD")));
            add_reset_fields(&mut spend, extra.get("resets_at"), now);
            out.insert("spend".into(), Value::Object(spend));
        }
    }
    if let Some(limits) = doc.get("limits").and_then(Value::as_array) {
        let mut scoped = Vec::new();
        for item in limits {
            let name = item.pointer("/scope/model/display_name").and_then(Value::as_str).unwrap_or("");
            let pct = item.get("percent").and_then(Value::as_f64);
            let (false, Some(pct)) = (name.is_empty(), pct) else { continue };
            let mut row = Object::new();
            row.insert("name".into(), json!(name));
            row.insert("pct".into(), json!(pct));
            add_reset_fields(&mut row, item.get("resets_at"), now);
            scoped.push(Value::Object(row));
        }
        if !scoped.is_empty() {
            out.insert("scoped".into(), Value::Array(scoped));
        }
    }
    Ok((!out.is_empty()).then_some(Value::Object(out)))
}

/// One limit window that counts toward a decision.
#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    pub label: String,
    pub pct: f64,
    pub resets_at: Option<String>,
}

/// Split a `--model` / `autoswitch.model` value: comma-separated display
/// names, deduplicated case-insensitively (first spelling wins).
pub fn parse_model_names(value: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in value.split(',') {
        let name = part.trim();
        if !name.is_empty() && !out.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            out.push(name.to_string());
        }
    }
    out
}

fn window_of(usage: &Object, key: &str, label: &str) -> Option<Window> {
    let w = usage.get(key)?.as_object()?;
    let pct = w.get("pct")?.as_f64()?;
    Some(Window {
        label: label.to_string(),
        pct,
        resets_at: w.get("resets_at").and_then(Value::as_str).map(str::to_string),
    })
}

/// The windows that gate an account: 5h, 7d, and the per-model weekly
/// windows named in `models` (or all of them for `all`). Spend never gates.
///
/// A header-probe reading (`source == "headers"`, written by the Python
/// tool) is used only when complete; a `rejected` marker counts as a window
/// at 100%.
pub fn relevant_windows(usage: &Value, models: &[String]) -> Vec<Window> {
    let Some(map) = usage.as_object() else {
        return Vec::new();
    };
    let wants_all = models.iter().any(|m| m.eq_ignore_ascii_case("all"));
    let scoped: Vec<&Object> = map
        .get("scoped")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default();
    let has_scoped = |model: &str| {
        scoped.iter().any(|row| row.get("name").and_then(Value::as_str).is_some_and(|n| n.eq_ignore_ascii_case(model)))
    };
    let incomplete = map.get("source").and_then(Value::as_str) == Some("headers")
        && (!map.get("seven_day").is_some_and(Value::is_object) || wants_all || models.iter().any(|m| !has_scoped(m)));
    let mut out = Vec::new();
    if !incomplete {
        out.extend(window_of(map, "five_hour", "5h"));
        out.extend(window_of(map, "seven_day", "7d"));
        if !models.is_empty() {
            for row in &scoped {
                let (Some(name), Some(pct)) =
                    (row.get("name").and_then(Value::as_str), row.get("pct").and_then(Value::as_f64))
                else {
                    continue;
                };
                if wants_all || models.iter().any(|m| m.eq_ignore_ascii_case(name)) {
                    out.push(Window {
                        label: name.to_string(),
                        pct,
                        resets_at: row.get("resets_at").and_then(Value::as_str).map(str::to_string),
                    });
                }
            }
        }
    }
    if let Some(rejected) = map.get("rejected").and_then(Value::as_object) {
        out.push(Window {
            label: "rejected".into(),
            pct: 100.0,
            resets_at: rejected.get("resets_at").and_then(Value::as_str).map(str::to_string),
        });
    }
    out
}

/// Raw headroom: `100 - max(pct)` over the relevant windows. `None` when
/// the reading has no usable window. `<= 0` means exhausted.
pub fn headroom_of(windows: &[Window]) -> Option<f64> {
    windows.iter().map(|w| w.pct).fold(None, |acc: Option<f64>, p| Some(acc.map_or(p, |a| a.max(p)))).map(|m| 100.0 - m)
}

pub fn account_headroom(usage: &Value, models: &[String]) -> Option<f64> {
    headroom_of(&relevant_windows(usage, models))
}

/// The switch-away lines that apply to one account.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Lines {
    /// The account's 5h line (every line when there is no weekly line).
    pub threshold: f64,
    /// The line for 7d and per-model windows, when set.
    pub weekly: Option<f64>,
    /// The global threshold, the scale that makes headroom under different
    /// lines comparable.
    pub scale: f64,
}

impl Lines {
    pub fn line_for(&self, label: &str) -> f64 {
        match self.weekly {
            Some(weekly) if label != "5h" => weekly,
            _ => self.threshold,
        }
    }
}

/// Headroom measured against a line, rescaled so that "at the line" is the
/// same number (`100 - scale`) whatever the line is.
pub fn line_headroom(pct: f64, line: f64, scale: f64) -> f64 {
    if line == scale {
        100.0 - pct
    } else if pct <= line {
        (100.0 - scale) + scale * (line - pct) / line
    } else {
        (100.0 - scale) * (100.0 - pct) / (100.0 - line)
    }
}

/// The window that binds an account: the one with the least policy headroom,
/// over-line windows first.
#[derive(Debug, Clone, PartialEq)]
pub struct Binding {
    pub label: String,
    pub pct: f64,
    pub line: f64,
    pub over: bool,
    pub line_headroom: f64,
    pub resets_at: Option<String>,
}

pub fn binding_window(windows: &[Window], lines: &Lines) -> Option<Binding> {
    let mut best: Option<Binding> = None;
    for w in windows {
        let line = lines.line_for(&w.label);
        let cand = Binding {
            label: w.label.clone(),
            pct: w.pct,
            line,
            over: w.pct >= line,
            line_headroom: line_headroom(w.pct, line, lines.scale),
            resets_at: w.resets_at.clone(),
        };
        let better = match &best {
            None => true,
            // Key (not over, line_headroom), strict less: ties keep the first.
            Some(b) => (!cand.over, cand.line_headroom) < (!b.over, b.line_headroom),
        };
        if better {
            best = Some(cand);
        }
    }
    best
}

/// The least distance to a line over all windows, each in its own points.
pub fn room(windows: &[Window], lines: &Lines) -> Option<f64> {
    windows
        .iter()
        .map(|w| lines.line_for(&w.label) - w.pct)
        .fold(None, |acc: Option<f64>, r| Some(acc.map_or(r, |a| a.min(r))))
}

/// `resets_at` of a window as a future epoch, else `None`.
pub fn future_reset(resets_at: Option<&str>, now: f64) -> Option<f64> {
    resets_at.and_then(timefmt::parse_iso).filter(|ts| *ts > now)
}

/// The earliest reset among the relevant windows, past ones included.
pub fn earliest_reset(usage: &Value, models: &[String]) -> Option<f64> {
    relevant_windows(usage, models)
        .iter()
        .filter_map(|w| w.resets_at.as_deref().and_then(timefmt::parse_iso))
        .fold(None, |acc: Option<f64>, t| Some(acc.map_or(t, |a| a.min(t))))
}

// -- availability -------------------------------------------------------------

/// Whether an account can serve requests, and from when.
#[derive(Debug, Clone, PartialEq)]
pub enum Availability {
    Usable,
    /// A window is at its limit. `until` is when the account can serve
    /// requests again, in epoch seconds and as the window stores it; `None`
    /// when that moment cannot be told.
    Blocked {
        until: Option<(f64, String)>,
    },
    /// No window to judge by. Never read as usable.
    Unknown,
}

impl Availability {
    pub fn resets_ts(&self) -> Option<f64> {
        match self {
            Availability::Blocked { until: Some((ts, _)) } => Some(*ts),
            _ => None,
        }
    }

    pub fn resets_at(&self) -> Option<&str> {
        match self {
            Availability::Blocked { until: Some((_, text)) } => Some(text),
            _ => None,
        }
    }

    /// The order of `list --usable-first`: usable now, then at a limit
    /// (soonest free first), then at a limit with no known end, then unknown.
    pub fn order(&self, other: &Availability) -> std::cmp::Ordering {
        let key = |a: &Availability| {
            let rank = match a {
                Availability::Usable => 0,
                Availability::Blocked { .. } => 1,
                Availability::Unknown => 2,
            };
            (rank, a.resets_ts().is_none(), a.resets_ts().unwrap_or(0.0))
        };
        let (a, b) = (key(self), key(other));
        (a.0, a.1).cmp(&(b.0, b.1)).then(a.2.total_cmp(&b.2))
    }
}

/// When the account behind these gating windows (`relevant_windows`, so it
/// agrees with `headroom_of` on what counts) can serve requests again.
///
/// A window at 100% blocks until its reset, and an account with several of
/// them is usable only once the last one resets. A full window with no
/// readable reset keeps the account blocked with no known end.
pub fn account_availability(windows: &[Window], now: f64) -> Availability {
    let mut judged = false;
    let mut blocked = false;
    let mut end_known = true;
    let mut latest: Option<(f64, &str)> = None;
    for w in windows {
        let reset = w.resets_at.as_deref().and_then(|text| Some((timefmt::parse_iso(text)?, text)));
        // A refused probe that has ended says when to ask again, nothing
        // about the limits.
        if w.label == "rejected" && reset.is_some_and(|(ts, _)| ts <= now) {
            continue;
        }
        judged = true;
        if w.pct < 100.0 {
            continue;
        }
        match reset {
            None => (blocked, end_known) = (true, false),
            Some((ts, text)) if ts > now => {
                blocked = true;
                if latest.is_none_or(|(last, _)| ts > last) {
                    latest = Some((ts, text));
                }
            }
            // The reset has come since the reading: its figure describes the
            // window that ended, and blocks nothing.
            Some(_) => {}
        }
    }
    if !judged {
        // An incomplete header-probe reading proves nothing about the limits.
        Availability::Unknown
    } else if !blocked {
        Availability::Usable
    } else {
        Availability::Blocked { until: latest.filter(|_| end_known).map(|(ts, text)| (ts, text.to_string())) }
    }
}

// -- pace ---------------------------------------------------------------------

const WEEKLY_PERIOD_S: f64 = 604_800.0;
const SUPPRESS_AFTER_RESET_S: f64 = 86_400.0;
const AHEAD_THRESHOLD_PCT: f64 = 15.0;

/// Whether a weekly window has used more than the elapsed fraction of its
/// cycle. A display metric only: it never influences switching.
#[derive(Debug, Clone, PartialEq)]
pub struct Pace {
    pub expected_pct: f64,
    pub actual_pct: f64,
    pub elapsed_s: f64,
    pub ahead: bool,
}

impl Pace {
    /// When the window runs out at the current rate.
    pub fn projected_exhaustion(&self, fetched_at: f64) -> Option<f64> {
        if self.elapsed_s <= 0.0 || self.actual_pct <= 0.0 {
            return None;
        }
        if self.actual_pct >= 100.0 {
            return Some(fetched_at);
        }
        let rate = self.actual_pct / self.elapsed_s;
        Some(fetched_at + (100.0 - self.actual_pct) / rate)
    }

    pub fn will_last_to_reset(&self) -> Option<bool> {
        if self.actual_pct <= 0.0 {
            return Some(true);
        }
        if self.elapsed_s <= 0.0 {
            return None;
        }
        let rate = self.actual_pct / self.elapsed_s;
        Some(self.actual_pct + rate * (WEEKLY_PERIOD_S - self.elapsed_s) <= 100.0)
    }
}

/// Pace of a weekly window at the moment it was read. `None` in the first
/// day of a cycle, where the comparison is all noise.
pub fn compute_pace(window: &Value, fetched_at: Option<f64>) -> Option<Pace> {
    let map = window.as_object()?;
    let fetched_at = fetched_at?;
    let pct = map.get("pct")?.as_f64()?;
    let reset = timefmt::parse_iso(map.get("resets_at")?.as_str()?)?;
    let remaining = (reset - fetched_at).rem_euclid(WEEKLY_PERIOD_S);
    let elapsed = if remaining == 0.0 { 0.0 } else { WEEKLY_PERIOD_S - remaining };
    if elapsed < SUPPRESS_AFTER_RESET_S {
        return None;
    }
    let expected = (elapsed / WEEKLY_PERIOD_S * 100.0).min(100.0);
    Some(Pace {
        expected_pct: expected,
        actual_pct: pct,
        elapsed_s: elapsed,
        ahead: pct - expected >= AHEAD_THRESHOLD_PCT,
    })
}

/// Format a percentage the way Python's `%.10g` does: up to ten significant
/// digits, trailing zeros dropped (`90.0` -> `90`, `99.9` -> `99.9`).
pub fn fmt_g(value: f64) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    let text = format!("{value:.10}");
    // Ten decimals is more than ten significant digits for any percentage;
    // trimming yields the same digits `%.10g` prints for this range.
    let trimmed = text.trim_end_matches('0').trim_end_matches('.');
    let digits: usize = trimmed.chars().filter(char::is_ascii_digit).count();
    if digits <= 10 {
        return trimmed.to_string();
    }
    let int_len = trimmed.trim_start_matches('-').split('.').next().map_or(0, str::len);
    let decimals = 10usize.saturating_sub(int_len);
    let rounded = format!("{value:.decimals$}");
    if rounded.contains('.') {
        rounded.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        rounded
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw() -> Value {
        json!({
            "five_hour": {"utilization": 25.0, "resets_at": "2099-06-22T23:29:59+00:00"},
            "seven_day": {"utilization": 16, "resets_at": "2099-06-26T17:59:59+00:00"},
            "extra_usage": {"is_enabled": true, "used_credits": 150, "monthly_limit": 5000, "utilization": 3.0},
            "limits": [
                {"kind": "weekly_scoped", "scope": {"model": {"display_name": "Fable"}}, "percent": 40.5},
                {"scope": {"model": {"display_name": ""}}, "percent": 9}
            ]
        })
    }

    #[test]
    fn derives_missing_utilization_for_capped_spend() {
        for (used, pct) in [(0, 0.0), (125, 2.5)] {
            let doc =
                json!({"extra_usage":{"is_enabled":true,"used_credits":used,"monthly_limit":5000,"utilization":null}});
            let result = build_usage_result(&doc, 0.0).unwrap().unwrap();
            assert_eq!(result["spend"]["pct"], pct);
        }
    }

    #[test]
    fn normalizes_the_endpoint_document() {
        let u = build_usage_result(&raw(), 0.0).unwrap().unwrap();
        assert_eq!(u["five_hour"]["pct"].as_f64(), Some(25.0));
        assert_eq!(u["seven_day"]["pct"].as_f64(), Some(16.0));
        assert_eq!(u["spend"]["used"].as_f64(), Some(1.5));
        assert_eq!(u["spend"]["limit"].as_f64(), Some(50.0));
        assert_eq!(u["spend"]["currency"], "USD");
        assert_eq!(u["scoped"].as_array().unwrap().len(), 1);
        assert_eq!(u["scoped"][0]["name"], "Fable");
    }

    #[test]
    fn null_utilization_is_unknown_and_bad_shapes_fail_the_read() {
        let u = build_usage_result(&json!({"five_hour": {"utilization": null}}), 0.0).unwrap().unwrap();
        assert!(u["five_hour"]["pct"].is_null());
        assert!(build_usage_result(&json!({"five_hour": {"utilization": "12"}}), 0.0).is_err());
        assert!(build_usage_result(&json!({"five_hour": {"resets_at": "x"}}), 0.0).is_err());
        assert!(build_usage_result(&json!({"five_hour": {"utilization": -1}}), 0.0).is_err());
        assert!(build_usage_result(&json!({"seven_day": 5}), 0.0).is_err());
        // Nothing reported at all is a success with no reading.
        assert_eq!(build_usage_result(&json!({"five_hour": null, "seven_day": {}}), 0.0).unwrap(), None);
    }

    #[test]
    fn windows_and_headroom() {
        let u = build_usage_result(&raw(), 0.0).unwrap().unwrap();
        let plain = relevant_windows(&u, &[]);
        assert_eq!(plain.iter().map(|w| w.label.as_str()).collect::<Vec<_>>(), ["5h", "7d"]);
        assert_eq!(account_headroom(&u, &[]), Some(75.0));
        let with_model = relevant_windows(&u, &["fable".to_string()]);
        assert_eq!(with_model.len(), 3);
        assert_eq!(account_headroom(&u, &["fable".to_string()]), Some(59.5));
        assert_eq!(account_headroom(&json!("token expired"), &[]), None);
        // An account with no 5h window (Ultra) is judged on what it has.
        let ultra = json!({"seven_day": {"pct": 30.0}});
        assert_eq!(account_headroom(&ultra, &[]), Some(70.0));
    }

    #[test]
    fn incomplete_header_reading_is_not_used() {
        let partial = json!({"source": "headers", "five_hour": {"pct": 10.0}});
        assert!(relevant_windows(&partial, &[]).is_empty());
        let rejected = json!({"source": "headers", "rejected": {"resets_at": null}});
        assert_eq!(account_headroom(&rejected, &[]), Some(0.0));
    }

    #[test]
    fn binding_prefers_over_line_windows_then_least_headroom() {
        let lines = Lines { threshold: 90.0, weekly: Some(97.0), scale: 90.0 };
        let windows = vec![
            Window { label: "5h".into(), pct: 80.0, resets_at: None },
            Window { label: "7d".into(), pct: 97.5, resets_at: None },
        ];
        let b = binding_window(&windows, &lines).unwrap();
        assert_eq!(b.label, "7d");
        assert!(b.over);
        assert_eq!(b.line, 97.0);
        // 7d has 2.5 raw points left but is the one over its line.
        assert_eq!(room(&windows, &lines), Some(-0.5));
    }

    #[test]
    fn line_headroom_is_continuous_at_the_line() {
        // At the line every window reads 100 - scale.
        assert!((line_headroom(97.0, 97.0, 90.0) - 10.0).abs() < 1e-9);
        assert!((line_headroom(90.0, 90.0, 90.0) - 10.0).abs() < 1e-9);
        assert!((line_headroom(0.0, 97.0, 90.0) - 100.0).abs() < 1e-9);
        assert!((line_headroom(100.0, 97.0, 90.0) - 0.0).abs() < 1e-9);
    }

    #[test]
    fn model_names_are_deduplicated() {
        assert_eq!(parse_model_names(" Fable, opus ,fable,,"), vec!["Fable", "opus"]);
        assert!(parse_model_names("").is_empty());
    }

    #[test]
    fn pace_is_suppressed_on_the_first_day() {
        let fetched = 1_000_000.0;
        // Reset in 6.5 days: half a day into the cycle.
        let early = json!({"pct": 50.0, "resets_at": timefmt::iso_z(fetched + 6.5 * 86400.0)});
        assert_eq!(compute_pace(&early, Some(fetched)), None);
        // Reset in 3.5 days: halfway, 80% used is well ahead.
        let mid = json!({"pct": 80.0, "resets_at": timefmt::iso_z(fetched + 3.5 * 86400.0)});
        let pace = compute_pace(&mid, Some(fetched)).unwrap();
        assert!((pace.expected_pct - 50.0).abs() < 1e-6);
        assert!(pace.ahead);
        assert_eq!(pace.will_last_to_reset(), Some(false));
    }

    #[test]
    fn percent_formatting_matches_python_g() {
        assert_eq!(fmt_g(90.0), "90");
        assert_eq!(fmt_g(99.9), "99.9");
        assert_eq!(fmt_g(87.25), "87.25");
        assert_eq!(fmt_g(0.0), "0");
        assert_eq!(fmt_g(100.0), "100");
        assert_eq!(fmt_g(33.333333333333336), "33.33333333");
    }

    const NOW: f64 = 1_800_000_000.0;

    fn at(seconds_from_now: f64) -> String {
        timefmt::iso_z(NOW + seconds_from_now)
    }

    fn availability(usage: Value, models: &[&str]) -> Availability {
        let models: Vec<String> = models.iter().map(|m| m.to_string()).collect();
        account_availability(&relevant_windows(&usage, &models), NOW)
    }

    fn blocked_until(seconds_from_now: f64) -> Availability {
        Availability::Blocked { until: Some((NOW + seconds_from_now, at(seconds_from_now))) }
    }

    #[test]
    fn a_full_window_blocks_until_its_reset() {
        let usage = json!({
            "five_hour": {"pct": 100.0, "resets_at": at(2430.0)},
            "seven_day": {"pct": 60.0, "resets_at": at(4.0 * 86400.0)},
        });
        let blocked = availability(usage, &[]);
        assert_eq!(blocked, blocked_until(2430.0));
        assert_eq!(blocked.resets_ts(), Some(NOW + 2430.0));
        assert_eq!(blocked.resets_at(), Some(at(2430.0).as_str()));
        let roomy = json!({"five_hour": {"pct": 99.9, "resets_at": at(60.0)}, "seven_day": {"pct": 20.0}});
        assert_eq!(availability(roomy, &[]), Availability::Usable);
        assert_eq!((Availability::Usable.resets_ts(), Availability::Usable.resets_at()), (None, None));
    }

    #[test]
    fn the_later_of_two_full_windows_decides() {
        let both = json!({
            "five_hour": {"pct": 100.0, "resets_at": at(600.0)},
            "seven_day": {"pct": 100.0, "resets_at": at(86400.0 + 1800.0)},
        });
        assert_eq!(availability(both, &[]), blocked_until(86400.0 + 1800.0));
        // The stored text is kept as written, not reformatted.
        let offset = "2027-03-01T10:00:00.500+02:00";
        let spelled = json!({"seven_day": {"pct": 100.0, "resets_at": offset}});
        assert_eq!(availability(spelled, &[]).resets_at(), Some(offset));
    }

    #[test]
    fn a_full_window_whose_reset_has_passed_blocks_nothing() {
        let passed = json!({
            "five_hour": {"pct": 100.0, "resets_at": at(-30.0)},
            "seven_day": {"pct": 60.0, "resets_at": at(4.0 * 86400.0)},
        });
        assert_eq!(availability(passed, &[]), Availability::Usable);
        // With the other window full, that one decides.
        let other_full = json!({
            "five_hour": {"pct": 100.0, "resets_at": at(-30.0)},
            "seven_day": {"pct": 100.0, "resets_at": at(3600.0)},
        });
        assert_eq!(availability(other_full, &[]), blocked_until(3600.0));
        // A reset exactly now has come.
        let on_the_dot = json!({"five_hour": {"pct": 100.0, "resets_at": at(0.0)}});
        assert_eq!(availability(on_the_dot, &[]), Availability::Usable);
    }

    #[test]
    fn a_full_window_with_no_readable_reset_blocks_with_no_known_end() {
        let no_end = Availability::Blocked { until: None };
        for resets_at in [json!(null), json!(""), json!("soon")] {
            let usage = json!({"five_hour": {"pct": 100.0, "resets_at": resets_at}});
            assert_eq!(availability(usage, &[]), no_end);
        }
        assert_eq!(availability(json!({"seven_day": {"pct": 100.0}}), &[]), no_end);
        // One dated full window does not give the account an end while
        // another full window has none.
        let mixed = json!({
            "five_hour": {"pct": 100.0, "resets_at": at(600.0)},
            "seven_day": {"pct": 100.0},
        });
        assert_eq!(availability(mixed, &[]), no_end);
        assert_eq!((no_end.resets_ts(), no_end.resets_at()), (None, None));
    }

    #[test]
    fn a_reading_with_no_window_is_unknown_never_usable() {
        for usage in [
            Value::Null,
            json!({}),
            json!("token expired"),
            json!({"spend": {"used": 1.5, "limit": 50.0, "pct": 3.0}}),
            json!({"five_hour": {"pct": null}, "seven_day": {"pct": null, "resets_at": at(60.0)}}),
            // A header-probe reading without its weekly window.
            json!({"source": "headers", "five_hour": {"pct": 5.0, "resets_at": at(60.0)}}),
        ] {
            assert_eq!(availability(usage.clone(), &[]), Availability::Unknown, "{usage}");
        }
        assert_eq!(account_availability(&[], NOW), Availability::Unknown);
    }

    #[test]
    fn a_refused_probe_blocks_until_it_ends() {
        let refused = json!({"source": "headers", "rejected": {"resets_at": at(900.0)}});
        assert_eq!(availability(refused, &[]), blocked_until(900.0));
        let undated = json!({"source": "headers", "rejected": {"resets_at": null}});
        assert_eq!(availability(undated, &[]), Availability::Blocked { until: None });
        // Once ended it is dropped: alone it leaves nothing to judge by,
        // beside real windows those decide.
        let ended = json!({"source": "headers", "rejected": {"resets_at": at(-5.0)}});
        assert_eq!(availability(ended, &[]), Availability::Unknown);
        let ended_beside_windows = json!({
            "five_hour": {"pct": 10.0, "resets_at": at(600.0)},
            "seven_day": {"pct": 20.0, "resets_at": at(86400.0)},
            "rejected": {"resets_at": at(-5.0)},
        });
        assert_eq!(availability(ended_beside_windows, &[]), Availability::Usable);
    }

    #[test]
    fn a_model_window_counts_only_when_it_is_named() {
        let usage = json!({
            "five_hour": {"pct": 10.0, "resets_at": at(600.0)},
            "seven_day": {"pct": 20.0, "resets_at": at(86400.0)},
            "scoped": [{"name": "Fable", "pct": 100.0, "resets_at": at(7200.0)}],
        });
        assert_eq!(availability(usage.clone(), &[]), Availability::Usable);
        assert_eq!(availability(usage.clone(), &["Opus"]), Availability::Usable);
        assert_eq!(availability(usage.clone(), &["fable"]), blocked_until(7200.0));
        assert_eq!(availability(usage, &["all"]), blocked_until(7200.0));
    }

    #[test]
    fn usable_first_order() {
        let no_end = Availability::Blocked { until: None };
        let mut accounts = [
            ("unknown", Availability::Unknown),
            ("no end", no_end),
            ("later", blocked_until(86400.0)),
            ("usable a", Availability::Usable),
            ("sooner", blocked_until(2400.0)),
            ("usable b", Availability::Usable),
            ("also unknown", Availability::Unknown),
        ];
        // A stable sort: accounts that tie keep the order they had.
        accounts.sort_by(|a, b| a.1.order(&b.1));
        let names: Vec<&str> = accounts.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, ["usable a", "usable b", "sooner", "later", "no end", "unknown", "also unknown"]);
    }
}
