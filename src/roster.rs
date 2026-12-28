//! The account roster (`sequence.json`).
//!
//! ```json
//! { "activeAccountNumber": 2, "lastUpdated": "...", "sequence": [1, 2, 5],
//!   "accounts": { "1": {"email": "...", "uuid": "...", "organizationUuid": "...",
//!                       "organizationName": "...", "added": "...",
//!                       "alias": "work", "disabled": true, "threshold": 85.0,
//!                       "priority": 10, "kind": "api_key"} } }
//! ```
//!
//! Account identity is `(email, organizationUuid)` everywhere. Records are
//! kept as raw JSON objects so keys this version does not know survive a
//! rewrite. The file is read strictly: present but unparseable is an error,
//! never "no accounts", because the next write would rebuild the roster from
//! nothing and overwrite live credential backups.

use std::path::Path;

use serde_json::{json, Value};

use crate::error::{Error, Result};
use crate::jsonio::{self, Object};
use crate::timefmt;

pub const ACCOUNT_THRESHOLD_MIN: f64 = 40.0;
pub const ACCOUNT_THRESHOLD_MAX: f64 = 99.9;
pub const ACCOUNT_PRIORITY_MAX: i64 = 1000;
pub const TOKEN_PLACEHOLDER_DOMAIN: &str = "@token.local";

/// Python-style truthiness, for flags stored by either tool.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Lowercase and validate a proposed alias.
///
/// Letters, digits, `-`, `_`, `.`; not purely digits (so an alias can never
/// collide with a slot number) and not leading with `-` (it would be read as
/// a flag, making the alias impossible to pass back to any command).
pub fn normalize_alias(name: &str) -> std::result::Result<String, String> {
    let normalized = name.trim().to_lowercase();
    if normalized.is_empty() {
        return Err("alias cannot be empty".into());
    }
    if normalized.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("alias '{name}' cannot be purely numeric (reserved for slot numbers)"));
    }
    if normalized.starts_with('-') {
        return Err(format!("alias '{name}' cannot start with '-' (would be read as a command flag)"));
    }
    if !normalized.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_.-".contains(c)) {
        return Err(format!("alias '{name}' may only contain letters, digits, '-', '_', and '.'"));
    }
    Ok(normalized)
}

/// Validate a per-account switch-away threshold typed by the user. Strict:
/// someone who types 150 learns about it now rather than by watching the
/// account never switch away.
pub fn normalize_account_threshold(raw: &str) -> std::result::Result<f64, String> {
    let range = format!(
        "must be between {} and {}",
        crate::usage::fmt_g(ACCOUNT_THRESHOLD_MIN),
        crate::usage::fmt_g(ACCOUNT_THRESHOLD_MAX)
    );
    let pct: f64 = raw.trim().parse().map_err(|_| format!("threshold {range}, got '{raw}'"))?;
    if !pct.is_finite() {
        return Err(format!("threshold {range}, got '{raw}'"));
    }
    if !(ACCOUNT_THRESHOLD_MIN..=ACCOUNT_THRESHOLD_MAX).contains(&pct) {
        return Err(format!("threshold {range}, got {}", crate::usage::fmt_g(pct)));
    }
    Ok(pct)
}

pub fn normalize_account_priority(raw: &str) -> std::result::Result<i64, String> {
    let message = format!("priority must be an integer between 0 and {ACCOUNT_PRIORITY_MAX}");
    let text = raw.trim();
    if text.is_empty() || !text.chars().all(|c| c.is_ascii_digit()) {
        return Err(message);
    }
    let stripped = text.trim_start_matches('0');
    if stripped.len() > 4 {
        return Err(message);
    }
    let value: i64 = if stripped.is_empty() { 0 } else { stripped.parse().map_err(|_| message.clone())? };
    if !(0..=ACCOUNT_PRIORITY_MAX).contains(&value) {
        return Err(message);
    }
    Ok(value)
}

pub fn validate_email(email: &str) -> bool {
    // ^[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}$
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    if local.is_empty() || !local.chars().all(|c| c.is_ascii_alphanumeric() || "._%+-".contains(c)) {
        return false;
    }
    let Some((host, tld)) = domain.rsplit_once('.') else {
        return false;
    };
    !host.is_empty()
        && host.chars().all(|c| c.is_ascii_alphanumeric() || ".-".contains(c))
        && tld.len() >= 2
        && tld.chars().all(|c| c.is_ascii_alphabetic())
}

