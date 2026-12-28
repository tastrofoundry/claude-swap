//! End-to-end tests for behaviour that came with the upstream 1.4 to 1.7
//! releases: which account is active when the config and the live login
//! disagree, when a refresh token may be spent, and the session and sign-in
//! changes.

mod common;

use common::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The login as a recent Claude Code stores it: with the account's own ids.
fn with_ids(credentials: &str, account: &Account) -> String {
    let mut blob: Value = serde_json::from_str(credentials).unwrap();
    blob["claudeAiOauth"]["accountUuid"] = json!(account.uuid);
    blob["claudeAiOauth"]["organizationUuid"] =
        if account.org_uuid.is_empty() { Value::Null } else { json!(account.org_uuid) };
    blob.to_string()
}

/// Make `.claude.json` name `account` while the live login stays what it
/// is: what another host signed in to a different account does to the
/// config it shares with the command line.
fn relabel(sb: &Sandbox, account: &Account) {
    let mut config = sb.live_config();
    config["oauthAccount"] = json!({
        "emailAddress": account.email,
        "accountUuid": account.uuid,
        "organizationUuid": account.org_uuid,
        "organizationName": account.org_name,
    });
    std::fs::write(sb.config_path(), serde_json::to_string_pretty(&config).unwrap()).unwrap();
}

/// Replace a slot's stored login (the file backend of the linux sandbox).
fn set_backup(sb: &Sandbox, num: u32, email: &str, credentials: &str) {
    use base64::Engine;
    let path = sb.data().join(format!("credentials/.creds-{num}-{email}.enc"));
    std::fs::write(path, base64::engine::general_purpose::STANDARD.encode(credentials)).unwrap();
}

fn account_row(doc: &Value, number: i64) -> Value {
    doc["accounts"].as_array().unwrap().iter().find(|a| a["number"] == number).cloned().unwrap()
}

