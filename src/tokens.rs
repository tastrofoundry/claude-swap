//! Per-prompt token counts read from Claude Code's local session logs
//! (`cswap tokens`).
//!
//! Claude Code writes every conversation to a JSON Lines transcript,
//! `<config home>/projects/<project>/<session id>.jsonl`, and a subagent's
//! to `<session id>/subagents/*.jsonl` beside it. Each assistant record
//! carries the API `usage` block of the request that produced it. The
//! [`Ledger`] reads those files incrementally and keeps what each request
//! cost:
//!
//! ```text
//! sent     = input + cache-read + cache-write tokens (what the request carried)
//! received = output tokens
//! ```
//!
//! Requests are grouped under the user prompt that started them. Each one is
//! credited to the account that was active when it was *sent*, which is read
//! from the `Switched from account A to B` lines in `claude-swap.log`. A
//! session that `cswap run` started on its own login is recognised by its
//! `session-owner` record and credited to that account instead.
//!
//! Only counts are kept, never the text. The ledger holds numbers, model
//! ids, times, opaque session and message ids, account and organisation ids
//! (never an email) and the *folder name* of a prompt's working directory.
//! A transcript is remembered under a hash of its path. No prompt, reply,
//! tool output or path is stored, printed or logged.
//!
//! The ledger is cached in `cache/tokens_ledger.json`. The Python tool reads
//! and writes the same file, so its layout and version are a contract
//! between the two.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveDateTime, Offset, TimeZone};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::app::App;
use crate::error::Result;
use crate::fsutil;
use crate::jsonio::{self, Object};
use crate::log;
use crate::paths;
use crate::roster::{truthy, Roster};
use crate::style::dimmed;
use crate::timefmt;

const CACHE_FILENAME: &str = "tokens_ledger.json";
/// A cache of another version is ignored and rebuilt from the transcripts.
const CACHE_VERSION: u32 = 4;
/// How much history is kept: a full weekly window plus a day of slack.
const RETENTION_S: f64 = 8.0 * 86400.0;
/// The longest gap between a request's trigger and its reply that is
/// trusted as "this is when the request was sent". A longer gap means the
/// trigger is not in the file (a session resumed hours later), and the
/// reply's own time is used.
const MAX_REQUEST_S: f64 = 900.0;
/// Requests sent this soon after a switch are reported as uncertain: their
/// account rests on Claude Code having picked up the new login at once.
const UNCERTAIN_AFTER_SWITCH_S: f64 = 60.0;
/// The model id on records Claude Code made up locally (an interruption
/// notice, say). They made no API request.
const SYNTHETIC_MODEL: &str = "<synthetic>";
/// Rotated copies of `claude-swap.log` that are read (see `log.rs`).
const LOG_BACKUPS: u32 = 3;
/// `--hours` is held to this range. The ledger keeps eight days, so a longer
/// window would only return the same eight days.
const MIN_HOURS: f64 = 0.1;
const MAX_HOURS: f64 = 192.0;
/// A line with none of these is not a prompt, a tool result, a reply with
/// usage or an owner record. Each needle includes its quotes.
const NEEDLES: [&[u8]; 3] = [b"\"output_tokens\"", b"\"type\":\"user\"", b"\"session-owner\""];
/// The log lines `cswap move`, `swap` and `remove` leave behind.
const RENUMBER_MESSAGES: [&str; 3] = ["Moved slot: ", "Swapped slots: ", "Removed account "];

pub const HELP: &str = "usage: cswap tokens [-h] [--hours HOURS] [--limit LIMIT] [--json]

Tokens sent and received per prompt, from this computer's Claude Code logs.

options:
  -h, --help     show this help message and exit
  --hours HOURS  look back this many hours (default 24, max 192)
  --limit LIMIT  how many recent prompts to list (default 25; 0 shows totals only)
  --json         machine-readable output";

/// `(accountUuid, organizationUuid)` of every stored account, to its slot.
pub type Logins = HashMap<(String, String), String>;

// -- the command --------------------------------------------------------------------

/// Spell out abbreviated long options (`--hour`, `--lim`), which the Python
/// tool's parser accepts. An option that could be two is a usage error.
pub fn expand_flags(argv: &[String]) -> std::result::Result<Vec<String>, String> {
    const LONG: [&str; 4] = ["--help", "--hours", "--limit", "--json"];
    let mut expanded = Vec::with_capacity(argv.len());
    for token in argv {
        let (name, value) = match token.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (token.as_str(), None),
        };
        if name.len() <= 2 || !name.starts_with("--") {
            expanded.push(token.clone());
            continue;
        }
        let matches: Vec<&str> = if LONG.contains(&name) {
            vec![name]
        } else {
            LONG.iter().copied().filter(|long| long.starts_with(name)).collect()
        };
        let full = match matches.as_slice() {
            [] => name,
            [one] => *one,
            several => return Err(format!("ambiguous option: {token} could match {}", several.join(", "))),
        };
        match (full, value) {
            ("--help", Some(value)) => return Err(format!("argument -h/--help: ignored explicit argument '{value}'")),
            ("--json", Some(value)) => return Err(format!("argument --json: ignored explicit argument '{value}'")),
            (_, Some(value)) => expanded.push(format!("{full}={value}")),
            (_, None) => expanded.push(full.to_string()),
        }
    }
    Ok(expanded)
}

/// `cswap tokens`: scan the transcripts, then print the report or the
/// `--json` document. A window that is too large or too small is clamped,
/// not refused.
pub fn run(app: &App, hours: f64, limit: i64, as_json: bool) -> Result<()> {
    let hours = clamp_hours(hours);
    let since = timefmt::now_epoch() - hours * 3600.0;
    let mut ledger = Ledger::open(&app.paths.root, &paths::claude_config_home());
    ledger.refresh(timefmt::now_epoch());

    let roster = app.roster()?;
    let current = roster.as_ref().and_then(|roster| app.current_slot(roster));
    let logins = roster.as_ref().map(stored_logins).unwrap_or_default();
    let prompts = ledger.prompts(since, current.as_deref(), &logins);
    let totals = ledger.totals(since, current.as_deref(), &logins);
    // Totals cover the whole window; the limit trims only the list.
    let listed = match usize::try_from(limit) {
        Ok(limit) if limit > 0 => &prompts[prompts.len().saturating_sub(limit)..],
        _ => &[],
    };
    if as_json {
        crate::out!("{}", json_document(hours, &totals, listed));
    } else {
        for line in report(hours, &totals, listed) {
            crate::out!("{line}");
        }
    }
    Ok(())
}

/// Written as comparisons so that NaN comes out as NaN, as in the Python
/// tool (`--hours nan` then covers everything the ledger holds).
fn clamp_hours(hours: f64) -> f64 {
    let hours = if MIN_HOURS > hours { MIN_HOURS } else { hours };
    if MAX_HOURS < hours {
        MAX_HOURS
    } else {
        hours
    }
}

/// Lets the ledger credit a `cswap run` session to the account it ran as.
/// Accounts stored without an account id are left out; their sessions are
/// credited by the switch log.
fn stored_logins(roster: &Roster) -> Logins {
    let mut logins = Logins::new();
    for (slot, record) in roster.accounts().into_iter().flatten() {
        let Some(record) = record.as_object() else { continue };
        let uuid = jsonio::get_str(record, "uuid");
        if !uuid.is_empty() {
            logins.insert((uuid.to_string(), jsonio::get_str(record, "organizationUuid").to_string()), slot.clone());
        }
    }
    logins
}

// -- what the ledger holds ------------------------------------------------------------

/// How far one transcript has been read and what was last seen in it.
#[derive(Debug, Clone, PartialEq)]
struct FileInfo {
    /// Inode, to notice another file under the same name.
    ino: Option<u64>,
    /// Byte offset of the next unread line.
    off: u64,
    /// Prompts counted so far in this file (numbers their keys).
    n: u64,
    /// Key of the latest prompt: the requests that follow belong to it.
    last: Option<String>,
    /// Time of the latest user or assistant record: what the next new
    /// request was triggered by, so its send time.
    prev: Option<f64>,
    /// The session the file belongs to.
    session: Option<String>,
    /// The first timestamp in the file: when the transcript begins.
    first: Option<f64>,
    /// `[accountUuid, organizationUuid]` of the latest `session-owner` record.
    owner: Option<(String, String)>,
}

impl FileInfo {
    fn new(ino: u64) -> FileInfo {
        FileInfo { ino: Some(ino), off: 0, n: 0, last: None, prev: None, session: None, first: None, owner: None }
    }

    fn from_json(value: &Value) -> Option<FileInfo> {
        let map = value.as_object()?;
        let text = |key: &str| map.get(key).and_then(Value::as_str).map(str::to_string);
        let owner = match map.get("owner").and_then(Value::as_array).map(Vec::as_slice) {
            Some([Value::String(account), Value::String(org)]) => Some((account.clone(), org.clone())),
            _ => None,
        };
        Some(FileInfo {
            ino: map.get("ino").and_then(Value::as_u64),
            off: map.get("off")?.as_u64()?,
            n: map.get("n").and_then(Value::as_u64).unwrap_or(0),
            last: text("last"),
            prev: map.get("prev").and_then(Value::as_f64),
            session: text("s"),
            first: map.get("first").and_then(Value::as_f64),
            owner,
        })
    }

    fn to_json(&self) -> Value {
        let mut map = Object::new();
        map.insert("ino".into(), json!(self.ino));
        map.insert("off".into(), json!(self.off));
        map.insert("n".into(), json!(self.n));
        map.insert("last".into(), json!(self.last));
        map.insert("prev".into(), json!(self.prev));
        if let Some(session) = &self.session {
            map.insert("s".into(), json!(session));
        }
        if let Some(first) = self.first {
            map.insert("first".into(), json!(first));
        }
        if let Some((account, org)) = &self.owner {
            map.insert("owner".into(), json!([account, org]));
        }
        Value::Object(map)
    }
}

/// One API request. Stored as a plain list in this field order, so the
/// order is part of the cache format.
#[derive(Debug, Clone, PartialEq)]
struct Request {
    /// When the reply was written.
    ts: f64,
    /// Best guess of when the request was sent; decides the account.
    sent_ts: f64,
    session: String,
    prompt_key: Option<String>,
    model: Option<String>,
    /// API message id, for counting each response once.
    msg_id: Option<String>,
    input: u64,
    cache_read: u64,
    cache_write: u64,
    output: u64,
}

impl Request {
    /// Everything the request carried to the model: its context size.
    fn sent(&self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }

    fn from_json(value: &Value) -> Option<Request> {
        let row = value.as_array().filter(|row| row.len() == 10)?;
        let optional_text = |value: &Value| match value {
            Value::Null => Some(None),
            Value::String(text) => Some(Some(text.clone())),
            _ => None,
        };
        Some(Request {
            ts: row[0].as_f64()?,
            sent_ts: row[1].as_f64()?,
            session: row[2].as_str()?.to_string(),
            prompt_key: optional_text(&row[3])?,
            model: optional_text(&row[4])?,
            msg_id: optional_text(&row[5])?,
            input: row[6].as_u64()?,
            cache_read: row[7].as_u64()?,
            cache_write: row[8].as_u64()?,
            output: row[9].as_u64()?,
        })
    }

    fn to_json(&self) -> Value {
        json!([
            self.ts,
            self.sent_ts,
            self.session,
            self.prompt_key,
            self.model,
            self.msg_id,
            self.input,
            self.cache_read,
            self.cache_write,
            self.output
        ])
    }
}

/// What is kept of a prompt: when, in which session, and the folder name of
/// its working directory.
#[derive(Debug, Clone, PartialEq)]
struct PromptMeta {
    ts: f64,
    session: String,
    project: String,
}

/// A session's owner login and start. Made at the session's first counted
/// request, and kept while any of its transcripts is, so that a quiet spell
/// cannot reset the start.
#[derive(Debug, Clone, PartialEq)]
struct SessionMeta {
    account: Option<String>,
    org: Option<String>,
    /// When its first request was sent.
    first_sent: f64,
    /// When its transcript begins.
    begins: f64,
}

#[derive(Debug, Clone, PartialEq)]
struct Switch {
    ts: f64,
    from: String,
    to: String,
}

/// One account's share of a prompt.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Share {
    pub calls: u64,
    pub sent: u64,
    pub received: u64,
}

/// One user prompt and the totals of every request it led to.
#[derive(Debug, Clone, PartialEq)]
pub struct Prompt {
    /// `<session id>:<n>`; `<session id>:0` collects requests with no prompt.
    pub key: String,
    /// When the user sent it.
    pub ts: f64,
    /// Folder name of the working directory, never the path.
    pub project: String,
    pub calls: u64,
    pub sent: u64,
    pub received: u64,
    pub cache_read: u64,
    /// The largest single request's `sent`.
    pub peak_context: u64,
    /// Model id to calls, in the order first used.
    pub models: Vec<(String, u64)>,
    /// Every account that served one of its requests, in ledger order. More
    /// than one means a switch landed while it was being answered.
    pub accounts: Vec<(String, Share)>,
}

impl Prompt {
    /// The account that served its first request.
    pub fn account(&self) -> &str {
        self.accounts.first().map_or("?", |(account, _)| account)
    }
}

/// One account's totals over the window.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Totals {
    pub sent: u64,
    pub received: u64,
    pub calls: u64,
    /// Prompts it served at least one request of; a split prompt counts
    /// under each of its accounts.
    pub prompts: u64,
    pub cache_read: u64,
    /// The part of `calls` and `sent` that left within a minute after a
    /// switch.
    pub uncertain_calls: u64,
    pub uncertain_sent: u64,
}

/// The entry for `key`, added at the end when new. The report and `--json`
/// list accounts and models in the order they were first seen.
fn entry<'a, V: Default>(rows: &'a mut Vec<(String, V)>, key: &str) -> &'a mut V {
    let at = rows.iter().position(|(existing, _)| existing == key).unwrap_or_else(|| {
        rows.push((key.to_string(), V::default()));
        rows.len() - 1
    });
    &mut rows[at].1
}

// -- reading one record ---------------------------------------------------------------

/// Parse one transcript line into its record.
///
/// Claude Code can cut tool output in the middle of an emoji, which leaves
/// half of a UTF-16 pair (`\ud83d`) in the line. Python's json keeps such an
/// escape and serde_json refuses the whole line. No text is kept here, so
/// the escape is swapped for U+FFFD and the line read again, rather than
/// losing the record's token counts.
fn parse_record(line: &[u8]) -> Option<Object> {
    let value = match serde_json::from_slice::<Value>(line) {
        Ok(value) => value,
        Err(_) => serde_json::from_slice::<Value>(&replace_lone_surrogates(line)?).ok()?,
    };
    match value {
        Value::Object(record) => Some(record),
        _ => None,
    }
}

/// `line` with every unpaired `\uD800`..`\uDFFF` escape turned into
/// `\ufffd`, or `None` when it has none.
fn replace_lone_surrogates(line: &[u8]) -> Option<Vec<u8>> {
    let escape_at = |at: usize| -> Option<u32> {
        let escape = line.get(at..at + 6)?;
        if &escape[..2] != b"\\u" || !escape[2..].iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        u32::from_str_radix(std::str::from_utf8(&escape[2..]).ok()?, 16).ok()
    };
    let mut out = Vec::with_capacity(line.len());
    let mut replaced = false;
    let mut at = 0;
    while at < line.len() {
        if line[at] != b'\\' {
            out.push(line[at]);
            at += 1;
            continue;
        }
        let paired =
            matches!(escape_at(at), Some(0xD800..=0xDBFF)) && matches!(escape_at(at + 6), Some(0xDC00..=0xDFFF));
        let taken = match escape_at(at) {
            Some(_) if paired => 12,
            Some(0xD800..=0xDFFF) => {
                out.extend_from_slice(b"\\ufffd");
                replaced = true;
                at += 6;
                continue;
            }
            Some(_) => 6,
            // Any other escape: its backslash and the character it guards
            // go together, so that `\\u` is not read as the start of one.
            None => 2,
        };
        let end = (at + taken).min(line.len());
        out.extend_from_slice(&line[at..end]);
        at = end;
    }
    replaced.then_some(out)
}

/// Is this `"type": "user"` record something a person typed?
///
/// Claude Code also writes user records for what it injects itself
/// (`isMeta`), for a subagent's turns (`isSidechain`) and for a tool's
/// output on its way back to the model. What is left is a prompt if it has
/// any text or image. The content is looked at for that and nothing else.
fn is_user_prompt(record: &Object) -> bool {
    if record.get("isMeta").is_some_and(truthy) || record.get("isSidechain").is_some_and(truthy) {
        return false;
    }
    match record.get("message").and_then(|message| message.get("content")) {
        // Python's `str.strip`, which also counts U+001C..U+001F as blank.
        Some(Value::String(text)) => text.chars().any(|c| !(c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))),
        Some(Value::Array(blocks)) => {
            // A handful of blocks at most: two flags do the set's work.
            let (mut typed, mut tool) = (false, false);
            for block in blocks {
                match block.as_object().and_then(|block| block.get("type")).and_then(Value::as_str) {
                    Some("tool_result") => tool = true,
                    Some("text" | "image") => typed = true,
                    _ => {}
                }
            }
            !tool && typed
        }
        _ => false,
    }
}

