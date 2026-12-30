//! End-to-end tests: the real binary, driven inside a sandbox.

mod common;

use common::*;
use serde_json::{json, Value};

// -- basics ---------------------------------------------------------------------

#[test]
fn version_help_and_usage_errors() {
    let sb = Sandbox::new("linux");
    assert_eq!(sb.ok(&["--version"]).trim(), concat!("cswap ", env!("CARGO_PKG_VERSION")));
    assert!(sb.ok(&["help"]).contains("Multi-Account Switcher for Claude Code"));
    let out = sb.run(&["frobnicate"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("unknown command"));
    // No terminal attached: bare cswap is a usage error, not a dashboard.
    assert_eq!(sb.run(&[]).status.code(), Some(2));
}

#[test]
fn upgrade_points_at_each_install_channel() {
    let sb = Sandbox::new("linux");
    let out = sb.ok(&["upgrade"]);
    assert!(out.contains("uv tool upgrade cswap-rust"), "{out}");
    assert!(out.contains("cargo install cswap --force"), "{out}");
}

#[test]
fn nothing_managed_yet() {
    let sb = Sandbox::new("linux");
    assert_eq!(sb.json(&["list", "--json"]), json!({"schemaVersion": 1, "activeAccountNumber": null, "accounts": []}));
    assert_eq!(sb.json(&["status", "--json"]), json!({"schemaVersion": 1, "active": null}));
    let out = sb.run(&["switch", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    let envelope: Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(envelope["error"]["type"], "ConfigError");
    assert_eq!(envelope["error"]["message"], "No accounts are managed yet");
    // A no-op command must not create the data directory.
    assert!(!sb.data().exists());
}

// -- add / list / status ----------------------------------------------------------

fn add_list_status(platform: &'static str) {
    let Fleet { sb, a, b } = two_accounts(platform);
    let roster = sb.roster();
    assert_eq!(roster["activeAccountNumber"], 2);
    assert_eq!(roster["sequence"], json!([1, 2]));
    assert_eq!(roster["accounts"]["1"]["email"], a.email);
    assert_eq!(roster["accounts"]["1"]["uuid"], "uuid-a");
    assert_eq!(roster["accounts"]["2"]["organizationUuid"], "org-b");
    assert_eq!(roster["accounts"]["2"]["organizationName"], "Acme");
    // Stored where the Python tool stores them.
    assert!(sb.backup(1, &a.email).contains("rt-a1"));
    assert!(sb.backup(2, &b.email).contains("rt-b1"));
    assert!(sb.data().join(format!("configs/.claude-config-1-{}.json", a.email)).exists());
    if platform == "linux" {
        assert!(sb.data().join(format!("credentials/.creds-1-{}.enc", a.email)).exists());
    } else {
        // On macOS nothing secret is written to disk.
        assert!(!sb.data().join(format!("credentials/.creds-1-{}.enc", a.email)).exists());
    }

    let list = sb.json(&["list", "--json"]);
    assert_eq!(list["activeAccountNumber"], 2);
    let accounts = list["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 2);
    assert_eq!(accounts[0]["active"], false);
    assert_eq!(accounts[1]["active"], true);
    assert_eq!(accounts[1]["isOrganization"], true);
    for row in accounts {
        assert_eq!(row["usageStatus"], "ok", "{row}");
        assert_eq!(row["usage"]["fiveHour"]["pct"].as_f64(), Some(20.0));
        assert_eq!(row["usage"]["sevenDay"]["pct"].as_f64(), Some(10.0));
        assert_eq!(row["plan"]["label"], "Max 5x");
    }

    let status = sb.json(&["status", "--json"]);
    assert_eq!(status["active"]["number"], 2);
    assert_eq!(status["active"]["managed"], true);
    assert_eq!(status["totalManagedAccounts"], 2);

    let human = sb.ok(&["list"]);
    assert!(human.contains("Accounts:"));
    assert!(human.contains(&format!("  1: {}", a.email)));
    assert!(human.contains(&format!("  2: {} (active) · Max 5x", b.email)));
    assert!(human.contains("5h:  20%   resets"));
    assert!(sb.ok(&["status"]).contains(&format!("Status: Account-2 ({})", b.email)));
}

#[test]
fn add_list_status_file_backend() {
    add_list_status("linux");
}

#[test]
fn add_list_status_keychain_backend() {
    add_list_status("macos");
}

#[test]
fn usage_is_cached_between_invocations() {
    let Fleet { sb, .. } = two_accounts("linux");
    sb.ok(&["list", "--json"]);
    let first = sb.server.count("GET usage");
    assert_eq!(first, 2);
    // A second look moments later costs no requests at all.
    sb.ok(&["list", "--json"]);
    sb.ok(&["status", "--json"]);
    assert_eq!(sb.server.count("GET usage"), first);
}

#[test]
fn adding_the_same_account_again_refreshes_it_in_place() {
    let Fleet { sb, b, .. } = two_accounts("linux");
    sb.server.set_profile("at-b2", &b);
    sb.set_live_credentials(&credential("at-b2", "rt-b2", 3600));
    assert!(sb.ok(&["add"]).contains("Updated credentials for Account 2"));
    assert!(sb.backup(2, &b.email).contains("rt-b2"));
    assert_eq!(sb.roster()["sequence"], json!([1, 2]));
}

#[test]
fn add_refuses_a_credential_that_belongs_to_another_account() {
    let sb = Sandbox::new("linux");
    let a = Account::new("alice@example.com", "uuid-a");
    let stranger = Account::new("mallory@example.com", "uuid-m");
    // The config names Alice, but the stored token resolves to someone else.
    sb.server.set_profile("at-m", &stranger);
    sb.login_as(&a, &credential("at-m", "rt-m", 3600));
    let out = sb.run(&["add"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("does not belong to alice@example.com"), "{}", stderr(&out));
    assert!(!sb.data().join("sequence.json").exists() || sb.roster()["accounts"].as_object().unwrap().is_empty());
}

#[test]
fn add_refuses_wiped_tokens_and_api_keys() {
    let sb = Sandbox::new("linux");
    let a = Account::new("alice@example.com", "uuid-a");
    sb.login_as(&a, &json!({"claudeAiOauth": {"accessToken": "", "refreshToken": ""}}).to_string());
    assert!(stderr(&sb.run(&["add"])).contains("has no access or refresh token"));
    sb.set_live_credentials("sk-ant-api03-livekey");
    assert!(stderr(&sb.run(&["add"])).contains("Active login is an API-key account"));
}

// -- switch -----------------------------------------------------------------------

fn switch_round_trip(platform: &'static str) {
    let Fleet { sb, a, b } = two_accounts(platform);
    // Claude Code rotated B's access token since it was added: same lineage.
    sb.set_live_credentials(&credential("at-b2", "rt-b1", 7200));

    let result = sb.json(&["switch", "--json"]);
    assert_eq!(result["switched"], true);
    assert_eq!(result["strategy"], "rotation");
    assert_eq!(result["reason"], "switched");
    assert_eq!(result["from"], json!({"number": 2, "email": b.email}));
    assert_eq!(result["to"], json!({"number": 1, "email": a.email}));

    // The live login is now A's...
    assert!(sb.live_credentials().contains("rt-a1"));
    let config = sb.live_config();
    assert_eq!(config["oauthAccount"]["emailAddress"], a.email);
    assert_eq!(config["oauthAccount"]["accountUuid"], "uuid-a");
    // ...the rest of ~/.claude.json was left alone...
    assert_eq!(config["numStartups"], 7);
    assert!(config["projects"]["/work"].is_object());
    // ...B's backup captured what Claude Code had rotated...
    assert!(sb.backup(2, &b.email).contains("at-b2"));
    // ...and the roster follows.
    assert_eq!(sb.roster()["activeAccountNumber"], 1);
    assert_eq!(sb.json(&["status", "--json"])["active"]["number"], 1);

    // Back again by explicit target, by email.
    let result = sb.json(&["switch", &b.email, "--json"]);
    assert_eq!(result["strategy"], "direct");
    assert_eq!(result["to"]["number"], 2);
    assert!(sb.live_credentials().contains("rt-b1"));
    assert_eq!(sb.live_config()["oauthAccount"]["organizationName"], "Acme");

    // Switching to where you already are changes nothing.
    let noop = sb.json(&["switch", "2", "--json"]);
    assert_eq!(noop["switched"], false);
    assert_eq!(noop["reason"], "already-active");
}

#[test]
fn switch_round_trip_file_backend() {
    switch_round_trip("linux");
}

#[test]
fn switch_round_trip_keychain_backend() {
    switch_round_trip("macos");
}

#[test]
fn human_switch_output() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    let out = sb.ok(&["switch"]);
    assert!(out.contains(&format!("Switched to Account-1 ({})", a.email)), "{out}");
    assert!(out.contains("New account is active on your next message"));
    assert!(sb.ok(&["switch", "1"]).contains("Already on Account-1"));
}

#[test]
fn switch_keeps_machine_shared_mcp_state_and_account_bound_state_apart() {
    let Fleet { sb, b, .. } = two_accounts("linux");
    // The live login (B) carries MCP sign-ins and a device token.
    let mut live: Value = serde_json::from_str(&credential("at-b1", "rt-b1", 3600)).unwrap();
    live["mcpOAuth"] = json!({"github": {"token": "live-mcp"}});
    live["trustedDeviceToken"] = json!("device-b");
    sb.set_live_credentials(&live.to_string());
    sb.ok(&["switch", "1"]);
    let now_live: Value = serde_json::from_str(&sb.live_credentials()).unwrap();
    assert_eq!(now_live["claudeAiOauth"]["refreshToken"], "rt-a1");
    // MCP sign-ins belong to the machine and follow the live store.
    assert_eq!(now_live["mcpOAuth"]["github"]["token"], "live-mcp");
    // The device token belongs to B and must not leak onto A.
    assert!(now_live.get("trustedDeviceToken").is_none());
    let stored_b: Value = serde_json::from_str(&sb.backup(2, &b.email)).unwrap();
    assert_eq!(stored_b["trustedDeviceToken"], "device-b");
}

#[test]
fn a_foreign_live_credential_is_never_written_into_the_outgoing_slot() {
    let Fleet { sb, a, b } = two_accounts("linux");
    // The config says B, but something replaced the live credential with a
    // login that resolves to an account cswap does not manage.
    let stranger = Account::new("mallory@example.com", "uuid-m");
    sb.server.set_profile("at-m", &stranger);
    sb.set_live_credentials(&credential("at-m", "rt-m", 3600));
    let result = sb.json(&["switch", "1", "--json"]);
    assert_eq!(result["switched"], true);
    assert!(result["warnings"][0].as_str().unwrap().contains("does not match a managed account"));
    // B's backup still holds B's own refresh token...
    assert!(sb.backup(2, &b.email).contains("rt-b1"));
    assert!(!sb.backup(2, &b.email).contains("rt-m"));
    // ...the stranger's login was preserved, not destroyed...
    let unclaimed = sb.ok(&["unclaimed"]);
    assert!(unclaimed.contains("slot 2  alien"), "{unclaimed}");
    // ...and the switch still landed.
    assert!(sb.live_credentials().contains("rt-a1"));
    assert_eq!(sb.live_config()["oauthAccount"]["emailAddress"], a.email);
}

#[test]
fn a_fully_rotated_credential_is_resynced_when_the_api_confirms_ownership() {
    let Fleet { sb, b, .. } = two_accounts("linux");
    // Claude Code rotated B's refresh token too: a lineage cswap has not seen.
    sb.server.set_profile("at-b9", &b);
    sb.set_live_credentials(&credential("at-b9", "rt-b9", 3600));
    let result = sb.json(&["switch", "1", "--json"]);
    assert_eq!(result["warnings"], json!([]));
    assert!(sb.backup(2, &b.email).contains("rt-b9"));
    assert!(sb.ok(&["unclaimed"]).contains("No unclaimed credential entries"));
}

#[test]
fn wiped_live_tokens_do_not_destroy_the_stored_backup() {
    let Fleet { sb, b, .. } = two_accounts("linux");
    sb.set_live_credentials(
        &json!({"claudeAiOauth": {"accessToken": "", "refreshToken": "", "scopes": []}}).to_string(),
    );
    let result = sb.json(&["switch", "1", "--json"]);
    assert!(result["warnings"][0].as_str().unwrap().contains("tokens were wiped"));
    assert!(sb.backup(2, &b.email).contains("rt-b1"));
}

#[test]
fn a_switch_that_cannot_complete_rolls_back() {
    let Fleet { sb, a, b } = two_accounts("linux");
    // Account 1 loses its config backup: the switch must fail cleanly.
    std::fs::remove_file(sb.data().join(format!("configs/.claude-config-1-{}.json", a.email))).unwrap();
    let before_creds = sb.live_credentials();
    let before_config = sb.live_config();
    let out = sb.run(&["switch", "1"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("no stored config backup"), "{}", stderr(&out));
    assert_eq!(sb.live_credentials(), before_creds);
    assert_eq!(sb.live_config(), before_config);
    assert_eq!(sb.roster()["activeAccountNumber"], 2);
    assert_eq!(sb.live_config()["oauthAccount"]["emailAddress"], b.email);
}

#[test]
fn a_torn_claude_json_is_never_overwritten_unread() {
    let Fleet { sb, .. } = two_accounts("linux");
    // A crash mid-write leaves a valid prefix. Identity cannot be read, so
    // this takes the direct-activation path.
    std::fs::write(sb.config_path(), "{\"numStartups\": 7, \"projects\": {").unwrap();
    let out = sb.ok(&["switch", "1"]);
    assert!(out.contains("Activated Account-1"), "{out}");
    let salvaged: Vec<_> = std::fs::read_dir(sb.home())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".claude.json.unreadable-"))
        .collect();
    assert_eq!(salvaged.len(), 1, "the unreadable config must be kept aside");
    assert_eq!(std::fs::read_to_string(salvaged[0].path()).unwrap(), "{\"numStartups\": 7, \"projects\": {");
    assert_eq!(sb.live_config()["oauthAccount"]["emailAddress"], "alice@example.com");
}

#[test]
fn switch_strategies_follow_usage() {
    let Fleet { sb, .. } = two_accounts("linux");
    // Active account 2 is busy; account 1 has room.
    sb.server.set_usage("at-b1", 80.0, 40.0);
    sb.server.set_usage("at-a1", 5.0, 5.0);
    let best = sb.json(&["switch", "--strategy", "best", "--json"]);
    assert_eq!(best["strategy"], "best");
    assert_eq!(best["to"]["number"], 1);
    // Now on the better account: `best` stays put.
    let stay = sb.json(&["switch", "--strategy", "best", "--json"]);
    assert_eq!(stay["switched"], false);
    assert_eq!(stay["reason"], "already-best");
}

#[test]
fn next_available_skips_exhausted_accounts() {
    let Fleet { sb, .. } = two_accounts("linux");
    sb.ok(&["config", "set", "autoswitch.model", "all"]);
    sb.server.set_usage("at-a1", 100.0, 40.0);
    let result = sb.json(&["switch", "--strategy", "next-available", "--json"]);
    assert_eq!(result["switched"], false);
    assert_eq!(result["reason"], "candidates-exhausted");
    // With model limits enabled, the skip names what binds.
    assert!(result["warnings"][0].as_str().unwrap().contains("Skipped Account-1 (at 5h limit)"), "{result}");
    assert_eq!(result["models"], json!(["all"]));
    assert_eq!(result["modelSource"], "autoswitch.model");
    // With model limits switched off the generic wording returns.
    let plain = sb.json(&["switch", "--strategy", "next-available", "--model", "none", "--json"]);
    assert!(plain["warnings"][0].as_str().unwrap().contains("Skipped Account-1 (at 5h/7d limit)"), "{plain}");
    assert!(plain.get("models").is_none());
}

#[test]
fn disabled_accounts_are_skipped_by_rotation_but_remain_explicit_targets() {
    let Fleet { sb, .. } = two_accounts("linux");
    assert!(sb.ok(&["disable", "1"]).contains("Disabled Account-1"));
    let rotate = sb.json(&["switch", "--json"]);
    assert_eq!(rotate["switched"], false);
    assert_eq!(rotate["reason"], "no-valid-target");
    assert_eq!(sb.json(&["switch", "1", "--json"])["switched"], true);
    assert!(sb.ok(&["enable", "1"]).contains("Enabled Account-1"));
    assert!(sb.roster()["accounts"]["1"].get("disabled").is_none());
}

#[test]
fn fresh_machine_activates_from_stored_backups() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    // Simulate a machine with imported accounts but no Claude Code login.
    std::fs::remove_file(sb.config_path()).unwrap();
    std::fs::remove_file(sb.home().join(".claude/.credentials.json")).unwrap();
    let result = sb.json(&["switch", "1", "--json"]);
    assert_eq!(result["from"], Value::Null);
    assert_eq!(result["to"]["number"], 1);
    assert!(sb.live_credentials().contains("rt-a1"));
    assert_eq!(sb.live_config()["oauthAccount"]["emailAddress"], a.email);
}

// -- token refresh ------------------------------------------------------------------

#[test]
fn an_expired_inactive_token_is_refreshed_once_and_the_successor_stored() {
    let sb = Sandbox::new("linux");
    let a = Account::new("alice@example.com", "uuid-a");
    let b = Account::new("bob@example.com", "uuid-b");
    sb.server.set_profile("at-a1", &a);
    sb.login_as(&a, &credential("at-a1", "rt-a1", -60)); // already expired when added
    sb.ok(&["add"]);
    sb.server.set_profile("at-b1", &b);
    sb.server.set_usage("at-b1", 30.0, 30.0);
    sb.login_as(&b, &credential("at-b1", "rt-b1", 3600));
    sb.ok(&["add"]);

    sb.server.set_refresh("rt-a1", "at-a2", "rt-a2");
    sb.server.set_usage("at-a2", 12.0, 3.0);
    let list = sb.json(&["list", "--json"]);
    assert_eq!(list["accounts"][0]["usageStatus"], "ok", "{}", list["accounts"][0]);
    assert_eq!(list["accounts"][0]["usage"]["fiveHour"]["pct"].as_f64(), Some(12.0));
    assert_eq!(sb.server.count("POST token rt-a1"), 1);
    // The rotated pair replaced the spent one, and the spent one is retained.
    let stored = sb.backup(1, &a.email);
    assert!(stored.contains("at-a2") && stored.contains("rt-a2"));
    assert!(sb.data().join(format!("credentials/.creds-1-{}.enc.prev", a.email)).exists());
    // The live login was never touched.
    assert!(sb.live_credentials().contains("rt-b1"));
}

#[test]
fn a_dead_refresh_token_quarantines_the_slot_without_retrying() {
    let sb = Sandbox::new("linux");
    let a = Account::new("alice@example.com", "uuid-a");
    let b = Account::new("bob@example.com", "uuid-b");
    sb.server.set_profile("at-a1", &a);
    sb.login_as(&a, &credential("at-a1", "rt-a1", -60));
    sb.ok(&["add"]);
    sb.server.set_profile("at-b1", &b);
    sb.server.set_usage("at-b1", 30.0, 30.0);
    sb.login_as(&b, &credential("at-b1", "rt-b1", 3600));
    sb.ok(&["add"]);

    sb.server.set_refresh_dead("rt-a1");
    let list = sb.json(&["list", "--json"]);
    assert_eq!(list["accounts"][0]["usageStatus"], "relogin_required");
    assert!(sb.ok(&["list"]).contains("re-login needed — refresh token dead; run: cswap login 1"));
    sb.ok(&["list", "--json"]);
    // One POST, ever: a dead grant is not retried.
    assert_eq!(sb.server.count("POST token"), 1);
    // Rotation will not land on it either way, and the backup is untouched.
    assert!(sb.backup(1, &a.email).contains("rt-a1"));
}

#[test]
fn the_live_login_is_never_refreshed_out_from_under_claude_code() {
    let Fleet { sb, a, b } = two_accounts("linux");
    // Slot 1's stored backup is the very login Claude Code is using now
    // (the config drifted to B). Spending that grant would log the user out.
    sb.set_live_credentials(&credential("at-a1", "rt-a1", 3600));
    // Make slot 1's stored copy look expired so a refresh would be wanted.
    let expired = credential("at-a1", "rt-a1", -60);
    use base64::Engine;
    std::fs::write(
        sb.data().join(format!("credentials/.creds-1-{}.enc", a.email)),
        base64::engine::general_purpose::STANDARD.encode(expired),
    )
    .unwrap();
    sb.server.set_refresh("rt-a1", "at-a2", "rt-a2");
    sb.ok(&["list", "--json"]);
    assert_eq!(sb.server.count("POST token"), 0, "{:?}", sb.server.log());
    let _ = b;
}

#[test]
fn a_rate_limited_usage_read_backs_off_and_keeps_the_last_reading() {
    let Fleet { sb, .. } = two_accounts("linux");
    sb.ok(&["list", "--json"]);
    // Age the cache so both accounts are due, then rate-limit account 1.
    let cache = sb.data().join("cache/usage.json");
    let mut doc: Value = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
    for row in doc["accounts"].as_object_mut().unwrap().values_mut() {
        row["fetchedAt"] = json!(now() as f64 - 400.0);
        row["nextPollAt"] = json!(now() as f64 - 10.0);
    }
    std::fs::write(&cache, doc.to_string()).unwrap();
    sb.server.set_usage_error("at-a1", 429, Some("120"));
    sb.server.clear_log();
    let list = sb.json(&["list", "--json"]);
    // The last-known numbers are still served while the read is failing.
    assert_eq!(list["accounts"][0]["usageStatus"], "ok");
    assert_eq!(list["accounts"][0]["usage"]["fiveHour"]["pct"].as_f64(), Some(20.0));
    let human = sb.ok(&["list"]);
    assert!(human.contains("(http-429)"), "{human}");
    // Inside the backoff nothing is sent for that account.
    assert_eq!(sb.server.count("GET usage at-a1"), 1);
}

// -- account management ---------------------------------------------------------------

#[test]
fn aliases_thresholds_and_priorities() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    assert!(sb.ok(&["alias", "1", "Work"]).contains("Set alias 'work' for Account 1"));
    assert_eq!(sb.roster()["accounts"]["1"]["alias"], "work");
    assert!(sb.ok(&["alias"]).contains(&format!("  1: work ({})", a.email)));
    // An alias works anywhere a number or email does.
    assert_eq!(sb.json(&["switch", "work", "--json"])["to"]["number"], 1);
    let out = sb.run(&["alias", "2", "work"]);
    assert!(stderr(&out).contains("Alias 'work' is already used by account 1"));
    assert!(stderr(&sb.run(&["alias", "2", "123"])).contains("cannot be purely numeric"));
    sb.ok(&["alias", "1", "--unset"]);
    assert!(sb.roster()["accounts"]["1"].get("alias").is_none());

    assert!(sb.ok(&["threshold", "2", "85"]).contains("threshold to 85%"));
    assert_eq!(sb.roster()["accounts"]["2"]["threshold"].as_f64(), Some(85.0));
    assert_eq!(sb.json(&["list", "--json"])["accounts"][1]["threshold"].as_f64(), Some(85.0));
    assert!(stderr(&sb.run(&["threshold", "2", "150"])).contains("threshold must be between 40 and 99.9, got 150"));
    assert!(sb.ok(&["threshold"]).contains("Account-2  85%"));
    sb.ok(&["threshold", "2", "--unset"]);
    assert!(sb.roster()["accounts"]["2"].get("threshold").is_none());

    assert!(sb.ok(&["priority", "1", "100"]).contains("priority: 100"));
    assert_eq!(sb.roster()["accounts"]["1"]["priority"], 100);
    assert!(stderr(&sb.run(&["priority", "1", "5000"])).contains("priority must be an integer between 0 and 1000"));
    assert_eq!(sb.run(&["alias", "1"]).status.code(), Some(2));
}

#[test]
fn swap_and_move_renumber_accounts_with_their_credentials() {
    let Fleet { sb, a, b } = two_accounts("linux");
    assert!(sb.ok(&["swap", "1", "2"]).contains("Swapped Account 1 and Account 2"));
    let roster = sb.roster();
    assert_eq!(roster["accounts"]["1"]["email"], b.email);
    assert_eq!(roster["accounts"]["2"]["email"], a.email);
    // B was active in slot 2 and is still the active account, now in slot 1.
    assert_eq!(roster["activeAccountNumber"], 1);
    assert!(sb.backup(1, &b.email).contains("rt-b1"));
    assert!(sb.backup(2, &a.email).contains("rt-a1"));
    assert!(sb.backup(1, &a.email).is_empty());
    assert_eq!(sb.json(&["status", "--json"])["active"]["number"], 1);

    assert!(sb.ok(&["move", "2", "5"]).contains(&format!("Moved {} to slot 5", a.email)));
    let roster = sb.roster();
    assert_eq!(roster["sequence"], json!([1, 5]));
    assert!(sb.backup(5, &a.email).contains("rt-a1"));
    assert!(sb.backup(2, &a.email).is_empty());
    // And the moved account still switches.
    assert_eq!(sb.json(&["switch", "5", "--json"])["switched"], true);
    assert!(sb.live_credentials().contains("rt-a1"));
    assert!(stderr(&sb.run(&["swap", "1", "1"])).contains("Cannot swap an account with itself"));
    assert!(stderr(&sb.run(&["move", "1", "500"])).contains("out of range"));
}

#[test]
fn remove_deletes_everything_stored_for_the_account() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    // Without a terminal the confirmation cannot be answered: nothing happens.
    assert!(sb.ok(&["remove", "1"]).contains("Cancelled"));
    assert_eq!(sb.roster()["sequence"], json!([1, 2]));
    assert!(sb.ok(&["remove", "1", "--yes"]).contains(&format!("Removed Account-1 ({})", a.email)));
    assert_eq!(sb.roster()["sequence"], json!([2]));
    assert!(sb.backup(1, &a.email).is_empty());
    assert!(!sb.data().join(format!("configs/.claude-config-1-{}.json", a.email)).exists());
    assert!(stderr(&sb.run(&["remove", "9", "--yes"])).contains("Account-9 does not exist"));
}

