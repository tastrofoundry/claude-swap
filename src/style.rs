//! Terminal styling and the output sink.
//!
//! Colour is decided once, from stdout: `NO_COLOR` (any value) turns it off,
//! `FORCE_COLOR` turns it on, otherwise it follows whether stdout is a
//! terminal that is not `TERM=dumb`.

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

static COLOR: OnceLock<bool> = OnceLock::new();
static LIGHT: AtomicBool = AtomicBool::new(false);
/// `cswap run` sends every notice to stderr so stdout belongs to claude.
static OUT_TO_STDERR: AtomicBool = AtomicBool::new(false);

pub fn color_enabled() -> bool {
    *COLOR.get_or_init(|| {
        if std::env::var_os("NO_COLOR").is_some() {
            return false;
        }
        if std::env::var_os("FORCE_COLOR").is_some() {
            return true;
        }
        if !std::io::stdout().is_terminal() {
            return false;
        }
        std::env::var("TERM").map(|t| t != "dumb").unwrap_or(true)
    })
}

/// Select the palette from a resolved theme name (`light` or `dark`;
/// `appearance` turns the `ui.theme` setting, `auto` included, into one
/// of those before this is called).
pub fn set_theme(theme: &str) {
    LIGHT.store(theme == "light", Ordering::Relaxed);
}

pub fn redirect_stdout_to_stderr() {
    OUT_TO_STDERR.store(true, Ordering::Relaxed);
}

fn paint(codes: &str, text: &str) -> String {
    if color_enabled() {
        format!("{codes}{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

pub fn light() -> bool {
    LIGHT.load(Ordering::Relaxed)
}

pub fn accent(text: &str) -> String {
    paint(if light() { "\x1b[38;2;149;76;42m" } else { "\x1b[38;5;173m" }, text)
}

pub fn muted(text: &str) -> String {
    paint(if light() { "\x1b[38;2;99;93;85m" } else { "\x1b[38;5;250m" }, text)
}

pub fn red(text: &str) -> String {
    paint(if light() { "\x1b[38;2;173;49;40m" } else { "\x1b[31m" }, text)
}

pub fn yellow(text: &str) -> String {
    paint(if light() { "\x1b[38;2;121;89;17m" } else { "\x1b[33m" }, text)
}

pub fn dimmed(text: &str) -> String {
    paint("\x1b[2m", text)
}

pub fn bold(text: &str) -> String {
    paint("\x1b[1m", text)
}

pub fn bold_accent(text: &str) -> String {
    if color_enabled() {
        format!("\x1b[1m{}", accent(text))
    } else {
        text.to_string()
    }
}

/// Print a line to the command's output (stdout, or stderr under `run`).
pub fn outln(text: &str) {
    if OUT_TO_STDERR.load(Ordering::Relaxed) {
        eprintln!("{text}");
    } else {
        let stdout = std::io::stdout();
        let mut lock = stdout.lock();
        // A closed pipe (`cswap list | head`) is not an error worth a panic.
        let _ = writeln!(lock, "{text}");
    }
}

/// Print without a trailing newline (prompts).
pub fn out(text: &str) {
    if OUT_TO_STDERR.load(Ordering::Relaxed) {
        eprint!("{text}");
        let _ = std::io::stderr().flush();
    } else {
        let stdout = std::io::stdout();
        let mut lock = stdout.lock();
        let _ = write!(lock, "{text}");
        let _ = lock.flush();
    }
}

#[macro_export]
macro_rules! out {
    () => { $crate::style::outln("") };
    ($($arg:tt)*) => { $crate::style::outln(&format!($($arg)*)) };
}

/// A yellow warning line on the command's output.
pub fn warning(message: &str) {
    outln(&yellow(message));
}

/// A yellow warning line on stderr.
pub fn warning_err(message: &str) {
    eprintln!("{}", yellow(message));
}

/// `Error: ...` in red on stderr.
pub fn error(message: &str) {
    eprintln!("{}", red(&format!("Error: {message}")));
}

/// Ask a question and read one line. `None` on EOF or a read error.
pub fn prompt(question: &str) -> Option<String> {
    out(question);
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim().to_string()),
    }
}

pub fn stdin_is_tty() -> bool {
    std::io::stdin().is_terminal()
}

pub fn stdout_is_tty() -> bool {
    std::io::stdout().is_terminal()
}