fn fingerprint(refresh_token: &str) -> String {
    use sha2::{Digest, Sha256};
    let hex: String = Sha256::digest(refresh_token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

// -- the active account is the live login's ---------------------------------------

#[test]
fn the_login_decides_which_account_is_active_under_a_relabelled_config() {
    let Fleet { sb, a, b } = two_accounts("linux");
    // By the ids the login carries, even on a generation no backup holds.
    sb.set_live_credentials(&with_ids(&credential("at-b7", "rt-b7", 3600), &b));
    relabel(&sb, &a);
    let doc = sb.json(&["list", "--cached", "--json"]);
    assert_eq!(doc["activeAccountNumber"], 2);
    assert_eq!(account_row(&doc, 2)["active"], true);
    assert_eq!(account_row(&doc, 1)["active"], false);
    let status = sb.ok(&["status", "--cached"]);
    assert!(status.contains("Status: Account-2 (bob@example.com"), "{status}");
    let active = &sb.json(&["status", "--cached", "--json"])["active"];
    assert_eq!((&active["number"], &active["email"]), (&json!(2), &json!(b.email)));

    // Without ids, by the stored backup that holds the login's lineage.
    sb.set_live_credentials(&credential("at-b8", "rt-b1", 3600));
    assert_eq!(sb.json(&["list", "--cached", "--json"])["activeAccountNumber"], 2);

    // A login no backup holds and that says nothing about itself: the label.
    sb.set_live_credentials(&credential("at-x", "rt-x", 3600));
    assert_eq!(sb.json(&["list", "--cached", "--json"])["activeAccountNumber"], 1);
}

/// Login stamps (`refreshTokenExpiresAt`) of two sign-ins, far apart.
const LINE_1: i64 = 9_000_000_000_000;
const LINE_2: i64 = LINE_1 - 86_400_000;

/// A login with no account ids, an explicit access-token expiry and an
/// optional sign-in stamp: what a renewal by Claude Code leaves behind.
fn stamped(access: &str, refresh: &str, expires_at: i64, stamp: Option<i64>) -> String {
    let mut oauth = json!({"accessToken": access, "refreshToken": refresh, "expiresAt": expires_at});
    if let Some(stamp) = stamp {
        oauth["refreshTokenExpiresAt"] = json!(stamp);
    }
    json!({"claudeAiOauth": oauth}).to_string()
}

#[test]
fn a_renewed_login_without_ids_is_its_own_slots_not_the_labelled_one() {
    // Claude Code's renewal is a new refresh token with the same login
    // stamp, held by no backup. Under a config naming slot 1 it is still
    // read as slot 2's.
    let Fleet { sb, a, b } = two_accounts("linux");
    set_backup(&sb, 1, &a.email, &stamped("at-1", "rt-1", 1000, Some(LINE_1)));
    set_backup(&sb, 2, &b.email, &stamped("at-2", "rt-2", 500, Some(LINE_2)));
    sb.set_live_credentials(&stamped("at-2r", "rt-2-renewed", 2000, Some(LINE_2 + 300)));
    relabel(&sb, &a);
    assert_eq!(sb.json(&["list", "--cached", "--json"])["activeAccountNumber"], 2);
}

#[test]
fn stamps_that_name_no_slot_leave_the_label_in_charge() {
    let Fleet { sb, a, b } = two_accounts("linux");
    relabel(&sb, &a);
    let active = |sb: &Sandbox| sb.json(&["list", "--cached", "--json"])["activeAccountNumber"].clone();

    // Both slots' stamps within the jitter of the live one.
    set_backup(&sb, 1, &a.email, &stamped("at-1", "rt-1", 500, Some(LINE_2 + 100)));
    set_backup(&sb, 2, &b.email, &stamped("at-2", "rt-2", 500, Some(LINE_2)));
    sb.set_live_credentials(&stamped("at-2r", "rt-2-renewed", 9_999_999_999_000, Some(LINE_2 + 300)));
    assert_eq!(active(&sb), 1, "stamp shared");

    // The live login is no later generation of slot 2's.
    set_backup(&sb, 1, &a.email, &stamped("at-1", "rt-1", 500, Some(LINE_1)));
    sb.set_live_credentials(&stamped("at-2r", "rt-2-renewed", 500, Some(LINE_2 + 300)));
    assert_eq!(active(&sb), 1, "not a later generation");

    // No stamp to compare.
    sb.set_live_credentials(&stamped("at-2r", "rt-2-renewed", 9_999_999_999_000, None));
    assert_eq!(active(&sb), 1, "no stamp");
}

#[test]
fn ids_outrank_the_stamps() {
    // Slot 2's stamp and a later expiry, but the ids are of an account no
    // slot has.
    let Fleet { sb, a, b } = two_accounts("linux");
    set_backup(&sb, 2, &b.email, &stamped("at-2", "rt-2", 500, Some(LINE_2)));
    let mut live: Value = serde_json::from_str(&stamped("at-x", "rt-x", 2000, Some(LINE_2 + 300))).unwrap();
    live["claudeAiOauth"]["accountUuid"] = json!("uuid-elsewhere");
    sb.set_live_credentials(&live.to_string());
    relabel(&sb, &a);
    assert_eq!(sb.json(&["list", "--cached", "--json"])["activeAccountNumber"], Value::Null);
}

#[test]
fn a_switch_files_a_renewed_login_under_its_own_slot_by_the_stamps() {
    let Fleet { sb, a, b } = two_accounts("linux");
    set_backup(&sb, 1, &a.email, &stamped("at-1", "rt-1", 1000, Some(LINE_1)));
    set_backup(&sb, 2, &b.email, &stamped("at-2", "rt-2", 1000, Some(LINE_2)));
    sb.set_live_credentials(&stamped("at-2r", "rt-2-renewed", 2000, Some(LINE_2 + 300)));
    relabel(&sb, &a);

    // Already on slot 2, whatever the config says.
    assert_eq!(sb.json(&["switch", "2", "--json"])["switched"], false);

    // Switching to the labelled slot is a real switch: slot 1's stored
    // login is activated, its backup is not touched, and slot 2's backup
    // moves on to the renewed login.
    let result = sb.json(&["switch", "1", "--json"]);
    assert_eq!(result["switched"], true, "{result}");
    assert!(sb.backup(2, &b.email).contains("rt-2-renewed"));
    assert!(sb.backup(1, &a.email).contains("\"rt-1\""));
    assert!(sb.live_credentials().contains("\"rt-1\""));
}

#[test]
fn a_login_whose_ids_are_no_managed_accounts_is_reported_and_left_alone() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    let stranger = Account::new("zed@example.com", "uuid-z");
    sb.set_live_credentials(&with_ids(&credential("at-z", "rt-z", 3600), &stranger));
    relabel(&sb, &a);
    assert_eq!(
        sb.ok(&["status", "--cached"]).trim(),
        "Status: the live login is not a managed account (.claude.json names alice@example.com)"
    );
    assert_eq!(
        sb.json(&["status", "--cached", "--json"])["active"],
        json!({"email": "alice@example.com", "managed": false})
    );
    assert_eq!(sb.json(&["list", "--cached", "--json"])["activeAccountNumber"], Value::Null);
    // The engine never judges, or replaces, a login it does not manage.
    let out = sb.run(&["auto", "--once", "--json"]);
    assert_eq!(out.status.code(), Some(2), "{}", stdout(&out));
    assert!(stdout(&out).contains("unmanaged-active-account"), "{}", stdout(&out));
    assert!(sb.live_credentials().contains("rt-z"));
}

#[test]
fn switching_away_never_files_another_accounts_login_under_the_labelled_slot() {
    let Fleet { sb, a, b } = two_accounts("linux");
    // Claude Code renewed bob's login, then the config was relabelled to
    // alice. The identity lookup has no answer for the new token, which is
    // what an expired one gets too.
    sb.set_live_credentials(&with_ids(&credential("at-b2", "rt-b2", 7200), &b));
    relabel(&sb, &a);
    let result = sb.json(&["switch", "1", "--json"]);
    assert_eq!(result["switched"], true, "{result}");
    assert_eq!(result["from"], json!({"number": 2, "email": b.email}));
    assert_eq!(result["to"], json!({"number": 1, "email": a.email}));
    // Alice's slot kept its own login, and that is what went live.
    assert!(sb.backup(1, &a.email).contains("rt-a1"));
    assert!(!sb.backup(1, &a.email).contains("rt-b2"));
    assert!(sb.live_credentials().contains("rt-a1"));
    assert_eq!(sb.live_config()["oauthAccount"]["emailAddress"], a.email);
    // Bob's slot moved on to its newer login, and a safety copy exists.
    assert!(sb.backup(2, &b.email).contains("rt-b2"));
    let warnings = result["warnings"].to_string();
    assert!(warnings.contains("belongs to Account-2 and is newer than its stored backup"), "{warnings}");
    assert_eq!(sb.json(&["list", "--cached", "--json"])["unclaimedCredentials"].as_array().map(Vec::len), Some(1));
}

#[test]
fn already_on_is_asked_of_the_login_not_of_the_label() {
    let Fleet { sb, a, b } = two_accounts("linux");
    sb.set_live_credentials(&with_ids(&credential("at-b1", "rt-b1", 3600), &b));
    relabel(&sb, &a);
    let result = sb.json(&["switch", "2", "--json"]);
    assert_eq!((&result["switched"], &result["reason"]), (&json!(false), &json!("already-active")));
    assert_eq!(result["message"], format!("Already on Account-2 ({})", b.email));
    assert!(sb.live_credentials().contains("rt-b1"));
}

#[test]
fn rotation_starts_from_the_account_whose_login_is_live() {
    let (sb, accounts) = three_weekly_accounts();
    // The config and the recorded active slot say 3; the login is 1's.
    sb.set_live_credentials(&with_ids(&credential("at-1", "rt-1", 3600), &accounts[0]));
    let result = sb.json(&["switch", "--json"]);
    assert_eq!(result["switched"], true, "{result}");
    assert_eq!(result["from"]["number"], 1);
    assert_eq!(result["to"]["number"], 2);
    // Account 3's backup was not overwritten with account 1's login.
    assert!(sb.backup(3, &accounts[2].email).contains("rt-3"));
}

// -- when a refresh token may be spent ----------------------------------------------

#[test]
fn an_idle_token_the_server_still_accepts_is_used_as_it_is() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    // Locally expired, but the usage endpoint answers for it.
    set_backup(&sb, 1, &a.email, &credential("at-a1", "rt-a1", -600));
    sb.server.clear_log();
    let doc = sb.json(&["list", "--json"]);
    assert_eq!(account_row(&doc, 1)["usageStatus"], "ok", "{doc}");
    assert_eq!(sb.server.count("POST token"), 0, "{:?}", sb.server.log());
    assert!(sb.backup(1, &a.email).contains("rt-a1"));
}

