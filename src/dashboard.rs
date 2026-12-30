//! Interactive view over the list snapshot. Browsing and sorting never
//! read the Keychain, spawn workers or touch the network.
mod cards;
mod layout;
mod menu;
use crate::app::App;
use crate::autoswitch::{self, Engine};
use crate::display::bars::tui::{paint, Tone};
use crate::display::{self, bars::cell_width};
use crate::error::Result;
use crate::settings::AutoSettings;
use crate::style;
use crate::terminal::{Events, Screen};
use crate::{switch, timefmt, usage};
use menu::Menu;
use serde_json::Value;
use std::io;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Manual,
    Cached,
    Watch,
    Preview,
    Auto,
}

impl Mode {
    fn can_switch(self) -> bool {
        matches!(self, Self::Manual | Self::Watch)
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

// All account names and errors pass through this before styling. Never
// interpret control sequences from a stored alias or server response.
fn fit(value: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for t in chars.by_ref() {
                if ('@'..='~').contains(&t) {
                    break;
                }
            }
            continue;
        }
        if c.is_control() {
            continue;
        }
        let w = cell_width(c.encode_utf8(&mut [0; 4]));
        if used + w > width {
            break;
        }
        used += w;
        out.push(c);
    }
    out
}

fn reading(row: &Value) -> &Value {
    if row["usage"].is_object() {
        &row["usage"]
    } else {
        &row["lastGoodUsage"]
    }
}

struct View {
    menu: Option<Menu>,
    cursor: usize,
    root_cursor: usize,
    theme: String,
    armed: bool,
    adjusting: Option<f64>,
    mode: Mode,
    rows: Vec<Value>,
    selected: usize,
    by_quota: bool,
    details: bool,
    help: bool,
    confirm: bool,
    message: String,
    weekly: Option<f64>,
    interval: f64,
    models: Vec<String>,
    strategy: String,
    log: std::collections::VecDeque<String>,
    motion: bool,
    frame: usize,
    threshold: f64,
}

impl View {
    fn new(mode: Mode, threshold: f64) -> Self {
        Self {
            mode,
            menu: None,
            cursor: 0,
            root_cursor: 0,
            theme: String::new(),
            armed: false,
            adjusting: None,
            rows: vec![],
            selected: 0,
            by_quota: false,
            details: true,
            help: false,
            confirm: false,
            message: String::new(),
            weekly: None,
            interval: 30.,
            models: vec![],
            strategy: String::new(),
            log: Default::default(),
            motion: false,
            frame: 0,
            threshold,
        }
    }

    fn home(&mut self) {
        self.menu = Some(Menu::Home);
        self.cursor = self.root_cursor;
        self.mode = Mode::Manual;
        self.armed = false;
        self.message.clear();
    }

    fn can_switch(&self) -> bool {
        self.mode == Mode::Manual || (self.mode == Mode::Watch && self.armed)
    }

    fn order(&mut self) {
        // The incoming snapshot is already in upstream usable-first order.
        self.rows.sort_by_key(|r| r[if self.by_quota { "rank" } else { "number" }].as_i64());
    }

    fn reload(&mut self, app: &App, cached: bool) -> Result<()> {
        let mut doc = display::snapshot(app, cached, true, true)?;
        let slot = self.rows.get(self.selected).and_then(|r| r["number"].as_i64());
        self.rows = doc["accounts"].as_array_mut().map(std::mem::take).unwrap_or_default();
        for (rank, row) in self.rows.iter_mut().enumerate() {
            row["rank"] = rank.into();
        }
        self.order();
        self.selected = self
            .rows
            .iter()
            .position(|r| r["number"].as_i64() == slot)
            .or_else(|| self.rows.iter().position(|r| r["active"] == true))
            .unwrap_or(0);

        self.confirm = false;
        Ok(())
    }