#[test]
fn add_token_registers_setup_tokens_and_api_keys() {
    let Fleet { sb, .. } = two_accounts("linux");
    assert!(sb.ok(&["add-token", "sk-ant-oat01-setup"]).contains("Added Account 3: setup-token-3@token.local"));
    assert!(sb.ok(&["add-token", "sk-ant-api03-key", "--email", "ci@example.com"]).contains("(from API key)"));
    let roster = sb.roster();
    assert!(roster["accounts"]["3"].get("kind").is_none());
    assert_eq!(roster["accounts"]["4"]["kind"], "api_key");
    let setup: Value = serde_json::from_str(&sb.backup(3, "setup-token-3@token.local")).unwrap();
    assert_eq!(setup, json!({"claudeAiOauth": {"accessToken": "sk-ant-oat01-setup", "scopes": ["user:inference"]}}));
    assert_eq!(sb.backup(4, "ci@example.com"), "sk-ant-api03-key");
    let list = sb.json(&["list", "--json"]);
    assert_eq!(list["accounts"][3]["usageStatus"], "api_key");

    // Activating an API key clears the OAuth login and records the key.
    sb.ok(&["switch", "4"]);
    let config = sb.live_config();
    assert_eq!(config["primaryApiKey"], "sk-ant-api03-key");
    assert_eq!(config["customApiKeyResponses"]["approved"], json!(["sk-ant-api03-key"]));
    assert!(sb.live_credentials().is_empty());
    // And switching back to an OAuth account clears the key again.
    sb.ok(&["switch", "1"]);
    assert!(sb.live_config().get("primaryApiKey").is_none());
    assert!(sb.live_credentials().contains("rt-a1"));
}

