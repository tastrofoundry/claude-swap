//! The application context: paths, stores, settings, and the helpers every
//! command shares.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;

use serde_json::Value;

use crate::creds;
use crate::error::{Error, Result};
use crate::fsutil;
use crate::jsonio::{self, Object};
use crate::keychain;
use crate::log;
use crate::paths::{self, DataPaths};
use crate::platform::Platform;
use crate::roster::Roster;
use crate::session;
use crate::settings::Settings;
use crate::store::{ActiveCredentials, CredentialStore, CLAUDE_CODE_KEYCHAIN_SERVICE};
use crate::usage_store::{Identities, UsageStore};

/// The account Claude Code is signed in as, per `oauthAccount`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveIdentity {
    pub email: String,
    pub org_uuid: String,
    pub account_uuid: String,
}

/// Key for a remembered ownership verdict: the slot's full identity plus the
/// credential lineage, so a slot re-created for a different account never
/// inherits its predecessor's verdicts.
pub type LineageKey = (String, String, String, String, String, String);

/// The floor between two store reads of a store-only display poll while no
/// tracked stamp has moved. Every read of a macOS store costs `security`
/// execs that endpoint software scans; the floor also bounds how long a
/// change the stamps do not track (the live identity in `~/.claude.json`, a
/// settings file edited in place) goes unnoticed. The pin identity file is
/// stamped separately: it sits one directory down, so writing it moves none
/// of the stamped directories.
pub const STORE_REREAD_S: f64 = 30.0;
const PIN_DIRNAME: &str = "pin-proxy";
const PIN_IDENTITY_FILENAME: &str = "pin-identity.json";

/// What the last store read started under: the keychain stamp plus the
/// plaintext credentials file, the state directories and the pin identity.
#[derive(Debug, Clone, PartialEq)]
pub struct StoreStamp {
    keychain: keychain::KeychainStamp,
    files: [Option<(u64, i64, i64, u64)>; 5],
}

/// The last whole-fleet collect a display pass may reuse, with the stamp it
/// started under. `invalidations` counts forced rereads so one landing
/// during a collect is not lost.
#[derive(Default)]
pub struct SnapshotCache {
    last: Option<crate::collect::Collected>,
    stamp: Option<StoreStamp>,
    read_at: f64,
    invalidations: u64,
}

impl SnapshotCache {
    fn should_reuse(&self, stamp: &Option<StoreStamp>, now: f64, store_only: bool) -> bool {
        store_only
            && stamp.is_some()
            && *stamp == self.stamp
            && self.last.is_some()
            && (0.0..STORE_REREAD_S).contains(&(now - self.read_at))
    }
}

pub struct App {
    pub platform: Platform,
    pub paths: DataPaths,
    pub store: CredentialStore,
    pub usage: UsageStore,
    pub settings: Settings,
    /// Definitive ownership verdicts for credential lineages, learned from
    /// the identity endpoint. In memory only. Probe failures are never
    /// cached: a `false` on partial evidence would block a legitimate resync
    /// for the life of the process.
    pub verdicts: Mutex<HashMap<LineageKey, bool>>,
    /// When each quarantined slot's session profile was last looked at for a
    /// renewed login, and what the look found, keyed by `(slot, email)`. In
    /// memory only: a dashboard repeats its pass every few seconds, and the
    /// look reads a Keychain item and a backup.
    pub session_login_looks: Mutex<HashMap<(String, String), (Instant, bool)>>,
    /// Fingerprints already logged by
    /// [`log_ignored_degraded_login`](App::log_ignored_degraded_login).
    pub ignored_logins: Mutex<HashSet<Option<String>>>,
    /// The last display collect and the store stamp it started under, for
    /// store-only polls that may reuse it (see [`STORE_REREAD_S`]).
    pub snapshot_cache: Mutex<SnapshotCache>,
}

impl App {
    pub fn new(debug: bool) -> Result<App> {
        let platform = Platform::detect();
        let root = paths::backup_root(platform);
        // Move a legacy ~/.claude-swap-backup to the XDG path on Linux before
        // anything writes to the new location.
        if paths::migrate_legacy_backup_dir(&root)? {
            eprintln!("cswap: migrated data from {} to {}", paths::legacy_backup_root().display(), root.display());
        }
        let data = DataPaths::new(root.clone());
        if root.exists() {
            log::init(&data.log_file, debug);
        } else if debug {
            log::init(&std::env::temp_dir().join("cswap-debug.log"), true);
        }
        // The theme is resolved once in `cli::main` (probing the terminal
        // background for `auto` only when the invocation allows it), so
        // constructing an App never touches the tty.
        let settings = Settings::load(&root);
        let store = CredentialStore::new(platform, data.clone(), keychain::system_keychain());
        let usage = UsageStore::new(&data.cache_dir);
        Ok(App {
            platform,
            paths: data,
            store,
            usage,
            settings,
            verdicts: Mutex::new(HashMap::new()),
            session_login_looks: Mutex::new(HashMap::new()),
            ignored_logins: Mutex::new(HashSet::new()),
            snapshot_cache: Mutex::new(SnapshotCache::default()),
        })
    }

    /// Start logging once the data directory exists (first `add`).
    pub fn ensure_logging(&self) {
        log::init(&self.paths.log_file, false);
    }

    pub fn config_path(&self) -> PathBuf {
        paths::global_config_path()
    }

    /// The store stamp a display read starts under, or `None` where there
    /// is no keychain stamp (every poll then reads, as before).
    pub fn store_stamp(&self) -> Option<StoreStamp> {
        let keychain = self.store.keychain_stamp()?;
        let root = &self.paths.root;
        Some(StoreStamp {
            keychain,
            files: [
                keychain::file_stamp(&paths::credentials_path()),
                keychain::file_stamp(root),
                keychain::file_stamp(&self.paths.cache_dir),
                keychain::file_stamp(&self.paths.credentials_dir),
                keychain::file_stamp(&root.join(PIN_DIRNAME).join(PIN_IDENTITY_FILENAME)),
            ],
        })
    }

