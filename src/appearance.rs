//! Terminal appearance detection and theme resolution.
//!
//! Determines whether the terminal has a light or dark background by
//! querying it with OSC 11 (`ESC ] 11 ; ? BEL`) followed by DA1
//! (`ESC [ c`), reading through the ordered DA1 reply, and classifying the
//! preceding `rgb:…` reply by perceived luminance. Both the CLI printer
//! and the dashboard resolve their theme through here (upstream's
//! `appearance.py`, ported).
//!
//! The query must happen while this process owns the terminal in cooked
//! mode — before the dashboard takes the screen — or the reply is
//! reissued as keystrokes. Everything fails safe to `None` (→ resolved
//! dark): a terminal that doesn't answer, a pipe, Windows, or a parse
//! failure never blocks indefinitely and never errors.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// A terminal background, light or dark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Background {
    Light,
    Dark,
}

impl Background {
    /// The `ui.theme` spelling of this background.
    pub fn name(self) -> &'static str {
        match self {
            Background::Light => "light",
            Background::Dark => "dark",
        }
    }
}

/// OSC 11 (background colour) query, BEL-terminated.
const QUERY: &[u8] = b"\x1b]11;?\x07";
/// Primary device attributes: the ordered response boundary.
const DA1_QUERY: &[u8] = b"\x1b[c";
/// DA1 lets unsupported terminals return promptly; the cap mainly covers
/// SSH latency or a non-conforming terminal that answers neither query.
const TIMEOUT: Duration = Duration::from_secs(1);
const MAX_REPLY: usize = 256;

