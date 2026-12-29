//! End-to-end tests for the flows that involve time or Claude Code itself:
//! the auto-switch engine, session mode and sign-in.

mod common;

use common::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn events(text: &str) -> Vec<Value> {
    text.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect()
}

fn event<'a>(events: &'a [Value], kind: &str) -> &'a Value {
    events.iter().find(|e| e["event"] == kind).unwrap_or_else(|| panic!("no {kind} event in {events:?}"))
}

/// The upstream defaults (switch at 90%, land on the most headroom), for the
/// tests that exercise the proactive path.
fn classic(sb: &Sandbox) {
    sb.ok(&["config", "set", "autoswitch.threshold", "90"]);
    sb.ok(&["config", "set", "autoswitch.strategy", "best"]);
}

// -- auto-switch --------------------------------------------------------------------

#[test]
fn auto_stays_below_the_threshold() {
    let Fleet { sb, .. } = two_accounts("linux");
    let out = sb.run(&["auto", "--once", "--json"]);
    assert_eq!(out.status.code(), Some(2), "{}", stdout(&out));
    let ev = events(&stdout(&out));
    assert_eq!(event(&ev, "poll")["active"]["number"], 2);
    assert_eq!(event(&ev, "poll")["threshold"].as_f64(), Some(90.0));
    let no_switch = event(&ev, "no-switch");
    assert_eq!(no_switch["reason"], "below-threshold");
    assert_eq!(no_switch["detail"], "5h 20% < 90%");
    for e in &ev {
        assert_eq!(e["schemaVersion"], 1);
        assert!(e["ts"].as_str().unwrap().ends_with('Z'));
    }
}

