//! Tool preferences (`settings.json`, overlaid by `settings.local.json`).
//!
//! Shape: `{"schemaVersion": 1, "<section>": {"<key>": value}}`. Reads never
//! fail and are forgiving (out-of-range numbers clamp, junk falls back to the
//! default); `cswap config set` is strict so a bad value is rejected loudly.
//! Writes go to `settings.local.json` when that file exists, so a tracked
//! `settings.json` is left untouched. Unknown keys survive writes.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::error::{Error, Result};
use crate::fsutil;
use crate::jsonio::{self, JsonRead, Object};
use crate::log;
use crate::style;

#[derive(Clone, Copy)]
pub enum Kind {
    Float(f64, f64),
    Int(i64, i64),
    Bool,
    Choice(&'static [&'static str]),
    Str,
}

#[derive(Clone, Copy)]
pub enum Default {
    Num(f64),
    Int(i64),
    Bool(bool),
    Text(&'static str),
    Unset,
}

pub struct Spec {
    pub key: &'static str,
    pub kind: Kind,
    pub default: Default,
    pub help: &'static str,
}

const STRATEGIES: &[&str] = &["best", "weekly-first", "consume-first", "priority-consume-first"];

/// The one setting that reaches outside cswap's own files: it is mirrored
/// into Claude Code's `settings.json` when set or unset.
const DIALOG_KEY: &str = "claude.disableAccountDialog";
/// Recent Claude Code stops an open session with "This session belongs to
/// another account" when the login changes under it. Any non-empty value of
/// this variable, in the process environment or in the `env` block of the
/// user's Claude Code settings, turns that check off.
pub const CLAUDE_DISABLE_ACCOUNT_DIALOG_ENV: &str = "CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG";

/// Registry order is the order `cswap config` lists keys in.
pub const SPECS: &[Spec] = &[
    Spec {
        key: "autoswitch.threshold",
        kind: Kind::Float(40.0, 99.9),
        default: Default::Num(90.0),
        help: "Switch when the 5h window (or any window, if no weekly line) reaches this pct",
    },
    Spec {
        key: "autoswitch.weeklyThreshold",
        kind: Kind::Float(50.0, 99.9),
        default: Default::Unset,
        help: "Switch line for the 7d and per-model windows (unset: threshold)",
    },
    Spec {
        key: "autoswitch.intervalSeconds",
        kind: Kind::Float(15.0, 3600.0),
        default: Default::Num(60.0),
        help: "Poll interval for the cswap auto loop, in seconds",
    },
    Spec {
        key: "autoswitch.cooldownSeconds",
        kind: Kind::Float(0.0, 86400.0),
        default: Default::Num(300.0),
        help: "Minimum seconds between proactive switches",
    },
    Spec {
        key: "autoswitch.hysteresisPct",
        kind: Kind::Float(0.0, 50.0),
        default: Default::Num(10.0),
        help: "A target must beat the active account by this many pct of headroom",
    },
    Spec {
        key: "autoswitch.strategy",
        kind: Kind::Choice(STRATEGIES),
        default: Default::Text("best"),
        help: "How auto-switch picks the target account",
    },
    Spec {
        key: "autoswitch.includeApiKeyAccounts",
        kind: Kind::Bool,
        default: Default::Bool(false),
        help: "Allow rotating onto managed API-key accounts (bill per token)",
    },
    Spec {
        key: "autoswitch.unhealthyTicks",
        kind: Kind::Int(1, 100),
        default: Default::Int(3),
        help: "Consecutive failed polls before an account is unhealthy",
    },
    Spec {
        key: "autoswitch.model",
        kind: Kind::Str,
        default: Default::Unset,
        help: "Also switch on these models' weekly limits (all, none, or names such as Fable or Fable,Opus)",
    },
    Spec {
        key: "autoswitch.limitWatch",
        kind: Kind::Bool,
        default: Default::Bool(false),
        help: "Switch at once when Claude Code reports a usage limit (read from its session logs; no usage requests)",
    },
    Spec {
        key: "autoswitch.nearLimitIntervalSeconds",
        kind: Kind::Float(30.0, 600.0),
        default: Default::Unset,
        help: "Optional usage poll interval for the active account within 2 points of its switch line while Claude Code is busy",
    },
    Spec {
        key: DIALOG_KEY,
        kind: Kind::Bool,
        default: Default::Bool(false),
        help: "Open Claude Code sessions continue after a switch without asking (sets a variable in Claude Code's settings.json)",
    },
    Spec {
        key: "ui.theme",
        kind: Kind::Choice(&["dark", "light", "auto"]),
        default: Default::Text("auto"),
        help: "Color theme",
    },
    Spec {
        key: "ui.orgTag",
        kind: Kind::Choice(&["auto", "on", "off"]),
        default: Default::Text("auto"),
        help: "Show the [org] tag beside accounts; auto only where accounts share an email",
    },
    Spec {
        key: "run.shareHistory",
        kind: Kind::Bool,
        default: Default::Bool(true),
        help: "cswap run shares one chat history across accounts",
    },
    Spec {
        key: "updates.check",
        kind: Kind::Bool,
        default: Default::Bool(true),
        help: "Reserved (read by the Python claude-swap; cswap makes no update check)",
    },
    Spec {
        key: "usage.headerProbe",
        kind: Kind::Bool,
        default: Default::Bool(false),
        help: "Reserved (read by the Python claude-swap; cswap sends no probe requests)",
    },
    Spec {
        key: "usage.fableProbe",
        kind: Kind::Bool,
        default: Default::Bool(false),
        help: "Reserved (read by the Python claude-swap; cswap sends no probe requests)",
    },
    Spec {
        key: "usage.requestLog",
        kind: Kind::Bool,
        default: Default::Bool(false),
        help: "Log one line per usage request (slot, token tag) to trace a 429 (opt-in)",
    },
];

pub fn spec(key: &str) -> Option<&'static Spec> {
    SPECS.iter().find(|s| s.key == key)
}