    /// The next display collect reads the store, whatever the stamps say.
    pub fn invalidate_snapshot(&self) {
        if let Ok(mut cache) = self.snapshot_cache.lock() {
            cache.stamp = None;
            cache.invalidations += 1;
        }
    }

    /// The whole-fleet collect behind a display snapshot. A store-only
    /// poll (`store_only`, the dashboard's cached pass) reuses the last
    /// collect — retimed to now, so ages stay current — while no tracked
    /// stamp has moved and [`STORE_REREAD_S`] has not passed; a
    /// fetch-eligible pass is never skipped and refreshes the cache.
    /// One-shot commands build a fresh `App`, so for them this always reads.
    pub fn collect_for_snapshot(&self, roster: &Roster, store_only: bool) -> crate::collect::Collected {
        use crate::usage_store::ReserveMode;
        // Before the read: a write during it moves the next stamp.
        let stamp = self.store_stamp();
        let now = crate::timefmt::now_epoch();
        let invalidations = {
            let mut cache = self.snapshot_cache.lock().unwrap_or_else(|p| p.into_inner());
            if cache.should_reuse(&stamp, now, store_only) {
                let mut reused = cache.last.clone().expect("reuse checked a last collect");
                reused.taken_at = now;
                return reused;
            }
            cache.invalidations
        };
        let inputs = crate::collect::poll_inputs(self, roster);
        let scope = if store_only { crate::collect::Scope::None } else { crate::collect::Scope::All };
        let collected = crate::collect::collect(self, roster, &scope, ReserveMode::OnDemand, &inputs);
        if let Ok(mut cache) = self.snapshot_cache.lock() {
            cache.stamp = if invalidations != cache.invalidations { None } else { stamp };
            cache.last = Some(collected.clone());
            cache.read_at = now;
        }
        collected
    }

    /// Create the data directories, owner-only.
    pub fn setup_directories(&self) -> Result<()> {
        for dir in [&self.paths.root, &self.paths.configs_dir, &self.paths.credentials_dir] {
            fsutil::create_private_dir(dir)?;
        }
        self.ensure_logging();
        Ok(())
    }

    // -- roster ---------------------------------------------------------------

    pub fn roster(&self) -> Result<Option<Roster>> {
        Roster::load(&self.paths.sequence_file)
    }

    pub fn roster_required(&self) -> Result<Roster> {
        Roster::load_required(&self.paths.sequence_file)
    }

    pub fn roster_or_empty(&self) -> Result<Roster> {
        Ok(self.roster()?.unwrap_or_else(Roster::empty))
    }

    pub fn save_roster(&self, roster: &mut Roster) -> Result<()> {
        roster.save(&self.paths.sequence_file)
    }

    /// Load the roster, backfilling org fields for records written before
    /// organizations were tracked.
    pub fn roster_migrated(&self) -> Result<Option<Roster>> {
        let Some(mut roster) = self.roster()? else { return Ok(None) };
        let needs: Vec<String> = roster
            .numbers()
            .into_iter()
            .filter(|n| roster.account(n).is_some_and(|a| !a.contains_key("organizationUuid")))
            .collect();
        if needs.is_empty() {
            return Ok(Some(roster));
        }
        let live = jsonio::read_object_lenient(&self.config_path())
            .and_then(|c| c.get("oauthAccount").and_then(Value::as_object).cloned());
        let live_email = live.as_ref().map(|o| jsonio::get_str(o, "emailAddress").to_string()).unwrap_or_default();
        for num in needs {
            let email = roster.email(&num);
            // The live config is authoritative for the active account; the
            // stored config backup for everyone else.
            let source = if !live_email.is_empty() && email == live_email {
                live.clone()
            } else {
                serde_json::from_str::<Value>(&self.read_config_backup(&num, &email))
                    .ok()
                    .and_then(|v| v.get("oauthAccount").and_then(Value::as_object).cloned())
            };
            let (org, name) = source
                .map(|o| {
                    (
                        jsonio::get_str(&o, "organizationUuid").to_string(),
                        jsonio::get_str(&o, "organizationName").to_string(),
                    )
                })
                .unwrap_or_default();
            if let Some(rec) = roster.account_mut(&num) {
                rec.insert("organizationUuid".into(), Value::String(org));
                rec.insert("organizationName".into(), Value::String(name));
            }
        }
        self.save_roster(&mut roster)?;
        Ok(Some(roster))
    }

    pub fn identities(&self, roster: &Roster) -> Identities {
        roster.numbers().into_iter().map(|n| (n.clone(), (roster.email(&n), roster.org_uuid(&n)))).collect()
    }

    // -- live identity --------------------------------------------------------

    pub fn identity_from(config: &Object) -> Option<LiveIdentity> {
        let oauth = config.get("oauthAccount")?.as_object()?;
        let email = jsonio::get_str(oauth, "emailAddress");
        if email.is_empty() {
            return None;
        }
        Some(LiveIdentity {
            email: email.to_string(),
            org_uuid: jsonio::get_str(oauth, "organizationUuid").to_string(),
            account_uuid: jsonio::get_str(oauth, "accountUuid").to_string(),
        })
    }

    /// `(email, org, account uuid)` from one read of the global config.
    pub fn live_identity(&self) -> Option<LiveIdentity> {
        jsonio::read_object_lenient(&self.config_path()).as_ref().and_then(Self::identity_from)
    }

