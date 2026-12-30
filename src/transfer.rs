//! Export and import of accounts, and adoption of another machine's usage
//! readings.
//!
//! The export file is plaintext JSON, in the Python tool's format (version
//! 1), so backups move freely between the two tools. By default it carries
//! only each account's own login: machine-shared MCP/plugin OAuth state and
//! the rest of `~/.claude.json` stay on the source machine.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::PathBuf;

use serde_json::{json, Value};

use crate::app::{App, LiveIdentity};
use crate::creds;
use crate::error::{Error, Result};
use crate::fsutil;
use crate::jsonio::{self, Object};
use crate::lock::FileLock;
use crate::paths;
use crate::platform::Platform;
use crate::roster::{self, Roster};
use crate::session;
use crate::timefmt;
use crate::usage_store::Identities;

const FORMAT_VERSION: i64 = 1;

fn expand(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => paths::home_dir().join(rest),
        None if path == "~" => paths::home_dir(),
        None => PathBuf::from(path),
    }
}

fn platform_name(p: Platform) -> &'static str {
    match p {
        Platform::MacOs => "macos",
        Platform::Linux => "linux",
        Platform::Wsl => "wsl",
        Platform::Windows => "windows",
        Platform::Unknown => "unknown",
    }
}

fn parse_object(text: &str, what: &str, email: &str) -> Result<Object> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(Error::Transfer(format!("{what} for {email} must be a JSON object"))),
        Err(e) => Err(Error::Transfer(format!("{what} for {email} is not valid JSON: {e}"))),
    }
}

/// The live stores as one export sees them: the live config's text and the
/// account it names, the slot whose login is live, and that login. Each is
/// read once, before any account is exported, so a switch landing
/// mid-export cannot mix two accounts into one entry.
struct LiveStores {
    config_text: String,
    label: LiveIdentity,
    active_slot: Option<String>,
    login: Option<String>,
}

fn read_live_stores(app: &App, roster: &Roster) -> Option<LiveStores> {
    // Absent, unreadable, not JSON, or naming no account: no slot is active.
    let config_text = fsutil::read_optional_string(&app.config_path()).ok().flatten()?;
    let Ok(Value::Object(config)) = serde_json::from_str::<Value>(&config_text) else { return None };
    let label = App::identity_from(&config)?;
    let (active_slot, read) = app.active_slot(roster, &label, false);
    let login = match read {
        Some(read) => read.value,
        None => app.store.read_active().value,
    };
    Some(LiveStores { config_text, label, active_slot, login })
}

