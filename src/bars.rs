//! The terminal layout of `cswap list` and `cswap status`: usage bars.
//!
//! On a terminal each usage window is drawn as a bar (a fill coloured by
//! severity on a dim track, with a tick on the auto-switch line the window
//! is judged against), the figures are coloured, and the account header and
//! the running instances are set in columns. Output that is piped or
//! captured keeps the plain layout byte for byte, because scripts read it.
//! So does a window too narrow for the widest row with the shortest bar,
//! which would otherwise wrap.
//!
//! Colour is a separate question from layout: with `NO_COLOR` the bars stay
//! and the escapes go.
//!
//! This is a child of `display`: both layouts say the same things, so this
//! one borrows the plain layout's wording instead of repeating it.

use serde_json::Value;

use super::{ago, error_note, limit_hit_rows, login_row, money, pct_cell, reset_strings, sentinel_note, PLAN_STALE_S};
use crate::app::App;
use crate::collect::Collected;
use crate::jsonio::{self, Object};
use crate::limitwatch;
use crate::plans::{self, PlanStore};
use crate::roster::{org_tag_shown, Roster};
use crate::settings::AutoSettings;
use crate::style;
use crate::timefmt;
use crate::usage::{self, compute_pace};
use crate::usage_store::{Decision, UsageEntry, SENTINEL_API_KEY, SENTINEL_RELOGIN, SERVE_TTL_S, STALE_OK_S};

/// The shortest bar a row may have. A view whose widest row leaves less
/// room than this prints the plain layout.
const ROW_BAR_MIN: usize = 10;
const BAR_MAX: usize = 30;
/// Severity bands: where a person starts caring, and where the limit is near.
const WARN_PCT: f64 = 70.0;
const CRIT_PCT: f64 = 90.0;
/// How close a reset must be before its countdown reads as relief in sight:
/// an hour for the 5h window, a day for the others.
const RELIEF_5H_S: f64 = 3600.0;
const RELIEF_S: f64 = 86400.0;
/// The width assumed when neither `COLUMNS` nor the terminal gives one.
const FALLBACK_COLUMNS: usize = 100;
/// The columns of a row's figure (` 45%`).
const FIGURE_WIDTH: usize = 4;

// The upstream thin line bar: a heavy line for the fill (with a heavy
// half line for the half cell) on a light-line track. Readability on a
// light terminal comes from painting that track with the light palette
// (see `appearance`), not from thicker glyphs.
const BAR_FILLED: &str = "━";
const BAR_HALF: &str = "╸";
const BAR_EMPTY: &str = "─";
const BAR_TICK: &str = "┃";

const FIVE_HOUR_LABEL: &str = "5h";
const SPEND_LABEL: &str = "$$";
const HIT_LABEL: &str = "limit";

// -- colour ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Color {
    Rgb(u8, u8, u8),
    /// One of the 16 standard colours, as its foreground SGR parameter.
    Basic(u8),
}

const fn hex(rgb: u32) -> Color {
    Color::Rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

/// One theme's colours. Separate from the `style` stylers, whose codes are
/// fixed: these are encoded at the depth the terminal takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Palette {
    accent: Color,
    muted: Color,
    ok: Color,
    warn: Color,
    crit: Color,
    /// The unfilled part of a bar.
    track: Color,
    /// The text of the ACTIVE badge, which sits on the accent.
    background: Color,
    /// Team and Enterprise plans, Desktop instances.
    info: Color,
    /// IDE instances.
    violet: Color,
}

const DARK: Palette = Palette {
    accent: hex(0xd7875f),
    muted: hex(0x8a8a8a),
    ok: hex(0x87af87),
    warn: hex(0xd7af5f),
    crit: hex(0xd75f5f),
    track: hex(0x3a3a3a),
    background: hex(0x141414),
    info: hex(0x87afd7),
    violet: hex(0xaf87d7),
};

const LIGHT: Palette = Palette {
    accent: hex(0x954c2a),
    muted: hex(0x635d55),
    ok: hex(0x3d6b3d),
    warn: hex(0x795911),
    crit: hex(0xad3128),
    track: hex(0xcec7ba),
    background: hex(0xfaf7f2),
    info: hex(0x2f5f8f),
    violet: hex(0x6b4c9a),
};

/// For terminals with only the 16 standard colours. The nearest of those to
/// each desaturated severity colour above is white, so this palette names
/// the colours instead and keeps the severity readable.
const BASIC: Palette = Palette {
    accent: Color::Basic(35),
    muted: Color::Basic(39),
    ok: Color::Basic(32),
    warn: Color::Basic(33),
    crit: Color::Basic(31),
    track: Color::Basic(90),
    background: Color::Basic(30),
    info: Color::Basic(36),
    violet: Color::Basic(34),
};

/// The palette for a terminal of this colour depth under the resolved
/// theme (`appearance` decides light or dark; the 16-colour palette is
/// the same either way).
fn palette_for(depth: Depth) -> Palette {
    match depth {
        Depth::Standard => BASIC,
        _ if style::light() => LIGHT,
        _ => DARK,
    }
}

impl Palette {
    fn severity(&self, pct: Option<f64>) -> Color {
        match pct {
            None => self.muted,
            Some(p) if p >= CRIT_PCT => self.crit,
            Some(p) if p >= WARN_PCT => self.warn,
            Some(_) => self.ok,
        }
    }
}

/// How many colours the terminal takes. Detected the way Rich does it,
/// because claude-swap renders these lines through Rich and the two tools
/// should paint a terminal alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Depth {
    /// `TERM=dumb` or `unknown`: no styling at all, bold and dim included.
    None,
    Standard,
    EightBit,
    TrueColor,
}

fn detect_depth(colorterm: &str, term: &str) -> Depth {
    if matches!(term.to_lowercase().as_str(), "dumb" | "unknown") {
        return Depth::None;
    }
    if matches!(colorterm.trim().to_lowercase().as_str(), "truecolor" | "24bit") {
        return Depth::TrueColor;
    }
    // `xterm-256color`, `xterm-kitty`: the part after the last hyphen.
    match term.trim().to_lowercase().rsplit('-').next() {
        Some("256color" | "kitty") => Depth::EightBit,
        _ => Depth::Standard,
    }
}

fn terminal_depth() -> Depth {
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    let depth = detect_depth(&var("COLORTERM"), &var("TERM"));
    // A Windows console does not describe itself through these variables;
    // the ones that take escapes at all take 24-bit colour.
    if cfg!(windows) && depth != Depth::None {
        Depth::TrueColor
    } else {
        depth
    }
}

/// The xterm-256 colour for an RGB one, by Rich's rule: a nearly grey colour
/// goes to the grey ramp, any other to the 6x6x6 cube.
fn eight_bit(r: u8, g: u8, b: u8) -> u8 {
    let [rf, gf, bf] = [r, g, b].map(|c| f64::from(c) / 255.0);
    let (max, min) = (rf.max(gf).max(bf), rf.min(gf).min(bf));
    let lightness = (max + min) / 2.0;
    let saturation = if max == min {
        0.0
    } else if lightness <= 0.5 {
        (max - min) / (max + min)
    } else {
        (max - min) / (2.0 - max - min)
    };
    if saturation < 0.15 {
        return match (lightness * 25.0).round_ties_even() as u8 {
            0 => 16,
            25 => 231,
            grey => 231 + grey,
        };
    }
    let six = |c: u8| {
        let c = f64::from(c);
        (if c < 95.0 { c / 95.0 } else { 1.0 + (c - 95.0) / 40.0 }).round_ties_even() as u8
    };
    16 + 36 * six(r) + 6 * six(g) + six(b)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Style {
    bold: bool,
    dim: bool,
    fg: Option<Color>,
    bg: Option<Color>,
}

impl Style {
    const PLAIN: Style = Style { bold: false, dim: false, fg: None, bg: None };
    const BOLD: Style = Style { bold: true, ..Style::PLAIN };
    const DIM: Style = Style { dim: true, ..Style::PLAIN };

    const fn fg(color: Color) -> Style {
        Style { fg: Some(color), ..Style::PLAIN }
    }

    const fn bolded(self) -> Style {
        Style { bold: true, ..self }
    }

    const fn dimmed(self) -> Style {
        Style { dim: true, ..self }
    }

    const fn on(self, background: Color) -> Style {
        Style { bg: Some(background), ..self }
    }
}

impl From<Color> for Style {
    fn from(color: Color) -> Style {
        Style::fg(color)
    }
}

/// A line as styled spans. Kept apart from its escapes until it is printed,
/// so widths are measured on the text alone.
#[derive(Debug, Clone, Default, PartialEq)]
struct Text(Vec<(String, Style)>);

impl Text {
    fn styled(text: impl Into<String>, style: impl Into<Style>) -> Text {
        let mut out = Text::default();
        out.push(text, style);
        out
    }

    fn push(&mut self, text: impl Into<String>, style: impl Into<Style>) {
        let text = text.into();
        if !text.is_empty() {
            self.0.push((text, style.into()));
        }
    }

    fn raw(&mut self, text: impl Into<String>) {
        self.push(text, Style::PLAIN);
    }

    fn append(&mut self, other: Text) {
        self.0.extend(other.0);
    }

    fn plain(&self) -> String {
        self.0.iter().map(|(text, _)| text.as_str()).collect()
    }

    fn width(&self) -> usize {
        self.0.iter().map(|(text, _)| cell_width(text)).sum()
    }
}

/// How spans become bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ink {
    /// The stylers' own decision (`NO_COLOR`, `FORCE_COLOR`, `TERM=dumb`).
    colors: bool,
    depth: Depth,
}

impl Ink {
    fn color(&self, color: Color, background: bool) -> Option<String> {
        let lead = if background { 48 } else { 38 };
        match (color, self.depth) {
            (Color::Basic(code), _) => Some((code + if background { 10 } else { 0 }).to_string()),
            (Color::Rgb(r, g, b), Depth::TrueColor) => Some(format!("{lead};2;{r};{g};{b}")),
            (Color::Rgb(r, g, b), Depth::EightBit) => Some(format!("{lead};5;{}", eight_bit(r, g, b))),
            // A 16-colour terminal is given `BASIC`, so no hex colour gets here.
            (Color::Rgb(..), Depth::Standard | Depth::None) => None,
        }
    }

    /// The SGR parameters of a style: attributes, then foreground, then
    /// background.
    fn codes(&self, style: Style) -> String {
        let mut codes: Vec<String> = Vec::new();
        if style.bold {
            codes.push("1".into());
        }
        if style.dim {
            codes.push("2".into());
        }
        codes.extend(style.fg.and_then(|c| self.color(c, false)));
        codes.extend(style.bg.and_then(|c| self.color(c, true)));
        codes.join(";")
    }

    /// One escape pair per styled span; no wrapping and no trailing newline.
    fn encode(&self, text: &Text) -> String {
        if !self.colors || self.depth == Depth::None {
            return text.plain();
        }
        let mut out = String::new();
        for (span, style) in &text.0 {
            let codes = self.codes(*style);
            if codes.is_empty() {
                out.push_str(span);
            } else {
                out.push_str(&format!("\x1b[{codes}m{span}\x1b[0m"));
            }
        }
        out
    }
}

// -- the terminal ---------------------------------------------------------------

/// Whether stdout is a terminal: the condition for this layout. Not the
/// colour decision, which `FORCE_COLOR` turns on for piped output too, and
/// piped output keeps the plain layout.
fn stdout_is_terminal() -> bool {
    // Test seam, compiled out of release builds: the suite runs the binary
    // with its output captured, which would never reach this layout.
    #[cfg(debug_assertions)]
    if std::env::var("CSWAP_TEST_TTY").as_deref() == Ok("1") {
        return true;
    }
    style::stdout_is_tty()
}

/// `COLUMNS` when it is a positive number, else the window's width, else
/// `FALLBACK_COLUMNS`.
fn columns_from(env: Option<&str>, window: Option<usize>) -> usize {
    let usable = |n: &usize| *n > 0;
    env.and_then(|v| v.trim().parse().ok()).filter(usable).or(window.filter(usable)).unwrap_or(FALLBACK_COLUMNS)
}