/// A `usage` field as a token count. A missing or null field is zero;
/// anything else has to be a whole number that is not negative.
fn token_count(usage: &Object, field: &str) -> Option<u64> {
    match usage.get(field) {
        None | Some(Value::Null) => Some(0),
        // `-0` is a whole number too, and not below zero.
        Some(Value::Number(count)) => count.as_u64().or_else(|| count.as_i64().filter(|n| *n == 0).map(|_| 0)),
        Some(_) => None,
    }
}

/// What to show as a prompt's project: the working directory's folder name,
/// never the path, which contains the user name. The home directory itself
/// would show the user name as its "folder", so it is shown as `~`.
fn project_name(cwd: &str, home: &str) -> String {
    if cwd.is_empty() {
        return String::new();
    }
    let trimmed = cwd.trim_end_matches(['/', '\\']);
    let cwd = if trimmed.is_empty() { cwd } else { trimmed };
    if normalized_path(cwd) == normalized_path(home) {
        return "~".to_string();
    }
    let separators: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    cwd.rsplit(separators).next().unwrap_or("").to_string()
}

/// A path's components with `.`, `..` and doubled separators resolved, for
/// telling whether two spellings name the same folder. Case is folded where
/// the platform's file names ignore it.
fn normalized_path(path: &str) -> Vec<Cow<'_, str>> {
    let separators: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    let absolute = path.starts_with(separators);
    // Borrowed components: only the case folding Windows needs owns.
    let mut parts: Vec<Cow<'_, str>> = Vec::new();
    for part in path.split(separators) {
        match part {
            "" | "." => {}
            ".." if (!absolute && parts.is_empty()) || parts.last().is_some_and(|last| last.as_ref() == "..") => {
                parts.push(Cow::Borrowed(part))
            }
            ".." => {
                parts.pop();
            }
            _ => parts.push(if cfg!(windows) { Cow::Owned(part.to_lowercase()) } else { Cow::Borrowed(part) }),
        }
    }
    if absolute {
        parts.insert(0, Cow::Borrowed(""));
    }
    parts
}

// -- time -----------------------------------------------------------------------------

/// The number spelled by ASCII digits, or `None` for anything else.
fn digits(text: &[u8]) -> Option<u32> {
    if text.is_empty() || text.len() > 9 || !text.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(text.iter().fold(0, |n, digit| n * 10 + u32::from(digit - b'0')))
}

/// Unix time of a wall-clock reading with no zone, as Python's
/// `datetime.timestamp()` answers it: the earlier of the two moments when
/// the clocks were set back over it, and the old offset for a reading the
/// clocks skipped. The log's timestamps are local time without a zone, and
/// both tools have to place them at the same moment.
fn local_to_epoch(wall_clock: NaiveDateTime) -> i64 {
    let wall = wall_clock.and_utc().timestamp();
    // The wall-clock reading at Unix time `at`, as seconds.
    let local = |at: i64| -> i64 {
        let offset = DateTime::from_timestamp(at, 0)
            .map_or(0, |utc| Local.offset_from_utc_datetime(&utc.naive_utc()).fix().local_minus_utc());
        at + i64::from(offset)
    };
    let a = local(wall) - wall;
    let first = wall - a;
    let first_reads = local(first);
    let b = if first_reads == wall {
        // One answer. There is an earlier one if the clocks went back.
        let day_before = first - 86400;
        let b = local(day_before) - day_before;
        if a == b {
            return first;
        }
        b
    } else {
        first_reads - first
    };
    let second = wall - b;
    if local(second) == wall {
        second
    } else if first_reads == wall {
        first
    } else {
        first.max(second)
    }
}

/// `HH[:MM[:SS[.ffffff]]]`, with or without the colons, as
/// `[hours, minutes, seconds, microseconds]`. Digits past the sixth of a
/// fraction are dropped.
fn parse_clock(text: &[u8]) -> Option<[u32; 4]> {
    let mut parts = [0u32; 4];
    let mut at = 0;
    let mut colons = false;
    for (index, part) in parts.iter_mut().take(3).enumerate() {
        *part = digits(text.get(at..at + 2)?)?;
        at += 2;
        let next = text.get(at).copied();
        if index == 0 {
            colons = next == Some(b':');
        }
        let Some(next) = next else { break };
        if index == 2 {
            break;
        }
        if colons && next != b':' {
            return None;
        }
        at += usize::from(colons);
    }
    if at < text.len() {
        if text[at] != b'.' && text[at] != b',' {
            return None;
        }
        let fraction = &text[at + 1..];
        let kept = &fraction[..fraction.len().min(6)];
        parts[3] = digits(kept)? * 10u32.pow(6 - kept.len() as u32);
        if !fraction[kept.len()..].iter().all(u8::is_ascii_digit) {
            return None;
        }
    }
    Some(parts)
}

/// How long the date is at the start of an ISO 8601 date-time:
/// `YYYY-MM-DD`, `YYYYMMDD`, or a week date `YYYY-Www[-D]` / `YYYYWww[D]`.
fn iso_date_length(text: &[u8]) -> Option<usize> {
    let digit = |at: usize| text.get(at).is_some_and(u8::is_ascii_digit);
    Some(match (text.len(), *text.get(4)?, *text.get(5)?) {
        (..7, _, _) => return None,
        (7, _, _) => 7,
        (9, b'-', b'W') if text[8] == b'-' => return None,
        // After `YYYY-Www-D` a digit can only be the time. The day is then
        // taken as the separator, and the date is the week alone.
        (_, b'-', b'W') if text.get(8) == Some(&b'-') => 8 + 2 * usize::from(!digit(10)),
        (_, b'-', b'W') => 8,
        (_, b'-', _) => 10,
        (_, b'W', _) => match (7..text.len()).find(|at| !digit(*at)).unwrap_or(text.len()) {
            end @ ..9 => end,
            end => 7 + end % 2,
        },
        _ => 8,
    })
}

/// The date [`iso_date_length`] found the end of.
fn parse_iso_date(date: &[u8]) -> Option<NaiveDate> {
    let year = digits(date.get(..4)?)? as i32;
    let dashed = date.get(4) == Some(&b'-');
    let mut at = 4 + usize::from(dashed);
    let parsed = if date.get(at) == Some(&b'W') {
        let week = digits(date.get(at + 1..at + 3)?)?;
        at += 3;
        let mut day = 1;
        if date.len() > at {
            if (date[at] == b'-') != dashed {
                return None;
            }
            at += usize::from(dashed);
            day = digits(date.get(at..at + 1)?)?;
            at += 1;
        }
        let weekday = chrono::Weekday::try_from(u8::try_from(day.checked_sub(1)?).ok()?).ok()?;
        NaiveDate::from_isoywd_opt(year, week, weekday)?
    } else {
        let month = digits(date.get(at..at + 2)?)?;
        at += 2;
        if (date.get(at) == Some(&b'-')) != dashed {
            return None;
        }
        at += usize::from(dashed);
        let day = digits(date.get(at..at + 2)?)?;
        at += 2;
        NaiveDate::from_ymd_opt(year, month, day)?
    };
    // Python's years run from 1 to 9999.
    (at == date.len() && (1..=9999).contains(&year) && (1..=9999).contains(&parsed.year())).then_some(parsed)
}

/// Turn a transcript timestamp (`2026-11-24T14:15:02.123Z`) into Unix time.
/// A value without an offset is local time.
///
/// Claude Code writes the form above. The other ISO 8601 forms that
/// Python's `datetime.fromisoformat` documents are read as well, so that
/// both tools see the same records: any one character between date and
/// time, times cut short after the hour or minute or written without
/// colons, and offsets down to the second.
fn parse_iso_timestamp(value: Option<&Value>) -> Option<f64> {
    let raw = value?.as_str()?;
    // The form Claude Code writes ends in `Z` for UTC, and nearly every
    // record carries one of these stamps. Reading that form in place (as
    // `zulu`, a zero offset) avoids rebuilding the string with `+00:00`
    // spliced in; a `Z` anywhere else keeps the spliced spelling, so odd
    // inputs are still read exactly as before.
    let owned;
    let (text, zulu) = match raw.strip_suffix('Z') {
        Some(head) if !head.contains('Z') => (head, true),
        _ if !raw.contains('Z') => (raw, false),
        _ => {
            owned = raw.replace('Z', "+00:00");
            (owned.as_str(), false)
        }
    };
    let date_end = iso_date_length(text.as_bytes())?;
    let date = parse_iso_date(text.as_bytes().get(..date_end)?)?;
    if text.len() == date_end {
        return Some(local_to_epoch(date.and_hms_opt(0, 0, 0)?) as f64);
    }
    let mut rest = text.get(date_end..)?.chars();
    rest.next();
    let time = rest.as_str();
    let (clock, offset) = match time.find('-').or_else(|| time.find('+')) {
        Some(at) => (&time[..at], Some((&time[at..at + 1], &time[at + 1..]))),
        None => (time, None),
    };
    let [hour, minute, second, micros] = parse_clock(clock.as_bytes())?;
    let wall_clock = date.and_hms_opt(hour, minute, second)?;
    if zulu {
        // `Z` after an explicit offset never parsed under the spliced
        // spelling either (the offset text gains a `+00:00` tail).
        if offset.is_some() {
            return None;
        }
        return Some((wall_clock.and_utc().timestamp() * 1_000_000 + i64::from(micros)) as f64 / 1e6);
    }
    let Some((sign, offset)) = offset else {
        return Some(local_to_epoch(wall_clock) as f64 + f64::from(micros) / 1e6);
    };
    if matches!(offset.len(), 0 | 1 | 3) {
        return None;
    }
    let [hours, minutes, seconds, offset_micros] = parse_clock(offset.as_bytes())?;
    let offset = i64::from(hours * 3600 + minutes * 60 + seconds) * 1_000_000 + i64::from(offset_micros);
    if offset >= 86400 * 1_000_000 {
        return None;
    }
    let offset = if sign == "-" { -offset } else { offset };
    Some((wall_clock.and_utc().timestamp() * 1_000_000 + i64::from(micros) - offset) as f64 / 1e6)
}

/// A time in UTC to the second (`2026-12-17T09:15:02Z`), rounded the way
/// Python's `datetime.fromtimestamp` rounds: to the nearest microsecond
/// first.
fn utc_seconds(ts: f64) -> String {
    let whole = ts.floor();
    let carried = if ((ts - whole) * 1e6).round_ties_even() >= 1e6 { 1.0 } else { 0.0 };
    timefmt::iso_z(whole + carried)
}

// -- the switch log -------------------------------------------------------------------

enum LogLine {
    Switch(Switch),
    Renumber(f64),
}

/// Read one `claude-swap.log` line, which looks like
/// `2026-11-24 09:15:02,123 - INFO - Switched from account 1 to 2`.
/// Only switches and slot renumberings are of interest. Whatever follows
/// the part that is matched is ignored.
fn parse_log_line(line: &str) -> Option<LogLine> {
    let stamp = line.as_bytes().get(..19)?;
    let shaped = stamp.iter().zip(b"dddd-dd-dd dd:dd:dd").all(|(byte, shape)| match shape {
        b'd' => byte.is_ascii_digit(),
        _ => byte == shape,
    });
    if !shaped {
        return None;
    }
    let rest = line[19..].strip_prefix(',')?;
    let millis = &rest[..rest.bytes().take_while(u8::is_ascii_digit).count()];
    let rest = rest[millis.len()..].strip_prefix(" - ")?;
    let message = rest.trim_start_matches(|c: char| c.is_alphanumeric() || c == '_');
    if millis.is_empty() || message.len() == rest.len() {
        return None;
    }
    let message = message.strip_prefix(" - ")?;

    let leading_number = |text: &str| -> Option<usize> {
        Some(text.bytes().take_while(u8::is_ascii_digit).count()).filter(|length| *length > 0)
    };
    let renumber = RENUMBER_MESSAGES.iter().any(|prefix| message.starts_with(prefix));
    let slots = if renumber {
        None
    } else {
        let rest = message.strip_prefix("Switched from account ")?;
        let (from, rest) = rest.split_at(leading_number(rest)?);
        let rest = rest.strip_prefix(" to ")?;
        Some((from, &rest[..leading_number(rest)?]))
    };

    // Local time, no zone: the way both tools stamp the log.
    let date = parse_iso_date(&stamp[..10])?;
    let wall_clock = date.and_hms_opt(digits(&stamp[11..13])?, digits(&stamp[14..16])?, digits(&stamp[17..19])?)?;
    let ts = local_to_epoch(wall_clock) as f64 + millis.parse::<f64>().ok()? / 1000.0;
    Some(match slots {
        Some((from, to)) => LogLine::Switch(Switch { ts, from: from.to_string(), to: to.to_string() }),
        None => LogLine::Renumber(ts),
    })
}

// -- finding transcripts --------------------------------------------------------------

/// A transcript on disk and what one `stat` says about it.
struct Transcript {
    path: PathBuf,
    /// A sidechain transcript: `<session>/subagents/<x>.jsonl`.
    is_subagent: bool,
    session: String,
    ino: u64,
    size: u64,
    mtime: f64,
}

impl Transcript {
    fn stat(path: PathBuf) -> Option<Transcript> {
        let meta = fs::metadata(&path).ok()?;
        #[cfg(unix)]
        let (ino, mtime) = {
            use std::os::unix::fs::MetadataExt;
            (meta.ino(), meta.mtime() as f64 + 1e-9 * meta.mtime_nsec() as f64)
        };
        #[cfg(not(unix))]
        let (ino, mtime) = {
            let modified = meta.modified().ok().and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok());
            (0, modified.map_or(0.0, |since| since.as_secs_f64()))
        };
        let name = |dir: Option<&Path>| -> String {
            dir.and_then(Path::file_name).map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
        };
        let parent = path.parent();
        let is_subagent = name(parent) == "subagents";
        let session = if is_subagent {
            name(parent.and_then(Path::parent))
        } else {
            path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default()
        };
        Some(Transcript { is_subagent, session, ino, size: meta.len(), mtime, path })
    }

    /// Main transcripts before subagent transcripts, oldest first.
    ///
    /// A subagent's requests are charged to the parent session's latest
    /// prompt, which is read from the main transcript, so that one has to be
    /// read first. Oldest first so that a resumed or forked session's file,
    /// which copies an older session's records, is normally read after that
    /// session's own: the copies are then recognised by message id.
    fn scan_order(&self, other: &Transcript) -> Ordering {
        self.is_subagent
            .cmp(&other.is_subagent)
            .then(self.mtime.partial_cmp(&other.mtime).unwrap_or(Ordering::Equal))
            .then_with(|| self.path.as_os_str().as_encoded_bytes().cmp(other.path.as_os_str().as_encoded_bytes()))
    }
}

/// Every `*.jsonl` under `root`, at any depth, hidden files included.
/// Directories reached through a symlink are not entered, and one that
/// cannot be listed is passed over.
fn find_transcripts(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let bytes = name.as_encoded_bytes();
            let suffix = &bytes[bytes.len().saturating_sub(6)..];
            // File names ignore case on Windows.
            if suffix == b".jsonl" || (cfg!(windows) && suffix.eq_ignore_ascii_case(b".jsonl")) {
                found.push(dir.join(&name));
            }
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                pending.push(dir.join(&name));
            }
        }
    }
    found
}

/// The cache's name for a transcript: a hash of its path, never the path,
/// which holds the user name twice (the home directory, and the project
/// folder Claude Code names after the working directory).
fn file_key(path: &Path) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
    let mut key = String::with_capacity(16);
    for byte in &digest[..8] {
        key.push(HEX[usize::from(byte >> 4)] as char);
        key.push(HEX[usize::from(byte & 0xf)] as char);
    }
    key
}

/// What one transcript line adds to the ledger, with the line itself let go:
/// a record can hold megabytes of conversation, of which a handful of
/// numbers is wanted.
enum Item {
    /// A `session-owner` record naming an account.
    Owner { account: String, org: String },
    /// Any other record that matters, and its time when it has one.
    Record { ts: Option<f64>, kind: RecordKind },
}

enum RecordKind {
    /// Neither a user nor an assistant record: only its time can matter, as
    /// the transcript's first.
    Other,
    /// A user record. `typed_in` is its working directory when it starts a
    /// prompt: something a person typed, in a main transcript.
    User { typed_in: Option<String> },
    /// An assistant record, with its request when the model, message id and
    /// token counts are of the kind read here. One odd record must not stop
    /// the scan, so it is kept for its time alone.
    Assistant { reply: Option<Reply> },
}