/// Build one account's export record. `Ok(None)`: the slot has nothing
/// stored and is skipped in an all-accounts export.
fn export_account(
    app: &App,
    roster: &Roster,
    live: Option<&LiveStores>,
    num: &str,
    full: bool,
    explicit: bool,
) -> Result<Option<Value>> {
    let email = roster.email(num);
    let active = live.filter(|l| l.active_slot.as_deref() == Some(num));
    // The live login's slot is exported from the live login: its backup may
    // be a generation behind. Its config comes from the live file only when
    // that file names this account; under a config another host relabelled,
    // the slot's own stored config does.
    let live_config = active.filter(|l| l.label.email == email && l.label.org_uuid == roster.org_uuid(num));
    let credentials = match active {
        Some(l) => l.login.clone().filter(|v| !v.is_empty()).ok_or_else(|| {
            Error::CredentialRead(format!("failed to read live credentials for active account {email}"))
        })?,
        None => app.store.read_backup(num, &email),
    };
    let config_text = match live_config {
        Some(l) => l.config_text.clone(),
        None => app.read_config_backup(num, &email),
    };
    if credentials.is_empty() || config_text.is_empty() {
        if !explicit {
            eprintln!(
                "Skipping Account-{num} ({email}): no stored credentials/config — re-add with: cswap add --slot {num}"
            );
            return Ok(None);
        }
        return Err(if credentials.is_empty() {
            Error::CredentialRead(format!("no backup credentials found for account {num} ({email})"))
        } else {
            Error::Config(format!("no backup config found for account {num} ({email})"))
        });
    }
    let config = parse_object(&config_text, "config", &email)?;
    let config_out = if full {
        Value::Object(config)
    } else {
        let oauth = config
            .get("oauthAccount")
            .filter(|v| v.is_object())
            .ok_or_else(|| Error::Transfer(format!("config for {email} is missing oauthAccount — cannot export")))?;
        json!({"oauthAccount": oauth})
    };
    let is_api_key = roster.is_api_key(num) || creds::looks_like_api_key(&credentials);
    let credentials_out = if is_api_key {
        Value::String(credentials.trim().to_string())
    } else {
        let blob = parse_object(&credentials, "credentials", &email)?;
        match blob.get("claudeAiOauth") {
            // Machine-shared OAuth state and the device token stay behind.
            Some(login) if !full => json!({"claudeAiOauth": login}),
            _ => Value::Object(blob),
        }
    };
    let mut record = Object::new();
    record.insert("number".into(), json!(num.parse::<i64>().unwrap_or(0)));
    record.insert("email".into(), json!(email));
    record.insert("uuid".into(), json!(roster.uuid(num)));
    record.insert("organizationUuid".into(), json!(roster.org_uuid(num)));
    record.insert("organizationName".into(), json!(roster.org_name(num)));
    record.insert("added".into(), json!(roster.str_field(num, "added")));
    record.insert("credentials".into(), credentials_out);
    record.insert("config".into(), config_out);
    if is_api_key {
        record.insert("kind".into(), json!("api_key"));
    }
    let alias = roster.alias(num);
    if !alias.is_empty() {
        record.insert("alias".into(), json!(alias));
    }
    Ok(Some(Value::Object(record)))
}

/// `cswap export <PATH|-> [--account X] [--full]`.
pub fn export(app: &App, dest: &str, account: Option<&str>, full: bool) -> Result<()> {
    let roster = app
        .roster_migrated()?
        .filter(|r| !r.numbers().is_empty())
        .ok_or_else(|| Error::Transfer("no accounts to export — run cswap add first".into()))?;
    let nums: Vec<String> = match account {
        Some(id) => vec![roster
            .resolve(id)?
            .filter(|n| roster.has(n))
            .ok_or_else(|| Error::Transfer(format!("account not found: {id}")))?],
        None => {
            let mut all: Vec<i64> = roster.numbers().iter().filter_map(|n| n.parse().ok()).collect();
            all.sort_unstable();
            all.iter().map(i64::to_string).collect()
        }
    };
    let live = read_live_stores(app, &roster);
    let mut records = Vec::new();
    for num in &nums {
        if let Some(record) = export_account(app, &roster, live.as_ref(), num, full, account.is_some())? {
            records.push(record);
        }
    }
    if records.is_empty() {
        return Err(Error::Transfer(
            "no exportable accounts — all managed slots are missing stored credentials/config. Re-add with: \
             cswap add --slot <number>"
                .into(),
        ));
    }
    let exported: HashSet<i64> = records.iter().filter_map(|r| r.get("number").and_then(Value::as_i64)).collect();
    let mut doc = Object::new();
    doc.insert("version".into(), json!(FORMAT_VERSION));
    doc.insert("exportedAt".into(), json!(timefmt::timestamp()));
    doc.insert("exportedFrom".into(), json!(platform_name(app.platform)));
    doc.insert("swapVersion".into(), json!(env!("CARGO_PKG_VERSION")));
    doc.insert("encrypted".into(), json!(false));
    doc.insert(
        "activeAccountNumber".into(),
        roster.active_number().filter(|n| exported.contains(n)).map_or(Value::Null, |n| json!(n)),
    );
    let count = records.len();
    doc.insert("accounts".into(), Value::Array(records));
    let text = format!("{}\n", jsonio::to_pretty(&Value::Object(doc)));
    if dest == "-" {
        print!("{text}");
        return Ok(());
    }
    let path = expand(dest);
    if path.is_dir() {
        return Err(Error::Transfer(format!(
            "export destination must be a file path, not a directory: {}",
            path.display()
        )));
    }
    // A destination the user typed: a link planted there by someone else
    // must not redirect the write, so the link itself is replaced.
    fsutil::atomic_write(&path, text.as_bytes(), false)?;
    eprintln!("Exported {count} account(s) to {}", path.display());
    Ok(())
}

