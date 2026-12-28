//! Helpers over credential blobs.
//!
//! A stored credential is one of two things: a JSON object
//! (`{"claudeAiOauth": {...}, ...}`) for an OAuth login or setup-token, or a
//! bare `sk-ant-...` string for a managed Console API key.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// Access tokens within this window of their expiry count as expired.
pub const OAUTH_EXPIRY_BUFFER_MS: i64 = 5 * 60 * 1000;

/// Siblings of `claudeAiOauth` that hold machine-shared OAuth integrations.
/// They rotate independently of any account slot, so on activation the live
/// copy is authoritative. Every other sibling (known, like
/// `trustedDeviceToken`, or unknown) stays with the target slot: a stale
/// restore of an unlisted shared field merely re-prompts for auth, while
/// carrying a live account-bound field across a switch would present one
/// account's credential under another.
pub const SHARED_CREDENTIAL_KEYS: [&str; 6] =
    ["mcpOAuth", "mcpOAuthClientConfig", "mcpXaaIdp", "mcpXaaIdpConfig", "pluginSecrets", "keychainOverflow"];

/// Whether a credential is a raw managed API key rather than OAuth JSON.
///
/// Any bare `sk-ant-` value is a key unless it carries an OAuth token prefix.
/// The exclusion (rather than an allowlist of key prefixes) is what keeps a
/// raw `sk-ant-oat...` setup token from ever being activated as an API key
/// while still accepting newer Console key families.
pub fn looks_like_api_key(credentials: &str) -> bool {
    let text = credentials.trim();
    if text.is_empty() || text.starts_with('{') {
        return false;
    }
    text.starts_with("sk-ant-") && !text.starts_with("sk-ant-oat") && !text.starts_with("sk-ant-ort")
}

/// Whether a token is a claude.ai session key: the browser's login cookie.
/// It passes the API-key test, yet Claude Code cannot sign in with it.
pub fn looks_like_session_key(token: &str) -> bool {
    token.trim().starts_with("sk-ant-sid")
}

/// Parse a JSON credential object; `None` for API keys and non-objects.
pub fn credential_object(credentials: &str) -> Option<Map<String, Value>> {
    if credentials.is_empty() || looks_like_api_key(credentials) {
        return None;
    }
    match serde_json::from_str::<Value>(credentials) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}

/// The `claudeAiOauth` payload of a credential blob.
pub fn extract_oauth_data(credentials: &str) -> Option<Map<String, Value>> {
    match serde_json::from_str::<Value>(credentials) {
        Ok(Value::Object(mut map)) => match map.remove("claudeAiOauth") {
            Some(Value::Object(oauth)) => Some(oauth),
            _ => None,
        },
        _ => None,
    }
}