#[test]
fn export_and_import_round_trip_between_machines() {
    let Fleet { sb, a, b } = two_accounts("linux");
    sb.ok(&["alias", "1", "work"]);
    let file = sb.path().join("backup.cswap");
    let out = sb.run(&["export", file.to_str().unwrap()]);
    assert!(stderr(&out).contains("Exported 2 account(s)"));
    let doc: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(doc["version"], 1);
    assert_eq!(doc["accounts"][0]["alias"], "work");
    // The slim export carries only the login and the identity.
    assert_eq!(doc["accounts"][1]["config"].as_object().unwrap().len(), 1);
    assert_eq!(doc["accounts"][1]["credentials"].as_object().unwrap().len(), 1);

    // A second, empty machine (here on the other storage backend).
    let other = Sandbox::new("macos");
    let out = other.run(&["import", file.to_str().unwrap()]);
    assert!(stderr(&out).contains("Done: 2 imported, 0 overwritten, 0 skipped"), "{}", stderr(&out));
    let roster = other.roster();
    assert_eq!(roster["accounts"]["1"]["alias"], "work");
    assert_eq!(roster["activeAccountNumber"], 2);
    assert!(other.backup(1, &a.email).contains("rt-a1"));
    // With no Claude Code login yet, a bare switch activates the imported one.
    other.ok(&["switch"]);
    assert!(other.live_credentials().contains("rt-b1"));
    assert_eq!(other.live_config()["oauthAccount"]["emailAddress"], b.email);
    // Importing again skips what exists unless forced.
    assert!(stderr(&other.run(&["import", file.to_str().unwrap()])).contains("0 imported, 0 overwritten, 2 skipped"));
    assert!(stderr(&other.run(&["import", file.to_str().unwrap(), "--force"])).contains("2 overwritten"));
}

