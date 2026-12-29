//! Network calls: usage, token refresh and identity.
//!
//! Every function here is "never fails loudly": a failure becomes an error
//! kind the caller records, because a usage read must never stop a command.
//! Nothing in this module may be called while a credential or config lock is
//! held, with one deliberate exception documented at the active-account
//! refresh.

use std::sync::OnceLock;
use std::time::Duration;

use serde_json::{json, Value};
use ureq::tls::{RootCerts, TlsConfig};
use ureq::Agent;

use crate::creds;
use crate::jsonio::Object;
use crate::log;

pub const OAUTH_BETA_HEADER: &str = "oauth-2025-04-20";
pub const OAUTH_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const OAUTH_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
const API_BASE: &str = "https://api.anthropic.com";
const USER_AGENT: &str = concat!("cswap/", env!("CARGO_PKG_VERSION"));

pub const USAGE_TIMEOUT: Duration = Duration::from_secs(5);
/// An idle account's refresh, sent through its consume gate. A refresh token
/// is spent once sent: giving up on a slow reply loses the successor while
/// the server retires the old token, so this waits as long as Claude Code
/// does for the same request.
pub const GATE_REFRESH_TIMEOUT: Duration = Duration::from_secs(30);
/// The active-account refresh runs under Claude Code's credential locks, so
/// it gets a tighter budget.
pub const ACTIVE_REFRESH_TIMEOUT: Duration = Duration::from_secs(6);
const PROFILE_TIMEOUT: Duration = Duration::from_secs(5);

fn api_base() -> String {
    // Test seam, compiled out of release builds.
    #[cfg(debug_assertions)]
    if let Ok(v) = std::env::var("CSWAP_TEST_API_BASE") {
        if !v.is_empty() {
            return v;
        }
    }
    API_BASE.to_string()
}

fn token_url() -> String {
    #[cfg(debug_assertions)]
    if let Ok(v) = std::env::var("CSWAP_TEST_TOKEN_URL") {
        if !v.is_empty() {
            return v;
        }
    }
    OAUTH_TOKEN_URL.to_string()
}

fn agent() -> &'static Agent {
    static AGENT: OnceLock<Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        Agent::config_builder()
            .user_agent(USER_AGENT)
            // Error statuses carry the body and headers we classify on.
            .http_status_as_error(false)
            // No request here follows a redirect. Each one carries a token
            // (a bearer header, or a refresh token in the body), and a
            // followed redirect would hand it to another address and report
            // that address's answer as the endpoint's: its 401 would spend an
            // idle account's refresh, its `invalid_grant` would mark a
            // working login dead. With zero allowed, the 3xx itself comes
            // back and is classified like any other unexpected status.
            .max_redirects(0)
            // The OS trust store, so corporate TLS-inspecting proxies work.
            .tls_config(TlsConfig::builder().root_certs(RootCerts::PlatformVerifier).build())
            .build()
            .new_agent()
    })
}

struct HttpReply {
    status: u16,
    body: String,
    retry_after_s: Option<f64>,
    /// Raw `Retry-After` value, for the refresh log's cause (sanitised
    /// there; header values are server-controlled).
    retry_after_raw: Option<String>,
    request_id: Option<String>,
}

enum HttpFailure {
    Timeout,
    TlsCert,
    Network(String),
}

fn classify_transport(e: ureq::Error) -> HttpFailure {
    match e {
        ureq::Error::Timeout(_) => HttpFailure::Timeout,
        ureq::Error::Rustls(inner) => {
            // rustls reports verification failures as "invalid peer
            // certificate: ..."; the type itself is not nameable from here.
            let text = inner.to_string();
            if text.to_lowercase().contains("certificate") {
                HttpFailure::TlsCert
            } else {
                HttpFailure::Network(text)
            }
        }
        ureq::Error::Io(io) if io.kind() == std::io::ErrorKind::TimedOut => HttpFailure::Timeout,
        other => HttpFailure::Network(other.to_string()),
    }
}