#[test]
fn an_idle_token_is_renewed_only_after_the_servers_own_401() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    set_backup(&sb, 1, &a.email, &credential("at-a0", "rt-a1", -600));
    sb.server.set_refresh("rt-a1", "at-a2", "rt-a2");
    sb.server.set_usage("at-a2", 33.0, 12.0);
    sb.server.clear_log();
    let doc = sb.json(&["list", "--json"]);
    assert_eq!(account_row(&doc, 1)["usageStatus"], "ok", "{doc}");
    let log: Vec<String> =
        sb.server.log().into_iter().filter(|l| l.contains("a0") || l.contains("a1") || l.contains("a2")).collect();
    assert_eq!(log, ["GET usage at-a0", "POST token rt-a1", "GET usage at-a2"]);
    assert!(sb.backup(1, &a.email).contains("rt-a2"));
}

#[test]
fn a_failing_usage_request_spends_no_refresh_token() {
    for status in [429, 500, 503] {
        let Fleet { sb, a, .. } = two_accounts("linux");
        set_backup(&sb, 1, &a.email, &credential("at-a1", "rt-a1", -600));
        sb.server.set_refresh("rt-a1", "at-a2", "rt-a2");
        sb.server.set_usage_error("at-a1", status, None);
        let doc = sb.json(&["list", "--json"]);
        assert_eq!(account_row(&doc, 1)["usageError"], format!("http-{status}"), "{doc}");
        assert_eq!(sb.server.count("POST token"), 0, "{:?}", sb.server.log());
        assert!(sb.backup(1, &a.email).contains("rt-a1"));
    }
}

#[test]
fn a_redirect_is_not_followed_and_is_not_a_reason_to_refresh() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    set_backup(&sb, 1, &a.email, &credential("at-a1", "rt-a1", -600));
    sb.server.set_refresh("rt-a1", "at-a2", "rt-a2");
    for status in [301, 302, 303, 307, 308] {
        let elsewhere = format!("http://127.0.0.1:{}/elsewhere", sb.server.port);
        sb.server
            .state
            .lock()
            .unwrap()
            .usage
            .insert("at-a1".into(), (status, "{}".into(), vec![("Location".into(), elsewhere)]));
        // Each pass must be allowed to fetch again.
        let _ = std::fs::remove_file(sb.data().join("cache/usage.json"));
        sb.server.clear_log();
        let doc = sb.json(&["list", "--json"]);
        assert_eq!(account_row(&doc, 1)["usageError"], format!("http-{status}"), "{doc}");
        let log = sb.server.log();
        assert!(!log.iter().any(|l| l.contains("/elsewhere")), "{log:?}");
        assert!(!log.iter().any(|l| l.starts_with("POST token")), "{log:?}");
    }
}

#[test]
fn a_redirected_refresh_marks_no_login_dead() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    set_backup(&sb, 1, &a.email, &credential("at-a0", "rt-a1", -600));
    sb.server.state.lock().unwrap().refresh.insert("rt-a1".into(), (307, "{}".into()));
    let doc = sb.json(&["list", "--json"]);
    let row = account_row(&doc, 1);
    assert_eq!(row["usageError"], "refresh-failed", "{doc}");
    assert_ne!(row["usageStatus"], "relogin_required");
    assert!(sb.backup(1, &a.email).contains("rt-a1"));
}

#[test]
fn the_active_login_is_renewed_by_its_ids_under_a_relabelled_config() {
    let Fleet { sb, a, b } = two_accounts("linux");
    sb.set_live_credentials(&with_ids(&credential("at-b0", "rt-b1", -600), &b));
    relabel(&sb, &a);
    sb.server.set_refresh("rt-b1", "at-b2", "rt-b2");
    sb.server.set_usage("at-b2", 30.0, 10.0);
    let doc = sb.json(&["list", "--json"]);
    assert_eq!(doc["activeAccountNumber"], 2);
    assert_eq!(account_row(&doc, 2)["usageStatus"], "ok", "{doc}");
    // Renewed and saved as bob's; the ids survived the refresh.
    let live: Value = serde_json::from_str(&sb.live_credentials()).unwrap();
    assert_eq!(live["claudeAiOauth"]["refreshToken"], "rt-b2");
    assert_eq!(live["claudeAiOauth"]["accountUuid"], b.uuid);
    assert!(sb.backup(2, &b.email).contains("rt-b2"));
    assert!(sb.backup(1, &a.email).contains("rt-a1"));
}