#[test]
fn export_to_stdout_is_only_the_document() {
    let Fleet { sb, .. } = two_accounts("linux");
    let doc: Value = serde_json::from_str(&sb.ok(&["export", "-", "--account", "2"])).unwrap();
    assert_eq!(doc["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(doc["accounts"][0]["number"], 2);
}

#[test]
fn config_reads_and_writes_settings() {
    let sb = Sandbox::new("linux");
    assert_eq!(sb.ok(&["config", "get", "autoswitch.threshold"]).trim(), "90");
    assert_eq!(sb.ok(&["config", "get", "autoswitch.strategy"]).trim(), "best");
    assert_eq!(sb.ok(&["config", "get", "autoswitch.model"]).trim(), "(none)");
    assert_eq!(sb.ok(&["config", "set", "autoswitch.threshold", "80"]).trim(), "autoswitch.threshold = 80");
    assert_eq!(sb.json(&["config", "--json", "get", "autoswitch.threshold"])["value"].as_f64(), Some(80.0));
    let listing = sb.ok(&["config"]);
    assert!(listing.contains("autoswitch.threshold                 80"), "{listing}");
    assert!(listing.contains("autoswitch.strategy                  best    (default)"), "{listing}");
    let out = sb.run(&["config", "set", "autoswitch.threshold", "150"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("autoswitch.threshold must be between 40 and 99.9"));
    assert!(sb.ok(&["config", "unset", "autoswitch.threshold"]).contains("unset (default: 90)"));
    assert!(sb.ok(&["config", "path"]).trim().ends_with("settings.json"));
}

#[test]
fn directory_mappings() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    let work = sb.home().join("work/client");
    std::fs::create_dir_all(work.join("src")).unwrap();
    let mapped = sb.ok(&["map", "1", work.to_str().unwrap()]);
    assert!(mapped.contains(&format!("→ Account-1 ({})", a.email)), "{mapped}");
    assert!(sb.ok(&["map"]).contains(&format!("1: {}", a.email)));
    let doc: Value = serde_json::from_slice(&std::fs::read(sb.data().join("mappings.json")).unwrap()).unwrap();
    assert_eq!(doc["mappings"].as_object().unwrap().len(), 1);
    // Removing the account cleans its mappings up.
    assert!(sb.ok(&["remove", "1", "--yes"]).contains("Removed 1 directory mapping(s)"));
    assert!(sb.ok(&["map"]).contains("No directory mappings yet."));
}

#[test]
fn purge_removes_cswap_data_and_leaves_the_claude_login_alone() {
    let Fleet { sb, b, .. } = two_accounts("macos");
    assert!(sb.ok(&["purge"]).contains("Cancelled"));
    assert!(sb.data().exists());
    let out = sb.ok(&["purge", "--yes"]);
    assert!(out.contains("Purge complete."));
    assert!(!sb.data().exists());
    assert!(sb.backup(2, &b.email).is_empty());
    assert!(sb.live_credentials().contains("rt-b1"));
    assert_eq!(sb.live_config()["oauthAccount"]["emailAddress"], b.email);
}

// -- locked Keychain ------------------------------------------------------------------

#[test]
fn a_locked_keychain_is_reported_as_unavailable_not_as_missing_credentials() {
    let Fleet { sb, b, .. } = two_accounts("macos");
    sb.ok(&["list", "--json"]);
    sb.lock_keychain(true);
    let list = sb.json(&["list", "--json"]);
    assert_eq!(list["accounts"][0]["usageStatus"], "keychain_unavailable");
    // A switch must refuse rather than back up an empty read over a slot.
    let out = sb.run(&["switch", "1"]);
    assert_eq!(out.status.code(), Some(1));
    sb.lock_keychain(false);
    assert!(sb.backup(2, &b.email).contains("rt-b1"));
    assert!(sb.live_credentials().contains("rt-b1"));
    assert_eq!(sb.json(&["switch", "1", "--json"])["switched"], true);
}

// -- interop with the Python tool's files -----------------------------------------------

#[test]
fn reads_a_data_directory_written_by_the_python_tool() {
    use base64::Engine;
    let sb = Sandbox::new("linux");
    let a = Account::new("alice@example.com", "uuid-a");
    let data = sb.data();
    std::fs::create_dir_all(data.join("configs")).unwrap();
    std::fs::create_dir_all(data.join("credentials")).unwrap();
    // Python's json.dumps: non-ASCII escaped, records without org fields
    // from before organizations were tracked, an unknown key to preserve.
    std::fs::write(
        data.join("sequence.json"),
        "{\n  \"activeAccountNumber\": 1,\n  \"lastUpdated\": \"2026-01-01T00:00:00Z\",\n  \"sequence\": [\n    1\n  ],\n  \
         \"accounts\": {\n    \"1\": {\n      \"email\": \"alice@example.com\",\n      \"uuid\": \"uuid-a\",\n      \
         \"added\": \"2026-01-01T00:00:00Z\",\n      \"futureKey\": \"caf\\u00e9\"\n    }\n  }\n}",
    )
    .unwrap();
    std::fs::write(
        data.join("configs/.claude-config-1-alice@example.com.json"),
        json!({"oauthAccount": {"emailAddress": a.email, "accountUuid": a.uuid, "organizationUuid": "org-a", "organizationName": "Zoë GmbH"}})
            .to_string(),
    )
    .unwrap();
    std::fs::write(
        data.join("credentials/.creds-1-alice@example.com.enc"),
        base64::engine::general_purpose::STANDARD.encode(credential("at-a1", "rt-a1", 3600)),
    )
    .unwrap();
    sb.server.set_usage("at-a1", 42.0, 7.0);
    let list = sb.json(&["list", "--json"]);
    assert_eq!(list["accounts"][0]["usage"]["fiveHour"]["pct"].as_f64(), Some(42.0));
    // The org fields were backfilled from the stored config, and the key
    // this version does not know survived the rewrite.
    let roster = sb.roster();
    assert_eq!(roster["accounts"]["1"]["organizationUuid"], "org-a");
    assert_eq!(roster["accounts"]["1"]["organizationName"], "Zoë GmbH");
    assert_eq!(roster["accounts"]["1"]["futureKey"], "café");
    // The usage cache is written in the Python tool's schema.
    let cache: Value = serde_json::from_slice(&std::fs::read(data.join("cache/usage.json")).unwrap()).unwrap();
    assert_eq!(cache["schemaVersion"], 2);
    assert_eq!(cache["accounts"]["1"]["email"], a.email);
    assert_eq!(cache["accounts"]["1"]["lastGood"]["five_hour"]["pct"].as_f64(), Some(42.0));
}

#[test]
fn an_unreadable_roster_is_an_error_not_an_empty_start() {
    let Fleet { sb, .. } = two_accounts("linux");
    let path = sb.data().join("sequence.json");
    let good = std::fs::read(&path).unwrap();
    std::fs::write(&path, &good[..good.len() / 2]).unwrap();
    for args in [vec!["list"], vec!["add"], vec!["switch"]] {
        let out = sb.run(&args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(stderr(&out).contains("refusing to overwrite it unread"), "{args:?}: {}", stderr(&out));
    }
    assert_eq!(std::fs::read(&path).unwrap(), &good[..good.len() / 2]);
}

#[test]
fn cached_listing_is_strictly_read_only() {
    let Fleet { sb, .. } = two_accounts("linux");
    sb.ok(&["list", "--json"]);
    sb.server.clear_log();
    let snapshot = |sb: &Sandbox| -> Vec<(String, Vec<u8>)> {
        let mut files = Vec::new();
        let mut stack = vec![sb.home()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                let name = path.display().to_string();
                if path.is_dir() {
                    stack.push(path);
                } else if !name.ends_with(".log") && !name.ends_with(".lock") {
                    files.push((name, std::fs::read(&path).unwrap()));
                }
            }
        }
        files.sort();
        files
    };
    let before = snapshot(&sb);
    // Even with every token expired, nothing is fetched or refreshed.
    let list = sb.json(&["list", "--cached", "--json"]);
    assert_eq!(list["accounts"][0]["usage"]["fiveHour"]["pct"].as_f64(), Some(20.0));
    assert!(sb.ok(&["list", "--cached"]).contains("5h:  20%"));
    sb.ok(&["status", "--cached"]);
    assert_eq!(sb.server.log(), Vec::<String>::new());
    assert_eq!(snapshot(&sb), before, "--cached must not write anything");
}

#[test]
fn commands_that_fail_before_anything_is_managed_leave_no_trace() {
    let sb = Sandbox::new("linux");
    for args in [
        vec!["alias", "1", "x"],
        vec!["threshold", "1", "80"],
        vec!["priority", "1", "5"],
        vec!["disable", "1"],
        vec!["swap", "1", "2"],
        vec!["move", "1", "2"],
        vec!["remove", "1", "--yes"],
        vec!["switch", "1"],
        vec!["list", "--cached"],
        vec!["status"],
    ] {
        let out = sb.run(&args);
        assert!(matches!(out.status.code(), Some(0) | Some(1)), "{args:?}");
        assert!(!sb.data().exists(), "{args:?} created the data directory");
    }
}

// -- the active login -------------------------------------------------------------

#[test]
fn an_expired_active_login_is_refreshed_in_both_stores() {
    let Fleet { sb, b, .. } = two_accounts("macos");
    // B is the live login and its access token has run out.
    sb.set_live_credentials(&credential("at-b1", "rt-b1", -60));
    sb.server.set_refresh("rt-b1", "at-b2", "rt-b2");
    sb.server.set_usage("at-b2", 33.0, 11.0);
    let status = sb.json(&["status", "--json"]);
    assert_eq!(status["active"]["usageStatus"], "ok", "{status}");
    assert_eq!(status["active"]["usage"]["fiveHour"]["pct"].as_f64(), Some(33.0));
    assert_eq!(sb.server.count("POST token rt-b1"), 1);
    // The successor is in the live store (so Claude Code keeps working) and
    // in the backup (so a later switch back lands on a live generation).
    assert!(sb.live_credentials().contains("rt-b2"));
    assert!(sb.backup(2, &b.email).contains("rt-b2"));
    // Claude Code's lock directories were released.
    assert!(!sb.home().join(".claude.lock").exists());
    assert!(!sb.home().join(".claude/.oauth_refresh.lock").exists());
    assert!(!sb.home().join(".claude.json.lock").exists());
}

#[test]
fn an_expired_active_login_keeps_its_machine_shared_state_when_refreshed() {
    let Fleet { sb, .. } = two_accounts("linux");
    let mut live: Value = serde_json::from_str(&credential("at-b1", "rt-b1", -60)).unwrap();
    live["mcpOAuth"] = json!({"github": {"token": "live-mcp"}});
    sb.set_live_credentials(&live.to_string());
    sb.server.set_refresh("rt-b1", "at-b2", "rt-b2");
    sb.server.set_usage("at-b2", 33.0, 11.0);
    sb.ok(&["status", "--json"]);
    let now_live: Value = serde_json::from_str(&sb.live_credentials()).unwrap();
    assert_eq!(now_live["claudeAiOauth"]["refreshToken"], "rt-b2");
    assert_eq!(now_live["mcpOAuth"]["github"]["token"], "live-mcp");
}

#[test]
fn an_expired_live_login_of_unknown_lineage_is_never_spent() {
    let Fleet { sb, b, .. } = two_accounts("linux");
    // Both the live login and B's stored one have expired, and the live one
    // is the newer of the two on a lineage cswap has never seen. It may be
    // another account's only refresh token, so it must not be POSTed, and
    // B's stored grant must not be spent to overwrite it either.
    use base64::Engine;
    std::fs::write(
        sb.data().join(format!("credentials/.creds-2-{}.enc", b.email)),
        base64::engine::general_purpose::STANDARD.encode(credential("at-b1", "rt-b1", -600)),
    )
    .unwrap();
    sb.set_live_credentials(&credential("at-x", "rt-x", -60));
    sb.server.set_refresh("rt-x", "at-x2", "rt-x2");
    sb.server.set_refresh("rt-b1", "at-b2", "rt-b2");
    let status = sb.json(&["status", "--json"]);
    assert_eq!(status["active"]["usageStatus"], "token_expired", "{status}");
    assert_eq!(sb.server.count("POST token"), 0, "{:?}", sb.server.log());
    assert!(sb.live_credentials().contains("rt-x"));
    assert!(sb.backup(2, &b.email).contains("rt-b1"));
}

#[test]
fn a_stale_stray_live_login_is_replaced_from_the_stored_one_but_preserved() {
    let Fleet { sb, .. } = two_accounts("linux");
    // The live store holds an expired login on an unknown lineage, older
    // than B's healthy stored login. B's stored login is restored (no
    // refresh needed), and the stray one is kept in a safety copy.
    sb.set_live_credentials(&credential("at-x", "rt-x", -60));
    let status = sb.json(&["status", "--json"]);
    assert_eq!(status["active"]["usageStatus"], "ok", "{status}");
    assert_eq!(sb.server.count("POST token"), 0);
    assert!(sb.live_credentials().contains("rt-b1"));
    let unclaimed = sb.ok(&["unclaimed"]);
    assert!(unclaimed.contains("slot 2  displaced-live-login"), "{unclaimed}");
    let id = unclaimed.split_whitespace().next().unwrap().to_string();
    let entry = std::fs::read_to_string(sb.data().join(format!("credentials/.unclaimed-{id}.enc"))).unwrap();
    use base64::Engine;
    let preserved = String::from_utf8(base64::engine::general_purpose::STANDARD.decode(entry.trim()).unwrap()).unwrap();
    assert!(preserved.contains("rt-x"));
}

#[test]
fn a_dead_active_login_is_reported_once() {
    let Fleet { sb, .. } = two_accounts("linux");
    sb.set_live_credentials(&credential("at-b1", "rt-b1", -60));
    sb.server.set_refresh_dead("rt-b1");
    assert_eq!(sb.json(&["status", "--json"])["active"]["usageStatus"], "relogin_required");
    sb.ok(&["status", "--json"]);
    sb.ok(&["list", "--json"]);
    assert_eq!(sb.server.count("POST token"), 1);
}

#[test]
fn a_rotated_active_login_is_adopted_into_its_backup_once_the_api_confirms_it() {
    let Fleet { sb, b, .. } = two_accounts("linux");
    // Claude Code rotated the whole pair. The usage read succeeds with it,
    // and the identity endpoint says it is B's.
    sb.server.set_profile("at-b7", &b);
    sb.server.set_usage("at-b7", 44.0, 4.0);
    sb.set_live_credentials(&credential("at-b7", "rt-b7", 3600));
    // Force a read of the active account.
    std::fs::remove_file(sb.data().join("cache/usage.json")).ok();
    let status = sb.json(&["status", "--json"]);
    assert_eq!(status["active"]["usage"]["fiveHour"]["pct"].as_f64(), Some(44.0));
    assert!(sb.backup(2, &b.email).contains("rt-b7"));
}

#[test]
fn a_live_login_that_belongs_to_someone_else_is_flagged_and_left_alone() {
    let Fleet { sb, b, .. } = two_accounts("linux");
    let stranger = Account::new("mallory@example.com", "uuid-m");
    sb.server.set_profile("at-m", &stranger);
    sb.server.set_usage("at-m", 44.0, 4.0);
    sb.set_live_credentials(&credential("at-m", "rt-m", 3600));
    std::fs::remove_file(sb.data().join("cache/usage.json")).ok();
    let status = sb.json(&["status", "--json"]);
    assert_eq!(status["active"]["usageStatus"], "foreign_credential", "{status}");
    assert!(sb.ok(&["status"]).contains("live credential belongs to another account"));
    // Nothing was written into B's slot.
    assert!(sb.backup(2, &b.email).contains("rt-b1"));
    assert!(sb.live_credentials().contains("rt-m"));
}

// -- usage bars on a terminal, and list --usable-first ------------------------------

/// Run as if stdout were a terminal `columns` wide. Colour stays off.
fn on_terminal(sb: &Sandbox, columns: u32, args: &[&str]) -> String {
    let out = sb.command().env("CSWAP_TEST_TTY", "1").env("COLUMNS", columns.to_string()).args(args).output().unwrap();
    assert!(out.status.success(), "cswap {args:?} failed: {}", stderr(&out));
    stdout(&out)
}

/// Serve a 5h/7d reading whose windows reset at known moments.
fn serve_usage(sb: &Sandbox, token: &str, five: (f64, i64), seven: (f64, i64)) {
    let at = |epoch: i64| chrono::DateTime::from_timestamp(epoch, 0).unwrap().to_rfc3339();
    let body = json!({
        "five_hour": {"utilization": five.0, "resets_at": at(five.1)},
        "seven_day": {"utilization": seven.0, "resets_at": at(seven.1)},
    });
    sb.server.state.lock().unwrap().usage.insert(token.to_string(), (200, body.to_string(), vec![]));
}

/// A reset time as the listing prints it: the time alone when it falls today.
fn clock(epoch: i64) -> String {
    let at = chrono::DateTime::from_timestamp(epoch, 0).unwrap().with_timezone(&chrono::Local);
    if at.date_naive() == chrono::Local::now().date_naive() {
        at.format("%H:%M").to_string()
    } else {
        at.format("%b %-d %H:%M").to_string()
    }
}

/// Two accounts read once: both at 10% of the week, resetting in three days,
/// account 1 at 20% and account 2 at 50% of the 5h window, resetting in two
/// hours. `plain` and `bars` hold each account's two rows in either layout,
/// the bars at full width.
struct TwoRead {
    sb: Sandbox,
    plain: [[String; 2]; 2],
    bars: [[String; 2]; 2],
}

fn two_read_accounts() -> TwoRead {
    let Fleet { sb, .. } = two_accounts("linux");
    let (five, seven) = (now() + 2 * 3600, now() + 3 * 86400);
    serve_usage(&sb, "at-a1", (20.0, five), (10.0, seven));
    serve_usage(&sb, "at-b1", (50.0, five), (10.0, seven));
    sb.ok(&["list", "--json"]);
    let tail = |pct: u32, at: i64, left: &str| format!(" {pct}%   resets {:<12}  in {left}", clock(at));
    // Thirty cells, the tick of the 90% line at index 27.
    let bar = |pct: usize| format!("{}{}┃──", "━".repeat(pct * 30 / 100), "─".repeat(27 - pct * 30 / 100));
    let plain = |pct: u32| [format!("5h: {}", tail(pct, five, "1h 59m")), format!("7d: {}", tail(10, seven, "2d 23h"))];
    let bars = |pct: u32| {
        [
            format!("5h: {} {}", bar(pct as usize), tail(pct, five, "1h 59m")),
            format!("7d: {} {}", bar(10), tail(10, seven, "2d 23h")),
        ]
    };
    TwoRead { sb, plain: [plain(20), plain(50)], bars: [bars(20), bars(50)] }
}

#[test]
fn a_terminal_gets_usage_bars_and_a_pipe_the_plain_layout() {
    let TwoRead { sb, plain, bars } = two_read_accounts();
    let listing = |first: &str, second: &str, rows: &[[String; 2]; 2]| {
        let block = |header: &str, rows: &[String; 2]| format!("{header}\n     ├ {}\n     └ {}\n", rows[0], rows[1]);
        format!("Accounts:\n{}\n{}", block(first, &rows[0]), block(second, &rows[1]))
    };
    // Piped: the layout scripts read, to the byte.
    let expected = listing("  1: alice@example.com · Max 5x", "  2: bob@example.com (active) · Max 5x", &plain);
    assert_eq!(sb.ok(&["list"]), expected);
    // Colour forced onto a pipe is still the plain layout.
    let forced = stdout(&sb.command().env_remove("NO_COLOR").env("FORCE_COLOR", "1").arg("list").output().unwrap());
    assert!(forced.contains("\x1b[1mAccounts:\x1b[0m\n  1: alice@example.com "), "{forced}");
    assert!(!forced.contains('━'), "{forced}");

    // A terminal: a bar per window, and no escapes while colour is off.
    let expected = listing("  1  alice@example.com  · Max 5x", "  2  bob@example.com  [ACTIVE]  · Max 5x", &bars);
    assert_eq!(on_terminal(&sb, 100, &["list"]), expected);
    assert_eq!(on_terminal(&sb, 100, &["list", "--cached"]), expected);
    assert!(expected.contains("├ 5h: ━━━━━━━━━━━━━━━────────────┃──  50%   resets "), "{expected}");
}

#[test]
fn a_window_too_narrow_for_the_bars_gets_the_plain_layout() {
    let TwoRead { sb, .. } = two_read_accounts();
    let piped = sb.ok(&["list", "--cached"]);
    // The widest row here needs 59 columns with the shortest bar.
    for columns in [58, 40, 1] {
        assert_eq!(on_terminal(&sb, columns, &["list", "--cached"]), piped, "{columns}");
    }
    let narrow = on_terminal(&sb, 59, &["list", "--cached"]);
    assert!(narrow.contains("     ├ 5h: ━━───────┃  20%   resets "), "{narrow}");
    assert!(narrow.lines().all(|line| line.chars().count() <= 59), "{narrow}");
    // An unusable COLUMNS falls back to 100 when there is no window to ask.
    assert_eq!(on_terminal(&sb, 0, &["list", "--cached"]), on_terminal(&sb, 100, &["list", "--cached"]));
}

#[test]
fn status_draws_bars_on_a_terminal() {
    let TwoRead { sb, plain, bars } = two_read_accounts();
    let head = "Status: Account-2 (bob@example.com)\n  Total managed accounts: 2\n";
    assert_eq!(sb.ok(&["status"]), format!("{head}  ├ {}\n  └ {}\n", plain[1][0], plain[1][1]));
    assert_eq!(on_terminal(&sb, 100, &["status"]), format!("{head}  ├ {}\n  └ {}\n", bars[1][0], bars[1][1]));
    // Its rows start three columns earlier than the list's, so it keeps its
    // bars in a window that much narrower.
    assert!(on_terminal(&sb, 56, &["status", "--cached"]).contains("  ├ 5h: ━━━━━────┃  50%"));
    assert_eq!(on_terminal(&sb, 55, &["status", "--cached"]), sb.ok(&["status", "--cached"]));
    // Nothing to draw bars for.
    let empty = Sandbox::new("linux");
    assert_eq!(on_terminal(&empty, 100, &["status"]), "Status: No active Claude account\n");
}

#[test]
fn bar_colours_follow_the_terminal_and_the_theme() {
    let TwoRead { sb, .. } = two_read_accounts();
    let run = |env: &[(&str, &str)]| -> String {
        let mut cmd = sb.command();
        cmd.env_remove("NO_COLOR").env("FORCE_COLOR", "1").env("CSWAP_TEST_TTY", "1").env("COLUMNS", "100");
        cmd.envs(env.iter().copied());
        stdout(&cmd.args(["list", "--cached"]).output().unwrap())
    };
    let truecolor = run(&[("COLORTERM", "truecolor"), ("TERM", "xterm-256color")]);
    assert!(truecolor.contains("\x1b[38;2;135;175;135m━\x1b[0m\x1b[38;2;58;58;58m─\x1b[0m"), "{truecolor}");
    assert!(truecolor.contains("\x1b[38;2;215;175;95m┃\x1b[0m\x1b[38;2;58;58;58m─\x1b[0m\x1b[38;2;58;58;58m─\x1b[0m \x1b[38;2;135;175;135m 20%\x1b[0m"), "{truecolor}");
    assert!(truecolor.contains("  \x1b[1;38;2;20;20;20;48;2;215;135;95m ACTIVE \x1b[0m"), "{truecolor}");
    assert!(truecolor.contains("\x1b[38;2;215;135;95mMax 5x\x1b[0m"), "{truecolor}");
    assert!(run(&[("TERM", "xterm-256color")]).contains("\x1b[38;5;108m━\x1b[0m\x1b[38;5;237m─\x1b[0m"));
    // Sixteen colours get the named ones.
    let basic = run(&[("TERM", "xterm")]);
    assert!(
        basic.contains("\x1b[32m━\x1b[0m\x1b[90m─\x1b[0m") && basic.contains("\x1b[1;30;45m ACTIVE \x1b[0m"),
        "{basic}"
    );
    // A terminal that takes no styling keeps the layout.
    let dumb = run(&[("TERM", "dumb"), ("COLORTERM", "truecolor")]);
    let rows: Vec<&str> = dumb.lines().filter(|line| line.contains('━')).collect();
    assert_eq!(rows.len(), 4, "{dumb}");
    assert!(rows.iter().all(|row| !row.contains('\x1b')), "{dumb}");
    assert!(dumb.contains("  2  bob@example.com   ACTIVE   · Max 5x"), "{dumb}");

    sb.ok(&["config", "set", "ui.theme", "light"]);
    let light = run(&[("COLORTERM", "24bit")]);
    assert!(light.contains("\x1b[38;2;61;107;61m━\x1b[0m\x1b[38;2;206;199;186m─\x1b[0m"), "{light}");
    assert!(run(&[("TERM", "xterm-16color")]).contains("\x1b[32m━\x1b[0m"));
}

#[test]
fn auto_theme_paints_the_track_for_the_terminal_background() {
    // The regression behind the block-bar restyle: with the default
    // `ui.theme=auto` on a light terminal, the empty track must come
    // from the light palette, not the dark palette's near-black — on the
    // thin line bar. Captured streams can't answer OSC 11, so the
    // debug seam stands in for the detected background.
    let TwoRead { sb, .. } = two_read_accounts();
    let run = |env: &[(&str, &str)]| -> String {
        let mut cmd = sb.command();
        cmd.env_remove("NO_COLOR")
            .env_remove("CSWAP_TEST_BG")
            .env("FORCE_COLOR", "1")
            .env("CSWAP_TEST_TTY", "1")
            .env("COLUMNS", "100")
            .env("COLORTERM", "truecolor")
            .env("TERM", "xterm-256color");
        cmd.envs(env.iter().copied());
        stdout(&cmd.args(["list", "--cached"]).output().unwrap())
    };
    let dark_track = "\x1b[38;2;58;58;58m─\x1b[0m";
    let light_track = "\x1b[38;2;206;199;186m─\x1b[0m";
    // The sandbox never sets ui.theme: this is the `auto` default.
    let on_light = run(&[("CSWAP_TEST_BG", "light")]);
    assert!(on_light.contains("\x1b[38;2;61;107;61m━\x1b[0m") && on_light.contains(light_track), "{on_light}");
    assert!(!on_light.contains(dark_track), "{on_light}");
    let on_dark = run(&[("CSWAP_TEST_BG", "dark")]);
    assert!(on_dark.contains("\x1b[38;2;135;175;135m━\x1b[0m") && on_dark.contains(dark_track), "{on_dark}");
    assert!(!on_dark.contains(light_track), "{on_dark}");
    // No detectable background (undetectable here: captured streams):
    // dark fallback, promptly, and the OSC query itself never leaks
    // into the output.
    let unknown = run(&[]);
    assert!(unknown.contains(dark_track) && !unknown.contains("\x1b]11"), "{unknown}");
    // Explicit themes never follow the detected background.
    sb.ok(&["config", "set", "ui.theme", "dark"]);
    assert!(run(&[("CSWAP_TEST_BG", "light")]).contains(dark_track));
    sb.ok(&["config", "set", "ui.theme", "light"]);
    assert!(run(&[("CSWAP_TEST_BG", "dark")]).contains(light_track));
    // Machine-readable output stays clean under `auto`.
    sb.ok(&["config", "set", "ui.theme", "auto"]);
    let json = sb.json(&["list", "--json"]);
    assert_eq!(json["accounts"].as_array().map(Vec::len), Some(2), "{json}");
    assert!(!sb.ok(&["list", "--json"]).contains("\x1b]11"));
}

#[test]
fn bars_read_at_the_extremes_without_colour() {
    // Through the real binary, colour off: the filled extent of each drawn
    // bar must follow its figure, and an empty bar must not read as full.
    let Fleet { sb, .. } = two_accounts("linux");
    let (five, seven) = (now() + 2 * 3600, now() + 3 * 86400);
    serve_usage(&sb, "at-a1", (0.0, five), (39.0, seven));
    serve_usage(&sb, "at-b1", (100.0, five), (99.0, seven));
    sb.ok(&["list", "--json"]);
    let out = on_terminal(&sb, 100, &["list", "--cached"]);
    let extent = |figure: &str| -> (f64, usize) {
        let line = out
            .lines()
            .find(|l| l.contains(figure) && l.chars().any(|c| "━╸─".contains(c)))
            .unwrap_or_else(|| panic!("no bar row with {figure} in:\n{out}"));
        let cells: Vec<char> = line.chars().filter(|c| "━╸─┃".contains(*c)).collect();
        (
            cells
                .iter()
                .map(|c| match c {
                    '━' => 1.0,
                    '╸' => 0.5,
                    _ => 0.0,
                })
                .sum(),
            cells.len(),
        )
    };
    assert_eq!(extent("  0%"), (0.0, 30), "{out}");
    let (part, _) = extent(" 39%");
    assert!((part - 39.0 / 100.0 * 30.0).abs() <= 0.5, "{out}");
    // A full bar gives one cell to the auto-switch tick.
    assert_eq!(extent("100%"), (29.0, 30), "{out}");
    let (near, _) = extent(" 99%");
    assert!((near - (99.0 / 100.0 * 30.0 - 1.0)).abs() <= 0.5, "{out}");
}

#[test]
fn bars_track_a_small_partial_and_a_climbing_window_on_list_and_status() {
    // The rest of the controlled set, through the real binary on both row
    // surfaces: a 3% window shows just its leading half cell (never a
    // full-looking bar), a 74% window stops well short of the switch tick,
    // and only the slim upstream glyphs ever appear.
    let Fleet { sb, .. } = two_accounts("linux");
    let (five, seven) = (now() + 2 * 3600, now() + 3 * 86400);
    serve_usage(&sb, "at-a1", (3.0, five), (74.0, seven));
    serve_usage(&sb, "at-b1", (3.0, five), (74.0, seven));
    sb.ok(&["list", "--json"]);
    let extent = |out: &str, figure: &str| -> (f64, usize) {
        let line = out
            .lines()
            .find(|l| l.contains(figure) && l.chars().any(|c| "━╸─".contains(c)))
            .unwrap_or_else(|| panic!("no bar row with {figure} in:\n{out}"));
        let cells: Vec<char> = line.chars().filter(|c| "━╸─┃".contains(*c)).collect();
        (
            cells
                .iter()
                .map(|c| match c {
                    '━' => 1.0,
                    '╸' => 0.5,
                    _ => 0.0,
                })
                .sum(),
            cells.len(),
        )
    };
    let surfaces = [on_terminal(&sb, 100, &["list", "--cached"]), on_terminal(&sb, 100, &["status", "--cached"])];
    for out in &surfaces {
        assert!(!out.contains('█') && !out.contains('░') && !out.contains('▌'), "{out}");
        let (small, width) = extent(out, "  3%");
        assert_eq!(width, 30, "{out}");
        assert!((small - 3.0 / 100.0 * 30.0).abs() <= 0.5, "{out}");
        assert!(small <= 1.0, "{out}");
        let (climbing, _) = extent(out, " 74%");
        assert!((climbing - 74.0 / 100.0 * 30.0).abs() <= 0.5, "{out}");
    }
}

/// The emails of a listing's account headers, in the order they print.
fn listed(out: &str) -> Vec<&str> {
    out.lines()
        .filter(|line| line.starts_with("  ") && line[2..].starts_with(|c: char| c.is_ascii_digit()))
        .filter_map(|line| line.split_whitespace().find(|word| word.contains('@')))
        .collect()
}

fn header_of<'a>(out: &'a str, email: &str) -> &'a str {
    out.lines().find(|line| line.contains(email)).unwrap_or_else(|| panic!("no {email} in:\n{out}"))
}

