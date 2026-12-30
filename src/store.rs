//! Credential storage: where credentials live and how they are read and
//! written.
//!
//! Two stores:
//!
//! - The **active** credential is Claude Code's own: the macOS Keychain item
//!   `Claude Code-credentials` (or `~/.claude/.credentials.json`) for an
//!   OAuth login, and the Keychain item `Claude Code` (or `primaryApiKey` in
//!   `~/.claude.json`) for a managed API key.
//! - Per-account **backups** are cswap's: the Keychain service `claude-swap`
//!   on macOS, base64 `.enc` files under `credentials/` elsewhere, and on a
//!   Mac whose Keychain is unusable (headless, SSH, locked).
//!
//! Backup reads are `.enc`-wins: a fallback file written while the Keychain
//! was unusable is authoritative over a possibly stale Keychain copy, so a
//! Keychain that recovers cannot shadow a newer file. A successful Keychain
//! write therefore removes the `.enc`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::creds::{approved_form, looks_like_api_key};
use crate::error::{Error, Result};
use crate::fsutil;
use crate::jsonio::{self, JsonRead, Object};
use crate::keychain::{keychain_account_name, KcResult, Keychain};
use crate::lock::FileLock;
use crate::log;
use crate::paths::{self, DataPaths};
use crate::platform::Platform;
use crate::timefmt;

/// Keychain service for per-account backups.
pub const SECURITY_SERVICE: &str = "claude-swap";
/// Keychain service of Claude Code's active OAuth credential.
pub const CLAUDE_CODE_KEYCHAIN_SERVICE: &str = "Claude Code-credentials";
/// Keychain service of Claude Code's active managed API key.
pub const CLAUDE_CODE_MANAGED_KEYCHAIN_SERVICE: &str = "Claude Code";

/// The active Keychain read is retried once: a login Keychain that is still
/// settling after wake, or contended by Claude Code's own polling, can fail
/// one `security` call and answer the next.
const ACTIVE_READ_ATTEMPTS: u32 = 2;
const ACTIVE_READ_RETRY_DELAY: Duration = Duration::from_millis(300);
/// After a Keychain failure the store drops to file mode so one command
/// cannot split-brain between backends. A long-running process re-probes
/// this long after the last failure.
const KEYCHAIN_RECHECK_COOLDOWN: Duration = Duration::from_secs(60);
/// How long a backup read may be served from memory for display and
/// eligibility purposes. A dashboard or the auto-switch loop would otherwise
/// spawn `security` for every account on every pass. Below the usage
/// store's fetch floor, so after a rotation inside another process's fetch
/// that changes a keychain file, an account's next fetch always re-reads.
/// The display lags such a change by at most the TTL: an older entry is
/// served only while no keychain file has changed (see
/// [`backup_cache_hit_valid`]).
const BACKUP_READ_CACHE_TTL: Duration = Duration::from_secs(60);
/// No entry is older than this, changed files or not: a keychain kept
/// outside `~/Library/Keychains` moves no stamp.
const BACKUP_READ_CACHE_MAX_AGE: Duration = Duration::from_secs(600);

/// The change mark a cached backup read was taken under: the keychain
/// stamp and the count of failed Keychain operations, both from before the
/// read, so a write or a failure during it is not missed.
type BackupReadMark = (Option<crate::keychain::KeychainStamp>, u64);

/// Whether a cached backup read of `age` may still serve: inside the TTL
/// always; past it only while nothing has changed since the read (same
/// stamp, no Keychain operation failed — a lock leaves the files as they
/// were), and never at or past the maximum age.
fn backup_cache_hit_valid(age: Duration, mark: &BackupReadMark, read_mark: &BackupReadMark) -> bool {
    age < BACKUP_READ_CACHE_TTL || (age < BACKUP_READ_CACHE_MAX_AGE && mark.0.is_some() && mark == read_mark)
}

/// Cached backup reads, valid for one generation of the roster file.
#[derive(Default)]
struct BackupReadCache {
    /// `(mtime, length)` of `sequence.json` when the entries were read.
    generation: Option<(std::time::SystemTime, u64)>,
    entries: std::collections::HashMap<(String, String), (String, Instant, BackupReadMark)>,
}