fn default_value(spec: &Spec) -> Value {
    match spec.default {
        Default::Num(n) => json!(n),
        Default::Int(i) => json!(i),
        Default::Bool(b) => json!(b),
        Default::Text(t) => json!(t),
        Default::Unset => Value::Null,
    }
}

fn bool_word(text: &str) -> Option<bool> {
    match text.trim().to_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Read a stored value forgivingly.
fn lenient(spec: &Spec, raw: Option<&Value>) -> Value {
    let default = default_value(spec);
    let Some(raw) = raw else { return default };
    match spec.kind {
        Kind::Float(lo, hi) => match raw {
            Value::Number(n) => match n.as_f64() {
                Some(f) if f.is_finite() => json!(f.clamp(lo, hi)),
                _ => default,
            },
            _ => default,
        },
        Kind::Int(lo, hi) => match raw {
            Value::Number(n) => match n.as_f64() {
                Some(f) if f.is_finite() => json!((f.trunc() as i64).clamp(lo, hi)),
                _ => default,
            },
            _ => default,
        },
        Kind::Bool => match raw {
            Value::Bool(b) => json!(b),
            Value::String(s) if spec.key.starts_with("autoswitch.") => {
                bool_word(s).map(|b| json!(b)).unwrap_or(default)
            }
            _ => default,
        },
        Kind::Choice(choices) => match raw.as_str() {
            Some(s) if choices.contains(&s) => json!(s),
            _ => default,
        },
        Kind::Str => match raw.as_str() {
            Some(s) if !s.trim().is_empty() => json!(s),
            _ => default,
        },
    }
}

/// Parse a value typed at `cswap config set`, strictly.
fn strict(spec: &Spec, raw: &str) -> Result<Value> {
    let key = spec.key;
    let unset_hint = if matches!(spec.default, Default::Unset) {
        format!("; use 'cswap config unset {key}' to clear it")
    } else {
        String::new()
    };
    match spec.kind {
        Kind::Bool => bool_word(raw)
            .map(|b| json!(b))
            .ok_or_else(|| Error::Config(format!("{key} expects true or false (or 1/0, yes/no, on/off), got '{raw}'"))),
        Kind::Choice(choices) => {
            if choices.contains(&raw) {
                Ok(json!(raw))
            } else {
                Err(Error::Config(format!("{key} must be one of: {}", choices.join(", "))))
            }
        }
        Kind::Str => {
            let text = raw.trim();
            if text.is_empty() {
                Err(Error::Config(format!(
                    "{key} expects a non-empty value; use 'cswap config unset {key}' to clear it"
                )))
            } else {
                Ok(json!(text))
            }
        }
        Kind::Float(lo, hi) => {
            let v: f64 = raw
                .trim()
                .parse()
                .ok()
                .filter(|f: &f64| f.is_finite())
                .ok_or_else(|| Error::Config(format!("{key} expects a number, got '{raw}'{unset_hint}")))?;
            if !(lo..=hi).contains(&v) {
                return Err(Error::Config(format!(
                    "{key} must be between {} and {}",
                    crate::usage::fmt_g(lo),
                    crate::usage::fmt_g(hi)
                )));
            }
            Ok(json!(v))
        }
        Kind::Int(lo, hi) => {
            let v: i64 = raw
                .trim()
                .parse()
                .map_err(|_| Error::Config(format!("{key} expects an integer, got '{raw}'{unset_hint}")))?;
            if !(lo..=hi).contains(&v) {
                return Err(Error::Config(format!("{key} must be between {lo} and {hi}")));
            }
            Ok(json!(v))
        }
    }
}

/// `(none)`, `true`, `90`, `99.9`, `best`.
pub fn format_value(v: &Value) -> String {
    match v {
        Value::Null => "(none)".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.as_f64().map(crate::usage::fmt_g).unwrap_or_else(|| n.to_string()),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

pub struct Settings {
    root: PathBuf,
    /// `settings.json` overlaid by `settings.local.json`.
    merged: Object,
}

fn read_file(path: &Path) -> Object {
    match jsonio::read_object(path) {
        JsonRead::Ok(map) => map,
        JsonRead::Absent => Object::new(),
        JsonRead::Unreadable(why) => {
            log::warn(format!("{} {why}; using defaults", path.display()));
            Object::new()
        }
    }
}

fn overlay(base: &mut Object, top: Object) {
    for (k, v) in top {
        match (base.get_mut(&k), v) {
            (Some(Value::Object(existing)), Value::Object(incoming)) => {
                for (ik, iv) in incoming {
                    existing.insert(ik, iv);
                }
            }
            (_, v) => {
                base.insert(k, v);
            }
        }
    }
}

impl Settings {
    pub fn main_path(root: &Path) -> PathBuf {
        root.join("settings.json")
    }

    pub fn local_path(root: &Path) -> PathBuf {
        root.join("settings.local.json")
    }

    pub fn load(root: &Path) -> Settings {
        let mut merged = read_file(&Self::main_path(root));
        overlay(&mut merged, read_file(&Self::local_path(root)));
        Settings { root: root.to_path_buf(), merged }
    }

    /// Where `config set` writes: the local file once it exists (a dangling
    /// symlink counts), else `settings.json`.
    pub fn write_path(&self) -> PathBuf {
        let local = Self::local_path(&self.root);
        if std::fs::symlink_metadata(&local).is_ok() {
            local
        } else {
            Self::main_path(&self.root)
        }
    }

    fn raw(&self, key: &str) -> Option<&Value> {
        let (section, name) = key.split_once('.')?;
        self.merged.get(section)?.as_object()?.get(name)
    }

    pub fn is_set(&self, key: &str) -> bool {
        self.raw(key).is_some()
    }

    /// The effective value of a known key.
    pub fn get(&self, key: &str) -> Value {
        match spec(key) {
            Some(s) => lenient(s, self.raw(key)),
            None => Value::Null,
        }
    }

    /// A boolean the user stored, as stored: `None` when the key is unset or
    /// holds something else.
    pub fn stored_bool(&self, key: &str) -> Option<bool> {
        self.raw(key).and_then(Value::as_bool)
    }

    pub fn get_f64(&self, key: &str) -> f64 {
        self.get(key).as_f64().unwrap_or(0.0)
    }

    pub fn get_opt_f64(&self, key: &str) -> Option<f64> {
        self.get(key).as_f64()
    }

    pub fn get_bool(&self, key: &str) -> bool {
        self.get(key).as_bool().unwrap_or(false)
    }

    pub fn get_string(&self, key: &str) -> String {
        self.get(key).as_str().unwrap_or("").to_string()
    }

    /// Keys in the files that nothing reads, with a suggestion when one is
    /// close: `(key, suggestion, belongs_in_section)`.
    pub fn unrecognized(&self) -> Vec<(String, Option<String>, bool)> {
        let sections: Vec<&str> = {
            let mut s: Vec<&str> = SPECS.iter().filter_map(|s| s.key.split('.').next()).collect();
            s.dedup();
            s
        };
        let mut out = Vec::new();
        for (name, value) in &self.merged {
            if name == "schemaVersion" {
                continue;
            }
            if !sections.contains(&name.as_str()) {
                if spec(name).is_some() {
                    // A valid dotted key written flat at the top level.
                    out.push((name.clone(), Some(name.clone()), true));
                } else {
                    out.push((name.clone(), nearest(name, &sections).map(str::to_string), false));
                }
                continue;
            }
            let Some(section) = value.as_object() else { continue };
            let valid: Vec<&str> = SPECS
                .iter()
                .filter_map(|s| s.key.strip_prefix(name.as_str()).and_then(|r| r.strip_prefix('.')))
                .collect();
            for key in section.keys() {
                if !valid.contains(&key.as_str()) {
                    let suggestion = nearest(key, &valid).map(|n| format!("{name}.{n}"));
                    out.push((format!("{name}.{key}"), suggestion, false));
                }
            }
        }
        out
    }
}

fn edit_distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            cur.push((prev[j] + usize::from(ca != cb)).min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

/// The only valid name `given` is a case-insensitive prefix of (3+ chars),
/// else a near-identical spelling.
fn nearest<'a>(given: &str, valid: &[&'a str]) -> Option<&'a str> {
    let lower = given.to_lowercase();
    if lower.len() >= 3 {
        let prefixed: Vec<&&str> = valid.iter().filter(|v| v.to_lowercase().starts_with(&lower)).collect();
        if prefixed.len() == 1 {
            return Some(prefixed[0]);
        }
    }
    valid
        .iter()
        .map(|v| (edit_distance(&lower, &v.to_lowercase()), *v))
        // One slip in a name of five or more characters, or 10% of a long one.
        .filter(|(d, v)| (*d <= 1 && v.len() >= 5) || *d * 10 <= v.len().max(given.len()))
        .min_by_key(|(d, _)| *d)
        .map(|(_, v)| v)
}

fn describe_unrecognized(key: &str, suggestion: &Option<String>, flat: bool) -> String {
    let mut text = format!("'{key}' is not a key this version reads, so it has no effect");
    match (suggestion, flat) {
        (Some(_), true) => {
            let (section, name) = key.split_once('.').unwrap_or((key, ""));
            text.push_str(&format!("; it belongs inside '{section}' as '{name}'"));
        }
        (Some(s), false) => text.push_str(&format!("; did you mean {s}?")),
        _ => {}
    }
    text
}

fn unknown_key(key: &str) -> Error {
    let keys: Vec<&str> = SPECS.iter().map(|s| s.key).collect();
    Error::Config(format!("unknown setting '{key}'\nValid keys: {}", keys.join(", ")))
}

/// Read the file `config set`/`unset` is about to rewrite, strictly.
fn read_for_write(path: &Path) -> Result<Object> {
    match fsutil::read_optional(path) {
        Ok(None) => Ok(Object::new()),
        Err(e) => Err(Error::Config(format!("could not read {}: {e}", path.display()))),
        Ok(Some(bytes)) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(map)) => Ok(map),
            Ok(_) => Err(Error::Config(format!(
                "{} is not a JSON object; fix or delete it before changing settings",
                path.display()
            ))),
            Err(e) => Err(Error::Config(format!(
                "{} is not valid JSON ({e}); fix or delete it before changing settings",
                path.display()
            ))),
        },
    }
}