/// `Retry-After` in its seconds form; the HTTP-date form is ignored.
fn parse_retry_after(value: Option<&str>) -> Option<f64> {
    let secs: f64 = value?.trim().parse().ok()?;
    secs.is_finite().then_some(secs.max(0.0))
}

fn read_reply(result: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Result<HttpReply, HttpFailure> {
    let mut resp = result.map_err(classify_transport)?;
    let status = resp.status().as_u16();
    let header = |name: &str| resp.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
    let retry_after_raw = header("retry-after");
    let request_id = header("x-request-id");
    let retry_after_s = parse_retry_after(retry_after_raw.as_deref());
    let body = resp.body_mut().with_config().limit(4 * 1024 * 1024).read_to_string().map_err(classify_transport)?;
    Ok(HttpReply { status, body, retry_after_s, retry_after_raw, request_id })
}

/// Log-safe cause of a transient refresh failure over HTTP: never the body.
///
/// Header values are server-controlled, so only a safe character set is kept
/// (a folded header can carry CR/LF and would forge a log line) and capped.
fn transient_http_cause(status: u16, retry_after: Option<&str>, request_id: Option<&str>) -> String {
    let mut parts = vec![format!("HTTP {status}")];
    for (name, raw) in [("retry-after", retry_after), ("x-request-id", request_id)] {
        let value: String = raw
            .unwrap_or("")
            .chars()
            .filter(|c| c.is_ascii() && (c.is_ascii_alphanumeric() || " ._:-".contains(*c)))
            .take(64)
            .collect::<String>()
            .trim()
            .to_string();
        if !value.is_empty() {
            parts.push(format!("{name}={value}"));
        }
    }
    parts.join(", ")
}

fn get(url: &str, headers: &[(&str, &str)], timeout: Duration) -> Result<HttpReply, HttpFailure> {
    let mut req = agent().get(url);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    read_reply(req.config().timeout_global(Some(timeout)).build().call())
}

fn post_json(url: &str, headers: &[(&str, &str)], body: &Value, timeout: Duration) -> Result<HttpReply, HttpFailure> {
    let mut req = agent().post(url).header("Content-Type", "application/json");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    read_reply(req.config().timeout_global(Some(timeout)).build().send(body.to_string()))
}

// -- usage --------------------------------------------------------------------

/// A failed usage read: a stable kind string plus the server's `Retry-After`.
#[derive(Debug, Clone, PartialEq)]
pub struct FetchError {
    pub kind: String,
    pub retry_after_s: Option<f64>,
}

impl FetchError {
    pub fn kind(kind: &str) -> Self {
        FetchError { kind: kind.to_string(), retry_after_s: None }
    }
}

fn classify_http(status: u16, body: &str, retry_after_s: Option<f64>) -> FetchError {
    if status == 403 {
        let head: String = body.chars().take(4096).collect();
        let code = serde_json::from_str::<Value>(&head)
            .ok()
            .and_then(|v| v.pointer("/error/details/error_code").and_then(Value::as_str).map(str::to_string));
        if code.as_deref() == Some("oauth_not_allowed_for_organization") {
            return FetchError { kind: "oauth_not_allowed_for_organization".into(), retry_after_s };
        }
    }
    FetchError { kind: format!("http-{status}"), retry_after_s }
}

fn classify_failure(f: HttpFailure) -> FetchError {
    match f {
        HttpFailure::Timeout => FetchError::kind("timeout"),
        HttpFailure::TlsCert => FetchError::kind("tls-cert"),
        HttpFailure::Network(detail) => {
            log::debug(format!("network error: {detail}"));
            FetchError::kind("network")
        }
    }
}

/// GET the raw usage document for an access token.
pub fn fetch_usage_raw(access_token: &str) -> Result<Value, FetchError> {
    let url = format!("{}/api/oauth/usage", api_base());
    let auth = format!("Bearer {access_token}");
    let reply = get(&url, &[("Authorization", auth.as_str()), ("anthropic-beta", OAUTH_BETA_HEADER)], USAGE_TIMEOUT)
        .map_err(classify_failure)?;
    if !(200..300).contains(&reply.status) {
        return Err(classify_http(reply.status, &reply.body, reply.retry_after_s));
    }
    serde_json::from_str::<Value>(&reply.body).map_err(|_| FetchError::kind("bad-response"))
}

// -- refresh ------------------------------------------------------------------

/// The account identity a token-endpoint or profile reply names.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Identity {
    pub uuid: String,
    pub email: Option<String>,
    /// `None` means the reply carried no organization at all (structurally
    /// absent), which is not the same as a personal account.
    pub organization_uuid: Option<String>,
}

