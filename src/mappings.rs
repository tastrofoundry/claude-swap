//! Directory-to-account mappings (`cswap map`): a bare `cswap run` inside a
//! mapped directory launches that directory's account.
//!
//! Stored in `mappings.json`, keyed by normalized absolute path. A mapping
//! names an identity `(email, organizationUuid)`, not a slot number, so it
//! survives `swap` and `move`. Mappings are per-machine.

use std::path::{Component, Path, PathBuf};

use serde_json::{json, Value};

use crate::app::App;
use crate::error::Result;
use crate::fsutil;
use crate::jsonio::{self, Object};
use crate::paths;
use crate::roster::{org_tag_shown, Roster};
use crate::style::{self, accent, bold, dimmed, muted};
use crate::timefmt;

fn file(app: &App) -> PathBuf {
    app.paths.root.join("mappings.json")
}

fn load(app: &App) -> Object {
    jsonio::read_object_lenient(&file(app))
        .and_then(|doc| doc.get("mappings").and_then(Value::as_object).cloned())
        .unwrap_or_default()
}

fn save(app: &App, mappings: Object) -> Result<()> {
    fsutil::create_private_dir(&app.paths.root)?;
    let mut doc = Object::new();
    doc.insert("schemaVersion".into(), json!(1));
    doc.insert("mappings".into(), Value::Object(mappings));
    jsonio::write_object(&file(app), &doc)
}

/// Expand `~`, make absolute, resolve symlinks as far as the path exists and
/// collapse `.`/`..` in the remainder.
pub fn normalize_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    let expanded = if text == "~" {
        paths::home_dir()
    } else if let Some(rest) = text.strip_prefix("~/") {
        paths::home_dir().join(rest)
    } else {
        path.to_path_buf()
    };
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join(expanded)
    };
    // Lexical cleanup first, so `..` is collapsed even where nothing exists.
    let mut clean = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                clean.pop();
            }
            other => clean.push(other.as_os_str()),
        }
    }
    // Resolve the longest existing prefix; keep the rest as written.
    let mut existing = clean.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(resolved) = std::fs::canonicalize(&existing) {
            let mut out = resolved;
            for part in tail.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match existing.file_name().map(|n| n.to_os_string()) {
            Some(name) => {
                tail.push(name);
                existing.pop();
            }
            None => return clean,
        }
    }
}

/// The mapping covering `dir`: among keys equal to or an ancestor of it, the
/// longest wins.
fn resolve(mappings: &Object, dir: &Path) -> Option<(String, String, String)> {
    let dir = normalize_path(dir);
    mappings
        .iter()
        .filter(|(key, _)| {
            dir.starts_with(Path::new(key))
                || dir.ancestors().any(|ancestor| crate::fsutil::same_directory(ancestor, Path::new(key)))
        })
        .max_by_key(|(key, _)| key.len())
        .and_then(|(key, value)| {
            let entry = value.as_object()?;
            Some((
                key.clone(),
                jsonio::get_str(entry, "email").to_string(),
                jsonio::get_str(entry, "organizationUuid").to_string(),
            ))
        })
}

/// `(slot, email, org)` for a directory: `(None, None, "")` when nothing
/// covers it, `(None, email, org)` when it is mapped to an account that no
/// longer exists. The email and organization are what the mapping names, so
/// a launch can check the slot still holds that account when it gets there.
pub fn account_for_directory(app: &App, dir: &Path) -> (Option<String>, Option<String>, String) {
    let Some((_, email, org)) = resolve(&load(app), dir) else {
        return (None, None, String::new());
    };
    let slot = app.roster().ok().flatten().and_then(|r| r.find_slot(&email, &org));
    (slot, Some(email), org)
}

/// Drop every mapping for an identity that left the roster for good.
pub fn prune_account(app: &App, email: &str, org_uuid: &str) -> usize {
    let mut mappings = load(app);
    let before = mappings.len();
    mappings.retain(|_, v| {
        v.as_object().is_none_or(|e| {
            !(jsonio::get_str(e, "email") == email && jsonio::get_str(e, "organizationUuid") == org_uuid)
        })
    });
    let pruned = before - mappings.len();
    if pruned > 0 && save(app, mappings).is_ok() {
        crate::out!("{}", dimmed(&format!("Removed {pruned} directory mapping(s) for this account")));
    }
    pruned
}