fn write_settings(path: &Path, mut doc: Object) -> Result<()> {
    if !doc.contains_key("schemaVersion") {
        let mut with_version = Object::new();
        with_version.insert("schemaVersion".into(), json!(1));
        with_version.append(&mut doc);
        doc = with_version;
    }
    if let Some(parent) = path.parent() {
        fsutil::create_private_dir(parent)?;
    }
    jsonio::write_object(path, &doc)
}

/// Claude Code's own user settings file for this environment.
pub fn claude_settings_path() -> PathBuf {
    crate::paths::claude_config_home().join("settings.json")
}

/// Set or remove `env.CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG` in Claude Code's
/// settings file. Returns whether the file changed.
///
/// The file is the user's, not cswap's: every other key and `env` entry is
/// kept in its place, the file keeps its mode (0644 when created), a symlink
/// is written through, and nothing is written when there is nothing to
/// change or when the file cannot be read as a JSON object.
pub fn apply_disable_account_dialog(path: &Path, disable: bool) -> Result<bool> {
    let shown = path.display();
    let mut doc = match fsutil::read_optional(path) {
        Ok(None) => Object::new(),
        Err(e) => return Err(Error::Config(format!("could not read {shown}: {e}"))),
        Ok(Some(bytes)) if bytes.trim_ascii().is_empty() => Object::new(),
        Ok(Some(bytes)) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(map)) => map,
            Ok(_) => return Err(Error::Config(format!("{shown} is not a JSON object; fix it and run this again"))),
            Err(e) => return Err(Error::Config(format!("{shown} is not valid JSON ({e}); fix it and run this again"))),
        },
    };
    if doc.get("env").is_some_and(|env| !env.is_object()) {
        return Err(Error::Config(format!("{shown}: \"env\" is not a JSON object; fix it and run this again")));
    }
    let var = CLAUDE_DISABLE_ACCOUNT_DIALOG_ENV;
    if disable {
        let env = doc.entry("env").or_insert_with(|| json!({}));
        let Some(env) = env.as_object_mut() else { return Ok(false) };
        if env.get(var) == Some(&json!("1")) {
            return Ok(false);
        }
        // Any other value is replaced, in its place.
        env.insert(var.to_string(), json!("1"));
    } else {
        let Some(env) = doc.get_mut("env").and_then(Value::as_object_mut) else { return Ok(false) };
        // Order-preserving removal: the plain one moves the last key up.
        if env.shift_remove(var).is_none() {
            return Ok(false);
        }
        if env.is_empty() {
            doc.shift_remove("env");
        }
    }
    let unwritable = |e: &dyn std::fmt::Display| Error::Config(format!("could not write {shown}: {e}"));
    let text = serde_json::to_string_pretty(&Value::Object(doc)).map_err(|e| unwritable(&e))?;
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).map(|m| m.permissions().mode() & 0o7777).unwrap_or(0o644)
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| unwritable(&e))?;
    }
    fsutil::atomic_write(path, format!("{text}\n").as_bytes(), true).map_err(|e| unwritable(&e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // The publish creates owner-only files; this one keeps its own mode.
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
    Ok(true)
}

/// Whether Claude Code's account check is already off for sessions started
/// from this environment.
fn account_dialog_disabled() -> bool {
    if std::env::var_os(CLAUDE_DISABLE_ACCOUNT_DIALOG_ENV).is_some_and(|v| !v.is_empty()) {
        return true;
    }
    jsonio::read_object_lenient(&claude_settings_path())
        .and_then(|doc| {
            doc.get("env")
                .and_then(Value::as_object)
                .and_then(|env| env.get(CLAUDE_DISABLE_ACCOUNT_DIALOG_ENV))
                .cloned()
        })
        .is_some_and(|v| crate::roster::truthy(&v))
}

/// The note `cswap auto` prints when open sessions may stop after a switch:
/// due unless the user turned the setting off on purpose, or the check is
/// already disabled.
pub fn account_dialog_hint(settings: &Settings) -> Option<&'static str> {
    if settings.stored_bool(DIALOG_KEY) == Some(false) || account_dialog_disabled() {
        return None;
    }
    Some(
        "Claude Code may pause open sessions after an account switch. For unattended use, run `cswap config set \
         claude.disableAccountDialog true` before starting Claude Code, or set it to false to hide this note.",
    )
}