/// Result of a refresh-token grant attempt.
///
/// `error` separates a dead lineage (`invalid_grant`, `no_refresh_token`:
/// permanent, quarantine and stop retrying) from everything else
/// (`transient`: the token may still be valid, or its fate is unknown).
#[derive(Debug, Clone, Default)]
pub struct RefreshOutcome {
    /// The full rotated credential JSON on success.
    pub credentials: Option<String>,
    pub error: Option<String>,
    pub token_account: Option<Identity>,
    /// Lineage fingerprint of the blob whose grant was spent.
    pub consumed_fp: Option<String>,
    /// A successor that could not be stored was preserved in the stash.
    pub stashed: bool,
}

impl RefreshOutcome {
    pub fn failed(error: &str) -> Self {
        RefreshOutcome { error: Some(error.to_string()), ..Default::default() }
    }
}

/// `map[outer][inner]`, when `outer` is an object.
fn sub<'a>(map: &'a Object, outer: &str, inner: &str) -> Option<&'a Value> {
    map.get(outer)?.as_object()?.get(inner)
}

fn nonempty(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

/// Exchange a credential's refresh token for a new access token.
///
/// On success the reply is applied to the same blob with every other key
/// preserved. Refresh tokens are single-use: an accepted grant retires its
/// predecessor server-side, so the caller must persist the successor or
/// preserve it before doing anything else.
///
/// `slot` is logging only (an account number, when the caller has one):
/// without it the "Refresh POST for account" line reads None, and the log
/// cannot tell which slot's grant was posted. Every attempt that reaches
/// the POST logs that line with its result and duration; refusals before
/// the POST (no refresh token, a condemned lineage refused by the caller,
/// a certificate failure or another pre-reply transport failure) do not,
/// because no grant can have been spent.
pub fn refresh(credentials: &str, timeout: Duration, slot: Option<&str>) -> RefreshOutcome {
    let Ok(Value::Object(blob)) = serde_json::from_str::<Value>(credentials) else {
        return RefreshOutcome::failed("transient");
    };
    let refresh_token = blob
        .get("claudeAiOauth")
        .and_then(Value::as_object)
        .and_then(|o| o.get("refreshToken"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let Some(refresh_token) = refresh_token else {
        return RefreshOutcome::failed("no_refresh_token");
    };
    let fp = creds::credential_fingerprint(credentials).unwrap_or_default();
    let fp19: String = fp.chars().take(19).collect();
    let body = json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
        "client_id": OAUTH_CLIENT_ID,
    });
    let fate_unknown = |what: &str| {
        log::warn(format!(
            "OAuth refresh for {fp19} got no usable reply ({what}). The refresh token on disk may \
             now be spent; if the next refresh fails with invalid_grant, log in again and re-run \
             `cswap add`."
        ));
    };
    let account = slot.unwrap_or("None");
    let started = std::time::Instant::now();
    // One line per POST that was attempted: result and duration, with a
    // log-safe cause only (status and sanitised headers, or a failure
    // class) — never a body, which can hold tokens.
    let log_ok = |started: std::time::Instant| {
        log::info(format!("Refresh POST for account {account}: ok in {:.1} s", started.elapsed().as_secs_f64()));
    };
    let log_failed = |started: std::time::Instant, kind: &str| {
        log::info(format!(
            "Refresh POST for account {account}: failed ({kind}) in {:.1} s",
            started.elapsed().as_secs_f64()
        ));
    };
    let log_transient = |started: std::time::Instant, cause: &str| {
        log::info(format!(
            "Refresh POST for account {account}: failed (transient): {cause} in {:.1} s",
            started.elapsed().as_secs_f64()
        ));
    };
    let reply = match post_json(&token_url(), &[], &body, timeout) {
        Ok(r) => r,
        Err(HttpFailure::Timeout) => {
            fate_unknown("timeout");
            log_transient(started, "TimeoutError");
            return RefreshOutcome::failed("transient");
        }
        Err(HttpFailure::TlsCert) => {
            log::debug(format!("OAuth refresh for {fp19} not sent (certificate verification failed)"));
            return RefreshOutcome::failed("transient");
        }
        Err(HttpFailure::Network(detail)) => {
            log::info(format!("OAuth refresh for {fp19} failed before a reply: {detail}"));
            return RefreshOutcome::failed("transient");
        }
    };
    if !(200..300).contains(&reply.status) {
        // Only the top-level `error` member is read, never substring-scanned.
        let code = serde_json::from_str::<Value>(&reply.body)
            .ok()
            .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string));
        let known = [
            "invalid_request",
            "invalid_client",
            "invalid_grant",
            "unauthorized_client",
            "unsupported_grant_type",
            "invalid_scope",
        ];
        let logged = code.as_deref().filter(|c| known.contains(c)).unwrap_or("unrecognised");
        log::info(format!("OAuth refresh for {fp19} rejected: HTTP {} ({logged})", reply.status));
        if matches!(reply.status, 400 | 401 | 403) {
            match code.as_deref() {
                Some(kind @ ("invalid_grant" | "invalid_client")) => {
                    log_failed(started, kind);
                    return RefreshOutcome::failed(kind);
                }
                _ => {}
            }
        }
        if reply.status >= 500 {
            fate_unknown(&format!("HTTP {}", reply.status));
        }
        log_transient(
            started,
            &transient_http_cause(reply.status, reply.retry_after_raw.as_deref(), reply.request_id.as_deref()),
        );
        return RefreshOutcome::failed("transient");
    }
    let Ok(resp) = serde_json::from_str::<Value>(&reply.body) else {
        fate_unknown("unparseable reply");
        log_transient(started, "JSONDecodeError");
        return RefreshOutcome::failed("transient");
    };
    let Some((credentials, token_account)) = apply_token_reply(blob, &resp, creds::now_ms()) else {
        // Nothing to save: a failure to retry, not a success.
        fate_unknown("200 with no token");
        log_transient(started, "200 with no token");
        return RefreshOutcome::failed("transient");
    };
    log_ok(started);
    RefreshOutcome { credentials: Some(credentials), error: None, token_account, consumed_fp: Some(fp), stashed: false }
}

