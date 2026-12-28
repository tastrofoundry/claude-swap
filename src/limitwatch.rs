//! Noticing a usage limit the moment Claude Code runs into it.
//!
//! The usage endpoint allows only a few dozen reads an hour, so it cannot be
//! polled often enough to catch the exact moment an account runs out. But
//! Claude Code already knows: when a request is refused for quota it writes
//! a record to the session transcript,
//!
//! ```json
//! { "isApiErrorMessage": true, "apiError": "usage_limit_reached",
//!   "timestamp": "2026-12-17T01:23:45.678Z",
//!   "quotaLimits": { "status": "rejected", "rateLimitType": "seven_day",
//!                    "resetsAt": 1797650000 } }
//! ```
//!
//! naming the limit and when it resets. Reading the tail of the transcripts
//! of the sessions that are running costs no request at all, so it can be
//! done every few seconds.
//!
//! Only counts and limit metadata are read. The text of prompts and replies
//! is never parsed: a line is looked at only if it contains the marker, and
//! only the fields above are taken from it.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::Value;

use crate::jsonio::{self, Object};
use crate::session::{self, ClaudeSession};
use crate::timefmt;
use crate::usage::Window;
use crate::usage_store::UsageEntry;

const MARKER: &[u8] = b"usage_limit_reached";
/// How much of a transcript is read the first time it is seen.
const FIRST_READ_TAIL: u64 = 256 * 1024;
/// A hit older than this says nothing about the account in use now.
pub const MAX_HIT_AGE_S: f64 = 900.0;
/// A hit without a reset time benches the account this long.
const UNKNOWN_RESET_S: f64 = 1800.0;
/// Subagent transcripts untouched for this long are not opened.
const SUBAGENT_RECENT: Duration = Duration::from_secs(900);

/// One "you've hit your limit" refusal recorded by Claude Code.
#[derive(Debug, Clone, PartialEq)]
pub struct LimitHit {
    /// When Claude Code recorded it (epoch seconds).
    pub at: f64,
    /// `seven_day`, `five_hour`, or a model-specific bucket.
    pub limit_type: String,
    /// When that limit resets (epoch seconds).
    pub resets_at: f64,
}

impl LimitHit {
    /// How a person would name the limit.
    pub fn label(&self) -> &str {
        limit_label(&self.limit_type)
    }
}

/// A usage reading taken this long after a refusal may overrule it.
const OVERRULE_AFTER_S: f64 = 300.0;

/// The refusals the auto-switch loop has recorded and that have not reset:
/// `{slot: {limitType: {resetsAt, at}}}`, from `autoswitch_state.json`.
pub fn recorded_hits(data_root: &Path) -> Object {
    jsonio::read_object_lenient(&data_root.join("autoswitch_state.json"))
        .and_then(|state| state.get("limitHits").and_then(Value::as_object).cloned())
        .unwrap_or_default()
}

/// The refusals that still stand for an account: `(limit type, resets at)`.
///
/// A weekly or 5-hour refusal is overruled by a usage reading taken well
/// after it that shows room again. A model-specific one stands until its
/// reset, because the usage endpoint may not report that bucket at all.
pub fn standing_hits(hits: &Object, num: &str, entry: &UsageEntry, now: f64) -> Vec<(String, f64)> {
    let Some(per_type) = hits.get(num).and_then(Value::as_object) else { return Vec::new() };
    let mut out = Vec::new();
    for (limit_type, record) in per_type {
        let Some(resets_at) = record.get("resetsAt").and_then(Value::as_f64).filter(|t| *t > now) else {
            continue;
        };
        let at = record.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        let window_key = match limit_type.as_str() {
            "five_hour" => Some("five_hour"),
            "seven_day" => Some("seven_day"),
            _ => None,
        };
        if let (Some(key), Some(fetched)) = (window_key, entry.fetched_at) {
            let measured =
                entry.last_good.as_ref().and_then(|u| u.get(key)).and_then(|w| w.get("pct")).and_then(Value::as_f64);
            if fetched > at + OVERRULE_AFTER_S && measured.is_some_and(|pct| pct < 100.0) {
                continue;
            }
        }
        out.push((limit_type.clone(), resets_at));
    }
    out
}