/// Parse an OSC 11 reply into `(r, g, b)`, each normalised to 0..1.
///
/// The full `ESC ]11;` opener and a BEL or ST terminator are required, so
/// interleaved or echoed input that merely contains `]11;rgb:` or a bare
/// `#rrggbb` is never misparsed as a background reply.
fn parse_osc11(reply: &[u8]) -> Option<(f64, f64, f64)> {
    let opener = b"\x1b]11;";
    let mut at = 0;
    while let Some(pos) = find(&reply[at..], opener) {
        let rest = &reply[at + pos + opener.len()..];
        if let Some(rgb) = parse_rgb(rest).or_else(|| parse_hex(rest)) {
            return Some(rgb);
        }
        at += pos + 1;
    }
    None
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Whether `rest` begins exactly where an OSC value ends.
fn terminated(rest: &[u8]) -> bool {
    matches!(rest.first(), Some(0x07)) || rest.starts_with(b"\x1b\\")
}

/// One `rgb:` component: 1 to 8 hex digits, scaled by their count, the
/// way xterm reports 8- and 16-bit channels alike.
fn component(text: &[u8]) -> Option<(f64, usize)> {
    let len = text.iter().take_while(|b| b.is_ascii_hexdigit()).count();
    if !(1..=8).contains(&len) {
        return None;
    }
    let digits = std::str::from_utf8(&text[..len]).ok()?;
    let value = u64::from_str_radix(digits, 16).ok()? as f64;
    Some((value / (16f64.powi(len as i32) - 1.0), len))
}

fn parse_rgb(rest: &[u8]) -> Option<(f64, f64, f64)> {
    let mut rest = rest.strip_prefix(b"rgb:")?;
    let (r, n) = component(rest)?;
    rest = rest[n..].strip_prefix(b"/")?;
    let (g, n) = component(rest)?;
    rest = rest[n..].strip_prefix(b"/")?;
    let (b, n) = component(rest)?;
    terminated(&rest[n..]).then_some((r, g, b))
}

fn parse_hex(rest: &[u8]) -> Option<(f64, f64, f64)> {
    let rest = rest.strip_prefix(b"#")?;
    let digits = rest.get(..6).filter(|d| d.iter().all(|b| b.is_ascii_hexdigit()))?;
    if !terminated(&rest[6..]) {
        return None;
    }
    let byte = |i: usize| {
        u8::from_str_radix(std::str::from_utf8(&digits[i..i + 2]).ok()?, 16).ok().map(|v| f64::from(v) / 255.0)
    };
    Some((byte(0)?, byte(2)?, byte(4)?))
}

/// Light/dark from an OSC 11 reply, or `None` if unparseable.
fn classify(reply: &[u8]) -> Option<Background> {
    let (r, g, b) = parse_osc11(reply)?;
    // BT.709-weighted brightness on gamma-encoded channels (approx.).
    let luminance = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    Some(if luminance > 0.5 { Background::Light } else { Background::Dark })
}

/// Whether `reply` holds a complete primary device-attributes response
/// (`CSI ? Ps c`). Requiring `?` keeps an echoed DA1 query (`CSI c`) from
/// looking complete; `Ps` itself may legally be empty.
fn da1_complete(reply: &[u8]) -> bool {
    let mut i = 0;
    while i < reply.len() {
        let intro = if reply[i..].starts_with(b"\x1b[") {
            2
        } else if reply[i] == 0x9b {
            1
        } else {
            i += 1;
            continue;
        };
        let params = &reply[i + intro..];
        if params.first() == Some(&b'?') {
            let body: usize =
                params[1..].iter().take_while(|b| b.is_ascii_digit() || **b == b';' || **b == b':').count();
            if params.get(1 + body) == Some(&b'c') {
                return true;
            }
        }
        i += intro;
    }
    false
}

/// The environments that never get probed: `TERM=dumb` and the Linux
/// console don't support the colour query, and tmux/screen don't pass it
/// through to the outer terminal by default. Pipes and captured output
/// are never probed either.
fn probe_blocked(term: Option<&str>, tmux: bool, sty: bool, stdin_tty: bool, stdout_tty: bool) -> bool {
    matches!(term, Some("dumb" | "linux")) || tmux || sty || !stdin_tty || !stdout_tty
}

/// Send OSC 11 + DA1 and read through the DA1 reply. `None` on any
/// failure. Terminals process queries in order, so the widely supported
/// DA1 reply marks the point after any OSC 11 reply and prevents a
/// slower colour reply from being reissued as shell input after this
/// process restores the tty.
fn query_terminal_background() -> Option<Vec<u8>> {
    let blocked = probe_blocked(
        std::env::var("TERM").ok().as_deref(),
        std::env::var_os("TMUX").is_some(),
        std::env::var_os("STY").is_some(),
        crate::style::stdin_is_tty(),
        crate::style::stdout_is_tty(),
    );
    if blocked {
        return None;
    }
    #[cfg(unix)]
    {
        query_unix()
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(unix)]
fn query_unix() -> Option<Vec<u8>> {
    /// Restores the cooked-mode termios on every way out.
    struct Restore(libc::termios);
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: restores the attributes tcgetattr returned for stdin.
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.0) };
        }
    }
    // SAFETY: tcgetattr only writes a termios into the struct it is given.
    let old = unsafe {
        let mut attr: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(libc::STDIN_FILENO, &mut attr) != 0 {
            return None;
        }
        attr
    };
    // cbreak, as tty.setcbreak sets it: no echo, no line buffering,
    // signals kept. TCSANOW, not a drain: draining first can block under
    // terminal flow control, and there is no pending output anyway.
    let mut cbreak = old;
    cbreak.c_lflag &= !(libc::ECHO | libc::ICANON);
    cbreak.c_cc[libc::VMIN] = 1;
    cbreak.c_cc[libc::VTIME] = 0;
    // SAFETY: cbreak is a valid termios for stdin.
    if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &cbreak) } != 0 {
        return None;
    }
    let _restore = Restore(old);
    let query = [QUERY, DA1_QUERY].concat();
    let mut written = 0;
    while written < query.len() {
        // SAFETY: writes query[written..] to stdout.
        let n = unsafe { libc::write(libc::STDOUT_FILENO, query[written..].as_ptr().cast(), query.len() - written) };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        written += n as usize;
    }
    let deadline = Instant::now() + TIMEOUT;
    let mut buf: Vec<u8> = Vec::new();
    while Instant::now() < deadline && buf.len() < MAX_REPLY {
        let left = deadline.saturating_duration_since(Instant::now());
        let timeout_ms = left.as_millis().min(i32::MAX as u128) as i32;
        let mut fds = [libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 }];
        // SAFETY: the one pollfd is initialised and lives for the call.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 1, timeout_ms) };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        if ready == 0 {
            break;
        }
        let mut chunk = [0u8; 32];
        // SAFETY: reads at most chunk.len() bytes into chunk.
        let n = unsafe { libc::read(libc::STDIN_FILENO, chunk.as_mut_ptr().cast(), chunk.len()) };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n as usize]);
        // Do not stop at the OSC reply: the DA1 response is the ordered
        // boundary proving no colour-query bytes are still in flight.
        if da1_complete(&buf) {
            break;
        }
    }
    (!buf.is_empty()).then_some(buf)
}