/// Apply a 200 token-endpoint reply to the credential blob, keeping every
/// other member. `None` when the reply carries neither a refresh token nor
/// an access token.
///
/// A 200 has consumed the grant whatever the body's shape, so a new refresh
/// token is kept even beside bad fields: reporting a retryable failure
/// would re-POST the spent one and `invalid_grant` a live account. A valid
/// access token is likewise kept even when `expires_in` is missing or bad:
/// the server did issue it, and discarding it would keep serving the old,
/// possibly-revoked one. Without a usable lifetime the stored `expiresAt`
/// still sorts after the value it replaces — the higher value marks the
/// newer login — and reads as expired wherever that one had passed or was
/// about to, so the next use refreshes.
fn apply_token_reply(mut blob: Object, resp: &Value, now_ms: i64) -> Option<(String, Option<Identity>)> {
    // A body that is no object carries no fields at all.
    let empty = Object::new();
    let resp = resp.as_object().unwrap_or(&empty);
    let token = |key: &str| resp.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
    let new_refresh = token("refresh_token");
    let access_token = token("access_token");
    if new_refresh.is_none() && access_token.is_none() {
        return None;
    }
    let oauth = blob.get_mut("claudeAiOauth")?.as_object_mut()?;
    if let Some(new_refresh) = new_refresh {
        oauth.insert("refreshToken".into(), json!(new_refresh));
    }
    if let Some(access_token) = access_token {
        oauth.insert("accessToken".into(), json!(access_token));
    }
    // No real lifetime is near 1e11 seconds, and the comparisons refuse
    // infinity (a huge integer parses to it): a bad value must not stamp
    // the login good, nor lose the successor to an arithmetic trap.
    let expires_in = resp.get("expires_in").and_then(Value::as_f64).filter(|x| *x > 0.0 && *x < 1e11);
    let expires_at = match (access_token.is_some(), expires_in) {
        (true, Some(secs)) => now_ms + (secs * 1000.0) as i64,
        _ => match oauth.get("expiresAt").and_then(Value::as_f64).filter(|x| x.is_finite()) {
            Some(old) => now_ms.max((old as i64).saturating_add(1)),
            None => now_ms,
        },
    };
    oauth.insert("expiresAt".into(), json!(expires_at));
    if let Some(scope) = token("scope") {
        let scopes: Vec<Value> = scope.split_whitespace().map(|s| json!(s)).collect();
        oauth.insert("scopes".into(), Value::Array(scopes));
    }
    let token_account = nonempty(sub(resp, "account", "uuid")).map(|uuid| Identity {
        uuid,
        email: sub(resp, "account", "email_address").and_then(Value::as_str).map(str::to_string),
        organization_uuid: sub(resp, "organization", "uuid").and_then(Value::as_str).map(str::to_string),
    });
    Some((Value::Object(blob).to_string(), token_account))
}

