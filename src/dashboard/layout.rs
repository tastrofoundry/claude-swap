use super::cards::mini;
use super::*;
use Tone::*;

pub(super) fn highlight(label: &str, w: usize) -> String {
    if !style::color_enabled() {
        return format!(" > {label}");
    }
    let pad = " ".repeat(w.saturating_sub(4 + cell_width(&fit(label, w))));
    format!(" {}{} ", paint(Alias, "▌"), paint(Focus, &format!(" {label}{pad}")))
}

pub(super) fn selected_line(label: &str, w: usize) -> String {
    highlight(&paint(Number, &fit(label, w - 4)), w)
}

pub(super) fn finish(out: &mut Vec<String>, w: usize, h: usize, keys: &str) {
    out.resize(h - 1, String::new());
    let keys = fit(keys, w);
    if !style::color_enabled() {
        out.push(keys);
        return;
    }
    let mut footer = String::new();
    let mut hotkey = true;
    let mut spaces = 0;
    for word in keys.split_inclusive(' ') {
        let part = word.trim_end();
        if !part.is_empty() {
            if hotkey {
                footer.push_str(&paint(Alias, part));
            } else {
                footer.push_str(part);
            }
            spaces = 0;
            hotkey = false;
        }
        if word.ends_with(' ') {
            footer.push(' ');
            spaces += 1;
            if spaces >= 2 {
                hotkey = true;
            }
        }
    }
    footer.push_str(&" ".repeat(w - cell_width(&keys)));
    out.push(paint(Footer, &footer));
}

impl View {
    pub(super) fn overview(&self, w: usize, room: usize, only_active: bool) -> Vec<String> {
        if self.rows.is_empty() {
            return vec![fit("   No managed accounts yet. Choose Add account.", w)];
        }
        let active = self.rows.iter().position(|r| r["active"] == true);
        if only_active && active.is_none() {
            return vec![fit("   No active managed login", w)];
        }
        let mut lines = vec![];
        let mut anchor = 0;
        for (i, row) in self.rows.iter().enumerate() {
            if Some(i) == active {
                if !lines.is_empty() {
                    lines.push(String::new());
                }
                anchor = lines.len();
                lines.extend(self.card(row, w, false));
                if !only_active && i + 1 < self.rows.len() {
                    lines.push(String::new());
                }
            } else if !only_active {
                lines.push(mini(row, w));
            }
        }
        let start = anchor.min(lines.len().saturating_sub(room));
        lines.into_iter().skip(start).take(room).collect()
    }

    fn accounts(&self, w: usize, room: usize) -> Vec<String> {
        if self.rows.is_empty() {
            return vec![fit("   No managed accounts yet.", w)];
        }
        let mut lines = vec![];
        let mut start = 0;
        for (i, r) in self.rows.iter().enumerate() {
            if i > 0 {
                lines.push(String::new());
            }
            let pos = lines.len();
            if self.details || i == self.selected {
                lines.extend(self.card(r, w, self.can_switch() && i == self.selected));
            } else {
                lines.push(mini(r, w));
            }
            if i == self.selected && lines.len() > room {
                start = pos;
            }
            if i >= self.selected && lines.len() - start >= room {
                break;
            }
        }
        lines.into_iter().skip(start).take(room).collect()
    }