/// Collapse `.`/`..` in a `/`-joined spelling without touching the disk, so
/// the result is the string a launcher at the target usually exports.
fn lexical_norm(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|p| *p != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push(part);
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if absolute {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

fn same_file(a: &str, b: &str) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (Ok(a), Ok(b)) = (fs::metadata(a), fs::metadata(b)) else { return false };
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        match (fs::canonicalize(a), fs::canonicalize(b)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
    }
}

/// Keychain services that may hold a profile's credential, in lookup order:
/// the profile's own exported spelling first, then its symlink target's.
/// Claude hashes the exported `CLAUDE_CONFIG_DIR` verbatim, so a symlinked
/// profile launched at its target rotates an item the link's name never
/// sees. An `override` (the unsuffixed default-profile item) stands alone.
pub fn keychain_services(config_dir: &str, service_override: Option<&str>) -> Vec<String> {
    if let Some(over) = service_override {
        return vec![over.to_string()];
    }
    let mut services = vec![keychain_service_name(config_dir)];
    let Ok(target) = fs::read_link(config_dir) else { return services };
    let target = target.to_string_lossy().into_owned();
    if Path::new(&target).is_absolute() {
        services.push(keychain_service_name(&target));
        return services;
    }
    let parent = config_dir.rfind('/').map_or("", |i| &config_dir[..i]);
    let raw = if parent.is_empty() { target } else { format!("{parent}/{target}") };
    let lexical = lexical_norm(&raw);
    if lexical != raw && same_file(&lexical, &raw) {
        services.push(keychain_service_name(&lexical));
    }
    services.push(keychain_service_name(&raw));
    services
}

/// The Keychain service Claude Code derives for a non-default config dir: it
/// hashes the raw `CLAUDE_CONFIG_DIR` value, NFC-normalized and unresolved.
pub fn keychain_service_name(config_dir: &str) -> String {
    let normalized: String = config_dir.nfc().collect();
    let digest = Sha256::digest(normalized.as_bytes());
    let hex: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("{CLAUDE_CODE_KEYCHAIN_SERVICE}-{hex}")
}

/// Whether the active config home is the default profile's.
pub fn active_profile_is_default() -> bool {
    fsutil::same_directory(&paths::claude_config_home(), &paths::default_claude_config_home())
}

/// Keychain services holding the OAuth credential for this environment, in
/// try-order.
///
/// Claude Code sources secure storage from `CLAUDE_SECURESTORAGE_CONFIG_DIR`
/// when that is defined (empty selects the default store, whose item is the
/// unsuffixed one), else from `CLAUDE_CONFIG_DIR`. The first name is the item
/// Claude Code reads for this environment and the only one cswap deletes. A
/// second name appears in one case, an explicit `CLAUDE_CONFIG_DIR` naming
/// the default profile, as a read-only fallback for users who only ever had
/// the unsuffixed item.
pub fn active_oauth_keychain_services() -> Vec<String> {
    if let Ok(secure) = std::env::var("CLAUDE_SECURESTORAGE_CONFIG_DIR") {
        if secure.is_empty() {
            return vec![CLAUDE_CODE_KEYCHAIN_SERVICE.to_string()];
        }
        return vec![keychain_service_name(&secure)];
    }
    let config_dir = std::env::var("CLAUDE_CONFIG_DIR").unwrap_or_default();
    if config_dir.is_empty() {
        return vec![CLAUDE_CODE_KEYCHAIN_SERVICE.to_string()];
    }
    let mut services = vec![keychain_service_name(&config_dir)];
    if active_profile_is_default() {
        services.push(CLAUDE_CODE_KEYCHAIN_SERVICE.to_string());
    }
    services
}

/// Whether the unsuffixed Keychain item is this environment's OAuth store.
/// Under any other profile that item holds a login cswap was not asked to
/// touch, and overwriting it would destroy a refresh token with no copy.
fn active_store_is_the_default_secure_store() -> bool {
    active_oauth_keychain_services()[0] == CLAUDE_CODE_KEYCHAIN_SERVICE
}

/// Outcome of reading Claude Code's active credential.
#[derive(Debug, Clone)]
pub struct ActiveCredentials {
    /// The credential (OAuth JSON or a raw managed key); `Some("")` when none
    /// exists in any backend; `None` on a plaintext-file read error.
    pub value: Option<String>,
    /// The OAuth Keychain read failed and nothing else covered it: the slot
    /// is unreadable, not empty.
    pub keychain_unavailable: bool,
    /// The OAuth Keychain read failed, even if a fallback covered it. The
    /// bytes served may be a stale generation (on macOS Claude Code rotates
    /// Keychain-only), so they may be shown but their refresh token must
    /// never be spent.
    pub degraded: bool,
}

#[derive(Default)]
struct KcState {
    /// Routing: `None` = not yet probed.
    usable: Option<bool>,
    /// When file mode was entered by a failure, when to re-probe.
    disabled_until: Option<Instant>,
    /// An op failed and none has succeeded since.
    op_failed: bool,
    /// How many ops have failed. Never reset, so a later success cannot
    /// revive a cached backup read that is past its TTL.
    failures: u64,
    /// The active OAuth read itself could not reach the Keychain.
    active_read_failed: bool,
    /// What a pin observed about the residual active item: `Some(true)` the
    /// delete returned, `Some(false)` it could not run.
    residual_verdict: Option<bool>,
    /// The current pin points at `.credentials.json` (OAuth write fallback).
    pinned_to_oauth_file: bool,
    /// Where the most recent active write landed: "keychain" or "file".
    last_active_backend: Option<&'static str>,
}

pub struct CredentialStore {
    pub platform: Platform,
    pub paths: DataPaths,
    kc: Box<dyn Keychain>,
    state: Mutex<KcState>,
    backup_cache: Mutex<BackupReadCache>,
    /// Where keychain files are stamped from (change detection for the
    /// display caches); `$HOME/Library/Keychains` in production.
    stamp_root: PathBuf,
}

pub fn approve_api_key(cfg: &mut Object, api_key: &str) {
    let approved = approved_form(api_key);
    let mut responses = match cfg.remove("customApiKeyResponses") {
        Some(Value::Object(m)) => m,
        _ => Object::new(),
    };
    let mut list = match responses.remove("approved") {
        Some(Value::Array(a)) => a,
        _ => Vec::new(),
    };
    if !list.iter().any(|v| v.as_str() == Some(approved.as_str())) {
        list.push(Value::String(approved.clone()));
    }
    responses.insert("approved".into(), Value::Array(list));
    responses.entry("rejected").or_insert_with(|| json!([]));
    cfg.insert("customApiKeyResponses".into(), Value::Object(responses));
}

impl CredentialStore {
    pub fn new(platform: Platform, paths: DataPaths, kc: Box<dyn Keychain>) -> Self {
        CredentialStore {
            platform,
            paths,
            kc,
            state: Mutex::new(KcState::default()),
            backup_cache: Mutex::new(BackupReadCache::default()),
            stamp_root: paths::home_dir().join("Library").join("Keychains"),
        }
    }

    /// The change stamp of this store's keychain files, or `None` where
    /// there is none to stamp (not macOS, or unreadable).
    pub fn keychain_stamp(&self) -> Option<crate::keychain::KeychainStamp> {
        crate::keychain::keychain_stamp_at(&self.stamp_root)
    }

    #[cfg(test)]
    pub(crate) fn set_stamp_root_for_test(&mut self, root: PathBuf) {
        self.stamp_root = root;
    }

    fn st(&self) -> std::sync::MutexGuard<'_, KcState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    // -- Keychain routing ---------------------------------------------------

    /// Run a Keychain call, learning usability from its outcome. A success
    /// only flips the routing `None -> true`, never `false -> true`: once a
    /// call has failed this run we stay in file mode. A failure marks the
    /// Keychain unusable and schedules a re-probe.
    fn kc_call<T>(&self, f: impl FnOnce(&dyn Keychain) -> KcResult<T>) -> KcResult<T> {
        match f(self.kc.as_ref()) {
            Ok(v) => {
                let mut st = self.st();
                st.op_failed = false;
                if st.usable.is_none() {
                    st.usable = Some(true);
                }
                Ok(v)
            }
            Err(e) => {
                let mut st = self.st();
                st.op_failed = true;
                st.failures = st.failures.wrapping_add(1);
                st.usable = Some(false);
                st.disabled_until = Some(Instant::now() + KEYCHAIN_RECHECK_COOLDOWN);
                Err(e)
            }
        }
    }

    /// Whether credential ops should target the macOS Keychain right now.
    pub fn use_keychain(&self) -> bool {
        if !self.platform.is_macos() {
            return false;
        }
        let mut st = self.st();
        if st.usable == Some(false) {
            if let Some(deadline) = st.disabled_until {
                if Instant::now() >= deadline {
                    st.usable = None;
                    st.disabled_until = None;
                }
            }
        }
        st.usable != Some(false)
    }

    /// Pin file mode for the rest of the process, with no Keychain re-probe.
    ///
    /// An active-credential write that fell back to the file may have left a
    /// stale Keychain item behind (its delete is best-effort). Re-probing
    /// later could read that residual and show the wrong account.
    fn pin_file_mode(&self, residual_cleared: bool) {
        let mut st = self.st();
        st.usable = Some(false);
        st.disabled_until = None;
        st.residual_verdict = Some(residual_cleared);
        st.pinned_to_oauth_file = false;
        if residual_cleared {
            st.op_failed = false;
            st.active_read_failed = false;
        }
    }

    /// End a pinned file mode once the file it points at is gone. Claude Code
    /// removes the plaintext file when it stores a rotation in the Keychain,
    /// so in a long-running process the pin outlives its file; from then on
    /// every active read would come back empty.
    fn lift_pin_if_oauth_file_gone(&self) {
        {
            let st = self.st();
            if !st.pinned_to_oauth_file || st.usable != Some(false) || st.disabled_until.is_some() {
                return;
            }
        }
        match fs::metadata(paths::credentials_path()) {
            Ok(meta) if meta.len() > 0 => return,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return, // cannot tell; the pin is the conservative answer
        }
        let mut st = self.st();
        st.usable = None;
        st.pinned_to_oauth_file = false;
        st.residual_verdict = None;
        drop(st);
        log::info(
            "Active credentials file is gone; reading the Keychain again (file mode had been \
             pinned by a failed Keychain write).",
        );
    }

    /// What a pin observed about the residual active item: `Some(true)` the
    /// delete returned, `Some(false)` it could not run, `None` no pin. A
    /// `Some(false)` pin must not be timed out by another Keychain read.
    pub fn residual_verdict(&self) -> Option<bool> {
        self.st().residual_verdict
    }

    /// The Keychain cannot be asked, so an empty read proves nothing.
    fn keychain_unreadable(&self) -> bool {
        if !self.platform.is_macos() || self.use_keychain() {
            return false;
        }
        self.st().op_failed
    }

    /// Where the last active write landed, or the routing hint when no write
    /// happened this run.
    pub fn active_backend(&self) -> &'static str {
        if let Some(b) = self.st().last_active_backend {
            return b;
        }
        if self.use_keychain() {
            "keychain"
        } else {
            "file"
        }
    }

    // -- active credential: read ---------------------------------------------

    /// Read one OAuth Keychain item with a bounded retry. Returns
    /// `(value, failed)`; `failed` only when every attempt errored. A
    /// genuinely absent item is not retried.
    fn read_one_oauth_keychain(&self, service: &str) -> (Option<String>, bool) {
        let account = keychain_account_name();
        let mut last = String::new();
        for attempt in 0..ACTIVE_READ_ATTEMPTS {
            match self.kc_call(|kc| kc.get(service, &account)) {
                Ok(value) => return (value.filter(|v| !v.is_empty()), false),
                Err(e) => {
                    last = e.to_string();
                    if attempt + 1 < ACTIVE_READ_ATTEMPTS {
                        thread::sleep(ACTIVE_READ_RETRY_DELAY);
                    }
                }
            }
        }
        log::warn(format!("Keychain read failed after {ACTIVE_READ_ATTEMPTS} attempt(s), trying file: {last}"));
        (None, true)
    }

    /// Read Claude Code's active credential, classifying the outcome.
    ///
    /// Tries the OAuth credential first (the Keychain item for this profile,
    /// then the plaintext file Claude Code also falls back to) and only then
    /// the managed-key locations. Trying OAuth fully first means an OAuth
    /// login that only has a file fallback is never misread as an API key.
    pub fn read_active(&self) -> ActiveCredentials {
        let mut keychain_failed = false;
        self.lift_pin_if_oauth_file_gone();
        let services = active_oauth_keychain_services();
        let keychain_asked = self.use_keychain();
        if keychain_asked {
            let (value, failed) = self.read_one_oauth_keychain(&services[0]);
            keychain_failed = failed;
            self.st().active_read_failed = failed;
            if let Some(value) = value {
                return ActiveCredentials { value: Some(value), keychain_unavailable: false, degraded: false };
            }
        } else if self.platform.is_macos() {
            let (residual, active_failed) = {
                let st = self.st();
                (st.residual_verdict, st.active_read_failed)
            };
            // Keychain already known unusable this process: if nothing is
            // found below, that absence is "keychain unavailable", not an
            // empty slot.
            if residual == Some(false) || active_failed || self.keychain_unreadable() {
                keychain_failed = true;
            }
        }

        // OAuth plaintext file (Claude Code's own fallback; every platform).
        let cred_file = paths::credentials_path();
        match fsutil::read_optional_string(&cred_file) {
            Ok(Some(text)) if !text.trim().is_empty() => {
                return ActiveCredentials { value: Some(text), keychain_unavailable: false, degraded: keychain_failed };
            }
            Ok(_) => {}
            Err(e) => {
                log::error(format!("Failed to read credentials file: {e}"));
                return ActiveCredentials {
                    value: None,
                    keychain_unavailable: keychain_failed,
                    degraded: keychain_failed,
                };
            }
        }

        // Managed API key.
        let key = self.read_managed_key();
        if !key.is_empty() {
            return ActiveCredentials { value: Some(key), keychain_unavailable: false, degraded: keychain_failed };
        }

        // The fallback OAuth item, only when nothing above answered.
        if keychain_asked && !keychain_failed && services.len() > 1 {
            let (value, failed) = if self.use_keychain() {
                let mut found = (None, false);
                for service in &services[1..] {
                    let (v, f) = self.read_one_oauth_keychain(service);
                    if v.is_some() || f {
                        found = (v, f);
                        break;
                    }
                }
                found
            } else {
                (None, true)
            };
            keychain_failed = failed;
            self.st().active_read_failed = failed;
            if let Some(value) = value {
                return ActiveCredentials { value: Some(value), keychain_unavailable: false, degraded: false };
            }
        }
        ActiveCredentials {
            value: Some(String::new()),
            keychain_unavailable: keychain_failed,
            degraded: keychain_failed,
        }
    }

    /// The active managed API key, or "" when absent. The Keychain half is
    /// default-profile-only: Claude Code's managed-key service name under a
    /// custom profile is not something cswap can derive.
    fn read_managed_key(&self) -> String {
        if active_profile_is_default() && self.use_keychain() {
            let account = keychain_account_name();
            match self.kc_call(|kc| kc.get(CLAUDE_CODE_MANAGED_KEYCHAIN_SERVICE, &account)) {
                Ok(Some(v)) if !v.is_empty() => return v,
                Ok(_) => {}
                Err(e) => log::warn(format!("Managed-key Keychain read failed: {e}")),
            }
        }
        if let Some(cfg) = jsonio::read_object_lenient(&paths::global_config_path()) {
            if let Some(key) = cfg.get("primaryApiKey").and_then(Value::as_str) {
                if !key.is_empty() {
                    return key.to_string();
                }
            }
        }
        String::new()
    }

    /// Read the OAuth credential of a specific config dir, the way Claude
    /// Code resolves it for that directory: its hashed Keychain item (or
    /// `service_override`), then its `.credentials.json`.
    ///
    /// With `strict_keychain`, an unreadable (not absent) Keychain item is an
    /// error rather than a silent fall-through to the plaintext seed, which
    /// on macOS may be a superseded generation.
    /// One service's item, with one retry under `strict` (mirroring the
    /// active read's): a settling Keychain can fail one call and answer the
    /// next. Returns the last error when every attempt errored.
    fn keychain_entry(&self, service: &str, strict: bool) -> KcResult<Option<String>> {
        let account = keychain_account_name();
        let attempts = if strict { 2 } else { 1 };
        let mut last = None;
        for attempt in 0..attempts {
            match self.kc_call(|kc| kc.get(service, &account)) {
                Ok(v) => return Ok(v),
                Err(e) => {
                    last = Some(e);
                    if attempt + 1 < attempts {
                        thread::sleep(ACTIVE_READ_RETRY_DELAY);
                    }
                }
            }
        }
        Err(last.expect("at least one attempt"))
    }

    /// A profile's own hashed Keychain item only, never its plaintext seed:
    /// `None` when absent or unreadable (the caller cannot tell, and acts
    /// only on a value it can compare).
    pub fn profile_keychain_value(&self, config_dir: &str) -> Option<String> {
        if !self.platform.is_macos() {
            return None;
        }
        self.keychain_entry(&keychain_service_name(config_dir), true).ok().flatten()
    }

    pub fn read_config_dir_credentials(
        &self,
        config_dir: &str,
        strict_keychain: bool,
        service_override: Option<&str>,
    ) -> Result<String> {
        if self.platform.is_macos() {
            for service in keychain_services(config_dir, service_override) {
                match self.keychain_entry(&service, strict_keychain) {
                    Ok(Some(v)) if !v.is_empty() => return Ok(v),
                    Ok(_) => {}
                    Err(e) => {
                        if strict_keychain {
                            return Err(Error::CredentialRead(format!(
                                "The macOS Keychain is unreadable right now ({e}); refusing to capture \
                                 a plaintext fallback that may be a superseded generation. Retry from \
                                 a GUI terminal."
                            )));
                        }
                        log::warn(format!("Keychain read for {config_dir} failed: {e}"));
                        break;
                    }
                }
            }
        }
        let file = Path::new(config_dir).join(".credentials.json");
        match fsutil::read_optional_string(&file) {
            Ok(Some(text)) if !text.trim().is_empty() => Ok(text),
            Ok(_) => Ok(String::new()),
            Err(e) => Err(Error::CredentialRead(format!("Failed to read {}: {e}", file.display()))),
        }
    }

    // -- active credential: write --------------------------------------------

    /// Apply `mutator` to `~/.claude.json` atomically, preserving every other
    /// key. Refuses when the file exists but cannot be read: writing `{}`
    /// over a torn config would lose the user's whole Claude Code state.
    fn update_global_config(&self, mutator: impl FnOnce(&mut Object)) -> Result<()> {
        let path = paths::global_config_path();
        let mut data = match jsonio::read_object(&path) {
            JsonRead::Ok(map) => map,
            JsonRead::Absent => Object::new(),
            JsonRead::Unreadable(_) => {
                return Err(Error::CredentialWrite(format!(
                    "{} exists but could not be read — refusing to overwrite it. Move or repair \
                     the file, then retry.",
                    path.display()
                )))
            }
        };
        mutator(&mut data);
        jsonio::write_object(&path, &data)
            .map_err(|e| Error::CredentialWrite(format!("Failed to write global config: {e}")))
    }

    /// Best-effort removal of the active OAuth Keychain item. Returns whether
    /// no active item can shadow the file (true off macOS).
    fn delete_active_keychain_entry(&self) -> bool {
        if !self.platform.is_macos() {
            return true;
        }
        let service = active_oauth_keychain_services().remove(0);
        self.kc.delete(&service, &keychain_account_name()).is_ok()
    }

    /// Write Claude Code's active credential, enforcing a single auth axis:
    /// activating an OAuth login clears any managed key, and activating a key
    /// clears the OAuth login, so a stale credential cannot shadow the switch.
    pub fn write_active(&self, credentials: &str) -> Result<()> {
        if looks_like_api_key(credentials) {
            self.write_managed_credentials(credentials.trim())
        } else {
            self.write_oauth_credentials(credentials)?;
            self.clear_managed_key();
            Ok(())
        }
    }

    fn write_managed_credentials(&self, api_key: &str) -> Result<()> {
        let mut wrote_to_keychain = false;
        if self.use_keychain() {
            let account = keychain_account_name();
            match self.kc_call(|kc| kc.set(CLAUDE_CODE_MANAGED_KEYCHAIN_SERVICE, &account, api_key)) {
                Ok(()) => wrote_to_keychain = true,
                Err(e) => log::warn(format!("Managed-key Keychain write failed, falling back to config: {e}")),
            }
        }
        self.update_global_config(|cfg| {
            approve_api_key(cfg, api_key);
            if wrote_to_keychain {
                // The Keychain holds the key; keep it out of plaintext config.
                cfg.remove("primaryApiKey");
            } else {
                cfg.insert("primaryApiKey".into(), Value::String(api_key.to_string()));
            }
        })?;
        self.clear_oauth_credential();
        if self.platform.is_macos() && !wrote_to_keychain {
            // The key fell back to plaintext while a stale "Claude Code" item
            // may remain, and managed-key reads check the Keychain first.
            self.pin_file_mode(false);
        }
        self.st().last_active_backend = Some(if wrote_to_keychain { "keychain" } else { "file" });
        Ok(())
    }

    /// Clear any active managed API key: the Keychain item (best-effort) and
    /// `primaryApiKey`. `customApiKeyResponses.approved` is left alone, as
    /// Claude Code's own removal does.
    fn clear_managed_key(&self) {
        if self.platform.is_macos() {
            let _ = self.kc.delete(CLAUDE_CODE_MANAGED_KEYCHAIN_SERVICE, &keychain_account_name());
        }
        let path = paths::global_config_path();
        match jsonio::read_object(&path) {
            JsonRead::Unreadable(_) => log::warn(
                "Could not clear primaryApiKey: the global config exists but could not be read \
                 (unreadable, not absent) — leaving it in place rather than overwriting it unread",
            ),
            JsonRead::Ok(cfg) if cfg.get("primaryApiKey").is_some_and(|v| !v.is_null()) => {
                if let Err(e) = self.update_global_config(|c| {
                    c.remove("primaryApiKey");
                }) {
                    log::warn(format!("Failed to clear primaryApiKey: {e}"));
                }
            }
            _ => {}
        }
    }

    /// Clear the active OAuth credential: Keychain item and plaintext file.
    fn clear_oauth_credential(&self) {
        self.st().pinned_to_oauth_file = false;
        self.delete_active_keychain_entry();
        let cred_file = paths::credentials_path();
        if let Err(e) = fs::remove_file(&cred_file) {
            if e.kind() != std::io::ErrorKind::NotFound {
                log::warn(format!("Failed to remove credentials file: {e}"));
            }
        }
    }

    fn write_active_credentials_file(&self, credentials: &str) -> std::io::Result<()> {
        let cred_file = paths::credentials_path();
        if let Some(parent) = cred_file.parent() {
            fs::create_dir_all(parent)?;
        }
        fsutil::atomic_write_text(&cred_file, credentials)
    }

    /// Write Claude Code's active OAuth credentials.
    ///
    /// On macOS with a usable Keychain and the default profile, the Keychain
    /// item is written; an already-present `.credentials.json` is then
    /// rewritten with the same bytes (never created) so its mtime moves and a
    /// running Claude Code hot-reloads instead of serving its memoized token.
    /// Otherwise the plaintext file is written and any stale Keychain item is
    /// removed so Claude Code's Keychain-first read cannot shadow it.
    fn write_oauth_credentials(&self, credentials: &str) -> Result<()> {
        let keychain_usable = self.use_keychain();
        let default_store = keychain_usable && active_store_is_the_default_secure_store();
        // The Keychain answers but the file is where this profile's write
        // belongs: a routing choice, not a fallback after a failure.
        let deliberate_file_route = keychain_usable && !default_store;
        if default_store {
            let account = keychain_account_name();
            match self.kc_call(|kc| kc.set(CLAUDE_CODE_KEYCHAIN_SERVICE, &account, credentials)) {
                Ok(()) => {
                    if paths::credentials_path().exists() {
                        if let Err(e) = self.write_active_credentials_file(credentials) {
                            log::warn(format!(
                                "Could not refresh .credentials.json after Keychain write ({e}); a \
                                 running session may not hot-reload until restart"
                            ));
                        }
                    }
                    self.st().last_active_backend = Some("keychain");
                    return Ok(());
                }
                Err(e) => log::warn(format!("Keychain write failed, falling back to file: {e}")),
            }
        }
        self.write_active_credentials_file(credentials)
            .map_err(|e| Error::CredentialWrite(format!("Failed to write credentials: {e}")))?;
        let cleared = self.delete_active_keychain_entry();
        if self.platform.is_macos() && !(deliberate_file_route && cleared) {
            self.pin_file_mode(cleared);
            self.st().pinned_to_oauth_file = true;
        }
        self.st().last_active_backend = Some("file");
        Ok(())
    }

    // -- per-account backups ---------------------------------------------------

    fn backup_username(num: &str, email: &str) -> String {
        format!("account-{num}-{email}")
    }

    fn prev_backup_username(num: &str, email: &str) -> String {
        format!("{}.prev", Self::backup_username(num, email))
    }

    /// Read a backup from the Keychain only. Within the cooldown after a
    /// failure this errors without spawning `security`: probing a locked
    /// login keychain on every pass shows the user a stream of unlock
    /// dialogs.
    fn kc_read_backup(&self, username: &str) -> KcResult<String> {
        if let Some(deadline) = self.st().disabled_until {
            if Instant::now() < deadline {
                return Err(crate::keychain::KeychainError::Unavailable(
                    "backup read skipped: the Keychain is backed off after a recent failure".into(),
                ));
            }
        }
        self.kc_call(|kc| kc.get(SECURITY_SERVICE, username)).map(Option::unwrap_or_default)
    }

    fn atomic_b64_write(&self, target: &Path, credentials: &str) -> std::io::Result<()> {
        fs::create_dir_all(&self.paths.credentials_dir)?;
        fsutil::atomic_write_text(target, &B64.encode(credentials.as_bytes()))
    }

    /// Decode a base64 credential file. `Ok(None)`: absent. `Ok(Some(""))`:
    /// present but empty or corrupt (content-level, not a read failure).
    fn read_b64_file(path: &Path) -> std::io::Result<Option<String>> {
        let Some(bytes) = fsutil::read_optional(path)? else {
            return Ok(None);
        };
        let trimmed = bytes.trim_ascii();
        match B64.decode(trimmed).ok().and_then(|raw| String::from_utf8(raw).ok()) {
            Some(decoded) => Ok(Some(decoded)),
            None => {
                log::warn(format!("Failed to decode credentials file {}", path.display()));
                Ok(Some(String::new()))
            }
        }
    }

    /// Backup read with an unreadable-vs-absent verdict: `(value, unreadable)`.
    ///
    /// `unreadable` is true when the read that produced "" actually failed
    /// (the `.enc` exists but could not be read, or the Keychain read
    /// errored), so callers can say "keychain unavailable" instead of nudging
    /// the user into an unnecessary re-login.
    pub fn read_backup_ex(&self, num: &str, email: &str) -> (String, bool) {
        let mut failed = false;
        match Self::read_b64_file(&self.paths.enc_backup(num, email)) {
            Ok(Some(decoded)) if !decoded.is_empty() => return (decoded, false),
            Ok(_) => {}
            Err(e) => {
                failed = true;
                log::warn(format!("Failed to read credentials file: {e}"));
            }
        }
        if self.platform.is_macos() {
            match self.kc_read_backup(&Self::backup_username(num, email)) {
                Ok(v) if !v.is_empty() => return (v, false),
                Ok(_) => {}
                Err(e) => {
                    failed = true;
                    log::warn(format!("Failed to read credentials from Keychain: {e}"));
                }
            }
        }
        (String::new(), failed)
    }

    /// Read an account's stored credential; "" when missing or unreadable.
    pub fn read_backup(&self, num: &str, email: &str) -> String {
        self.read_backup_ex(num, email).0
    }

    fn roster_generation(&self) -> Option<(std::time::SystemTime, u64)> {
        let meta = fs::metadata(&self.paths.sequence_file).ok()?;
        Some((meta.modified().ok()?, meta.len()))
    }

    fn drop_backup_cache(&self) {
        if let Ok(mut cache) = self.backup_cache.lock() {
            cache.entries.clear();
        }
    }

    /// [`read_backup_ex`](Self::read_backup_ex), served from a per-slot
    /// cache for [`BACKUP_READ_CACHE_TTL`], and past that, up to
    /// [`BACKUP_READ_CACHE_MAX_AGE`], while no keychain file has changed
    /// ([`keychain_stamp`](Self::keychain_stamp)) and no Keychain operation
    /// has failed since the read (a lock leaves the files as they were).
    /// For display and eligibility only: anything whose bytes are sent,
    /// written, activated or compared to decide a write reads fresh. Only
    /// successful reads are cached (an absent item caches as ""), and every
    /// roster change (by any process) or own backup write drops the cache.
    /// A rotation another process performs without touching the registry
    /// is seen past the TTL if it changed a keychain file, and at the
    /// maximum age if not; staleness until then only lags the display.
    pub fn read_backup_cached(&self, num: &str, email: &str) -> (String, bool) {
        let key = (num.to_string(), email.to_string());
        let generation = self.roster_generation();
        // Before the read, so a write or failure during it is not missed.
        let mark: BackupReadMark = (self.keychain_stamp(), self.st().failures);
        let now = Instant::now();
        if let Ok(mut cache) = self.backup_cache.lock() {
            if cache.generation != generation {
                cache.entries.clear();
                cache.generation = generation;
            }
            if let Some((value, at, read_mark)) = cache.entries.get(&key) {
                if backup_cache_hit_valid(now.saturating_duration_since(*at), &mark, read_mark) {
                    return (value.clone(), false);
                }
            }
        }
        let (value, unreadable) = self.read_backup_ex(num, email);
        if !unreadable {
            if let Ok(mut cache) = self.backup_cache.lock() {
                if cache.generation == generation {
                    cache.entries.insert(key, (value.clone(), now, mark));
                }
            }
        }
        (value, unreadable)
    }

    /// Retain the slot's current backup as `.prev` before it is replaced. One
    /// generation, best-effort: a refresh token exists in exactly one place,
    /// so a misclassified overwrite gets a chance of recovery without a new
    /// login. Routed like the backup itself, so a Mac whose credentials live
    /// in the Keychain does not grow a plaintext copy.
    fn retain_previous_backup(&self, num: &str, email: &str, new_credentials: &str) {
        let (current, unreadable) = self.read_backup_ex(num, email);
        if unreadable {
            log::info(format!(
                "Could not retain previous credential generation for account {num}: the current \
                 backup exists but could not be read (not absent) — no .prev recovery copy will \
                 exist for this write"
            ));
            return;
        }
        if current.is_empty() || current == new_credentials {
            return;
        }
        // Routed on the outgoing value's own size, which can differ from the
        // incoming one's.
        let user = Self::prev_backup_username(num, email);
        let prev_file = self.paths.enc_prev_backup(num, email);
        let to_keychain = self.backup_fits_keychain(&user, &current);
        let result = if to_keychain {
            self.kc_call(|kc| kc.set(SECURITY_SERVICE, &user, &current)).map_err(|e| e.to_string())
        } else {
            self.atomic_b64_write(&prev_file, &current).map_err(|e| e.to_string())
        };
        if let Err(e) = result {
            log::warn(format!("Failed to retain previous credential generation for account {num}: {e}"));
            return;
        }
        // Exactly one previous generation: drop the other backend's copy, or
        // a later read would find the older one first.
        let dropped = if to_keychain {
            match fs::remove_file(&prev_file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                _ => Ok(()),
            }
        } else if self.use_keychain() {
            self.kc_call(|kc| kc.delete(SECURITY_SERVICE, &user)).map_err(|e| e.to_string())
        } else {
            Ok(())
        };
        if let Err(e) = dropped {
            log::warn(format!("Failed to drop the older .prev copy for account {num}: {e}"));
        }
    }

    /// Whether a backup goes to the Keychain. A value too long for
    /// `security -i`'s stdin line would have to be passed in argv, where
    /// other users of the machine can read it; cswap's own copies go to the
    /// owner-only `.enc` file instead. Reads already try the file first.
    fn backup_fits_keychain(&self, username: &str, value: &str) -> bool {
        self.use_keychain() && crate::keychain::fits_stdin(SECURITY_SERVICE, username, value)
    }

    /// The retained previous generation; "" when absent or corrupt.
    #[cfg(test)]
    pub fn read_previous_backup(&self, num: &str, email: &str) -> String {
        if let Ok(Some(decoded)) = Self::read_b64_file(&self.paths.enc_prev_backup(num, email)) {
            if !decoded.is_empty() {
                return decoded;
            }
        }
        if self.platform.is_macos() {
            let user = Self::prev_backup_username(num, email);
            match self.kc_call(|kc| kc.get(SECURITY_SERVICE, &user)) {
                Ok(v) => return v.unwrap_or_default(),
                Err(e) => log::warn(format!("Failed to read .prev from Keychain: {e}")),
            }
        }
        String::new()
    }

    pub fn delete_previous_backup(&self, num: &str, email: &str) {
        let prev = self.paths.enc_prev_backup(num, email);
        if let Err(e) = fs::remove_file(&prev) {
            if e.kind() != std::io::ErrorKind::NotFound {
                log::warn(format!("Failed to delete .prev file: {e}"));
            }
        }
        if self.platform.is_macos() {
            let user = Self::prev_backup_username(num, email);
            if let Err(e) = self.kc.delete(SECURITY_SERVICE, &user) {
                log::debug(format!("Failed to delete .prev from Keychain: {e}"));
            }
        }
    }

    /// Write an account's credential backup.
    ///
    /// macOS writes the Keychain when it is usable and the value fits (see
    /// [`backup_fits_keychain`](Self::backup_fits_keychain)), then removes
    /// any `.enc` so it cannot shadow the fresh item. Otherwise it writes the
    /// `.enc` atomically and best-effort deletes the stale Keychain copy, so
    /// a value that grows leaves the Keychain and one that shrinks returns.
    /// Linux and Windows write the `.enc` only.
    pub fn write_backup(&self, num: &str, email: &str, credentials: &str) -> Result<()> {
        let result = self.write_backup_inner(num, email, credentials);
        // After the write, never before: a failed write may still have
        // changed the item.
        self.drop_backup_cache();
        result
    }

    fn write_backup_inner(&self, num: &str, email: &str, credentials: &str) -> Result<()> {
        self.retain_previous_backup(num, email, credentials);
        let enc = self.paths.enc_backup(num, email);
        if self.backup_fits_keychain(&Self::backup_username(num, email), credentials) {
            let user = Self::backup_username(num, email);
            match self.kc_call(|kc| kc.set(SECURITY_SERVICE, &user, credentials)) {
                Ok(()) => {
                    // `.enc`-wins reads make this correctness-critical.
                    match fs::remove_file(&enc) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => {
                            log::warn(format!(
                                "Could not delete .enc after Keychain backup write ({e}); rewriting \
                                 it with the fresh credentials to keep both consistent"
                            ));
                            self.atomic_b64_write(&enc, credentials).map_err(|e| {
                                Error::CredentialWrite(format!("Failed to reconcile credentials file: {e}"))
                            })?;
                        }
                    }
                    return Ok(());
                }
                Err(e) => log::warn(format!("Keychain backup write failed, falling back to file: {e}")),
            }
        }
        self.atomic_b64_write(&enc, credentials)
            .map_err(|e| Error::CredentialWrite(format!("Failed to write credentials file: {e}")))?;
        if self.platform.is_macos() {
            let user = Self::backup_username(num, email);
            if let Err(e) = self.kc.delete(SECURITY_SERVICE, &user) {
                log::warn(format!("Failed to delete credentials from Keychain: {e}"));
            }
        }
        Ok(())
    }

    /// Delete an account's credential backup from both backends, including
    /// the retained `.prev` generation and the legacy `account-None-{email}`
    /// alias. The Keychain delete is best-effort: a lingering item is
    /// unreferenced cruft that a re-add overwrites and `purge` sweeps.
    pub fn delete_backup(&self, num: &str, email: &str) {
        let mut nums = vec![num.to_string()];
        if num != "None" {
            nums.push("None".to_string());
        }
        for n in nums {
            let enc = self.paths.enc_backup(&n, email);
            if let Err(e) = fs::remove_file(&enc) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    log::warn(format!("Failed to delete credentials file: {e}"));
                }
            }
            if self.platform.is_macos() {
                let user = Self::backup_username(&n, email);
                if let Err(e) = self.kc.delete(SECURITY_SERVICE, &user) {
                    log::warn(format!("Failed to delete credentials from Keychain: {e}"));
                }
            }
            self.delete_previous_backup(&n, email);
        }
        self.drop_backup_cache();
    }

    /// Clear a slot key, failing closed: error unless emptiness is assured.
    /// For transactional renumbering (swap/move), where a destination that
    /// must be empty but may still serve material is exactly the
    /// wrong-credential state the transaction exists to prevent.
    pub fn delete_backup_strict(&self, num: &str, email: &str) -> Result<()> {
        self.drop_backup_cache();
        let enc = self.paths.enc_backup(num, email);
        match fs::remove_file(&enc) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(Error::CredentialWrite(format!("Could not clear stored credentials for slot {num}: {e}")))
            }
        }
        if self.platform.is_macos() {
            let user = Self::backup_username(num, email);
            self.kc.delete(SECURITY_SERVICE, &user).map_err(|e| {
                Error::CredentialWrite(format!("Could not clear the Keychain item for slot {num}: {e}"))
            })?;
        }
        self.delete_previous_backup(num, email);
        self.drop_backup_cache();
        Ok(())
    }

    // -- safety copies (unclaimed credentials) ----------------------------------
    //
    // Write-only preservation for live credential bytes that a switch could
    // not attribute to the outgoing slot. Invariant: never overwrite the live
    // store without preserving what was in it, since those bytes may be the
    // only copy of some account's refresh token. Deliberately 0600 files on
    // every platform: a failed safety copy aborts the switch by design, and
    // that abort path must not inherit the Keychain's failure modes.

    fn stash_manifest_path(&self) -> PathBuf {
        self.paths.credentials_dir.join(".unclaimed-manifest.json")
    }

    fn stash_entry_path(&self, entry_id: &str) -> PathBuf {
        self.paths.credentials_dir.join(format!(".unclaimed-{entry_id}.enc"))
    }

    /// Apply `mutate` to the manifest's entries under the manifest lock.
    fn mutate_stash_manifest(&self, mutate: impl FnOnce(&mut Object)) -> Result<()> {
        fs::create_dir_all(&self.paths.credentials_dir)?;
        let path = self.stash_manifest_path();
        let _lock = FileLock::acquire(&self.paths.credentials_dir.join(".unclaimed-manifest.lock"))?;
        let mut entries = match fsutil::read_optional(&path) {
            Ok(None) => Object::new(),
            // Unreadable but possibly valid: rewriting it from an empty read
            // would orphan every entry it maps.
            Err(e) => {
                return Err(Error::CredentialRead(format!(
                    "the unclaimed manifest is unreadable ({e}); refusing to rewrite it from an \
                     empty read"
                )))
            }
            Ok(Some(bytes)) => {
                let parsed = serde_json::from_slice::<Value>(&bytes)
                    .ok()
                    .and_then(|v| v.get("entries").and_then(Value::as_object).cloned());
                match parsed {
                    Some(entries) => entries,
                    None => {
                        // Corrupt: set it aside rather than clobber the
                        // evidence. The entry bytes are separate files.
                        let aside = path.with_file_name(format!(
                            ".unclaimed-manifest.json.corrupt-{}",
                            timefmt::now_epoch() as i64
                        ));
                        match fs::rename(&path, &aside) {
                            Ok(()) => {
                                log::warn(format!("Unreadable unclaimed manifest preserved as {}", aside.display()))
                            }
                            Err(e) => log::warn(format!("Could not preserve corrupt unclaimed manifest: {e}")),
                        }
                        Object::new()
                    }
                }
            }
        };
        mutate(&mut entries);
        let mut doc = Object::new();
        doc.insert("schemaVersion".into(), json!(1));
        doc.insert("entries".into(), Value::Object(entries));
        jsonio::write_object(&path, &doc)
    }

    /// Stash a credential of unknown provenance; returns the entry id.
    /// Errors on any failure: callers use a successful stash as the license
    /// to overwrite the live store. The entry file is written before the
    /// manifest: an entry without metadata is recoverable, a manifest row
    /// without bytes is not.
    pub fn write_unclaimed(&self, credentials: &str, context: Object) -> Result<String> {
        let digest = Sha256::digest(credentials.as_bytes());
        let digest_hex: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
        let mut nonce = [0u8; 3];
        getrandom::fill(&mut nonce).map_err(|e| Error::CredentialWrite(format!("no randomness: {e}")))?;
        let nonce_hex: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
        let entry_id = format!("{}-{digest_hex}-{nonce_hex}", timefmt::compact_utc_now());
        self.atomic_b64_write(&self.stash_entry_path(&entry_id), credentials)
            .map_err(|e| Error::CredentialWrite(format!("safety-copy write failed: {e}")))?;
        let mut row = Object::new();
        row.insert("createdAt".into(), Value::String(timefmt::timestamp()));
        for (k, v) in context {
            row.insert(k, v);
        }
        let id = entry_id.clone();
        self.mutate_stash_manifest(move |entries| {
            entries.insert(id, Value::Object(row));
        })?;
        Ok(entry_id)
    }

    /// Manifest entries by id, including orphaned entry files (no metadata).
    pub fn list_unclaimed(&self) -> Object {
        let mut entries = match jsonio::read_object(&self.stash_manifest_path()) {
            JsonRead::Ok(doc) => doc.get("entries").and_then(Value::as_object).cloned().unwrap_or_default(),
            _ => Object::new(),
        };
        if let Ok(dir) = fs::read_dir(&self.paths.credentials_dir) {
            for entry in dir.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Some(id) = name.strip_prefix(".unclaimed-").and_then(|s| s.strip_suffix(".enc")) {
                    entries.entry(id.to_string()).or_insert_with(|| json!({"createdAt": null}));
                }
            }
        }
        entries
    }

    #[cfg(test)]
    pub fn read_unclaimed(&self, entry_id: &str) -> String {
        Self::read_b64_file(&self.stash_entry_path(entry_id)).ok().flatten().unwrap_or_default()
    }

    /// The manifest rows, for a caller about to act on "nothing is stashed
    /// for this slot". Fails when that cannot be established: the manifest
    /// exists but cannot be read, or it is corrupt while entry files exist.
    /// Every row is the only record of a generation some refresh already
    /// consumed, so reading "none" from a failed read would send a spent
    /// refresh token, or move a slot away from its newer login.
    pub fn list_unclaimed_strict(&self) -> Result<Object> {
        let unknown = |what: &str| {
            Error::CredentialRead(format!(
                "the unclaimed manifest is {what} and stashed entry files may exist (`cswap unclaimed` lists them)"
            ))
        };
        match fsutil::read_optional(&self.stash_manifest_path()) {
            Ok(None) => Ok(Object::new()),
            Err(_) => Err(unknown("unreadable")),
            Ok(Some(bytes)) => {
                let entries = serde_json::from_slice::<Value>(&bytes)
                    .ok()
                    .and_then(|v| v.get("entries").and_then(Value::as_object).cloned());
                match entries {
                    Some(entries) => Ok(entries),
                    // Corrupt with no entry files: there provably is nothing
                    // stashed, and the next write sets the bad file aside.
                    None if !self.stash_entry_files_exist() => Ok(Object::new()),
                    None => Err(unknown("corrupt")),
                }
            }
        }
    }

    fn stash_entry_files_exist(&self) -> bool {
        // An unlistable directory is not "no files".
        fs::read_dir(&self.paths.credentials_dir).map_or(true, |dir| {
            dir.flatten().any(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.starts_with(".unclaimed-") && name.ends_with(".enc")
            })
        })
    }

    /// A stashed credential's bytes: `Ok("")` when absent or corrupt (nothing
    /// can ever adopt it), an error when the file exists but cannot be read
    /// right now.
    pub fn read_unclaimed_strict(&self, entry_id: &str) -> Result<String> {
        Self::read_b64_file(&self.stash_entry_path(entry_id))
            .map(Option::unwrap_or_default)
            .map_err(|e| Error::CredentialRead(format!("stashed credential {entry_id} could not be read: {e}")))
    }

    /// Delete a stash entry (bytes + manifest row).
    pub fn remove_unclaimed(&self, entry_id: &str) -> Result<()> {
        match fs::remove_file(self.stash_entry_path(entry_id)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => log::warn(format!("Failed to remove unclaimed credential {entry_id}: {e}")),
        }
        let id = entry_id.to_string();
        self.mutate_stash_manifest(move |entries| {
            entries.remove(&id);
        })
    }

    // -- purge support ---------------------------------------------------------

    /// Best-effort removal of every cswap-owned Keychain item for an account.
    pub fn purge_keychain_items(&self, num: &str, email: &str) {
        if !self.platform.is_macos() {
            return;
        }
        for n in [num, "None"] {
            let _ = self.kc.delete(SECURITY_SERVICE, &Self::backup_username(n, email));
            let _ = self.kc.delete(SECURITY_SERVICE, &Self::prev_backup_username(n, email));
        }
    }

    /// Best-effort delete of a session profile's hashed Keychain item.
    /// Returns false when the delete failed and the item may remain.
    pub fn delete_profile_keychain_entry(&self, config_dir: &str) -> bool {
        if !self.platform.is_macos() {
            return true;
        }
        self.kc.delete(&keychain_service_name(config_dir), &keychain_account_name()).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keychain::DirKeychain;

    fn store(platform: Platform, root: &Path, kc_dir: &Path) -> CredentialStore {
        let paths = DataPaths::new(root.to_path_buf());
        CredentialStore::new(platform, paths, Box::new(DirKeychain::new(kc_dir)))
    }

    #[test]
    #[cfg(unix)]
    fn services_follow_a_symlinked_profile_to_its_target() {
        let root = tempfile::tempdir().unwrap();
        let space = root.path().join("space");
        std::fs::create_dir_all(&space).unwrap();
        let sessions = root.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let name = |p: &str| keychain_service_name(p);

        let absolute = sessions.join("abs");
        std::os::unix::fs::symlink(&space, &absolute).unwrap();
        assert_eq!(
            keychain_services(&absolute.display().to_string(), None),
            vec![name(&absolute.display().to_string()), name(&space.display().to_string())]
        );

        let relative = sessions.join("rel");
        std::os::unix::fs::symlink("../space", &relative).unwrap();
        let raw = format!("{}/../space", sessions.display());
        assert_eq!(
            keychain_services(&relative.display().to_string(), None),
            vec![name(&relative.display().to_string()), name(&space.display().to_string()), name(&raw)]
        );

        // An override stands alone, and a plain directory names only itself.
        assert_eq!(keychain_services(&absolute.display().to_string(), Some("SVC")), vec!["SVC"]);
        assert_eq!(keychain_services(&space.display().to_string(), None), vec![name(&space.display().to_string())]);
    }

    #[test]
    fn service_name_matches_claude_codes_hash() {
        // sha256("/tmp/some dir")[:8], computed with Python's hashlib.
        assert_eq!(keychain_service_name("/tmp/some dir"), "Claude Code-credentials-06577699");
    }

    #[test]
    fn file_backend_round_trip_and_prev_retention() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(Platform::Linux, &dir.path().join("data"), &dir.path().join("kc"));
        assert_eq!(s.read_backup_ex("1", "a@b.co"), (String::new(), false));
        s.write_backup("1", "a@b.co", "gen1").unwrap();
        assert_eq!(s.read_backup("1", "a@b.co"), "gen1");
        // The file is base64, as the Python tool writes it.
        let raw = fs::read_to_string(s.paths.enc_backup("1", "a@b.co")).unwrap();
        assert_eq!(raw, "Z2VuMQ==");
        s.write_backup("1", "a@b.co", "gen2").unwrap();
        assert_eq!(s.read_backup("1", "a@b.co"), "gen2");
        assert_eq!(s.read_previous_backup("1", "a@b.co"), "gen1");
        s.delete_backup("1", "a@b.co");
        assert_eq!(s.read_backup("1", "a@b.co"), "");
        assert_eq!(s.read_previous_backup("1", "a@b.co"), "");
    }

    #[test]
    fn macos_keychain_backend_and_enc_wins() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(Platform::MacOs, &dir.path().join("data"), &dir.path().join("kc"));
        s.write_backup("2", "a@b.co", "kc-gen").unwrap();
        assert!(!s.paths.enc_backup("2", "a@b.co").exists());
        assert_eq!(s.read_backup("2", "a@b.co"), "kc-gen");
        // A fallback .enc outranks the Keychain copy.
        s.atomic_b64_write(&s.paths.enc_backup("2", "a@b.co"), "file-gen").unwrap();
        assert_eq!(s.read_backup("2", "a@b.co"), "file-gen");
        // A Keychain write reconciles the .enc away.
        s.write_backup("2", "a@b.co", "kc-gen2").unwrap();
        assert!(!s.paths.enc_backup("2", "a@b.co").exists());
        assert_eq!(s.read_backup("2", "a@b.co"), "kc-gen2");
    }

    /// Whether the fake Keychain holds an item for this backup user name.
    fn in_keychain(s: &CredentialStore, user: &str) -> bool {
        s.kc.get(SECURITY_SERVICE, user).ok().flatten().is_some_and(|v| !v.is_empty())
    }

    #[test]
    fn a_backup_too_long_for_securitys_stdin_stays_out_of_the_keychain() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(Platform::MacOs, &dir.path().join("data"), &dir.path().join("kc"));
        let (user, prev_user) = ("account-1-a@example.com", "account-1-a@example.com.prev");
        // 40 + A + S + 2B <= 4032, with A = 23 and S = 11: at most 1979 bytes.
        let longest = "x".repeat(1979);
        let too_long = "y".repeat(1980);
        assert!(crate::keychain::fits_stdin(SECURITY_SERVICE, user, &longest));
        assert!(!crate::keychain::fits_stdin(SECURITY_SERVICE, user, &too_long));
        // A two-byte character and a longer account name both cost room.
        assert!(!crate::keychain::fits_stdin(SECURITY_SERVICE, user, &format!("{}é", "x".repeat(1978))));
        assert!(!crate::keychain::fits_stdin(SECURITY_SERVICE, prev_user, &longest));

        // Short, then long: the file takes it, no Keychain copy is left
        // behind, and the short generation is retained in the Keychain.
        s.write_backup("1", "a@example.com", "short-1").unwrap();
        assert!(in_keychain(&s, user));
        s.write_backup("1", "a@example.com", &too_long).unwrap();
        assert!(s.paths.enc_backup("1", "a@example.com").exists());
        assert!(!in_keychain(&s, user));
        assert_eq!(s.read_backup("1", "a@example.com"), too_long);
        assert_eq!(s.read_previous_backup("1", "a@example.com"), "short-1");
        assert!(in_keychain(&s, prev_user) && !s.paths.enc_prev_backup("1", "a@example.com").exists());

        // Long, then short: back to the Keychain, the file is gone, and the
        // long generation is retained in a file with no Keychain `.prev`.
        s.write_backup("1", "a@example.com", "short-2").unwrap();
        assert!(in_keychain(&s, user));
        assert!(!s.paths.enc_backup("1", "a@example.com").exists());
        assert_eq!(s.read_backup("1", "a@example.com"), "short-2");
        assert_eq!(s.read_previous_backup("1", "a@example.com"), too_long);
        assert!(s.paths.enc_prev_backup("1", "a@example.com").exists() && !in_keychain(&s, prev_user));

        // Short again: exactly one previous generation, the one just replaced.
        s.write_backup("1", "a@example.com", "short-3").unwrap();
        assert_eq!(s.read_previous_backup("1", "a@example.com"), "short-2");
        assert!(in_keychain(&s, prev_user) && !s.paths.enc_prev_backup("1", "a@example.com").exists());
    }

    #[test]
    fn a_locked_keychain_does_not_fail_a_long_backup_write() {
        let dir = tempfile::tempdir().unwrap();
        let kc = dir.path().join("kc");
        let s = store(Platform::MacOs, &dir.path().join("data"), &kc);
        fs::create_dir_all(&kc).unwrap();
        fs::write(kc.join("LOCKED"), "").unwrap();
        let long = "z".repeat(3000);
        s.write_backup("1", "a@example.com", &long).unwrap();
        assert_eq!(s.read_backup("1", "a@example.com"), long);
    }

    #[test]
    fn the_strict_stash_listing_tells_nothing_stashed_from_cannot_tell() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(Platform::Linux, &dir.path().join("data"), &dir.path().join("kc"));
        assert!(s.list_unclaimed_strict().unwrap().is_empty());
        let id = s.write_unclaimed("secret-bytes", Object::new()).unwrap();
        assert!(s.list_unclaimed_strict().unwrap().contains_key(&id));
        assert_eq!(s.read_unclaimed_strict(&id).unwrap(), "secret-bytes");
        assert_eq!(s.read_unclaimed_strict("no-such-entry").unwrap(), "");
        // Corrupt while entry files exist: the rows cannot be established.
        fs::write(s.stash_manifest_path(), "{ not json").unwrap();
        assert!(s.list_unclaimed_strict().is_err());
        // Corrupt with no entry files: provably nothing is stashed.
        fs::remove_file(s.stash_entry_path(&id)).unwrap();
        assert!(s.list_unclaimed_strict().unwrap().is_empty());
    }

    #[test]
    fn locked_keychain_falls_back_to_file_and_reports_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let kc_dir = dir.path().join("kc");
        let s = store(Platform::MacOs, &dir.path().join("data"), &kc_dir);
        s.write_backup("3", "a@b.co", "kc-gen").unwrap();
        fs::write(kc_dir.join("LOCKED"), "").unwrap();
        // Unreadable, not absent.
        assert_eq!(s.read_backup_ex("3", "a@b.co"), (String::new(), true));
        // A write while locked lands in the .enc file instead.
        s.write_backup("3", "a@b.co", "file-gen").unwrap();
        assert_eq!(s.read_backup("3", "a@b.co"), "file-gen");
    }

    #[test]
    fn cached_reads_are_dropped_by_own_writes_and_roster_changes() {
        let dir = tempfile::tempdir().unwrap();
        let kc_dir = dir.path().join("kc");
        let s = store(Platform::MacOs, &dir.path().join("data"), &kc_dir);
        fs::create_dir_all(&s.paths.root).unwrap();
        s.write_backup("1", "a@b.co", "gen1").unwrap();
        assert_eq!(s.read_backup_cached("1", "a@b.co"), ("gen1".to_string(), false));
        // Served from memory: the Keychain is not asked again.
        fs::write(kc_dir.join("LOCKED"), "").unwrap();
        assert_eq!(s.read_backup_cached("1", "a@b.co"), ("gen1".to_string(), false));
        fs::remove_file(kc_dir.join("LOCKED")).unwrap();
        // An own write drops the cache.
        s.write_backup("1", "a@b.co", "gen2").unwrap();
        assert_eq!(s.read_backup_cached("1", "a@b.co").0, "gen2");
        // So does any change to the roster file, whoever made it.
        DirKeychain::new(&kc_dir).set(SECURITY_SERVICE, "account-1-a@b.co", "gen3").unwrap();
        assert_eq!(s.read_backup_cached("1", "a@b.co").0, "gen2");
        fs::write(&s.paths.sequence_file, "{}").unwrap();
        assert_eq!(s.read_backup_cached("1", "a@b.co").0, "gen3");
        // A failed read is never cached.
        fs::write(kc_dir.join("LOCKED"), "").unwrap();
        fs::write(&s.paths.sequence_file, "{ }").unwrap();
        assert_eq!(s.read_backup_cached("1", "a@b.co"), (String::new(), true));
    }

    #[test]
    fn cache_hit_validity_bounds() {
        let stamp: crate::keychain::KeychainStamp =
            (PathBuf::from("/k"), vec![("login.keychain-db".into(), 1, 2, 3, 4)]);
        let same: BackupReadMark = (Some(stamp.clone()), 0);
        assert!(backup_cache_hit_valid(Duration::from_secs(59), &(None, 9), &same), "TTL serves regardless");
        assert!(backup_cache_hit_valid(Duration::from_secs(599), &same, &same));
        assert!(!backup_cache_hit_valid(Duration::from_secs(600), &same, &same), "the ceiling is hard");
        assert!(!backup_cache_hit_valid(Duration::from_secs(61), &(None, 0), &same), "no stamp, no extension");
        assert!(!backup_cache_hit_valid(Duration::from_secs(61), &(Some(stamp), 1), &same), "a failure since ends it");
    }

    #[test]
    fn a_cached_read_lives_past_its_ttl_while_the_keychain_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let kc_dir = dir.path().join("kc");
        let stamp_root = dir.path().join("keychains");
        fs::create_dir_all(&stamp_root).unwrap();
        fs::write(stamp_root.join("login.keychain-db"), "x").unwrap();
        let mut s = store(Platform::MacOs, &dir.path().join("data"), &kc_dir);
        s.set_stamp_root_for_test(stamp_root.clone());
        fs::create_dir_all(&s.paths.root).unwrap();
        fs::write(&s.paths.sequence_file, "{}").unwrap();
        let backdate = |s: &CredentialStore, secs: u64| {
            let mut cache = s.backup_cache.lock().unwrap();
            for entry in cache.entries.values_mut() {
                entry.1 = Instant::now() - Duration::from_secs(secs);
            }
        };
        s.write_backup("1", "a@b.co", "gen1").unwrap();
        assert_eq!(s.read_backup_cached("1", "a@b.co").0, "gen1");
        // Another process rotates the item without a keychain file moving
        // (the fake's files are not the stamped ones): past the TTL the
        // saved read still serves.
        DirKeychain::new(&kc_dir).set(SECURITY_SERVICE, "account-1-a@b.co", "gen2").unwrap();
        backdate(&s, 120);
        assert_eq!(s.read_backup_cached("1", "a@b.co").0, "gen1");
        // At the ceiling it reads again.
        backdate(&s, 600);
        assert_eq!(s.read_backup_cached("1", "a@b.co").0, "gen2");

        // A changed keychain file does not cut the TTL short...
        DirKeychain::new(&kc_dir).set(SECURITY_SERVICE, "account-1-a@b.co", "gen3").unwrap();
        fs::write(stamp_root.join("login.keychain-db"), "changed").unwrap();
        assert_eq!(s.read_backup_cached("1", "a@b.co").0, "gen2");
        // ...but past the TTL the moved stamp ends the entry.
        backdate(&s, 120);
        assert_eq!(s.read_backup_cached("1", "a@b.co").0, "gen3");

        // A failure since the read ends it too, even after a later success:
        // a lock leaves the keychain files as they were.
        DirKeychain::new(&kc_dir).set(SECURITY_SERVICE, "account-1-a@b.co", "gen4").unwrap();
        backdate(&s, 120);
        fs::write(kc_dir.join("LOCKED"), "").unwrap();
        assert_eq!(s.read_backup_ex("1", "a@b.co"), (String::new(), true));
        fs::remove_file(kc_dir.join("LOCKED")).unwrap();
        s.st().disabled_until = None;
        assert_eq!(s.read_backup_ex("1", "a@b.co").0, "gen4", "the later success itself reads fresh");
        assert_eq!(s.read_backup_cached("1", "a@b.co").0, "gen4", "and the stale entry is not revived");
    }

    #[test]
    fn corrupt_enc_is_not_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(Platform::Linux, &dir.path().join("data"), &dir.path().join("kc"));
        fs::create_dir_all(&s.paths.credentials_dir).unwrap();
        fs::write(s.paths.enc_backup("1", "a@b.co"), "!!!!").unwrap();
        assert_eq!(s.read_backup_ex("1", "a@b.co"), (String::new(), false));
    }

    #[test]
    fn unclaimed_stash_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(Platform::Linux, &dir.path().join("data"), &dir.path().join("kc"));
        let mut ctx = Object::new();
        ctx.insert("reason".into(), json!("alien"));
        let id = s.write_unclaimed("secret-bytes", ctx).unwrap();
        let listed = s.list_unclaimed();
        assert_eq!(listed[&id]["reason"], "alien");
        assert_eq!(s.read_unclaimed(&id), "secret-bytes");
        s.remove_unclaimed(&id).unwrap();
        assert!(s.list_unclaimed().is_empty());
    }
}