#[cfg(unix)]
fn window_columns() -> Option<usize> {
    // SAFETY: TIOCGWINSZ only writes a `winsize` into the struct it is given.
    let size = unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) != 0 {
            return None;
        }
        size
    };
    Some(usize::from(size.ws_col))
}

#[cfg(not(unix))]
fn window_columns() -> Option<usize> {
    None
}

fn terminal_columns() -> usize {
    columns_from(std::env::var("COLUMNS").ok().as_deref(), window_columns())
}

/// The terminal cells a string takes. No width tables are linked in, so this
/// is a short, cautious test: East Asian wide and fullwidth forms and emoji
/// count two, combining marks none, everything else one.
pub(crate) fn cell_width(text: &str) -> usize {
    text.chars()
        .map(|c| match u32::from(c) {
            0x0300..=0x036F | 0x200B..=0x200F | 0xFE00..=0xFE0F => 0,
            0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3041..=0x4DBF
            | 0x4E00..=0xA4CF
            | 0xA960..=0xA97F
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD => 2,
            _ => 1,
        })
        .sum()
}

/// `text` followed by spaces up to `cells` terminal cells.
fn pad(text: &str, cells: usize) -> String {
    format!("{text}{}", " ".repeat(cells.saturating_sub(cell_width(text))))
}

// -- rows -----------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum RowKind {
    /// Pay-as-you-go credits, with `$used / $limit` where a window has its
    /// countdown.
    Spend { amounts: String },
    /// A window, with its trailing `  (ahead of pace)` or `  (!)`, if any.
    Window { marker: &'static str },
    /// A window whose reset has come: the stored figure describes the window
    /// that ended, so none is shown.
    Passed,
    /// A refused header probe: at its limit until the refusal ends.
    Rejected,
}

/// One window of a reading, with the figures its bar and colours need.
#[derive(Debug, Clone, PartialEq)]
struct UsageRow {
    label: String,
    kind: RowKind,
    pct: Option<f64>,
    /// `(countdown, clock)`.
    reset: Option<(String, String)>,
    resets_in_s: Option<f64>,
}

fn resets_in(window: &Object, now: f64) -> Option<f64> {
    Some(timefmt::parse_iso(jsonio::get_str(window, "resets_at"))? - now)
}

fn window_row(label: &str, window: &Object, marker: &'static str, now: f64) -> UsageRow {
    let label = label.to_string();
    match reset_strings(window, now) {
        Some((countdown, clock, true)) => {
            UsageRow { label, kind: RowKind::Passed, pct: None, reset: Some((countdown, clock)), resets_in_s: None }
        }
        reset => UsageRow {
            label,
            kind: RowKind::Window { marker },
            pct: window.get("pct").and_then(Value::as_f64),
            reset: reset.map(|(countdown, clock, _)| (countdown, clock)),
            resets_in_s: resets_in(window, now),
        },
    }
}

/// The rows of a reading in display order: spend, 5h, 7d, each per-model
/// window, a refused probe. The same walk as the plain layout's
/// `usage_rows`, keeping the figures instead of formatting them.
fn build_usage_rows(usage: &Value, fetched_at: Option<f64>, now: f64) -> Vec<UsageRow> {
    let mut rows = Vec::new();
    let Some(map) = usage.as_object() else { return rows };
    let pace = |window: &Value| -> &'static str {
        if compute_pace(window, fetched_at).is_some_and(|p| p.ahead) {
            "  (ahead of pace)"
        } else {
            ""
        }
    };
    if let Some(spend) = map.get("spend").and_then(Value::as_object) {
        let amount = |key: &str| money(spend.get(key).and_then(Value::as_f64).unwrap_or(0.0));
        rows.push(UsageRow {
            label: SPEND_LABEL.into(),
            kind: RowKind::Spend { amounts: format!("{} / {}", amount("used"), amount("limit")) },
            pct: spend.get("pct").and_then(Value::as_f64),
            reset: reset_strings(spend, now).map(|(countdown, clock, _)| (countdown, clock)),
            resets_in_s: resets_in(spend, now),
        });
    }
    if let Some(w) = map.get("five_hour").and_then(Value::as_object) {
        rows.push(window_row(FIVE_HOUR_LABEL, w, "", now));
    }
    if let Some(window) = map.get("seven_day") {
        if let Some(w) = window.as_object() {
            rows.push(window_row("7d", w, pace(window), now));
        }
    }
    for row in map.get("scoped").and_then(Value::as_array).into_iter().flatten() {
        let Some(w) = row.as_object() else { continue };
        let name = jsonio::get_str(w, "name");
        if name.is_empty() {
            continue;
        }
        let full = w.get("pct").and_then(Value::as_f64).is_some_and(|p| p >= 100.0);
        rows.push(window_row(name, w, if full { "  (!)" } else { pace(row) }, now));
    }
    if let Some(rejected) = map.get("rejected").and_then(Value::as_object) {
        // A refusal that has ended shows no clock, as in the plain layout.
        let reset = match reset_strings(rejected, now) {
            Some((countdown, clock, false)) => Some((countdown, clock)),
            _ => None,
        };
        rows.push(UsageRow {
            label: "probe".into(),
            kind: RowKind::Rejected,
            pct: Some(100.0),
            resets_in_s: reset.as_ref().and_then(|_| resets_in(rejected, now)),
            reset,
        });
    }
    rows
}

/// The countdown's colour: the ok colour when a window in or over the warn
/// band resets soon, dim otherwise.
fn countdown_style(label: &str, pct: Option<f64>, resets_in_s: Option<f64>, pal: &Palette) -> Style {
    let (Some(pct), Some(left)) = (pct, resets_in_s) else { return Style::DIM };
    let relief = if label == FIVE_HOUR_LABEL { RELIEF_5H_S } else { RELIEF_S };
    if pct >= WARN_PCT && left <= relief {
        pal.ok.into()
    } else {
        Style::DIM
    }
}

/// Everything after a row's bar: figure, reset, countdown, marker. Its text
/// is the plain layout's row body.
fn tail(row: &UsageRow, pal: &Palette, stale: bool) -> Text {
    let mut text = Text::default();
    let figure = |text: &mut Text| {
        // An unknown figure is muted, and never dimmed.
        let tone = Style::fg(pal.severity(row.pct));
        text.push(pct_cell(row.pct), if stale && row.pct.is_some() { tone.dimmed() } else { tone });
    };
    let resets = |clock: &str| format!("   resets {clock:<12}  ");
    match (&row.kind, &row.reset) {
        (RowKind::Rejected, reset) => {
            text.push("rejected", pal.crit);
            if let Some((countdown, clock)) = reset {
                text.push(format!("   until {clock:<12}  "), pal.muted);
                text.push(format!("in {countdown}"), Style::DIM);
            }
        }
        (RowKind::Passed, reset) => {
            figure(&mut text);
            let clock = reset.as_ref().map_or("", |(_, clock)| clock.as_str());
            text.push(format!("   {:<6} {clock}", "reset"), pal.muted);
        }
        (RowKind::Spend { amounts }, Some((_, clock))) => {
            figure(&mut text);
            text.push(resets(clock), pal.muted);
            text.push(amounts.as_str(), pal.muted);
        }
        (RowKind::Spend { amounts }, None) => {
            figure(&mut text);
            text.push(format!("   {amounts}"), pal.muted);
        }
        (RowKind::Window { marker }, reset) => {
            figure(&mut text);
            if let Some((countdown, clock)) = reset {
                text.push(resets(clock), pal.muted);
                text.push(format!("in {countdown}"), countdown_style(&row.label, row.pct, row.resets_in_s, pal));
            }
            text.push(*marker, if marker.contains("(!)") { pal.crit } else { pal.warn });
        }
    }
    text
}

/// The bar itself: a severity-coloured fill, the track, and a tick on the
/// auto-switch line. Every cell is its own span.
fn bar_cells(pct: Option<f64>, width: usize, stale: bool, threshold: Option<f64>, pal: &Palette) -> Text {
    let mut text = Text::default();
    let Some(pct) = pct else {
        // No figure to hold against the line: an empty track, and no tick.
        text.push(BAR_EMPTY.repeat(width), pal.track);
        return text;
    };
    let cells = pct.clamp(0.0, 100.0) / 100.0 * width as f64;
    let full = cells as usize;
    let half = cells - full as f64 >= 0.5 && full < width;
    let tick = threshold
        .map(|line| ((line / 100.0 * width as f64).round_ties_even().max(0.0) as usize).min(width.saturating_sub(1)));
    let fill = Style::fg(pal.severity(Some(pct)));
    let fill = if stale { fill.dimmed() } else { fill };
    for i in 0..width {
        if tick == Some(i) {
            // The tick wins over the fill, and is never dimmed.
            text.push(BAR_TICK, pal.warn);
        } else if i < full {
            text.push(BAR_FILLED, fill);
        } else if i == full && half {
            text.push(BAR_HALF, fill);
        } else {
            text.push(BAR_EMPTY, pal.track);
        }
    }
    text
}

#[cfg(unix)]
pub(crate) mod tui {
    use super::*;
    use std::sync::OnceLock;

    #[derive(Clone, Copy)]
    pub enum Tone {
        Plain,
        Body,
        Number,
        Alias,
        Muted,
        Subtle,
        Rule,
        Warn,
        Critical,
        Percentage(f64, bool),
        Focus,
        Footer,
        Live,
        Preview,
    }

    fn tools() -> (Ink, Palette) {
        static DEPTH: OnceLock<Depth> = OnceLock::new();
        let depth = *DEPTH.get_or_init(terminal_depth);
        (Ink { colors: style::color_enabled(), depth }, palette_for(depth))
    }

    fn code(tone: Tone) -> String {
        let (ink, p) = tools();
        if !ink.colors || ink.depth == Depth::None {
            return String::new();
        }
        let rgb = |dark, light, basic| {
            if ink.depth == Depth::Standard {
                Color::Basic(basic)
            } else if style::light() {
                hex(light)
            } else {
                hex(dark)
            }
        };
        let body = rgb(0xe8e4de, 0x2b2723, 39);
        let panel = rgb(0x262626, 0xe2dbcf, 30);
        let s = match tone {
            Tone::Plain => Style::fg(body),
            Tone::Body => {
                Style::fg(body).on(if ink.depth == Depth::Standard { Color::Basic(39) } else { p.background })
            }
            Tone::Number => Style::fg(body).bolded(),
            Tone::Alias => Style::fg(p.accent).bolded(),
            Tone::Muted => Style::fg(p.muted),
            Tone::Subtle => Style::fg(p.muted).bolded(),
            Tone::Rule => Style::fg(p.track),
            Tone::Warn => Style::fg(p.warn),
            Tone::Critical => Style::fg(p.crit).bolded(),
            Tone::Percentage(pct, stale) => {
                let s = Style::fg(p.severity(Some(pct)));
                if stale {
                    s.dimmed()
                } else {
                    s
                }
            }
            Tone::Focus => Style::fg(body).on(rgb(0x1e1e1e, 0xefeae1, 30)),
            Tone::Footer => Style::fg(body).on(panel),
            Tone::Live => Style::fg(p.background).on(p.accent).bolded(),
            Tone::Preview => Style::fg(p.warn).on(panel).bolded(),
        };
        format!("\x1b[{}m", ink.codes(s))
    }

    pub fn paint(tone: Tone, text: &str) -> String {
        if text.is_empty() || !style::color_enabled() {
            return text.into();
        }
        let start = code(tone);
        if start.is_empty() {
            return text.into();
        }
        // Nested spans restore the selected row or footer's background.
        let body =
            if text.contains("\x1b[0m") { text.replace("\x1b[0m", &format!("\x1b[0m{start}")) } else { text.into() };
        format!("{start}{body}\x1b[0m")
    }