// -- identity and plan --------------------------------------------------------

fn fetch_profile_raw(access_token: &str) -> Result<Object, FetchError> {
    let url = format!("{}/api/oauth/profile", api_base());
    let auth = format!("Bearer {access_token}");
    let reply = get(&url, &[("Authorization", auth.as_str()), ("Content-Type", "application/json")], PROFILE_TIMEOUT)
        .map_err(classify_failure)?;
    if !(200..300).contains(&reply.status) {
        return Err(classify_http(reply.status, &reply.body, reply.retry_after_s));
    }
    match serde_json::from_str::<Value>(&reply.body) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(FetchError::kind("bad-response")),
    }
}

/// Whose token is this? `None` means unresolvable (offline, 401, schema
/// drift), never "wrong": callers treat it as advisory.
pub fn fetch_identity(access_token: &str) -> Option<Identity> {
    let profile = match fetch_profile_raw(access_token) {
        Ok(p) => p,
        Err(e) => {
            log::debug(format!("identity lookup failed: {}", e.kind));
            return None;
        }
    };
    let account = profile.get("account").and_then(Value::as_object)?;
    let uuid = nonempty(account.get("uuid"))?;
    Some(Identity {
        uuid,
        email: account.get("email").and_then(Value::as_str).map(str::to_string),
        organization_uuid: sub(&profile, "organization", "uuid").and_then(Value::as_str).map(str::to_string),
    })
}

/// A subscription-plan answer from the profile endpoint.
#[derive(Debug, Clone)]
pub struct PlanAnswer {
    pub plan: Object,
    pub account_uuid: Option<String>,
    pub organization_uuid: Option<String>,
}