#[test]
fn an_active_login_without_ids_is_left_to_claude_code_when_the_config_names_another_account() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    sb.set_live_credentials(&credential("at-b0", "rt-b1", -600));
    relabel(&sb, &a);
    sb.server.set_refresh("rt-b1", "at-b2", "rt-b2");
    sb.server.clear_log();
    let doc = sb.json(&["list", "--json"]);
    assert_eq!(doc["activeAccountNumber"], 2);
    assert_eq!(account_row(&doc, 2)["usageStatus"], "token_expired", "{doc}");
    assert_eq!(sb.server.count("POST token"), 0, "{:?}", sb.server.log());
    assert!(sb.live_credentials().contains("rt-b1"));
}

// -- quarantine -----------------------------------------------------------------------

/// A session profile for account 1 holding `credentials`.
fn seed_profile(sb: &Sandbox, email: &str, credentials: &str) -> PathBuf {
    let profile = sb.data().join("sessions/1-alice_example.com");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join(".credentials.json"), credentials).unwrap();
    std::fs::write(
        profile.join(".claude.json"),
        json!({"oauthAccount": {"emailAddress": email, "organizationUuid": ""}}).to_string(),
    )
    .unwrap();
    profile
}

fn quarantine_account_one(sb: &Sandbox, email: &str) {
    set_backup(sb, 1, email, &credential("at-a0", "rt-a1", -600));
    sb.server.set_refresh_dead("rt-a1");
    let doc = sb.json(&["list", "--json"]);
    assert_eq!(account_row(&doc, 1)["usageStatus"], "relogin_required", "{doc}");
}

#[test]
fn a_quarantined_account_is_taken_back_up_from_its_session_profiles_renewed_login() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    quarantine_account_one(&sb, &a.email);
    // A `/login` inside the account's session left a good login there.
    seed_profile(&sb, &a.email, &credential("at-a5", "rt-a5", 7200));
    sb.server.set_usage("at-a5", 11.0, 12.0);
    let doc = sb.json(&["list", "--json"]);
    assert_eq!(account_row(&doc, 1)["usageStatus"], "ok", "{doc}");
    assert!(sb.backup(1, &a.email).contains("rt-a5"));
}

#[test]
fn a_profile_that_holds_nothing_better_leaves_the_quarantine_in_place() {
    for profile_login in [
        // The struck generation itself, however fresh its access token.
        credential("at-a6", "rt-a1", 7200),
        // No refresh token: it could never be renewed.
        json!({"claudeAiOauth": {"accessToken": "at-a7", "expiresAt": (now() + 7200) * 1000}}).to_string(),
    ] {
        let Fleet { sb, a, .. } = two_accounts("linux");
        quarantine_account_one(&sb, &a.email);
        seed_profile(&sb, &a.email, &profile_login);
        let doc = sb.json(&["list", "--json"]);
        assert_eq!(account_row(&doc, 1)["usageStatus"], "relogin_required", "{doc}");
        assert!(sb.backup(1, &a.email).contains("rt-a1"));
    }
}

#[test]
fn an_account_with_no_usable_login_is_never_listed_as_usable_later() {
    let Fleet { sb, a, b } = two_accounts("linux");
    quarantine_account_one(&sb, &a.email);
    // Both accounts also hit a limit Claude Code reported, ending tomorrow.
    let hit = json!({"seven_day": {"resetsAt": now() + 86_400, "at": now()}});
    std::fs::write(sb.data().join("autoswitch_state.json"), json!({"limitHits": {"1": hit, "2": hit}}).to_string())
        .unwrap();
    let doc = sb.json(&["list", "--usable-first", "--json"]);
    let order: Vec<i64> = doc["accounts"].as_array().unwrap().iter().filter_map(|a| a["number"].as_i64()).collect();
    assert_eq!(order, [2, 1], "{doc}");
    // The working account is free again when the limit ends; the limit
    // ending does nothing for the one that needs a new login.
    assert!(account_row(&doc, 2)["usableAt"].is_string(), "{doc}");
    assert!(account_row(&doc, 1).get("usableAt").is_none(), "{doc}");
    let listing = sb.ok(&["list", "--usable-first", "--cached"]);
    let line = |email: &str| listing.lines().find(|l| l.contains(email)).unwrap_or_default().to_string();
    assert!(line(&b.email).contains("· usable in"), "{listing}");
    assert!(!line(&a.email).contains("usable in"), "{listing}");
}

// -- swap and move --------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn swap_and_move_wait_out_a_refresh_of_the_slot() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    let lock_path = sb.data().join("credentials/.consume-1.lock");
    let holder = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&lock_path).unwrap();
    holder.lock().unwrap();
    for (args, action) in [(&["swap", "1", "2"][..], "swap"), (&["move", "1", "5"][..], "move")] {
        let out = sb.run(args);
        assert_eq!(out.status.code(), Some(1));
        assert!(
            stderr(&out).contains(&format!(
                "Account-1's stored login is being refreshed right now. Nothing was changed; retry {action} in a moment."
            )),
            "{}",
            stderr(&out)
        );
    }
    assert_eq!(sb.roster()["accounts"]["1"]["email"], a.email);
    holder.unlock().unwrap();
    sb.ok(&["swap", "1", "2"]);
    assert_eq!(sb.roster()["accounts"]["2"]["email"], a.email);
}

/// Set a login aside the way a refresh that could not store its successor
/// does, for account 1's current generation.
fn stash_successor(sb: &Sandbox, successor: &str) -> PathBuf {
    use base64::Engine;
    let dir = sb.data().join("credentials");
    let entry = dir.join(".unclaimed-20260101T000000Z-aabbccddeeff-010203.enc");
    std::fs::write(&entry, base64::engine::general_purpose::STANDARD.encode(successor)).unwrap();
    let manifest = json!({"schemaVersion": 1, "entries": {"20260101T000000Z-aabbccddeeff-010203": {
        "createdAt": "2026-01-01T00:00:00Z", "reason": "consume-gate-persist-failed", "configSlot": "1",
        "consumedFp": fingerprint("rt-a1"), "fingerprint": fingerprint("rt-a7"),
    }}});
    std::fs::write(dir.join(".unclaimed-manifest.json"), manifest.to_string()).unwrap();
    entry
}