/// Write one key of cswap's own settings file, or remove it with `None`.
fn store_setting(path: &Path, spec: &Spec, value: Option<&Value>) -> Result<()> {
    let mut doc = read_for_write(path)?;
    let (section, name) = spec.key.split_once('.').expect("dotted key");
    match value {
        Some(value) => {
            if !doc.get(section).is_some_and(Value::is_object) {
                doc.insert(section.to_string(), json!({}));
            }
            if let Some(Value::Object(sec)) = doc.get_mut(section) {
                sec.insert(name.to_string(), value.clone());
            }
        }
        None => {
            if let Some(Value::Object(sec)) = doc.get_mut(section) {
                sec.shift_remove(name);
                if sec.is_empty() {
                    doc.shift_remove(section);
                }
            }
        }
    }
    write_settings(path, doc)
}

/// Carry a change of `claude.disableAccountDialog` into Claude Code's
/// settings file. If that file cannot be edited, cswap's own key goes back to
/// what it was, so the two never disagree about what was asked for.
fn mirror_account_dialog(path: &Path, spec: &Spec, disable: bool, stored_before: Option<&Value>) -> Result<()> {
    let target = claude_settings_path();
    let changed = match apply_disable_account_dialog(&target, disable) {
        Ok(changed) => changed,
        Err(e) => {
            let _ = store_setting(path, spec, stored_before);
            return Err(e);
        }
    };
    if changed {
        let home = crate::paths::home_dir();
        let shown = match target.strip_prefix(&home) {
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => target.display().to_string(),
        };
        let var = CLAUDE_DISABLE_ACCOUNT_DIALOG_ENV;
        let note = if disable {
            format!(
                "Set {var}=1 in {shown}. Claude Code sessions started from now on continue after a switch without \
                 asking, which shares the conversation's history with the account switched to."
            )
        } else {
            format!("Removed {var} from {shown}. Claude Code sessions started from now on ask again.")
        };
        eprintln!("{}", style::muted(&note));
    }
    Ok(())
}