#[test]
fn usable_first_orders_accounts_by_when_they_can_be_used() {
    // Account 1 waits a day on its weekly limit, 2 is usable, 3 (the live
    // login) waits 40 minutes, and 4 is an API key with no usage to read.
    let (sb, _) = three_weekly_accounts();
    sb.server.set_weekly("at-1", 100.0, 86400 + 1800, None);
    sb.server.set_weekly("at-2", 10.0, 5 * 86400, None);
    sb.server.set_weekly("at-3", 100.0, 40 * 60 + 30, None);
    sb.ok(&["add-token", "sk-ant-api03-key", "--email", "key@example.com"]);
    let roster_order = ["one@example.com", "two@example.com", "three@example.com", "key@example.com"];
    let usable_first = ["two@example.com", "three@example.com", "one@example.com", "key@example.com"];

    // The JSON says when each blocked account is usable again, flag or not.
    let list = sb.json(&["list", "--json"]);
    let rows = list["accounts"].as_array().unwrap();
    assert_eq!(rows.iter().map(|row| row["number"].as_i64().unwrap()).collect::<Vec<_>>(), [1, 2, 3, 4]);
    for blocked in [&rows[0], &rows[2]] {
        // The reset exactly as the reading stores it.
        assert!(blocked["usableAt"].is_string(), "{blocked}");
        assert_eq!(blocked["usableAt"], blocked["usage"]["sevenDay"]["resetsAt"]);
        let keys: Vec<&String> = blocked.as_object().unwrap().keys().collect();
        let at = keys.iter().position(|key| *key == "usableAt").unwrap();
        assert_eq!((keys[at - 1].as_str(), keys[at + 1].as_str()), ("plan", "usageFetchedAt"), "{keys:?}");
    }
    // Usable, and unknown: no such key.
    assert!(rows[1].get("usableAt").is_none() && rows[3].get("usableAt").is_none(), "{list}");
    let sorted = sb.json(&["list", "--json", "--usable-first"]);
    let numbers: Vec<i64> =
        sorted["accounts"].as_array().unwrap().iter().map(|r| r["number"].as_i64().unwrap()).collect();
    assert_eq!(numbers, [2, 3, 1, 4]);
    assert_eq!(sorted["activeAccountNumber"], 3);
    // The second process reads the same snapshot at a later instant.
    for key in ["number", "email", "usableAt", "usageFetchedAt", "usageStatus", "plan"] {
        assert_eq!(sorted["accounts"][2][key], rows[0][key]);
    }
    assert!(sorted["accounts"][2]["usageAgeSeconds"].as_f64().unwrap() >= rows[0]["usageAgeSeconds"].as_f64().unwrap());
    assert!(sb.json(&["status", "--json"])["active"].get("usableAt").is_none());

    // Without the flag the human view is as it was.
    let plain = sb.ok(&["list"]);
    assert_eq!(listed(&plain), roster_order);
    assert!(!plain.contains("usable in"), "{plain}");
    let sorted = sb.ok(&["list", "--usable-first"]);
    assert_eq!(listed(&sorted), usable_first);
    assert_eq!(header_of(&sorted, "three@"), "  3: three@example.com (active) · Max 5x · usable in 40m");
    // The weekly limit decides, though nothing else is in the way.
    assert_eq!(header_of(&sorted, "one@"), "  1: one@example.com · Max 5x · usable in 1d 0h");
    assert_eq!(header_of(&sorted, "two@"), "  2: two@example.com · Max 5x");
    assert_eq!(header_of(&sorted, "key@"), "  4: key@example.com");
    // Every spelling of the command, and beside --token-status.
    assert_eq!(listed(&sb.ok(&["ls", "--usable-first", "--cached"])), usable_first);
    assert_eq!(listed(&sb.ok(&["--usable-first", "--list", "--token-status"])), usable_first);

    // The same order and note in the bar layout.
    let drawn = on_terminal(&sb, 100, &["list", "--usable-first"]);
    assert_eq!(listed(&drawn), usable_first);
    assert_eq!(header_of(&drawn, "three@"), "  3  three@example.com  [ACTIVE]  · Max 5x  · usable in 40m");
    assert_eq!(header_of(&drawn, "one@"), "  1  one@example.com  · Max 5x  · usable in 1d 0h");
    assert_eq!(header_of(&drawn, "two@"), "  2  two@example.com  · Max 5x");
    assert!(drawn.contains("     └ 7d: ━━━"), "{drawn}");
    let unsorted = on_terminal(&sb, 100, &["list"]);
    assert_eq!(listed(&unsorted), roster_order);
    assert!(!unsorted.contains("usable in"), "{unsorted}");
}