#[test]
fn a_move_takes_the_slots_newer_login_along_when_a_refresh_had_set_one_aside() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    let entry = stash_successor(&sb, &credential("at-a7", "rt-a7", 7200));
    sb.ok(&["move", "1", "5"]);
    assert!(sb.backup(5, &a.email).contains("rt-a7"));
    assert!(!entry.exists());
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(sb.data().join("credentials/.unclaimed-manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["entries"], json!({}));
}

#[test]
fn a_swap_stops_when_the_set_aside_logins_cannot_be_read() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    stash_successor(&sb, &credential("at-a7", "rt-a7", 7200));
    std::fs::write(sb.data().join("credentials/.unclaimed-manifest.json"), "{ not json").unwrap();
    let out = sb.run(&["swap", "1", "2"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("The logins set aside by earlier refreshes could not be read"), "{}", stderr(&out));
    assert_eq!(sb.roster()["accounts"]["1"]["email"], a.email);
    assert!(sb.backup(1, &a.email).contains("rt-a1"));
}

/// Make every write inside the credentials directory fail while reads keep
/// working: a full or read-only store, as a test can arrange one.
#[cfg(unix)]
fn make_credentials_unwritable(sb: &Sandbox) {
    use std::os::unix::fs::PermissionsExt;
    let dir = sb.data().join("credentials");
    // The per-slot refresh locks must already exist: opening an existing
    // file needs no write permission on the directory, creating one does.
    for num in [1, 2] {
        std::fs::write(dir.join(format!(".consume-{num}.lock")), "").unwrap();
    }
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
}

#[cfg(unix)]
fn make_credentials_writable(sb: &Sandbox) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(sb.data().join("credentials"), std::fs::Permissions::from_mode(0o755));
}

#[cfg(unix)]
#[test]
fn a_swap_that_cannot_save_a_set_aside_login_says_nothing_changed() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    stash_successor(&sb, &credential("at-a7", "rt-a7", 7200));
    make_credentials_unwritable(&sb);
    let out = sb.run(&["swap", "1", "2"]);
    make_credentials_writable(&sb);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("Nothing was changed. Fix the storage failure"), "{}", stderr(&out));
    assert_eq!(sb.roster()["accounts"]["1"]["email"], a.email);
    assert!(sb.backup(1, &a.email).contains("rt-a1"));
}

#[test]
fn a_set_aside_successor_is_adopted_without_spending_the_grant_again() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    // Expired, so the listing fetches instead of serving the cached reading.
    set_backup(&sb, 1, &a.email, &credential("at-a0", "rt-a1", -600));
    stash_successor(&sb, &credential("at-a7", "rt-a7", 7200));
    sb.server.set_usage("at-a7", 10.0, 10.0);
    sb.server.clear_log();
    let doc = sb.json(&["list", "--json"]);
    assert_eq!(account_row(&doc, 1)["usageStatus"], "ok", "{doc}");
    assert_eq!(sb.server.count("POST token"), 0, "{:?}", sb.server.log());
    assert!(sb.backup(1, &a.email).contains("rt-a7"));
}

#[cfg(unix)]
#[test]
fn a_refresh_that_cannot_save_its_successor_marks_the_profile_holding_the_spent_grant() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    // The idle profile holds the same generation as the backup, so the
    // refresh below spends the very grant the profile would launch on.
    let spent = credential("at-a0", "rt-a1", -600);
    set_backup(&sb, 1, &a.email, &spent);
    seed_profile(&sb, &a.email, &spent);
    sb.server.set_refresh("rt-a1", "at-a2", "rt-a2");
    sb.server.set_usage("at-a2", 10.0, 10.0);
    make_credentials_unwritable(&sb);
    sb.server.clear_log();
    let _ = sb.run(&["list", "--json"]);
    make_credentials_writable(&sb);
    assert_eq!(sb.server.count("POST token"), 1, "{:?}", sb.server.log());
    assert!(sb.backup(1, &a.email).contains("rt-a1"), "the successor could not be stored");
    let marker = sb.data().join("sessions/.1-alice_example.com.cswap-stale-credentials");
    assert!(marker.exists(), "the profile holds the spent grant and must not be reused on it");
}

// -- session mode and sign-in ---------------------------------------------------------