    fn key(&mut self, key: u8) -> Action {
        if matches!(key, 3 | 4) {
            return Action::Quit;
        }
        if let Some(menu) = self.menu {
            if self.motion && matches!(key, b'j' | b'k') {
                self.frame = 4;
            }
            self.message.clear();
            return menu.key(self, key);
        }
        if self.confirm {
            self.confirm = false;
            return match (key, self.mode) {
                (b'y', Mode::Preview) => Action::Open(Mode::Auto),
                (b'y', _) => Action::Switch,
                _ => Action::Draw,
            };
        }
        if let Some(pct) = self.adjusting {
            match key {
                b'<' | b'-' => self.adjusting = Some((pct - 1.).max(40.)),
                b'>' | b'+' => self.adjusting = Some((pct + 1.).min(99.9)),
                27 | b'q' => self.adjusting = None,
                b'\r' | b'\n' => {
                    self.threshold = pct;
                    self.adjusting = None;
                    return Action::Threshold;
                }
                _ => {}
            }
            return Action::Draw;
        }
        if self.help || key == b'?' {
            self.help = !self.help;
            return Action::Draw;
        }
        if self.mode == Mode::Watch && (key == b's' || (self.armed && matches!(key, 27 | b'q'))) {
            self.armed = !self.armed;
            self.selected = self.rows.iter().position(|r| r["active"] == true).unwrap_or(0);
            return Action::Draw;
        }
        if matches!(key, 27 | b'q') || (self.mode == Mode::Manual && key == b's') {
            return if self.mode == Mode::Cached { Action::Quit } else { Action::Home };
        }
        if matches!(self.mode, Mode::Auto | Mode::Preview) {
            match key {
                b'l' if self.mode == Mode::Auto => return Action::Open(Mode::Preview),
                b'l' => self.confirm = true,
                b't' => self.adjusting = Some(self.threshold),
                _ => {}
            }
        } else {
            self.message.clear();
        }
        let n = self.rows.len();
        match key {
            b'r' | b'f' => return Action::Refresh,
            b'd' => self.details = !self.details,
            b'j' if n > 0 => self.selected = (self.selected + 1) % n,
            b'k' if n > 0 => self.selected = (self.selected + n - 1) % n,
            b'g' => self.selected = 0,
            b'G' => self.selected = n.saturating_sub(1),
            b'o' if n > 0 => {
                let slot = self.rows[self.selected]["number"].as_i64();
                self.by_quota = !self.by_quota;
                self.order();
                self.selected = self.rows.iter().position(|r| r["number"].as_i64() == slot).unwrap_or(0);
            }
            b'\n' | b'\r' if self.can_switch() && n > 0 => {
                if self.rows[self.selected]["active"] == true {
                    self.message = "Already active".into();
                } else {
                    self.confirm = true;
                }
            }
            _ => {}
        }
        Action::Draw
    }
}

#[derive(Debug, PartialEq)]
enum Action {
    Open(Mode),
    Home,
    Manage(Menu),
    Threshold,
    Quit,
    Draw,
    Refresh,
    Switch,
}

#[derive(Default)]
struct Input {
    escape: Vec<u8>,
    pasting: bool,
}
impl Input {
    fn feed(&mut self, b: u8) -> Option<u8> {
        if b == 27 {
            self.escape.clear();
            self.escape.push(b);
            return None;
        }
        if !self.escape.is_empty() {
            self.escape.push(b);
            if self.escape.len() == 2 && matches!(b, b'[' | b'O') {
                return None;
            }
            if self.escape.len() < 16 && !(0x40..=0x7e).contains(&b) {
                return None;
            }
            let key = match self.escape.as_slice() {
                b"\x1b[200~" => {
                    self.pasting = true;
                    None
                }
                b"\x1b[201~" => {
                    self.pasting = false;
                    None
                }
                b"\x1b[D" | b"\x1bOD" => Some(b'<'),
                b"\x1b[C" | b"\x1bOC" => Some(b'>'),
                b"\x1b[A" | b"\x1bOA" => Some(b'k'),
                b"\x1b[B" | b"\x1bOB" => Some(b'j'),
                _ if self.escape.len() == 2 => Some(b),
                _ => None,
            };
            self.escape.clear();
            return key.filter(|_| !self.pasting);
        }
        (!self.pasting).then_some(b)
    }
}