/// Fetch the plan fields; on failure only the `Retry-After` is kept.
pub fn fetch_plan(access_token: &str) -> Result<PlanAnswer, Option<f64>> {
    let profile = fetch_profile_raw(access_token).map_err(|e| e.retry_after_s)?;
    let org = profile.get("organization").and_then(Value::as_object).ok_or(None)?;
    let tier = nonempty(org.get("rate_limit_tier")).ok_or(None)?;
    let mut plan = Object::new();
    plan.insert("tier".into(), json!(tier));
    for (src, dst) in [
        ("organization_type", "organizationType"),
        ("billing_type", "billingType"),
        ("subscription_status", "subscriptionStatus"),
    ] {
        if let Some(v) = nonempty(org.get(src)) {
            plan.insert(dst.into(), json!(v));
        }
    }
    plan.insert(
        "planDisplayName".into(),
        nonempty(org.get("plan_display_name")).map(Value::String).unwrap_or(Value::Null),
    );
    Ok(PlanAnswer {
        plan,
        account_uuid: nonempty(sub(&profile, "account", "uuid")),
        organization_uuid: nonempty(org.get("uuid")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blob(oauth: Value) -> Object {
        let Value::Object(map) = json!({"claudeAiOauth": oauth}) else { unreachable!() };
        map
    }

    fn stored(expires_at: Option<Value>) -> Object {
        let mut oauth = json!({
            "accessToken": "old-access",
            "refreshToken": "old-refresh",
            "scopes": ["user:profile"],
        });
        if let Some(at) = expires_at {
            oauth["expiresAt"] = at;
        }
        blob(oauth)
    }

    fn rotated(credentials: &str) -> Value {
        serde_json::from_str::<Value>(credentials).unwrap()["claudeAiOauth"].clone()
    }

    #[test]
    fn a_transient_http_cause_names_only_status_and_sanitised_headers() {
        let cause = |status: u16, retry: Option<&str>, req: Option<&str>| transient_http_cause(status, retry, req);
        assert_eq!(
            cause(429, Some("30"), Some("req_abc")),
            "HTTP 429, retry-after=30, x-request-id=req_abc"
        );
        assert_eq!(cause(500, None, None), "HTTP 500");
        assert_eq!(cause(429, Some(""), Some("")), "HTTP 429");
        // CR/LF dropped (no forged line), an emptied value omitted.
        assert_eq!(
            cause(429, Some("\r\n "), Some("req_a\r\nForged: x")),
            "HTTP 429, x-request-id=req_aForged: x"
        );
        // An HTTP-date keeps its spaces; the comma goes.
        assert_eq!(
            cause(429, Some("Wed, 21 Oct 2015 07:28:00 GMT"), None),
            "HTTP 429, retry-after=Wed 21 Oct 2015 07:28:00 GMT"
        );
        assert_eq!(cause(429, None, Some(&"A".repeat(200))), format!("HTTP 429, x-request-id={}", "A".repeat(64)));
        // Non-ASCII letters and digits are dropped, not kept as alphanumerics.
        assert_eq!(cause(429, None, Some("r\u{e9}q\u{663}")), "HTTP 429, x-request-id=rq");
    }

    #[test]
    fn a_well_formed_reply_rotates_both_tokens() {
        let now = creds::now_ms();
        let (credentials, account) = apply_token_reply(
            stored(Some(json!(now - 60_000))),
            &json!({
                "access_token": "new-access", "refresh_token": "new-refresh", "expires_in": 3600,
                "scope": "user:profile user:inference",
                "account": {"uuid": "uuid-1", "email_address": "a@x.com"},
                "organization": {"uuid": "org-1"},
            }),
            now,
        )
        .unwrap();
        let oauth = rotated(&credentials);
        assert_eq!(oauth["accessToken"], "new-access");
        assert_eq!(oauth["refreshToken"], "new-refresh");
        assert_eq!(oauth["expiresAt"].as_i64(), Some(now + 3_600_000));
        assert_eq!(oauth["scopes"], json!(["user:profile", "user:inference"]));
        let account = account.unwrap();
        assert_eq!(account.uuid, "uuid-1");
        assert_eq!(account.organization_uuid.as_deref(), Some("org-1"));
        assert!(!creds::is_access_token_expired(&credentials));
    }

    #[test]
    fn a_malformed_200_body_still_keeps_the_new_refresh_token() {
        // A 200 has consumed the grant whatever the body's shape, so the
        // new refresh token is kept and the login reads as expired, which
        // makes the next use refresh instead of re-POSTing the spent token.
        let huge = serde_json::from_str::<Value>(&format!("{{\"expires_in\": 1{}}}", "0".repeat(400))).unwrap();
        let cases: [(Value, &str); 4] = [
            // No access token: the old one must not get the new lifetime.
            (json!({"expires_in": 3600}), "old-access"),
            (json!({"access_token": "new-access", "expires_in": "soon"}), "new-access"),
            // An integer too large for a float must not lose the successor.
            (json!({"access_token": "new-access", "expires_in": huge["expires_in"]}), "new-access"),
            // No real lifetime is this long: it must not stamp the login good.
            (json!({"access_token": "new-access", "expires_in": 5e11}), "new-access"),
        ];
        for (mut fields, access_token) in cases {
            let mut resp = json!({"refresh_token": "new-refresh"});
            resp.as_object_mut().unwrap().append(fields.as_object_mut().unwrap());
            let now = creds::now_ms();
            let (credentials, _) = apply_token_reply(stored(Some(json!(now - 60_000))), &resp, now)
                .unwrap_or_else(|| panic!("successor lost for {resp}"));
            let oauth = rotated(&credentials);
            assert_eq!(oauth["refreshToken"], "new-refresh", "{resp}");
            assert_eq!(oauth["accessToken"], access_token, "{resp}");
            assert!(creds::is_access_token_expired(&credentials), "{resp}");
        }
    }

    #[test]
    fn a_kept_refresh_token_is_stored_newer() {
        // The higher `expiresAt` marks the newer login, so the stored value
        // sorts after a number it replaces. It reads as expired where that
        // one had passed or was about to, or where there was no number.
        let cases: [(Option<i64>, Value, bool); 4] = [
            (Some(-60_000), json!({}), true),
            (Some(120_000), json!({}), true),
            (Some(3_600_000), json!({}), false),
            (Some(-60_000), json!({"access_token": "new-access", "expires_in": -3600}), true),
        ];
        for (delta, mut fields, reads_expired) in cases {
            let now = creds::now_ms();
            let old_at = delta.map(|d| now + d);
            let mut resp = json!({"refresh_token": "new-refresh", "scope": ["user:profile"]});
            resp.as_object_mut().unwrap().append(fields.as_object_mut().unwrap());
            let (credentials, _) = apply_token_reply(stored(old_at.map(|at| json!(at))), &resp, now)
                .unwrap_or_else(|| panic!("successor lost for {resp}"));
            let oauth = rotated(&credentials);
            assert_eq!(oauth["refreshToken"], "new-refresh");
            // A `scope` that is no string leaves the stored scopes.
            assert_eq!(oauth["scopes"], json!(["user:profile"]));
            if let Some(old_at) = old_at {
                assert!(oauth["expiresAt"].as_i64().unwrap() > old_at, "{resp}");
            }
            assert_eq!(creds::is_access_token_expired(&credentials), reads_expired, "{resp}");
        }
        for old in [None, Some(json!("soon"))] {
            let now = creds::now_ms();
            let (credentials, _) =
                apply_token_reply(stored(old), &json!({"refresh_token": "new-refresh"}), now).unwrap();
            assert!(creds::is_access_token_expired(&credentials));
        }
    }

    #[test]
    fn a_200_with_no_token_is_a_failure() {
        let now = creds::now_ms();
        for body in [json!([]), json!({"access_token": "", "refresh_token": "", "expires_in": 3600}), json!("x")] {
            assert!(apply_token_reply(stored(Some(json!(now))), &body, now).is_none(), "{body}");
        }
    }
}