    /// The default profile's identity, even when this process reads another
    /// profile through `CLAUDE_CONFIG_DIR`.
    pub fn default_profile_identity(&self) -> Option<LiveIdentity> {
        jsonio::read_object_lenient(&paths::default_global_config_path()).as_ref().and_then(Self::identity_from)
    }

    pub fn live_identity_matches(&self, email: &str, org_uuid: &str) -> bool {
        self.live_identity().is_some_and(|id| id.email == email && id.org_uuid == org_uuid)
    }

    /// The slot whose login the live store holds, and the read of the live
    /// store that decided it (`None` when no read was made).
    ///
    /// `label` is the account `.claude.json` names. That label and the live
    /// login have separate writers: Claude Code can rewrite `oauthAccount` at
    /// startup from the token that process holds, so another host signed in
    /// to a different account (Claude Desktop's Code tab) relabels the config
    /// it shares with the command line while the command line's login stays.
    /// The login is the account in use, so it decides, in this order:
    ///
    /// 1. the account ids the login carries, when they name one slot;
    /// 2. the stored backup holding the login's lineage: the labelled slot's
    ///    if it does, else another slot's if exactly one does;
    /// 3. the label.
    ///
    /// A slot the ids rule out is never the answer. The label alone answers
    /// when the live store cannot be read for certain (a read error, nothing
    /// stored, or a Keychain failure a fallback file covered), and with
    /// `CLAUDE_SECURESTORAGE_CONFIG_DIR` set, when Claude Code reads its login
    /// from another store than this read does.
    ///
    /// `cached` picks the backup reads: the display cache for views and the
    /// engine, fresh reads for a caller that acts on the answer. The answer
    /// itself licenses no credential write; the checks made under a lock
    /// before one are separate.
    pub fn active_slot(
        &self,
        roster: &Roster,
        label: &LiveIdentity,
        cached: bool,
    ) -> (Option<String>, Option<ActiveCredentials>) {
        let label_slot = roster.find_slot(&label.email, &label.org_uuid);
        if Self::label_decides(roster) {
            return (label_slot, None);
        }
        // The labelled slot's stored login is what a login without ids is
        // compared with first, so it is read alongside the live one: each
        // read is a `security` spawn on macOS.
        let (active, label_backup) = std::thread::scope(|scope| {
            let backup =
                label_slot.as_deref().map(|num| scope.spawn(move || self.read_backup_for(roster, num, cached)));
            let active = self.store.read_active();
            (active, backup.and_then(|handle| handle.join().ok()))
        });
        let slot = self.attribute_live_read(roster, label_slot, &active, cached, label_backup);
        (slot, Some(active))
    }

    fn read_backup_for(&self, roster: &Roster, num: &str, cached: bool) -> (String, bool) {
        let email = roster.email(num);
        if cached {
            self.store.read_backup_cached(num, &email)
        } else {
            self.store.read_backup_ex(num, &email)
        }
    }

    /// No read of the live store can say whose login is in use: there are no
    /// accounts, or Claude Code reads its login from another store.
    fn label_decides(roster: &Roster) -> bool {
        roster.numbers().is_empty()
            || std::env::var_os("CLAUDE_SECURESTORAGE_CONFIG_DIR").is_some_and(|v| !v.is_empty())
    }

    /// [`App::active_slot`] for a read of the live store the caller already
    /// made (a pass that reads every credential concurrently).
    pub fn slot_of_live_read(
        &self,
        roster: &Roster,
        label: &LiveIdentity,
        active: &ActiveCredentials,
        cached: bool,
    ) -> Option<String> {
        let label_slot = roster.find_slot(&label.email, &label.org_uuid);
        if Self::label_decides(roster) {
            return label_slot;
        }
        self.attribute_live_read(roster, label_slot, active, cached, None)
    }

    /// Whether a probe in this process found this lineage not to be the
    /// slot's.
    pub fn confirmed_foreign(&self, roster: &Roster, num: &str, email: &str, fingerprint: &str) -> bool {
        self.verdict(&self.lineage_key(roster, num, email, fingerprint)) == Some(false)
    }

    /// The one slot whose stored login the stamps show `live` to be a newer
    /// generation of, for a login without ids that no backup holds — as a
    /// renewal by Claude Code leaves it, under a config naming another
    /// account. The stamps alone are asked: a slot a lookup in this process
    /// ruled out is never named. `skip` is left out of the answer, though a
    /// stamp it shares still rules the answer out. `reads` holds every
    /// slot's backup as `(bytes, unreadable)`; a slot missing from it
    /// counts as unreadable, so nothing is named beside an unseen backup.
    pub fn stamp_slot(
        &self,
        roster: &Roster,
        live: &str,
        reads: &std::collections::HashMap<String, (String, bool)>,
        skip: Option<&str>,
    ) -> Option<String> {
        let live_oauth = creds::extract_oauth_data(live)?;
        if live_oauth.get("refreshTokenExpiresAt").is_none_or(|v| v.is_null()) {
            return None; // nothing to compare
        }
        let fingerprint = Self::fp(live);
        let backup_of = |num: &str| reads.get(num).map_or_else(|| (String::new(), true), Clone::clone);
        for num in roster.numbers() {
            if Some(num.as_str()) == skip {
                continue;
            }
            let (backup, _) = backup_of(&num);
            let others: Vec<(String, bool)> =
                roster.numbers().into_iter().filter(|n| *n != num).map(|n| backup_of(&n)).collect();
            let other_refs: Vec<(&str, bool)> = others.iter().map(|(b, u)| (b.as_str(), *u)).collect();
            if creds::live_is_newer_generation(&live_oauth, &backup, &other_refs)
                && !self.confirmed_foreign(roster, &num, &roster.email(&num), &fingerprint)
            {
                return Some(num);
            }
        }
        None
    }