/// Per-account auto-switch overrides.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct AccountPolicy {
    /// This account's own switch-away line; `None` inherits the global one.
    pub threshold: Option<f64>,
    /// Tier for `priority-consume-first`; higher is used first.
    pub priority: i64,
}

#[derive(Debug, Clone)]
pub struct Roster {
    pub data: Object,
}

impl Roster {
    pub fn empty() -> Roster {
        let mut data = Object::new();
        data.insert("activeAccountNumber".into(), Value::Null);
        data.insert("lastUpdated".into(), json!(timefmt::timestamp()));
        data.insert("sequence".into(), json!([]));
        data.insert("accounts".into(), json!({}));
        Roster { data }
    }

    /// `Ok(None)` only when the roster does not exist yet.
    pub fn load(path: &Path) -> Result<Option<Roster>> {
        Ok(jsonio::read_object_strict(path)?.map(|data| Roster { data }))
    }

    pub fn load_required(path: &Path) -> Result<Roster> {
        Self::load(path)?.ok_or_else(|| Error::Config("No accounts are managed yet".into()))
    }

    pub fn save(&mut self, path: &Path) -> Result<()> {
        self.data.insert("lastUpdated".into(), json!(timefmt::timestamp()));
        jsonio::write_object(path, &self.data)
    }

    pub fn accounts(&self) -> Option<&Object> {
        self.data.get("accounts").and_then(Value::as_object)
    }

    pub fn accounts_mut(&mut self) -> &mut Object {
        if !self.data.get("accounts").is_some_and(Value::is_object) {
            self.data.insert("accounts".into(), json!({}));
        }
        self.data.get_mut("accounts").and_then(Value::as_object_mut).expect("accounts object")
    }

    pub fn account(&self, num: &str) -> Option<&Object> {
        self.accounts()?.get(num)?.as_object()
    }

    pub fn account_mut(&mut self, num: &str) -> Option<&mut Object> {
        self.accounts_mut().get_mut(num)?.as_object_mut()
    }

    pub fn has(&self, num: &str) -> bool {
        self.account(num).is_some()
    }

    /// Slot keys in the order the file lists them.
    pub fn numbers(&self) -> Vec<String> {
        self.accounts().map(|a| a.keys().cloned().collect()).unwrap_or_default()
    }

    /// Rotation and listing order.
    pub fn sequence(&self) -> Vec<i64> {
        self.data
            .get("sequence")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default()
    }

    pub fn set_sequence(&mut self, mut seq: Vec<i64>) {
        seq.sort_unstable();
        seq.dedup();
        self.data.insert("sequence".into(), json!(seq));
    }

    pub fn add_to_sequence(&mut self, num: i64) {
        let mut seq = self.sequence();
        if !seq.contains(&num) {
            seq.push(num);
        }
        self.set_sequence(seq);
    }

    pub fn remove_from_sequence(&mut self, num: i64) {
        let seq: Vec<i64> = self.sequence().into_iter().filter(|n| *n != num).collect();
        self.set_sequence(seq);
    }

    pub fn active_number(&self) -> Option<i64> {
        self.data.get("activeAccountNumber").and_then(Value::as_i64)
    }

    pub fn set_active(&mut self, num: i64) {
        self.data.insert("activeAccountNumber".into(), json!(num));
    }

    pub fn str_field(&self, num: &str, key: &str) -> String {
        self.account(num).map(|a| jsonio::get_str(a, key).to_string()).unwrap_or_default()
    }

    pub fn email(&self, num: &str) -> String {
        self.str_field(num, "email")
    }

    pub fn org_uuid(&self, num: &str) -> String {
        self.str_field(num, "organizationUuid")
    }

    pub fn org_name(&self, num: &str) -> String {
        self.str_field(num, "organizationName")
    }

    pub fn uuid(&self, num: &str) -> String {
        self.str_field(num, "uuid").trim().to_string()
    }

    pub fn alias(&self, num: &str) -> String {
        self.str_field(num, "alias")
    }