#[test]
fn a_reading_too_old_to_act_on_sorts_with_the_unknown() {
    let (sb, _) = three_weekly_accounts();
    sb.server.set_weekly("at-2", 100.0, 3 * 86400, None);
    sb.ok(&["list", "--json"]);
    // Age account 1's reading by two hours: its 10% says nothing about now.
    let path = sb.data().join("cache/usage.json");
    let mut cache: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let old = (now() - 7200) as f64;
    let mut aged = 0;
    for row in cache["accounts"].as_object_mut().unwrap().values_mut() {
        if row["email"] == "one@example.com" {
            row["fetchedAt"] = json!(old);
            row["trustExtended"] = json!(false);
            aged += 1;
        }
    }
    assert_eq!(aged, 1, "{cache}");
    std::fs::write(&path, cache.to_string()).unwrap();

    let sorted = sb.ok(&["list", "--cached", "--usable-first"]);
    assert_eq!(listed(&sorted), ["three@example.com", "two@example.com", "one@example.com"]);
    // Its figures still print, under their age.
    assert!(sorted.contains("  1: one@example.com · Max 5x\n     last read 2h ago\n     └ 7d:  10%"), "{sorted}");
    let json = sb.json(&["list", "--cached", "--json", "--usable-first"]);
    assert_eq!(json["accounts"][2]["number"], 1);
    assert_eq!(json["accounts"][2]["usageStatus"], "unavailable");
}