    pub fn meter(pct: Option<f64>, width: usize, stale: bool, threshold: f64, verbose: bool) -> String {
        let (ink, p) = tools();
        let mut spans = bar_cells(pct, width, stale, Some(threshold), &p);
        let label = pct.map_or_else(
            || if verbose { " usage unknown".to_string() } else { "   ?".to_string() },
            |p| format!("{:3.0}%", p.clamp(0., 100.)),
        );
        let color = Style::fg(p.severity(pct));
        spans.push(format!(" {label}"), if stale { color.dimmed() } else { color });
        ink.encode(&spans)
    }
}

/// Prefix each line with `├`, and the last with `└`.
fn tree(lines: Vec<Text>) -> Vec<Text> {
    let last = lines.len().saturating_sub(1);
    lines
        .into_iter()
        .enumerate()
        .map(|(i, line)| {
            let mut text = Text::styled(if i == last { "└" } else { "├" }, Style::DIM);
            text.raw(" ");
            text.append(line);
            text
        })
        .collect()
}

/// The login-expiry row, critical once the login has lapsed.
struct Login {
    label: String,
    body: String,
    expired: bool,
}

impl Login {
    fn of(login_expires_at: Option<f64>, quarantined: bool, now: f64) -> Option<Login> {
        let (label, body) = login_row(login_expires_at, quarantined, now)?;
        Some(Login { label, body, expired: login_expires_at.is_some_and(|at| at <= now) })
    }

    fn tone(&self, pal: &Palette) -> Color {
        if self.expired {
            pal.crit
        } else {
            pal.muted
        }
    }

    /// `login: body`, for a block with no bar column to line up with.
    fn compact(&self, pal: &Palette) -> Text {
        Text::styled(format!("{}: {}", self.label, self.body), self.tone(pal))
    }
}

/// A limit Claude Code itself reported (`limitwatch`). The usage reading may
/// not show it, so it gets a row of its own, worded as in the plain layout.
struct Hit {
    /// `weekly limit hit`
    phrase: String,
    /// `   resets Dec 20 22:20  `
    resets: String,
    /// `in 2d 23h`
    countdown: String,
    resets_in_s: f64,
    five_hour: bool,
}

impl Hit {
    fn new(limit_type: &str, resets_at: f64, now: f64) -> Hit {
        Hit {
            phrase: format!("{} limit hit", limitwatch::limit_label(limit_type)),
            resets: format!("   resets {:<12}  ", timefmt::clock_string(resets_at, now)),
            countdown: format!("in {}", timefmt::format_countdown(resets_at - now)),
            resets_in_s: resets_at - now,
            five_hour: limit_type == "five_hour",
        }
    }

    /// What the row needs after the bar column. The phrase lies over the bar
    /// and the figure; only what it overflows them by at the shortest bar is
    /// charged here, so the row fits at every bar width.
    fn tail_width(&self) -> usize {
        let overflow = cell_width(&self.phrase).saturating_sub(ROW_BAR_MIN + 1 + FIGURE_WIDTH);
        FIGURE_WIDTH + overflow + cell_width(&self.resets) + cell_width(&self.countdown)
    }
}

/// One account's part of a view: what its block is drawn from.
pub struct Block {
    pub entry: UsageEntry,
    pub login_expires_at: Option<f64>,
    /// The limits Claude Code reported that still stand: `(type, resets at)`.
    pub hits: Vec<(String, f64)>,
}

/// A block that has a reading. Every row of it sits beside the view's bar
/// column, so these rows are what the layout is fitted to.
struct Measured {
    /// `last read 2h ago (…)`, when no row below should read as current.
    head: Option<String>,
    rows: Vec<UsageRow>,
    stale: bool,
    /// ` · 6m ago` on the last usage row of a reading that is merely waiting
    /// for its next poll.
    suffix: Option<String>,
    hits: Vec<Hit>,
    login: Option<Login>,
}

impl Measured {
    /// `None` for a sentinel or an account with no reading: those blocks
    /// draw no bar.
    fn of(block: &Block, now: f64) -> Option<Measured> {
        let entry = &block.entry;
        if entry.sentinel.is_some() {
            return None;
        }
        let rows = build_usage_rows(entry.last_good.as_ref()?, entry.fetched_at, now);
        let age = entry.age_s(now);
        let (mut head, mut suffix) = (None, None);
        if let Some(age) = age.filter(|a| *a > SERVE_TTL_S) {
            if let Some(kind) = &entry.last_error {
                head = Some(format!("last read {} ({})", ago(age), error_note(kind)));
            } else if !matches!(entry.decision(now), Decision::Usage(_)) {
                head = Some(format!("last read {}", ago(age)));
            } else if !rows.is_empty() {
                suffix = Some(format!(" · {}", ago(age)));
            }
        }
        Some(Measured {
            head,
            rows,
            stale: age.is_some_and(|a| a > STALE_OK_S),
            suffix,
            hits: block.hits.iter().map(|(limit_type, resets_at)| Hit::new(limit_type, *resets_at, now)).collect(),
            login: Login::of(block.login_expires_at, false, now),
        })
    }

    /// `(label width, tail width)` of every row.
    fn widths(&self) -> Vec<(usize, usize)> {
        let mut out: Vec<(usize, usize)> =
            self.rows.iter().map(|row| (row.label.chars().count(), tail(row, &DARK, false).width())).collect();
        if let (Some(suffix), Some(last)) = (&self.suffix, out.last_mut()) {
            last.1 += cell_width(suffix);
        }
        out.extend(self.hits.iter().map(|hit| (HIT_LABEL.len(), hit.tail_width())));
        out.extend(self.login.iter().map(|login| (login.label.chars().count(), cell_width(&login.body))));
        out
    }
}

// -- the layout -----------------------------------------------------------------

/// What an account header shows that its stored record does not say.
pub struct Marks<'a> {
    pub active: bool,
    /// The countdown of `list --usable-first`, for an account at a limit.
    pub usable_in: Option<&'a str>,
}

struct Header<'a> {
    num: &'a str,
    email: &'a str,
    alias: &'a str,
    tag: Option<&'a str>,
    marks: &'a Marks<'a>,
    disabled: bool,
    plan: Option<(String, Style)>,
    plan_age: Option<String>,
}

/// The plan badge's colour: Pro muted, Max the accent, Ultra bold accent,
/// Team and Enterprise the info tint, a lapsed subscription the warn colour.
fn plan_style(plan: &Object, pal: &Palette) -> Style {
    let label = plans::label(plan);
    if plans::expired(plan) {
        pal.warn.into()
    } else if label.starts_with("Ultra") {
        Style::fg(pal.accent).bolded()
    } else if label.starts_with("Max") {
        pal.accent.into()
    } else if label == "Team" || label == "Enterprise" {
        pal.info.into()
    } else {
        pal.muted.into()
    }
}

/// What the rows of one view share: the palette, the terminal width, the
/// columns before each row's tree glyph, the auto-switch lines, and the
/// widest label and widest tail of all the rows, so that every account's
/// bars start in one column and have one width.
#[derive(Clone)]
pub struct Layout {
    palette: Palette,
    ink: Ink,
    columns: usize,
    indent: usize,
    threshold: f64,
    weekly: Option<f64>,
    label_width: usize,
    tail_width: usize,
}

/// The bar layout for a view whose rows start `indent` columns in, fitted to
/// the rows of `blocks`. `None`, for the plain layout, when stdout is not a
/// terminal or the widest row would not fit the window even with the
/// shortest bar. One decision for the whole view: headers, rows, instances.
pub fn layout(app: &App, indent: usize, blocks: &[Block], now: f64) -> Option<Layout> {
    if !stdout_is_terminal() {
        return None;
    }
    let auto = AutoSettings::from(&app.settings);
    let depth = terminal_depth();
    let palette = palette_for(depth);
    let layout = Layout {
        palette,
        ink: Ink { colors: style::color_enabled(), depth },
        columns: terminal_columns(),
        indent,
        threshold: auto.threshold,
        weekly: auto.weekly_threshold,
        label_width: 0,
        tail_width: 0,
    };
    let layout =
        layout.fit(blocks.iter().filter_map(|block| Measured::of(block, now)).flat_map(|block| block.widths()));
    layout.fits().then_some(layout)
}

impl Layout {
    /// Widen the label and tail columns to hold rows of these widths.
    fn fit(mut self, widths: impl Iterator<Item = (usize, usize)>) -> Layout {
        for (label, tail) in widths {
            self.label_width = self.label_width.max(label);
            self.tail_width = self.tail_width.max(tail);
        }
        self
    }

    /// Columns left for the bar beside the widest label and tail. Negative
    /// when not even those fit.
    fn room(&self) -> i64 {
        // indent, tree glyph and space, "label:", space, bar, space, tail
        let taken = self.indent + 2 + (self.label_width + 1) + 1 + 1 + self.tail_width;
        self.columns as i64 - taken as i64
    }

    fn fits(&self) -> bool {
        self.room() >= ROW_BAR_MIN as i64
    }

    fn bar_width(&self) -> usize {
        self.room().clamp(ROW_BAR_MIN as i64, BAR_MAX as i64) as usize
    }

    /// The line a row's tick marks: the weekly one, when set, on the 7d and
    /// per-model rows, and the threshold on the 5h and spend rows.
    fn switch_line(&self, label: &str) -> f64 {
        match self.weekly {
            Some(weekly) if label != SPEND_LABEL && label != FIVE_HOUR_LABEL => weekly,
            _ => self.threshold,
        }
    }

    pub fn for_account(&self, threshold: Option<f64>) -> Self {
        Self { threshold: threshold.unwrap_or(self.threshold), ..self.clone() }
    }

    fn label_cell(&self, label: &str) -> Text {
        Text::styled(format!("{:<width$} ", format!("{label}:"), width = self.label_width + 1), self.palette.muted)
    }

    fn usage_row(&self, row: &UsageRow, stale: bool) -> Text {
        let mut text = self.label_cell(&row.label);
        text.append(bar_cells(row.pct, self.bar_width(), stale, Some(self.switch_line(&row.label)), &self.palette));
        text.raw(" ");
        text.append(tail(row, &self.palette, stale));
        text
    }

    /// The phrase lies where a window has its bar and figure, in the
    /// critical colour, so the reset and the countdown fall in the columns
    /// of the rows above.
    fn hit_row(&self, hit: &Hit) -> Text {
        let pal = &self.palette;
        let mut text = self.label_cell(HIT_LABEL);
        text.push(pad(&hit.phrase, self.bar_width() + 1 + FIGURE_WIDTH), pal.crit);
        text.push(hit.resets.as_str(), pal.muted);
        let label = if hit.five_hour { FIVE_HOUR_LABEL } else { HIT_LABEL };
        text.push(hit.countdown.as_str(), countdown_style(label, Some(100.0), Some(hit.resets_in_s), pal));
        text
    }

    /// The body goes under the figures, so its clock sits under the reset
    /// clocks of the rows above.
    fn login_row(&self, login: &Login) -> Text {
        let mut text = self.label_cell(&login.label);
        text.push(format!("{}{}", " ".repeat(self.bar_width() + 1), login.body), login.tone(&self.palette));
        text
    }

    fn measured_lines(&self, block: &Measured) -> Vec<Text> {
        let mut lines: Vec<Text> = block.rows.iter().map(|row| self.usage_row(row, block.stale)).collect();
        if let (Some(suffix), Some(last)) = (&block.suffix, lines.last_mut()) {
            last.push(suffix.as_str(), Style::DIM);
        }
        lines.extend(block.hits.iter().map(|hit| self.hit_row(hit)));
        lines.extend(block.login.iter().map(|login| self.login_row(login)));
        let head = block.head.as_ref().map(|head| Text::styled(head.as_str(), self.palette.warn));
        head.into_iter().chain(tree(lines)).collect()
    }