pub fn run(app: &App, mode: Mode, interval: Option<f64>) -> Result<i32> {
    let mut events = Events::new()?;
    autoswitch::start_dashboard();
    // Sense the terminal background while stdin is still in cooked mode,
    // before the screen takes it over — always, so cycling the theme to
    // `auto` later works even when the starting theme is explicit. Then
    // drain any late reply so it isn't reissued as keystrokes.
    let _ = crate::appearance::detect_terminal_background();
    style::set_theme(crate::appearance::resolve_theme(&app.settings.get_string("ui.theme")).name());
    crate::appearance::drain_stdin();
    let mut screen = Screen::enter()?;
    let mut settings = AutoSettings::from(&app.settings);
    if let Some(v) = interval {
        settings.interval_seconds = AutoSettings::clamp("autoswitch.intervalSeconds", v);
    }
    let mut view = View::new(mode, settings.threshold);
    view.weekly = settings.weekly_threshold;
    view.interval = settings.interval_seconds;
    view.models = settings.models();
    view.strategy = settings.strategy.clone();
    view.theme = app.settings.get_string("ui.theme");
    if mode == Mode::Manual {
        view.home();
    }
    let mut engine = (mode == Mode::Auto).then(|| Engine::new(app, settings.clone(), false, false));
    let mut input = Input::default();
    let mut next = matches!(mode, Mode::Auto | Mode::Watch).then(Instant::now);
    let mut look = None;
    let mut action = Action::Draw;
    screen.draw(vec!["   Loading accounts…".into()])?;
    if next.is_none() {
        view.reload(app, true)?;
    }
    while !autoswitch::stopping() {
        if action == Action::Quit {
            break;
        }
        match action {
            Action::Home | Action::Open(_) => {
                if action == Action::Home {
                    view.log.clear();
                    view.by_quota = false;
                    view.order();
                    view.details = true;
                }
                engine = None;
                look = None;
                next = None;
                view.message.clear();
                view.armed = false;
                view.menu = None;
                view.frame = 0;
                view.selected = view.rows.iter().position(|r| r["active"] == true).unwrap_or(0);
                if let Action::Open(target) = action {
                    view.mode = target;
                    if matches!(target, Mode::Auto | Mode::Preview) {
                        let mut policy = settings.clone();
                        policy.threshold = view.threshold;
                        engine = Some(Engine::new(app, policy, target == Mode::Preview, false));
                    }
                    if target != Mode::Manual {
                        next = Some(Instant::now());
                        screen.draw(view.render(screen.size()))?;
                    }
                } else {
                    view.home();
                    view.threshold = settings.threshold;
                }
                action = Action::Draw;
            }
            Action::Threshold => {
                if let Some(e) = engine.as_mut() {
                    e.set_dashboard_threshold(view.threshold);
                    next = Some(Instant::now());
                }
                action = Action::Draw;
            }
            Action::Manage(menu) => {
                drop(screen);
                if let Err(e) = menu.manage(&mut view, app) {
                    style::error(&e.message());
                }
                if autoswitch::stopping() {
                    return Ok(130);
                }
                style::prompt("Press Enter to return to the menu ");
                screen = Screen::enter()?;
                view.home();
                app.invalidate_snapshot();
                view.reload(app, true)?;
                action = Action::Draw;
            }
            _ => {}
        }
        if let Some(engine) = engine.as_mut() {
            let due = next.is_some_and(|at| Instant::now() >= at);
            let scan = look.is_some_and(|at| Instant::now() >= at);
            if due || (scan && engine.limit_hit()) {
                let (message, delay) = engine.screen_tick();
                if view.log.len() >= 32 {
                    view.log.pop_front();
                }
                view.log.push_back(format!("   {}  {message}", chrono::Local::now().format("%H:%M:%S")));
                view.message.clear();
                next = Some(Instant::now() + delay);
                action = Action::Refresh;
            }
            if due || scan {
                look = engine.watch_interval().map(|d| Instant::now() + d);
            }
        } else if next.is_some_and(|at| Instant::now() >= at) && !view.confirm && action != Action::Switch {
            action = Action::Refresh;
        }
        if action == Action::Switch {
            let row = &view.rows[view.selected];
            let expected = (text(&row["email"]), text(&row["organizationUuid"]), text(&row["uuid"]));
            let num = row["number"].to_string();
            view.message = format!("Switching to #{num}...");
            screen.draw(view.render(screen.size()))?;
            let result = switch::switch_checked(app, &num, false, false, false, Some(expected));
            if result.as_ref().is_ok_and(Option::is_some) {
                if view.mode == Mode::Manual {
                    view.home();
                } else {
                    view.armed = false;
                }
            }
            view.message = match result {
                Ok(Some(result)) => result.warnings.first().cloned().unwrap_or(result.message),
                Ok(None) => "No change".into(),
                Err(e) => e.message(),
            };
            app.invalidate_snapshot();
            view.reload(app, true)?;
        } else if action == Action::Refresh {
            let cached = !view.mode.can_switch();
            if !cached {
                view.message = "Checking due readings...".into();
                screen.draw(view.render(screen.size()))?;
            }
            if let Err(e) = view.reload(app, cached) {
                view.message = e.message();
            } else if !cached {
                view.message.clear();
            }
            if view.mode == Mode::Watch {
                next = Instant::now().checked_add(Duration::from_secs_f64(interval.unwrap_or(30.).max(5.)));
            }
        }
        screen.draw(view.render(screen.size()))?;
        if autoswitch::stopping() {
            break;
        }
        let until = if view.confirm { None } else { next.into_iter().chain(look).min() };
        action = Action::Draw;
        let animation = (view.frame > 0).then(|| Instant::now() + Duration::from_millis(105));
        let until = until.into_iter().chain(animation).min();
        let escape = (!input.escape.is_empty()).then(|| Instant::now() + Duration::from_millis(50));
        if events.wait(true, escape.or(until))? {
            let mut buf = [0u8; 64];
            let n = match screen.read_keys(&mut buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                other => other?,
            };
            if n == 0 {
                break;
            }
            for &byte in &buf[..n] {
                if let Some(key) = input.feed(byte) {
                    action = view.key(key);
                    if action == Action::Refresh {
                        // A refresh the user asks for always reads the store.
                        app.invalidate_snapshot();
                    }
                    if action != Action::Draw || view.confirm {
                        break;
                    }
                }
            }
        } else if escape.is_some_and(|end| Instant::now() >= end) {
            if input.escape == [27] && !input.pasting {
                action = view.key(27);
            }
            input.escape.clear();
        } else if animation.is_some_and(|at| Instant::now() >= at) {
            view.frame -= 1;
        } else if until.is_none_or(|at| Instant::now() < at) {
            screen.invalidate();
        }
    }
    Ok(if autoswitch::stopping() { 130 } else { 0 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn view(mode: Mode) -> View {
        let mut v = View::new(mode, 90.0);
        v.rows = vec![
            json!({"number":1,"rank":1,"alias":"work","email":"one@example.com","active":true,"usage":{"fiveHour":{"pct":65.0}}}),
            json!({"number":2,"rank":0,"alias":"東京","email":"two@example.com","usage":{"sevenDay":{"pct":100.0}}}),
        ];
        v
    }

    #[test]
    fn home_navigates_actions_and_auto_requires_consent() {
        let mut v = view(Mode::Manual);
        v.home();
        for size in [(32, 7), (56, 12), (80, 24)] {
            let frame = v.render(size);
            assert!(frame.len() <= size.1);
            assert!(frame.iter().all(|s| cell_width(&fit(s, usize::MAX)) < size.0));
            assert!(frame.iter().any(|s| s.contains("Auto-switch view")));
        }
        v.key(b'j');
        v.key(b'j');
        assert_eq!(v.selected, 0);
        assert_eq!(v.key(b'\r'), Action::Open(Mode::Preview));
        assert_eq!(v.key(b'g'), Action::Open(Mode::Preview));
        let mut v = view(Mode::Preview);
        assert_eq!(v.key(b'l'), Action::Draw);
        assert_eq!(v.key(27), Action::Draw);
        assert_eq!(v.key(b'y'), Action::Draw);
        v.key(b'l');
        assert_eq!(v.key(b'y'), Action::Open(Mode::Auto));
        let mut live = view(Mode::Auto);
        assert_eq!(live.key(b'l'), Action::Open(Mode::Preview));
        assert_eq!(live.key(27), Action::Home);
    }

    #[test]
    fn watch_requires_selection_and_cached_cannot_enter_auto() {
        let mut v = view(Mode::Watch);
        v.key(b'j');
        v.key(b'\r');
        assert!(!v.confirm);
        v.key(b's');
        assert!(v.armed);
        assert_eq!(v.key(27), Action::Draw);
        assert!(!v.armed);
        assert_eq!(v.key(27), Action::Home);
        let mut cached = view(Mode::Cached);
        for key in b"gwlys" {
            assert_eq!(cached.key(*key), Action::Draw);
        }
        assert_eq!(cached.key(27), Action::Quit);
    }

    #[test]
    fn submenus_return_to_their_parent() {
        let mut v = view(Mode::Manual);
        v.home();
        for (i, menu) in [Menu::Add, Menu::Toggle, Menu::Remove, Menu::Theme].into_iter().enumerate() {
            v.cursor = i + 3;
            v.key(b'\r');
            assert_eq!(v.menu, Some(menu));
            v.key(b'k');
            v.key(b'\r');
            assert_eq!(v.menu, Some(Menu::Home));
            assert_eq!(v.cursor, i + 3);
        }
    }

    #[test]
    fn navigation_and_sort_keep_the_selected_account() {
        let mut v = view(Mode::Manual);
        assert_eq!(v.key(b'k'), Action::Draw);
        assert_eq!(v.selected, 1);
        v.key(b'o');
        assert_eq!(v.selected, 0);
        assert_eq!(v.rows[v.selected]["number"], 2);
        v.key(b'j');
        assert_eq!(v.rows[v.selected]["number"], 1);
        v.key(b'\r');
        assert!(!v.confirm);
    }

    #[test]
    fn only_a_confirmed_manual_target_can_switch() {
        for mode in [Mode::Manual, Mode::Watch, Mode::Cached, Mode::Auto] {
            let mut v = view(mode);
            if mode == Mode::Watch {
                v.key(b's');
            }
            v.key(b'j');
            v.key(b'\r');
            assert_eq!(v.key(b'n'), Action::Draw);
            assert_eq!(v.key(b'y'), Action::Draw);
            v.key(b'\r');
            assert_eq!(v.key(b'y'), if mode.can_switch() { Action::Switch } else { Action::Draw });
        }
    }

    #[test]
    fn escape_sequences_survive_split_reads_and_paste_is_inert() {
        let mut input = Input::default();
        let keys: Vec<_> = b"\x1b[B\x1b[200~j\ryqr\x1b[201~\x1b[A"
            .iter()
            .filter_map(|b| input.feed(*b))
            .filter(|b| *b != 27)
            .collect();
        assert_eq!(keys, b"jk");
        assert_eq!(fit("\x1b[31mred\x1b[0m\r\n東京", 5), "red東");
    }

    #[test]
    fn frames_fit_and_keep_selection_on_screen() {
        let mut v = view(Mode::Manual);
        v.selected = 1;
        for cols in [10, 32, 40, 64, 65, 80, 120] {
            for height in [4, 7, 10, 12, 20, 80] {
                let frame = v.render((cols, height));
                assert!(frame.len() <= height);
                for row in &frame {
                    assert!(cell_width(&fit(row, usize::MAX)) < cols, "{cols}: {row}");
                }
                if cols >= 32 && height >= 7 {
                    assert!(frame.iter().any(|s| s.contains("東京")));
                }
            }
        }
    }

    #[test]
    fn auto_shows_mode_threshold_and_recent_decisions() {
        let mut v = view(Mode::Preview);
        v.log.push_back("12:00:00  below threshold".into());
        let frame = v.render((80, 24)).join("\n");
        for item in ["DRY-RUN", "threshold 90%", "Go live", "below threshold", "Other accounts"] {
            assert!(frame.contains(item));
        }
        v.mode = Mode::Auto;
        assert!(v.render((32, 7)).join("\n").contains("LIVE"));
    }

    #[test]
    fn animation_is_optional_and_only_starts_on_menu_input() {
        let mut v = view(Mode::Manual);
        v.home();
        v.key(b'j');
        assert_eq!(v.frame, 0);
        v.cursor = 6;
        v.key(b'\r');
        v.cursor = 3;
        assert_eq!(v.key(b'\r'), Action::Draw);
        assert!(v.motion);
        assert_eq!(v.frame, 4);
        v.frame = 2;
        assert!(v.render((80, 24)).join("\n").contains("=-.-="));
        v.key(b'\r');
        assert_eq!(v.frame, 0);
        assert!(!v.motion);
    }

    #[test]
    fn watch_bars_read_at_the_extremes() {
        // The `watching all accounts` cards draw through the same bar
        // helper: with styling stripped, an empty window shows no fill and
        // a full one fills its bar (bar the auto-switch tick's cell).
        let mut v = view(Mode::Watch);
        v.rows[0]["usage"] = json!({"fiveHour": {"pct": 0.0}, "sevenDay": {"pct": 39.0}});
        v.rows[1]["usage"] = json!({"fiveHour": {"pct": 100.0}, "sevenDay": {"pct": 99.0}});
        let frame: Vec<String> = v.render((100, 30)).iter().map(|s| fit(s, usize::MAX)).collect();
        assert!(frame.iter().any(|s| s.contains("watching all accounts")), "{frame:?}");
        let extent = |frame: &[String], figure: &str| -> (f64, usize) {
            let line = frame
                .iter()
                .find(|s| s.contains(figure) && s.chars().any(|c| "━╸─".contains(c)))
                .unwrap_or_else(|| panic!("no bar row with {figure} in {frame:?}"));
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
        let (zero, width) = extent(&frame, "  0%");
        assert_eq!(zero, 0.0, "{frame:?}");
        let (part, _) = extent(&frame, " 39%");
        assert!((part - 39.0 / 100.0 * width as f64).abs() <= 0.5, "{frame:?}");
        let (full, _) = extent(&frame, "100%");
        assert_eq!(full, width as f64 - 1.0, "{frame:?}");
        // The rest of the controlled set: a small partial reads near-empty
        // and a climbing window stops short of the tick.
        v.rows[0]["usage"] = json!({"fiveHour": {"pct": 3.0}, "sevenDay": {"pct": 74.0}});
        let frame: Vec<String> = v.render((100, 30)).iter().map(|s| fit(s, usize::MAX)).collect();
        let (small, _) = extent(&frame, "  3%");
        assert!((small - 3.0 / 100.0 * width as f64).abs() <= 0.5 && small <= 1.0, "{frame:?}");
        let (climbing, _) = extent(&frame, " 74%");
        assert!((climbing - 74.0 / 100.0 * width as f64).abs() <= 0.5, "{frame:?}");
    }

    #[test]
    fn cards_show_missing_values_as_unknown() {
        let mut v = view(Mode::Watch);
        v.rows[0]["usage"]["fiveHour"]["pct"] = Value::Null;
        let frame = v.render((84, 24)).join("\n");
        assert!(frame.contains("watching all accounts"));
        assert!(frame.lines().any(|s| s.contains("5h") && (s.contains('?') || s.contains("usage unknown"))));
        assert!(frame.contains("100%"));
    }
}