#[cfg(unix)]
#[test]
fn a_reported_limit_blocks_an_account_its_usage_reading_calls_usable() {
    let (sb, _) = three_weekly_accounts();
    sb.ok(&["config", "set", "autoswitch.limitWatch", "true"]);
    sb.server.set_weekly("at-1", 99.0, 3 * 86400, None);
    sb.ok(&["switch", "1"]);
    sb.ok(&["list", "--json"]);
    // Claude Code is refused on account 1, which the usage endpoint puts at 99%.
    sb.age_roster(3600);
    sb.claude_session("sess-1", "/work/proj", "busy");
    sb.log_limit_hit("sess-1", "/work/proj", "seven_day", 5, 2 * 86400);
    sb.ok(&["config", "set", "autoswitch.cooldownSeconds", "300"]);
    sb.age_roster(3600);
    let out = sb.run(&["auto", "--once", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));

    let list = sb.json(&["list", "--cached", "--json"]);
    let first = &list["accounts"][0];
    assert_eq!(first["usage"]["sevenDay"]["pct"].as_f64(), Some(99.0), "{first}");
    // Blocked until the reported limit resets.
    assert_eq!(first["usableAt"], first["limitHits"][0]["resetsAt"], "{first}");
    assert!(list["accounts"][1].get("usableAt").is_none());
    let sorted = sb.ok(&["list", "--cached", "--usable-first"]);
    assert_eq!(listed(&sorted), ["two@example.com", "three@example.com", "one@example.com"]);
    assert_eq!(header_of(&sorted, "one@"), "  1: one@example.com · Max 5x · usable in 1d 23h");
    assert!(sorted.contains("     └ limit: weekly limit hit   resets "), "{sorted}");

    // In the bar layout the limit has a row of its own, its reset and
    // countdown under those of the window above.
    let drawn = on_terminal(&sb, 100, &["list", "--cached", "--usable-first"]);
    assert_eq!(listed(&drawn), ["two@example.com", "three@example.com", "one@example.com"]);
    let rows: Vec<&str> = drawn.lines().skip_while(|line| !line.contains("one@")).skip(1).take(2).collect();
    assert!(rows[0].starts_with("     ├ 7d:    ━━━") && rows[0].contains("┃━╸  99%   resets "), "{drawn}");
    assert!(rows[1].starts_with("     └ limit: weekly limit hit  ") && rows[1].ends_with("  in 1d 23h"), "{drawn}");
    let column = |row: &str| row.find("resets ").map(|at| row[..at].chars().count());
    assert_eq!(column(rows[0]), column(rows[1]), "{drawn}");
    assert!(drawn.lines().all(|line| line.chars().count() <= 100), "{drawn}");
}