fn list(app: &App) -> Result<()> {
    let mappings = load(app);
    if mappings.is_empty() {
        crate::out!("{}", dimmed("No directory mappings yet."));
        crate::out!("{}", muted("Map one with: cswap map <NUM|EMAIL> [PATH]"));
        return Ok(());
    }
    let roster = app.roster()?.unwrap_or_else(Roster::empty);
    let emails = roster.all_emails();
    let mode = app.settings.get_string("ui.orgTag");
    crate::out!("{}", bold("Directory mappings:"));
    let mut keys: Vec<&String> = mappings.keys().collect();
    keys.sort();
    for key in keys {
        let Some(entry) = mappings[key].as_object() else { continue };
        let email = jsonio::get_str(entry, "email");
        let org = jsonio::get_str(entry, "organizationUuid");
        match roster.find_slot(email, org) {
            Some(slot) => {
                let tag = if org_tag_shown(&mode, email, &emails) {
                    format!(" {}", muted(&format!("[{}]", roster.display_tag(&slot))))
                } else {
                    String::new()
                };
                crate::out!("  {key} {} {slot}: {email}{tag}", dimmed("→"));
            }
            None => crate::out!("  {key} {} {email} {}", dimmed("→"), muted("(account removed)")),
        }
    }
    Ok(())
}

/// `cswap map [ACCOUNT] [PATH]`.
pub fn cmd_map(app: &App, account: Option<&str>, path: Option<&str>) -> Result<()> {
    let Some(account) = account else {
        return list(app);
    };
    let roster = app.roster_required()?;
    let num = roster.resolve_existing(account)?;
    let email = roster.email(&num);
    let target = match path {
        Some(p) => PathBuf::from(p),
        None => std::env::current_dir()?,
    };
    let normalized = normalize_path(&target);
    if !normalized.is_dir() {
        style::warning(&format!("Warning: {} is not an existing directory (mapping it anyway)", target.display()));
    }
    let key = normalized.display().to_string();
    let mut mappings = load(app);
    let previous = mappings
        .get(&key)
        .and_then(Value::as_object)
        .map(|e| jsonio::get_str(e, "email").to_string())
        .filter(|prev| *prev != email);
    mappings.insert(
        key.clone(),
        json!({"email": email, "organizationUuid": roster.org_uuid(&num), "added": timefmt::timestamp()}),
    );
    save(app, mappings)?;
    let was = previous.map(|p| format!(" {}", muted(&format!("(was {p})")))).unwrap_or_default();
    crate::out!("{} {key} → Account-{num} ({email}){was}", accent("Mapped"));
    Ok(())
}

/// `cswap unmap [PATH]`.
pub fn cmd_unmap(app: &App, path: Option<&str>) -> Result<()> {
    let target = match path {
        Some(p) => PathBuf::from(p),
        None => std::env::current_dir()?,
    };
    let key = normalize_path(&target).display().to_string();
    let mut mappings = load(app);
    if mappings.remove(&key).is_some() {
        save(app, mappings)?;
        crate::out!("{} {key}", accent("Unmapped"));
    } else {
        crate::out!("{}", dimmed(&format!("No mapping for {key}")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_mapped_ancestor_wins() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let work = root.join("work");
        let client = work.join("client");
        std::fs::create_dir_all(client.join("src")).unwrap();
        let mut mappings = Object::new();
        mappings.insert(work.display().to_string(), json!({"email": "w@x.com", "organizationUuid": ""}));
        mappings.insert(client.display().to_string(), json!({"email": "c@x.com", "organizationUuid": "org"}));
        let hit = resolve(&mappings, &client.join("src")).unwrap();
        assert_eq!((hit.1.as_str(), hit.2.as_str()), ("c@x.com", "org"));
        assert_eq!(resolve(&mappings, &work.join("other")).unwrap().1, "w@x.com");
        assert!(resolve(&mappings, &root).is_none());
        // A sibling whose name merely shares a prefix is not a child.
        std::fs::create_dir_all(root.join("workshop")).unwrap();
        assert!(resolve(&mappings, &root.join("workshop")).is_none());
    }

    #[test]
    fn normalize_collapses_dots_and_keeps_missing_tails() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("a")).unwrap();
        assert_eq!(normalize_path(&root.join("a/./b/../c")), root.join("a/c"));
        assert_eq!(normalize_path(&root.join("a/missing/deeper")), root.join("a/missing/deeper"));
    }
}