struct Reply {
    model: String,
    msg_id: Option<String>,
    input: u64,
    cache_read: u64,
    cache_write: u64,
    output: u64,
}

/// The new whole lines of one transcript, reduced, and where they end.
struct Batch {
    end: u64,
    items: Vec<Item>,
}

/// Files handed to the readers at a time.
const PARSE_SLICE: usize = 256;

/// The request an assistant record stands for, if it is one.
fn reply_of(record: &Object) -> Option<Reply> {
    let message = record.get("message")?.as_object()?;
    let usage = message.get("usage")?.as_object()?;
    let model = message.get("model")?.as_str()?;
    let msg_id = match message.get("id") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) => Some(id.clone()),
        Some(_) => return None,
    };
    if model == SYNTHETIC_MODEL {
        return None;
    }
    Some(Reply {
        model: model.to_string(),
        msg_id,
        input: token_count(usage, "input_tokens")?,
        cache_read: token_count(usage, "cache_read_input_tokens")?,
        cache_write: token_count(usage, "cache_creation_input_tokens")?,
        output: token_count(usage, "output_tokens")?,
    })
}

/// Reduce one line. `first_known` says whether the transcript's first
/// timestamp has been seen, and is updated: until it has, every line is
/// parsed, whatever its type.
fn reduce_line(line: &[u8], is_subagent: bool, first_known: &mut bool) -> Option<Item> {
    // A cheap test before parsing: most lines are neither a user record nor
    // a reply with usage, and transcripts can be large.
    if *first_known && !may_matter(line) {
        return None;
    }
    let record = parse_record(line)?;
    let kind = record.get("type").and_then(Value::as_str);
    if kind == Some("session-owner") {
        let account = record.get("accountUuid").and_then(Value::as_str).filter(|id| !id.is_empty())?;
        let org = record.get("organizationUuid").and_then(Value::as_str).unwrap_or("");
        return Some(Item::Owner { account: account.to_string(), org: org.to_string() });
    }
    let ts = parse_iso_timestamp(record.get("timestamp"));
    let was_first = !*first_known && ts.is_some();
    *first_known |= ts.is_some();
    let kind = match (ts, kind) {
        (Some(_), Some("user")) => {
            // In a subagent transcript the user records are the parent
            // agent's instructions, so they never start a prompt.
            let typed_in = (!is_subagent && is_user_prompt(&record))
                .then(|| record.get("cwd").and_then(Value::as_str).unwrap_or("").to_string());
            RecordKind::User { typed_in }
        }
        (Some(_), Some("assistant")) => RecordKind::Assistant { reply: reply_of(&record) },
        // Kept only when it is where the transcript begins.
        _ if was_first => RecordKind::Other,
        _ => return None,
    };
    Some(Item::Record { ts, kind })
}

/// Read a transcript's new whole lines from `off` on. Claude Code may be
/// partway through writing the last line, which is left for the next scan.
/// One line is held at a time: a transcript can run to a gigabyte.
fn read_batch(transcript: &Transcript, off: u64, mut first_known: bool) -> io::Result<Batch> {
    let mut file = File::open(&transcript.path)?;
    file.seek(SeekFrom::Start(off))?;
    let mut reader = io::BufReader::with_capacity(1 << 20, file);
    let mut batch = Batch { end: off, items: Vec::new() };
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = io::BufRead::read_until(&mut reader, b'\n', &mut line)?;
        if read == 0 || line.last() != Some(&b'\n') {
            return Ok(batch);
        }
        batch.end += read as u64;
        // A lone carriage return ends a line too, as Python's splitlines
        // has it.
        for part in line[..line.len() - 1].split(|byte| *byte == b'\r') {
            batch.items.extend(reduce_line(part, transcript.is_subagent, &mut first_known));
        }
    }
}

/// [`read_batch`] for every file of a slice that has grown, on all cores.
/// The answers come back in the slice's order; `None` for a file with
/// nothing new.
fn read_batches(slice: &[(String, &Transcript, FileInfo)]) -> Vec<Option<io::Result<Batch>>> {
    let due: Vec<usize> = (0..slice.len()).filter(|i| slice[*i].1.size != slice[*i].2.off).collect();
    let mut batches: Vec<Option<io::Result<Batch>>> = slice.iter().map(|_| None).collect();
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get()).min(due.len());
    let next = std::sync::atomic::AtomicUsize::new(0);
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let (sender, next, due) = (sender.clone(), &next, &due);
            scope.spawn(move || {
                while let Some(&index) = due.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                    let (_, transcript, info) = &slice[index];
                    let _ = sender.send((index, read_batch(transcript, info.off, info.first.is_some())));
                }
            });
        }
    });
    drop(sender);
    for (index, batch) in receiver {
        batches[index] = Some(batch);
    }
    batches
}

/// Whether a line is worth parsing: it holds one of [`NEEDLES`]. All three
/// start with a quote, so one pass over the quotes finds any of them.
fn may_matter(line: &[u8]) -> bool {
    let mut rest = line;
    while let Some(quote) = rest.iter().position(|byte| *byte == b'"') {
        rest = &rest[quote..];
        if NEEDLES.iter().any(|needle| rest.starts_with(needle)) {
            return true;
        }
        rest = &rest[1..];
    }
    false
}

// -- the ledger -----------------------------------------------------------------------

/// Incremental reader of Claude Code transcripts.
#[derive(Default)]
pub struct Ledger {
    cache_path: PathBuf,
    log_path: PathBuf,
    projects_dir: PathBuf,
    /// The home directory, which is shown as `~` instead of by name.
    home: String,
    /// Per transcript, keyed by [`file_key`].
    files: BTreeMap<String, FileInfo>,
    requests: Vec<Request>,
    /// Message id to index in `requests`, so that a response seen again (a
    /// later content block, or a copy in another file) is not counted twice.
    by_msg_id: HashMap<String, usize>,
    prompts: BTreeMap<String, PromptMeta>,
    /// Session id to `(prompt time, prompt key)` sorted by time, for finding
    /// a subagent's parent prompt. Derived from `prompts`, never saved.
    session_prompts: HashMap<String, Vec<(f64, String)>>,
    sessions: BTreeMap<String, SessionMeta>,
    /// Every switch in the log, oldest first.
    switches: Vec<Switch>,
    /// Times of every logged slot renumbering (move, swap, remove), sorted.
    renumbers: Vec<f64>,
}

impl Ledger {
    /// The ledger for a data directory, loaded from its cache. Nothing is
    /// scanned until [`Ledger::refresh`].
    pub fn open(backup_root: &Path, config_home: &Path) -> Ledger {
        // The transcript path is hashed into the cache key, so it is spelled
        // the way the Python tool spells it: no `.` components and no
        // doubled or trailing separators.
        let config_home: PathBuf = config_home.components().filter(|part| !matches!(part, Component::CurDir)).collect();
        let mut ledger = Ledger {
            cache_path: backup_root.join("cache").join(CACHE_FILENAME),
            log_path: backup_root.join("claude-swap.log"),
            projects_dir: config_home.join("projects"),
            home: paths::home_dir().to_string_lossy().into_owned(),
            ..Ledger::default()
        };
        ledger.load_cache();
        ledger
    }

    // -- on-disk cache ----------------------------------------------------------------