/// What the write file itself stores for a key.
fn stored_in(path: &Path, spec: &Spec) -> Result<Option<Value>> {
    let doc = read_for_write(path)?;
    let (section, name) = spec.key.split_once('.').expect("dotted key");
    Ok(doc.get(section).and_then(Value::as_object).and_then(|s| s.get(name)).cloned())
}

/// `cswap config [list | get KEY | set KEY VALUE | unset KEY | path]`.
pub fn run_config(root: &Path, args: &[String], json_out: bool) -> Result<()> {
    let settings = Settings::load(root);
    let action = args.first().map(String::as_str).unwrap_or("list");
    if json_out && !matches!(action, "list" | "get") {
        return Err(Error::Validation("--json can only be used with list or get".into()));
    }
    match action {
        "list" => {
            if json_out {
                let rows: Vec<Value> = SPECS
                    .iter()
                    .map(|s| json!({"key": s.key, "value": settings.get(s.key), "isSet": settings.is_set(s.key)}))
                    .collect();
                let unrecognized: Vec<Value> = settings
                    .unrecognized()
                    .into_iter()
                    .map(|(key, suggestion, _)| json!({"key": key, "suggestion": suggestion}))
                    .collect();
                let doc = json!({
                    "schemaVersion": 1,
                    "path": settings.write_path().display().to_string(),
                    "settings": rows,
                    "unrecognized": unrecognized,
                });
                println!("{}", jsonio::to_pretty(&doc));
                return Ok(());
            }
            let kw = SPECS.iter().map(|s| s.key.len()).max().unwrap_or(0);
            let values: Vec<String> = SPECS.iter().map(|s| format_value(&settings.get(s.key))).collect();
            let vw = values.iter().map(String::len).max().unwrap_or(0);
            for (spec, value) in SPECS.iter().zip(&values) {
                let mut line = format!("{:<kw$}  {:<vw$}", spec.key, value);
                if !settings.is_set(spec.key) {
                    line.push_str(&format!("  {}", style::dimmed("(default)")));
                }
                crate::out!("{line}");
            }
            for (key, suggestion, flat) in settings.unrecognized() {
                style::warning_err(&format!(
                    "Warning: settings.json: {}",
                    describe_unrecognized(&key, &suggestion, flat)
                ));
            }
            Ok(())
        }
        "get" => {
            let key = args.get(1).ok_or_else(|| Error::Validation("config get needs a KEY".into()))?;
            let spec = spec(key).ok_or_else(|| unknown_key(key))?;
            let value = settings.get(spec.key);
            if json_out {
                let doc =
                    json!({"schemaVersion": 1, "key": spec.key, "value": value, "isSet": settings.is_set(spec.key)});
                println!("{}", jsonio::to_pretty(&doc));
            } else {
                crate::out!("{}", format_value(&value));
            }
            Ok(())
        }
        "set" => {
            let (Some(key), Some(raw)) = (args.get(1), args.get(2)) else {
                return Err(Error::Validation("config set needs KEY and VALUE".into()));
            };
            let spec = spec(key).ok_or_else(|| unknown_key(key))?;
            let value = strict(spec, raw)?;
            let path = settings.write_path();
            // A corrupt cswap file fails here, before Claude's is looked at.
            let stored_before = stored_in(&path, spec)?;
            store_setting(&path, spec, Some(&value))?;
            if spec.key == DIALOG_KEY {
                mirror_account_dialog(&path, spec, value == json!(true), stored_before.as_ref())?;
            }
            crate::out!("{} = {}", spec.key, format_value(&value));
            Ok(())
        }
        "unset" => {
            let key = args.get(1).ok_or_else(|| Error::Validation("config unset needs a KEY".into()))?;
            let spec = spec(key).ok_or_else(|| unknown_key(key))?;
            let path = settings.write_path();
            let stored_before = stored_in(&path, spec)?;
            let before = settings.get(spec.key);
            if stored_before.is_none() {
                let message = if settings.is_set(spec.key) {
                    format!("{} is set in settings.json, which this command does not write; nothing to do", spec.key)
                } else {
                    format!("{} is not set; nothing to do", spec.key)
                };
                eprintln!("{}", style::muted(&message));
                return Ok(());
            }
            store_setting(&path, spec, None)?;
            let after = Settings::load(root);
            // Only a change of the effective value reaches Claude's file: a
            // variable added there by hand survives the unset of a key that
            // was never true.
            if spec.key == DIALOG_KEY && after.get(spec.key) != before {
                mirror_account_dialog(&path, spec, after.get_bool(spec.key), stored_before.as_ref())?;
            }
            if after.is_set(spec.key) {
                crate::out!("{} unset (now {}, from settings.json)", spec.key, format_value(&after.get(spec.key)));
            } else {
                crate::out!("{} unset (default: {})", spec.key, format_value(&default_value(spec)));
            }
            Ok(())
        }
        "path" => {
            crate::out!("{}", settings.write_path().display());
            Ok(())
        }
        other => {
            Err(Error::Validation(format!("unknown config action '{other}' (expected list, get, set, unset or path)")))
        }
    }
}