fn read_source(source: &str, what: &str) -> Result<String> {
    if source == "-" {
        let mut bytes = Vec::new();
        std::io::stdin().read_to_end(&mut bytes)?;
        return String::from_utf8(bytes).map_err(|_| {
            Error::Transfer(
                "piped input is not UTF-8 text — decrypt an encrypted backup first (e.g. gpg -d backup.gpg | cswap import -)"
                    .into(),
            )
        });
    }
    let path = expand(source);
    if path.is_dir() {
        return Err(Error::Transfer(format!("{what} source must be a file path, not a directory: {}", path.display())));
    }
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::Transfer(format!("{what} file not found: {}", path.display())))
        }
        Err(e) => return Err(Error::Transfer(format!("could not read {}: {e}", path.display()))),
    };
    String::from_utf8(bytes).map_err(|_| {
        Error::Transfer(format!(
            "{} is not UTF-8 text — if it is an encrypted backup, decrypt it first (e.g. gpg -d backup.gpg | cswap import -)",
            path.display()
        ))
    })
}

struct Incoming {
    number: i64,
    email: String,
    uuid: String,
    org_uuid: String,
    org_name: String,
    added: String,
    alias: Option<String>,
    credentials: String,
    config: String,
    is_api_key: bool,
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Validate every account in an export before anything is written.
fn validate_import(roster: &Roster, accounts: &[Value]) -> Result<Vec<Incoming>> {
    let mut out = Vec::new();
    let mut seen_ids: HashSet<(String, String)> = HashSet::new();
    let mut seen_aliases: HashSet<String> = HashSet::new();
    for entry in accounts {
        let record = entry.as_object().ok_or_else(|| Error::Transfer("account entry must be a JSON object".into()))?;
        let email = record.get("email").and_then(Value::as_str).unwrap_or("");
        if !roster::validate_email(email) {
            return Err(Error::Transfer(format!(
                "invalid or missing email in imported account: {}",
                record.get("email").unwrap_or(&Value::Null)
            )));
        }
        let number = record
            .get("number")
            .filter(|v| v.is_i64() || v.is_u64())
            .and_then(Value::as_i64)
            .filter(|n| *n >= 1)
            .ok_or_else(|| {
                Error::Transfer(format!(
                    "invalid slot number in imported account ({email}): {}",
                    record.get("number").unwrap_or(&Value::Null)
                ))
            })?;
        let text = |field: &str| -> Result<String> {
            match record.get(field) {
                None | Some(Value::Null) => Ok(String::new()),
                Some(Value::String(s)) => Ok(s.clone()),
                Some(other) => {
                    Err(Error::Transfer(format!("{field} for {email} must be a string, got {}", type_name(other))))
                }
            }
        };
        let (org_uuid, org_name, uuid, added, raw_alias) =
            (text("organizationUuid")?, text("organizationName")?, text("uuid")?, text("added")?, text("alias")?);
        let mut alias = if raw_alias.is_empty() {
            None
        } else {
            Some(
                roster::normalize_alias(&raw_alias)
                    .map_err(|e| Error::Transfer(format!("invalid alias for {email}: {e}")))?,
            )
        };
        let config = record
            .get("config")
            .filter(|v| v.is_object())
            .ok_or_else(|| Error::Transfer(format!("config for {email} must be a JSON object")))?;
        let raw_credentials = record.get("credentials").unwrap_or(&Value::Null);
        let is_api_key = record.get("kind").and_then(Value::as_str) == Some("api_key") || raw_credentials.is_string();
        let credentials = if is_api_key {
            raw_credentials.as_str().filter(|k| creds::looks_like_api_key(k)).map(str::to_string).ok_or_else(|| {
                Error::Transfer(format!(
                    "API-key credentials for {email} must be a raw sk-ant-… key (not an OAuth token)"
                ))
            })?
        } else if raw_credentials.is_object() {
            raw_credentials.to_string()
        } else {
            return Err(Error::Transfer(format!("credentials for {email} must be a JSON object")));
        };
        if !seen_ids.insert((email.to_string(), org_uuid.clone())) {
            return Err(Error::Transfer(format!(
                "duplicate account in export: {email} (org={})",
                if org_uuid.is_empty() { "personal" } else { &org_uuid }
            )));
        }
        if let Some(a) = &alias {
            if !seen_aliases.insert(a.clone()) {
                return Err(Error::Transfer(format!("duplicate alias in export: {a}")));
            }
            // An alias already owned locally by a different account is dropped.
            if let Some(owner) = roster.find_by_alias(a) {
                if roster.email(&owner) != email || roster.org_uuid(&owner) != org_uuid {
                    eprintln!(
                        "Warning: alias '{a}' for {email} already used by an existing account, dropping the imported alias"
                    );
                    alias = None;
                }
            }
        }
        out.push(Incoming {
            number,
            email: email.to_string(),
            uuid,
            org_uuid,
            org_name,
            added: if added.is_empty() { timefmt::timestamp() } else { added },
            alias,
            credentials,
            config: jsonio::to_pretty(config),
            is_api_key,
        });
    }
    Ok(out)
}

/// Whether a slot is quarantined for a dead refresh token, with the strike
/// still binding the credential it stores.
///
/// [`entry_token_dead`](crate::collect::entry_token_dead) can also answer
/// "cannot determine": the import and `cswap login` without a number
/// overwrite the slot on `true`, and `switch` skips it, so that answer
/// coerces to `false` here — we cannot see it, so we cannot condemn it.
pub fn slot_token_dead(app: &App, roster: &Roster, num: &str) -> bool {
    let email = roster.email(num);
    let org = roster.org_uuid(num);
    let ids: Identities = HashMap::from([(num.to_string(), (email.clone(), org.clone()))]);
    let entry = app.usage.entries(&ids, &[], timefmt::now_epoch()).remove(num).unwrap_or_default();
    if entry.auth_dead_strikes < crate::usage_store::AUTH_DEAD_STRIKES {
        return false;
    }
    // The backup is a stored source on BOTH paths: directly when idle, and
    // as the verdict's second source when active. When idle, an unreadable
    // one would read as "dead" and the caller would replace or skip a
    // healthy slot.
    let (backup, unreadable) = app.store.read_backup_ex(num, &email);
    if unreadable {
        return false;
    }
    // The stored source: the LIVE credential for the active slot, the
    // backup otherwise. A failed live read (`value` is `None`) must not
    // collapse to "", whose `None` fingerprint binds unconditionally.
    let is_active = app.current_slot(roster).as_deref() == Some(num);
    let (stored, degraded) = if is_active {
        let live = app.store.read_active();
        let Some(value) = live.value else { return false };
        (value, live.keychain_unavailable || live.degraded)
    } else {
        (backup, false)
    };
    crate::collect::entry_token_dead(app, &entry, num, &email, &stored, is_active, degraded).unwrap_or(false)
}

/// `cswap import <PATH|-> [--force]`.
pub fn import(app: &App, source: &str, force: bool) -> Result<()> {
    app.refuse_session_shell()?;
    let text = read_source(source, "import")?;
    let doc = match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => map,
        Ok(_) => return Err(Error::Transfer("export file must be a JSON object".into())),
        Err(e) => return Err(Error::Transfer(format!("export file is not valid JSON: {e}"))),
    };
    if doc.get("version").and_then(Value::as_i64) != Some(FORMAT_VERSION) {
        return Err(Error::Transfer(format!(
            "unsupported export version: {} (expected {FORMAT_VERSION})",
            doc.get("version").unwrap_or(&Value::Null)
        )));
    }
    if doc.get("encrypted") == Some(&Value::Bool(true)) {
        return Err(Error::Transfer(
            "encrypted exports are not supported — decrypt before piping (e.g. gpg -d backup.gpg | cswap import -)"
                .into(),
        ));
    }
    let accounts = doc
        .get("accounts")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| Error::Transfer("export file has no accounts to import".into()))?;

    app.setup_directories()?;
    let _lock = FileLock::acquire(&app.paths.lock_file)?;
    let mut roster = app.roster_migrated()?.unwrap_or_else(Roster::empty);
    let incoming = validate_import(&roster, accounts)?;

    let (mut imported, mut overwritten, mut skipped, mut replaced) = (0, 0, 0, 0);
    let mut local_slot_for: HashMap<i64, String> = HashMap::new();
    let mut written_slots: HashSet<String> = HashSet::new();
    for account in &incoming {
        let existing = roster.find_slot(&account.email, &account.org_uuid);
        let (num, outcome) = match &existing {
            Some(num) if force => (num.clone(), "overwrote"),
            Some(num) if slot_token_dead(app, &roster, num) => (num.clone(), "replaced"),
            Some(num) => {
                eprintln!("Skipped {} (already exists, use --force)", account.email);
                local_slot_for.insert(account.number, num.clone());
                skipped += 1;
                continue;
            }
            None => {
                let wanted = account.number.to_string();
                let num = if roster.has(&wanted) { roster.next_number().to_string() } else { wanted };
                (num, "imported")
            }
        };
        if outcome != "imported" {
            let dir = session::session_dir(&app.paths, &num, &account.email);
            let pids: Vec<String> = session::scan_live_sessions(&dir).0.iter().map(|s| s.pid.to_string()).collect();
            if !pids.is_empty() {
                eprintln!(
                    "Warning: {} (slot {num}) has a live session-mode instance (PID {}); its session profile \
                     keeps the pre-import credentials until it is restarted via 'cswap run'.",
                    account.email,
                    pids.join(", ")
                );
            }
        }
        app.write_account_credentials(&num, &account.email, &account.credentials)?;
        app.write_config_backup(&num, &account.email, &account.config)?;
        let ids: Identities = HashMap::from([(num.clone(), (account.email.clone(), account.org_uuid.clone()))]);
        let _ = app.usage.clear_dead_token(&ids);
        let mut record = Object::new();
        record.insert("email".into(), json!(account.email));
        record.insert("uuid".into(), json!(account.uuid));
        record.insert("organizationUuid".into(), json!(account.org_uuid));
        record.insert("organizationName".into(), json!(account.org_name));
        record.insert("added".into(), json!(account.added));
        if account.is_api_key {
            record.insert("kind".into(), json!("api_key"));
        }
        if let Some(alias) = &account.alias {
            record.insert("alias".into(), json!(alias));
        }
        roster.accounts_mut().insert(num.clone(), Value::Object(record));
        if let Ok(n) = num.parse::<i64>() {
            roster.add_to_sequence(n);
        }
        app.save_roster(&mut roster)?;
        local_slot_for.insert(account.number, num.clone());
        written_slots.insert(num.clone());
        match outcome {
            "imported" => {
                imported += 1;
                eprintln!("Imported {} → slot {num}", account.email);
            }
            "overwrote" => {
                overwritten += 1;
                eprintln!("Overwrote {} (slot {num})", account.email);
            }
            _ => {
                replaced += 1;
                eprintln!("Replaced {} (slot {num} was quarantined: refresh token dead)", account.email);
            }
        }
    }
    // Seed the active slot on a machine that has none recorded.
    if roster.active_number().is_none_or(|n| n == 0) {
        if let Some(slot) = doc.get("activeAccountNumber").and_then(Value::as_i64).and_then(|n| local_slot_for.get(&n))
        {
            if let Ok(n) = slot.parse::<i64>() {
                roster.set_active(n);
                app.save_roster(&mut roster)?;
            }
        }
    }
    let mut summary = format!("Done: {imported} imported, {overwritten} overwritten, {skipped} skipped");
    if replaced > 0 {
        summary.push_str(&format!(", {replaced} replaced (dead token)"));
    }
    eprintln!("{summary}");
    // A stored backup was just rewritten for the account whose login is
    // live: a plain switch would back the (possibly stale) live credentials
    // up over it, so point at the explicit activation instead.
    if let Some(identity) = app.live_identity() {
        if let Some(slot) = app.active_slot(&roster, &identity, true).0.filter(|slot| written_slots.contains(slot)) {
            let email = Some(roster.email(&slot)).filter(|e| !e.is_empty()).unwrap_or(identity.email);
            eprintln!(
                "Note: {email} is your current live login — activate the imported credentials with: cswap switch {slot} --force"
            );
        }
    }
    Ok(())
}