/// Fold an account's standing refusals into its windows: the refused window
/// reads 100% until it resets.
pub fn apply_hits(hits: &Object, num: &str, entry: &UsageEntry, windows: &mut Vec<Window>, now: f64) {
    for (limit_type, resets_at) in standing_hits(hits, num, entry, now) {
        let label = match limit_type.as_str() {
            "five_hour" => "5h",
            "seven_day" => "7d",
            _ => "limit",
        };
        let reset = Some(timefmt::iso_z(resets_at));
        match windows.iter_mut().find(|w| w.label == label) {
            Some(window) => {
                window.pct = window.pct.max(100.0);
                window.resets_at = reset;
            }
            None => windows.push(Window { label: label.to_string(), pct: 100.0, resets_at: reset }),
        }
    }
}

/// How a person would name a limit type.
pub fn limit_label(limit_type: &str) -> &str {
    match limit_type {
        "five_hour" => "5-hour",
        "seven_day" => "weekly",
        other => other,
    }
}

/// The directory Claude Code keeps a project's transcripts in: the working
/// directory with everything but ASCII letters and digits turned into `-`.
fn project_slug(cwd: &str) -> String {
    cwd.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// A session's own transcript plus its recently written subagent transcripts.
fn transcript_files(config_home: &Path, session: &ClaudeSession) -> Vec<PathBuf> {
    if session.session_id.is_empty() || session.cwd.is_empty() {
        return Vec::new();
    }
    let project = config_home.join("projects").join(project_slug(&session.cwd));
    let mut files = vec![project.join(format!("{}.jsonl", session.session_id))];
    let subagents = project.join(&session.session_id).join("subagents");
    if let Ok(entries) = std::fs::read_dir(&subagents) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let recent = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| SystemTime::now().duration_since(m).ok())
                .is_some_and(|age| age <= SUBAGENT_RECENT);
            if recent {
                files.push(path);
            }
        }
    }
    files
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Parse one transcript line into a hit, if it is a quota refusal.
fn parse_hit(line: &[u8]) -> Option<LimitHit> {
    if !contains(line, MARKER) {
        return None;
    }
    let record: Value = serde_json::from_slice(line).ok()?;
    if record.get("apiError").and_then(Value::as_str) != Some("usage_limit_reached") {
        return None;
    }
    let at = timefmt::parse_iso(record.get("timestamp")?.as_str()?)?;
    let info = record
        .get("quotaLimits")
        .filter(|v| v.is_object())
        .or_else(|| record.pointer("/apiErrorParams/rate_limit_info"))?;
    let limit_type = info.get("rateLimitType").and_then(Value::as_str).unwrap_or("unknown").to_string();
    let resets_at = match info.get("resetsAt").and_then(Value::as_f64) {
        // Seconds since the epoch; tolerate milliseconds.
        Some(ms) if ms > 1e11 => ms / 1000.0,
        Some(secs) if secs > 0.0 => secs,
        _ => at + UNKNOWN_RESET_S,
    };
    Some(LimitHit { at, limit_type, resets_at })
}

/// Follows the transcripts of running sessions, remembering how far each has
/// been read.
#[derive(Default)]
pub struct LimitWatch {
    offsets: HashMap<PathBuf, u64>,
}

