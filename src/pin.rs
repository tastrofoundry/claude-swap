//! The optional proxy belongs to claude-swap. Once it has run, ids in
//! existing logins may still be pinned, even after clearing the pin.
use crate::{paths, platform::Platform, proc, settings::Settings, style};
use std::process::Command;

fn needs_upstream(argv: &[String]) -> bool {
    match argv.first().map(String::as_str) {
        Some("pin") => return true,
        Some("help" | "-h" | "--help" | "--version" | "tokens" | "config" | "upgrade") => return false,
        _ => {}
    }
    let root = paths::backup_root(Platform::detect());
    [root, paths::legacy_backup_root()].iter().any(|dir| {
        dir.join("pin-proxy").is_dir()
            || (!dir.join("pin-cleared").exists() && Settings::load(dir).is_set("remoteControl.pinnedEmail"))
    })
}

pub fn dispatch(argv: &[String]) -> Option<i32> {
    if !needs_upstream(argv) {
        return None;
    }
    if argv.iter().take_while(|s| s.as_str() != "--").any(|s| s == "--cached") {
        style::error("A pinned profile requires claude-swap, which does not support --cached. No usage was fetched.");
        return Some(1);
    }
    let Some(path) = proc::which("claude-swap") else {
        style::error("Remote Control pinning requires claude-swap 1.9+ with the pin extra on PATH.");
        return Some(1);
    };
    let version = Command::new(&path)
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok());
    let supported = version
        .as_deref()
        .and_then(|v| v.strip_prefix("claude-swap "))
        .and_then(|v| {
            let mut parts = v.trim().split('.');
            Some((parts.next()?.parse::<u32>().ok()?, parts.next()?.parse::<u32>().ok()?))
        })
        .is_some_and(|v| v >= (1, 9));
    if !supported {
        style::error("This operation requires claude-swap 1.9+ with the pin extra. Check claude-swap --version.");
        return Some(1);
    }
    #[cfg(debug_assertions)]
    if !(argv.first().is_some_and(|v| v == "pin") && argv.len() == 2 && matches!(argv[1].as_str(), "--help" | "-h"))
        && std::env::var("CSWAP_ALLOW_REAL_PIN").as_deref() != Ok("1")
    {
        style::error(
            "The upstream pin proxy uses real system services. Use a release build or set CSWAP_ALLOW_REAL_PIN=1.",
        );
        return Some(1);
    }
    let mut cmd = Command::new(path);
    cmd.args(argv);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        style::error(&format!("Could not launch claude-swap: {}", cmd.exec()));
        Some(1)
    }
    #[cfg(not(unix))]
    {
        Some(cmd.status().ok().and_then(|s| s.code()).unwrap_or(1))
    }
}