#[cfg(unix)]
fn install_fake_claude(sb: &Sandbox) -> PathBuf {
    // Keep this generation valid for an hour, so later two-hour renewals are newer.
    sb.server.state.lock().unwrap().refresh.insert(
        "rt-a1".into(),
        (200, json!({"access_token":"at-a1","refresh_token":"rt-a1","expires_in":3600}).to_string()),
    );
    let bin = sb.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let script = r#"#!/bin/sh
dir="${CLAUDE_CONFIG_DIR:-$HOME/.claude}"
cfg="$dir/.claude.json"
[ -n "$CLAUDE_CONFIG_DIR" ] || cfg="$HOME/.claude.json"
if [ "$1" = "auth" ] && [ "$2" = "status" ]; then
  if [ -s "$dir/.credentials.json" ] && [ -f "$cfg" ]; then
    email=$(grep -o '"emailAddress": *"[^"]*"' "$cfg" | head -1 | sed 's/.*: *"\(.*\)"/\1/')
    printf '{"loggedIn": true, "authMethod": "claude.ai", "email": "%s"}\n' "$email"
    exit 0
  fi
  echo '{"loggedIn": false}'
  exit 1
fi
if [ "$1" = "auth" ] && [ "$2" = "login" ]; then
  [ -n "$FAKE_LOGIN_EMAIL" ] || exit 7
  printf '{"oauthAccount": {"emailAddress": "%s", "accountUuid": "%s", "organizationUuid": "%s", "organizationName": "%s"}}' \
    "$FAKE_LOGIN_EMAIL" "$FAKE_LOGIN_UUID" "$FAKE_LOGIN_ORG" "$FAKE_LOGIN_ORG_NAME" > "$dir/.claude.json"
  printf '%s' "$FAKE_LOGIN_CREDS" > "$dir/.credentials.json"
  exit 0
fi
echo "LAUNCHED config=${CLAUDE_CONFIG_DIR:-default} store=${CLAUDE_SECURESTORAGE_CONFIG_DIR-unset} args=$*"
"#;
    let path = bin.join("claude");
    std::fs::write(&path, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

#[cfg(unix)]
fn with_fake_claude(sb: &Sandbox, bin: &Path, args: &[&str]) -> Command {
    let mut cmd = sb.command();
    cmd.env("PATH", format!("{}:/usr/bin:/bin", bin.display())).args(args).stdin(Stdio::piped());
    cmd
}

#[cfg(unix)]
#[test]
fn a_run_stops_when_a_set_aside_login_cannot_be_read() {
    let Fleet { sb, .. } = two_accounts("linux");
    let bin = install_fake_claude(&sb);
    stash_successor(&sb, &credential("at-a7", "rt-a7", 7200));
    std::fs::write(sb.data().join("credentials/.unclaimed-manifest.json"), "{ not json").unwrap();
    sb.server.clear_log();
    let out = with_fake_claude(&sb, &bin, &["run", "1"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("cswap unclaimed --purge ID"), "{}", stderr(&out));
    assert_eq!(sb.server.count("POST token"), 0, "{:?}", sb.server.log());
    assert!(!sb.data().join("sessions/1-alice_example.com/.credentials.json").exists());
}

#[cfg(unix)]
#[test]
fn a_run_stops_when_a_set_aside_login_cannot_be_written_back() {
    // The stored login is spent: its successor is waiting in the stash.
    let Fleet { sb, .. } = two_accounts("linux");
    let bin = install_fake_claude(&sb);
    stash_successor(&sb, &credential("at-a7", "rt-a7", 7200));
    make_credentials_unwritable(&sb);
    sb.server.clear_log();
    let out = with_fake_claude(&sb, &bin, &["run", "1"]).output().unwrap();
    make_credentials_writable(&sb);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("the stored login is spent"), "{}", stderr(&out));
    assert_eq!(sb.server.count("POST token"), 0, "{:?}", sb.server.log());
    assert!(!sb.data().join("sessions/1-alice_example.com/.credentials.json").exists());
}

#[cfg(unix)]
#[test]
fn require_session_refuses_a_directory_with_no_mapped_account() {
    let Fleet { sb, .. } = two_accounts("linux");
    let bin = install_fake_claude(&sb);
    let out = with_fake_claude(&sb, &bin, &["run", "--require-session"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stdout(&out), "", "nothing may be launched");
    let err = stderr(&out);
    assert!(err.contains("No account is mapped for"), "{err}");
    assert!(err.contains("which --require-session refuses. Pass an account (number or email), or map this directory with `cswap map <NUM|EMAIL>`."), "{err}");
    assert!(!err.contains("launching the default account"), "{err}");
    // Without the flag the same launch runs plain claude, as before.
    let out = with_fake_claude(&sb, &bin, &["run"]).output().unwrap();
    assert!(stdout(&out).starts_with("LAUNCHED config=default"), "{}", stdout(&out));
}

#[cfg(unix)]
#[test]
fn a_session_never_inherits_another_credential_store() {
    let Fleet { sb, .. } = two_accounts("linux");
    let bin = install_fake_claude(&sb);
    let profile = sb.data().join("sessions/1-alice_example.com");
    // Defined is enough: an empty value selects the default login's store.
    for value in ["", "/somewhere/else"] {
        let out =
            with_fake_claude(&sb, &bin, &["run", "1"]).env("CLAUDE_SECURESTORAGE_CONFIG_DIR", value).output().unwrap();
        assert_eq!(
            stdout(&out).trim(),
            format!("LAUNCHED config={} store=unset args=", profile.display()),
            "{}",
            stderr(&out)
        );
        assert!(
            stderr(&out).contains("Ignoring CLAUDE_SECURESTORAGE_CONFIG_DIR for this session:"),
            "{}",
            stderr(&out)
        );
    }
    // Plain claude on the default login keeps its environment.
    let out = with_fake_claude(&sb, &bin, &["run", "2"]).env("CLAUDE_SECURESTORAGE_CONFIG_DIR", "/x").output().unwrap();
    assert_eq!(stdout(&out).trim(), "LAUNCHED config=default store=/x args=");
    assert!(!stderr(&out).contains("Ignoring CLAUDE_SECURESTORAGE_CONFIG_DIR"));
}

#[cfg(unix)]
#[test]
fn run_treats_the_logins_account_as_the_default_one_under_a_relabelled_config() {
    let Fleet { sb, a, b } = two_accounts("linux");
    let bin = install_fake_claude(&sb);
    sb.set_live_credentials(&with_ids(&credential("at-b1", "rt-b1", 3600), &b));
    relabel(&sb, &a);
    // Bob's login is the default one: a session would be a second copy.
    let out = with_fake_claude(&sb, &bin, &["run", "2"]).output().unwrap();
    assert_eq!(stdout(&out).trim(), "LAUNCHED config=default store=unset args=");
    assert!(stderr(&out).contains("already the active default login"), "{}", stderr(&out));
    // Alice is only what the config says: she gets her own session.
    let out = with_fake_claude(&sb, &bin, &["run", "1"]).output().unwrap();
    assert!(stdout(&out).contains("sessions/1-alice_example.com"), "{}{}", stdout(&out), stderr(&out));
}

#[cfg(unix)]
#[test]
fn rc_is_run_with_remote_control_arguments() {
    let Fleet { sb, .. } = two_accounts("linux");
    let bin = install_fake_claude(&sb);
    let profile = sb.data().join("sessions/1-alice_example.com");
    for verb in ["rc", "remote-control"] {
        let out = with_fake_claude(&sb, &bin, &[verb, "1", "laptop", "-w", "--capacity", "4", "--", "--verbose"])
            .output()
            .unwrap();
        assert_eq!(
            stdout(&out).trim(),
            format!(
                "LAUNCHED config={} store=unset args=remote-control --name laptop --spawn worktree --capacity 4 --verbose",
                profile.display()
            ),
            "{}",
            stderr(&out)
        );
    }
    let out = with_fake_claude(&sb, &bin, &["rc", "1", "my", "laptop"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("cswap rc: error: unexpected argument: laptop"), "{}", stderr(&out));
    // The launch rules of `run`: an unmapped directory with the flag refuses.
    let out = with_fake_claude(&sb, &bin, &["rc", "-n", "laptop", "--require-session"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("which --require-session refuses"), "{}", stderr(&out));
    let help = with_fake_claude(&sb, &bin, &["remote-control", "--help"]).output().unwrap();
    assert!(stdout(&help).starts_with("usage: cswap remote-control [NUM|EMAIL] [NAME]"), "{}", stdout(&help));
}

#[cfg(unix)]
#[test]
fn login_refuses_an_input_that_cannot_carry_the_code() {
    let Fleet { sb, .. } = two_accounts("linux");
    let bin = install_fake_claude(&sb);
    let carol = Account::new("carol@example.com", "uuid-c");
    sb.server.set_profile("at-c1", &carol);
    let signing_in = |args: &[&str], stdin: Stdio| {
        with_fake_claude(&sb, &bin, args)
            .stdin(stdin)
            .env("FAKE_LOGIN_EMAIL", &carol.email)
            .env("FAKE_LOGIN_UUID", &carol.uuid)
            .env("FAKE_LOGIN_CREDS", credential("at-c1", "rt-c1", 3600))
            .output()
            .unwrap()
    };
    let out = signing_in(&["login"], Stdio::null());
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stdout(&out), "", "nothing is printed before the refusal");
    assert!(stderr(&out).contains("There is nowhere to paste the sign-in code"), "{}", stderr(&out));
    assert!(!sb.data().join("signin").exists());
    assert_eq!(sb.roster()["sequence"], json!([1, 2]));
    // A regular file cannot carry it either, even one that holds a code.
    let file = sb.path().join("code.txt");
    std::fs::write(&file, "the-code\n").unwrap();
    assert_eq!(signing_in(&["login"], Stdio::from(std::fs::File::open(&file).unwrap())).status.code(), Some(1));
    // The browser flow needs no pasted code.
    let out = signing_in(&["login", "--browser"], Stdio::null());
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("Added Account 3: carol@example.com"), "{}", stdout(&out));
}

#[cfg(unix)]
#[test]
fn login_replaces_an_idle_saved_login_and_keeps_only_the_one_in_use() {
    let Fleet { sb, a, b } = two_accounts("linux");
    let bin = install_fake_claude(&sb);
    // Signed in as alice, whose stored login is idle (and may be dead
    // without anyone knowing): the new sign-in is saved.
    sb.server.set_profile("at-a9", &a);
    let out = with_fake_claude(&sb, &bin, &["login"])
        .env("FAKE_LOGIN_EMAIL", &a.email)
        .env("FAKE_LOGIN_UUID", &a.uuid)
        .env("FAKE_LOGIN_CREDS", credential("at-a9", "rt-a9", 3600))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("Updated credentials for Account 1"), "{}", stdout(&out));
    assert!(stdout(&out).contains("A browser signs in the claude.ai account it already holds."), "{}", stdout(&out));
    assert!(!stdout(&out).contains("Claude Code now uses the new login."));
    assert!(sb.backup(1, &a.email).contains("rt-a9"));
    assert!(sb.live_credentials().contains("rt-b1"));
    assert_eq!(sb.roster()["activeAccountNumber"], 2);
    // Signed in as bob, the account Claude Code is using: kept.
    sb.server.set_profile("at-b9", &b);
    let out = with_fake_claude(&sb, &bin, &["login"])
        .env("FAKE_LOGIN_EMAIL", &b.email)
        .env("FAKE_LOGIN_UUID", &b.uuid)
        .env("FAKE_LOGIN_ORG", &b.org_uuid)
        .env("FAKE_LOGIN_ORG_NAME", &b.org_name)
        .env("FAKE_LOGIN_CREDS", credential("at-b9", "rt-b9", 3600))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains(
            "is Account 2, the account Claude Code is using. Its login was kept and the new sign-in was not saved."
        ),
        "{}",
        stdout(&out)
    );
    assert!(stdout(&out).contains("To replace its login with a new sign-in: cswap login 2"));
    assert!(sb.backup(2, &b.email).contains("rt-b1"));
    assert!(sb.live_credentials().contains("rt-b1"));
}

#[cfg(unix)]
#[test]
fn a_backup_write_that_keeps_the_login_leaves_the_session_profile_signed_in() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    let bin = install_fake_claude(&sb);
    with_fake_claude(&sb, &bin, &["run", "1"]).output().unwrap();
    let seed = sb.data().join("sessions/1-alice_example.com/.credentials.json");
    assert!(std::fs::read_to_string(&seed).unwrap().contains("rt-a1"));
    sb.ok(&["switch", "1"]);
    // Claude Code renewed the access token; the refresh token stayed.
    sb.set_live_credentials(&credential("at-a9", "rt-a1", 7200));
    sb.ok(&["switch", "2"]);
    assert!(sb.backup(1, &a.email).contains("at-a9"));
    assert!(seed.exists(), "the profile's login must survive a write on the same refresh token");

    // A write that moves the backup to another login does invalidate it.
    sb.ok(&["switch", "1"]);
    sb.set_live_credentials(&with_ids(&credential("at-a8", "rt-a8", 9000), &a));
    sb.ok(&["switch", "2"]);
    assert!(sb.backup(1, &a.email).contains("rt-a8"));
    assert!(!seed.exists(), "a profile on a superseded login must be re-seeded");
}

