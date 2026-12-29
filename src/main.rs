//! cswap: a fast multi-account switcher for Claude Code.
//!
//! A Rust port of claude-swap (https://github.com/realiti4/claude-swap) that
//! shares its data directory and file formats, so the two tools are drop-in
//! replacements for each other.

mod accounts;
mod app;
mod appearance;
mod autoswitch;
mod cli;
mod collect;
mod creds;
#[cfg(unix)]
mod dashboard;
mod desktop;
mod display;
mod error;
mod fsutil;
mod jsonio;
mod keychain;
mod limitwatch;
mod lock;
mod log;
mod mappings;
mod oauth;
mod paths;
mod pin;
mod plans;
mod platform;
mod proc;
mod refresh;
mod roster;
mod session;
mod settings;
mod signin;
mod store;
mod style;
mod switch;
#[cfg(unix)]
mod terminal;
mod timefmt;
mod tokens;
mod transfer;
mod usage;
mod usage_store;

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(cli::main(argv));
}