/// The terminal background, or `None` if undetectable. Cached per
/// process: the background can't change while we run, so query once.
/// Must first be called in cooked mode.
pub fn detect_terminal_background() -> Option<Background> {
    static CACHE: OnceLock<Option<Background>> = OnceLock::new();
    *CACHE.get_or_init(detect_uncached)
}

fn detect_uncached() -> Option<Background> {
    // Test seam, compiled out of release builds: the suite drives the
    // binary with captured streams, which can never answer OSC 11.
    #[cfg(debug_assertions)]
    match std::env::var("CSWAP_TEST_BG").as_deref() {
        Ok("light") => return Some(Background::Light),
        Ok("dark") => return Some(Background::Dark),
        _ => {}
    }
    query_terminal_background().and_then(|reply| classify(&reply))
}

/// Resolve a `ui.theme` setting to a concrete background: explicit
/// `light`/`dark` pass through without probing; anything else (`auto`)
/// follows detection, falling back to dark.
pub fn resolve_theme(setting: &str) -> Background {
    resolve_with(setting, detect_terminal_background)
}

fn resolve_with(setting: &str, detect: impl FnOnce() -> Option<Background>) -> Background {
    match setting {
        "light" => Background::Light,
        "dark" => Background::Dark,
        _ => detect().unwrap_or(Background::Dark),
    }
}

/// Whether the CLI should probe the terminal background before dispatch:
/// not when colours are off (nothing will render the theme anyway), not
/// for the verbs that hand the terminal to a child (`run`, `rc`,
/// `remote-control`) or never wait on it (`pin`), and not with `--json`
/// (the OSC query must never precede machine-readable output on stdout).
pub fn cli_should_probe(argv: &[String], colors_enabled: bool) -> bool {
    if !colors_enabled {
        return false;
    }
    if let Some(first) = argv.first() {
        if matches!(first.as_str(), "run" | "rc" | "remote-control" | "pin") {
            return false;
        }
    }
    !argv.iter().any(|a| a == "--json")
}

/// Resolve a theme for a plain-CLI invocation: probe only when
/// `cli_should_probe` allowed it; otherwise `auto` degrades to dark
/// without a tty query.
pub fn cli_theme(setting: &str, probe: bool) -> Background {
    cli_theme_with(setting, probe, detect_terminal_background)
}

fn cli_theme_with(setting: &str, probe: bool, detect: impl FnOnce() -> Option<Background>) -> Background {
    if setting == "auto" && !probe {
        return Background::Dark;
    }
    resolve_with(setting, detect)
}

