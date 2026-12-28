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
    let retry_after_s = parse_retry_after(resp.headers().get("retry-after").and_then(|v| v.to_str().ok()));
    let body = resp.body_mut().with_config().limit(4 * 1024 * 1024).read_to_string().map_err(classify_transport)?;
    Ok(HttpReply { status, body, retry_after_s })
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
pub fn refresh(credentials: &str, timeout: Duration) -> RefreshOutcome {
    let Ok(Value::Object(mut blob)) = serde_json::from_str::<Value>(credentials) else {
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
    let reply = match post_json(&token_url(), &[], &body, timeout) {
        Ok(r) => r,
        Err(HttpFailure::Timeout) => {
            fate_unknown("timeout");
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
                Some("invalid_grant") => return RefreshOutcome::failed("invalid_grant"),
                Some("invalid_client") => return RefreshOutcome::failed("invalid_client"),
                _ => {}
            }
        }
        if reply.status >= 500 {
            fate_unknown(&format!("HTTP {}", reply.status));
        }
        return RefreshOutcome::failed("transient");
    }
    let Ok(Value::Object(resp)) = serde_json::from_str::<Value>(&reply.body) else {
        fate_unknown("unparseable reply");
        return RefreshOutcome::failed("transient");
    };
    let access_token = resp.get("access_token").and_then(Value::as_str).filter(|s| !s.is_empty());
    let expires_in = resp.get("expires_in").and_then(Value::as_f64);
    let (Some(access_token), Some(expires_in)) = (access_token, expires_in) else {
        fate_unknown("reply without access_token/expires_in");
        return RefreshOutcome::failed("transient");
    };
    let Some(Value::Object(oauth)) = blob.get_mut("claudeAiOauth") else {
        return RefreshOutcome::failed("transient");
    };
    oauth.insert("accessToken".into(), json!(access_token));
    oauth.insert("expiresAt".into(), json!(creds::now_ms() + (expires_in * 1000.0) as i64));
    if let Some(new_refresh) = resp.get("refresh_token").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        oauth.insert("refreshToken".into(), json!(new_refresh));
    }
    if let Some(scope) = resp.get("scope").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        let scopes: Vec<Value> = scope.split_whitespace().map(|s| json!(s)).collect();
        oauth.insert("scopes".into(), Value::Array(scopes));
    }
    let token_account = nonempty(sub(&resp, "account", "uuid")).map(|uuid| Identity {
        uuid,
        email: sub(&resp, "account", "email_address").and_then(Value::as_str).map(str::to_string),
        organization_uuid: sub(&resp, "organization", "uuid").and_then(Value::as_str).map(str::to_string),
    });
    RefreshOutcome {
        credentials: Some(Value::Object(blob).to_string()),
        error: None,
        token_account,
        consumed_fp: Some(fp),
        stashed: false,
    }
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
