//! End-to-end tests of `cswap tokens`: the real binary, in a sandbox, reading
//! transcripts and a switch log written the way Claude Code and cswap write
//! them.

mod common;

use std::path::{Path, PathBuf};
use std::process::Output;

use common::*;
use serde_json::{json, Value};

/// Run with the clock in UTC, so that the report's times and the log's
/// stamps do not depend on where the tests run.
fn run(sb: &Sandbox, args: &[&str]) -> Output {
    sb.command().env("TZ", "UTC").args(args).output().unwrap()
}

fn ok(sb: &Sandbox, args: &[&str]) -> String {
    let out = run(sb, args);
    assert!(out.status.success(), "cswap {args:?} failed\nstdout: {}\nstderr: {}", stdout(&out), stderr(&out));
    stdout(&out)
}

fn at(ms: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp_millis(ms).unwrap()
}

/// A transcript timestamp, as Claude Code writes it.
fn iso(ms: i64) -> String {
    at(ms).format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn user(ms: i64, cwd: Option<&str>) -> Value {
    let mut record = json!({
        "type": "user", "timestamp": iso(ms), "sessionId": "ignored",
        "message": {"role": "user", "content": "zebra-prompt-text"},
    });
    if let Some(cwd) = cwd {
        record["cwd"] = json!(cwd);
    }
    record
}

fn tool_result(ms: i64) -> Value {
    json!({
        "type": "user", "timestamp": iso(ms),
        "message": {"role": "user", "content": [{"type": "tool_result", "content": "zebra-tool-output"}]},
    })
}

/// A reply with usage `[input, cache read, cache write, output]`.
fn reply(ms: i64, id: &str, model: &str, [input, cache_read, cache_write, output]: [u64; 4]) -> Value {
    json!({
        "type": "assistant", "timestamp": iso(ms), "requestId": "ignored",
        "message": {
            "id": id, "model": model, "role": "assistant",
            "content": [{"type": "text", "text": "zebra-reply-text"}],
            "usage": {
                "input_tokens": input, "cache_read_input_tokens": cache_read,
                "cache_creation_input_tokens": cache_write, "output_tokens": output,
            },
        },
    })
}

fn owner(account: &str, org: &str) -> Value {
    json!({"type": "session-owner", "accountUuid": account, "organizationUuid": org})
}

fn projects(sb: &Sandbox) -> PathBuf {
    sb.home().join(".claude/projects")
}

fn write(path: &Path, records: &[Value]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let text: String = records.iter().map(|record| format!("{record}\n")).collect();
    std::fs::write(path, text).unwrap();
}

/// Append a line to the log both tools share, stamped as they stamp it
/// (local time, which is UTC here).
fn log(sb: &Sandbox, ms: i64, message: &str) {
    use std::io::Write;
    let line = format!("{} - INFO - {message}\n", at(ms).format("%Y-%m-%d %H:%M:%S,%3f"));
    let path = sb.data().join("claude-swap.log");
    std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap().write_all(line.as_bytes()).unwrap();
}

const OPUS: &str = "claude-opus-5-5";
const HAIKU: &str = "claude-haiku-4-5";

#[test]
fn the_report_lists_totals_per_account_and_recent_prompts() {
    let Fleet { sb, a, b } = two_accounts("linux");
    // Two hours ago, on the minute.
    let t = (now_ms() / 60_000 - 120) * 60_000;
    let s = |seconds: i64| t + seconds * 1000;
    log(&sb, s(150), "Switched from account 1 to 2");

    let home = sb.home();
    let project = projects(&sb).join("-work-cswaprust");
    write(
        &project.join("sess-a.jsonl"),
        &[
            user(s(0), Some("/work/cswaprust")),
            reply(s(5), "a1", OPUS, [200, 400_000, 22_300, 2_000]),
            // One response is written once per content block.
            reply(s(6), "a1", OPUS, [200, 400_000, 22_300, 2_000]),
            tool_result(s(20)),
            reply(s(25), "a2", OPUS, [200, 422_500, 0, 2_300]),
            // Answered across the switch at +150: the first request left on
            // account 1, the second ten seconds after the switch.
            user(s(100), Some("/work/client-app-frontend-monorepo/")),
            reply(s(105), "a3", OPUS, [100, 1_000_000, 48_900, 12_000]),
            tool_result(s(160)),
            reply(s(165), "a4", HAIKU, [1_000, 1_050_000, 5_000, 3_820]),
        ],
    );
    write(
        &project.join("sess-b.jsonl"),
        &[
            user(s(400), Some(home.to_str().unwrap())),
            reply(s(401), "b1", "claude-sonnet-4-5-20250929", [812, 0, 0, 96]),
            user(s(500), None),
            reply(s(501), "b2", "claude-fable-5-2", [7_600, 70_000, 0, 500]),
            reply(s(502), "b3", "claude-fable-5-2", [7_600, 70_000, 0, 500]),
            reply(s(503), "b4", "claude-fable-5-2", [7_600, 70_000, 0, 500]),
        ],
    );
    // A subagent's requests join the prompt its session was answering.
    write(
        &project.join("sess-b/subagents/agent-1.jsonl"),
        &[user(s(504), None), reply(s(505), "b5", "claude-fable-5-2", [7_600, 70_000, 0, 500])],
    );

    let when = |seconds: i64| at(s(seconds)).format("%m-%d %H:%M").to_string();
    let expected = format!(
        "\
Tokens from this computer's Claude Code logs, last 24h (sent = input + cache read + cache write; received = output)
Per-account figures are an estimate: each request is credited from cswap's switch log, and the server's usage reading wins where they disagree.
  account       sent  received  prompts  calls cache hit
  #1            1.9M     16.3k        2      3       96%
  #2            1.4M      5.9k        3      6       97%

  time        acct   project          model      calls     sent    recv peak ctx
  {} #1     cswaprust        opus 5.5       2   845.2k    4.3k   422.7k
  {} #1>2   client-app-front opus 5.5,h     2     2.1M   15.8k     1.1M
  {} #2     ~                sonnet-4 5     1      812      96      812
  {} #2                      fable 5.2      4   310.4k    2.0k    77.6k
1 calls (1.1M sent) left within 60s after a switch. They are credited to the new account, assuming Claude Code picked up the new login at once.
acct \"1>2\": a switch happened while that prompt was being answered; each request is credited to the account it was sent on.
Only this computer is visible; claude.ai or other machines on the same accounts are not.
",
        when(0),
        when(100),
        when(400),
        when(500)
    );
    assert_eq!(ok(&sb, &["tokens", "--limit", "4"]), expected);

    // The limit trims the list, never the totals; zero lists nothing, and
    // then nothing shown is split.
    let last_two = ok(&sb, &["tokens", "--lim=2"]);
    let expected_rows: Vec<&str> = expected.lines().collect();
    let rows: Vec<&str> = last_two.lines().collect();
    assert_eq!(rows[..7], expected_rows[..7]);
    assert_eq!(rows[7..], [&expected_rows[9..11], &expected_rows[11..12], &expected_rows[13..]].concat());
    let totals_only = ok(&sb, &["tokens", "--limit", "0"]);
    assert_eq!(
        totals_only.lines().collect::<Vec<_>>(),
        [&expected_rows[..5], &expected_rows[11..12], &expected_rows[13..]].concat()
    );
    assert_eq!(ok(&sb, &["tokens", "--limit", "-3"]), totals_only);
    // A window that ends before the fixture began shows no data at all.
    let narrow = ok(&sb, &["tokens", "--hours", "0.5"]);
    assert_eq!(narrow.lines().count(), 4);
    assert!(narrow.starts_with("Tokens from this computer's Claude Code logs, last 0.5h (sent"));

    // Only counts are kept: no text, no path, no address.
    let cache = std::fs::read_to_string(sb.data().join("cache/tokens_ledger.json")).unwrap();
    let home_text = home.to_string_lossy();
    for secret in ["zebra", "/work", "-work-cswaprust", home_text.as_ref(), a.email.as_str(), b.email.as_str()] {
        assert!(!cache.contains(secret), "the cache holds {secret:?}");
    }
    assert!(cache.starts_with("{\"version\":4,\"files\":{\""));
    for name in ["\"cswaprust\"", "\"client-app-frontend-monorepo\"", "\"~\""] {
        assert!(cache.contains(name), "{name}");
    }
}

#[test]
fn the_json_document_is_stable_and_credits_run_sessions() {
    let Fleet { sb, .. } = two_accounts("linux");
    // Account 2 (uuid-b in org-b) is the live login and nothing was switched.
    let now = now_ms() / 1000 * 1000;
    let s = |seconds: i64| now + seconds * 1000;
    let project = projects(&sb).join("-work-app");
    write(
        &project.join("main.jsonl"),
        &[
            owner("uuid-b", "org-b"),
            // Three hours back: outside the window asked for below.
            user(s(-10_800), Some("/work/app")),
            reply(s(-10_790), "old", OPUS, [1_000, 0, 0, 10]),
            user(s(-1_800), Some("/work/app")),
            reply(s(-1_795), "m1", OPUS, [10, 800, 90, 40]),
            tool_result(s(-1_790)),
            reply(s(-1_785), "m2", HAIKU, [5, 900, 15, 2]),
        ],
    );
    // What `cswap run 1` leaves in the shared history: a session owned by
    // account 1 while account 2 is the default login.
    write(
        &project.join("run.jsonl"),
        &[owner("uuid-a", ""), user(s(-600), Some("/work/naïve")), reply(s(-599), "r1", OPUS, [7, 0, 0, 3])],
    );

    let expected = format!(
        r#"{{
  "schemaVersion": 1,
  "hours": 1.5,
  "accountsEstimated": true,
  "totals": {{
    "2": {{
      "sent": 1820,
      "received": 42,
      "calls": 2,
      "prompts": 1,
      "cacheRead": 1700,
      "uncertainCalls": 0,
      "uncertainSent": 0
    }},
    "1": {{
      "sent": 7,
      "received": 3,
      "calls": 1,
      "prompts": 1,
      "cacheRead": 0,
      "uncertainCalls": 0,
      "uncertainSent": 0
    }}
  }},
  "prompts": [
    {{
      "ts": "{}",
      "account": "2",
      "accounts": {{
        "2": {{
          "calls": 2,
          "sent": 1820,
          "received": 42
        }}
      }},
      "project": "app",
      "calls": 2,
      "sent": 1820,
      "received": 42,
      "cacheRead": 1700,
      "peakContext": 920,
      "models": {{
        "claude-opus-5-5": 1,
        "claude-haiku-4-5": 1
      }}
    }},
    {{
      "ts": "{}",
      "account": "1",
      "accounts": {{
        "1": {{
          "calls": 1,
          "sent": 7,
          "received": 3
        }}
      }},
      "project": "na\u00efve",
      "calls": 1,
      "sent": 7,
      "received": 3,
      "cacheRead": 0,
      "peakContext": 7,
      "models": {{
        "claude-opus-5-5": 1
      }}
    }}
  ]
}}
"#,
        at(s(-1_800)).format("%Y-%m-%dT%H:%M:%SZ"),
        at(s(-600)).format("%Y-%m-%dT%H:%M:%SZ")
    );
    assert_eq!(ok(&sb, &["tokens", "--json", "--hours", "1.5"]), expected);

    // The list is cut to the most recent prompts; the totals are not.
    let document: Value = serde_json::from_str(&expected).unwrap();
    let last: Value = serde_json::from_str(&ok(&sb, &["tokens", "--json", "--hours=1.5", "--limit", "1"])).unwrap();
    assert_eq!(last["totals"], document["totals"]);
    assert_eq!(last["prompts"], json!([document["prompts"][1]]));
    // The default window is a day, written as a float, and takes in the
    // older prompt. Too long a window is clamped to the eight days kept.
    let day: Value = serde_json::from_str(&ok(&sb, &["tokens", "--json"])).unwrap();
    assert_eq!(day["hours"].to_string(), "24.0");
    assert_eq!(day["prompts"].as_array().unwrap().len(), 3);
    assert_eq!(day["totals"]["2"]["calls"], 3);
    assert!(ok(&sb, &["tokens", "--json", "--hours", "1000"]).contains("\n  \"hours\": 192.0,\n"));
}

