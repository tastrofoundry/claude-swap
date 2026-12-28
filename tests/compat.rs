//! Optional cross-implementation check. The Python CLI edits only metadata
//! in a temporary home. All test credentials use the Rust sandbox backend.
mod common;

use common::Sandbox;
use serde_json::{json, Value};
use std::process::Command;

#[test]
#[ignore = "requires the original claude-swap 1.9+ on PATH"]
fn python_and_rust_share_the_roster_settings_and_usage() {
    let sb = Sandbox::new(if cfg!(target_os = "linux") { "linux" } else { "macos" });
    let python = |args: &[&str]| {
        let output = Command::new("claude-swap")
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", sb.home())
            .env("NO_COLOR", "1")
            .current_dir(sb.home())
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {}", common::stderr(&output));
        common::stdout(&output)
    };
    python(&["config", "set", "run.shareHistory", "off"]);
    assert_eq!(sb.ok(&["config", "get", "run.shareHistory"]).trim(), "false");
    sb.ok(&["config", "set", "run.shareHistory", "on"]);
    assert_eq!(python(&["config", "get", "run.shareHistory"]).trim(), "true");

    sb.ok(&["add-token", "sk-ant-oat01-fake-account", "--email", "test@example.com"]);
    python(&["alias", "1", "example"]);
    assert!(sb.ok(&["alias"]).contains("example (test@example.com)"));
    sb.ok(&["threshold", "example", "87"]);
    assert!(python(&["threshold"]).contains("87%"));
    python(&["priority", "1", "7"]);
    assert_eq!(sb.roster()["accounts"]["1"]["priority"], 7);

    let file = sb.home().join("usage.json");
    let usage = json!({"schemaVersion":1,"accounts":[{
        "email":"test@example.com","organizationUuid":"","usageStatus":"ok",
        "usageAgeSeconds":10,"usage":{"fiveHour":{"pct":21.0},"sevenDay":{"pct":47.0}}
    }]});
    std::fs::write(&file, usage.to_string()).unwrap();
    python(&["import-usage", "usage.json", "--hold", "120"]);
    let data: Value = sb.json(&["list", "--cached", "--json"]);
    assert_eq!(data["accounts"][0]["usage"]["fiveHour"]["pct"], 21.0);
    std::fs::write(&file, data.to_string()).unwrap();
    python(&["import-usage", "usage.json", "--hold", "0"]);
}