    /// Load the previous run's ledger. Anything unreadable starts empty, and
    /// an entry of the wrong shape is dropped: a file or session dropped
    /// here is simply read again.
    fn load_cache(&mut self) {
        let Some(Value::Object(raw)) = fs::read(&self.cache_path).ok().and_then(|b| serde_json::from_slice(&b).ok())
        else {
            return;
        };
        if raw.get("version").and_then(Value::as_f64) != Some(f64::from(CACHE_VERSION)) {
            return;
        }
        let table = |key: &str| raw.get(key).and_then(Value::as_object).into_iter().flatten();
        self.files = table("files").filter_map(|(key, info)| Some((key.clone(), FileInfo::from_json(info)?))).collect();
        self.prompts = table("prompts")
            .filter_map(|(key, meta)| match meta.as_array()?.as_slice() {
                [ts, Value::String(session), Value::String(project)] => Some((
                    key.clone(),
                    PromptMeta { ts: ts.as_f64()?, session: session.clone(), project: project.clone() },
                )),
                _ => None,
            })
            .collect();
        self.sessions = table("sessions")
            .filter_map(|(key, meta)| match meta.as_array()?.as_slice() {
                [account @ (Value::Null | Value::String(_)), org @ (Value::Null | Value::String(_)), first_sent, begins] => {
                    let text = |value: &Value| value.as_str().map(str::to_string);
                    let meta = SessionMeta {
                        account: text(account),
                        org: text(org),
                        first_sent: first_sent.as_f64()?,
                        begins: begins.as_f64()?,
                    };
                    Some((key.clone(), meta))
                }
                _ => None,
            })
            .collect();
        self.requests = raw
            .get("requests")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Request::from_json)
            .collect();
        self.reindex();
    }

    /// Write the ledger atomically, readable by this user only. It is a
    /// cache: losing it means a rescan next time, so a failure is not
    /// reported.
    fn save_cache(&self) {
        let rows = |pairs: Vec<(&String, Value)>| -> Value {
            Value::Object(pairs.into_iter().map(|(key, value)| (key.clone(), value)).collect())
        };
        let data = json!({
            "version": CACHE_VERSION,
            "files": rows(self.files.iter().map(|(key, info)| (key, info.to_json())).collect()),
            "requests": self.requests.iter().map(Request::to_json).collect::<Vec<_>>(),
            "prompts": rows(self.prompts.iter().map(|(key, p)| (key, json!([p.ts, p.session, p.project]))).collect()),
            "sessions": rows(
                self.sessions.iter().map(|(key, s)| (key, json!([s.account, s.org, s.first_sent, s.begins]))).collect()
            ),
        });
        let text = ascii_json(data.to_string());
        let written = self
            .cache_path
            .parent()
            .map_or(Ok(()), fsutil::create_private_dir)
            .and_then(|_| fsutil::atomic_write(&self.cache_path, text.as_bytes(), false));
        if let Err(e) = written {
            log::debug(format!("token ledger save failed: {e}"));
        }
    }

    /// Rebuild the lookups derived from `requests` and `prompts`.
    fn reindex(&mut self) {
        self.by_msg_id = self
            .requests
            .iter()
            .enumerate()
            .filter_map(|(index, request)| Some((request.msg_id.clone().filter(|id| !id.is_empty())?, index)))
            .collect();
        self.session_prompts.clear();
        for (key, prompt) in &self.prompts {
            self.session_prompts.entry(prompt.session.clone()).or_default().push((prompt.ts, key.clone()));
        }
        for entries in self.session_prompts.values_mut() {
            entries.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
        }
    }

    // -- scanning ---------------------------------------------------------------------

    /// Read every transcript line written since the last scan, drop what has
    /// aged out, and save. Never fails: the counts are informational, so
    /// whatever cannot be read is passed over and tried again next time.
    pub fn refresh(&mut self, now: f64) {
        let cutoff = now - RETENTION_S;
        self.load_switches();
        if !self.projects_dir.is_dir() {
            // Claude Code never ran here. What the cache holds is still served.
            return;
        }
        let mut transcripts: Vec<Transcript> =
            find_transcripts(&self.projects_dir).into_iter().filter_map(Transcript::stat).collect();
        transcripts.sort_by(Transcript::scan_order);

        let mut changed = false;
        let mut seen: HashSet<String> = HashSet::new();
        let mut work: Vec<(String, &Transcript, FileInfo)> = Vec::new();
        for transcript in &transcripts {
            if transcript.mtime < cutoff {
                // Untouched for longer than history is kept. Not marked as
                // seen, so its entry is forgotten below.
                continue;
            }
            let key = file_key(&transcript.path);
            seen.insert(key.clone());
            // A new file, or another file now under this name (another
            // inode, or shorter than where the last read stopped), is read
            // from the start. What was counted from the old file stays
            // counted, and the message-id check keeps it from counting twice.
            let mut info = self
                .files
                .remove(&key)
                .filter(|info| info.ino == Some(transcript.ino) && transcript.size >= info.off)
                .unwrap_or_else(|| FileInfo::new(transcript.ino));
            // Kept so that the session's entry lives as long as its file
            // does (see `prune`).
            info.session = Some(transcript.session.clone());
            work.push((key, transcript, info));
        }
        // Reading and parsing is nearly all of the cost (a week of
        // transcripts can be gigabytes), and what a file's new lines hold
        // does not depend on any other file, so that part runs on every
        // core. What the lines mean does depend on the order: the first
        // file to mention a response counts it. So the reduced lines are
        // applied here, one file after another, in scan order. A slice of
        // files at a time bounds how many reduced lines wait in memory.
        for slice in work.chunks_mut(PARSE_SLICE) {
            let batches = read_batches(slice);
            for ((_, transcript, info), batch) in slice.iter_mut().zip(batches) {
                // A file that cannot be opened is tried again next time.
                if let Some(Ok(batch)) = batch {
                    self.apply_batch(transcript, info, batch);
                    changed = true;
                }
            }
        }
        for (key, _, info) in work {
            self.files.insert(key, info);
        }

        // Forget files that were deleted or have aged out.
        let tracked = self.files.len();
        self.files.retain(|key, _| seen.contains(key));
        changed |= self.files.len() != tracked;

        if changed {
            self.prune(cutoff);
            self.save_cache();
        }
    }

    /// Drop requests older than `cutoff`, prompts nothing refers to, and
    /// sessions with neither a request nor a tracked file.
    fn prune(&mut self, cutoff: f64) {
        self.requests.retain(|request| request.ts >= cutoff);
        let referenced: HashSet<&str> = self.requests.iter().filter_map(|r| r.prompt_key.as_deref()).collect();
        self.prompts.retain(|key, prompt| prompt.ts >= cutoff || referenced.contains(key.as_str()));
        let live: HashSet<&str> = self
            .requests
            .iter()
            .map(|request| request.session.as_str())
            .chain(self.files.values().filter_map(|info| info.session.as_deref()))
            .collect();
        self.sessions.retain(|session, _| live.contains(session.as_str()));
        self.reindex();
    }

    /// Record what the new lines of one transcript cost.
    fn apply_batch(&mut self, transcript: &Transcript, info: &mut FileInfo, batch: Batch) {
        info.off = batch.end;
        for item in batch.items {
            let (ts, kind) = match item {
                Item::Owner { account, org } => {
                    // Carries no timestamp, and triggers no request.
                    self.record_owner(account, org, transcript, info);
                    continue;
                }
                Item::Record { ts, kind } => (ts, kind),
            };
            if info.first.is_none() {
                info.first = ts;
            }
            let Some(ts) = ts else { continue };
            match kind {
                RecordKind::Other => continue,
                RecordKind::User { typed_in: Some(cwd) } => self.record_prompt(&cwd, ts, transcript, info),
                RecordKind::User { typed_in: None } => {}
                RecordKind::Assistant { reply: Some(reply) } => self.record_request(reply, ts, transcript, info),
                RecordKind::Assistant { reply: None } => {}
            }
            // Whatever this record was (a prompt, a tool result, a reply,
            // even one that was not counted), the next new request was
            // triggered no earlier than now.
            info.prev = Some(ts);
        }
    }

    /// Note which login this transcript says it runs under. The file
    /// remembers its latest owner record for the session's first request to
    /// take, and a session whose entry was made before any owner record was
    /// read takes this one. Only the two ids are kept, never an email.
    fn record_owner(&mut self, account: String, org: String, transcript: &Transcript, info: &mut FileInfo) {
        if let Some(meta) = self.sessions.get_mut(&transcript.session).filter(|meta| meta.account.is_none()) {
            meta.account = Some(account.clone());
            meta.org = Some(org.clone());
        }
        info.owner = Some((account, org));
    }

    /// Start a new prompt: a user record that is something a person typed,
    /// in the working directory `cwd`.
    fn record_prompt(&mut self, cwd: &str, ts: f64, transcript: &Transcript, info: &mut FileInfo) {
        info.n += 1;
        let key = format!("{}:{}", transcript.session, info.n);
        info.last = Some(key.clone());
        let project = project_name(cwd, &self.home);
        self.prompts.insert(key.clone(), PromptMeta { ts, session: transcript.session.clone(), project });
        let entries = self.session_prompts.entry(transcript.session.clone()).or_default();
        let at = entries.partition_point(|(time, existing)| (*time, existing.as_str()) <= (ts, key.as_str()));
        entries.insert(at, (ts, key));
    }

    /// Add the API request behind an assistant record.
    fn record_request(&mut self, reply: Reply, ts: f64, transcript: &Transcript, info: &mut FileInfo) {
        let Reply { model, msg_id, input, cache_read, cache_write, output } = reply;
        let counted_id = msg_id.as_deref().filter(|id| !id.is_empty());
        if let Some(index) = counted_id.and_then(|id| self.by_msg_id.get(id).copied()) {
            // Seen before: a later content block of the same response, or a
            // copy in a resumed or forked session's file. The blocks
            // normally repeat the same usage, but the response may still
            // have been growing when the earlier one was written.
            let counted = &mut self.requests[index];
            counted.output = counted.output.max(output);
            return;
        }

        // The send time decides which account paid.
        let sent_ts = info.prev.filter(|trigger| (0.0..=MAX_REQUEST_S).contains(&(ts - trigger))).unwrap_or(ts);
        let prompt_key = if transcript.is_subagent {
            // A subagent's file has no prompts of its own: its requests go
            // to the parent session's latest prompt at that time.
            self.prompt_before(&transcript.session, ts)
        } else {
            info.last.clone()
        };
        if !self.sessions.contains_key(&transcript.session) {
            // The session's first request counted here: its start, and the
            // login its file had named by then. Copies of an older
            // session's records were caught above, so they do not move the
            // start back.
            let (account, org) = info.owner.clone().unzip();
            let begins = info.first.unwrap_or(sent_ts);
            self.sessions.insert(transcript.session.clone(), SessionMeta { account, org, first_sent: sent_ts, begins });
        }
        if let Some(id) = counted_id {
            self.by_msg_id.insert(id.to_string(), self.requests.len());
        }
        self.requests.push(Request {
            ts,
            sent_ts,
            session: transcript.session.clone(),
            prompt_key,
            model: Some(model),
            msg_id,
            input,
            cache_read,
            cache_write,
            output,
        });
    }

    /// Key of the latest prompt in `session` sent at or before `ts`.
    fn prompt_before(&self, session: &str, ts: f64) -> Option<String> {
        let entries = self.session_prompts.get(session)?;
        let after = entries.partition_point(|(time, _)| *time <= ts);
        Some(entries.get(after.checked_sub(1)?)?.1.clone())
    }

    /// Re-read every switch and renumbering from `claude-swap.log` and its
    /// rotated copies, oldest file first, so that switches older than the
    /// current file still credit requests from that time.
    fn load_switches(&mut self) {
        self.switches.clear();
        self.renumbers.clear();
        let rotated = |n: u32| {
            let mut name = self.log_path.as_os_str().to_owned();
            name.push(format!(".{n}"));
            PathBuf::from(name)
        };
        for file in (1..=LOG_BACKUPS).rev().map(rotated).chain([self.log_path.clone()]) {
            let Ok(bytes) = fs::read(&file) else { continue };
            for line in String::from_utf8_lossy(&bytes).split(['\n', '\r']) {
                match parse_log_line(line) {
                    Some(LogLine::Switch(switch)) => self.switches.push(switch),
                    Some(LogLine::Renumber(ts)) => self.renumbers.push(ts),
                    None => {}
                }
            }
        }
        // Normally in order already. Sorting guards against a clock change.
        self.switches.sort_by(|a, b| {
            a.ts.partial_cmp(&b.ts).unwrap_or(Ordering::Equal).then_with(|| (&a.from, &a.to).cmp(&(&b.from, &b.to)))
        });
        self.renumbers.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    }

    // -- attribution ------------------------------------------------------------------

    /// How many switches happened at or before `ts`.
    fn switches_until(&self, ts: f64) -> usize {
        self.switches.partition_point(|switch| switch.ts <= ts)
    }

    /// Which slot was active at `ts`? Before the first logged switch it is
    /// that switch's *from* account. With no switch logged it is `current`.
    fn account_at<'a>(&'a self, ts: f64, current: Option<&'a str>) -> Option<&'a str> {
        match self.switches_until(ts) {
            _ if self.switches.is_empty() => current,
            0 => Some(&self.switches[0].from),
            count => Some(&self.switches[count - 1].to),
        }
    }

    /// Was `ts` within [`UNCERTAIN_AFTER_SWITCH_S`] after a switch? A
    /// request sent then may still have used the old login.
    fn just_after_switch(&self, ts: f64) -> bool {
        let count = self.switches_until(ts);
        count > 0 && ts - self.switches[count - 1].ts < UNCERTAIN_AFTER_SWITCH_S
    }

    /// Is [`Ledger::account_at`]'s answer for `ts` in today's slot numbers?
    ///
    /// A switch line speaks in the slot numbers of its day. The answer for
    /// `ts` is taken from one switch, so it is in today's numbers only if no
    /// move, swap or remove was logged since that switch. With no switch
    /// logged the answer is the current account, which always is.
    fn in_todays_slot_numbers(&self, ts: f64) -> bool {
        let (Some(last_renumber), false) = (self.renumbers.last(), self.switches.is_empty()) else { return true };
        let answered_by = &self.switches[self.switches_until(ts).saturating_sub(1)];
        *last_renumber < answered_by.ts
    }

    /// Session id to slot, for every session that ran on its own login.
    ///
    /// A session whose owner is a stored account, but not the one active
    /// when its transcript begins nor when its first request was sent, ran
    /// in a `cswap run` profile. Both times are checked because each alone
    /// misleads: a resumed transcript begins with records copied from an
    /// older session, and a default-login session can be opened just before
    /// a switch and send its first request after it.
    fn own_login_sessions<'a>(&'a self, current: Option<&'a str>, logins: &'a Logins) -> HashMap<&'a str, &'a str> {
        let mut pinned = HashMap::new();
        if logins.is_empty() {
            return pinned;
        }
        // The same account in two organisations is two slots, so the account
        // id alone names a slot only when it names one.
        let mut by_account: HashMap<&str, Option<&str>> = HashMap::new();
        for ((account, _), slot) in logins {
            by_account.entry(account.as_str()).and_modify(|only| *only = None).or_insert(Some(slot.as_str()));
        }
        for (session, meta) in &self.sessions {
            let Some(account) = meta.account.as_deref().filter(|account| !account.is_empty()) else { continue };
            if !self.in_todays_slot_numbers(meta.first_sent.min(meta.begins)) {
                // The log names the account active at the session's start by
                // an older number, which cannot be compared with the owner's
                // slot of today: credited by time.
                continue;
            }
            let stored = |org: &str| logins.get(&(account.to_string(), org.to_string())).map(String::as_str);
            let owner_slot = match meta.org.as_deref().filter(|org| !org.is_empty()) {
                // An organisation on both sides must match: another one is
                // another plan. A login stored without one matches any.
                Some(org) => stored(org).or_else(|| stored("")),
                None => by_account.get(account).copied().flatten(),
            };
            // Not a stored account: credited by time.
            let Some(owner_slot) = owner_slot else { continue };
            if self.account_at(meta.begins, current) != Some(owner_slot)
                && self.account_at(meta.first_sent, current) != Some(owner_slot)
            {
                pinned.insert(session.as_str(), owner_slot);
            }
        }
        pinned
    }

    /// The account that paid for `request`, `"?"` when unknown.
    fn account_for<'a>(
        &'a self,
        request: &Request,
        current: Option<&'a str>,
        pinned: &HashMap<&'a str, &'a str>,
    ) -> &'a str {
        match pinned.get(request.session.as_str()) {
            Some(slot) => slot,
            None => self.account_at(request.sent_ts, current).filter(|slot| !slot.is_empty()).unwrap_or("?"),
        }
    }

    // -- queries ----------------------------------------------------------------------

    /// Every prompt with a request at or after `since`, oldest first.
    ///
    /// `current` is the active slot, used to credit requests when the log
    /// has no switches. `logins` lets `cswap run` sessions be credited to
    /// their own account.
    pub fn prompts(&self, since: f64, current: Option<&str>, logins: &Logins) -> Vec<Prompt> {
        let pinned = self.own_login_sessions(current, logins);
        let mut prompts: Vec<Prompt> = Vec::new();
        let mut by_key: HashMap<String, usize> = HashMap::new();
        for request in &self.requests {
            if request.ts < since {
                continue;
            }
            // A request before the session's first recognised prompt (a
            // transcript first read mid-session, say) collects under ":0".
            // Requests under one prompt share its key: look it up borrowed
            // and only own a copy the first time the prompt is seen.
            let fallback;
            let key: &str = match request.prompt_key.as_deref().filter(|key| !key.is_empty()) {
                Some(key) => key,
                None => {
                    fallback = format!("{}:0", request.session);
                    &fallback
                }
            };
            let at = match by_key.get(key) {
                Some(&at) => at,
                None => {
                    let (ts, project) = match self.prompts.get(key) {
                        Some(prompt) => (prompt.ts, prompt.project.clone()),
                        None => (request.ts, String::new()),
                    };
                    prompts.push(Prompt {
                        key: key.to_string(),
                        ts,
                        project,
                        calls: 0,
                        sent: 0,
                        received: 0,
                        cache_read: 0,
                        peak_context: 0,
                        models: Vec::new(),
                        accounts: Vec::new(),
                    });
                    let at = prompts.len() - 1;
                    by_key.insert(key.to_string(), at);
                    at
                }
            };
            let prompt = &mut prompts[at];
            let share = entry(&mut prompt.accounts, self.account_for(request, current, &pinned));
            share.calls += 1;
            share.sent += request.sent();
            share.received += request.output;
            prompt.calls += 1;
            prompt.sent += request.sent();
            prompt.received += request.output;
            prompt.cache_read += request.cache_read;
            prompt.peak_context = prompt.peak_context.max(request.sent());
            *entry(&mut prompt.models, request.model.as_deref().filter(|model| !model.is_empty()).unwrap_or("?")) += 1;
        }
        prompts.sort_by(|a, b| a.ts.partial_cmp(&b.ts).unwrap_or(Ordering::Equal));
        prompts
    }

    /// Per-slot totals since `since`, in the order the slots were first seen.
    ///
    /// Summed request by request, so a prompt that a switch split puts each
    /// request's tokens on the account that paid for it. Requests with no
    /// known account are listed under `"?"`. Requests of a session on its
    /// own login are never uncertain: no switch is involved.
    pub fn totals(&self, since: f64, current: Option<&str>, logins: &Logins) -> Vec<(String, Totals)> {
        let pinned = self.own_login_sessions(current, logins);
        let mut rows: Vec<(String, Totals)> = Vec::new();
        let mut prompts_seen: HashMap<&str, HashSet<String>> = HashMap::new();
        for request in &self.requests {
            if request.ts < since {
                continue;
            }
            let account = self.account_for(request, current, &pinned);
            let row = entry(&mut rows, account);
            row.sent += request.sent();
            row.received += request.output;
            row.calls += 1;
            row.cache_read += request.cache_read;
            if !pinned.contains_key(request.session.as_str()) && self.just_after_switch(request.sent_ts) {
                row.uncertain_calls += 1;
                row.uncertain_sent += request.sent();
            }
            let fallback;
            let key: &str = match request.prompt_key.as_deref().filter(|key| !key.is_empty()) {
                Some(key) => key,
                None => {
                    fallback = format!("{}:0", request.session);
                    &fallback
                }
            };
            let seen = prompts_seen.entry(account).or_default();
            if !seen.contains(key) {
                seen.insert(key.to_string());
            }
        }
        for (account, row) in &mut rows {
            row.prompts = prompts_seen.get(account.as_str()).map_or(0, |keys| keys.len() as u64);
        }
        rows
    }
}

// -- output ---------------------------------------------------------------------------

/// Short token count: `1234567` is `1.2M`, `45200` is `45.2k`, `812` is `812`.
fn human(count: u64) -> String {
    let count = count as f64;
    if count >= 1e6 {
        format!("{:.1}M", count / 1e6)
    } else if count >= 1e3 {
        format!("{:.1}k", count / 1e3)
    } else {
        format!("{count:.0}")
    }
}

/// Short model name for the table: `claude-opus-5-5` is `opus 5.5`.
fn short_model(model: &str) -> String {
    if model.is_empty() {
        return "?".to_string();
    }
    let name = model.strip_prefix("claude-").unwrap_or(model);
    let numeric = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let version = name.rsplit_once('-').and_then(|(head, minor)| {
        let (family, major) = head.rsplit_once('-')?;
        (numeric(major) && numeric(minor)).then(|| format!("{family} {major}.{minor}"))
    });
    version.unwrap_or_else(|| name.to_string())
}

/// C's `%g`: six significant digits, trailing zeros removed (`24`, `0.1`,
/// `1.5`, `192`).
fn general(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    let trimmed = |text: &str| -> String {
        if text.contains('.') {
            text.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            text.to_string()
        }
    };
    let scientific = format!("{value:.5e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    if (-4..6).contains(&exponent) {
        trimmed(&format!("{value:.*}", (5 - exponent) as usize))
    } else {
        format!("{}e{}{:02}", trimmed(mantissa), if exponent < 0 { '-' } else { '+' }, exponent.abs())
    }
}