#[test]
fn usable_first_belongs_to_list() {
    let sb = Sandbox::new("linux");
    for args in [
        vec!["status", "--usable-first"],
        vec!["switch", "--usable-first"],
        vec!["--usable-first", "add"],
        vec!["watch", "--usable-first"],
        vec!["--status", "--usable-first", "--json"],
    ] {
        let out = sb.run(&args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert_eq!(
            stderr(&out),
            "usage: cswap <command> [args] [options]\ncswap: error: --usable-first can only be used with 'list'\n",
            "{args:?}"
        );
        assert_eq!(stdout(&out), "", "{args:?}");
    }
    // With `list` it is accepted, managed accounts or not.
    assert_eq!(
        sb.json(&["list", "--json", "--usable-first"]),
        json!({"schemaVersion": 1, "activeAccountNumber": null, "accounts": []})
    );
    assert!(sb.ok(&["help"]).contains("\n  --usable-first        order accounts by when they can be used"));
}

#[test]
fn a_moved_placeholder_never_receives_another_tokens_update() {
    let sb = Sandbox::new("linux");
    sb.ok(&["add-token", "sk-ant-oat01-first", "--slot", "2"]);
    sb.ok(&["move", "2", "1"]);
    let out = sb.run(&["add-token", "sk-ant-oat01-new", "--slot", "2", "--yes"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("--email"));
    sb.ok(&["add-token", "sk-ant-oat01-new"]);
    assert!(sb.backup(1, "setup-token-2@token.local").contains("first"));
    assert!(sb.backup(3, "setup-token-3@token.local").contains("new"));
}

#[test]
fn migration_resumes_without_losing_files_already_moved() {
    let sb = Sandbox::new("linux");
    let old = sb.home().join(".claude-swap-backup");
    let new = sb.data();
    std::fs::create_dir_all(&old).unwrap();
    std::fs::create_dir_all(&new).unwrap();
    std::fs::write(new.parent().unwrap().join(".claude-swap.migrating"), "").unwrap();
    std::fs::write(new.join("already"), "one").unwrap();
    std::fs::write(old.join("remaining"), "two").unwrap();
    sb.ok(&["config", "set", "run.shareHistory", "off"]);
    assert_eq!(std::fs::read_to_string(new.join("already")).unwrap(), "one");
    assert_eq!(std::fs::read_to_string(new.join("remaining")).unwrap(), "two");
    assert_eq!(sb.ok(&["config", "get", "run.shareHistory"]).trim(), "false");
    sb.ok(&["config", "set", "run.shareHistory", "on"]);
    assert_eq!(sb.ok(&["config", "get", "run.shareHistory"]).trim(), "true");
}

#[test]
fn manual_dashboard_in_a_pipe_is_a_single_local_snapshot() {
    let Fleet { sb, .. } = two_accounts("linux");
    sb.server.clear_log();
    for args in [vec!["tui"], vec!["watch", "--cached"], vec!["tui", "--cached"]] {
        let out = sb.ok(&args);
        assert!(out.contains("alice@example.com") && !out.contains('\x1b'));
    }
    assert!(sb.server.log().is_empty());
    assert_eq!(sb.run(&["watch", "--cached", "--auto"]).status.code(), Some(2));
    assert_eq!(sb.run(&["tui", "--interval", "inf"]).status.code(), Some(2));
}