pub fn help_text() -> String {
    let mut out =
        String::from("usage: cswap config [--json] [list | get KEY | set KEY VALUE | unset KEY | path]\n\nSettings:\n");
    for s in SPECS {
        let range = match s.kind {
            Kind::Float(lo, hi) => format!("{}–{}", crate::usage::fmt_g(lo), crate::usage::fmt_g(hi)),
            Kind::Int(lo, hi) => format!("{lo}–{hi}"),
            Kind::Bool => "true|false|on|off".into(),
            Kind::Choice(c) => c.join("|"),
            Kind::Str => "text".into(),
        };
        out.push_str(&format!("  {:<34} {} (default {}; {})\n", s.key, s.help, format_value(&default_value(s)), range));
    }
    out
}

/// Parse an `autoswitch.model` / `--model` value: `all`, a comma-separated
/// list of model display names, or `none` (`off`) for the account-wide
/// windows only.
pub fn parse_models(raw: &str) -> Vec<String> {
    let value = raw.trim();
    if value.eq_ignore_ascii_case("none") || value.eq_ignore_ascii_case("off") {
        return Vec::new();
    }
    crate::usage::parse_model_names(value)
}

/// The resolved `autoswitch.*` section, with CLI overrides applied.
#[derive(Debug, Clone, PartialEq)]
pub struct AutoSettings {
    pub threshold: f64,
    pub weekly_threshold: Option<f64>,
    pub interval_seconds: f64,
    pub cooldown_seconds: f64,
    pub hysteresis_pct: f64,
    pub strategy: String,
    pub include_api_key_accounts: bool,
    pub unhealthy_ticks: i64,
    pub model: Option<String>,
    /// React to the limit records Claude Code writes, without polling.
    pub limit_watch: bool,
    /// The tightest usage poll interval for the active account near its line.
    pub near_limit_interval_seconds: f64,
}