    /// A sentinel, or no reading at all: a note and its children, no bars.
    fn unmeasured_lines(&self, block: &Block, num: &str, now: f64) -> Vec<Text> {
        let pal = &self.palette;
        let entry = &block.entry;
        let quarantined = entry.sentinel.as_deref() == Some(SENTINEL_RELOGIN);
        let mut children = Vec::new();
        let head = match &entry.sentinel {
            Some(sentinel) => {
                let api_key = sentinel == SENTINEL_API_KEY;
                if let (false, Some(last), Some(age)) = (api_key, &entry.last_good, entry.age_s(now)) {
                    if let Some(headroom) = usage::account_headroom(last, &[]) {
                        let note = format!("last seen {:.0}% used · {}", 100.0 - headroom, ago(age));
                        children.push(Text::styled(note, pal.muted));
                    }
                }
                let tone = if quarantined {
                    pal.crit
                } else if api_key {
                    pal.muted
                } else {
                    pal.warn
                };
                Text::styled(sentinel_note(sentinel, num), tone)
            }
            None => {
                let rows = limit_hit_rows(&block.hits, now);
                children.extend(rows.iter().map(|(label, body)| Text::styled(format!("{label}: {body}"), pal.crit)));
                let note = match &entry.last_error {
                    Some(kind) => format!("usage unavailable ({})", error_note(kind)),
                    None => "usage unavailable".to_string(),
                };
                Text::styled(note, pal.warn)
            }
        };
        children.extend(Login::of(block.login_expires_at, quarantined, now).map(|login| login.compact(pal)));
        std::iter::once(head).chain(tree(children)).collect()
    }

    /// The usage block under one account, without indentation: the same
    /// branches and wording as the plain `usage_entry_lines`.
    pub fn entry_lines(&self, block: &Block, num: &str, now: f64) -> Vec<String> {
        let lines = match Measured::of(block, now) {
            Some(measured) => self.measured_lines(&measured),
            None => self.unmeasured_lines(block, num, now),
        };
        lines.iter().map(|line| self.ink.encode(line)).collect()
    }

    fn header(&self, h: &Header) -> Text {
        let pal = &self.palette;
        let mut text = Text::styled(format!("{:>3}  ", h.num), Style::DIM);
        if h.alias.is_empty() {
            text.push(h.email, Style::BOLD);
        } else {
            text.push(h.alias, Style::fg(pal.accent).bolded());
            text.push(format!("  {}", h.email), pal.muted);
        }
        if let Some(tag) = h.tag {
            text.push(format!("  [{tag}]"), Style::DIM);
        }
        if h.marks.active {
            text.raw("  ");
            if self.ink.colors {
                text.push(" ACTIVE ", Style::fg(pal.background).bolded().on(pal.accent));
            } else {
                // A badge is its background; without colour, brackets.
                text.raw("[ACTIVE]");
            }
        }
        if h.disabled {
            text.push("  (disabled)", pal.muted);
        }
        if let Some((label, tone)) = &h.plan {
            text.push("  · ", pal.muted);
            text.push(label.as_str(), *tone);
            if let Some(age) = &h.plan_age {
                text.push(format!(" ({age})"), Style::DIM);
            }
        }
        if let Some(countdown) = h.marks.usable_in {
            text.push(format!("  · usable in {countdown}"), pal.muted);
        }
        text
    }

    /// The account's header line, in place of the plain `  {num}: …`.
    pub fn account_header(
        &self,
        app: &App,
        roster: &Roster,
        collected: &Collected,
        num: &str,
        emails: &[String],
        marks: &Marks,
    ) -> String {
        let email = roster.email(num);
        let tag = org_tag_shown(&app.settings.get_string("ui.orgTag"), &email, emails).then(|| roster.display_tag(num));
        let record = PlanStore::record(&collected.plans, &email, &roster.org_uuid(num));
        let plan = record.and_then(|r| r.get("plan")).and_then(Value::as_object);
        let plan_age = record
            .filter(|_| plan.is_some())
            .and_then(|r| r.get("fetchedAt"))
            .and_then(Value::as_f64)
            .map(|fetched| collected.taken_at - fetched)
            .filter(|age| *age >= PLAN_STALE_S)
            .map(ago);
        self.ink.encode(&self.header(&Header {
            num,
            email: &email,
            alias: &roster.alias(num),
            tag: tag.as_deref(),
            marks,
            disabled: roster.disabled(num),
            plan: plan.map(|p| (plans::label(p), plan_style(p, &self.palette))),
            plan_age,
        }))
    }

    fn instance_row(&self, label: &str, path: &str, sessions: usize, label_width: usize, path_width: usize) -> Text {
        let pal = &self.palette;
        // An entrypoint of Claude Code has its tint; any other label is an
        // IDE's name.
        let tint = match label {
            "CLI" => pal.accent,
            "Desktop" => pal.info,
            "SDK" | "MCP" | "Agent" | "Remote" => pal.muted,
            _ => pal.violet,
        };
        let mut text = Text::default();
        text.raw("  ");
        text.push("●", tint);
        text.raw(" ");
        text.push(pad(label, label_width), tint);
        text.raw("  ");
        text.raw(pad(path, path_width));
        text.raw("  ");
        text.push("(", Style::DIM);
        text.push(sessions.to_string(), pal.accent);
        text.push(if sessions == 1 { " session" } else { " sessions" }, Style::DIM);
        text.push(")", Style::DIM);
        text
    }