fn nonempty_str(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

pub fn extract_access_token(credentials: &str) -> Option<String> {
    extract_oauth_data(credentials).and_then(|o| nonempty_str(&o, "accessToken"))
}

pub fn extract_refresh_token(credentials: &str) -> Option<String> {
    extract_oauth_data(credentials).and_then(|o| nonempty_str(&o, "refreshToken"))
}

/// Whether a login carries both tokens. One without a refresh token cannot be
/// renewed, so it is never worth taking over a slot's stored login.
pub fn has_oauth_token_pair(credentials: &str) -> bool {
    extract_oauth_data(credentials)
        .is_some_and(|o| nonempty_str(&o, "accessToken").is_some() && nonempty_str(&o, "refreshToken").is_some())
}

/// The account ids Claude Code records inside a login at sign-in:
/// `(accountUuid, organizationUuid)`, the latter `""` when only the account
/// is recorded. cswap never writes these keys; they survive its own refresh
/// because the refresh keeps every member of `claudeAiOauth` it does not
/// replace. A login from an older Claude Code, a setup token and an API key
/// carry none.
pub fn login_account_ids(credentials: &str) -> Option<(String, String)> {
    let oauth = extract_oauth_data(credentials)?;
    let account = oauth.get("accountUuid")?.as_str()?.trim();
    if account.is_empty() {
        return None;
    }
    let org = oauth.get("organizationUuid").and_then(Value::as_str).map(str::trim).unwrap_or_default();
    Some((account.to_string(), org.to_string()))
}

/// Whether an OAuth blob has been emptied: Claude Code reacts to a rejected
/// refresh by clearing both token fields in place, keeping the wrapper.
pub fn is_wiped(credentials: &str) -> bool {
    match extract_oauth_data(credentials) {
        Some(o) => nonempty_str(&o, "accessToken").is_none() && nonempty_str(&o, "refreshToken").is_none(),
        None => false,
    }
}

fn sha256_hex(input: &[u8]) -> String {
    let digest = Sha256::digest(input);
    let mut s = String::with_capacity(64);
    for b in digest {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Stable lineage fingerprint for a stored credential.
///
/// Refresh-token hash when one exists (survives access-token rotation, so two
/// generations of the same OAuth lineage compare equal); full-content hash
/// otherwise (API keys and setup-tokens never rotate). `None` only for empty
/// input.
pub fn credential_fingerprint(credentials: &str) -> Option<String> {
    if credentials.is_empty() {
        return None;
    }
    if let Some(token) = extract_refresh_token(credentials) {
        return Some(format!("sha256:{}", sha256_hex(token.as_bytes())));
    }
    Some(format!("sha256-full:{}", sha256_hex(credentials.as_bytes())))
}

/// Hash of the access token alone: the part that rotates within a lineage,
/// so a refused token and its replacement compare unequal.
pub fn access_token_fingerprint(credentials: &str) -> Option<String> {
    extract_access_token(credentials).map(|t| format!("sha256-at:{}", sha256_hex(t.as_bytes())))
}

/// Whether two credentials are the same bytes or the same refresh lineage.
pub fn same_lineage(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    a == b || credential_fingerprint(a) == credential_fingerprint(b)
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// `expiresAt` (epoch milliseconds) of the access token, if recorded.
pub fn access_token_expires_at_ms(credentials: &str) -> Option<i64> {
    let oauth = extract_oauth_data(credentials)?;
    let v = oauth.get("expiresAt")?;
    v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))
}

/// Whether the access token is expired or about to expire. A credential
/// with no recorded expiry (setup-tokens) never counts as expired.
pub fn is_access_token_expired(credentials: &str) -> bool {
    match access_token_expires_at_ms(credentials) {
        Some(expires_at) => now_ms() + OAUTH_EXPIRY_BUFFER_MS >= expires_at,
        None => false,
    }
}

/// How far apart two `refreshTokenExpiresAt` values may sit and still be
/// one login. See [`live_is_newer_generation`].
pub const LINEAGE_STAMP_JITTER_MS: f64 = 5_000.0;

/// A numeric stamp field: absent or null reads as 0, a number as itself,
/// anything else refuses (`None`). Text that merely spells a number is not
/// read as one.
fn stamp_number(oauth: &Map<String, Value>, key: &str) -> Option<f64> {
    match oauth.get(key) {
        None | Some(Value::Null) => Some(0.0),
        Some(Value::Number(_)) => oauth[key].as_f64(),
        Some(_) => None,
    }
}

/// Whether the stamps show the live login to be a newer generation of the
/// login `backup` holds. It reads bytes only, for when no identity lookup
/// answered.
///
/// A refresh does not move `refreshTokenExpiresAt`, so a live value within
/// [`LINEAGE_STAMP_JITTER_MS`] of the backup's marks the same login, and a
/// later access-token `expiresAt` the newer generation. No other slot's
/// backup in `others` — `(bytes, unreadable)` per slot — may sit within
/// that jitter too; one that cannot be read counts as a collision, not as
/// an empty slot. A stamp that cannot be compared refuses, and so does a
/// live login without both an access token and a refresh token.
pub fn live_is_newer_generation(live_oauth: &Map<String, Value>, backup: &str, others: &[(&str, bool)]) -> bool {
    if backup.is_empty()
        || nonempty_str(live_oauth, "accessToken").is_none()
        || nonempty_str(live_oauth, "refreshToken").is_none()
    {
        return false;
    }
    let own_oauth = extract_oauth_data(backup).unwrap_or_default();
    let (Some(live_at), Some(own_at), Some(live_exp), Some(own_exp)) = (
        stamp_number(live_oauth, "refreshTokenExpiresAt"),
        stamp_number(&own_oauth, "refreshTokenExpiresAt"),
        stamp_number(live_oauth, "expiresAt"),
        stamp_number(&own_oauth, "expiresAt"),
    ) else {
        return false;
    };
    if live_at == 0.0 || own_at == 0.0 {
        return false;
    }
    // Compared so that a pair with no ordering (an infinity against an
    // infinity) refuses instead of passing.
    use std::cmp::Ordering::{Equal, Greater, Less};
    if !matches!((live_at - own_at).abs().partial_cmp(&LINEAGE_STAMP_JITTER_MS), Some(Less | Equal)) {
        return false;
    }
    if !matches!(live_exp.partial_cmp(&own_exp), Some(Greater)) {
        return false;
    }
    for (other_backup, unreadable) in others {
        if *unreadable {
            return false; // cannot verify counts as a collision
        }
        if other_backup.is_empty() {
            continue;
        }
        let other_oauth = extract_oauth_data(other_backup).unwrap_or_default();
        let Some(other_at) = stamp_number(&other_oauth, "refreshTokenExpiresAt") else {
            return false;
        };
        if other_at != 0.0 && !matches!((live_at - other_at).abs().partial_cmp(&LINEAGE_STAMP_JITTER_MS), Some(Greater))
        {
            return false;
        }
    }
    true
}

/// When the stored login itself lapses (`refreshTokenExpiresAt`), in epoch
/// seconds. Logins issued before Claude Code recorded the field carry
/// nothing, which means "unknown", never "now".
pub fn login_expires_at_epoch(credentials: &str) -> Option<f64> {
    let oauth = extract_oauth_data(credentials)?;
    let ms = oauth.get("refreshTokenExpiresAt")?.as_f64()?;
    (ms.is_finite() && ms > 0.0).then_some(ms / 1000.0)
}

/// The scopes recorded on an OAuth credential.
pub fn scopes(credentials: &str) -> Vec<String> {
    extract_oauth_data(credentials)
        .and_then(|o| o.get("scopes").cloned())
        .and_then(|v| v.as_array().cloned())
        .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// The machine-shared fields of a credential object. `None` means the input
/// is not a JSON credential object. A map (including an empty one) is
/// authoritative for every allowlisted key: a key absent here is absent from
/// the machine's current shared state.
pub fn shared_credential_fields(credentials: &str) -> Option<Map<String, Value>> {
    let data = credential_object(credentials)?;
    let mut shared = Map::new();
    for key in SHARED_CREDENTIAL_KEYS {
        if let Some(v) = data.get(key) {
            shared.insert(key.to_string(), v.clone());
        }
    }
    Some(shared)
}

fn pointer_is_plain(value: Option<&Value>) -> bool {
    match value {
        None => true,
        Some(Value::Object(map)) => map.keys().all(|k| k == "slot" || k == "key"),
        Some(_) => false,
    }
}

/// Compose a target login with the machine's current shared fields.
///
/// The allowlisted keys are wholly live-owned, presence and absence alike, so
/// a shared key the machine no longer holds is not resurrected from the
/// slot's snapshot. The exception is a `keychainOverflow` pointer on either
/// side that carries more than `slot` and `key`: then the target's own
/// pointer (or none) is kept as stored. Returns the target unchanged when it
/// is not a JSON object carrying a Claude login.
pub fn merge_shared_credential_fields(target_credentials: &str, shared: &Map<String, Value>) -> String {
    let Some(target) = credential_object(target_credentials) else {
        return target_credentials.to_string();
    };
    if !target.contains_key("claudeAiOauth") {
        return target_credentials.to_string();
    }
    let mut composed = Map::new();
    for (k, v) in &target {
        if !SHARED_CREDENTIAL_KEYS.contains(&k.as_str()) {
            composed.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in shared {
        composed.insert(k.clone(), v.clone());
    }
    if !pointer_is_plain(shared.get("keychainOverflow")) || !pointer_is_plain(target.get("keychainOverflow")) {
        composed.remove("keychainOverflow");
        if let Some(own) = target.get("keychainOverflow") {
            composed.insert("keychainOverflow".to_string(), own.clone());
        }
    }
    Value::Object(composed).to_string()
}

/// The credential to activate: the target slot's login with the live
/// machine-shared state composed in. With no live JSON credential to take
/// shared fields from (fresh machine, or an API key is active) the stored
/// blob activates unchanged.
pub fn prepare_for_activation(target_credentials: &str, live_credentials: Option<&str>) -> String {
    match live_credentials.and_then(shared_credential_fields) {
        Some(shared) => merge_shared_credential_fields(target_credentials, &shared),
        None => target_credentials.to_string(),
    }
}

/// What Claude Code stores in `customApiKeyResponses.approved` for a key:
/// its last 20 characters.
pub fn approved_form(api_key: &str) -> String {
    let trimmed = api_key.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    let start = chars.len().saturating_sub(20);
    chars[start..].iter().collect()
}

/// A short, non-reversible tag for log lines that need to tell tokens apart.
pub fn token_tag(token: &str) -> String {
    sha256_hex(token.as_bytes())[..8].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn api_key_detection() {
        assert!(looks_like_api_key("sk-ant-api03-abc"));
        assert!(looks_like_api_key("  sk-ant-usr-abc\n"));
        assert!(!looks_like_api_key("sk-ant-oat01-abc"));
        assert!(!looks_like_api_key("sk-ant-ort01-abc"));
        assert!(!looks_like_api_key("{\"claudeAiOauth\":{}}"));
        assert!(!looks_like_api_key(""));
        assert!(!looks_like_api_key("hello"));
    }

    #[test]
    fn session_keys_are_told_apart_from_api_keys() {
        assert!(looks_like_session_key("sk-ant-sid01-abc"));
        assert!(looks_like_session_key("  sk-ant-sid02-abc\n"));
        assert!(!looks_like_session_key("sk-ant-api03-abc"));
        assert!(!looks_like_session_key("SK-ANT-SID01-abc"));
        assert!(!looks_like_session_key(""));
    }

    #[test]
    fn login_ids_need_an_account_uuid() {
        let blob = |oauth: Value| json!({ "claudeAiOauth": oauth }).to_string();
        assert_eq!(
            login_account_ids(&blob(json!({"accountUuid": " acct ", "organizationUuid": " org "}))),
            Some(("acct".into(), "org".into()))
        );
        assert_eq!(login_account_ids(&blob(json!({"accountUuid": "acct"}))), Some(("acct".into(), String::new())));
        assert_eq!(
            login_account_ids(&blob(json!({"accountUuid": "acct", "organizationUuid": null}))),
            Some(("acct".into(), String::new()))
        );
        for oauth in [
            json!({}),
            json!({"accountUuid": null}),
            json!({"accountUuid": 7}),
            json!({"accountUuid": ""}),
            json!({"accountUuid": "   "}),
            json!({"organizationUuid": "org"}),
        ] {
            assert_eq!(login_account_ids(&blob(oauth)), None);
        }
        assert_eq!(login_account_ids(""), None);
        assert_eq!(login_account_ids("sk-ant-api03-x"), None);
        assert_eq!(login_account_ids("[1]"), None);
        assert_eq!(login_account_ids("{\"mcpOAuth\":{}}"), None);
    }

    #[test]
    fn a_token_pair_needs_both_tokens_as_strings() {
        let blob = |oauth: Value| json!({ "claudeAiOauth": oauth }).to_string();
        assert!(has_oauth_token_pair(&blob(json!({"accessToken": "a", "refreshToken": "r"}))));
        assert!(!has_oauth_token_pair(&blob(json!({"accessToken": "a", "refreshToken": ""}))));
        assert!(!has_oauth_token_pair(&blob(json!({"accessToken": "a"}))));
        assert!(!has_oauth_token_pair(&blob(json!({"accessToken": 1, "refreshToken": "r"}))));
        assert!(!has_oauth_token_pair("sk-ant-api03-x"));
        assert!(!has_oauth_token_pair(""));
    }

    #[test]
    fn fingerprint_follows_the_refresh_token() {
        let a = json!({"claudeAiOauth": {"accessToken": "a1", "refreshToken": "r1"}}).to_string();
        let b = json!({"claudeAiOauth": {"accessToken": "a2", "refreshToken": "r1"}}).to_string();
        let c = json!({"claudeAiOauth": {"accessToken": "a2", "refreshToken": "r2"}}).to_string();
        assert_eq!(credential_fingerprint(&a), credential_fingerprint(&b));
        assert_ne!(credential_fingerprint(&a), credential_fingerprint(&c));
        assert!(credential_fingerprint(&a).unwrap().starts_with("sha256:"));
        assert!(credential_fingerprint("sk-ant-api03-x").unwrap().starts_with("sha256-full:"));
        assert_eq!(credential_fingerprint(""), None);
        // Known vector: sha256("r1"), as Python's hashlib computes it.
        assert_eq!(
            credential_fingerprint(&a).unwrap(),
            "sha256:82f3e9c695dc6b8d1b11818d5701919e286de8d47f7c3eb3100c485f79e57828"
        );
    }

    #[test]
    fn wiped_blob_is_detected() {
        let wiped = json!({"claudeAiOauth": {"accessToken": "", "refreshToken": "", "scopes": []}}).to_string();
        let live = json!({"claudeAiOauth": {"accessToken": "a", "refreshToken": ""}}).to_string();
        assert!(is_wiped(&wiped));
        assert!(!is_wiped(&live));
        assert!(!is_wiped("{\"mcpOAuth\":{}}"));
    }

    #[test]
    fn merge_takes_shared_fields_from_live_and_the_login_from_target() {
        let target = json!({
            "claudeAiOauth": {"accessToken": "t"},
            "trustedDeviceToken": "target-device",
            "mcpOAuth": {"stale": true},
            "pluginSecrets": {"old": 1}
        })
        .to_string();
        let live = json!({
            "claudeAiOauth": {"accessToken": "live"},
            "trustedDeviceToken": "live-device",
            "mcpOAuth": {"fresh": true}
        })
        .to_string();
        let merged: Value = serde_json::from_str(&prepare_for_activation(&target, Some(&live))).unwrap();
        assert_eq!(merged["claudeAiOauth"]["accessToken"], "t");
        assert_eq!(merged["trustedDeviceToken"], "target-device");
        assert_eq!(merged["mcpOAuth"], json!({"fresh": true}));
        // Absent from the live side, so not resurrected from the snapshot.
        assert!(merged.get("pluginSecrets").is_none());
    }

    #[test]
    fn merge_leaves_api_keys_and_no_live_state_alone() {
        assert_eq!(prepare_for_activation("sk-ant-api03-x", Some("{\"mcpOAuth\":{}}")), "sk-ant-api03-x");
        let target = json!({"claudeAiOauth": {"accessToken": "t"}, "mcpOAuth": {"a": 1}}).to_string();
        assert_eq!(prepare_for_activation(&target, None), target);
        assert_eq!(prepare_for_activation(&target, Some("sk-ant-api03-live")), target);
    }

    #[test]
    fn rich_overflow_pointer_stays_with_the_target() {
        let target = json!({"claudeAiOauth": {}, "keychainOverflow": {"slot": 1, "key": "k", "extra": 1}}).to_string();
        let live = json!({"claudeAiOauth": {}, "keychainOverflow": {"slot": 2, "key": "z"}}).to_string();
        let merged: Value = serde_json::from_str(&prepare_for_activation(&target, Some(&live))).unwrap();
        assert_eq!(merged["keychainOverflow"]["slot"], 1);
    }

    #[test]
    fn approved_form_is_the_last_twenty_chars() {
        assert_eq!(approved_form("sk-ant-api03-0123456789abcdefghij"), "0123456789abcdefghij");
        assert_eq!(approved_form("short"), "short");
    }

    #[test]
    fn newer_generation_is_shown_by_the_stamps() {
        let blob = |oauth: Value| json!({ "claudeAiOauth": oauth }).to_string();
        let live = extract_oauth_data(&blob(json!({
            "accessToken": "at-new", "refreshToken": "rt-new",
            "expiresAt": 2000, "refreshTokenExpiresAt": 9_000_000_000_300i64,
        })))
        .unwrap();
        let backup = blob(json!({
            "accessToken": "at-old", "refreshToken": "rt-old",
            "expiresAt": 500, "refreshTokenExpiresAt": 9_000_000_000_000i64,
        }));
        let other_line = blob(json!({
            "accessToken": "at-x", "refreshToken": "rt-x",
            "expiresAt": 500, "refreshTokenExpiresAt": 8_000_000_000_000i64,
        }));
        // Same sign-in stamp (within the jitter), later access-token expiry.
        assert!(live_is_newer_generation(&live, &backup, &[]));
        assert!(live_is_newer_generation(&live, &backup, &[(&other_line, false), ("", false)]));
        // Another slot sharing the stamp, or one that cannot be read,
        // refuses: the stamps no longer name one slot.
        assert!(!live_is_newer_generation(&live, &backup, &[(&backup, false)]));
        assert!(!live_is_newer_generation(&live, &backup, &[(&other_line, true)]));
        // Not a later generation.
        let older = extract_oauth_data(&blob(json!({
            "accessToken": "at-new", "refreshToken": "rt-new",
            "expiresAt": 500, "refreshTokenExpiresAt": 9_000_000_000_300i64,
        })))
        .unwrap();
        assert!(!live_is_newer_generation(&older, &backup, &[]));
        // A different sign-in altogether.
        let other_signin = extract_oauth_data(&blob(json!({
            "accessToken": "at-new", "refreshToken": "rt-new",
            "expiresAt": 2000, "refreshTokenExpiresAt": 9_000_000_100_000i64,
        })))
        .unwrap();
        assert!(!live_is_newer_generation(&other_signin, &backup, &[]));
        // No stamp, no refresh token, no backup: nothing to compare.
        let unstamped = extract_oauth_data(&blob(json!({
            "accessToken": "at-new", "refreshToken": "rt-new", "expiresAt": 2000,
        })))
        .unwrap();
        assert!(!live_is_newer_generation(&unstamped, &backup, &[]));
        let setup_token = extract_oauth_data(&blob(json!({"accessToken": "at-setup"}))).unwrap();
        assert!(!live_is_newer_generation(&setup_token, &backup, &[]));
        assert!(!live_is_newer_generation(&live, "", &[]));
        // A stamp that is no number refuses rather than compares as text.
        let textual = extract_oauth_data(&blob(json!({
            "accessToken": "at-new", "refreshToken": "rt-new",
            "expiresAt": 2000, "refreshTokenExpiresAt": "9000000000300",
        })))
        .unwrap();
        assert!(!live_is_newer_generation(&textual, &backup, &[]));
    }

    #[test]
    fn expiry_uses_a_five_minute_buffer() {
        let soon = json!({"claudeAiOauth": {"expiresAt": now_ms() + 60_000}}).to_string();
        let later = json!({"claudeAiOauth": {"expiresAt": now_ms() + 3_600_000}}).to_string();
        let none = json!({"claudeAiOauth": {"accessToken": "x"}}).to_string();
        assert!(is_access_token_expired(&soon));
        assert!(!is_access_token_expired(&later));
        assert!(!is_access_token_expired(&none));
    }
}