#[test]
fn auto_switches_before_the_limit_and_then_honours_the_cooldown() {
    let Fleet { sb, a, b } = two_accounts("linux");
    classic(&sb);
    sb.server.set_usage("at-b1", 95.0, 40.0); // active, over its line
    sb.server.set_usage("at-a1", 10.0, 5.0);
    let out = sb.run(&["auto", "--once", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}{}", stdout(&out), stderr(&out));
    let ev = events(&stdout(&out));
    let switch = event(&ev, "switch");
    assert_eq!(switch["trigger"], "proactive");
    assert_eq!(switch["from"], json!({"number": 2, "email": b.email}));
    assert_eq!(switch["to"], json!({"number": 1, "email": a.email}));
    assert_eq!(switch["dryRun"], false);
    assert!(sb.live_credentials().contains("rt-a1"));
    assert_eq!(sb.roster()["activeAccountNumber"], 1);

    let state: Value =
        serde_json::from_slice(&std::fs::read(sb.data().join("autoswitch_state.json")).unwrap()).unwrap();
    assert_eq!(state["lastSwitchTo"], "1");
    assert_eq!(state["lastSwitchFrom"], 2);
    assert_eq!(state["leftTrigger"], "proactive");
    assert_eq!(state["leftHeadroom"].as_f64(), Some(5.0));

    // Now account 1 fills up too, but the engine just moved: cooldown.
    let cache = sb.data().join("cache/usage.json");
    let mut doc: Value = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
    doc["accounts"]["1"]["lastGood"]["five_hour"]["pct"] = json!(96.0);
    std::fs::write(&cache, doc.to_string()).unwrap();
    let out = sb.run(&["auto", "--once", "--json"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(event(&events(&stdout(&out)), "no-switch")["reason"], "cooldown");
    assert!(sb.live_credentials().contains("rt-a1"));
}

#[test]
fn auto_dry_run_reports_without_switching() {
    let Fleet { sb, .. } = two_accounts("linux");
    classic(&sb);
    sb.server.set_usage("at-b1", 95.0, 40.0);
    sb.server.set_usage("at-a1", 10.0, 5.0);
    let out = sb.run(&["auto", "--once", "--json", "--dry-run"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(event(&events(&stdout(&out)), "switch")["dryRun"], true);
    assert!(sb.live_credentials().contains("rt-b1"));
    assert!(!sb.data().join("autoswitch_state.json").exists());
}

#[test]
fn auto_respects_a_lower_threshold_flag_and_per_account_lines() {
    let Fleet { sb, .. } = two_accounts("linux");
    sb.server.set_usage("at-b1", 70.0, 40.0);
    sb.server.set_usage("at-a1", 10.0, 5.0);
    assert_eq!(sb.run(&["auto", "--once", "--json", "--dry-run"]).status.code(), Some(2));
    assert_eq!(sb.run(&["auto", "--once", "--json", "--dry-run", "--threshold", "60"]).status.code(), Some(0));
    // A per-account line overrides the global one for that account.
    sb.ok(&["threshold", "2", "65"]);
    let out = sb.run(&["auto", "--once", "--json", "--dry-run"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(event(&events(&stdout(&out)), "poll")["threshold"].as_f64(), Some(65.0));
}

#[test]
fn auto_reports_all_exhausted_and_blocks() {
    let Fleet { sb, .. } = two_accounts("linux");
    sb.server.set_usage("at-b1", 100.0, 40.0);
    sb.server.set_usage("at-a1", 100.0, 5.0);
    let out = sb.run(&["auto", "--once", "--json"]);
    assert_eq!(out.status.code(), Some(3), "{}", stdout(&out));
    let ev = events(&stdout(&out));
    assert!(event(&ev, "all-exhausted")["earliestResetAt"].is_string());
    assert!(sb.live_credentials().contains("rt-b1"));
}

#[test]
fn auto_never_lands_on_a_disabled_account() {
    let Fleet { sb, .. } = two_accounts("linux");
    classic(&sb);
    sb.server.set_usage("at-b1", 95.0, 40.0);
    sb.server.set_usage("at-a1", 10.0, 5.0);
    sb.ok(&["disable", "1"]);
    let out = sb.run(&["auto", "--once", "--json"]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(event(&events(&stdout(&out)), "no-switch")["reason"], "no-candidates");
    assert!(sb.live_credentials().contains("rt-b1"));
}

#[test]
fn auto_quarantines_a_target_whose_refresh_token_is_dead() {
    let sb = Sandbox::new("linux");
    classic(&sb);
    let a = Account::new("alice@example.com", "uuid-a");
    let b = Account::new("bob@example.com", "uuid-b");
    // Account 1's token expires in two minutes: usable for a usage read,
    // but it must be freshened before it becomes the live login.
    sb.server.set_profile("at-a1", &a);
    sb.server.set_usage("at-a1", 10.0, 5.0);
    sb.login_as(&a, &credential("at-a1", "rt-a1", 3600));
    sb.ok(&["add"]);
    sb.server.set_profile("at-b1", &b);
    sb.server.set_usage("at-b1", 95.0, 40.0);
    sb.login_as(&b, &credential("at-b1", "rt-b1", 3600));
    sb.ok(&["add"]);
    use base64::Engine;
    std::fs::write(
        sb.data().join(format!("credentials/.creds-1-{}.enc", a.email)),
        base64::engine::general_purpose::STANDARD.encode(credential("at-a1", "rt-a1", 420)),
    )
    .unwrap();
    sb.server.set_refresh_dead("rt-a1");
    let out = sb.run(&["auto", "--once", "--json"]);
    let ev = events(&stdout(&out));
    let quarantined = event(&ev, "account-quarantined");
    assert_eq!(quarantined["number"], "1");
    assert_eq!(quarantined["reason"], "invalid_grant");
    assert_eq!(out.status.code(), Some(3));
    // The switch did not happen onto a login that cannot authenticate.
    assert!(sb.live_credentials().contains("rt-b1"));
    let state: Value =
        serde_json::from_slice(&std::fs::read(sb.data().join("autoswitch_state.json")).unwrap()).unwrap();
    assert_eq!(state["quarantine"]["1"]["reason"], "invalid_grant");
    // Re-adding the account (a new login) releases it.
    sb.server.set_profile("at-a5", &a);
    sb.server.set_usage("at-a5", 10.0, 5.0);
    sb.login_as(&a, &credential("at-a5", "rt-a5", 3600));
    sb.ok(&["add"]);
    sb.login_as(&b, &credential("at-b1", "rt-b1", 3600));
    let out = sb.run(&["auto", "--once", "--json"]);
    let ev = events(&stdout(&out));
    assert_eq!(event(&ev, "account-unquarantined")["reason"], "credentials-replaced");
    assert_eq!(out.status.code(), Some(0), "{ev:?}");
    assert!(sb.live_credentials().contains("rt-a5"));
}

#[test]
fn every_refresh_post_is_logged_with_its_account_result_and_no_tokens() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    // Slot 1's usage read is refused, so its grant is posted through the gate.
    sb.server.set_usage_error("at-a1", 401, None);
    sb.server.set_refresh("rt-a1", "at-a2", "rt-a2");
    sb.server.set_usage("at-a2", 10.0, 5.0);
    std::fs::remove_file(sb.data().join("cache/usage.json")).ok();
    sb.ok(&["list"]);
    let log = std::fs::read_to_string(sb.data().join("claude-swap.log")).unwrap();
    let posts: Vec<&str> = log.lines().filter(|l| l.contains("Refresh POST for account")).collect();
    assert_eq!(posts.len(), 1, "{log}");
    assert!(posts[0].contains("Refresh POST for account 1: ok in "), "{}", posts[0]);
    assert!(posts[0].trim_end().ends_with(" s"), "{}", posts[0]);
    assert!(!posts[0].contains("rt-a1") && !posts[0].contains("at-a2"), "{}", posts[0]);

    // A refused grant logs its kind the same way.
    sb.server.set_usage_error("at-a2", 401, None);
    sb.server.set_refresh_dead("rt-a2");
    std::fs::remove_file(sb.data().join("cache/usage.json")).ok();
    sb.ok(&["list"]);
    let log = std::fs::read_to_string(sb.data().join("claude-swap.log")).unwrap();
    let posts: Vec<&str> = log.lines().filter(|l| l.contains("Refresh POST for account")).collect();
    assert_eq!(posts.len(), 2, "{log}");
    assert!(posts[1].contains("Refresh POST for account 1: failed (invalid_grant) in "), "{}", posts[1]);
    assert!(!posts[1].contains("rt-a2"), "{}", posts[1]);
    let _ = a;
}

/// Three accounts whose stored logins end at the given offsets in days
/// (`None` records no end). Account 3 is the live login.
fn ended_fleet(ends: [Option<i64>; 3]) -> (Sandbox, Vec<Account>) {
    let sb = Sandbox::new("linux");
    let accounts = vec![
        Account::new("one@example.com", "uuid-1"),
        Account::new("two@example.com", "uuid-2"),
        Account::new("three@example.com", "uuid-3"),
    ];
    for (i, account) in accounts.iter().enumerate() {
        let n = i + 1;
        let mut oauth = json!({
            "accessToken": format!("at-{n}"), "refreshToken": format!("rt-{n}"),
            "expiresAt": (now() + 3600) * 1000,
            "scopes": ["user:inference", "user:profile"],
        });
        if let Some(days) = ends[i] {
            oauth["refreshTokenExpiresAt"] = json!((now() + days * 86400) * 1000);
        }
        sb.server.set_profile(&format!("at-{n}"), account);
        sb.server.set_usage(&format!("at-{n}"), 10.0, 5.0);
        sb.login_as(account, &json!({"claudeAiOauth": oauth}).to_string());
        sb.ok(&["add"]);
    }
    (sb, accounts)
}

#[test]
fn automatic_selection_passes_over_an_ended_login_but_an_explicit_switch_is_accepted() {
    let (sb, accounts) = ended_fleet([None, Some(-1), Some(30)]);
    // An explicit switch to the ended slot is still accepted.
    sb.ok(&["switch", "2"]);
    assert!(sb.live_credentials().contains("rt-2"));
    sb.ok(&["switch", "1"]);
    // Rotation skips it and says why.
    let out = sb.ok(&["switch"]);
    assert!(out.contains("Account-2 (login ended, sign in again with cswap login 2)"), "{out}");
    assert!(sb.live_credentials().contains("rt-3"));
    // The same holds by usage ranking.
    sb.ok(&["switch", "1"]);
    sb.server.set_usage("at-1", 90.0, 40.0);
    sb.server.set_usage("at-2", 0.0, 0.0);
    sb.server.set_usage("at-3", 50.0, 10.0);
    std::fs::remove_file(sb.data().join("cache/usage.json")).ok();
    sb.ok(&["switch", "--strategy", "best"]);
    assert!(sb.live_credentials().contains("rt-3"));
    sb.ok(&["switch", "1"]);
    classic(&sb);
    sb.server.set_usage("at-1", 99.0, 40.0);
    sb.server.set_usage("at-2", 0.0, 0.0);
    sb.server.set_usage("at-3", 50.0, 10.0);
    std::fs::remove_file(sb.data().join("cache/usage.json")).ok();
    let out = sb.run(&["auto", "--once", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    let ev = events(&stdout(&out));
    let switch = event(&ev, "switch");
    assert_eq!(switch["to"], json!({"number": 3, "email": accounts[2].email}));
    assert!(sb.live_credentials().contains("rt-3"));
}

#[test]
fn the_engine_still_acts_on_a_live_slot_whose_stored_copy_has_ended() {
    let (sb, accounts) = ended_fleet([Some(-1), Some(-1), Some(30)]);
    sb.ok(&["switch", "1"]);
    classic(&sb);
    sb.server.set_usage("at-1", 99.0, 40.0);
    sb.server.set_usage("at-2", 0.0, 0.0);
    sb.server.set_usage("at-3", 50.0, 10.0);
    std::fs::remove_file(sb.data().join("cache/usage.json")).ok();
    let out = sb.run(&["auto", "--once", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    assert_eq!(event(&events(&stdout(&out)), "switch")["to"], json!({"number": 3, "email": accounts[2].email}));
}

#[test]
fn auto_human_output_reads_as_a_log() {
    let Fleet { sb, a, b } = two_accounts("linux");
    classic(&sb);
    sb.server.set_usage("at-b1", 95.0, 40.0);
    sb.server.set_usage("at-a1", 10.0, 5.0);
    let out = sb.run(&["auto", "--once", "--dry-run"]);
    let text = stdout(&out);
    assert!(
        text.contains(&format!("Account-2 ({}): 5h 95% used (switch at 90%) | others: #1: 5h 10% · 7d 5%", b.email)),
        "{text}"
    );
    assert!(
        text.contains(&format!("[dry-run] would switch Account-2 -> Account-1 ({}) (proactive)", a.email)),
        "{text}"
    );
}

// -- opt in to the soonest reset --------------------------------

#[test]
fn weekly_first_can_be_configured_to_use_an_account_to_its_limit() {
    let (sb, accounts) = three_weekly_accounts();
    sb.ok(&["config", "set", "autoswitch.strategy", "weekly-first"]);
    sb.ok(&["config", "set", "autoswitch.threshold", "99.9"]);
    // Account 1 has the most quota left but resets last; account 2 has
    // less left but its week ends tomorrow, so its quota is the one that
    // would otherwise go to waste.
    sb.server.set_weekly("at-1", 10.0, 5 * 86400, None);
    sb.server.set_weekly("at-2", 40.0, 86400, None);
    sb.server.set_weekly("at-3", 97.0, 3 * 86400, None);
    let out = sb.run(&["auto", "--once", "--json"]);
    assert_eq!(out.status.code(), Some(2), "{}", stdout(&out));
    let ev = events(&stdout(&out));
    assert_eq!(event(&ev, "poll")["threshold"].as_f64(), Some(99.9));
    assert_eq!(event(&ev, "no-switch")["detail"], "7d 97% < 99.9%");

    // Out of quota: move, and move to the account whose week ends soonest.
    sb.server.set_weekly("at-3", 100.0, 3 * 86400, None);
    let cache = sb.data().join("cache/usage.json");
    std::fs::remove_file(&cache).unwrap();
    let out = sb.run(&["auto", "--once", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    let ev = events(&stdout(&out));
    let switch = event(&ev, "switch");
    assert_eq!(switch["trigger"], "at-limit");
    assert_eq!(switch["to"], json!({"number": 2, "email": accounts[1].email}));
    assert!(sb.live_credentials().contains("rt-2"));
}

#[test]
fn a_spent_model_limit_switches_even_when_the_week_has_room() {
    let (sb, accounts) = three_weekly_accounts();
    // The active account has most of its week left, but Fable is spent.
    sb.server.set_weekly("at-3", 60.0, 3 * 86400, Some(100.0));
    // Account 2's week ends soonest, but its Fable is spent too: not a target.
    sb.server.set_weekly("at-2", 20.0, 86400, Some(100.0));
    sb.server.set_weekly("at-1", 30.0, 5 * 86400, Some(40.0));
    // With model limits switched off there is nothing to leave for.
    let out = sb.run(&["auto", "--once", "--json", "--dry-run"]);
    assert_eq!(out.status.code(), Some(2), "{}", stdout(&out));
    sb.ok(&["config", "set", "autoswitch.model", "all"]);
    let out = sb.run(&["auto", "--once", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    let ev = events(&stdout(&out));
    assert_eq!(event(&ev, "poll")["windowsPct"]["3"]["Fable"].as_f64(), Some(100.0));
    let switch = event(&ev, "switch");
    assert_eq!(switch["trigger"], "at-limit");
    assert_eq!(switch["to"], json!({"number": 1, "email": accounts[0].email}));
}

// -- limit watch ----------------------------------------------------------------------

#[test]
fn a_limit_reported_by_claude_code_switches_at_once_without_waiting_for_a_usage_read() {
    let (sb, accounts) = three_weekly_accounts();
    sb.ok(&["config", "set", "autoswitch.limitWatch", "on"]);
    sb.ok(&["config", "set", "autoswitch.threshold", "99.9"]);
    sb.ok(&["config", "set", "autoswitch.strategy", "weekly-first"]);
    // The usage endpoint still says there is room (its figures lag, and it
    // can only be asked a few dozen times an hour)...
    sb.server.set_weekly("at-3", 99.0, 3 * 86400, None);
    sb.server.set_weekly("at-2", 40.0, 86400, None);
    sb.ok(&["list", "--json"]);
    sb.age_roster(3600);
    assert_eq!(sb.run(&["auto", "--once", "--json"]).status.code(), Some(2));
    // ...but a running session has just been refused for quota.
    sb.claude_session("sess-1", "/work/proj", "busy");
    sb.log_limit_hit("sess-1", "/work/proj", "seven_day", 5, 3 * 86400);
    sb.server.clear_log();
    let out = sb.run(&["auto", "--once", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    let ev = events(&stdout(&out));
    let hit = event(&ev, "limit-hit");
    assert_eq!(hit["number"], "3");
    assert_eq!(hit["email"], accounts[2].email);
    assert_eq!(hit["limitType"], "seven_day");
    assert_eq!(event(&ev, "poll")["windowsPct"]["3"]["7d"].as_f64(), Some(100.0));
    let switch = event(&ev, "switch");
    assert_eq!(switch["trigger"], "at-limit");
    assert_eq!(switch["to"]["number"], 2);
    assert!(sb.live_credentials().contains("rt-2"));
    // The spent account is remembered until its reset, so nothing moves
    // back to it even though the endpoint still reports 99%.
    let state: Value =
        serde_json::from_slice(&std::fs::read(sb.data().join("autoswitch_state.json")).unwrap()).unwrap();
    assert!(state["limitHits"]["3"]["seven_day"]["resetsAt"].as_f64().unwrap() > now() as f64);
    sb.server.set_weekly("at-2", 100.0, 86400, None);
    std::fs::remove_file(sb.data().join("cache/usage.json")).unwrap();
    let out = sb.run(&["auto", "--once", "--json"]);
    let ev = events(&stdout(&out));
    assert_eq!(event(&ev, "switch")["to"]["number"], 1, "{ev:?}");
}

#[test]
fn a_limit_logged_just_after_a_switch_is_not_blamed_on_the_new_account() {
    let (sb, _) = three_weekly_accounts();
    sb.server.set_weekly("at-3", 50.0, 3 * 86400, None);
    sb.ok(&["config", "set", "autoswitch.limitWatch", "on"]);
    // The roster changed seconds ago (the accounts were just added): a
    // refusal logged now may still belong to the previous login.
    sb.claude_session("sess-1", "/work/proj", "busy");
    sb.log_limit_hit("sess-1", "/work/proj", "seven_day", 2, 3 * 86400);
    let out = sb.run(&["auto", "--once", "--json"]);
    assert_eq!(out.status.code(), Some(2), "{}", stdout(&out));
    assert!(events(&stdout(&out)).iter().all(|e| e["event"] != "limit-hit"));
    assert!(sb.live_credentials().contains("rt-3"));
}

#[test]
fn the_limit_watch_can_be_switched_off() {
    let (sb, _) = three_weekly_accounts();
    sb.server.set_weekly("at-3", 50.0, 3 * 86400, None);
    sb.age_roster(3600);
    sb.claude_session("sess-1", "/work/proj", "busy");
    sb.log_limit_hit("sess-1", "/work/proj", "seven_day", 5, 3 * 86400);
    sb.ok(&["config", "set", "autoswitch.limitWatch", "false"]);
    sb.age_roster(3600);
    let out = sb.run(&["auto", "--once", "--json"]);
    assert_eq!(out.status.code(), Some(2), "{}", stdout(&out));
}

// -- session mode and sign-in -------------------------------------------------------

/// A stand-in `claude`: answers `auth status`, performs a scripted
/// `auth login`, and otherwise reports how it was launched.
fn install_fake_claude(sb: &Sandbox) -> PathBuf {
    sb.server.set_refresh("rt-a1", "at-a1", "rt-a1");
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
  printf '{"oauthAccount": {"emailAddress": "%s", "accountUuid": "%s", "organizationUuid": "", "organizationName": ""}}' \
    "$FAKE_LOGIN_EMAIL" "$FAKE_LOGIN_UUID" > "$dir/.claude.json"
  printf '%s' "$FAKE_LOGIN_CREDS" > "$dir/.credentials.json"
  exit 0
fi
echo "LAUNCHED config=${CLAUDE_CONFIG_DIR:-default} key=${ANTHROPIC_API_KEY:-unset} args=$*"
"#;
    let path = bin.join("claude");
    std::fs::write(&path, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn with_fake_claude(sb: &Sandbox, bin: &Path, args: &[&str]) -> std::process::Command {
    let mut cmd = sb.command();
    cmd.env("PATH", format!("{}:/usr/bin:/bin", bin.display())).args(args);
    // A pipe, as a terminal would be: `login` refuses an input that could
    // never carry the sign-in code.
    cmd.stdin(std::process::Stdio::piped());
    cmd
}

#[cfg(unix)]
#[test]
fn run_launches_another_account_in_its_own_profile() {
    let Fleet { sb, a, b } = two_accounts("linux");
    let bin = install_fake_claude(&sb);
    std::fs::write(sb.home().join(".claude/settings.json"), "{}").unwrap();
    let out = with_fake_claude(&sb, &bin, &["run", "1", "--", "--resume", "-p", "hi"])
        .env("ANTHROPIC_API_KEY", "sk-ant-api03-would-override")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let profile = sb.data().join("sessions/1-alice_example.com");
    // stdout belongs to claude; cswap's notices went to stderr.
    assert_eq!(stdout(&out).trim(), format!("LAUNCHED config={} key=unset args=--resume -p hi", profile.display()));
    assert!(stderr(&out).contains(&format!("Launching Account-1 ({}) [session mode]", a.email)));
    assert!(stderr(&out).contains("Ignoring ANTHROPIC_API_KEY"));
    // The profile was seeded with account 1's login and identity.
    assert!(std::fs::read_to_string(profile.join(".credentials.json")).unwrap().contains("rt-a1"));
    let config: Value = serde_json::from_slice(&std::fs::read(profile.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(config["oauthAccount"]["emailAddress"], a.email);
    assert_eq!(config["hasCompletedOnboarding"], true);
    // Settings and chat history are shared with the default profile by link.
    assert_eq!(std::fs::read_link(profile.join("settings.json")).unwrap(), sb.home().join(".claude/settings.json"));
    assert_eq!(std::fs::read_link(profile.join("projects")).unwrap(), sb.home().join(".claude/projects"));
    // The default login was not touched.
    assert!(sb.live_credentials().contains("rt-b1"));
    assert_eq!(sb.live_config()["oauthAccount"]["emailAddress"], b.email);
}

#[cfg(unix)]
#[test]
fn run_on_the_default_account_is_plain_claude() {
    let Fleet { sb, .. } = two_accounts("linux");
    let bin = install_fake_claude(&sb);
    let out = with_fake_claude(&sb, &bin, &["run", "2"]).output().unwrap();
    assert_eq!(stdout(&out).trim(), "LAUNCHED config=default key=unset args=");
    assert!(stderr(&out).contains("already the active default login"));
    assert!(!sb.data().join("sessions").exists());
    let out = with_fake_claude(&sb, &bin, &["run", "2", "--require-session"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
}

#[cfg(unix)]
#[test]
fn run_without_an_account_uses_the_directory_mapping() {
    let Fleet { sb, .. } = two_accounts("linux");
    let bin = install_fake_claude(&sb);
    let work = sb.home().join("work");
    std::fs::create_dir_all(work.join("src")).unwrap();
    sb.ok(&["map", "1", work.to_str().unwrap()]);
    let out = with_fake_claude(&sb, &bin, &["run"]).current_dir(work.join("src")).output().unwrap();
    assert!(stdout(&out).contains("sessions/1-alice_example.com"), "{}{}", stdout(&out), stderr(&out));
    // Outside any mapping: the default account, environment untouched.
    let out = with_fake_claude(&sb, &bin, &["run"]).output().unwrap();
    assert_eq!(stdout(&out).trim(), "LAUNCHED config=default key=unset args=");
    assert!(stderr(&out).contains("No account mapped for"));
}

#[cfg(unix)]
#[test]
fn a_session_shell_cannot_mutate_accounts() {
    let Fleet { sb, .. } = two_accounts("linux");
    let bin = install_fake_claude(&sb);
    with_fake_claude(&sb, &bin, &["run", "1"]).output().unwrap();
    let profile = sb.data().join("sessions/1-alice_example.com");
    let out = sb.command().env("CLAUDE_CONFIG_DIR", &profile).args(["switch", "2"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("inside a cswap run session profile"));
}

#[cfg(unix)]
#[test]
fn login_adds_an_account_without_disturbing_the_live_one() {
    let Fleet { sb, b, .. } = two_accounts("linux");
    let bin = install_fake_claude(&sb);
    let carol = Account::new("carol@example.com", "uuid-c");
    sb.server.set_profile("at-c1", &carol);
    let out = with_fake_claude(&sb, &bin, &["login"])
        .env("FAKE_LOGIN_EMAIL", &carol.email)
        .env("FAKE_LOGIN_UUID", &carol.uuid)
        .env("FAKE_LOGIN_CREDS", credential("at-c1", "rt-c1", 3600))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("Added Account 3: carol@example.com"), "{}", stdout(&out));
    assert!(stdout(&out).contains(&format!("Claude Code is still signed in as {}", b.email)));
    assert_eq!(sb.roster()["accounts"]["3"]["uuid"], "uuid-c");
    assert!(sb.backup(3, &carol.email).contains("rt-c1"));
    // The live login and the recorded active slot did not move.
    assert!(sb.live_credentials().contains("rt-b1"));
    assert_eq!(sb.roster()["activeAccountNumber"], 2);
    // The scratch profile is gone.
    assert!(!sb.data().join("signin").exists());
    // And the new account is immediately usable.
    assert_eq!(sb.json(&["switch", "3", "--json"])["switched"], true);
    assert!(sb.live_credentials().contains("rt-c1"));
}

#[cfg(unix)]
#[test]
fn login_refuses_a_sign_in_as_the_wrong_account() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    let bin = install_fake_claude(&sb);
    // Asked to re-login account 1, but the browser signed in someone else.
    let out = with_fake_claude(&sb, &bin, &["login", "1"])
        .env("FAKE_LOGIN_EMAIL", "mallory@example.com")
        .env("FAKE_LOGIN_UUID", "uuid-m")
        .env("FAKE_LOGIN_CREDS", credential("at-m", "rt-m", 3600))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("You signed in as mallory@example.com"), "{}", stderr(&out));
    assert!(sb.backup(1, &a.email).contains("rt-a1"));
    // A cancelled sign-in changes nothing either.
    let out = with_fake_claude(&sb, &bin, &["login"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("did not complete (exit 7)"));
    assert_eq!(sb.roster()["sequence"], json!([1, 2]));
}

#[cfg(unix)]
#[test]
fn relogin_replaces_a_dead_stored_login() {
    let Fleet { sb, a, .. } = two_accounts("linux");
    let bin = install_fake_claude(&sb);
    sb.server.set_profile("at-a9", &a);
    let out = with_fake_claude(&sb, &bin, &["login", "1"])
        .env("FAKE_LOGIN_EMAIL", &a.email)
        .env("FAKE_LOGIN_UUID", &a.uuid)
        .env("FAKE_LOGIN_CREDS", credential("at-a9", "rt-a9", 3600))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("Updated credentials for Account 1"));
    assert!(sb.backup(1, &a.email).contains("rt-a9"));
    assert_eq!(sb.roster()["sequence"], json!([1, 2]));
}

#[cfg(unix)]
#[test]
fn a_reported_limit_shows_in_the_listing_and_steers_manual_switching() {
    let (sb, _) = three_weekly_accounts();
    sb.ok(&["config", "set", "autoswitch.limitWatch", "on"]);
    sb.ok(&["config", "set", "autoswitch.strategy", "weekly-first"]);
    sb.server.set_weekly("at-3", 99.0, 3 * 86400, None);
    sb.server.set_weekly("at-2", 40.0, 86400, None);
    sb.server.set_weekly("at-1", 10.0, 5 * 86400, None);
    sb.ok(&["list", "--json"]);
    sb.age_roster(3600);
    sb.claude_session("sess-1", "/work/proj", "busy");
    sb.log_limit_hit("sess-1", "/work/proj", "seven_day", 5, 3 * 86400);
    // Record the refusal without acting on it.
    sb.ok(&["config", "set", "autoswitch.cooldownSeconds", "300"]);
    sb.age_roster(3600);
    let out = sb.run(&["auto", "--once", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    // Now on account 2. The listing says why 3 is out, though the usage
    // endpoint still reports 99% for it.
    let human = sb.ok(&["list", "--cached"]);
    assert!(human.contains("limit: weekly limit hit   resets"), "{human}");
    let list = sb.json(&["list", "--cached", "--json"]);
    assert_eq!(list["accounts"][2]["limitHits"][0]["limitType"], "seven_day");
    assert!(list["accounts"][1].get("limitHits").is_none());
    // And `next-available` rotation skips it: 2 -> 3 is refused, so 1.
    let result = sb.json(&["switch", "--strategy", "next-available", "--json"]);
    assert_eq!(result["to"]["number"], 1, "{result}");
    assert!(result["warnings"][0].as_str().unwrap().contains("Skipped Account-3 (at 5h/7d limit)"), "{result}");
}

#[test]
fn auto_respects_another_live_engine() {
    let Fleet { sb, .. } = two_accounts("linux");
    let lock = std::fs::File::create(sb.data().join(".auto-live.lock")).unwrap();
    lock.try_lock().unwrap();
    let out = sb.run(&["auto", "--json", "--once"]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(event(&events(&stdout(&out)), "no-switch")["reason"], "standby");
    drop(lock);
    assert_eq!(sb.run(&["auto", "--once"]).status.code(), Some(2));
}

// -- add takes its slot at write time -------------------------------------------------

/// A `cswap add` paused at its question, so the account list can change
/// underneath it before it is answered.
struct Asked {
    child: std::process::Child,
    seen: std::sync::Arc<std::sync::Mutex<String>>,
    reader: Option<std::thread::JoinHandle<()>>,
}

fn spawn_asked(sb: &Sandbox, args: &[&str]) -> Asked {
    use std::io::Read;
    use std::process::Stdio;
    let mut child =
        sb.command().args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let drain = |mut pipe: std::process::ChildStdout| {
        let sink = seen.clone();
        std::thread::spawn(move || {
            let mut chunk = [0u8; 1024];
            while let Ok(n) = pipe.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                sink.lock().unwrap().push_str(&String::from_utf8_lossy(&chunk[..n]));
            }
        })
    };
    let reader = drain(child.stdout.take().unwrap());
    // stderr is drained too, into the same buffer: the refusal a test looks
    // for may be printed there.
    let mut err_pipe = child.stderr.take().unwrap();
    let sink = seen.clone();
    std::thread::spawn(move || {
        let mut chunk = [0u8; 1024];
        while let Ok(n) = err_pipe.read(&mut chunk) {
            if n == 0 {
                break;
            }
            sink.lock().unwrap().push_str(&String::from_utf8_lossy(&chunk[..n]));
        }
    });
    Asked { child, seen, reader: Some(reader) }
}

impl Asked {
    fn wait_for(&self, needle: &str) {
        for _ in 0..400 {
            if self.seen.lock().unwrap().contains(needle) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!("never saw {needle:?} in {:?}", self.seen.lock().unwrap());
    }

    fn answer(mut self, text: &str) -> std::process::Output {
        use std::io::Write;
        self.child.stdin.as_mut().unwrap().write_all(text.as_bytes()).unwrap();
        drop(self.child.stdin.take());
        let status = self.child.wait().unwrap();
        self.reader.take().unwrap().join().unwrap();
        let stdout = self.seen.lock().unwrap().clone().into_bytes();
        std::process::Output { status, stdout, stderr: Vec::new() }
    }
}

/// Sign in as a third, unmanaged account, ready to be added.
fn third_login(sb: &Sandbox) -> Account {
    let carol = Account::new("carol@example.com", "uuid-carol");
    sb.login_as(&carol, &credential("at-c1", "rt-c1", 7200));
    sb.server.set_profile("at-c1", &carol);
    carol
}

#[cfg(unix)]
#[test]
fn add_slot_refuses_an_account_added_during_the_question() {
    let Fleet { sb, b, .. } = two_accounts("linux");
    let carol = third_login(&sb);
    // Slot 2 is bob's, so the add asks before overwriting it.
    let asked = spawn_asked(&sb, &["add", "--slot", "2"]);
    asked.wait_for("Overwrite slot 2?");
    // Meanwhile, another terminal adds the same login at slot 4.
    sb.ok(&["add", "--slot", "4", "--yes"]);
    let out = asked.answer("y\n");
    assert_eq!(out.status.code(), Some(1));
    assert!(stdout(&out).contains("Slot 4 now holds carol@example.com"), "{}", stdout(&out));
    let roster = sb.roster();
    let mut slots: Vec<&String> = roster["accounts"].as_object().unwrap().keys().collect();
    slots.sort();
    assert_eq!(slots, ["1", "2", "4"], "{roster}");
    assert!(sb.backup(2, &b.email).contains("rt-b1"), "slot 2 was not overwritten");
    assert!(sb.backup(4, &carol.email).contains("rt-c1"));
}

#[cfg(unix)]
#[test]
fn add_refuses_an_account_list_removed_during_the_question() {
    let Fleet { sb, .. } = two_accounts("linux");
    third_login(&sb);
    let asked = spawn_asked(&sb, &["add", "--slot", "2"]);
    asked.wait_for("Overwrite slot 2?");
    std::fs::remove_dir_all(sb.data()).unwrap();
    let out = asked.answer("y\n");
    assert_eq!(out.status.code(), Some(1));
    assert!(stdout(&out).contains("account list was removed"), "{}", stdout(&out));
}

#[cfg(unix)]
#[test]
fn add_asks_without_holding_the_lock() {
    let Fleet { sb, .. } = two_accounts("linux");
    third_login(&sb);
    // Another cswap holding the data lock must not block the question: the
    // answer below cancels before the lock is ever wanted.
    let lock = std::fs::File::create(sb.data().join(".lock")).unwrap();
    lock.try_lock().unwrap();
    let asked = spawn_asked(&sb, &["add", "--slot", "2"]);
    asked.wait_for("Overwrite slot 2?");
    let out = asked.answer("n\n");
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("Cancelled"), "{}", stdout(&out));
    drop(lock);
}

#[cfg(unix)]
#[test]
fn api_key_session_keeps_the_default_login_and_has_no_seed() {
    let Fleet { sb, .. } = two_accounts("linux");
    let bin = install_fake_claude(&sb);
    let key = "sk-ant-api03-test-0123456789abcdefghij";
    sb.ok(&["add-token", key, "--email", "ci@example.com"]);
    let out = with_fake_claude(&sb, &bin, &["run", "3", "--require-session", "--", "--resume"])
        .env("ANTHROPIC_BASE_URL", "https://example.invalid")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains(&format!("key={key} args=--resume")));
    let dir = sb.data().join("sessions/3-ci_example.com");
    assert!(!dir.join(".credentials.json").exists());
    let doc = std::fs::read_to_string(dir.join(".claude.json")).unwrap();
    assert!(!doc.contains(key));
    assert!(doc.contains("0123456789abcdefghij"));
    assert!(sb.live_credentials().contains("rt-b1"));
}

#[cfg(unix)]
#[test]
fn rejected_session_login_is_not_seeded_or_rotated_to() {
    let Fleet { sb, .. } = two_accounts("linux");
    let bin = install_fake_claude(&sb);
    sb.server.set_refresh_dead("rt-a1");
    let out = with_fake_claude(&sb, &bin, &["run", "1"]).output().unwrap();
    assert!(!out.status.success());
    assert!(stderr(&out).contains("cswap login 1"));
    assert!(!sb.data().join("sessions/1-alice_example.com/.credentials.json").exists());
    sb.run(&["switch"]);
    assert!(sb.live_credentials().contains("rt-b1"));
}

#[cfg(unix)]
#[test]
fn unreadable_session_record_blocks_reseeding() {
    let Fleet { sb, .. } = two_accounts("linux");
    let bin = install_fake_claude(&sb);
    let dir = sb.data().join("sessions/1-alice_example.com");
    std::fs::create_dir_all(dir.join("sessions")).unwrap();
    std::fs::write(dir.join("sessions/12.json"), "{").unwrap();
    std::fs::write(dir.join(".credentials.json"), "previous").unwrap();
    let out = with_fake_claude(&sb, &bin, &["run", "1"]).output().unwrap();
    assert!(!out.status.success());
    assert_eq!(std::fs::read_to_string(dir.join(".credentials.json")).unwrap(), "previous");
    assert_eq!(sb.server.count("POST token"), 0);
}