    /// The decision behind [`App::active_slot`]. `label_backup` is the
    /// labelled slot's stored login when the caller already read it.
    ///
    /// The login decides, in this order: the account ids it carries, when
    /// they fit one slot; the stored backup that holds its lineage (the
    /// labelled slot's if it does, else another slot's if exactly one
    /// does); for a login without ids that no backup holds, another slot
    /// whose login the stamps show it to be a newer generation of
    /// ([`App::stamp_slot`]); and at last the label. A slot the ids rule
    /// out is never the answer, and the answer is `None` when that leaves
    /// no slot.
    fn attribute_live_read(
        &self,
        roster: &Roster,
        label_slot: Option<String>,
        active: &ActiveCredentials,
        cached: bool,
        label_backup: Option<(String, bool)>,
    ) -> Option<String> {
        let live = match active.value.as_deref() {
            Some(live) if !live.is_empty() && !active.keychain_unavailable && !active.degraded => live,
            _ => return label_slot,
        };
        let numbers = roster.numbers();
        let ids = creds::login_account_ids(live);
        let mut ruled_out: Vec<&String> = Vec::new();
        if let Some((account, org)) = &ids {
            if let Some(owner) = roster.slot_for_login_ids(account, org) {
                return Some(owner);
            }
            ruled_out = numbers.iter().filter(|n| roster.login_ids_fit(n, account, org) == Some(false)).collect();
        }
        // An absent or unreadable backup holds nothing.
        let holds = |backup: &str, unreadable: bool| !unreadable && creds::same_lineage(live, backup);
        let mut reads: std::collections::HashMap<String, (String, bool)> = std::collections::HashMap::new();
        let label_ruled_out = label_slot.as_ref().is_some_and(|l| ruled_out.contains(&l));
        if let Some(label) = label_slot.as_deref().filter(|_| !label_ruled_out) {
            let read = label_backup.unwrap_or_else(|| self.read_backup_for(roster, label, cached));
            if holds(&read.0, read.1) {
                return label_slot;
            }
            reads.insert(label.to_string(), read);
        }
        // Every other candidate at once, for the same reason as above.
        let others: Vec<&String> =
            numbers.iter().filter(|n| Some(*n) != label_slot.as_ref() && !ruled_out.contains(n)).collect();
        let mut holders: Vec<String> = Vec::new();
        std::thread::scope(|scope| {
            let spawned: Vec<_> = others
                .iter()
                .map(|num| (*num, scope.spawn(move || self.read_backup_for(roster, num, cached))))
                .collect();
            for (num, read) in spawned {
                if let Ok(read) = read.join() {
                    if holds(&read.0, read.1) {
                        holders.push(num.clone());
                    }
                    reads.insert(num.clone(), read);
                }
            }
        });
        if holders.len() == 1 {
            return holders.into_iter().next();
        }
        if ids.is_none() && holders.is_empty() {
            // The labelled slot is the answer below either way, unless the
            // stamps name the login's own account.
            if let Some(named) = self.stamp_slot(roster, live, &reads, label_slot.as_deref()) {
                return Some(named);
            }
        }
        if label_ruled_out {
            None
        } else {
            label_slot
        }
    }

    /// The slot of the live login, if it is managed. Still `None` whenever
    /// the config names no account, and never a guess from the recorded
    /// `activeAccountNumber`: an unmanaged live login must not be judged, or
    /// replaced, as some slot's.
    pub fn current_slot(&self, roster: &Roster) -> Option<String> {
        let id = self.live_identity()?;
        self.active_slot(roster, &id, true).0
    }

    /// `(email, organizationUuid)` of the slot whose login the live store
    /// holds, for a caller that pins an account's identity rather than a
    /// slot number a swap or move could renumber between two reads. Backups
    /// are read fresh: the answer decides whether a stored login is copied
    /// into a profile.
    pub fn live_login_account(&self, label: Option<&LiveIdentity>) -> Option<(String, String)> {
        let label = label?;
        let roster = self.roster().ok().flatten()?;
        let slot = self.active_slot(&roster, label, false).0?;
        Some((roster.email(&slot), roster.org_uuid(&slot)))
    }

    /// Whether this slot is the default profile's login while this process
    /// reads a different profile.
    pub fn is_default_login_from_another_profile(&self, email: &str, org_uuid: &str) -> bool {
        if self.config_path() == paths::default_global_config_path() {
            return false;
        }
        self.default_profile_identity().is_some_and(|id| id.email == email && id.org_uuid == org_uuid)
    }

    // -- config backups -------------------------------------------------------

    pub fn read_config_backup(&self, num: &str, email: &str) -> String {
        fsutil::read_optional_string(&self.paths.config_backup(num, email)).ok().flatten().unwrap_or_default()
    }

    pub fn write_config_backup(&self, num: &str, email: &str, config: &str) -> Result<()> {
        fsutil::create_private_dir(&self.paths.configs_dir)?;
        // Atomic: a torn backup config is a broken future restore.
        fsutil::atomic_write_text(&self.paths.config_backup(num, email), config)?;
        Ok(())
    }

    pub fn delete_config_backup(&self, num: &str, email: &str) {
        let _ = std::fs::remove_file(self.paths.config_backup(num, email));
    }

    /// Whether a slot has both stored credentials and a config backup.
    pub fn account_is_switchable(&self, roster: &Roster, num: &str) -> bool {
        let ids = Identities::from([(num.to_owned(), (roster.email(num), roster.org_uuid(num)))]);
        let entries = self.usage.entries(&ids, &[], crate::timefmt::now_epoch());
        self.eligible(roster, num, entries.get(num))
    }