#[cfg(unix)]
#[test]
fn a_backup_that_catches_up_with_the_profile_clears_its_stale_mark() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    let bin = install_fake_claude(&sb);
    with_fake_claude(&sb, &bin, &["run", "1"]).output().unwrap();
    let sessions = sb.data().join("sessions");
    let seed = sessions.join("1-alice_example.com/.credentials.json");
    // The session renewed its login inside the profile and was marked stale
    // earlier; now the same login arrives in the backup.
    let renewed = with_ids(&credential("at-a8", "rt-a8", 9000), &a);
    std::fs::write(&seed, &renewed).unwrap();
    let marker = sessions.join(".1-alice_example.com.cswap-stale-credentials");
    std::fs::write(&marker, "").unwrap();
    sb.ok(&["switch", "1"]);
    sb.set_live_credentials(&renewed);
    sb.ok(&["switch", "2"]);
    assert!(sb.backup(1, &a.email).contains("rt-a8"));
    assert!(seed.exists());
    assert!(!marker.exists());
}

// -- small things -----------------------------------------------------------------------

#[test]
fn add_token_refuses_a_browser_session_key() {
    let Fleet { sb, .. } = two_accounts("linux");
    let out = sb.run(&["add-token", "sk-ant-sid01-not-a-real-key", "--slot", "1"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("This is a claude.ai session key (sk-ant-sid...)"), "{err}");
    assert!(!err.contains("not-a-real-key"), "the token must never be echoed");
    assert_eq!(sb.roster()["sequence"], json!([1, 2]));
    assert_eq!(sb.roster()["accounts"]["1"]["email"], "alice@example.com");
}

#[cfg(unix)]
#[test]
fn the_log_is_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let Fleet { sb, .. } = two_accounts("linux");
    let log = sb.data().join("claude-swap.log");
    // An older version left it readable by others.
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
    sb.ok(&["switch", "1"]);
    assert_eq!(std::fs::metadata(&log).unwrap().permissions().mode() & 0o777, 0o600);
}