/// Spell every character past `~` as `\uXXXX`, the way Python's json does,
/// so both tools write the same bytes. Only string contents can hold one.
fn ascii_json(text: String) -> String {
    if text.bytes().all(|byte| byte < 0x7f) {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    let mut units = [0u16; 2];
    for c in text.chars() {
        if (c as u32) < 0x7f {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// The `cswap tokens --json` document. Field names are a contract: fields
/// are added, never renamed.
fn json_document(hours: f64, totals: &[(String, Totals)], prompts: &[Prompt]) -> String {
    let totals: Object = totals
        .iter()
        .map(|(slot, row)| {
            let row = json!({
                "sent": row.sent,
                "received": row.received,
                "calls": row.calls,
                "prompts": row.prompts,
                "cacheRead": row.cache_read,
                "uncertainCalls": row.uncertain_calls,
                "uncertainSent": row.uncertain_sent,
            });
            (slot.clone(), row)
        })
        .collect();
    let prompts: Vec<Value> = prompts
        .iter()
        .map(|prompt| {
            let accounts: Object = prompt
                .accounts
                .iter()
                .map(|(slot, share)| {
                    (slot.clone(), json!({"calls": share.calls, "sent": share.sent, "received": share.received}))
                })
                .collect();
            let models: Object = prompt.models.iter().map(|(model, calls)| (model.clone(), json!(calls))).collect();
            json!({
                "ts": utc_seconds(prompt.ts),
                "account": prompt.account(),
                "accounts": accounts,
                "project": prompt.project,
                "calls": prompt.calls,
                "sent": prompt.sent,
                "received": prompt.received,
                "cacheRead": prompt.cache_read,
                "peakContext": prompt.peak_context,
                "models": models,
            })
        })
        .collect();
    let document = json!({
        "schemaVersion": 1,
        "hours": hours,
        // The counts are read from the transcripts. Which account each
        // request is credited to is estimated from the switch log, so it
        // may not match the server's usage figures.
        "accountsEstimated": true,
        "totals": totals,
        "prompts": prompts,
    });
    let text = ascii_json(jsonio::to_pretty(&document));
    if hours.is_nan() {
        // JSON has no NaN. The Python tool prints the bare word.
        return text.replacen("\"hours\": null", "\"hours\": NaN", 1);
    }
    text
}

fn totals_row(slot: &str, row: &Totals) -> String {
    // The share of sent tokens served from the prompt cache: high is cheap,
    // and a drop after a switch is the cost of starting cold.
    let cache_hit = if row.sent == 0 { 0.0 } else { row.cache_read as f64 / row.sent as f64 * 100.0 };
    format!(
        "  #{slot:<7} {:>9} {:>9} {:>8} {:>6} {cache_hit:>8.0}%",
        human(row.sent),
        human(row.received),
        row.prompts,
        row.calls
    )
}

fn prompt_row(prompt: &Prompt) -> String {
    let when = DateTime::from_timestamp(prompt.ts.floor() as i64, 0)
        .map(|at| at.with_timezone(&Local).format("%m-%d %H:%M").to_string())
        .unwrap_or_default();
    // A prompt that a switch split shows every account that paid for it, in
    // order ("1>2"). The totals already put each request on the right one.
    let accounts: Vec<&str> = prompt.accounts.iter().map(|(slot, _)| slot.as_str()).collect();
    let models: Vec<String> = prompt.models.iter().map(|(model, _)| short_model(model)).collect();
    let cut = |text: &str, width: usize| -> String { text.chars().take(width).collect() };
    format!(
        "  {when:<11} #{:<5} {:<16} {:<10} {:>5} {:>8} {:>7} {:>8}",
        accounts.join(">"),
        cut(&prompt.project, 16),
        cut(&models.join(","), 10),
        prompt.calls,
        human(prompt.sent),
        human(prompt.received),
        human(prompt.peak_context)
    )
}

/// The report as two tables: totals per account, then the listed prompts.
fn report(hours: f64, totals: &[(String, Totals)], prompts: &[Prompt]) -> Vec<String> {
    let mut lines = vec![
        format!(
            "Tokens from this computer's Claude Code logs, last {}h \
             (sent = input + cache read + cache write; received = output)",
            general(hours)
        ),
        dimmed(
            "Per-account figures are an estimate: each request is credited from cswap's switch log, \
             and the server's usage reading wins where they disagree.",
        ),
        format!(
            "  {:<8} {:>9} {:>9} {:>8} {:>6} {:>9}",
            "account", "sent", "received", "prompts", "calls", "cache hit"
        ),
    ];
    let mut sorted: Vec<&(String, Totals)> = totals.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    lines.extend(sorted.iter().map(|(slot, row)| totals_row(slot, row)));

    if !prompts.is_empty() {
        // One row per prompt, oldest first. "peak ctx" is the largest
        // single request: how big the conversation got while answering it.
        lines.push(String::new());
        lines.push(format!(
            "  {:<11} {:<6} {:<16} {:<10} {:>5} {:>8} {:>7} {:>8}",
            "time", "acct", "project", "model", "calls", "sent", "recv", "peak ctx"
        ));
        lines.extend(prompts.iter().map(prompt_row));
    }

    // How much of the above rests on Claude Code adopting a switch at once.
    let uncertain_calls: u64 = totals.iter().map(|(_, row)| row.uncertain_calls).sum();
    if uncertain_calls > 0 {
        let uncertain_sent: u64 = totals.iter().map(|(_, row)| row.uncertain_sent).sum();
        lines.push(dimmed(&format!(
            "{uncertain_calls} calls ({} sent) left within {}s after a switch. They are credited to the new \
             account, assuming Claude Code picked up the new login at once.",
            human(uncertain_sent),
            general(UNCERTAIN_AFTER_SWITCH_S)
        )));
    }
    if prompts.iter().any(|prompt| prompt.accounts.len() > 1) {
        lines.push(dimmed(
            "acct \"1>2\": a switch happened while that prompt was being answered; \
             each request is credited to the account it was sent on.",
        ));
    }
    lines.push(dimmed("Only this computer is visible; claude.ai or other machines on the same accounts are not."));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2025-06-19 12:00:00 UTC. In the past, so that the test files (which
    /// carry the real clock's time) are never older than the history kept.
    /// And far from any daylight-saving change, so that a local log stamp
    /// reads back as one moment in whatever zone the tests run.
    const BASE: f64 = 1_750_334_400.0;
    /// The moment the tests scan at.
    const NOW: f64 = BASE + 5000.0;

    /// A data directory and a Claude Code config home, both temporary.
    struct Env {
        _dir: tempfile::TempDir,
        backup: PathBuf,
        config: PathBuf,
        project: PathBuf,
    }

    fn env() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let (backup, config) = (dir.path().join("cswap"), dir.path().join("claude"));
        let project = config.join("projects").join("-home-x-myproject");
        fs::create_dir_all(&backup).unwrap();
        fs::create_dir_all(&project).unwrap();
        Env { _dir: dir, backup, config, project }
    }

    impl Env {
        /// The ledger as a new process would see it: cache, then a scan.
        fn ledger(&self) -> Ledger {
            let mut ledger = self.cached();
            ledger.refresh(NOW);
            ledger
        }

        /// The ledger from the cache alone.
        fn cached(&self) -> Ledger {
            Ledger::open(&self.backup, &self.config)
        }

        fn cache_path(&self) -> PathBuf {
            self.backup.join("cache").join(CACHE_FILENAME)
        }

        fn cache(&self) -> String {
            fs::read_to_string(self.cache_path()).unwrap()
        }

        fn write_cache(&self, document: Value) {
            fs::create_dir_all(self.backup.join("cache")).unwrap();
            fs::write(self.cache_path(), document.to_string()).unwrap();
        }

        fn log(&self, lines: &[String]) {
            fs::write(self.backup.join("claude-swap.log"), lines.concat()).unwrap();
        }

        fn subagents(&self, session: &str) -> PathBuf {
            let dir = self.project.join(session).join("subagents");
            fs::create_dir_all(&dir).unwrap();
            dir
        }
    }

    fn iso(ts: f64) -> String {
        let at = DateTime::from_timestamp_millis((ts * 1000.0).round() as i64).unwrap();
        at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
    }

    fn user(ts: f64, text: &str) -> Value {
        json!({
            "type": "user", "timestamp": iso(ts), "cwd": "/home/x/myproject",
            "message": {"role": "user", "content": text},
        })
    }

    /// A reply with usage `[input, cache read, cache write, output]`.
    fn reply(ts: f64, id: &str, [input, cache_read, cache_write, output]: [u64; 4]) -> Value {
        json!({
            "type": "assistant", "timestamp": iso(ts),
            "message": {
                "id": id, "model": "claude-opus-5-5",
                "content": [{"type": "text", "text": "secret reply"}],
                "usage": {
                    "input_tokens": input, "cache_read_input_tokens": cache_read,
                    "cache_creation_input_tokens": cache_write, "output_tokens": output,
                },
            },
        })
    }

    /// A user record that carries a tool's output back to the model. Not a
    /// prompt, but it is what triggers the next request.
    fn tool_result(ts: f64) -> Value {
        json!({
            "type": "user", "timestamp": iso(ts),
            "message": {"role": "user", "content": [{"type": "tool_result", "content": "x"}]},
        })
    }

    /// The `session-owner` record Claude Code writes. It has no timestamp.
    fn owner(account: &str, org: &str) -> Value {
        json!({"type": "session-owner", "accountUuid": account, "organizationUuid": org, "via": "login"})
    }

    fn lines(records: &[Value]) -> String {
        records.iter().map(|record| format!("{record}\n")).collect()
    }

    fn write(path: &Path, records: &[Value]) {
        fs::write(path, lines(records)).unwrap();
    }

    /// Make `path` look older than files written after it, whatever the
    /// filesystem's timestamp granularity: scan order is by mtime, and two
    /// files written back to back can share one timestamp on Linux.
    fn backdate(path: &Path, seconds: u64) {
        let at = std::time::SystemTime::now() - std::time::Duration::from_secs(seconds);
        fs::File::options().write(true).open(path).unwrap().set_modified(at).unwrap();
    }

    fn append(path: &Path, text: &str) {
        use std::io::Write;
        fs::OpenOptions::new().append(true).open(path).unwrap().write_all(text.as_bytes()).unwrap();
    }

    /// One log line, stamped the way `log.rs` stamps it: local time, ms.
    fn log_line(ts: f64, message: &str) -> String {
        let at = Local.timestamp_millis_opt((ts * 1000.0).round() as i64).unwrap();
        format!("{} - INFO - {message}\n", at.format("%Y-%m-%d %H:%M:%S,%3f"))
    }

    fn switch_line(ts: f64, from: &str, to: &str) -> String {
        log_line(ts, &format!("Switched from account {from} to {to}"))
    }

    fn logins(entries: &[(&str, &str, &str)]) -> Logins {
        entries.iter().map(|(account, org, slot)| ((account.to_string(), org.to_string()), slot.to_string())).collect()
    }

    /// Accounts 1 and 2 of one organisation.
    fn two_logins() -> Logins {
        logins(&[("acct-1", "org-1", "1"), ("acct-2", "org-1", "2")])
    }

    /// `(slot, calls)` per account, sorted by slot.
    fn calls(totals: &[(String, Totals)]) -> Vec<(&str, u64)> {
        let mut rows: Vec<(&str, u64)> = totals.iter().map(|(slot, row)| (slot.as_str(), row.calls)).collect();
        rows.sort();
        rows
    }

    fn nobody() -> Logins {
        Logins::new()
    }

    // -- formatting -------------------------------------------------------------------

    #[test]
    fn human_counts() {
        for (count, text) in [
            (0, "0"),
            (812, "812"),
            (999, "999"),
            (1000, "1.0k"),
            (45_200, "45.2k"),
            // No rollover into the next unit.
            (999_960, "1000.0k"),
            (1_000_000, "1.0M"),
            (1_234_567, "1.2M"),
        ] {
            assert_eq!(human(count), text);
        }
    }

    #[test]
    fn short_model_names() {
        for (model, short) in [
            ("claude-opus-5-5", "opus 5.5"),
            ("claude-haiku-4-5", "haiku 4.5"),
            ("claude-fable-5-2", "fable 5.2"),
            // Only the last two parts are read as a version.
            ("claude-sonnet-4-5-20250929", "sonnet-4 5.20250929"),
            ("a-1-2-3", "a-1 2.3"),
            ("claude-3-5-sonnet", "3-5-sonnet"),
            ("claude-5-5", "5-5"),
            ("opus", "opus"),
            ("gpt-4", "gpt-4"),
            ("", "?"),
        ] {
            assert_eq!(short_model(model), short, "{model}");
        }
    }

    #[test]
    fn hours_are_printed_like_percent_g() {
        for (value, text) in [
            (24.0, "24"),
            (0.1, "0.1"),
            (1.5, "1.5"),
            (192.0, "192"),
            (60.0, "60"),
            (0.25, "0.25"),
            (33.333333333, "33.3333"),
            (123456.7, "123457"),
            (100000.0, "100000"),
            (1e6, "1e+06"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (0.0, "0"),
        ] {
            assert_eq!(general(value), text);
        }
        assert_eq!(general(f64::NAN), "nan");
    }

    #[test]
    fn hours_are_clamped_and_nan_passes_through() {
        assert_eq!(clamp_hours(24.0), 24.0);
        assert_eq!(clamp_hours(0.0), 0.1);
        assert_eq!(clamp_hours(-5.0), 0.1);
        assert_eq!(clamp_hours(1e9), 192.0);
        assert_eq!(clamp_hours(f64::INFINITY), 192.0);
        assert!(clamp_hours(f64::NAN).is_nan());
    }

    #[test]
    fn report_rows_have_the_documented_columns() {
        let row = Totals {
            sent: 4_800_000,
            received: 61_200,
            calls: 212,
            prompts: 14,
            cache_read: 4_512_000,
            ..Totals::default()
        };
        assert_eq!(totals_row("1", &row), "  #1            4.8M     61.2k       14    212       94%");
        // Nothing sent is 0%, not a division by zero.
        assert_eq!(totals_row("?", &Totals::default()), "  #?               0         0        0      0        0%");
        // Halves round to the even digit, as Python's formatting does.
        for (cache_read, percent) in [(1, "0%"), (3, "2%"), (5, "2%"), (7, "4%")] {
            let row = Totals { sent: 200, cache_read, ..Totals::default() };
            assert!(totals_row("1", &row).ends_with(&format!("       {percent}")), "{cache_read}");
        }

        let at = Local.with_ymd_and_hms(2025, 6, 19, 9, 15, 42).unwrap().timestamp() as f64;
        let share = |calls| Share { calls, sent: 0, received: 0 };
        let prompt = Prompt {
            key: "s:1".into(),
            ts: at + 0.9,
            project: "client-app-frontend-monorepo".into(),
            calls: 23,
            sent: 2_105_000,
            received: 15_820,
            cache_read: 1_990_000,
            peak_context: 148_900,
            models: vec![("claude-opus-5-5".into(), 20), ("claude-haiku-4-5".into(), 3)],
            accounts: vec![("1".into(), share(20)), ("2".into(), share(3))],
        };
        assert_eq!(
            prompt_row(&prompt),
            "  06-19 09:15 #1>2   client-app-front opus 5.5,h    23     2.1M   15.8k   148.9k"
        );
        // Cut by characters, not bytes; an empty project leaves its column blank.
        let wide = Prompt {
            project: "проект-с-длинным-именем".into(),
            accounts: vec![("10".into(), share(1))],
            ..prompt.clone()
        };
        assert_eq!(
            prompt_row(&wide),
            "  06-19 09:15 #10    проект-с-длинным opus 5.5,h    23     2.1M   15.8k   148.9k"
        );
        let bare = Prompt { project: String::new(), models: vec![("claude-fable-5-2".into(), 4)], ..prompt };
        assert_eq!(
            prompt_row(&bare),
            "  06-19 09:15 #1>2                    fable 5.2     23     2.1M   15.8k   148.9k"
        );
    }

    #[test]
    fn json_document_has_the_contract_keys_in_order() {
        let totals = vec![(
            "1".to_string(),
            Totals {
                sent: 30,
                received: 5,
                calls: 2,
                prompts: 1,
                cache_read: 20,
                uncertain_calls: 1,
                uncertain_sent: 15,
            },
        )];
        let prompt = Prompt {
            key: "s:1".into(),
            ts: 1_782_170_999.25,
            project: "myprøject".into(),
            calls: 2,
            sent: 30,
            received: 5,
            cache_read: 20,
            peak_context: 18,
            models: vec![("claude-opus-5-5".into(), 2)],
            accounts: vec![("1".into(), Share { calls: 2, sent: 30, received: 5 })],
        };
        let expected = r#"{
  "schemaVersion": 1,
  "hours": 24.0,
  "accountsEstimated": true,
  "totals": {
    "1": {
      "sent": 30,
      "received": 5,
      "calls": 2,
      "prompts": 1,
      "cacheRead": 20,
      "uncertainCalls": 1,
      "uncertainSent": 15
    }
  },
  "prompts": [
    {
      "ts": "2026-06-22T23:29:59Z",
      "account": "1",
      "accounts": {
        "1": {
          "calls": 2,
          "sent": 30,
          "received": 5
        }
      },
      "project": "mypr\u00f8ject",
      "calls": 2,
      "sent": 30,
      "received": 5,
      "cacheRead": 20,
      "peakContext": 18,
      "models": {
        "claude-opus-5-5": 2
      }
    }
  ]
}"#;
        assert_eq!(json_document(24.0, &totals, &[prompt]), expected);
        let empty = json_document(0.1, &[], &[]);
        assert!(
            empty.contains("\"hours\": 0.1,") && empty.contains("\"totals\": {},") && empty.contains("\"prompts\": []")
        );
        assert!(json_document(f64::NAN, &[], &[]).contains("\n  \"hours\": NaN,\n"));
    }

    #[test]
    fn non_ascii_is_escaped_as_python_does() {
        assert_eq!(ascii_json(r#"{"a":"plain ~"}"#.to_string()), r#"{"a":"plain ~"}"#);
        assert_eq!(ascii_json("\"é\u{7f}😀\"".to_string()), r#""\u00e9\u007f\ud83d\ude00""#);
    }

    #[test]
    fn prompt_times_are_utc_seconds_rounded_like_python() {
        assert_eq!(utc_seconds(1_782_170_999.0), "2026-06-22T23:29:59Z");
        assert_eq!(utc_seconds(1_782_170_999.5), "2026-06-22T23:29:59Z");
        // Within half a microsecond of the next second: Python rounds to
        // the microsecond before it cuts to the second.
        assert_eq!(utc_seconds(1_782_171_000.0_f64.next_down()), "2026-06-22T23:30:00Z");
    }

    #[test]
    fn abbreviated_options_are_spelled_out() {
        let expand = |tokens: &[&str]| expand_flags(&tokens.iter().map(|t| t.to_string()).collect::<Vec<_>>());
        assert_eq!(expand(&["--hour", "5", "--lim=3", "--j"]).unwrap(), ["--hours", "5", "--limit=3", "--json"]);
        assert_eq!(expand(&["--hours", "5", "--he"]).unwrap(), ["--hours", "5", "--help"]);
        // Values, short options and unknown options are left for the parser.
        assert_eq!(expand(&["--limit", "-5", "-h", "--nope", "x"]).unwrap(), ["--limit", "-5", "-h", "--nope", "x"]);
        assert_eq!(expand(&["--h"]).unwrap_err(), "ambiguous option: --h could match --help, --hours");
        assert_eq!(expand(&["--js=1"]).unwrap_err(), "argument --json: ignored explicit argument '1'");
    }

    // -- reading records --------------------------------------------------------------

    #[test]
    fn file_key_is_a_hash_of_the_path() {
        let path = "/Users/me/.claude/projects/-Users-me-code-app/0b9d6c1e-0000-4000-8000-000000000001.jsonl";
        assert_eq!(file_key(Path::new(path)), "f1e97092b6bb6d56");
    }

    #[test]
    fn user_prompt_detection() {
        let prompt = |record: Value| is_user_prompt(record.as_object().unwrap());
        assert!(prompt(json!({"message": {"content": "hello"}})));
        assert!(prompt(json!({"message": {"content": [{"type": "text", "text": "hi"}]}})));
        assert!(prompt(json!({"message": {"content": [{"type": "image"}]}})));
        assert!(prompt(json!({"isMeta": false, "isSidechain": 0, "message": {"content": "x"}})));
        // Blank text, including what only Python calls blank.
        assert!(!prompt(json!({"message": {"content": " \n\t\u{a0}\u{1c}"}})));
        assert!(!prompt(json!({"message": {"content": ""}})));
        // Injected by Claude Code, a subagent's turn, or a tool's output.
        assert!(!prompt(json!({"isMeta": true, "message": {"content": "x"}})));
        assert!(!prompt(json!({"isSidechain": 1, "message": {"content": "x"}})));
        assert!(!prompt(json!({"message": {"content": [{"type": "tool_result"}, {"type": "text"}]}})));
        // Shapes that are not a prompt at all.
        assert!(!prompt(json!({"message": {"content": [{"type": "thinking"}]}})));
        assert!(!prompt(json!({"message": {"content": [{"type": ["text"]}, "text", 5]}})));
        assert!(!prompt(json!({"message": {"content": {"type": "text"}}})));
        assert!(!prompt(json!({"message": "not an object"})));
        assert!(!prompt(json!({})));
    }

    #[test]
    fn project_is_a_folder_name_and_home_is_a_tilde() {
        let home = "/home/zebrauser";
        assert_eq!(project_name("/home/x/myproject", home), "myproject");
        assert_eq!(project_name("/home/x/myproject//", home), "myproject");
        assert_eq!(project_name("/home/zebrauser", home), "~");
        assert_eq!(project_name("/home/zebrauser/", "/home/./other/../zebrauser/"), "~");
        assert_eq!(project_name("/home/zebrauser/code", home), "code");
        assert_eq!(project_name("", home), "");
        assert_eq!(project_name("/", home), "");
        assert_eq!(project_name("relative", home), "relative");
    }

    #[test]
    fn transcript_timestamps() {
        let at = |text: &str| parse_iso_timestamp(Some(&json!(text)));
        assert_eq!(at("2026-06-22T23:29:59Z"), Some(1_782_170_999.0));
        assert_eq!(at("2026-06-22T23:29:59.123Z"), Some(1_782_170_999.123));
        assert_eq!(at("2026-06-23T01:29:59.5+02:00"), Some(1_782_170_999.5));
        assert_eq!(at("2026-06-22 18:29:59,25-0500"), Some(1_782_170_999.25));
        assert_eq!(at("2026-06-22T23:29+00"), Some(1_782_170_940.0));
        // Past microseconds the digits are dropped, not rounded.
        assert_eq!(at("2026-06-22T23:29:59.1234569Z"), Some(1_782_170_999.123456));
        // No offset: local time.
        let local = |h, m, s| Local.with_ymd_and_hms(2025, 6, 19, h, m, s).unwrap().timestamp() as f64;
        assert_eq!(at("2025-06-19T09:15:02"), Some(local(9, 15, 2)));
        assert_eq!(at("2025-06-19T09:15:02.250"), Some(local(9, 15, 2) + 0.25));
        assert_eq!(at("2025-06-19"), Some(local(0, 0, 0)));
        assert_eq!(at("2025-06-19T09"), Some(local(9, 0, 0)));
        // Without the dashes and colons, and by week and weekday.
        assert_eq!(at("20260622T232959+0000"), Some(1_782_170_999.0));
        assert_eq!(at("20260622T232959,5+00"), Some(1_782_170_999.5));
        assert_eq!(at("20250619 091502"), Some(local(9, 15, 2)));
        assert_eq!(at("2026-W26-1T23:29:59Z"), Some(1_782_170_999.0));
        assert_eq!(at("2026W261T232959Z"), Some(1_782_170_999.0));
        assert_eq!(at("2025-W25-4"), Some(local(0, 0, 0)));
        assert_eq!(at("2025-W25"), Some(local(0, 0, 0) - 3.0 * 86400.0));
        assert_eq!(at("2025W25"), at("2025-W25"));
        assert_eq!(at("2020-W53-7T00:00:00Z"), at("2021-01-03T00:00:00Z"));
        for bad in [
            "",
            "yesterday",
            "2026-06",
            "2026-13-01T00:00:00Z",
            "2026-02-30T00:00:00Z",
            "0000-01-01T00:00:00Z",
            "2026-06-22T",
            "2026-06-22T2",
            "2026-06-22T24:00:00Z",
            "2026-06-22T23:29:60Z",
            "2026-06-22T23:2:59Z",
            "2026-06-22T23:29:59.Z",
            "2026-06-22T23:29:59+1",
            "2026-06-22T23:29:59+010",
            "2026-06-22T23:29:59+24:00",
            "2026-06-22T23:29:59+00:00+00:00",
            "2026-06-22T23:29:59 ",
            " 2026-06-22T23:29:59",
            "2026-6-22T23:29:59",
            "2026-W00-1",
            "2026-W26-8",
            "2026-W26-",
            "2025-W53-1",
            "9999-W52-7",
        ] {
            assert_eq!(at(bad), None, "{bad}");
        }
        assert_eq!(parse_iso_timestamp(Some(&json!(1_782_170_999))), None);
        assert_eq!(parse_iso_timestamp(None), None);
    }

    #[test]
    fn a_line_with_half_an_emoji_is_still_read() {
        // What Claude Code writes when it cuts text between the two halves.
        let line = br#"{"type":"assistant","message":{"content":"cut \ud83d here \\ud83d \ud83d\ude00 \udc00"}}"#;
        assert!(serde_json::from_slice::<Value>(line).is_err());
        let record = parse_record(line).unwrap();
        assert_eq!(record["message"]["content"], "cut \u{fffd} here \\ud83d 😀 \u{fffd}");
        assert_eq!(replace_lone_surrogates(br#"{"a":"\ud83d\ude00 \\u \n"}"#), None);
        assert!(parse_record(b"[1, 2]").is_none());
        assert!(parse_record(b"{not json").is_none());
    }

    // -- the switch log ---------------------------------------------------------------

    #[test]
    fn log_lines_are_read_for_switches_and_renumberings() {
        let at = Local.with_ymd_and_hms(2025, 6, 19, 9, 15, 2).unwrap().timestamp() as f64;
        let stamp = "2025-06-19 09:15:02";
        let switch = |line: String| match parse_log_line(&line) {
            Some(LogLine::Switch(switch)) => Some((switch.ts, switch.from, switch.to)),
            _ => None,
        };
        let renumber = |line: String| match parse_log_line(&line) {
            Some(LogLine::Renumber(ts)) => Some(ts),
            _ => None,
        };
        assert_eq!(
            switch(format!("{stamp},123 - INFO - Switched from account 1 to 2")),
            Some((at + 0.123, "1".into(), "2".into()))
        );
        // Slots stay text, any level is taken, and what follows is ignored.
        assert_eq!(
            switch(format!("{stamp},007 - WARNING - Switched from account 03 to 12 (again)")),
            Some((at + 0.007, "03".into(), "12".into()))
        );
        for message in [
            "Moved slot: 1 (a@example.com) -> 4",
            "Swapped slots: 1 (a@example.com) <-> 2 (b@example.com)",
            "Removed account 3: c@example.com",
        ] {
            assert_eq!(renumber(format!("{stamp},500 - INFO - {message}")), Some(at + 0.5), "{message}");
        }
        for line in [
            // A direct activation is not a switch.
            format!("{stamp},123 - INFO - Activated account 2 (no prior live account)"),
            format!("{stamp},123 - INFO - Backed up account 1"),
            format!("{stamp},123 - INFO - Switched from account one to 2"),
            format!("{stamp},123 - INFO - Switched from account 1 to"),
            // Anchored at the start of the line, in exactly this shape.
            format!(" {stamp},123 - INFO - Switched from account 1 to 2"),
            format!("{stamp}.123 - INFO - Switched from account 1 to 2"),
            format!("{stamp},123 INFO Switched from account 1 to 2"),
            "2025-06-31 09:15:02,123 - INFO - Switched from account 1 to 2".to_string(),
            String::new(),
        ] {
            assert!(parse_log_line(&line).is_none(), "{line}");
        }
    }

    #[test]
    fn account_at_and_just_after_switch() {
        let switch = |ts, from: &str, to: &str| Switch { ts, from: from.into(), to: to.into() };
        let mut ledger = Ledger::default();
        // Nothing logged: whoever is active now, or nobody.
        assert_eq!(ledger.account_at(50.0, Some("7")), Some("7"));
        assert_eq!(ledger.account_at(50.0, None), None);
        assert!(!ledger.just_after_switch(50.0));
        assert!(ledger.in_todays_slot_numbers(50.0));

        ledger.switches = vec![switch(100.0, "1", "2"), switch(200.0, "2", "3")];
        // Before the first switch it is that switch's "from".
        assert_eq!(ledger.account_at(99.9, Some("7")), Some("1"));
        // A switch at exactly that moment counts.
        assert_eq!(ledger.account_at(100.0, Some("7")), Some("2"));
        assert_eq!(ledger.account_at(199.0, None), Some("2"));
        assert_eq!(ledger.account_at(1e9, None), Some("3"));

        assert!(!ledger.just_after_switch(99.9));
        assert!(ledger.just_after_switch(100.0));
        assert!(ledger.just_after_switch(159.9));
        assert!(!ledger.just_after_switch(160.0));
        assert!(ledger.just_after_switch(200.0));

        // No renumbering logged: every answer is in today's numbers.
        assert!(ledger.in_todays_slot_numbers(50.0));
        // One at 150: only answers taken from the switch at 200 still are.
        ledger.renumbers = vec![150.0];
        assert!(!ledger.in_todays_slot_numbers(50.0));
        assert!(!ledger.in_todays_slot_numbers(120.0));
        assert!(ledger.in_todays_slot_numbers(250.0));
        // One at the very moment of that switch does not count as before it.
        ledger.renumbers = vec![150.0, 200.0];
        assert!(!ledger.in_todays_slot_numbers(250.0));
    }

    #[test]
    fn requests_are_credited_to_the_account_active_when_sent() {
        let env = env();
        env.log(&[switch_line(BASE + 500.0, "1", "2")]);
        write(
            &env.project.join("s.jsonl"),
            &[
                user(BASE + 100.0, "a"),
                reply(BASE + 101.0, "m1", [10, 0, 0, 1]),
                // Sent before the switch, answered after it: still account 1.
                tool_result(BASE + 495.0),
                reply(BASE + 510.0, "m2", [20, 0, 0, 2]),
                // The tool finished after the switch: account 2, and soon
                // enough after it to be uncertain.
                tool_result(BASE + 520.0),
                reply(BASE + 521.0, "m3", [40, 0, 0, 4]),
                user(BASE + 700.0, "b"),
                reply(BASE + 701.0, "m4", [80, 0, 0, 8]),
            ],
        );
        let ledger = env.ledger();
        let prompts = ledger.prompts(0.0, None, &nobody());
        assert_eq!(prompts.len(), 2);
        // The first prompt was split by the switch.
        assert_eq!(prompts[0].account(), "1");
        assert_eq!(
            prompts[0].accounts,
            [
                ("1".to_string(), Share { calls: 2, sent: 30, received: 3 }),
                ("2".to_string(), Share { calls: 1, sent: 40, received: 4 }),
            ]
        );
        assert_eq!((prompts[1].account(), prompts[1].accounts.len()), ("2", 1));

        let totals = ledger.totals(0.0, None, &nobody());
        let row = |slot: &str| totals.iter().find(|(s, _)| s == slot).unwrap().1.clone();
        assert_eq!(row("1"), Totals { sent: 30, received: 3, calls: 2, prompts: 1, ..Totals::default() });
        // A split prompt counts once under each account that served it.
        let two = Totals {
            sent: 120,
            received: 12,
            calls: 2,
            prompts: 2,
            uncertain_calls: 1,
            uncertain_sent: 40,
            ..Totals::default()
        };
        assert_eq!(row("2"), two);
        // The window is cut on the reply's time, not the send time.
        assert_eq!(calls(&ledger.totals(BASE + 505.0, None, &nobody())), [("1", 1), ("2", 2)]);
        assert_eq!(calls(&ledger.totals(BASE + 511.0, None, &nobody())), [("2", 2)]);
    }

    #[test]
    fn with_nothing_logged_requests_go_to_the_current_account_or_nobody() {
        let env = env();
        write(&env.project.join("s.jsonl"), &[user(BASE, "a"), reply(BASE + 1.0, "m1", [1, 0, 0, 1])]);
        let ledger = env.ledger();
        assert_eq!(calls(&ledger.totals(0.0, Some("3"), &nobody())), [("3", 1)]);
        assert_eq!(calls(&ledger.totals(0.0, None, &nobody())), [("?", 1)]);
        assert_eq!(ledger.prompts(0.0, None, &nobody())[0].account(), "?");
    }

    #[test]
    fn switches_in_rotated_logs_are_read_with_their_milliseconds() {
        let env = env();
        fs::write(env.backup.join("claude-swap.log.3"), switch_line(BASE + 100.0, "1", "2")).unwrap();
        fs::write(env.backup.join("claude-swap.log.1"), switch_line(BASE + 500.8, "2", "3")).unwrap();
        env.log(&[log_line(BASE + 900.0, "Added account 4 from the live login"), switch_line(BASE + 950.0, "3", "4")]);
        write(
            &env.project.join("s.jsonl"),
            &[
                user(BASE + 50.0, "a"),
                reply(BASE + 51.0, "m1", [1, 0, 0, 1]),
                user(BASE + 200.0, "b"),
                reply(BASE + 201.0, "m2", [1, 0, 0, 1]),
                // Sent 0.3 s before the switch logged at ...,800 ms.
                user(BASE + 500.5, "c"),
                reply(BASE + 502.0, "m3", [1, 0, 0, 1]),
                user(BASE + 600.0, "d"),
                reply(BASE + 601.0, "m4", [1, 0, 0, 1]),
                user(BASE + 960.0, "e"),
                reply(BASE + 961.0, "m5", [1, 0, 0, 1]),
            ],
        );
        let ledger = env.ledger();
        let accounts: Vec<String> =
            ledger.prompts(0.0, None, &nobody()).iter().map(|p| p.account().to_string()).collect();
        assert_eq!(accounts, ["1", "2", "2", "3", "4"]);
    }

    // -- scanning ---------------------------------------------------------------------

    #[test]
    fn requests_are_grouped_under_their_prompt() {
        let env = env();
        let mut other_model = reply(BASE - 48.0, "m4", [1, 0, 0, 1]);
        other_model["message"]["model"] = json!("claude-haiku-4-5");
        write(
            &env.project.join("sess1.jsonl"),
            &[
                user(BASE - 100.0, "first"),
                reply(BASE - 99.0, "m1", [100, 900, 0, 10]),
                reply(BASE - 98.0, "m2", [50, 1000, 50, 20]),
                tool_result(BASE - 97.0),
                json!({"type": "user", "isMeta": true, "timestamp": iso(BASE - 96.0), "message": {"content": "injected"}}),
                user(BASE - 50.0, "second"),
                reply(BASE - 49.0, "m3", [5, 0, 0, 1]),
                other_model,
            ],
        );
        let prompts = env.ledger().prompts(0.0, None, &nobody());
        assert_eq!(prompts.len(), 2);
        let first = &prompts[0];
        assert_eq!((first.key.as_str(), first.ts, first.project.as_str()), ("sess1:1", BASE - 100.0, "myproject"));
        assert_eq!((first.calls, first.sent, first.received), (2, 100 + 900 + 50 + 1000 + 50, 30));
        assert_eq!((first.cache_read, first.peak_context), (1900, 1100));
        assert_eq!(first.models, [("claude-opus-5-5".to_string(), 2)]);
        assert_eq!(prompts[1].models, [("claude-opus-5-5".to_string(), 1), ("claude-haiku-4-5".to_string(), 1)]);
    }

    #[test]
    fn a_response_is_counted_once_and_only_its_output_can_grow() {
        let env = env();
        let mut no_id = reply(BASE + 20.0, "", [1, 0, 0, 1]);
        no_id["message"].as_object_mut().unwrap().remove("id");
        write(
            &env.project.join("s.jsonl"),
            &[
                user(BASE, "a"),
                reply(BASE + 1.0, "m1", [10, 0, 0, 5]),
                // A later block of the same response: its input is not
                // counted again, but it reports more output.
                reply(BASE + 2.0, "m1", [999, 999, 999, 9]),
                tool_result(BASE + 3.0),
                reply(BASE + 4.0, "m1", [10, 0, 0, 3]),
                // Without an id, or with an empty one, nothing can be matched.
                reply(BASE + 10.0, "", [1, 0, 0, 1]),
                reply(BASE + 11.0, "", [1, 0, 0, 1]),
                no_id.clone(),
                no_id,
            ],
        );
        // A resumed session's file copies the response, id included.
        write(&env.project.join("resumed.jsonl"), &[user(BASE, "a"), reply(BASE + 1.0, "m1", [10, 0, 0, 5])]);
        // The original is the older file, so it is read first and counts m1.
        backdate(&env.project.join("s.jsonl"), 2);
        let ledger = env.ledger();
        let prompts = ledger.prompts(0.0, None, &nobody());
        assert_eq!(prompts.len(), 1);
        assert_eq!((prompts[0].calls, prompts[0].sent, prompts[0].received), (5, 14, 13));

        // A copy that appears after the original was read is caught by the
        // ids remembered in the cache.
        write(&env.project.join("later.jsonl"), &[user(BASE, "a"), reply(BASE + 1.0, "m1", [10, 0, 0, 50])]);
        let prompts = env.ledger().prompts(0.0, None, &nobody());
        assert_eq!(prompts.iter().map(|p| (p.calls, p.received)).collect::<Vec<_>>(), [(5, 54)]);
    }

    #[test]
    fn records_that_are_not_requests_are_left_out() {
        let env = env();
        let with = |patch: fn(&mut Value)| {
            let mut record = reply(BASE + 5.0, "odd", [10, 0, 0, 5]);
            patch(&mut record);
            record
        };
        write(
            &env.project.join("s.jsonl"),
            &[
                user(BASE, "a"),
                with(|r| r["message"]["model"] = json!("<synthetic>")),
                with(|r| r["message"] = json!("not an object")),
                with(|r| r["message"]["id"] = json!(["m0"])),
                with(|r| r["message"]["model"] = json!({"name": "opus"})),
                with(|r| r["message"]["usage"] = json!("none")),
                with(|r| r["message"]["usage"]["input_tokens"] = json!("many")),
                with(|r| r["message"]["usage"]["output_tokens"] = json!([5])),
                with(|r| r["message"]["usage"]["input_tokens"] = json!(10.0)),
                with(|r| r["message"]["usage"]["input_tokens"] = json!(-1)),
                with(|r| r["message"]["usage"]["input_tokens"] = json!(1e3)),
                with(|r| r["message"]["usage"]["input_tokens"] = json!(true)),
                with(|r| r["timestamp"] = json!("no time")),
                json!({"type": "user", "timestamp": iso(BASE + 6.0), "message": "not an object"}),
                json!("a string"),
                // A missing or null count is zero.
                with(|r| r["message"]["usage"] = json!({"input_tokens": null, "output_tokens": 7})),
                reply(BASE + 9.0, "m1", [7, 0, 0, 0]),
            ],
        );
        let prompts = env.ledger().prompts(0.0, None, &nobody());
        assert_eq!(prompts.len(), 1);
        assert_eq!((prompts[0].calls, prompts[0].sent, prompts[0].received), (2, 7, 7));
    }

    #[test]
    fn send_time_is_the_trigger_when_it_is_recent_enough() {
        let env = env();
        let mut synthetic = reply(BASE + 3000.0, "x", [1, 0, 0, 1]);
        synthetic["message"]["model"] = json!(SYNTHETIC_MODEL);
        write(
            &env.project.join("s.jsonl"),
            &[
                // No record before it: the reply's own time.
                reply(BASE, "m0", [1, 0, 0, 1]),
                user(BASE + 100.0, "a"),
                // Exactly at the limit: the prompt's time.
                reply(BASE + 1000.0, "m1", [1, 0, 0, 1]),
                // One second past it, counted from the reply before: its own.
                reply(BASE + 1901.0, "m2", [1, 0, 0, 1]),
                // A trigger later than the reply is no trigger.
                reply(BASE + 1900.0, "m3", [1, 0, 0, 1]),
                // A record that is not counted still moves the trigger.
                synthetic,
                reply(BASE + 3001.0, "m4", [1, 0, 0, 1]),
                // So does a tool result, and a repeated block.
                tool_result(BASE + 3100.0),
                reply(BASE + 3101.0, "m4", [1, 0, 0, 1]),
                reply(BASE + 3102.0, "m5", [1, 0, 0, 1]),
            ],
        );
        let ledger = env.ledger();
        let sent: Vec<(&str, f64)> =
            ledger.requests.iter().map(|r| (r.msg_id.as_deref().unwrap(), r.sent_ts - BASE)).collect();
        assert_eq!(sent, [("m0", 0.0), ("m1", 100.0), ("m2", 1901.0), ("m3", 1900.0), ("m4", 3000.0), ("m5", 3101.0)]);
        // The requests before the first prompt collect under ":0".
        assert_eq!(ledger.requests[0].prompt_key, None);
        assert_eq!(ledger.prompts(0.0, None, &nobody())[0].key, "s:0");
    }

    #[test]
    fn subagent_requests_join_the_parent_sessions_latest_prompt() {
        let env = env();
        write(
            &env.project.join("sess1.jsonl"),
            &[
                user(BASE + 100.0, "first"),
                reply(BASE + 101.0, "m1", [1, 0, 0, 1]),
                user(BASE + 300.0, "second"),
                reply(BASE + 301.0, "m2", [1, 0, 0, 1]),
            ],
        );
        write(
            &env.subagents("sess1").join("agent-a.jsonl"),
            &[
                // Before the session's first prompt: no prompt to join.
                reply(BASE + 50.0, "s0", [1, 0, 0, 1]),
                // The parent agent's instructions are not a prompt.
                user(BASE + 150.0, "do a thing"),
                reply(BASE + 151.0, "s1", [1, 0, 0, 1]),
                // A prompt at exactly the reply's time counts as before it.
                reply(BASE + 300.0, "s2", [1, 0, 0, 1]),
            ],
        );
        let ledger = env.ledger();
        let keys: Vec<(&str, Option<&str>)> =
            ledger.requests.iter().map(|r| (r.msg_id.as_deref().unwrap(), r.prompt_key.as_deref())).collect();
        assert_eq!(
            keys,
            [
                ("m1", Some("sess1:1")),
                ("m2", Some("sess1:2")),
                ("s0", None),
                ("s1", Some("sess1:1")),
                ("s2", Some("sess1:2")),
            ]
        );
        assert!(ledger.requests.iter().all(|r| r.session == "sess1"));
        assert_eq!(ledger.prompts.len(), 2);
        let prompts = ledger.prompts(0.0, None, &nobody());
        assert_eq!(
            prompts.iter().map(|p| (p.key.as_str(), p.calls)).collect::<Vec<_>>(),
            [("sess1:0", 1), ("sess1:1", 2), ("sess1:2", 2)]
        );
    }

    #[test]
    fn main_transcripts_are_read_before_subagent_transcripts() {
        // The subagent file is the older one, and still read last: its
        // requests find their prompt in the parent's file.
        let env = env();
        let agent = env.subagents("sess1").join("agent-a.jsonl");
        write(&agent, &[reply(BASE + 103.0, "s1", [20, 0, 0, 1])]);
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        File::options().write(true).open(&agent).unwrap().set_modified(old).unwrap();
        write(&env.project.join("sess1.jsonl"), &[user(BASE + 100.0, "a"), reply(BASE + 101.0, "m1", [10, 0, 0, 1])]);
        let prompts = env.ledger().prompts(0.0, None, &nobody());
        assert_eq!(prompts.iter().map(|p| (p.key.as_str(), p.sent)).collect::<Vec<_>>(), [("sess1:1", 30)]);
    }

    #[test]
    fn lines_without_a_needle_are_not_parsed_once_the_transcript_has_begun() {
        let env = env();
        let spaced_user = |ts: f64| {
            format!(
                "{{\"type\": \"user\", \"timestamp\": \"{}\", \"cwd\": \"/w/spaced\", \"message\": {{\"content\": \"hi\"}}}}\n",
                iso(ts)
            )
        };
        // A reply whose usage has no output count.
        let no_output = |ts: f64, id: &str| {
            let mut record = reply(ts, id, [5, 0, 0, 0]);
            record["message"]["usage"].as_object_mut().unwrap().remove("output_tokens");
            format!("{record}\n")
        };

        // Before the first timestamp every line is parsed, whatever it holds.
        let early = env.project.join("early.jsonl");
        fs::write(&early, format!("{}{}", spaced_user(BASE), no_output(BASE + 1.0, "e1"))).unwrap();
        // "e1" is the second line: the transcript has begun, so it is skipped.
        fs::write(env.project.join("first.jsonl"), no_output(BASE + 2.0, "f1")).unwrap();
        let ledger = env.ledger();
        assert_eq!(ledger.prompts.get("early:1").map(|p| p.project.as_str()), Some("spaced"));
        let ids: Vec<&str> = ledger.requests.iter().filter_map(|r| r.msg_id.as_deref()).collect();
        assert_eq!(ids, ["f1"]);

        // After it, a user record written with a space is not seen: it starts
        // no prompt and does not move the trigger time.
        let late = env.project.join("late.jsonl");
        let text = [
            lines(&[user(BASE + 100.0, "a")]),
            spaced_user(BASE + 500.0),
            no_output(BASE + 500.5, "l0"),
            lines(&[reply(BASE + 501.0, "l1", [1, 0, 0, 1])]),
        ];
        fs::write(&late, text.concat()).unwrap();
        let ledger = env.ledger();
        let l1 = ledger.requests.iter().find(|r| r.msg_id.as_deref() == Some("l1")).unwrap();
        assert_eq!((l1.prompt_key.as_deref(), l1.sent_ts), (Some("late:1"), BASE + 100.0));
        assert!(!ledger.requests.iter().any(|r| r.msg_id.as_deref() == Some("l0")));
        assert_eq!(ledger.prompts.keys().filter(|key| key.starts_with("late:")).count(), 1);

        assert!(may_matter(br#"{"a":1,"type":"user"}"#));
        assert!(may_matter(br#"{"usage":{"output_tokens":1}}"#));
        assert!(may_matter(br#"{"type":"session-owner"}"#));
        assert!(!may_matter(br#"{"type": "user", "x": "output_tokens: 5", "y": "the session-owner"}"#));
        assert!(!may_matter(b""));
    }

    #[test]
    fn only_appended_whole_lines_are_read() {
        let env = env();
        let path = env.project.join("s.jsonl");
        write(&path, &[user(BASE, "a"), reply(BASE + 1.0, "m1", [1, 0, 0, 1])]);
        let mut ledger = env.ledger();
        let key = file_key(&path);
        let read_to = fs::metadata(&path).unwrap().len();
        assert_eq!(ledger.files[&key].off, read_to);
        let saved = env.cache();

        // Nothing new: nothing is read and nothing is written.
        fs::remove_file(env.cache_path()).unwrap();
        ledger.refresh(NOW);
        assert!(!env.cache_path().exists());

        // A half-written line waits, and the offset stays before it.
        let line = lines(&[reply(BASE + 2.0, "m2", [2, 0, 0, 2])]);
        append(&path, &line[..20]);
        ledger.refresh(NOW);
        assert_eq!((ledger.requests.len(), ledger.files[&key].off), (1, read_to));
        assert_eq!(env.cache(), saved);
        append(&path, &line[20..]);
        ledger.refresh(NOW);
        assert_eq!(ledger.requests.len(), 2);
        assert_eq!(ledger.files[&key].off, fs::metadata(&path).unwrap().len());

        // A new process carries on from the saved offset: the prompt number
        // and the trigger time are remembered with it.
        append(
            &path,
            &lines(&[tool_result(BASE + 3.0), reply(BASE + 9.0, "m3", [4, 0, 0, 4]), user(BASE + 20.0, "b")]),
        );
        let ledger = env.ledger();
        let m3 = ledger.requests.last().unwrap();
        assert_eq!((m3.prompt_key.as_deref(), m3.sent_ts), (Some("s:1"), BASE + 3.0));
        assert_eq!(ledger.files[&key].last.as_deref(), Some("s:2"));
        assert_eq!(ledger.prompts(0.0, None, &nobody())[0].sent, 7);
    }

    #[test]
    fn a_replaced_or_shortened_file_is_read_from_the_start() {
        let env = env();
        let path = env.project.join("s.jsonl");
        write(&path, &[user(BASE, "a"), reply(BASE + 1.0, "m1", [1, 0, 0, 1]), user(BASE + 5.0, "b")]);
        let mut ledger = env.ledger();
        let key = file_key(&path);
        assert_eq!(ledger.files[&key].n, 2);

        // Another file under the same name (a new inode), longer than the old.
        let staged = env.project.join("staged");
        write(
            &staged,
            &[
                user(BASE, "a"),
                reply(BASE + 1.0, "m1", [1, 0, 0, 1]),
                user(BASE + 7.0, "c"),
                reply(BASE + 8.0, "m2", [2, 0, 0, 2]),
                reply(BASE + 9.0, "m3", [4, 0, 0, 4]),
            ],
        );
        fs::rename(&staged, &path).unwrap();
        ledger.refresh(NOW);
        // Prompts are numbered from one again, what was counted stays
        // counted, and the copy of "m1" is not counted twice.
        assert_eq!(ledger.files[&key].n, 2);
        assert_eq!(ledger.prompts["s:2"].ts, BASE + 7.0);
        assert_eq!(ledger.requests.len(), 3);

        // The same file cut shorter than where the last read stopped.
        write(&path, &[user(BASE + 30.0, "d"), reply(BASE + 31.0, "m4", [8, 0, 0, 8])]);
        ledger.refresh(NOW);
        assert_eq!((ledger.files[&key].n, ledger.requests.len()), (1, 4));
        assert_eq!(ledger.requests[3].prompt_key.as_deref(), Some("s:1"));
        assert_eq!(ledger.prompts["s:1"].ts, BASE + 30.0);
    }

    #[test]
    fn two_files_of_one_session_name_share_prompt_keys() {
        let env = env();
        let other = env.config.join("projects").join("-home-x-other");
        fs::create_dir_all(&other).unwrap();
        write(&env.project.join("s.jsonl"), &[user(BASE + 100.0, "a"), reply(BASE + 101.0, "m1", [1, 0, 0, 1])]);
        write(&other.join("s.jsonl"), &[user(BASE + 200.0, "b"), reply(BASE + 201.0, "m2", [2, 0, 0, 2])]);
        backdate(&env.project.join("s.jsonl"), 2);
        let prompts = env.ledger().prompts(0.0, None, &nobody());
        // Keys are numbered per file but named per session, so the second
        // file's first prompt takes over the first one's entry.
        assert_eq!(prompts.len(), 1);
        assert_eq!((prompts[0].key.as_str(), prompts[0].ts, prompts[0].calls), ("s:1", BASE + 200.0, 2));
    }

    #[test]
    fn transcripts_are_found_at_any_depth_but_not_through_links() {
        let env = env();
        let deep = env.project.join("a").join("b");
        fs::create_dir_all(&deep).unwrap();
        write(&deep.join(".hidden.jsonl"), &[user(BASE, "a"), reply(BASE + 1.0, "deep", [1, 0, 0, 1])]);
        write(&env.project.join("notes.json"), &[user(BASE, "a"), reply(BASE + 1.0, "wrong-suffix", [1, 0, 0, 1])]);
        // A folder stands in for a transcript that cannot be read.
        fs::create_dir_all(env.project.join("folder.jsonl")).unwrap();
        write(&env.project.join("folder.jsonl").join("inner.jsonl"), &[reply(BASE + 2.0, "inner", [1, 0, 0, 1])]);
        #[cfg(unix)]
        {
            let outside = env.backup.join("outside");
            fs::create_dir_all(&outside).unwrap();
            write(&outside.join("linked.jsonl"), &[reply(BASE + 3.0, "behind-a-dir-link", [1, 0, 0, 1])]);
            std::os::unix::fs::symlink(&outside, env.project.join("link")).unwrap();
            // A linked file is read; a linked folder is not entered.
            std::os::unix::fs::symlink(outside.join("linked.jsonl"), env.project.join("file-link.jsonl")).unwrap();
        }
        let ledger = env.ledger();
        let mut ids: Vec<&str> = ledger.requests.iter().filter_map(|r| r.msg_id.as_deref()).collect();
        ids.sort();
        #[cfg(unix)]
        assert_eq!(ids, ["behind-a-dir-link", "deep", "inner"]);
        #[cfg(not(unix))]
        assert_eq!(ids, ["deep", "inner"]);
        // The session of a hidden file is its whole stem.
        assert!(ledger.sessions.contains_key(".hidden"));
        #[cfg(unix)]
        assert!(ledger.sessions.contains_key("file-link") && !ledger.sessions.contains_key("linked"));
    }

    #[test]
    fn a_missing_projects_folder_is_harmless() {
        let env = env();
        env.log(&[switch_line(BASE, "1", "2")]);
        let mut ledger = Ledger::open(&env.backup, &env.backup.join("nothing"));
        ledger.refresh(NOW);
        assert!(ledger.prompts(0.0, None, &nobody()).is_empty());
        assert!(ledger.totals(0.0, Some("1"), &nobody()).is_empty());
        // The log is read all the same, and nothing is written.
        assert_eq!(ledger.switches.len(), 1);
        assert!(!env.cache_path().exists());
    }

    // -- the cache --------------------------------------------------------------------

    #[test]
    fn the_cache_has_the_shared_layout_and_survives_a_restart() {
        let env = env();
        let path = env.project.join("sess.jsonl");
        write(
            &path,
            &[
                owner("acct-2", "org-1"),
                user(BASE + 0.5, "zebra-prompt-text"),
                reply(BASE + 2.0, "msg_1", [3, 40, 500, 6]),
            ],
        );
        let ledger = env.ledger();
        #[cfg(unix)]
        let ino = std::os::unix::fs::MetadataExt::ino(&fs::metadata(&path).unwrap());
        #[cfg(not(unix))]
        let ino = 0;
        let expected = json!({
            "version": 4,
            "files": {file_key(&path): {
                "ino": ino, "off": fs::metadata(&path).unwrap().len(), "n": 1, "last": "sess:1", "prev": BASE + 2.0,
                "s": "sess", "first": BASE + 0.5, "owner": ["acct-2", "org-1"],
            }},
            "requests": [[BASE + 2.0, BASE + 0.5, "sess", "sess:1", "claude-opus-5-5", "msg_1", 3, 40, 500, 6]],
            "prompts": {"sess:1": [BASE + 0.5, "sess", "myproject"]},
            "sessions": {"sess": ["acct-2", "org-1", BASE + 0.5, BASE + 0.5]},
        });
        // Compact, keys in this order, as the Python tool writes it.
        assert_eq!(env.cache(), expected.to_string());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!((mode(&env.cache_path()), mode(env.cache_path().parent().unwrap())), (0o600, 0o700));
        }

        // Only counts are kept: neither the prompt nor the reply, not the
        // working directory, and no transcript path.
        let cached = env.cache();
        for secret in ["zebra-prompt-text", "secret", "/home/x", "-home-x-myproject", env.config.to_str().unwrap()] {
            assert!(!cached.contains(secret), "{secret}");
        }

        // From the cache alone, with no scan.
        let reloaded = env.cached();
        assert_eq!(reloaded.requests, ledger.requests);
        assert_eq!(
            (&reloaded.files, &reloaded.prompts, &reloaded.sessions),
            (&ledger.files, &ledger.prompts, &ledger.sessions)
        );
        assert_eq!(reloaded.prompts(0.0, Some("1"), &two_logins()), ledger.prompts(0.0, Some("1"), &two_logins()));
        assert_eq!(calls(&reloaded.totals(0.0, Some("1"), &two_logins())), [("2", 1)]);
    }

    #[test]
    fn a_cache_of_another_version_or_shape_is_rebuilt() {
        let env = env();
        write(
            &env.project.join("run.jsonl"),
            &[owner("acct-2", "org-1"), user(BASE, "a"), reply(BASE + 1.0, "m1", [42, 0, 0, 1])],
        );
        let stale = json!([1.0, 2.0, "old", null, "claude-opus-5-5", "old-1", 1000, 0, 0, 1]);
        for document in [
            json!({"version": 1, "files": {}, "requests": [[1, 2]], "prompts": {}}),
            json!({"version": 3, "files": {}, "requests": [stale], "prompts": {}, "sessions": {}}),
            json!({"version": "4", "files": {}, "requests": [stale], "prompts": {}, "sessions": {}}),
            json!(["version", 4]),
        ] {
            env.write_cache(document);
            assert!(env.cached().requests.is_empty());
            assert_eq!(env.ledger().prompts(0.0, None, &nobody())[0].sent, 42);
        }
        fs::write(env.cache_path(), "{not json").unwrap();
        assert_eq!(env.ledger().prompts(0.0, None, &nobody())[0].sent, 42);

        // The right version with damaged entries: those are dropped and
        // read again, and the rest is kept.
        for sessions in [
            json!({"s": null}),
            json!({"s": ["a", "b", 1.0]}),
            json!({"s": ["a", "b", "x", 1.0]}),
            json!(["oops"]),
            json!({"s": [1, 2, 3.0, 4.0]}),
        ] {
            env.write_cache(json!({
                "version": 4,
                "files": {"k": null, "no-offset": {"ino": 1}, "bad-offset": {"off": "0"}},
                "requests": [["x", "x", "x", "x", "x", "x", "x", "x", "x", "x"], [1.0, 2.0], stale],
                "prompts": {"p": null, "q": ["now", "s", "x"], "r": [1.0, "s"]},
                "sessions": sessions,
            }));
            let cached = env.cached();
            assert!(cached.files.is_empty() && cached.prompts.is_empty() && cached.sessions.is_empty());
            assert_eq!(cached.requests.len(), 1);
            let ledger = env.ledger();
            assert_eq!(calls(&ledger.totals(0.0, Some("1"), &two_logins())), [("2", 1)]);
            let saved: Value = serde_json::from_str(&env.cache()).unwrap();
            assert_eq!(saved["sessions"]["run"][0], "acct-2");
        }
        // A whole number written as a float is still version 4.
        env.write_cache(json!({"version": 4.0, "requests": [stale]}));
        assert_eq!(env.cached().requests.len(), 1);
    }

    #[test]
    fn history_older_than_eight_days_is_dropped() {
        let env = env();
        let path = env.project.join("s.jsonl");
        write(&path, &[owner("acct-2", "org-1"), user(BASE, "a"), reply(BASE + 1.0, "m1", [1, 0, 0, 1])]);
        let mut ledger = env.ledger();
        let started = ledger.sessions["s"].clone();

        // Every request ages out, but the file is still tracked: its
        // session keeps its start.
        ledger.prune(NOW + 9.0 * 86400.0);
        assert!(ledger.requests.is_empty() && ledger.prompts.is_empty());
        assert_eq!(ledger.sessions["s"], started);

        // A file untouched for eight days is not read at all, and what was
        // remembered of it is forgotten.
        let mut ledger = env.ledger();
        assert_eq!(ledger.requests.len(), 1);
        ledger.refresh(timefmt::now_epoch() + 9.0 * 86400.0);
        assert!(ledger.files.is_empty() && ledger.requests.is_empty() && ledger.sessions.is_empty());
        let saved: Value = serde_json::from_str(&env.cache()).unwrap();
        assert_eq!(saved, json!({"version": 4, "files": {}, "requests": [], "prompts": {}, "sessions": {}}));
    }

    // -- sessions on their own login --------------------------------------------------

    #[test]
    fn a_cswap_run_session_is_credited_to_its_own_account() {
        // `cswap run 2` while account 1 is the default login, nothing logged.
        let env = env();
        write(
            &env.project.join("default.jsonl"),
            &[owner("acct-1", "org-1"), user(BASE, "a"), reply(BASE + 1.0, "m1", [1, 0, 0, 1])],
        );
        write(
            &env.project.join("run.jsonl"),
            &[owner("acct-2", "org-1"), user(BASE + 10.0, "b"), reply(BASE + 11.0, "m2", [7, 0, 0, 1])],
        );
        // Its subagent goes with it.
        write(
            &env.subagents("run").join("agent-1.jsonl"),
            &[user(BASE + 12.0, "x"), reply(BASE + 13.0, "m3", [1, 0, 0, 1])],
        );
        // An owner but no request pins nothing.
        write(&env.project.join("idle.jsonl"), &[owner("acct-2", "org-1"), user(BASE + 20.0, "c")]);
        // An owner cswap does not know is credited by time.
        write(
            &env.project.join("stranger.jsonl"),
            &[owner("acct-9", "org-1"), user(BASE + 30.0, "d"), reply(BASE + 31.0, "m4", [1, 0, 0, 1])],
        );
        let ledger = env.ledger();
        assert!(!ledger.sessions.contains_key("idle"));
        let totals = ledger.totals(0.0, Some("1"), &two_logins());
        assert_eq!(calls(&totals), [("1", 2), ("2", 2)]);
        let accounts: Vec<String> =
            ledger.prompts(0.0, Some("1"), &two_logins()).iter().map(|p| p.account().to_string()).collect();
        assert_eq!(accounts, ["1", "2", "1"]);
        // Without the stored logins there is nothing to pin to.
        assert_eq!(calls(&ledger.totals(0.0, Some("1"), &nobody())), [("1", 4)]);
    }

    #[test]
    fn a_run_session_ignores_switches_of_the_default_login() {
        let env = env();
        env.log(&[switch_line(BASE + 500.0, "1", "3")]);
        write(
            &env.project.join("run.jsonl"),
            &[
                owner("acct-2", "org-1"),
                user(BASE + 100.0, "a"),
                reply(BASE + 101.0, "m1", [1, 0, 0, 1]),
                tool_result(BASE + 501.0),
                reply(BASE + 502.0, "m2", [1, 0, 0, 1]),
            ],
        );
        // A default-login session over the same switch follows the log.
        write(
            &env.project.join("s.jsonl"),
            &[
                owner("acct-1", "org-1"),
                user(BASE + 90.0, "a"),
                reply(BASE + 91.0, "m3", [1, 0, 0, 1]),
                user(BASE + 512.0, "b"),
                reply(BASE + 513.0, "m4", [1, 0, 0, 1]),
            ],
        );
        let stored = logins(&[("acct-1", "org-1", "1"), ("acct-2", "org-1", "2"), ("acct-3", "org-1", "3")]);
        let ledger = env.ledger();
        let totals = ledger.totals(0.0, Some("3"), &stored);
        assert_eq!(calls(&totals), [("1", 1), ("2", 2), ("3", 1)]);
        // No switch is involved in a pinned session, so nothing of it is
        // uncertain, and its prompt is not split.
        let uncertain: Vec<(&str, u64)> =
            totals.iter().map(|(slot, row)| (slot.as_str(), row.uncertain_calls)).collect();
        assert_eq!(uncertain, [("2", 0), ("1", 0), ("3", 1)]);
        let run = ledger.prompts(0.0, Some("3"), &stored).into_iter().find(|p| p.key == "run:1").unwrap();
        assert_eq!(run.accounts.len(), 1);
    }

    #[test]
    fn a_default_login_session_is_not_mistaken_for_a_run_session() {
        // Opened while account 1 was active (its owner), switched to 2
        // before the first request: credited by time.
        let env = env();
        env.log(&[switch_line(BASE + 200.0, "1", "2")]);
        write(
            &env.project.join("s.jsonl"),
            &[
                owner("acct-1", "org-1"),
                json!({"type": "system", "timestamp": iso(BASE + 100.0)}),
                user(BASE + 300.0, "a"),
                reply(BASE + 301.0, "m1", [1, 0, 0, 1]),
            ],
        );
        let ledger = env.ledger();
        assert_eq!(ledger.sessions["s"].begins, BASE + 100.0);
        assert_eq!(calls(&ledger.totals(0.0, Some("2"), &two_logins())), [("2", 1)]);

        // A resumed session begins with records copied from an older one.
        // Its start is its own first request, on account 2.
        let env = self::env();
        env.log(&[switch_line(BASE + 1000.0, "1", "2"), switch_line(BASE + 3000.0, "2", "3")]);
        let old = env.project.join("old.jsonl");
        write(&old, &[owner("acct-1", "org-1"), user(BASE + 100.0, "a"), reply(BASE + 101.0, "m1", [1, 0, 0, 1])]);
        let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        File::options().write(true).open(&old).unwrap().set_modified(earlier).unwrap();
        // "new" sorts before "old" by name: it is still read after it.
        write(
            &env.project.join("new.jsonl"),
            &[
                owner("acct-2", "org-1"),
                user(BASE + 100.0, "a"),
                reply(BASE + 101.0, "m1", [1, 0, 0, 1]),
                user(BASE + 2000.0, "b"),
                reply(BASE + 2001.0, "m2", [1, 0, 0, 1]),
                user(BASE + 4000.0, "c"),
                reply(BASE + 4001.0, "m3", [1, 0, 0, 1]),
            ],
        );
        let stored = logins(&[("acct-1", "org-1", "1"), ("acct-2", "org-1", "2"), ("acct-3", "org-1", "3")]);
        assert_eq!(calls(&env.ledger().totals(0.0, Some("3"), &stored)), [("1", 1), ("2", 1), ("3", 1)]);
    }

    #[test]
    fn an_owner_record_after_the_first_request_still_counts() {
        let env = env();
        let path = env.project.join("run.jsonl");
        write(&path, &[user(BASE, "a"), reply(BASE + 1.0, "m1", [1, 0, 0, 1])]);
        let mut ledger = env.ledger();
        assert_eq!(ledger.sessions["run"].account, None);
        assert!(env.cache().contains(r#""sessions":{"run":[null,null,"#));
        append(&path, &lines(&[owner("acct-2", ""), owner("acct-1", "org-1")]));
        ledger.refresh(NOW);
        // The first owner record fills the entry; a later one does not replace it.
        assert_eq!(ledger.sessions["run"].account.as_deref(), Some("acct-2"));
        assert_eq!(ledger.sessions["run"].org.as_deref(), Some(""));
        assert_eq!(calls(&ledger.totals(0.0, Some("1"), &two_logins())), [("2", 1)]);
        // A record without an account id is not an owner.
        let nameless = env.project.join("nameless.jsonl");
        write(
            &nameless,
            &[
                json!({"type": "session-owner", "accountUuid": ""}),
                user(BASE, "a"),
                reply(BASE + 1.0, "m9", [1, 0, 0, 1]),
            ],
        );
        assert_eq!(env.ledger().sessions["nameless"].account, None);
    }

    #[test]
    fn the_owners_organisation_has_to_match_a_stored_login() {
        for (owner_org, stored, expected) in [
            // No organisation on the owner: by account alone.
            ("", logins(&[("acct-2", "org-1", "2")]), "2"),
            // Another organisation is another plan: not this slot.
            ("org-9", logins(&[("acct-2", "org-1", "2")]), "1"),
            // A login stored without one matches any.
            ("org-9", logins(&[("acct-2", "", "2")]), "2"),
            // The exact pair wins.
            ("org-b", logins(&[("acct-2", "org-a", "2"), ("acct-2", "org-b", "3")]), "3"),
            // The account alone names two slots: not enough to pin.
            ("", logins(&[("acct-2", "org-a", "2"), ("acct-2", "org-b", "3")]), "1"),
        ] {
            let env = env();
            write(
                &env.project.join("run.jsonl"),
                &[owner("acct-2", owner_org), user(BASE, "a"), reply(BASE + 1.0, "m1", [1, 0, 0, 1])],
            );
            assert_eq!(calls(&env.ledger().totals(0.0, Some("1"), &stored)), [(expected, 1)], "{owner_org}");
        }
    }

    #[test]
    fn a_renumbering_stops_pinning_only_for_sessions_older_than_it() {
        let swapped = "Swapped slots: 1 (a@example.com) <-> 2 (b@example.com)";
        let moved = "Moved slot: 1 (a@example.com) -> 4";
        let session = |first: &str, at: f64| {
            vec![
                owner(first, "org-1"),
                user(BASE + at, "a"),
                reply(BASE + at + 1.0, "m1", [1, 0, 0, 1]),
                user(BASE + 700.0, "b"),
                reply(BASE + 701.0, "m2", [1, 0, 0, 1]),
            ]
        };

        // Started on account 1, switched to 2, then the two were swapped:
        // the log's "1" is not today's "1", so the session is not pinned.
        let env = env();
        env.log(&[switch_line(BASE + 500.0, "1", "2"), log_line(BASE + 800.0, swapped)]);
        write(&env.project.join("s.jsonl"), &session("acct-1", 100.0));
        let after_swap = logins(&[("acct-1", "org-1", "2"), ("acct-2", "org-1", "1")]);
        assert_eq!(calls(&env.ledger().totals(0.0, Some("1"), &after_swap)), [("1", 1), ("2", 1)]);

        // A session started after the renumbering can still be pinned.
        let env = self::env();
        env.log(&[log_line(BASE + 50.0, "Removed account 3: c@example.com")]);
        write(&env.project.join("run.jsonl"), &session("acct-2", 100.0));
        assert_eq!(calls(&env.ledger().totals(0.0, Some("1"), &two_logins())), [("2", 2)]);

        // By the log account 1 is active. It then moves to slot 4, which
        // logs no switch. A default-login session opened after that is owned
        // by today's slot 4 while the log still says 1: not a run session.
        let env = self::env();
        env.log(&[
            switch_line(BASE + 100.0, "2", "1"),
            log_line(BASE + 200.0, moved),
            switch_line(BASE + 500.0, "4", "2"),
        ]);
        write(&env.project.join("s.jsonl"), &session("acct-1", 300.0));
        let after_move = logins(&[("acct-1", "org-1", "4"), ("acct-2", "org-1", "2")]);
        assert_eq!(calls(&env.ledger().totals(0.0, Some("2"), &after_move)), [("1", 1), ("2", 1)]);

        // With no switch logged the active account is the current one, in
        // today's numbers whatever was moved since.
        let env = self::env();
        env.log(&[log_line(BASE + 900.0, moved)]);
        write(&env.project.join("run.jsonl"), &session("acct-2", 100.0));
        assert_eq!(calls(&env.ledger().totals(0.0, Some("4"), &after_move)), [("2", 2)]);
    }

    #[test]
    fn stored_logins_are_the_accounts_with_an_account_id() {
        let data = json!({"accounts": {
            "1": {"email": "a@example.com", "uuid": "acct-1", "organizationUuid": "org-1"},
            "2": {"uuid": "acct-2"},
            "3": {"uuid": ""},
            "4": "not a record",
            "5": {"uuid": "acct-5", "organizationUuid": null},
        }});
        let roster = Roster { data: data.as_object().unwrap().clone() };
        assert_eq!(
            stored_logins(&roster),
            logins(&[("acct-1", "org-1", "1"), ("acct-2", "", "2"), ("acct-5", "", "5")])
        );
        assert!(stored_logins(&Roster::empty()).is_empty());
    }
}
