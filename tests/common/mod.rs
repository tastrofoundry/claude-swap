//! Test sandbox: a temporary home directory, a directory-backed fake
//! Keychain, and a local mock of the API endpoints cswap talks to. Nothing
//! here can reach the developer's real Claude Code login.

#![allow(dead_code)]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{json, Value};

/// `(status, body, extra headers)`.
pub type CannedReply = (u16, String, Vec<(String, String)>);

#[derive(Default)]
pub struct MockState {
    /// access token -> reply
    pub usage: HashMap<String, CannedReply>,
    /// access token -> profile body
    pub profiles: HashMap<String, String>,
    /// refresh token -> (status, body)
    pub refresh: HashMap<String, (u16, String)>,
    /// One line per request received: "GET /path token" or "POST /path refresh-token".
    pub log: Vec<String>,
}

pub struct MockServer {
    pub port: u16,
    pub state: Arc<Mutex<MockState>>,
}

fn respond(stream: &mut TcpStream, status: u16, body: &str, headers: &[(String, String)]) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        429 => "Too Many Requests",
        _ => "Status",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

fn handle(mut stream: TcpStream, state: &Arc<Mutex<MockState>>) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let mut content_length = 0usize;
    let mut bearer = String::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "content-length" => content_length = value.parse().unwrap_or(0),
            "authorization" => bearer = value.trim_start_matches("Bearer ").to_string(),
            _ => {}
        }
    }
    while buf.len() < header_end + content_length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let body = String::from_utf8_lossy(&buf[header_end..]).into_owned();
    let mut st = state.lock().unwrap();
    match (method, path) {
        ("GET", "/api/oauth/usage") => {
            st.log.push(format!("GET usage {bearer}"));
            match st.usage.get(&bearer).cloned() {
                Some((status, body, headers)) => respond(&mut stream, status, &body, &headers),
                None => respond(&mut stream, 401, r#"{"error":{"type":"authentication_error"}}"#, &[]),
            }
        }
        ("GET", "/api/oauth/profile") => {
            st.log.push(format!("GET profile {bearer}"));
            match st.profiles.get(&bearer).cloned() {
                Some(body) => respond(&mut stream, 200, &body, &[]),
                None => respond(&mut stream, 401, "{}", &[]),
            }
        }
        ("POST", "/v1/oauth/token") => {
            let refresh_token = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v.get("refresh_token").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_default();
            st.log.push(format!("POST token {refresh_token}"));
            match st.refresh.get(&refresh_token).cloned() {
                Some((status, body)) => respond(&mut stream, status, &body, &[]),
                None => respond(&mut stream, 400, r#"{"error":"invalid_grant"}"#, &[]),
            }
        }
        _ => {
            st.log.push(format!("{method} {path}"));
            respond(&mut stream, 404, "{}", &[]);
        }
    }
}

impl MockServer {
    pub fn start() -> MockServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(MockState::default()));
        let shared = Arc::clone(&state);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let shared = Arc::clone(&shared);
                thread::spawn(move || handle(stream, &shared));
            }
        });
        MockServer { port, state }
    }

    pub fn log(&self) -> Vec<String> {
        self.state.lock().unwrap().log.clone()
    }

    pub fn count(&self, prefix: &str) -> usize {
        self.log().iter().filter(|l| l.starts_with(prefix)).count()
    }

    pub fn clear_log(&self) {
        self.state.lock().unwrap().log.clear();
    }

    /// Serve a usage reading for an access token.
    pub fn set_usage(&self, token: &str, five_hour: f64, seven_day: f64) {
        let reset = |secs: i64| chrono::DateTime::from_timestamp(now() + secs, 0).unwrap().to_rfc3339();
        let body = json!({
            "five_hour": {"utilization": five_hour, "resets_at": reset(2 * 3600)},
            "seven_day": {"utilization": seven_day, "resets_at": reset(3 * 86400)},
        });
        self.state.lock().unwrap().usage.insert(token.to_string(), (200, body.to_string(), vec![]));
    }

    /// Serve a weekly-only reading (an account with no 5-hour window), with
    /// the weekly reset `resets_in` seconds away and an optional per-model
    /// weekly window.
    pub fn set_weekly(&self, token: &str, seven_day: f64, resets_in: i64, fable: Option<f64>) {
        let reset = chrono::DateTime::from_timestamp(now() + resets_in, 0).unwrap().to_rfc3339();
        let mut body = json!({"seven_day": {"utilization": seven_day, "resets_at": reset}});
        if let Some(pct) = fable {
            body["limits"] = json!([{
                "kind": "weekly_scoped", "scope": {"model": {"display_name": "Fable"}},
                "percent": pct, "resets_at": reset,
            }]);
        }
        self.state.lock().unwrap().usage.insert(token.to_string(), (200, body.to_string(), vec![]));
    }

    pub fn set_usage_error(&self, token: &str, status: u16, retry_after: Option<&str>) {
        let headers = retry_after.map(|v| vec![("Retry-After".to_string(), v.to_string())]).unwrap_or_default();
        self.state.lock().unwrap().usage.insert(token.to_string(), (status, "{}".to_string(), headers));
    }

    /// Make the identity endpoint resolve a token to an account.
    pub fn set_profile(&self, token: &str, account: &Account) {
        let body = json!({
            "account": {"uuid": account.uuid, "email": account.email},
            "organization": {
                "uuid": account.org_uuid,
                "rate_limit_tier": "default_claude_max_5x",
                "organization_type": "claude_max",
            },
        });
        self.state.lock().unwrap().profiles.insert(token.to_string(), body.to_string());
    }

    /// Make a refresh token exchange for a new pair.
    pub fn set_refresh(&self, refresh_token: &str, new_access: &str, new_refresh: &str) {
        let body = json!({"access_token": new_access, "refresh_token": new_refresh, "expires_in": 28800});
        self.state.lock().unwrap().refresh.insert(refresh_token.to_string(), (200, body.to_string()));
    }

    pub fn set_refresh_dead(&self, refresh_token: &str) {
        self.state
            .lock()
            .unwrap()
            .refresh
            .insert(refresh_token.to_string(), (400, r#"{"error":"invalid_grant"}"#.to_string()));
    }
}

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64
}