#[cfg(unix)]
#[test]
fn the_account_dialog_setting_edits_claude_codes_settings_and_nothing_else_in_them() {
    use std::os::unix::fs::PermissionsExt;
    let Fleet { sb, .. } = two_accounts("linux");
    let claude_settings = sb.home().join(".claude/settings.json");
    // Another setting never creates the file.
    sb.ok(&["config", "set", "autoswitch.cooldownSeconds", "120"]);
    assert!(!claude_settings.exists());

    std::fs::write(&claude_settings, "{\n  \"model\": \"opus\",\n  \"env\": {\"FOO\": \"bär\"},\n  \"zeta\": 1\n}\n")
        .unwrap();
    std::fs::set_permissions(&claude_settings, std::fs::Permissions::from_mode(0o640)).unwrap();
    let out = sb.run(&["config", "set", "claude.disableAccountDialog", "true"]);
    assert_eq!(stdout(&out).trim(), "claude.disableAccountDialog = true", "{}", stderr(&out));
    assert!(
        stderr(&out).contains("Set CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG=1 in ~/.claude/settings.json."),
        "{}",
        stderr(&out)
    );
    assert_eq!(
        std::fs::read_to_string(&claude_settings).unwrap(),
        "{\n  \"model\": \"opus\",\n  \"env\": {\n    \"FOO\": \"bär\",\n    \"CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG\": \"1\"\n  },\n  \"zeta\": 1\n}\n"
    );
    assert_eq!(std::fs::metadata(&claude_settings).unwrap().permissions().mode() & 0o777, 0o640);
    // Already set: nothing to write, nothing to say.
    let again = sb.run(&["config", "set", "claude.disableAccountDialog", "true"]);
    assert_eq!(stderr(&again), "");

    let out = sb.run(&["config", "set", "claude.disableAccountDialog", "false"]);
    assert!(stderr(&out).contains("Removed CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG from ~/.claude/settings.json."));
    let doc: Value = serde_json::from_slice(&std::fs::read(&claude_settings).unwrap()).unwrap();
    assert_eq!(doc, json!({"model": "opus", "env": {"FOO": "bär"}, "zeta": 1}));

    // A file that cannot be edited: the setting goes back, the file stays.
    std::fs::write(&claude_settings, "{ not json").unwrap();
    let out = sb.run(&["config", "set", "claude.disableAccountDialog", "true"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stdout(&out), "");
    assert!(stderr(&out).contains("is not valid JSON"), "{}", stderr(&out));
    assert_eq!(std::fs::read_to_string(&claude_settings).unwrap(), "{ not json");
    assert_eq!(sb.ok(&["config", "get", "claude.disableAccountDialog"]).trim(), "false");

    // A variable added by hand survives the unset of a key that was false.
    std::fs::write(&claude_settings, "{\"env\": {\"CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG\": \"1\"}}").unwrap();
    sb.ok(&["config", "unset", "claude.disableAccountDialog"]);
    assert!(std::fs::read_to_string(&claude_settings).unwrap().contains("CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG"));
}