impl LimitWatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// Read what a transcript gained since the last look and return the hits
    /// in it. Only whole lines are consumed.
    fn read_new(&mut self, path: &Path) -> Vec<LimitHit> {
        let Ok(mut file) = File::open(path) else { return Vec::new() };
        let Ok(len) = file.metadata().map(|m| m.len()) else { return Vec::new() };
        let first_sight = !self.offsets.contains_key(path);
        let mut start = match self.offsets.get(path) {
            Some(offset) if *offset <= len => *offset,
            // Never seen, or truncated: only the tail is of interest.
            _ => len.saturating_sub(FIRST_READ_TAIL),
        };
        if start == len {
            return Vec::new();
        }
        if file.seek(SeekFrom::Start(start)).is_err() {
            return Vec::new();
        }
        let mut buf = Vec::with_capacity((len - start) as usize);
        if file.take(len - start).read_to_end(&mut buf).is_err() {
            return Vec::new();
        }
        let mut data: &[u8] = &buf;
        if first_sight && start > 0 {
            // The tail starts mid-line: drop the partial first line.
            match data.iter().position(|b| *b == b'\n') {
                Some(nl) => {
                    data = &data[nl + 1..];
                    start += nl as u64 + 1;
                }
                None => {
                    self.offsets.insert(path.to_path_buf(), len);
                    return Vec::new();
                }
            }
        }
        // Leave an unfinished last line for the next look.
        let complete = data.iter().rposition(|b| *b == b'\n').map_or(0, |nl| nl + 1);
        self.offsets.insert(path.to_path_buf(), start + complete as u64);
        data[..complete].split(|b| *b == b'\n').filter_map(parse_hit).collect()
    }

    /// The quota refusals recorded after `since` by sessions running in
    /// `config_home`, whose limits have not reset yet.
    pub fn poll(&mut self, config_home: &Path, since: f64, now: f64) -> Vec<LimitHit> {
        let (sessions, _) = session::scan_live_sessions(config_home);
        let mut hits = Vec::new();
        for s in &sessions {
            for file in transcript_files(config_home, s) {
                hits.extend(self.read_new(&file));
            }
        }
        hits.retain(|h| h.at > since && now - h.at <= MAX_HIT_AGE_S && h.resets_at > now);
        hits.sort_by(|a, b| a.at.partial_cmp(&b.at).unwrap_or(std::cmp::Ordering::Equal));
        hits
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn hit_line(at: &str, kind: &str, resets_at: f64) -> String {
        json!({
            "type": "assistant", "isApiErrorMessage": true, "error": "rate_limit",
            "apiError": "usage_limit_reached", "timestamp": at,
            "quotaLimits": {"status": "rejected", "rateLimitType": kind, "resetsAt": resets_at},
            "message": {"content": [{"type": "text", "text": "You've hit your weekly limit"}]}
        })
        .to_string()
    }

    #[test]
    fn parses_a_quota_refusal_and_nothing_else() {
        let hit = parse_hit(hit_line("2026-06-22T23:29:59.500Z", "seven_day", 1_782_200_000.0).as_bytes()).unwrap();
        assert_eq!(hit.limit_type, "seven_day");
        assert_eq!(hit.label(), "weekly");
        assert_eq!(hit.resets_at, 1_782_200_000.0);
        assert!((hit.at - 1_782_170_999.5).abs() < 1e-6);
        // A user message that merely quotes the marker is not a refusal.
        let chat = json!({"type": "user", "message": {"content": "what does usage_limit_reached mean?"}}).to_string();
        assert_eq!(parse_hit(chat.as_bytes()), None);
        assert_eq!(parse_hit(b"{not json usage_limit_reached"), None);
        assert_eq!(parse_hit(b"{\"type\":\"assistant\"}"), None);
    }

    #[test]
    fn falls_back_to_the_error_params_and_tolerates_milliseconds() {
        let line = json!({
            "apiError": "usage_limit_reached", "timestamp": "2026-06-22T23:29:59Z",
            "apiErrorParams": {"rate_limit_info": {"rateLimitType": "five_hour", "resetsAt": 1_782_200_000_000u64}}
        })
        .to_string();
        let hit = parse_hit(line.as_bytes()).unwrap();
        assert_eq!((hit.label(), hit.resets_at), ("5-hour", 1_782_200_000.0));
    }

    #[test]
    fn reads_only_what_was_appended_and_only_whole_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let mut watch = LimitWatch::new();
        std::fs::write(&path, format!("{}\n", hit_line("2026-06-22T23:00:00Z", "seven_day", 2e9))).unwrap();
        assert_eq!(watch.read_new(&path).len(), 1);
        // Nothing new: nothing reported twice.
        assert!(watch.read_new(&path).is_empty());
        // A line still being written is left for the next look.
        let next = hit_line("2026-06-22T23:05:00Z", "five_hour", 2e9);
        let (head, tail) = next.split_at(40);
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(head.as_bytes()).unwrap();
        assert!(watch.read_new(&path).is_empty());
        file.write_all(format!("{tail}\n").as_bytes()).unwrap();
        let hits = watch.read_new(&path);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].limit_type, "five_hour");
    }

    #[test]
    fn project_folder_names() {
        assert_eq!(project_slug("/Users/alice/my_proj.v2"), "-Users-alice-my-proj-v2");
    }
}
