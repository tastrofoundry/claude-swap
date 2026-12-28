//! JSON file helpers that keep "absent" and "unreadable" apart.
//!
//! The distinction is the whole point: an absent `~/.claude.json` or
//! `sequence.json` is a genuine empty start, while one that exists but cannot
//! be parsed is a file that must not be overwritten unread.

use std::path::Path;

use serde_json::{Map, Value};

use crate::error::{Error, Result};
use crate::fsutil;
use crate::log;

pub type Object = Map<String, Value>;

pub enum JsonRead {
    Absent,
    Unreadable(String),
    Ok(Object),
}

pub fn read_object(path: &Path) -> JsonRead {
    let bytes = match fsutil::read_optional(path) {
        Ok(None) => return JsonRead::Absent,
        Ok(Some(b)) => b,
        Err(e) => return JsonRead::Unreadable(format!("could not be read ({e})")),
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(map)) => JsonRead::Ok(map),
        Ok(other) => JsonRead::Unreadable(format!("holds {}, not a JSON object", type_name(&other))),
        Err(e) => JsonRead::Unreadable(format!("could not be parsed ({e})")),
    }
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// `None` when the file is absent *or* unreadable (logged).
pub fn read_object_lenient(path: &Path) -> Option<Object> {
    match read_object(path) {
        JsonRead::Ok(map) => Some(map),
        JsonRead::Absent => None,
        JsonRead::Unreadable(why) => {
            log::warn(format!("{} {why}", path.display()));
            None
        }
    }
}

/// `Ok(None)` only when the file is absent; an unreadable file is an error.
pub fn read_object_strict(path: &Path) -> Result<Option<Object>> {
    match read_object(path) {
        JsonRead::Ok(map) => Ok(Some(map)),
        JsonRead::Absent => Ok(None),
        JsonRead::Unreadable(why) => Err(Error::Config(format!(
            "{} exists but {why}. Repair or move it, then retry — refusing to overwrite it unread.",
            path.display()
        ))),
    }
}

/// Two-space indented JSON, the layout Claude Code and claude-swap write.
pub fn to_pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string())
}

/// Write a JSON object atomically (0600 temp beside the target, rename).
pub fn write_object(path: &Path, data: &Object) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(data).map_err(|e| Error::Config(format!("Generated invalid JSON: {e}")))?;
    fsutil::atomic_write_text(path, &text)?;
    Ok(())
}

pub fn get_str<'a>(map: &'a Object, key: &str) -> &'a str {
    map.get(key).and_then(Value::as_str).unwrap_or("")
}
