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

/// `path` without the case and Unicode form that macOS ignores.
fn fold(path: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    path.to_lowercase().nfc().collect()
}

/// The key stored for the normalized `path`, in whatever spelling.
///
/// A key that differs only in case or Unicode form counts when both name the
/// same directory on disk, which they don't on a case-sensitive volume. No
/// other key is looked up on disk, so a mapped directory on an unreachable
/// volume cannot hold up the lookup of an unrelated one.
fn find_key(mappings: &Object, path: &str) -> Option<String> {
    if mappings.contains_key(path) {
        return Some(path.to_string());
    }
    let folded = fold(path);
    mappings
        .keys()
        .find(|key| fold(key) == folded && crate::fsutil::same_directory(Path::new(key), Path::new(path)))
        .cloned()
}

/// The mapping covering `dir`: the search goes from `dir` up to the root, so
/// nested folders inherit the closest mapping.
fn resolve(mappings: &Object, dir: &Path) -> Option<(String, String, String)> {
    let dir = normalize_path(dir);
    for ancestor in dir.ancestors() {
        let Some(key) = find_key(mappings, &ancestor.display().to_string()) else { continue };
        let entry = mappings[&key].as_object()?;
        return Some((
            key,
            jsonio::get_str(entry, "email").to_string(),
            jsonio::get_str(entry, "organizationUuid").to_string(),
        ));
    }
    None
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
    // A spelling the file system treats as the same directory updates the
    // stored key instead of adding a second one beside it.
    let key = find_key(&mappings, &key).unwrap_or(key);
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
    match find_key(&mappings, &key) {
        Some(stored) => {
            mappings.remove(&stored);
            save(app, mappings)?;
            crate::out!("{} {stored}", accent("Unmapped"));
        }
        None => crate::out!("{}", dimmed(&format!("No mapping for {key}"))),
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
    fn other_spelling_of_the_same_directory() {
        // macOS opens a directory under a spelling its name does not have.
        // The stored key keeps whichever spelling it was written with (the
        // Python tool may have written it), and every lookup must find it.
        use unicode_normalization::UnicodeNormalization;
        for (on_disk, typed) in
            [("Work".to_string(), "work".to_string()), ("Büro".nfc().collect(), "Büro".nfd().collect())]
        {
            let dir = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(dir.path()).unwrap();
            std::fs::create_dir_all(root.join(&on_disk).join("app")).unwrap();
            if !root.join(&typed).exists() {
                continue; // this file system tells the two spellings apart
            }
            let mut mappings = Object::new();
            let stored_key = root.join(&typed).display().to_string();
            mappings.insert(stored_key.clone(), json!({"email": "a@x.com", "organizationUuid": ""}));

            let hit = resolve(&mappings, &root.join(&on_disk).join("app")).unwrap();
            assert_eq!(hit.1, "a@x.com", "{on_disk} vs {typed}");

            // Writing under the other spelling updates the stored key.
            let other = root.join(&on_disk).display().to_string();
            assert_eq!(find_key(&mappings, &other).as_deref(), Some(stored_key.as_str()));
            mappings.insert(stored_key, json!({"email": "b@x.com", "organizationUuid": ""}));
            assert_eq!(mappings.len(), 1);
            let by_typed = find_key(&mappings, &root.join(&typed).display().to_string()).unwrap();
            assert_eq!(jsonio::get_str(mappings[&by_typed].as_object().unwrap(), "email"), "b@x.com");

            assert!(find_key(&mappings, &root.join(&on_disk).display().to_string()).is_some());
        }
    }

    #[test]
    fn directories_that_differ_only_in_case_stay_apart() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(root.join("Work")).unwrap();
        if root.join("work").exists() {
            return; // this file system ignores case
        }
        std::fs::create_dir(root.join("work")).unwrap();
        let mut mappings = Object::new();
        mappings.insert(root.join("Work").display().to_string(), json!({"email": "a@x.com", "organizationUuid": ""}));
        assert!(resolve(&mappings, &root.join("work")).is_none());
        assert!(find_key(&mappings, &root.join("work").display().to_string()).is_none());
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