/// Convert a `list --json` usage object back to the stored shape.
fn usage_from_json(usage: &Object) -> std::result::Result<Value, String> {
    fn window(w: &Value) -> std::result::Result<Value, String> {
        let map = w.as_object().ok_or("a usage window must be an object")?;
        let mut out = Object::new();
        match map.get("pct") {
            Some(Value::Null) | None => out.insert("pct".into(), Value::Null),
            Some(Value::Number(n)) if n.as_f64().is_some_and(|f| f.is_finite() && f >= 0.0) => {
                out.insert("pct".into(), Value::Number(n.clone()))
            }
            Some(_) => return Err("pct must be a non-negative number".into()),
        };
        if let Some(reset) = map.get("resetsAt").and_then(Value::as_str) {
            out.insert("resets_at".into(), json!(reset));
        }
        Ok(Value::Object(out))
    }
    let mut out = Object::new();
    if let Some(w) = usage.get("fiveHour") {
        out.insert("five_hour".into(), window(w)?);
    }
    if let Some(w) = usage.get("sevenDay") {
        out.insert("seven_day".into(), window(w)?);
    }
    if let Some(spend) = usage.get("spend").and_then(Value::as_object) {
        let mut s = Object::new();
        for key in ["used", "limit", "pct", "currency"] {
            if let Some(v) = spend.get(key) {
                s.insert(key.into(), v.clone());
            }
        }
        if let Some(reset) = spend.get("resetsAt").and_then(Value::as_str) {
            s.insert("resets_at".into(), json!(reset));
        }
        out.insert("spend".into(), Value::Object(s));
    }
    if let Some(scoped) = usage.get("scoped").and_then(Value::as_array) {
        let mut rows = Vec::new();
        for item in scoped {
            let Value::Object(mut row) = window(item)? else { continue };
            let name = item.get("name").and_then(Value::as_str).ok_or("a scoped window needs a name")?;
            row.insert("name".into(), json!(name));
            if let Some(after) = item.get("probeAfter").and_then(Value::as_str) {
                row.insert("probe_after".into(), json!(after));
            }
            rows.push(Value::Object(row));
        }
        if !rows.is_empty() {
            out.insert("scoped".into(), Value::Array(rows));
        }
    }
    if usage.get("source").and_then(Value::as_str) == Some("headers") {
        out.insert("source".into(), json!("headers"));
    }
    if let Some(rejected) = usage.get("rejected").and_then(Value::as_object) {
        out.insert(
            "rejected".into(),
            json!({
                "retry_after_s": rejected.get("retryAfterS").cloned().unwrap_or(Value::Null),
                "resets_at": rejected.get("resetsAt").cloned().unwrap_or(Value::Null),
            }),
        );
    }
    Ok(Value::Object(out))
}