    /// The running-instances rows, busiest first, each label in its tint.
    /// The counts line up after the longest path while every row fits the
    /// window, and follow their own path otherwise, so that one long path
    /// does not make every row wrap.
    pub fn instance_lines(&self, groups: &[((String, String), usize)]) -> Vec<String> {
        let mut items: Vec<&((String, String), usize)> = groups.iter().collect();
        items.sort_by_key(|(_, sessions)| std::cmp::Reverse(*sessions));
        let label_width = items.iter().map(|((label, _), _)| cell_width(label)).max().unwrap_or(0);
        let path_width = items.iter().map(|((_, path), _)| cell_width(path)).max().unwrap_or(0);
        let rows = |path_width: usize| -> Vec<Text> {
            items
                .iter()
                .map(|((label, path), sessions)| self.instance_row(label, path, *sessions, label_width, path_width))
                .collect()
        };
        let aligned = rows(path_width);
        let lines = if aligned.iter().all(|row| row.width() <= self.columns) { aligned } else { rows(0) };
        lines.iter().map(|line| self.ink.encode(line)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::{usage_entry_lines, usage_rows};
    use super::*;
    use serde_json::json;

    const NOW: f64 = 1_800_000_000.0;
    const DAY: f64 = 86400.0;
    const NO_COLOR: Ink = Ink { colors: false, depth: Depth::TrueColor };
    const TRUECOLOR: Ink = Ink { colors: true, depth: Depth::TrueColor };

    fn iso(seconds_from_now: f64) -> String {
        timefmt::iso_z(NOW + seconds_from_now)
    }

    /// A dark layout without colour, threshold 90 and no weekly line.
    fn layout(columns: usize, indent: usize, label_width: usize, tail_width: usize) -> Layout {
        Layout { palette: DARK, ink: NO_COLOR, columns, indent, threshold: 90.0, weekly: None, label_width, tail_width }
    }

    fn row(label: &str, kind: RowKind, pct: Option<f64>, reset: Option<(&str, &str)>) -> UsageRow {
        let reset = reset.map(|(countdown, clock)| (countdown.to_string(), clock.to_string()));
        UsageRow { label: label.into(), kind, pct, reset, resets_in_s: None }
    }

    fn window(label: &str, pct: f64, reset: Option<(&str, &str)>) -> UsageRow {
        row(label, RowKind::Window { marker: "" }, Some(pct), reset)
    }

    /// An account with a reading taken `age` seconds ago.
    fn measured(usage: Value, age: f64) -> Block {
        let entry = UsageEntry { last_good: Some(usage), fetched_at: Some(NOW - age), ..UsageEntry::default() };
        Block { entry, login_expires_at: None, hits: Vec::new() }
    }

    fn five_and_seven() -> Value {
        json!({
            "five_hour": {"pct": 34.0, "resets_at": iso(3.0 * 3600.0)},
            "seven_day": {"pct": 50.0, "resets_at": iso(4.0 * DAY)},
        })
    }

    /// The layout fitted to one block, as a view of that account alone is.
    fn fitted(l: Layout, block: &Block) -> Layout {
        l.fit(Measured::of(block, NOW).iter().flat_map(Measured::widths))
    }

    fn plain(lines: Vec<Text>) -> Vec<String> {
        lines.iter().map(Text::plain).collect()
    }

    // -- layout maths ---------------------------------------------------------------

    #[test]
    fn the_bar_takes_the_room_the_widest_row_leaves() {
        let l = layout(100, 5, 5, 54);
        assert_eq!((l.room(), l.bar_width(), l.fits()), (31, 30, true));
        let l = layout(84, 5, 5, 54);
        assert_eq!((l.room(), l.bar_width(), l.fits()), (15, 15, true));
        // Too narrow for the shortest bar: the view goes plain.
        let l = layout(77, 5, 5, 54);
        assert_eq!((l.room(), l.fits()), (8, false));
        assert_eq!(layout(200, 5, 5, 38).bar_width(), BAR_MAX);
        assert_eq!(layout(50, 5, 5, 38).bar_width(), ROW_BAR_MIN);
        assert_eq!(layout(20, 5, 5, 54).room(), -49);
        // A bar between the bounds fills the line exactly.
        let l = layout(80, 5, 5, 44);
        assert_eq!(5 + 2 + "Fable:".len() + 1 + l.bar_width() + 1 + 44, 80);
        assert!(ROW_BAR_MIN < l.bar_width() && l.bar_width() < BAR_MAX);
        // A view with no bar row keeps the layout for its headers.
        assert_eq!(layout(100, 5, 0, 0).room(), 100 - 5 - 5);
    }

    #[test]
    fn the_widest_usual_block_needs_79_columns() {
        // A five-letter label, a countdown in days and "(ahead of pace)".
        let week = 5.0 * DAY + 23.0 * 3600.0;
        let block = measured(
            json!({
                "five_hour": {"pct": 34.0, "resets_at": iso(7200.0)},
                "seven_day": {"pct": 60.0, "resets_at": iso(week)},
                "scoped": [{"name": "Fable", "pct": 60.0, "resets_at": iso(week)}],
            }),
            0.0,
        );
        let rows = Measured::of(&block, NOW).unwrap();
        let fable = tail(&rows.rows[2], &DARK, false).plain();
        assert!(fable.starts_with(" 60%   resets ") && fable.ends_with("  in 5d 23h  (ahead of pace)"), "{fable}");
        let fit = |columns: usize, indent: usize| fitted(layout(columns, indent, 0, 0), &block);
        assert_eq!((fit(79, 5).label_width, fit(79, 5).tail_width), (5, 54));
        assert!(fit(79, 5).fits());
        assert_eq!(fit(79, 5).bar_width(), ROW_BAR_MIN);
        assert!(!fit(78, 5).fits());
        // `status` starts its rows three columns earlier.
        assert!(fit(80, 2).fits());
        assert!(!fit(75, 2).fits());
    }

    #[test]
    fn the_rows_that_count_toward_the_fit() {
        let labels = |block: &Block| -> Vec<usize> {
            Measured::of(block, NOW).map(|m| m.widths().iter().map(|w| w.0).collect()).unwrap_or_default()
        };
        let tails = |block: &Block| -> Vec<usize> {
            Measured::of(block, NOW).map(|m| m.widths().iter().map(|w| w.1).collect()).unwrap_or_default()
        };
        let fresh = measured(five_and_seven(), 0.0);
        assert_eq!(labels(&fresh), [2, 2]);
        assert_eq!(tails(&fresh), [36, 36]);
        // The age suffix lengthens the last usage row.
        let waiting = measured(five_and_seven(), 240.0);
        assert_eq!(tails(&waiting), [36, 36 + " · 4m ago".chars().count()]);
        // A login row that is due counts with its body.
        let due = Block { login_expires_at: Some(NOW + 2.0 * DAY), ..measured(five_and_seven(), 0.0) };
        assert_eq!(labels(&due), [2, 2, 5]);
        assert_eq!(tails(&due)[2], "      expires ".len() + 12 + "  in 2d 0h".len());
        let far = Block { login_expires_at: Some(NOW + 30.0 * DAY), ..measured(five_and_seven(), 0.0) };
        assert_eq!(labels(&far), [2, 2]);
        // A sentinel, or no reading at all, draws no bar row.
        let sentinel = UsageEntry { sentinel: Some(SENTINEL_RELOGIN.into()), ..measured(five_and_seven(), 0.0).entry };
        assert!(Measured::of(&Block { entry: sentinel, login_expires_at: Some(NOW + DAY), hits: Vec::new() }, NOW)
            .is_none());
        let unread = Block { entry: UsageEntry::default(), login_expires_at: Some(NOW + DAY), hits: Vec::new() };
        assert!(Measured::of(&unread, NOW).is_none());
        let l = fitted(layout(100, 5, 0, 0), &unread);
        assert_eq!((l.label_width, l.tail_width), (0, 0));
    }

    #[test]
    fn terminal_width_sources() {
        assert_eq!(columns_from(Some("84"), Some(120)), 84);
        assert_eq!(columns_from(Some(" 84 "), None), 84);
        for unusable in ["0", "-5", "wide", "", "8.5"] {
            assert_eq!(columns_from(Some(unusable), Some(120)), 120, "{unusable:?}");
        }
        assert_eq!(columns_from(None, Some(132)), 132);
        assert_eq!(columns_from(None, Some(0)), FALLBACK_COLUMNS);
        assert_eq!(columns_from(Some("x"), None), 100);
    }

    #[test]
    fn cell_widths() {
        assert_eq!(cell_width("~/work/app"), 10);
        assert_eq!(cell_width("━╸─┃├└●·"), 8);
        assert_eq!(cell_width("日本語"), 6);
        assert_eq!(cell_width("ｆｕｌｌ"), 8);
        assert_eq!(cell_width("한글"), 4);
        assert_eq!(cell_width("🚀"), 2);
        assert_eq!(cell_width("e\u{301}"), 1);
        assert_eq!(pad("日本", 6), "日本  ");
        assert_eq!(pad("abc", 2), "abc");
    }

    // -- the bar --------------------------------------------------------------------

    fn tick_at(pct: f64, width: usize, threshold: f64) -> Option<usize> {
        bar_cells(Some(pct), width, false, Some(threshold), &DARK).plain().chars().position(|c| c == '┃')
    }

    #[test]
    fn bar_fill_half_cell_and_tick() {
        assert_eq!(bar_cells(Some(25.0), 10, false, None, &DARK).plain(), "━━╸───────");
        assert_eq!(bar_cells(Some(140.0), 6, false, None, &DARK).plain(), "━━━━━━");
        assert_eq!(bar_cells(Some(-3.0), 4, false, None, &DARK).plain(), "────");
        assert_eq!(bar_cells(Some(24.9), 10, false, None, &DARK).plain(), "━━────────");
        // Every cell is its own span.
        assert_eq!(bar_cells(Some(10.0), 20, false, Some(90.0), &DARK).0.len(), 20);
        assert_eq!(tick_at(10.0, 20, 90.0), Some(18));
        // Ties go to the even cell, as Python rounds: 22.5 is 22, 13.5 is 14.
        assert_eq!(tick_at(0.0, 25, 90.0), Some(22));
        assert_eq!(tick_at(0.0, 15, 90.0), Some(14));
        // A line past the last cell keeps its tick on it.
        assert_eq!(tick_at(0.0, 30, 99.9), Some(29));
        assert_eq!(tick_at(0.0, 10, 100.0), Some(9));
        assert_eq!(tick_at(0.0, 10, 0.0), Some(0));
        // The tick wins over the fill.
        assert_eq!(bar_cells(Some(100.0), 4, false, Some(50.0), &DARK).plain(), "━━┃━");
    }

    #[test]
    fn bar_colours() {
        let ok = Style::fg(DARK.ok);
        let cell = |glyph: &str, style: Style| (glyph.to_string(), style);
        let fresh = bar_cells(Some(50.0), 4, false, Some(75.0), &DARK);
        assert_eq!(fresh.0, [cell("━", ok), cell("━", ok), cell("─", DARK.track.into()), cell("┃", DARK.warn.into())]);
        // A stale reading dims its fill, and neither the track nor the tick.
        let stale = bar_cells(Some(62.5), 4, true, Some(75.0), &DARK);
        assert_eq!(
            stale.0,
            [cell("━", ok.dimmed()), cell("━", ok.dimmed()), cell("╸", ok.dimmed()), cell("┃", DARK.warn.into())]
        );
        assert_eq!(bar_cells(Some(70.0), 1, false, None, &DARK).0, [cell("╸", DARK.warn.into())]);
        assert_eq!(bar_cells(Some(100.0), 1, false, None, &LIGHT).0, [cell("━", LIGHT.crit.into())]);
        // No figure: one span of track, and no tick.
        assert_eq!(bar_cells(None, 6, true, Some(90.0), &DARK), Text::styled("──────", DARK.track));
    }

    #[test]
    fn bar_extent_follows_the_figure_without_colour() {
        // The filled extent (heavy line, plus the half cell) must track
        // the figure in the plain text alone, on every palette: that is
        // all `NO_COLOR` output has to go by. Which palette paints the
        // track on a light terminal is `appearance`'s call, tested there
        // and end to end in `tests/cli.rs`.
        let extent = |plain: &str| {
            plain
                .chars()
                .map(|c| match c {
                    '━' => 1.0,
                    '╸' => 0.5,
                    _ => 0.0,
                })
                .sum::<f64>()
        };
        for pal in [&DARK, &LIGHT, &BASIC] {
            for pct in [0.0, 3.0, 39.0, 74.0, 99.0, 100.0] {
                let plain = bar_cells(Some(pct), 30, false, None, pal).plain();
                assert!((extent(&plain) - pct / 100.0 * 30.0).abs() <= 0.5, "{pct}%: {plain}");
            }
            assert_eq!(bar_cells(Some(0.0), 30, false, None, pal).plain(), "─".repeat(30));
            assert_eq!(bar_cells(Some(100.0), 30, false, None, pal).plain(), "━".repeat(30));
            assert_eq!(NO_COLOR.encode(&bar_cells(Some(0.0), 4, false, None, pal)), "────");
            assert_eq!(NO_COLOR.encode(&bar_cells(Some(100.0), 4, false, None, pal)), "━━━━");
        }
    }

    #[test]
    fn bars_stay_on_the_slim_upstream_glyph_set() {
        // The bar is one line: heavy fill, heavy half, light track, tick.
        // Block and shade glyphs (the PR #6 restyle) must never come back:
        // every cell of every bar, on every palette, is one of these four.
        for pal in [&DARK, &LIGHT, &BASIC] {
            for pct in [0.0, 3.0, 39.0, 74.0, 99.0, 100.0] {
                let plain = bar_cells(Some(pct), 30, false, Some(90.0), pal).plain();
                assert!(plain.chars().all(|c| "━╸─┃".contains(c)), "{pct}%: {plain}");
                assert_eq!(plain.chars().count(), 30);
            }
        }
    }

    #[test]
    fn severity_bands() {
        assert_eq!(DARK.severity(None), DARK.muted);
        for (pct, tone) in [
            (0.0, DARK.ok),
            (69.9, DARK.ok),
            (70.0, DARK.warn),
            (89.9, DARK.warn),
            (90.0, DARK.crit),
            (100.0, DARK.crit),
            (140.0, DARK.crit),
        ] {
            assert_eq!(DARK.severity(Some(pct)), tone, "{pct}");
        }
    }

    #[test]
    fn a_countdown_reads_as_relief_only_when_a_high_window_resets_soon() {
        let relief = Style::fg(DARK.ok);
        let style = |label: &str, pct: f64, left: f64| countdown_style(label, Some(pct), Some(left), &DARK);
        assert_eq!(style("7d", 93.0, 10.0 * 3600.0), relief);
        assert_eq!(style("Fable", 93.0, DAY), relief);
        assert_eq!(style("7d", 93.0, DAY + 1.0), Style::DIM);
        // The 5h window needs its reset within the hour.
        assert_eq!(style("5h", 88.0, 2.0 * 3600.0), Style::DIM);
        assert_eq!(style("5h", 88.0, 1800.0), relief);
        assert_eq!(style("5h", 70.0, 3600.0), relief);
        // A low window stays dim however soon it resets.
        assert_eq!(style("7d", 40.0, 600.0), Style::DIM);
        assert_eq!(style("5h", 69.9, 60.0), Style::DIM);
        assert_eq!(countdown_style("7d", None, Some(60.0), &DARK), Style::DIM);
        assert_eq!(countdown_style("7d", Some(95.0), None, &DARK), Style::DIM);
    }

    // -- colours --------------------------------------------------------------------

    #[test]
    fn every_palette_colour_at_every_depth() {
        type Pick = fn(&Palette) -> Color;
        // role, DARK truecolor, DARK 256, LIGHT truecolor, LIGHT 256, BASIC
        let table: [(&str, Pick, [&str; 5]); 9] = [
            ("accent", |p| p.accent, ["38;2;215;135;95", "38;5;173", "38;2;149;76;42", "38;5;94", "35"]),
            ("muted", |p| p.muted, ["38;2;138;138;138", "38;5;245", "38;2;99;93;85", "38;5;240", "39"]),
            ("ok", |p| p.ok, ["38;2;135;175;135", "38;5;108", "38;2;61;107;61", "38;5;59", "32"]),
            ("warn", |p| p.warn, ["38;2;215;175;95", "38;5;179", "38;2;121;89;17", "38;5;94", "33"]),
            ("crit", |p| p.crit, ["38;2;215;95;95", "38;5;167", "38;2;173;49;40", "38;5;130", "31"]),
            ("track", |p| p.track, ["38;2;58;58;58", "38;5;237", "38;2;206;199;186", "38;5;187", "90"]),
            ("background", |p| p.background, ["38;2;20;20;20", "38;5;233", "38;2;250;247;242", "38;5;231", "30"]),
            ("info", |p| p.info, ["38;2;135;175;215", "38;5;110", "38;2;47;95;143", "38;5;24", "36"]),
            ("violet", |p| p.violet, ["38;2;175;135;215", "38;5;140", "38;2;107;76;154", "38;5;60", "34"]),
        ];
        let codes = |depth: Depth, style: Style| Ink { colors: true, depth }.codes(style);
        for (role, pick, [dark, dark_256, light, light_256, basic]) in table {
            assert_eq!(codes(Depth::TrueColor, pick(&DARK).into()), dark, "{role}");
            assert_eq!(codes(Depth::EightBit, pick(&DARK).into()), dark_256, "{role}");
            assert_eq!(codes(Depth::TrueColor, pick(&LIGHT).into()), light, "{role}");
            assert_eq!(codes(Depth::EightBit, pick(&LIGHT).into()), light_256, "{role}");
            // Named colours are the same parameter at every depth.
            for depth in [Depth::Standard, Depth::EightBit, Depth::TrueColor] {
                assert_eq!(codes(depth, pick(&BASIC).into()), basic, "{role}");
            }
        }
        // The accent as the background of the ACTIVE badge.
        let on = |pal: &Palette| Style::PLAIN.on(pal.accent);
        assert_eq!(codes(Depth::TrueColor, on(&DARK)), "48;2;215;135;95");
        assert_eq!(codes(Depth::EightBit, on(&DARK)), "48;5;173");
        assert_eq!(codes(Depth::TrueColor, on(&LIGHT)), "48;2;149;76;42");
        assert_eq!(codes(Depth::EightBit, on(&LIGHT)), "48;5;94");
        assert_eq!(codes(Depth::Standard, on(&BASIC)), "45");
    }

    #[test]
    fn the_256_colour_ramp_ends() {
        assert_eq!(eight_bit(0, 0, 0), 16);
        assert_eq!(eight_bit(255, 255, 255), 231);
        assert_eq!(eight_bit(8, 8, 8), 232);
        assert_eq!(eight_bit(255, 0, 0), 196);
        assert_eq!(eight_bit(0, 0, 95), 17);
    }

    #[test]
    fn colour_depth_follows_the_environment() {
        assert_eq!(detect_depth("truecolor", "xterm"), Depth::TrueColor);
        assert_eq!(detect_depth(" 24BIT ", "xterm-256color"), Depth::TrueColor);
        assert_eq!(detect_depth("", "xterm-256color"), Depth::EightBit);
        assert_eq!(detect_depth("yes", "screen-256color"), Depth::EightBit);
        assert_eq!(detect_depth("", "xterm-kitty"), Depth::EightBit);
        assert_eq!(detect_depth("", "kitty"), Depth::EightBit);
        for term in ["xterm", "", "xterm-16color", "screen", "256color-xterm"] {
            assert_eq!(detect_depth("", term), Depth::Standard, "{term:?}");
        }
        // No styling at all, whatever else is said.
        for term in ["dumb", "DUMB", "unknown"] {
            assert_eq!(detect_depth("truecolor", term), Depth::None, "{term:?}");
        }
    }

    #[test]
    fn ansi_encoding() {
        let basic = Ink { colors: true, depth: Depth::Standard };
        // One escape pair per span: attributes, then foreground, then background.
        let stale_fill = bar_cells(Some(50.0), 2, true, None, &DARK);
        assert_eq!(TRUECOLOR.encode(&stale_fill), "\x1b[2;38;2;135;175;135m━\x1b[0m\x1b[38;2;58;58;58m─\x1b[0m");
        assert_eq!(basic.encode(&bar_cells(Some(100.0), 1, false, None, &BASIC)), "\x1b[31m━\x1b[0m");
        assert_eq!(basic.encode(&bar_cells(Some(60.0), 2, false, None, &BASIC)), "\x1b[32m━\x1b[0m\x1b[90m─\x1b[0m");
        assert_eq!(basic.encode(&Text::styled("━", BASIC.ok)), "\x1b[32m━\x1b[0m");
        let glyphs = tree(vec![Text::default(), Text::styled("x", Style::BOLD)]);
        assert_eq!(TRUECOLOR.encode(&glyphs[0]), "\x1b[2m├\x1b[0m ");
        assert_eq!(TRUECOLOR.encode(&glyphs[1]), "\x1b[2m└\x1b[0m \x1b[1mx\x1b[0m");
        // An unstyled span is raw text, and an empty one is nothing.
        let mut text = Text::default();
        text.raw("  ");
        text.push("", DARK.crit);
        text.push("a", DARK.crit);
        assert_eq!(TRUECOLOR.encode(&text), "  \x1b[38;2;215;95;95ma\x1b[0m");
        // Colour off, or a terminal that takes no styling: the text alone.
        assert_eq!(NO_COLOR.encode(&text), "  a");
        assert_eq!(Ink { colors: true, depth: Depth::None }.encode(&glyphs[1]), "└ x");
    }

    #[test]
    fn one_row_in_dark_truecolor() {
        // Bar width 10, line 90, 5h at 45% resetting 20:39, fresh.
        let l = Layout { ink: TRUECOLOR, ..layout(59, 5, 2, 37) };
        assert_eq!(l.bar_width(), 10);
        let five = window("5h", 45.0, Some(("1h 59m", "20:39")));
        let line = &tree(vec![l.usage_row(&five, false), Text::default()])[0];
        let cell = |code: &str, glyph: &str, n: usize| format!("\x1b[{code}m{glyph}\x1b[0m").repeat(n);
        let expected = [
            "\x1b[2m├\x1b[0m \x1b[38;2;138;138;138m5h: \x1b[0m".to_string(),
            cell("38;2;135;175;135", "━", 4),
            cell("38;2;135;175;135", "╸", 1),
            cell("38;2;58;58;58", "─", 4),
            cell("38;2;215;175;95", "┃", 1),
            " \x1b[38;2;135;175;135m 45%\x1b[0m".to_string(),
            "\x1b[38;2;138;138;138m   resets 20:39         \x1b[0m".to_string(),
            "\x1b[2min 1h 59m\x1b[0m".to_string(),
        ];
        assert_eq!(l.ink.encode(line), expected.concat());
    }

    // -- rows -----------------------------------------------------------------------

    #[test]
    fn tail_spans_and_their_styles() {
        let spans = |row: &UsageRow, stale: bool| tail(row, &DARK, stale).0;
        let span = |text: &str, style: Style| (text.to_string(), style);
        let (ok, warn, crit, muted) =
            (Style::fg(DARK.ok), Style::fg(DARK.warn), Style::fg(DARK.crit), Style::fg(DARK.muted));

        let refused = row("probe", RowKind::Rejected, Some(100.0), Some(("1d 3h", "Dec 2 06:00")));
        assert_eq!(
            spans(&refused, false),
            [span("rejected", crit), span("   until Dec 2 06:00   ", muted), span("in 1d 3h", Style::DIM)]
        );
        assert_eq!(spans(&row("probe", RowKind::Rejected, Some(100.0), None), false), [span("rejected", crit)]);

        let passed = row("5h", RowKind::Passed, None, Some(("0m", "Nov 26 03:20")));
        assert_eq!(spans(&passed, true), [span("   ?", muted), span("   reset  Nov 26 03:20", muted)]);

        let five = window("5h", 45.0, Some(("1h 59m", "20:39")));
        assert_eq!(
            spans(&five, false),
            [span(" 45%", ok), span("   resets 20:39         ", muted), span("in 1h 59m", Style::DIM)]
        );
        // A stale reading dims the figure only.
        assert_eq!(spans(&five, true)[0], span(" 45%", ok.dimmed()));
        assert_eq!(spans(&five, true)[1..], spans(&five, false)[1..]);

        let ahead =
            row("7d", RowKind::Window { marker: "  (ahead of pace)" }, Some(72.0), Some(("2d 23h", "Dec 20 22:20")));
        assert_eq!(
            spans(&ahead, false),
            [
                span(" 72%", warn),
                span("   resets Dec 20 22:20  ", muted),
                span("in 2d 23h", Style::DIM),
                span("  (ahead of pace)", warn)
            ]
        );
        let relief = UsageRow { resets_in_s: Some(10.0 * 3600.0), ..ahead.clone() };
        assert_eq!(spans(&relief, false)[2], span("in 2d 23h", ok));

        let full = row("Fable", RowKind::Window { marker: "  (!)" }, Some(100.0), None);
        assert_eq!(spans(&full, false), [span("100%", crit), span("  (!)", crit)]);
        // An unknown figure is muted, and never dimmed.
        let unknown = row("7d", RowKind::Window { marker: "" }, None, Some(("2d 23h", "Dec 20 22:20")));
        assert_eq!(spans(&unknown, true)[0], span("   ?", muted));
        assert_eq!(spans(&unknown, true).len(), 3);

        let amounts = || RowKind::Spend { amounts: "$12.34 / $100.00".into() };
        assert_eq!(
            spans(&row("$$", amounts(), Some(12.0), Some(("14d 3h", "Jan 1 00:00"))), false),
            [span(" 12%", ok), span("   resets Jan 1 00:00   ", muted), span("$12.34 / $100.00", muted)]
        );
        assert_eq!(
            spans(&row("$$", amounts(), Some(95.0), None), false),
            [span(" 95%", crit), span("   $12.34 / $100.00", muted)]
        );
    }

    /// Every shape of reading the walk has a branch for.
    fn readings() -> Vec<Value> {
        let week = 5.0 * DAY + 23.0 * 3600.0;
        vec![
            json!({
                "spend": {"used": 12.34, "limit": 1234.5, "pct": 1.0, "resets_at": iso(14.0 * DAY)},
                "five_hour": {"pct": 45.0, "resets_at": iso(7140.0)},
                "seven_day": {"pct": 62.0, "resets_at": iso(week)},
                "scoped": [
                    {"name": "Fable", "pct": 100.0, "resets_at": iso(week)},
                    {"name": "Opus", "pct": 71.0, "resets_at": iso(week)},
                    {"name": "", "pct": 5.0},
                    {"name": "Haiku", "pct": 30.0, "resets_at": iso(-60.0)},
                    "not a window",
                ],
                "rejected": {"resets_at": iso(900.0)},
            }),
            json!({
                "spend": {"used": 1.5, "limit": 50.0, "pct": 3.0},
                "five_hour": {"pct": 80.0, "resets_at": iso(-60.0)},
                "seven_day": {"pct": null, "resets_at": iso(DAY)},
                "scoped": [{"name": "Fable", "pct": 100.0}, {"name": "Opus"}],
                "rejected": {"resets_at": iso(-5.0)},
            }),
            json!({"five_hour": {"pct": 7.4}, "seven_day": {}, "rejected": {"resets_at": null}}),
            json!({"spend": {}, "five_hour": {"pct": 100.0, "resets_at": "soon"}}),
            json!({}),
            json!("token expired"),
        ]
    }

    #[test]
    fn bar_rows_say_what_plain_rows_say() {
        // Fetched a minute ago, a day and an hour into the weekly cycle.
        let fetched = Some(NOW - 60.0);
        for usage in readings() {
            let rows = build_usage_rows(&usage, fetched, NOW);
            let said: Vec<(String, String)> =
                rows.iter().map(|row| (row.label.clone(), tail(row, &DARK, false).plain())).collect();
            assert_eq!(said, usage_rows(&usage, fetched, NOW), "{usage}");
        }
        let rows = build_usage_rows(&readings()[0], fetched, NOW);
        let labels: Vec<&str> = rows.iter().map(|row| row.label.as_str()).collect();
        assert_eq!(labels, ["$$", "5h", "7d", "Fable", "Opus", "Haiku", "probe"]);
        assert_eq!(rows[0].kind, RowKind::Spend { amounts: "$12.34 / $1,234.50".into() });
        assert_eq!(rows[2].kind, RowKind::Window { marker: "  (ahead of pace)" });
        assert_eq!(rows[3].kind, RowKind::Window { marker: "  (!)" });
        assert_eq!((rows[1].pct, rows[1].resets_in_s), (Some(45.0), Some(7140.0)));
        // A passed window keeps no figure, so its bar is an empty track.
        assert_eq!((&rows[5].kind, rows[5].pct, rows[5].resets_in_s), (&RowKind::Passed, None, None));
        assert_eq!((&rows[6].kind, rows[6].pct, rows[6].resets_in_s), (&RowKind::Rejected, Some(100.0), Some(900.0)));
    }

    /// A bar line with its bar and the space after it taken out.
    fn without_bar(line: &str, l: &Layout) -> String {
        let lead = "├ ".chars().count() + l.label_width + 1 + 1;
        line.chars().take(lead).chain(line.chars().skip(lead + l.bar_width() + 1)).collect()
    }

    #[test]
    fn bar_blocks_say_what_plain_blocks_say() {
        let login = Some(NOW + 2.0 * DAY);
        let with = |block: Block, edit: fn(&mut UsageEntry)| {
            let mut block = block;
            edit(&mut block.entry);
            block
        };
        let mut blocks: Vec<Block> = Vec::new();
        for usage in readings().into_iter().filter(Value::is_object) {
            // Fresh; waiting for its next poll; failed; too old to act on.
            blocks.push(measured(usage.clone(), 0.0));
            blocks.push(Block { login_expires_at: login, ..measured(usage.clone(), 240.0) });
            blocks.push(with(measured(usage.clone(), 7300.0), |e| e.last_error = Some("http-429".into())));
            blocks.push(Block { login_expires_at: Some(NOW - 60.0), ..measured(usage, 2.0 * DAY) });
        }
        for sentinel in ["token expired", "foreign credential", "api key", "keychain unavailable", "re-login needed"] {
            let entry = UsageEntry { sentinel: Some(sentinel.into()), ..measured(five_and_seven(), 720.0).entry };
            blocks.push(Block { entry: entry.clone(), login_expires_at: login, hits: Vec::new() });
            blocks.push(Block { entry, login_expires_at: None, hits: vec![("seven_day".into(), NOW + DAY)] });
            let bare = UsageEntry { sentinel: Some(sentinel.into()), ..UsageEntry::default() };
            blocks.push(Block { entry: bare, login_expires_at: Some(NOW - 60.0), hits: Vec::new() });
        }
        let unread =
            |error: Option<&str>| UsageEntry { last_error: error.map(str::to_string), ..UsageEntry::default() };
        blocks.push(Block { entry: unread(None), login_expires_at: None, hits: Vec::new() });
        blocks.push(Block { entry: unread(Some("timeout")), login_expires_at: login, hits: Vec::new() });
        let hits = vec![("seven_day".to_string(), NOW + 3.0 * DAY), ("five_hour".to_string(), NOW + 1800.0)];
        blocks.push(Block { entry: unread(Some("setup-token")), login_expires_at: login, hits });

        for block in &blocks {
            let l = fitted(layout(120, 5, 0, 0), block);
            let bars = l.entry_lines(block, "3", NOW);
            let unbarred: Vec<String> = match Measured::of(block, NOW) {
                // Every line under the head is a bar row.
                Some(_) => bars
                    .iter()
                    .map(|line| if line.starts_with(['├', '└']) { without_bar(line, &l) } else { line.clone() })
                    .collect(),
                None => bars.clone(),
            };
            let expected = usage_entry_lines(&block.entry, "3", block.login_expires_at, &block.hits, NOW);
            assert_eq!(unbarred, expected, "{:?}", block.entry);
        }
    }

    // -- blocks ---------------------------------------------------------------------

    /// The first two accounts of the reference rendering.
    fn reference_blocks() -> (Measured, Measured) {
        let week = Some(("2d 23h", "Dec 20 22:20"));
        let first = Measured {
            head: None,
            rows: vec![
                row(
                    "$$",
                    RowKind::Spend { amounts: "$12.34 / $100.00".into() },
                    Some(12.0),
                    Some(("14d 3h", "Jan 1 00:00")),
                ),
                window("5h", 45.0, Some(("1h 59m", "20:39"))),
                row("7d", RowKind::Window { marker: "  (ahead of pace)" }, Some(62.0), week),
                row("Fable", RowKind::Window { marker: "  (!)" }, Some(100.0), week),
            ],
            stale: true,
            suffix: Some(" · 6m ago".into()),
            hits: Vec::new(),
            login: Some(Login {
                label: "login".into(),
                body: "      expires Dec 22 03:00  in 4d 12h".into(),
                expired: false,
            }),
        };
        let second = Measured {
            head: Some("last read 2h ago (http-429)".into()),
            rows: vec![row("5h", RowKind::Passed, None, Some(("0m", "Dec 17 03:20"))), window("7d", 22.0, week)],
            stale: true,
            suffix: None,
            hits: Vec::new(),
            login: None,
        };
        (first, second)
    }

    fn fitted_to_both(l: Layout, blocks: &(Measured, Measured)) -> Layout {
        l.fit(blocks.0.widths().into_iter().chain(blocks.1.widths()))
    }

    #[test]
    fn rendered_example_at_100_columns() {
        let blocks = reference_blocks();
        let l = fitted_to_both(layout(100, 5, 0, 0), &blocks);
        let (first, second) = blocks;
        assert_eq!((l.label_width, l.tail_width, l.room(), l.bar_width()), (5, 54, 31, 30));
        assert_eq!(
            plain(l.measured_lines(&first)),
            [
                "├ $$:    ━━━╸───────────────────────┃──  12%   resets Jan 1 00:00   $12.34 / $100.00",
                "├ 5h:    ━━━━━━━━━━━━━╸─────────────┃──  45%   resets 20:39         in 1h 59m",
                "├ 7d:    ━━━━━━━━━━━━━━━━━━╸────────┃──  62%   resets Dec 20 22:20  in 2d 23h  (ahead of pace)",
                "├ Fable: ━━━━━━━━━━━━━━━━━━━━━━━━━━━┃━━ 100%   resets Dec 20 22:20  in 2d 23h  (!) · 6m ago",
                "└ login:                                      expires Dec 22 03:00  in 4d 12h",
            ]
        );
        assert_eq!(
            plain(l.measured_lines(&second)),
            [
                "last read 2h ago (http-429)",
                "├ 5h:    ──────────────────────────────    ?   reset  Dec 17 03:20",
                "└ 7d:    ━━━━━━╸────────────────────┃──  22%   resets Dec 20 22:20  in 2d 23h",
            ]
        );
        // Nothing reaches past the window.
        for line in plain(l.measured_lines(&first)) {
            assert!(l.indent + cell_width(&line) <= l.columns, "{line}");
        }
    }

    #[test]
    fn rendered_example_at_84_columns_with_a_weekly_line() {
        let blocks = reference_blocks();
        let l = fitted_to_both(Layout { threshold: 80.0, weekly: Some(95.0), ..layout(84, 5, 0, 0) }, &blocks);
        let (first, _) = blocks;
        assert_eq!((l.room(), l.bar_width()), (15, 15));
        let lines = plain(l.measured_lines(&first));
        let tick = |line: &str| line.chars().position(|c| c == '┃').map(|at| at - "├ Fable: ".chars().count());
        // The threshold on the spend and 5h rows, the weekly line on the rest.
        assert_eq!(
            lines.iter().map(|line| tick(line)).collect::<Vec<_>>(),
            [Some(12), Some(12), Some(14), Some(14), None]
        );
        assert_eq!(lines[1], "├ 5h:    ━━━━━━╸─────┃──  45%   resets 20:39         in 1h 59m");
        assert!(lines[2].starts_with("├ 7d:    ━━━━━━━━━─────┃  62%   resets "), "{}", lines[2]);
        assert!(lines.iter().all(|line| l.indent + cell_width(line) <= l.columns));
        assert_eq!(l.switch_line("probe"), 95.0);
        let own = l.for_account(Some(60.0));
        assert_eq!(own.switch_line(FIVE_HOUR_LABEL), 60.0);
        assert_eq!(own.switch_line("7d"), 95.0);
        assert_eq!(Layout { weekly: None, ..l }.switch_line("7d"), 80.0);
    }

    #[test]
    fn a_passed_window_draws_an_empty_bar() {
        let block = measured(json!({"five_hour": {"pct": 50.0, "resets_at": iso(-60.0)}}), 0.0);
        let l = fitted(layout(110, 5, 0, 0), &block);
        let lines = l.entry_lines(&block, "1", NOW);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with(&format!("└ 5h: {}    ?   reset  ", "─".repeat(30))), "{}", lines[0]);
    }

    #[test]
    fn readings_carry_their_age_in_colour() {
        let l = |block: &Block| fitted(Layout { ink: TRUECOLOR, ..layout(110, 5, 0, 0) }, block);
        // A failed read heads the block in the warn colour.
        let mut failed = measured(five_and_seven(), 2.0 * DAY);
        failed.entry.last_error = Some("http-429".into());
        let lines = l(&failed).entry_lines(&failed, "1", NOW);
        assert_eq!(lines[0], "\x1b[38;2;215;175;95mlast read 2d ago (http-429)\x1b[0m");
        // Its bars are dimmed: nothing below reads as current.
        assert!(lines[1].contains("\x1b[2;38;2;135;175;135m━\x1b[0m"), "{}", lines[1]);
        // A reading only waiting for its next poll says so at the end, dimly.
        let waiting = measured(five_and_seven(), 240.0);
        let lines = l(&waiting).entry_lines(&waiting, "1", NOW);
        assert_eq!(lines.len(), 2);
        assert!(lines[1].ends_with("\x1b[2m · 4m ago\x1b[0m"), "{}", lines[1]);
        assert!(!lines[1].contains("\x1b[2;38;2;"), "{}", lines[1]);
        // An expired login is critical; one that is only due is muted.
        let expired = Block { login_expires_at: Some(NOW - 60.0), ..measured(five_and_seven(), 0.0) };
        let last = l(&expired).entry_lines(&expired, "1", NOW).pop().unwrap();
        assert!(last.contains("\x1b[38;2;215;95;95m") && last.contains("re-login needed"), "{last}");
        let due = Block { login_expires_at: Some(NOW + DAY), ..measured(five_and_seven(), 0.0) };
        let last = l(&due).entry_lines(&due, "1", NOW).pop().unwrap();
        assert!(!last.contains("\x1b[38;2;215;95;95m") && last.contains("in 1d 0h"), "{last}");
    }

    #[test]
    fn states_without_a_reading_are_notes_in_their_colours() {
        let l = Layout { ink: TRUECOLOR, ..layout(110, 5, 0, 0) };
        let state = |sentinel: &str| Block {
            entry: UsageEntry { sentinel: Some(sentinel.into()), ..UsageEntry::default() },
            login_expires_at: None,
            hits: Vec::new(),
        };
        let crit = "\x1b[38;2;215;95;95m";
        let warn = "\x1b[38;2;215;175;95m";
        let muted = "\x1b[38;2;138;138;138m";
        assert_eq!(
            l.entry_lines(&state("re-login needed"), "3", NOW),
            [format!("{crit}re-login needed — refresh token dead; run: cswap login 3\x1b[0m")]
        );
        assert_eq!(l.entry_lines(&state("api key"), "3", NOW), [format!("{muted}API key (no quota)\x1b[0m")]);
        // Every other sentinel is a warning, with what was last seen under it.
        let mut expired = state("token expired");
        expired.entry.last_good = Some(json!({"five_hour": {"pct": 53.0}, "seven_day": {"pct": 20.0}}));
        expired.entry.fetched_at = Some(NOW - 720.0);
        expired.login_expires_at = Some(NOW - DAY);
        let clock = timefmt::clock_string(NOW - DAY, NOW);
        assert_eq!(
            l.entry_lines(&expired, "3", NOW),
            [
                format!("{warn}token expired — refresh deferred this pass; retries automatically\x1b[0m"),
                format!("\x1b[2m├\x1b[0m {muted}last seen 53% used · 12m ago\x1b[0m"),
                format!("\x1b[2m└\x1b[0m {crit}login:       expired {clock:<12}  re-login needed\x1b[0m"),
            ]
        );
        // No reading at all.
        let mut unread = Block { entry: UsageEntry::default(), login_expires_at: Some(NOW + DAY), hits: Vec::new() };
        unread.entry.last_error = Some("timeout".into());
        unread.hits = vec![("seven_day".into(), NOW + 3.0 * DAY)];
        let lines = l.entry_lines(&unread, "6", NOW);
        assert_eq!(lines[0], format!("{warn}usage unavailable (timeout)\x1b[0m"));
        assert!(
            lines[1].starts_with(&format!("\x1b[2m├\x1b[0m {crit}limit: weekly limit hit   resets ")),
            "{}",
            lines[1]
        );
        assert!(lines[2].starts_with(&format!("\x1b[2m└\x1b[0m {muted}login:       expires ")), "{}", lines[2]);
    }

    // -- reported limits ------------------------------------------------------------

    fn two_hits() -> Vec<(String, f64)> {
        vec![("seven_day".to_string(), NOW + 3.0 * DAY - 60.0), ("five_hour".to_string(), NOW + 1800.0)]
    }

    #[test]
    fn a_reported_limit_is_worded_as_in_the_plain_layout() {
        let hits = two_hits();
        let plain_rows = limit_hit_rows(&hits, NOW);
        assert_eq!(plain_rows.len(), 2);
        for ((limit_type, resets_at), (label, body)) in hits.iter().zip(plain_rows) {
            let hit = Hit::new(limit_type, *resets_at, NOW);
            assert_eq!(label, HIT_LABEL);
            assert_eq!(format!("{}{}{}", hit.phrase, hit.resets, hit.countdown), body);
        }
    }

    #[test]
    fn a_reported_limit_gets_a_row_in_the_columns_of_the_windows() {
        let block =
            Block { hits: two_hits(), login_expires_at: Some(NOW + 2.0 * DAY), ..measured(five_and_seven(), 0.0) };
        let l = fitted(layout(100, 5, 0, 0), &block);
        assert_eq!(l.label_width, 5);
        let lines = l.entry_lines(&block, "1", NOW);
        assert_eq!(lines.len(), 5);
        let column = |line: &str, word: &str| line.find(word).map(|at| cell_width(&line[..at]));
        assert!(lines[2].starts_with("├ limit: weekly limit hit  "), "{}", lines[2]);
        assert!(lines[3].starts_with("├ limit: 5-hour limit hit  "), "{}", lines[3]);
        assert!(lines[2].ends_with("  in 2d 23h") && lines[3].ends_with("  in 30m"), "{lines:?}");
        // Reset under reset, countdown under countdown.
        for word in ["resets ", "  in "] {
            let columns: Vec<_> = lines[..4].iter().map(|line| column(line, word)).collect();
            assert!(columns[0].is_some() && columns.iter().all(|c| *c == columns[0]), "{word:?} {columns:?}");
        }
        // And the login clock under the reset clocks, as without the limits.
        assert_eq!(column(&lines[4], "expires ").map(|c| c + 1), column(&lines[0], "resets "));

        // Painted like a window at its limit: the phrase critical, a reset
        // within the hour (5h) or the day in the relief colour.
        let l = Layout { ink: TRUECOLOR, ..l };
        let lines = l.entry_lines(&block, "1", NOW);
        assert!(lines[2].contains("\x1b[38;2;215;95;95mweekly limit hit"), "{}", lines[2]);
        assert!(lines[2].ends_with("\x1b[2min 2d 23h\x1b[0m"), "{}", lines[2]);
        assert!(lines[3].ends_with("\x1b[38;2;135;175;135min 30m\x1b[0m"), "{}", lines[3]);
    }

    #[test]
    fn no_row_reaches_past_the_window_when_the_layout_fits() {
        let mut hits = two_hits();
        hits.push(("seven_day_a_rather_long_model_bucket".to_string(), NOW + 9.0 * DAY));
        let usage = readings().remove(0);
        let mut fitting = 0;
        for columns in 40..=130 {
            for (age, login) in [(0.0, None), (240.0, Some(NOW + DAY)), (7300.0, Some(NOW - 60.0))] {
                let block = Block { hits: hits.clone(), login_expires_at: login, ..measured(usage.clone(), age) };
                let l = fitted(layout(columns, 5, 0, 0), &block);
                if !l.fits() {
                    continue;
                }
                fitting += 1;
                for line in l.entry_lines(&block, "1", NOW).iter().filter(|line| line.starts_with(['├', '└'])) {
                    assert!(l.indent + cell_width(line) <= columns, "{columns}: {line}");
                }
            }
        }
        assert!(fitting > 100);
    }

    // -- header and instances -------------------------------------------------------

    const ACTIVE: Marks = Marks { active: true, usable_in: None };
    const IDLE: Marks = Marks { active: false, usable_in: None };

    fn header<'a>(num: &'a str, alias: &'a str, email: &'a str, marks: &'a Marks<'a>) -> Header<'a> {
        Header { num, email, alias, tag: None, marks, disabled: false, plan: None, plan_age: None }
    }

    fn plan(value: Value) -> Object {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn header_examples() {
        let l = layout(100, 5, 0, 0);
        let text = |h: &Header| l.ink.encode(&l.header(h));
        let work = Header { tag: Some("Example Corp"), ..header("1", "work", "alice@example.com", &ACTIVE) };
        assert_eq!(text(&work), "  1  work  alice@example.com  [Example Corp]  [ACTIVE]");
        assert_eq!(text(&header("1", "", "alice@example.com", &IDLE)), "  1  alice@example.com");
        assert_eq!(text(&header("12", "", "l@example.com", &IDLE)), " 12  l@example.com");
        assert_eq!(text(&header("123", "", "l@example.com", &IDLE)), "123  l@example.com");

        let max = plan(json!({"tier": "default_claude_max_20x"}));
        let first = Header {
            tag: Some("Acme"),
            plan: Some((plans::label(&max), plan_style(&max, &DARK))),
            ..header("1", "work", "a@example.com", &ACTIVE)
        };
        assert_eq!(text(&first), "  1  work  a@example.com  [Acme]  [ACTIVE]  · Max 20x");
        let free = plan(json!({"tier": "default_claude_ai"}));
        let second = Header {
            disabled: true,
            plan: Some((plans::label(&free), plan_style(&free, &DARK))),
            plan_age: Some("2d ago".into()),
            ..header("2", "", "b@example.com", &IDLE)
        };
        assert_eq!(text(&second), "  2  b@example.com  (disabled)  · Free (2d ago)");
        assert_eq!(text(&header("5", "", "api-key-5@token.local", &IDLE)), "  5  api-key-5@token.local");

        // `list --usable-first`: when an account at its limit is free again.
        let waiting = Marks { active: false, usable_in: Some("40m") };
        assert_eq!(text(&header("3", "", "c@example.com", &waiting)), "  3  c@example.com  · usable in 40m");
        let waiting = Marks { active: true, usable_in: Some("1d 0h") };
        let third = Header { plan: first.plan.clone(), ..header("3", "", "c@example.com", &waiting) };
        assert_eq!(text(&third), "  3  c@example.com  [ACTIVE]  · Max 20x  · usable in 1d 0h");
    }

    #[test]
    fn header_colours() {
        let work = Header { tag: Some("Example Corp"), ..header("1", "work", "alice@example.com", &ACTIVE) };
        let l = Layout { ink: TRUECOLOR, ..layout(100, 5, 0, 0) };
        assert_eq!(
            l.ink.encode(&l.header(&work)),
            [
                "\x1b[2m  1  \x1b[0m",
                "\x1b[1;38;2;215;135;95mwork\x1b[0m",
                "\x1b[38;2;138;138;138m  alice@example.com\x1b[0m",
                "\x1b[2m  [Example Corp]\x1b[0m",
                "  \x1b[1;38;2;20;20;20;48;2;215;135;95m ACTIVE \x1b[0m",
            ]
            .concat()
        );
        assert_eq!(
            l.ink.encode(&l.header(&header("1", "", "alice@example.com", &IDLE))),
            "\x1b[2m  1  \x1b[0m\x1b[1malice@example.com\x1b[0m"
        );
        let basic =
            Layout { palette: BASIC, ink: Ink { colors: true, depth: Depth::Standard }, ..layout(100, 5, 0, 0) };
        assert!(basic.ink.encode(&basic.header(&work)).ends_with("  \x1b[1;30;45m ACTIVE \x1b[0m"));
        // TERM=unknown: the stylers' colours are on, and nothing is styled.
        let unknown = Layout { ink: Ink { colors: true, depth: Depth::None }, ..layout(100, 5, 0, 0) };
        assert_eq!(
            unknown.ink.encode(&unknown.header(&work)),
            "  1  work  alice@example.com  [Example Corp]   ACTIVE "
        );
        // The rest of the line, each part in its own tone.
        let team = plan(json!({"tier": "x", "organizationType": "claude_team"}));
        let waiting = Marks { active: false, usable_in: Some("40m") };
        let rest = Header {
            disabled: true,
            plan: Some((plans::label(&team), plan_style(&team, &DARK))),
            plan_age: Some("2d ago".into()),
            ..header("2", "", "b@example.com", &waiting)
        };
        assert!(l.ink.encode(&l.header(&rest)).ends_with(
            &[
                "\x1b[38;2;138;138;138m  (disabled)\x1b[0m",
                "\x1b[38;2;138;138;138m  · \x1b[0m",
                "\x1b[38;2;135;175;215mTeam\x1b[0m",
                "\x1b[2m (2d ago)\x1b[0m",
                "\x1b[38;2;138;138;138m  · usable in 40m\x1b[0m",
            ]
            .concat()
        ));
    }

    #[test]
    fn plan_colour_ladder() {
        let accent = Style::fg(DARK.accent);
        for (value, style) in [
            (json!({"organizationType": "claude_pro"}), Style::fg(DARK.muted)),
            (json!({"tier": "default_claude_ai"}), Style::fg(DARK.muted)),
            (json!({"tier": "default_claude_max_5x"}), accent),
            (json!({"tier": "default_claude_max_20x", "planDisplayName": "Ultra"}), accent.bolded()),
            (json!({"organizationType": "claude_team"}), Style::fg(DARK.info)),
            (json!({"organizationType": "claude_enterprise"}), Style::fg(DARK.info)),
            (json!({"tier": "default_claude_ai", "subscriptionStatus": "canceled"}), Style::fg(DARK.warn)),
        ] {
            assert_eq!(plan_style(&plan(value.clone()), &DARK), style, "{value}");
        }
    }

    fn groups(items: &[(&str, &str, usize)]) -> Vec<((String, String), usize)> {
        items.iter().map(|(label, path, sessions)| ((label.to_string(), path.to_string()), *sessions)).collect()
    }

    #[test]
    fn instances_busiest_first_in_columns() {
        let l = layout(110, 5, 0, 0);
        assert_eq!(
            l.instance_lines(&groups(&[("CLI", "~/a", 1), ("VS Code", "~/longer/path", 1), ("Desktop", "~/b", 3)])),
            [
                "  ● Desktop  ~/b            (3 sessions)",
                "  ● CLI      ~/a            (1 session)",
                "  ● VS Code  ~/longer/path  (1 session)",
            ]
        );
        assert_eq!(
            l.instance_lines(&groups(&[("CLI", "~/work/app", 2), ("VS Code", "~/work/app", 1)])),
            ["  ● CLI      ~/work/app  (2 sessions)", "  ● VS Code  ~/work/app  (1 session)"]
        );
        assert!(l.instance_lines(&[]).is_empty());
        // Wide characters are padded by the cells they take.
        assert_eq!(
            l.instance_lines(&groups(&[("CLI", "~/仕事", 2), ("CLI", "~/workspace", 1)])),
            [
                format!("  ● CLI  ~/仕事{}  (2 sessions)", " ".repeat(5)),
                "  ● CLI  ~/workspace  (1 session)".to_string()
            ]
        );
    }

    #[test]
    fn instance_counts_line_up_only_while_every_row_fits() {
        let long = "~/workspace/a-rather-long-project-name/with/a/deep/sub/dir";
        for columns in [80, 60] {
            let l = layout(columns, 5, 0, 0);
            // One long path does not pad, and so wrap, every row.
            let lines = l.instance_lines(&groups(&[("CLI", "~/a", 2), ("Desktop", long, 1)]));
            assert_eq!(lines[0], "  ● CLI      ~/a  (2 sessions)");
            assert!(lines[1].ends_with("/sub/dir  (1 session)"), "{}", lines[1]);
            assert_eq!(
                l.instance_lines(&groups(&[("CLI", "~/a", 2), ("Desktop", "~/bcd", 1)])),
                ["  ● CLI      ~/a    (2 sessions)", "  ● Desktop  ~/bcd  (1 session)"]
            );
        }
    }

    #[test]
    fn instances_are_tinted_by_what_they_are() {
        let l = Layout { ink: TRUECOLOR, ..layout(110, 5, 0, 0) };
        let lines = l.instance_lines(&groups(&[("CLI", "~/a", 2), ("Cursor", "~/b", 1)]));
        assert_eq!(
            lines[0],
            [
                "  \x1b[38;2;215;135;95m●\x1b[0m \x1b[38;2;215;135;95mCLI   \x1b[0m  ~/a  ",
                "\x1b[2m(\x1b[0m\x1b[38;2;215;135;95m2\x1b[0m\x1b[2m sessions\x1b[0m\x1b[2m)\x1b[0m",
            ]
            .concat()
        );
        // Any label that is not an entrypoint of Claude Code is an IDE's name.
        assert!(lines[1].starts_with("  \x1b[38;2;175;135;215m●\x1b[0m \x1b[38;2;175;135;215mCursor\x1b[0m  ~/b  "));
        let tint = |label: &str| l.instance_row(label, "~", 1, 0, 0).0[1].1;
        assert_eq!(tint("Desktop"), Style::fg(DARK.info));
        for label in ["SDK", "MCP", "Agent", "Remote"] {
            assert_eq!(tint(label), Style::fg(DARK.muted), "{label}");
        }
        assert_eq!(tint("VS Code"), Style::fg(DARK.violet));
    }
}