#[derive(Clone)]
pub struct Account {
    pub email: String,
    pub uuid: String,
    pub org_uuid: String,
    pub org_name: String,
}

impl Account {
    pub fn new(email: &str, uuid: &str) -> Account {
        Account { email: email.into(), uuid: uuid.into(), org_uuid: String::new(), org_name: String::new() }
    }

    pub fn org(mut self, uuid: &str, name: &str) -> Account {
        self.org_uuid = uuid.into();
        self.org_name = name.into();
        self
    }
}

/// An OAuth credential blob whose access token expires `expires_in` seconds
/// from now.
pub fn credential(access: &str, refresh: &str, expires_in: i64) -> String {
    json!({
        "claudeAiOauth": {
            "accessToken": access,
            "refreshToken": refresh,
            "expiresAt": (now() + expires_in) * 1000,
            "scopes": ["user:inference", "user:profile"],
        }
    })
    .to_string()
}

fn hex(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}

pub struct Sandbox {
    dir: tempfile::TempDir,
    pub server: MockServer,
    pub platform: &'static str,
}

pub const USER: &str = "tester";

impl Sandbox {
    /// `platform` is `linux` (file backends) or `macos` (fake Keychain).
    pub fn new(platform: &'static str) -> Sandbox {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("home/.claude")).unwrap();
        std::fs::create_dir_all(dir.path().join("keychain")).unwrap();
        Sandbox { dir, server: MockServer::start(), platform }
    }

    pub fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    pub fn keychain_dir(&self) -> PathBuf {
        self.dir.path().join("keychain")
    }

    /// cswap's data directory for this platform.
    pub fn data(&self) -> PathBuf {
        if self.platform == "linux" {
            self.home().join(".local/share/claude-swap")
        } else {
            self.home().join(".claude-swap-backup")
        }
    }