    fn auto_panel(&self, w: usize, room: usize) -> Vec<String> {
        let mut out = self.overview(w, room.saturating_sub(4).max(1), true);
        if room > 10 {
            out.insert(0, String::new());
        }
        let mode = if self.mode == Mode::Auto { "LIVE" } else { "DRY-RUN" };
        let threshold = usage::fmt_g(self.adjusting.unwrap_or(self.threshold));
        let badge = paint(if self.mode == Mode::Auto { Live } else { Preview }, &format!(" {mode} "));
        let weekly = self.weekly.map(|p| format!(" · weekly {}%", usage::fmt_g(p))).unwrap_or_default();
        let mut summary = format!("threshold {threshold}%");
        let budget = w - 6 - mode.len();
        for part in [&weekly, &format!(" · poll every {:.0}s", self.interval), &format!(" · {}", self.strategy)] {
            if summary.len() + part.len() <= budget {
                summary.push_str(part);
            }
        }
        out.push(String::new());
        out.push(format!(
            "  {badge}  {}",
            paint(if self.adjusting.is_some() { Alias } else { Muted }, &fit(&summary, budget))
        ));
        if out.len() + 4 < room {
            let candidates = self.candidates(w, (room - out.len() - 3).min(5));
            out.push(String::new());
            out.push(paint(Muted, "   Other accounts · by headroom"));
            if candidates.is_empty() {
                out.push(paint(Muted, "   None enabled"));
            } else {
                out.extend(candidates);
            }
        }
        if out.len() + 1 < room {
            out.push(paint(Rule, &"─".repeat(w)));
            for event in self.log.iter().skip(self.log.len().saturating_sub(room - out.len())) {
                out.push(paint(Muted, &fit(event, w)));
            }
        }
        out.truncate(room);
        out
    }

    pub(super) fn render(&self, (cols, h): (usize, usize)) -> Vec<String> {
        let w = cols.saturating_sub(1);
        if h < 7 || w < 31 {
            return vec![fit("cswap / enlarge window", w)];
        }
        if let Some(menu) = self.menu {
            return menu.render(self, w, h);
        }
        let auto = matches!(self.mode, Mode::Auto | Mode::Preview);
        let mut out = vec![];
        let mut hint = match self.mode {
            Mode::Manual => " Enter Switch    Esc Back    ? Help",
            Mode::Watch if self.armed => " Enter Switch    Esc Cancel",
            Mode::Watch => " s Switch    Esc Back    f Refresh    ? Help",
            Mode::Cached => " q Quit    r Reload    ? Help",
            Mode::Preview => " l Go live    t Threshold    Esc Back",
            Mode::Auto => " l Dry-run    Esc Stop & back    t Threshold",
        };
        if w < 46 && auto {
            hint = if self.mode == Mode::Auto {
                " l Dry-run  Esc Stop  t Adjust"
            } else {
                " l Go live  Esc Back  t Adjust"
            };
        }
        if self.help {
            out.push(paint(Alias, "   Keyboard"));
            for key in [
                "↑ ↓   Move",
                "o     Change account order",
                "d     Expand all accounts",
                "f     Refresh (local in read-only and Auto)",
                "Esc   Back",
            ] {
                out.push(fit(&format!("   {key}"), w));
            }
            hint = " ? Close help";
        } else if auto {
            out = self.auto_panel(w, h - 2);
        } else {
            let title = match self.mode {
                Mode::Watch if !self.armed => "watching all accounts",
                Mode::Cached => "accounts · read only",
                _ => "switch to which account?",
            };
            if h >= 12 {
                out.push(String::new());
            }
            out.push(paint(Muted, &format!("   {title}")));
            if h >= 12 {
                out.push(String::new());
            }
            out.extend(self.accounts(w, h - 2 - out.len()));
        }
        if self.confirm {
            let prompt = if auto {
                "Go live? Automatically switch accounts?".to_string()
            } else {
                let r = &self.rows[self.selected];
                format!("Switch to #{} {}?", r["number"], text(&r["email"]))
            };
            out.push(paint(Alias, &fit(&format!("   {prompt}"), w)));
            hint = " y Confirm    n Cancel";
        } else if self.adjusting.is_some() {
            out.push(paint(Muted, &fit("   Session threshold only", w)));
            hint =
                if w < 39 { " ←/→   Enter Apply   Esc Undo" } else { " ←/→ Adjust   Enter Apply   Esc Cancel" };
        } else if !self.message.is_empty() {
            out.push(paint(Warn, &fit(&format!("   {}", self.message), w)));
        } else if self.by_quota && !auto {
            out.push(paint(Muted, "   Usable first"));
        }
        finish(&mut out, w, h, hint);
        out
    }
}