    fn eligible(&self, roster: &Roster, num: &str, entry: Option<&crate::usage_store::UsageEntry>) -> bool {
        let Some(_) = roster.account(num) else { return false };
        let email = roster.email(num);
        // Eligibility only; every activation path re-reads the backup fresh.
        let (stored, unreadable) = self.store.read_backup_cached(num, &email);
        if unreadable || stored.is_empty() || !self.paths.config_backup(num, &email).is_file() {
            return false;
        }
        if creds::login_account_ids(&stored)
            .is_some_and(|(id, org)| roster.login_ids_fit(num, &id, &org) == Some(false))
        {
            return false;
        }
        !entry.is_some_and(|entry| entry.token_dead(creds::credential_fingerprint(&stored).as_deref()))
    }

    /// Whether the slot's stored login is past the end it records
    /// (`refreshTokenExpiresAt`). A login recording no end is not ended.
    pub fn login_ended(&self, roster: &Roster, num: &str) -> bool {
        let email = roster.email(num);
        let (stored, _) = self.store.read_backup_cached(num, &email);
        creds::login_expires_at_epoch(&stored).is_some_and(|end| end <= crate::timefmt::now_epoch())
    }

    /// Slots whose stored login is past the end it records.
    pub fn ended_login_numbers(&self, roster: &Roster) -> std::collections::HashSet<String> {
        roster.sequence().into_iter().map(|n| n.to_string()).filter(|n| self.login_ended(roster, n)).collect()
    }

    /// Slots in rotation order that can be switched to and are not disabled.
    pub fn switchable_numbers(&self, roster: &Roster) -> Vec<String> {
        let entries = self.usage.entries(&self.identities(roster), &[], crate::timefmt::now_epoch());
        roster
            .sequence()
            .into_iter()
            .map(|n| n.to_string())
            .filter(|n| !roster.disabled(n) && self.eligible(roster, n, entries.get(n)))
            .collect()
    }

    // -- credential backups (with session invalidation) ------------------------

    /// Write an account's credential backup, and keep its session profile
    /// honest about it.
    ///
    /// A profile seeded from an older login may hold a rotated-out token
    /// that still passes the local reuse check, so a write that moves the
    /// backup to a login the profile does not hold invalidates the profile.
    /// A live session keeps its own copy (pulling credentials out from under
    /// a running process would be worse) but is marked stale, so the next
    /// launch that finds it idle re-bootstraps.
    ///
    /// A write that keeps the same refresh token (the same bytes, or only a
    /// new access token) changes nothing for the profile and leaves it
    /// alone: invalidating there would throw away the generation a running
    /// claude has since renewed inside its profile, and seed the next launch
    /// from a spent grant. And when the profile already holds the written
    /// login, the backup has merely caught up with it.
    ///
    /// Past the store write nothing may fail: the write advanced the slot,
    /// and every caller reads an error here as "the persist failed".
    pub fn write_account_credentials(&self, num: &str, email: &str, credentials: &str) -> Result<()> {
        let (previous, unreadable) = self.store.read_backup_ex(num, email);
        let written = creds::credential_fingerprint(credentials);
        // An unreadable previous backup counts as changed.
        let keeps_lineage = !previous.is_empty() && !unreadable && creds::credential_fingerprint(&previous) == written;
        self.store.write_backup(num, email, credentials)?;
        if keeps_lineage {
            return Ok(());
        }
        let dir = session::session_dir(&self.paths, num, email);
        // Strict: when the profile's Keychain item cannot be read, its
        // plaintext seed may be older than what claude holds, so it does not
        // count as level with the backup.
        let profile = dir
            .is_dir()
            .then(|| self.store.read_config_dir_credentials(&dir.display().to_string(), true, None).ok())
            .flatten();
        if profile.is_some_and(|p| !p.is_empty() && creds::credential_fingerprint(&p) == written) {
            session::clear_session_stale(&dir);
            return Ok(());
        }
        if !session::quiescent(&dir) {
            if !session::mark_session_stale(&dir) {
                log::error(format!(
                    "Account {num}'s backup credentials changed but its live session profile could \
                     not be marked stale; it may keep serving the superseded generation once it exits."
                ));
            }
        } else if let Err(e) = session::invalidate_session_credentials(&self.store, &dir) {
            if session::mark_session_stale(&dir) {
                log::warn(format!(
                    "Stored account {num}'s credential but could not invalidate its session profile \
                     ({e}); marked it stale so the next run re-bootstraps."
                ));
            } else {
                log::error(format!(
                    "Stored account {num}'s credential but could NOT invalidate its session profile \
                     OR mark it stale ({e})."
                ));
            }
        }
        Ok(())
    }

    /// Delete every stored file for an account: credentials, config backup
    /// and session profile. Refuses while a session-mode claude is live on
    /// the slot.
    pub fn delete_account_files(&self, num: &str, email: &str, action: &str) -> Result<()> {
        session::ensure_no_live_session(&self.paths, num, email, action)?;
        self.store.delete_backup(num, email);
        self.delete_config_backup(num, email);
        session::delete_session_profile(&self.store, &session::session_dir(&self.paths, num, email));
        Ok(())
    }

    // -- guards ---------------------------------------------------------------

    /// Refuse to mutate accounts from inside a `cswap run` session shell:
    /// `CLAUDE_CONFIG_DIR` points at a session profile there, so "the live
    /// store" would be the wrong one.
    pub fn refuse_session_shell(&self) -> Result<()> {
        let Ok(cfg) = std::env::var("CLAUDE_CONFIG_DIR") else { return Ok(()) };
        if cfg.is_empty() {
            return Ok(());
        }
        let resolve = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let cfg = resolve(std::path::Path::new(&cfg));
        let sessions = resolve(&self.paths.sessions_dir);
        if cfg.starts_with(&sessions) {
            return Err(Error::Switch(
                "This shell is inside a cswap run session profile (CLAUDE_CONFIG_DIR points at it). \
                 Mutating accounts here would operate on the wrong live store — unset \
                 CLAUDE_CONFIG_DIR or run from a normal shell."
                    .into(),
            ));
        }
        Ok(())
    }