    pub fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cswap"));
        cmd.env_clear()
            .env("HOME", self.home())
            .env("USER", USER)
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("CSWAP_TEST_PLATFORM", self.platform)
            .env("CSWAP_FAKE_KEYCHAIN_DIR", self.keychain_dir())
            .env("CSWAP_TEST_API_BASE", format!("http://127.0.0.1:{}", self.server.port))
            .env("CSWAP_TEST_TOKEN_URL", format!("http://127.0.0.1:{}/v1/oauth/token", self.server.port))
            .env("NO_COLOR", "1")
            .current_dir(self.home())
            .stdin(Stdio::null());
        cmd
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    /// Run and require success; returns stdout.
    pub fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "cswap {args:?} failed ({:?})\nstdout: {}\nstderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    pub fn json(&self, args: &[&str]) -> Value {
        let text = self.ok(args);
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("not JSON ({e}): {text}"))
    }

    pub fn config_path(&self) -> PathBuf {
        self.home().join(".claude.json")
    }

    fn keychain_item(&self, service: &str, account: &str) -> PathBuf {
        self.keychain_dir().join(format!("{}.{}", hex(service), hex(account)))
    }

    /// Put Claude Code into the state "signed in as `account`".
    pub fn login_as(&self, account: &Account, credentials: &str) {
        let mut config: Value = std::fs::read(self.config_path())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_else(|| json!({"numStartups": 7, "projects": {"/work": {"allowedTools": []}}}));
        config["oauthAccount"] = json!({
            "emailAddress": account.email,
            "accountUuid": account.uuid,
            "organizationUuid": account.org_uuid,
            "organizationName": account.org_name,
        });
        std::fs::write(self.config_path(), serde_json::to_string_pretty(&config).unwrap()).unwrap();
        self.set_live_credentials(credentials);
    }

    pub fn set_live_credentials(&self, credentials: &str) {
        if self.platform == "macos" {
            std::fs::write(self.keychain_item("Claude Code-credentials", USER), credentials).unwrap();
        } else {
            std::fs::write(self.home().join(".claude/.credentials.json"), credentials).unwrap();
        }
    }

    pub fn live_credentials(&self) -> String {
        let path = if self.platform == "macos" {
            self.keychain_item("Claude Code-credentials", USER)
        } else {
            self.home().join(".claude/.credentials.json")
        };
        std::fs::read_to_string(path).unwrap_or_default()
    }

    pub fn live_config(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.config_path()).unwrap()).unwrap()
    }

    /// An account's stored backup credential, read the way cswap stores it.
    pub fn backup(&self, num: u32, email: &str) -> String {
        use base64::Engine;
        let enc = self.data().join(format!("credentials/.creds-{num}-{email}.enc"));
        if let Ok(text) = std::fs::read_to_string(&enc) {
            let bytes = base64::engine::general_purpose::STANDARD.decode(text.trim()).unwrap();
            return String::from_utf8(bytes).unwrap();
        }
        std::fs::read_to_string(self.keychain_item("claude-swap", &format!("account-{num}-{email}")))
            .unwrap_or_default()
    }

    pub fn roster(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.data().join("sequence.json")).unwrap()).unwrap()
    }

    /// Register a running Claude Code session in the default profile, the
    /// way Claude Code records one. The pid is this test process, which is
    /// alive for as long as the test runs.
    pub fn claude_session(&self, session_id: &str, cwd: &str, status: &str) {
        let dir = self.home().join(".claude/sessions");
        std::fs::create_dir_all(&dir).unwrap();
        let record = json!({
            "pid": std::process::id(), "sessionId": session_id, "cwd": cwd,
            "kind": "interactive", "entrypoint": "cli", "status": status,
        });
        std::fs::write(dir.join(format!("{}.json", std::process::id())), record.to_string()).unwrap();
    }

    /// Append the record Claude Code writes when a request is refused for
    /// quota to a session's transcript.
    pub fn log_limit_hit(&self, session_id: &str, cwd: &str, limit_type: &str, seconds_ago: i64, resets_in: i64) {
        let slug: String = cwd.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
        let dir = self.home().join(".claude/projects").join(slug);
        std::fs::create_dir_all(&dir).unwrap();
        let at = chrono::DateTime::from_timestamp(now() - seconds_ago, 0).unwrap();
        let record = json!({
            "type": "assistant", "isApiErrorMessage": true, "error": "rate_limit",
            "apiError": "usage_limit_reached", "sessionId": session_id,
            "timestamp": at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
            "quotaLimits": {"status": "rejected", "rateLimitType": limit_type, "resetsAt": now() + resets_in},
            "message": {"model": "<synthetic>", "content": [{"type": "text", "text": "You've hit your weekly limit"}]},
        });
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(format!("{session_id}.jsonl")))
            .unwrap();
        writeln!(file, "{}", json!({"type": "user", "message": {"content": "hello"}})).unwrap();
        writeln!(file, "{record}").unwrap();
    }

    /// Make the roster look last changed `seconds_ago` (a switch or an edit
    /// moments ago makes limit records unattributable).
    pub fn age_roster(&self, seconds_ago: i64) {
        let path = self.data().join("sequence.json");
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let at = chrono::DateTime::from_timestamp(now() - seconds_ago, 0).unwrap();
        doc["lastUpdated"] = json!(at.format("%Y-%m-%dT%H:%M:%SZ").to_string());
        std::fs::write(&path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
    }

    pub fn lock_keychain(&self, locked: bool) {
        let marker = self.keychain_dir().join("LOCKED");
        if locked {
            std::fs::write(marker, "").unwrap();
        } else {
            let _ = std::fs::remove_file(marker);
        }
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }
}

pub fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

pub fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Two accounts, both added, with account 2 the live login.
pub struct Fleet {
    pub sb: Sandbox,
    pub a: Account,
    pub b: Account,
}

/// Three weekly-only accounts (no 5-hour window), all added, with account 3
/// the live login. Tokens are `at-<n>` / `rt-<n>`.
pub fn three_weekly_accounts() -> (Sandbox, Vec<Account>) {
    let sb = Sandbox::new("linux");
    let accounts = vec![
        Account::new("one@example.com", "uuid-1"),
        Account::new("two@example.com", "uuid-2"),
        Account::new("three@example.com", "uuid-3"),
    ];
    for (i, account) in accounts.iter().enumerate() {
        let n = i + 1;
        sb.server.set_profile(&format!("at-{n}"), account);
        sb.server.set_weekly(&format!("at-{n}"), 10.0, 5 * 86400, None);
        sb.login_as(account, &credential(&format!("at-{n}"), &format!("rt-{n}"), 3600));
        sb.ok(&["add"]);
    }
    (sb, accounts)
}

pub fn two_accounts(platform: &'static str) -> Fleet {
    let sb = Sandbox::new(platform);
    let a = Account::new("alice@example.com", "uuid-a");
    let b = Account::new("bob@example.com", "uuid-b").org("org-b", "Acme");
    for (account, access, refresh) in [(&a, "at-a1", "rt-a1"), (&b, "at-b1", "rt-b1")] {
        sb.server.set_profile(access, account);
        sb.server.set_usage(access, 20.0, 10.0);
        sb.login_as(account, &credential(access, refresh, 3600));
        sb.ok(&["add"]);
    }
    Fleet { sb, a, b }
}