/// `cswap import-usage <PATH|-> [--hold SECONDS]`: adopt readings another
/// machine took, so machines sharing a login share one polling budget.
pub fn import_usage(app: &App, source: &str, hold: Option<f64>) -> Result<()> {
    let text = read_source(source, "usage")?;
    let doc = match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => map,
        Ok(_) => return Err(Error::Transfer("usage document must be a JSON object".into())),
        Err(e) => return Err(Error::Transfer(format!("usage document is not valid JSON: {e}"))),
    };
    if doc.get("schemaVersion").and_then(Value::as_i64) != Some(1) {
        return Err(Error::Transfer(format!(
            "unsupported usage document schemaVersion: {} (expected 1, as printed by 'cswap list --json')",
            doc.get("schemaVersion").unwrap_or(&Value::Null)
        )));
    }
    let rows = doc
        .get("accounts")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Transfer("usage document has no accounts list".into()))?;
    let roster = app.roster_migrated()?.unwrap_or_else(Roster::empty);
    // Every row is validated before any write.
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut plan: Vec<(String, (String, String), Value, f64)> = Vec::new();
    let mut skipped = 0;
    for row in rows {
        let row = row.as_object().ok_or_else(|| Error::Transfer("each account row must be a JSON object".into()))?;
        let (Some(email), Some(org)) =
            (row.get("email").and_then(Value::as_str), row.get("organizationUuid").and_then(Value::as_str))
        else {
            return Err(Error::Transfer("each account row needs an email and an organizationUuid".into()));
        };
        if !seen.insert((email.to_string(), org.to_string())) {
            return Err(Error::Transfer(format!(
                "duplicate account in usage document: {email} (org={})",
                if org.is_empty() { "personal" } else { org }
            )));
        }
        if row.get("usageStatus").and_then(Value::as_str) != Some("ok") {
            skipped += 1;
            continue;
        }
        let age = row
            .get("usageAgeSeconds")
            .and_then(Value::as_f64)
            .filter(|a| a.is_finite() && *a >= 0.0)
            .ok_or_else(|| Error::Transfer(format!("usageAgeSeconds for {email} must be a non-negative number")))?;
        let usage = row
            .get("usage")
            .and_then(Value::as_object)
            .ok_or_else(|| Error::Transfer(format!("usage for {email}: missing usage object")))
            .and_then(|u| usage_from_json(u).map_err(|why| Error::Transfer(format!("usage for {email}: {why}"))))?;
        match roster.find_slot(email, org) {
            Some(num) => plan.push((num, (email.to_string(), org.to_string()), usage, age)),
            None => skipped += 1,
        }
    }
    let now = timefmt::now_epoch();
    let (mut adopted, mut kept) = (0, 0);
    let matched = !plan.is_empty();
    for (num, identity, usage, age) in plan {
        if app.usage.adopt(&num, &identity, &usage, age, hold, now)? {
            adopted += 1;
            eprintln!("Adopted usage for {} → slot {num}", identity.0);
        } else {
            kept += 1;
            eprintln!("Kept slot {num}'s own reading for {}: it is newer", identity.0);
        }
    }
    let mut summary = format!("Done: {adopted} adopted, {kept} kept, {skipped} skipped");
    if let (Some(hold), true) = (hold, matched) {
        if hold > 0.0 {
            summary.push_str(&format!("; fetching held for up to {hold:.0}s"));
        } else {
            summary.push_str("; holds lifted");
        }
    }
    eprintln!("{summary}");
    Ok(())
}