impl AutoSettings {
    pub fn from(settings: &Settings) -> AutoSettings {
        AutoSettings {
            threshold: settings.get_f64("autoswitch.threshold"),
            weekly_threshold: settings.get_opt_f64("autoswitch.weeklyThreshold"),
            interval_seconds: settings.get_f64("autoswitch.intervalSeconds"),
            cooldown_seconds: settings.get_f64("autoswitch.cooldownSeconds"),
            hysteresis_pct: settings.get_f64("autoswitch.hysteresisPct"),
            strategy: settings.get_string("autoswitch.strategy"),
            include_api_key_accounts: settings.get_bool("autoswitch.includeApiKeyAccounts"),
            unhealthy_ticks: settings.get("autoswitch.unhealthyTicks").as_i64().unwrap_or(3),
            model: Some(settings.get_string("autoswitch.model")).filter(|m| !m.is_empty()),
            limit_watch: settings.get_bool("autoswitch.limitWatch"),
            near_limit_interval_seconds: settings.get_f64("autoswitch.nearLimitIntervalSeconds"),
        }
    }

    /// The per-model weekly windows that count.
    pub fn models(&self) -> Vec<String> {
        self.model.as_deref().map(parse_models).unwrap_or_default()
    }

    /// Clamp a CLI override into the key's range, like a stored value.
    pub fn clamp(key: &str, value: f64) -> f64 {
        match spec(key).map(|s| s.kind) {
            Some(Kind::Float(lo, hi)) if value.is_finite() => value.clamp(lo, hi),
            _ => value,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, name: &str, body: Value) {
        std::fs::write(root.join(name), body.to_string()).unwrap();
    }

    #[test]
    fn defaults_and_lenient_clamping() {
        let dir = tempfile::tempdir().unwrap();
        let s = Settings::load(dir.path());
        assert_eq!(s.get_f64("autoswitch.threshold"), 90.0);
        assert_eq!(s.get_string("autoswitch.strategy"), "best");
        let auto = AutoSettings::from(&s);
        assert!(auto.models().is_empty());
        assert!(!auto.limit_watch);
        assert_eq!(auto.near_limit_interval_seconds, 0.0);
        assert_eq!(s.get_opt_f64("autoswitch.weeklyThreshold"), None);
        assert!(s.get_bool("run.shareHistory"));
        write(
            dir.path(),
            "settings.json",
            json!({"autoswitch": {"threshold": 150, "strategy": "bogus", "unhealthyTicks": 0, "includeApiKeyAccounts": "yes"},
                   "run": {"shareHistory": "no"}}),
        );
        let s = Settings::load(dir.path());
        assert_eq!(s.get_f64("autoswitch.threshold"), 99.9);
        assert_eq!(s.get_string("autoswitch.strategy"), "best");
        assert_eq!(s.get("autoswitch.unhealthyTicks"), json!(1));
        assert!(s.get_bool("autoswitch.includeApiKeyAccounts"));
        // A non-boolean outside the autoswitch section falls back to the default.
        assert!(s.get_bool("run.shareHistory"));
    }

    #[test]
    fn local_file_overlays_key_by_key_and_takes_writes() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "settings.json", json!({"autoswitch": {"threshold": 80, "cooldownSeconds": 60}}));
        let s = Settings::load(dir.path());
        assert_eq!(s.write_path(), dir.path().join("settings.json"));
        write(dir.path(), "settings.local.json", json!({"autoswitch": {"threshold": 70}}));
        let s = Settings::load(dir.path());
        assert_eq!(s.get_f64("autoswitch.threshold"), 70.0);
        assert_eq!(s.get_f64("autoswitch.cooldownSeconds"), 60.0);
        assert_eq!(s.write_path(), dir.path().join("settings.local.json"));
    }

    #[test]
    fn set_is_strict_and_preserves_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "settings.json", json!({"custom": {"x": 1}}));
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(run_config(dir.path(), &args(&["set", "autoswitch.threshold", "150"]), false).is_err());
        assert!(run_config(dir.path(), &args(&["set", "autoswitch.nope", "1"]), false).is_err());
        assert!(run_config(dir.path(), &args(&["set", "run.shareHistory", "maybe"]), false).is_err());
        run_config(dir.path(), &args(&["set", "autoswitch.threshold", "80"]), false).unwrap();
        let doc: Value = serde_json::from_slice(&std::fs::read(dir.path().join("settings.json")).unwrap()).unwrap();
        assert_eq!(doc["schemaVersion"], 1);
        assert_eq!(doc["custom"]["x"], 1);
        assert_eq!(doc["autoswitch"]["threshold"].as_f64(), Some(80.0));
        run_config(dir.path(), &args(&["unset", "autoswitch.threshold"]), false).unwrap();
        let doc: Value = serde_json::from_slice(&std::fs::read(dir.path().join("settings.json")).unwrap()).unwrap();
        assert!(doc.get("autoswitch").is_none());
    }

    #[test]
    fn unrecognized_keys_get_suggestions() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "settings.json",
            json!({"autoswitch": {"treshold": 80}, "autoswitch.threshold": 80, "zzz": 1}),
        );
        let found = Settings::load(dir.path()).unrecognized();
        assert!(found.contains(&("autoswitch.treshold".into(), Some("autoswitch.threshold".into()), false)));
        assert!(found.contains(&("autoswitch.threshold".into(), Some("autoswitch.threshold".into()), true)));
        assert!(found.contains(&("zzz".into(), None, false)));
    }

    #[test]
    fn value_formatting() {
        assert_eq!(format_value(&json!(90.0)), "90");
        assert_eq!(format_value(&json!(99.9)), "99.9");
        assert_eq!(format_value(&Value::Null), "(none)");
        assert_eq!(format_value(&json!(false)), "false");
        assert_eq!(format_value(&json!("best")), "best");
    }
}