    /// Refuse to run as root outside a container: files would be created
    /// root-owned inside the user's home.
    pub fn refuse_root(&self) -> Result<()> {
        #[cfg(unix)]
        {
            // SAFETY: geteuid has no preconditions.
            if unsafe { libc::geteuid() } == 0 && !running_in_container() {
                return Err(Error::Config("Do not run this script as root (unless running in a container)".into()));
            }
        }
        Ok(())
    }

    // -- capture --------------------------------------------------------------

    /// Refuse to capture bytes a degraded read produced: with the Keychain
    /// unreadable, the only readable credential is a plaintext fallback that
    /// may be a superseded generation.
    fn refuse_degraded_capture(&self) -> Result<Option<String>> {
        let active: ActiveCredentials = self.store.read_active();
        if active.degraded {
            return Err(Error::CredentialRead(
                "The macOS Keychain is unreadable right now (locked or no GUI session), so the only \
                 readable credential is a plaintext fallback that may be a superseded generation — \
                 capturing it would file a spent refresh token against this slot. Retry from a GUI \
                 terminal."
                    .into(),
            ));
        }
        Ok(active.value)
    }

    /// Read the credential of the profile the environment points at, the way
    /// Claude Code resolves it, so a slot's identity and token come from one
    /// profile. `Ok(None)` is a read error; `Ok(Some(""))` is "logged out".
    pub fn read_capture_credentials(&self) -> Result<Option<String>> {
        let secure_env = std::env::var("CLAUDE_SECURESTORAGE_CONFIG_DIR").ok();
        let config_dir = std::env::var("CLAUDE_CONFIG_DIR").ok().filter(|v| !v.is_empty());
        if let Some(secure) = secure_env {
            // A defined override names the only store Claude Code will read
            // for this environment; on a miss it sees a logged-out profile.
            let (dir, service) = if secure.is_empty() {
                (paths::default_claude_config_home().display().to_string(), Some(CLAUDE_CODE_KEYCHAIN_SERVICE))
            } else {
                (secure, None)
            };
            return self.store.read_config_dir_credentials(&dir, true, service).map(Some);
        }
        let Some(config_dir) = config_dir else {
            return self.refuse_degraded_capture();
        };
        let found = self.store.read_config_dir_credentials(&config_dir, true, None)?;
        if !found.is_empty() {
            return Ok(Some(found));
        }
        if fsutil::same_directory(std::path::Path::new(&config_dir), &paths::default_claude_config_home()) {
            return self.refuse_degraded_capture();
        }
        // Only this profile's own primaryApiKey, never the default profile's
        // Keychain item.
        let key = jsonio::read_object_lenient(&paths::global_config_path())
            .and_then(|c| c.get("primaryApiKey").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default();
        Ok(Some(key))
    }

    // -- verdicts -------------------------------------------------------------

    pub fn lineage_key(&self, roster: &Roster, num: &str, email: &str, fingerprint: &str) -> LineageKey {
        (
            num.to_string(),
            email.to_string(),
            roster.email(num),
            roster.org_uuid(num),
            roster.uuid(num),
            fingerprint.to_string(),
        )
    }

    pub fn verdict(&self, key: &LineageKey) -> Option<bool> {
        self.verdicts.lock().ok()?.get(key).copied()
    }

    pub fn set_verdict(&self, key: LineageKey, value: bool) {
        if let Ok(mut map) = self.verdicts.lock() {
            map.insert(key, value);
        }
    }

    /// Whether an identity the API resolved is this slot's account.
    /// `Some(true)`: same account. `Some(false)`: definitively another.
    /// `None`: unverifiable, to be treated like a failed lookup.
    pub fn resolved_matches_slot(&self, roster: &Roster, num: &str, resolved: &crate::oauth::Identity) -> Option<bool> {
        let own_uuid = roster.uuid(num);
        let own_org = roster.org_uuid(num);
        let own_email = roster.email(num);
        let r_uuid = resolved.uuid.trim();
        let r_org = resolved.organization_uuid.as_deref();
        if !r_uuid.is_empty() && !own_uuid.is_empty() {
            // The uuid is globally unique; the org only corroborates.
            return Some(
                r_uuid == own_uuid
                    && (r_org.is_none_or(str::is_empty) || own_org.is_empty() || r_org == Some(own_org.as_str())),
            );
        }
        // The slot predates uuid tracking. Email alone cannot affirm
        // ownership: the same address legitimately exists across personal
        // and org accounts.
        match (resolved.email.as_deref(), r_org) {
            (Some(email), Some(org)) if email == own_email => Some(org == own_org),
            (Some(email), None) if email == own_email => None,
            (Some(_), Some(_)) => Some(false),
            _ => None,
        }
    }

    /// The fingerprint of a credential, or "" when it has none.
    pub fn fp(credentials: &str) -> String {
        creds::credential_fingerprint(credentials).unwrap_or_default()
    }

    /// Log that a live login which differs from this slot's backup, or
    /// cannot be compared with it, is not saved because the read of it was
    /// degraded. Once per login in this process: every pass sees the same
    /// one until the Keychain answers.
    ///
    /// The display cache is enough for a log line and spares a failing
    /// Keychain another read. Only the fingerprint head is logged, never
    /// credential material.
    pub fn log_ignored_degraded_login(&self, num: &str, email: &str, credentials: &str) {
        let fingerprint = creds::credential_fingerprint(credentials);
        if self.ignored_logins.lock().map(|seen| seen.contains(&fingerprint)).unwrap_or(false) {
            return;
        }
        // A failed Keychain read would time this pin out and serve the
        // leftover item.
        let (backup, unreadable) = if self.store.residual_verdict() == Some(false) {
            (String::new(), true)
        } else {
            self.store.read_backup_cached(num, email)
        };
        if !unreadable && fingerprint == creds::credential_fingerprint(&backup) {
            return;
        }
        let first = self.ignored_logins.lock().map(|mut seen| seen.insert(fingerprint.clone())).unwrap_or(false);
        if !first {
            return;
        }
        let head: String = fingerprint.as_deref().unwrap_or("").chars().take(19).collect();
        log::info(format!(
            "login: account {num}, {head} not saved: degraded read{}",
            if unreadable { " (could not be compared with the backup)" } else { "" }
        ));
    }
}

/// Whether this process runs inside a container.
pub fn running_in_container() -> bool {
    let env_set = |k: &str| std::env::var(k).is_ok_and(|v| !v.is_empty());
    if env_set("CONTAINER") || env_set("container") {
        return true;
    }
    if cfg!(windows) {
        return false;
    }
    if std::path::Path::new("/.dockerenv").exists() {
        return true;
    }
    if let Ok(text) = std::fs::read_to_string("/proc/1/cgroup") {
        if ["docker", "lxc", "containerd", "kubepods"].iter().any(|k| text.contains(k)) {
            return true;
        }
    }
    if let Ok(text) = std::fs::read_to_string("/proc/self/mountinfo") {
        if ["docker", "overlay"].iter().any(|k| text.contains(k)) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    fn test_app(dir: &std::path::Path) -> App {
        let paths = crate::paths::DataPaths::new(dir.join("data"));
        App {
            platform: crate::platform::Platform::Linux,
            store: crate::store::CredentialStore::new(
                crate::platform::Platform::Linux,
                paths.clone(),
                Box::new(crate::keychain::DirKeychain::new(&dir.join("kc"))),
            ),
            usage: crate::usage_store::UsageStore::new(&paths.cache_dir),
            settings: crate::settings::Settings::load(&paths.root),
            paths,
            verdicts: std::sync::Mutex::new(HashMap::new()),
            session_login_looks: std::sync::Mutex::new(HashMap::new()),
            ignored_logins: Default::default(),
            snapshot_cache: Default::default(),
        }
    }

    /// Login stamps of two sign-ins, far apart.
    const LINE_1: i64 = 9_000_000_000_000;
    const LINE_2: i64 = LINE_1 - 86_400_000;

    fn login(token: &str, expires_at: i64, stamp: Option<i64>) -> String {
        let mut oauth = json!({
            "accessToken": format!("at-{token}"), "refreshToken": format!("rt-{token}"),
            "expiresAt": expires_at,
        });
        if let Some(stamp) = stamp {
            oauth["refreshTokenExpiresAt"] = json!(stamp);
        }
        json!({"claudeAiOauth": oauth}).to_string()
    }

    fn roster_and_reads(stored: &[(&str, String)]) -> (Roster, HashMap<String, (String, bool)>) {
        let mut roster = Roster::empty();
        let mut reads = HashMap::new();
        for (num, backup) in stored {
            roster
                .accounts_mut()
                .insert(num.to_string(), json!({"email": format!("{num}@x.com"), "uuid": format!("uuid-{num}")}));
            reads.insert(num.to_string(), (backup.clone(), false));
        }
        (roster, reads)
    }

    #[test]
    fn stamps_name_the_renewed_logins_own_slot() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let (roster, reads) = roster_and_reads(&[
            ("1", login("1", 500, Some(LINE_1))),
            ("2", login("2", 500, Some(LINE_2))),
            ("3", login("3", 500, Some(LINE_1 - 172_800_000))),
        ]);
        let live = login("3-renewed", 2000, Some(LINE_1 - 172_800_000 + 300));
        assert_eq!(app.stamp_slot(&roster, &live, &reads, Some("1")).as_deref(), Some("3"));

        // No stamp on the live login: nothing is named.
        assert_eq!(app.stamp_slot(&roster, &login("x", 2000, None), &reads, Some("1")), None);

        // A backup that cannot be read might hold the same stamp.
        let mut unreadable = reads.clone();
        unreadable.insert("2".into(), (String::new(), true));
        assert_eq!(app.stamp_slot(&roster, &live, &unreadable, Some("1")), None);

        // The skipped slot sharing the stamp rules the answer out too.
        let (roster, reads) =
            roster_and_reads(&[("1", login("1", 500, Some(LINE_2 + 100))), ("2", login("2", 500, Some(LINE_2)))]);
        let live = login("2-renewed", 2000, Some(LINE_2 + 300));
        assert_eq!(app.stamp_slot(&roster, &live, &reads, Some("1")), None);
    }

    #[test]
    fn stamps_do_not_name_a_slot_a_lookup_ruled_out() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        let (roster, reads) =
            roster_and_reads(&[("1", login("1", 500, Some(LINE_1))), ("2", login("2", 500, Some(LINE_2)))]);
        let live = login("x", 2000, Some(LINE_2 + 300));
        // An earlier probe found this lineage not to be slot 2's.
        app.set_verdict(app.lineage_key(&roster, "2", "2@x.com", &App::fp(&live)), false);
        assert_eq!(app.stamp_slot(&roster, &live, &reads, Some("1")), None);
    }