    /// `"api_key"` or `"oauth"` (the default for records without the field).
    pub fn kind(&self, num: &str) -> &'static str {
        if self.str_field(num, "kind") == "api_key" {
            "api_key"
        } else {
            "oauth"
        }
    }

    pub fn is_api_key(&self, num: &str) -> bool {
        self.kind(num) == "api_key"
    }

    /// Held out of automatic rotation (still a valid explicit target).
    pub fn disabled(&self, num: &str) -> bool {
        self.account(num).and_then(|a| a.get("disabled")).is_some_and(truthy)
    }

    /// Per-account overrides, read forgivingly: an invalid stored value reads
    /// as "no override", never as an error and never clamped.
    pub fn policy(&self, num: &str) -> AccountPolicy {
        let Some(record) = self.account(num) else {
            return AccountPolicy::default();
        };
        let threshold = match record.get("threshold") {
            Some(Value::Number(n)) => n.as_f64(),
            Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
            _ => None,
        }
        .filter(|t| t.is_finite() && (ACCOUNT_THRESHOLD_MIN..=ACCOUNT_THRESHOLD_MAX).contains(t));
        let priority = match record.get("priority") {
            Some(Value::Number(n)) => n.as_i64(),
            Some(Value::String(s)) => normalize_account_priority(s).ok(),
            _ => None,
        }
        .filter(|p| (0..=ACCOUNT_PRIORITY_MAX).contains(p))
        .unwrap_or(0);
        AccountPolicy { threshold, priority }
    }

    /// The slot holding `(email, organizationUuid)`.
    pub fn find_slot(&self, email: &str, org_uuid: &str) -> Option<String> {
        self.accounts()?.iter().find_map(|(num, rec)| {
            let rec = rec.as_object()?;
            (jsonio::get_str(rec, "email") == email && jsonio::get_str(rec, "organizationUuid") == org_uuid)
                .then(|| num.clone())
        })
    }

    /// Whether a login's own account ids fit this slot: `Some(true)` it is
    /// this account, `Some(false)` it is certainly another, `None` when the
    /// slot records no uuid and so can neither be confirmed nor ruled out.
    /// The same person under another organization is another account.
    pub fn login_ids_fit(&self, num: &str, account: &str, org: &str) -> Option<bool> {
        let own = self.uuid(num);
        if own.is_empty() {
            return None;
        }
        if own != account {
            return Some(false);
        }
        let own_org = self.org_uuid(num);
        Some(org.is_empty() || own_org.is_empty() || org == own_org)
    }

    /// The one slot a login's ids name. When the ids fit several records (an
    /// account stored with and without its organization), only an exact
    /// organization match settles it.
    pub fn slot_for_login_ids(&self, account: &str, org: &str) -> Option<String> {
        let mut fits: Vec<String> =
            self.numbers().into_iter().filter(|n| self.login_ids_fit(n, account, org) == Some(true)).collect();
        if fits.len() > 1 {
            fits.retain(|n| !org.is_empty() && self.org_uuid(n) == org);
        }
        if fits.len() == 1 {
            fits.pop()
        } else {
            None
        }
    }

    pub fn next_number(&self) -> i64 {
        self.numbers().iter().filter_map(|k| k.parse::<i64>().ok()).max().unwrap_or(0) + 1
    }

    pub fn find_by_alias(&self, alias: &str) -> Option<String> {
        if alias.is_empty() {
            return None;
        }
        let key = alias.to_lowercase();
        self.accounts()?.iter().find_map(|(num, rec)| {
            let stored = rec.as_object().map(|r| jsonio::get_str(r, "alias").to_lowercase())?;
            (!stored.is_empty() && stored == key).then(|| num.clone())
        })
    }

    /// The slot using `alias`, other than `exclude`.
    pub fn alias_in_use(&self, alias: &str, exclude: Option<&str>) -> Option<String> {
        self.find_by_alias(alias).filter(|num| Some(num.as_str()) != exclude)
    }

    pub fn emails_matching(&self, email: &str) -> Vec<String> {
        self.accounts()
            .map(|a| {
                a.iter()
                    .filter(|(_, rec)| rec.as_object().is_some_and(|r| jsonio::get_str(r, "email") == email))
                    .map(|(num, _)| num.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Resolve a number, alias or email to a slot key. Precedence: number,
    /// alias, email. An all-digit string is used verbatim. An email matching
    /// several accounts is an error.
    pub fn resolve(&self, identifier: &str) -> Result<Option<String>> {
        if !identifier.is_empty() && identifier.chars().all(|c| c.is_ascii_digit()) {
            return Ok(Some(identifier.to_string()));
        }
        if let Some(num) = self.find_by_alias(identifier) {
            return Ok(Some(num));
        }
        let matches = self.emails_matching(identifier);
        match matches.len() {
            0 => Ok(None),
            1 => Ok(Some(matches[0].clone())),
            _ => {
                let details: Vec<String> = matches
                    .iter()
                    .map(|num| {
                        let org = self.org_name(num);
                        format!("{num} [{}]", if org.is_empty() { "personal" } else { &org })
                    })
                    .collect();
                Err(Error::Config(format!(
                    "Email '{identifier}' is ambiguous — matches accounts: {}. Use account number \
                     instead (e.g., cswap switch 1).",
                    details.join(", ")
                )))
            }
        }
    }

    /// Resolve an identifier to an existing slot or fail.
    pub fn resolve_existing(&self, identifier: &str) -> Result<String> {
        let num = self
            .resolve(identifier)?
            .ok_or_else(|| Error::AccountNotFound(format!("No account found with identifier: {identifier}")))?;
        if !self.has(&num) {
            return Err(Error::AccountNotFound(format!("Account-{num} does not exist")));
        }
        Ok(num)
    }

    /// The settings a user put on a slot, which belong to the account rather
    /// than to the login being refreshed.
    pub fn carried_settings(record: &Object) -> Object {
        let mut out = Object::new();
        for key in ["alias", "disabled", "threshold", "priority"] {
            if let Some(v) = record.get(key) {
                if !v.is_null() {
                    out.insert(key.to_string(), v.clone());
                }
            }
        }
        out
    }

    /// Display tag for an org: its name, or `personal`.
    pub fn display_tag(&self, num: &str) -> String {
        let name = self.org_name(num);
        if name.is_empty() {
            "personal".into()
        } else {
            name
        }
    }

    /// Slots that are in rotation order and not disabled.
    pub fn all_emails(&self) -> Vec<String> {
        self.numbers().iter().map(|n| self.email(n)).collect()
    }
}

/// Whether a per-account listing draws the org tag under `ui.orgTag`: `on`
/// always, `off` never, `auto` only when another managed account shares the
/// email.
pub fn org_tag_shown(mode: &str, email: &str, emails: &[String]) -> bool {
    mode == "on" || (mode == "auto" && emails.iter().filter(|e| e.as_str() == email).count() > 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roster() -> Roster {
        let mut r = Roster::empty();
        r.accounts_mut().insert(
            "1".into(),
            json!({"email": "a@x.com", "uuid": "u1", "organizationUuid": "", "organizationName": "", "alias": "Work"}),
        );
        r.accounts_mut().insert(
            "2".into(),
            json!({"email": "a@x.com", "uuid": "u2", "organizationUuid": "org", "organizationName": "Acme",
                   "disabled": true, "threshold": 85.0, "priority": "007"}),
        );
        r.accounts_mut().insert("5".into(), json!({"email": "k@token.local", "kind": "api_key", "threshold": 150}));
        r.set_sequence(vec![5, 1, 2]);
        r
    }

    #[test]
    fn resolves_numbers_aliases_and_emails() {
        let r = roster();
        assert_eq!(r.resolve("2").unwrap().as_deref(), Some("2"));
        assert_eq!(r.resolve("work").unwrap().as_deref(), Some("1"));
        assert_eq!(r.resolve("WORK").unwrap().as_deref(), Some("1"));
        assert_eq!(r.resolve("k@token.local").unwrap().as_deref(), Some("5"));
        assert_eq!(r.resolve("nobody@x.com").unwrap(), None);
        assert!(matches!(r.resolve("a@x.com"), Err(Error::Config(_))));
        assert!(matches!(r.resolve_existing("9"), Err(Error::AccountNotFound(_))));
    }

    #[test]
    fn identity_is_email_plus_org() {
        let r = roster();
        assert_eq!(r.find_slot("a@x.com", "").as_deref(), Some("1"));
        assert_eq!(r.find_slot("a@x.com", "org").as_deref(), Some("2"));
        assert_eq!(r.find_slot("a@x.com", "other"), None);
        assert_eq!(r.next_number(), 6);
        assert_eq!(r.sequence(), vec![1, 2, 5]);
    }

    #[test]
    fn login_ids_name_exactly_one_slot_or_none() {
        let mut r = Roster::empty();
        r.accounts_mut()
            .insert("1".into(), json!({"email": "a@x.com", "uuid": "acct-a", "organizationUuid": "org-team"}));
        r.accounts_mut().insert("2".into(), json!({"email": "a@x.com", "uuid": "acct-a", "organizationUuid": ""}));
        r.accounts_mut().insert("3".into(), json!({"email": "b@x.com", "uuid": "acct-b", "organizationUuid": "org-b"}));
        r.accounts_mut().insert("4".into(), json!({"email": "c@x.com"}));
        // Two fit, the exact organization wins.
        assert_eq!(r.slot_for_login_ids("acct-a", "org-team").as_deref(), Some("1"));
        // Slot 1 is ruled out, the record without an organization fits.
        assert_eq!(r.slot_for_login_ids("acct-a", "org-personal").as_deref(), Some("2"));
        // Two fit and the login names no organization.
        assert_eq!(r.slot_for_login_ids("acct-a", ""), None);
        assert_eq!(r.slot_for_login_ids("acct-b", "org-b").as_deref(), Some("3"));
        assert_eq!(r.slot_for_login_ids("acct-b", "").as_deref(), Some("3"));
        assert_eq!(r.slot_for_login_ids("acct-b", "org-other"), None);
        assert_eq!(r.slot_for_login_ids("acct-z", "org-b"), None);
        assert_eq!(r.login_ids_fit("4", "acct-a", ""), None);
        assert_eq!(r.login_ids_fit("3", "acct-a", "org-b"), Some(false));
        assert_eq!(r.login_ids_fit("1", "acct-a", "org-personal"), Some(false));
    }

    #[test]
    fn policy_reads_forgivingly() {
        let r = roster();
        assert_eq!(r.policy("2"), AccountPolicy { threshold: Some(85.0), priority: 7 });
        assert!(r.disabled("2"));
        assert!(!r.disabled("1"));
        // Out-of-range stored threshold reads as "no override".
        assert_eq!(r.policy("5").threshold, None);
        assert!(r.is_api_key("5"));
        assert_eq!(r.kind("1"), "oauth");
    }

    #[test]
    fn alias_rules() {
        assert_eq!(normalize_alias(" Dev-1 ").unwrap(), "dev-1");
        assert!(normalize_alias("123").is_err());
        assert!(normalize_alias("-x").is_err());
        assert!(normalize_alias("a b").is_err());
        assert!(normalize_alias("").is_err());
    }

    #[test]
    fn threshold_and_priority_validation() {
        assert_eq!(normalize_account_threshold("85").unwrap(), 85.0);
        assert!(normalize_account_threshold("150").unwrap_err().contains("got 150"));
        assert!(normalize_account_threshold("abc").is_err());
        assert!(normalize_account_threshold("nan").is_err());
        assert_eq!(normalize_account_priority("0010").unwrap(), 10);
        assert!(normalize_account_priority("1001").is_err());
        assert!(normalize_account_priority("-1").is_err());
        assert!(normalize_account_priority("1.5").is_err());
    }

    #[test]
    fn email_validation() {
        assert!(validate_email("user.name+tag@example.co.uk"));
        assert!(validate_email("setup-token-3@token.local"));
        assert!(!validate_email("nope"));
        assert!(!validate_email("a@b"));
        assert!(!validate_email("a@b.c"));
        assert!(!validate_email("a b@c.com"));
    }

    #[test]
    fn org_tag_modes() {
        let emails = vec!["a@x.com".to_string(), "a@x.com".to_string(), "b@x.com".to_string()];
        assert!(org_tag_shown("on", "b@x.com", &emails));
        assert!(!org_tag_shown("off", "a@x.com", &emails));
        assert!(org_tag_shown("auto", "a@x.com", &emails));
        assert!(!org_tag_shown("auto", "b@x.com", &emails));
    }
}