/// Discard any pending terminal input (e.g. a late OSC reply) so it
/// isn't reissued as keystrokes once the dashboard takes over.
/// Best-effort. A reply arriving after the deadline and this drain can
/// still reach the app as stray keystrokes — inherent to any
/// finite-timeout OSC probe.
pub fn drain_stdin() {
    #[cfg(unix)]
    if crate::style::stdin_is_tty() {
        // SAFETY: discards unread input on stdin.
        unsafe { libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boom() -> Option<Background> {
        panic!("detect must not be called")
    }

    #[test]
    fn parses_framed_osc11_replies() {
        assert_eq!(parse_osc11(b"\x1b]11;rgb:ffff/ffff/ffff\x07"), Some((1.0, 1.0, 1.0)));
        assert_eq!(parse_osc11(b"\x1b]11;rgb:00/00/00\x1b\\"), Some((0.0, 0.0, 0.0)));
        let (r, _, b) = parse_osc11(b"\x1b]11;#ff8000\x07").unwrap();
        assert_eq!((r, b), (1.0, 0.0));
        // A reply preceded by the DA1 echo and followed by DA1 still parses.
        assert_eq!(parse_osc11(b"\x1b[c\x1b]11;rgb:ffff/ffff/ffff\x07\x1b[?1;2c"), Some((1.0, 1.0, 1.0)));
    }

    #[test]
    fn rejects_unframed_or_unterminated_replies() {
        for junk in [
            &b"garbage"[..],
            b"rgb:ffff/ffff/ffff",
            b"]11;rgb:ffff/ffff/ffff\x07",
            b"\x1b]11;rgb:ffff/ffff/ffff",
            b"#ff8000",
            b"\x1b]11;#ff8000",
            b"\x1b]11;rgb:ffff/ffff\x07",
        ] {
            assert_eq!(parse_osc11(junk), None, "{junk:?}");
        }
    }

    #[test]
    fn classify_pins_the_luminance_cutoff() {
        assert_eq!(classify(b"\x1b]11;rgb:ffff/ffff/ffff\x07"), Some(Background::Light));
        assert_eq!(classify(b"\x1b]11;rgb:0000/0000/0000\x07"), Some(Background::Dark));
        // 0x8080 is just over the 0.5 cutoff; 0x7f7f just under.
        assert_eq!(classify(b"\x1b]11;rgb:8080/8080/8080\x07"), Some(Background::Light));
        assert_eq!(classify(b"\x1b]11;rgb:7f7f/7f7f/7f7f\x07"), Some(Background::Dark));
        assert_eq!(classify(b"nope"), None);
    }

    #[test]
    fn da1_completion_needs_the_private_marker_and_final_byte() {
        assert!(da1_complete(b"\x1b[?1;2c"));
        assert!(da1_complete(b"\x1b[?c"));
        assert!(da1_complete(b"\x1b]11;rgb:0000/0000/0000\x07\x1b[?62;1;2;6c"));
        // The echoed query itself is not a reply.
        assert!(!da1_complete(DA1_QUERY));
        assert!(!da1_complete(b"\x1b]11;rgb:0000/0000/0000\x07"));
        // A fragmented reply completes only with its final byte.
        assert!(!da1_complete(b"\x1b[?"));
        assert!(!da1_complete(b"\x1b[?62;1;2;6"));
        assert!(da1_complete(b"\x1b[?62;1;2;6c"));
    }

    #[test]
    fn explicit_themes_resolve_without_detecting() {
        assert_eq!(resolve_with("dark", boom), Background::Dark);
        assert_eq!(resolve_with("light", boom), Background::Light);
        assert_eq!(cli_theme_with("light", true, boom), Background::Light);
    }

    #[test]
    fn auto_follows_detection_and_falls_back_to_dark() {
        assert_eq!(resolve_with("auto", || Some(Background::Light)), Background::Light);
        assert_eq!(resolve_with("auto", || Some(Background::Dark)), Background::Dark);
        assert_eq!(resolve_with("auto", || None), Background::Dark);
    }

    #[test]
    fn cli_theme_skips_detection_when_probing_is_off() {
        assert_eq!(cli_theme_with("auto", false, boom), Background::Dark);
        assert_eq!(cli_theme_with("auto", true, || Some(Background::Light)), Background::Light);
    }

    #[test]
    fn cli_probing_is_gated_like_upstream() {
        let argv = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(cli_should_probe(&argv(&["list"]), true));
        assert!(cli_should_probe(&argv(&[]), true)); // bare cswap: the dashboard
        assert!(!cli_should_probe(&argv(&["list"]), false));
        assert!(!cli_should_probe(&argv(&["list", "--json"]), true));
        assert!(!cli_should_probe(&argv(&["status", "--json"]), true));
        for verb in ["run", "rc", "remote-control", "pin"] {
            assert!(!cli_should_probe(&argv(&[verb, "2"]), true), "{verb}");
        }
    }

    #[test]
    fn probing_is_blocked_off_terminal_and_in_multiplexers() {
        assert!(!probe_blocked(Some("xterm-256color"), false, false, true, true));
        assert!(probe_blocked(Some("dumb"), false, false, true, true));
        assert!(probe_blocked(Some("linux"), false, false, true, true));
        assert!(probe_blocked(Some("xterm-256color"), true, false, true, true));
        assert!(probe_blocked(Some("xterm-256color"), false, true, true, true));
        assert!(probe_blocked(Some("xterm-256color"), false, false, false, true));
        assert!(probe_blocked(Some("xterm-256color"), false, false, true, false));
    }
}