#[test]
fn a_switch_made_by_cswap_is_read_back_from_its_log() {
    let Fleet { sb, .. } = two_accounts("linux");
    let project = projects(&sb).join("-work-app");
    let before = now_ms();
    write(
        &project.join("s.jsonl"),
        &[user(before - 100_000, Some("/work/app")), reply(before - 99_000, "m1", OPUS, [10, 0, 0, 1])],
    );
    // Account 2 is live; this writes "Switched from account 2 to 1".
    ok(&sb, &["switch", "1"]);
    let after = now_ms() + 5;
    write(&project.join("t.jsonl"), &[user(after, Some("/work/app")), reply(after + 1, "m2", OPUS, [20, 0, 0, 2])]);

    let document: Value = serde_json::from_str(&ok(&sb, &["tokens", "--json"])).unwrap();
    let accounts: Vec<&str> =
        document["prompts"].as_array().unwrap().iter().map(|p| p["account"].as_str().unwrap()).collect();
    assert_eq!(accounts, ["2", "1"]);
    assert_eq!(document["totals"]["2"]["sent"], 10);
    assert_eq!(document["totals"]["1"]["sent"], 20);
    // Sent moments after the switch: credited to the new account, and said
    // to rest on Claude Code having picked the new login up at once.
    assert_eq!(document["totals"]["1"]["uncertainCalls"], 1);
    assert_eq!(document["totals"]["2"]["uncertainCalls"], 0);
}