    #[test]
    fn only_a_passed_end_counts_as_ended() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        app.setup_directories().unwrap();
        let now_ms = creds::now_ms();
        let with_end = |token: &str, days: i64| {
            json!({"claudeAiOauth": {
                "accessToken": format!("at-{token}"), "refreshToken": format!("rt-{token}"),
                "expiresAt": 9_999_999_999_000i64,
                "refreshTokenExpiresAt": now_ms + days * 86_400_000,
            }})
            .to_string()
        };
        let mut roster = Roster::empty();
        for (num, creds) in
            [("1", login("1", 9_999_999_999_000, None)), ("2", with_end("2", -1)), ("3", with_end("3", 4))]
        {
            roster.accounts_mut().insert(num.into(), json!({"email": format!("{num}@x.com")}));
            app.write_account_credentials(num, &format!("{num}@x.com"), &creds).unwrap();
        }
        roster.set_sequence(vec![1, 2, 3]);
        // Slot 1 records no end at all, which is not an end.
        assert_eq!(app.ended_login_numbers(&roster), ["2".to_string()].into_iter().collect());
        assert!(app.login_ended(&roster, "2"));
        assert!(!app.login_ended(&roster, "1"));
        assert!(!app.login_ended(&roster, "3"));
    }

    #[test]
    fn store_only_reuse_needs_an_unmoved_stamp_inside_the_floor() {
        let stamp = |size: u64| {
            Some(StoreStamp {
                keychain: (PathBuf::from("/k"), vec![("login.keychain-db".into(), 1, 2, 3, size)]),
                files: [None; 5],
            })
        };
        let cache = SnapshotCache {
            last: Some(crate::collect::Collected {
                entries: HashMap::new(),
                active_num: None,
                stored: HashMap::new(),
                plans: Object::new(),
                taken_at: 1000.0,
            }),
            stamp: stamp(1),
            read_at: 1000.0,
            invalidations: 0,
        };
        assert!(cache.should_reuse(&stamp(1), 1029.0, true));
        assert!(!cache.should_reuse(&stamp(1), 1030.0, true), "the floor reads again");
        assert!(!cache.should_reuse(&stamp(1), 999.0, true), "a clock that went back reads again");
        assert!(!cache.should_reuse(&stamp(2), 1001.0, true), "a moved stamp reads again");
        assert!(!cache.should_reuse(&None, 1001.0, true), "no stamp reads every poll");
        assert!(!cache.should_reuse(&stamp(1), 1001.0, false), "a fetch-eligible pass is never skipped");
    }

    #[test]
    fn a_store_only_poll_reads_once_until_a_stamp_moves_or_it_is_invalidated() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(dir.path());
        // A macOS-shaped keychain directory the stamp can watch.
        let kc_root = dir.path().join("keychains");
        std::fs::create_dir_all(&kc_root).unwrap();
        std::fs::write(kc_root.join("login.keychain-db"), "x").unwrap();
        app.store.set_stamp_root_for_test(kc_root.clone());
        app.setup_directories().unwrap();
        std::fs::create_dir_all(&app.paths.cache_dir).unwrap();

        let mut one = Roster::empty();
        one.set_sequence(vec![1]);
        one.accounts_mut().insert("1".into(), json!({"email": "a@x.com", "organizationUuid": ""}));
        let mut two = Roster::empty();
        two.set_sequence(vec![1, 2]);
        two.accounts_mut().insert("1".into(), json!({"email": "a@x.com", "organizationUuid": ""}));
        two.accounts_mut().insert("2".into(), json!({"email": "b@x.com", "organizationUuid": ""}));

        let first = app.collect_for_snapshot(&one, true);
        assert_eq!(first.stored.len(), 1);
        // Inside the floor with nothing moved, the last collect serves —
        // retimed to now — even for a roster that has since grown.
        let reused = app.collect_for_snapshot(&two, true);
        assert_eq!(reused.stored.len(), 1);
        assert!(reused.taken_at >= first.taken_at);

        app.invalidate_snapshot();
        assert_eq!(app.collect_for_snapshot(&two, true).stored.len(), 2);

        // A moved keychain stamp reads again.
        std::fs::write(kc_root.join("login.keychain-db"), "changed").unwrap();
        assert_eq!(app.collect_for_snapshot(&one, true).stored.len(), 1);
        assert_eq!(app.collect_for_snapshot(&two, true).stored.len(), 1, "reused again under the new stamp");

        // A rewritten pin identity reads again: it is one directory down,
        // so writing it moves no stamped directory.
        let pin = app.paths.root.join("pin-proxy").join("pin-identity.json");
        std::fs::create_dir_all(pin.parent().unwrap()).unwrap();
        std::fs::write(&pin, "x").unwrap();
        assert_eq!(app.collect_for_snapshot(&two, true).stored.len(), 2);

        // Without a keychain stamp every poll reads.
        std::fs::remove_file(kc_root.join("login.keychain-db")).unwrap();
        assert_eq!(app.collect_for_snapshot(&one, true).stored.len(), 1);
        assert_eq!(app.collect_for_snapshot(&two, true).stored.len(), 2);
    }

    #[test]
    fn a_degraded_login_is_logged_once_and_only_when_it_differs_from_the_backup() {
        let dir = tempfile::tempdir().unwrap();
        let app = test_app(dir.path());
        app.setup_directories().unwrap();
        let live = login("live", 9_999_999_999_000, None);
        let backup = login("backup", 9_999_999_999_000, None);
        app.write_account_credentials("2", "b@example.com", &backup).unwrap();

        // Differs from the backup: remembered (and logged) once.
        app.log_ignored_degraded_login("2", "b@example.com", &live);
        app.log_ignored_degraded_login("2", "b@example.com", &live);
        assert_eq!(app.ignored_logins.lock().unwrap().len(), 1);
        assert!(app.ignored_logins.lock().unwrap().contains(&creds::credential_fingerprint(&live)));

        // The steady state (live already matches the backup) is not a
        // detected login: nothing is remembered, so no line is emitted.
        app.write_account_credentials("2", "b@example.com", &live).unwrap();
        let other = login("other", 9_999_999_999_000, None);
        app.write_account_credentials("3", "c@example.com", &other).unwrap();
        app.log_ignored_degraded_login("3", "c@example.com", &other);
        assert_eq!(app.ignored_logins.lock().unwrap().len(), 1);
    }
}