#[test]
fn no_data_usage_errors_and_help() {
    let sb = Sandbox::new("linux");
    // Nothing managed and Claude Code never ran: the frame of the report,
    // exit 0, and nothing created.
    let empty = ok(&sb, &["tokens"]);
    assert_eq!(
        empty,
        "\
Tokens from this computer's Claude Code logs, last 24h (sent = input + cache read + cache write; received = output)
Per-account figures are an estimate: each request is credited from cswap's switch log, and the server's usage reading wins where they disagree.
  account       sent  received  prompts  calls cache hit
Only this computer is visible; claude.ai or other machines on the same accounts are not.
"
    );
    assert!(!sb.data().exists());
    assert_eq!(
        serde_json::from_str::<Value>(&ok(&sb, &["tokens", "--json"])).unwrap(),
        json!({"schemaVersion": 1, "hours": 24.0, "accountsEstimated": true, "totals": {}, "prompts": []})
    );
    // Abbreviated options, and a window clamped at both ends.
    assert!(ok(&sb, &["tokens", "--hour", "2", "--lim", "0"]).contains(", last 2h (sent"));
    assert!(ok(&sb, &["tokens", "--hours", "0"]).contains(", last 0.1h (sent"));
    assert!(ok(&sb, &["tokens", "--hours=1e9"]).contains(", last 192h (sent"));

    // With no managed login the account is unknown.
    write(
        &projects(&sb).join("-work-app/s.jsonl"),
        &[user(now_ms() - 5_000, Some("/work/app")), reply(now_ms() - 4_000, "m1", OPUS, [1_500, 0, 0, 2])],
    );
    let unknown = ok(&sb, &["tokens"]);
    assert!(unknown.contains("\n  #?            1.5k         2        1      1        0%\n"), "{unknown}");
    assert!(unknown.contains(" #?     app              opus 5.5       1     1.5k       2     1.5k\n"), "{unknown}");

    for (args, message) in [
        (vec!["tokens", "--hours", "x"], "argument --hours: invalid float value: 'x'"),
        (vec!["tokens", "--limit", "1.5"], "argument --limit: invalid int value: '1.5'"),
        (vec!["tokens", "--limit"], "argument --limit: expected one argument"),
        (vec!["tokens", "extra"], "unrecognized arguments: extra"),
        (vec!["tokens", "--debug"], "unrecognized arguments: --debug"),
        (vec!["tokens", "--h"], "ambiguous option: --h could match --help, --hours"),
    ] {
        let out = run(&sb, &args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(stderr(&out).contains(message), "{args:?}: {}", stderr(&out));
        assert!(stdout(&out).is_empty());
    }
    // It is its own command: it has to come first.
    assert_eq!(run(&sb, &["--json", "tokens"]).status.code(), Some(2));

    let help = ok(&sb, &["tokens", "--help"]);
    assert!(help.starts_with("usage: cswap tokens [-h] [--hours HOURS] [--limit LIMIT] [--json]\n"));
    assert!(help.contains("  --hours HOURS  look back this many hours (default 24, max 192)\n"));
    assert!(ok(&sb, &["help"])
        .contains("  cswap tokens [--hours N]         tokens sent/received per prompt (this computer)\n"));
}
