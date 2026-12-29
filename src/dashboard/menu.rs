use super::*;
use crate::{accounts, settings};
use std::process::Command;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Menu {
    Home,
    Add,
    Toggle,
    Remove,
    Theme,
}

const ROOT: [&str; 8] = [
    "Switch account...",
    "Watch accounts",
    "Auto-switch view",
    "Add account...",
    "Disable / enable account...",
    "Remove account...",
    "Theme...",
    "Quit",
];
const ADD: [&str; 3] =
    ["Sign in to another account...", "From current Claude Code login", "From a setup-token / API key..."];
const THEMES: [&str; 3] = ["dark", "light", "auto"];

impl Menu {
    fn items(self, v: &View) -> Vec<String> {
        let mut items: Vec<String> = match self {
            Self::Home => return ROOT.iter().map(|label| label.to_string()).collect(),
            Self::Add => ADD.iter().map(|s| s.to_string()).collect(),
            Self::Theme => THEMES
                .iter()
                .map(|t| format!("{} {t}", if *t == v.theme { "●" } else { " " }))
                .chain(std::iter::once(format!("ASCII animation   {}", if v.motion { "on" } else { "off" })))
                .collect(),
            Self::Toggle | Self::Remove => v
                .rows
                .iter()
                .map(|r| {
                    let verb = if self == Self::Remove {
                        "Remove"
                    } else if r["disabled"] == true {
                        "Enable"
                    } else {
                        "Disable"
                    };
                    format!(
                        "{verb} #{}  {}  {}  {}",
                        r["number"],
                        text(&r["alias"]),
                        text(&r["email"]),
                        text(&r["organizationName"])
                    )
                })
                .collect(),
        };
        items.push("< Back".into());
        items
    }

    pub(super) fn render(self, v: &View, w: usize, h: usize) -> Vec<String> {
        let title = match self {
            Self::Home => "menu",
            Self::Add => "menu › add account",
            Self::Toggle => "menu › disable / enable",
            Self::Remove => "menu › remove account",
            Self::Theme => "menu › theme",
        };
        let items = self.items(v);
        let count = items.len().min(h - 4);
        let start = (v.cursor + 1).saturating_sub(count);
        let spacious = h >= count + 11;
        let mut out = vec![];
        if spacious {
            out.push(String::new());
        }
        let room = h - count - 3 - usize::from(spacious) * 4;
        out.extend(v.overview(w, room, false));
        if spacious {
            out.push(String::new());
        }
        out.push(paint(Tone::Rule, &"─".repeat(w)));
        if spacious {
            out.push(String::new());
        }
        let cat = if v.motion { ["  =^.^=", "  =^o^=", "  =-.-=", "  =o.o=", "  =^.^="][v.frame] } else { "" };
        out.push(paint(Tone::Muted, &fit(&format!("   {title}{cat}"), w)));
        if spacious {
            out.push(String::new());
        }
        for (i, item) in items.iter().enumerate().skip(start).take(count) {
            out.push(if i == v.cursor { layout::selected_line(item, w) } else { fit(&format!("   {item}"), w) });
        }
        if !v.message.is_empty() && out.len() + 1 < h {
            out.push(paint(Tone::Warn, &fit(&format!("   {}", v.message), w)));
        }
        let keys = match (self, w) {
            (Self::Home, 0..=54) => " Enter Open   g Auto   q Quit",
            (Self::Home, 55..=69) => " ↑↓ Move  Enter Open  s Switch  w Watch  g Auto  q Quit",
            (Self::Home, _) => " ↑↓ Move   Enter Open   s Switch accounts   w Watch   g Auto   q Quit",
            _ => " Enter Select    Esc Back",
        };
        layout::finish(&mut out, w, h, keys);
        out
    }

    pub(super) fn key(self, v: &mut View, key: u8) -> Action {
        let len = match self {
            Self::Home => ROOT.len(),
            Self::Add => ADD.len() + 1,
            Self::Theme => THEMES.len() + 2,
            Self::Toggle | Self::Remove => v.rows.len() + 1,
        };
        match key {
            b'j' => v.cursor = (v.cursor + 1) % len,
            b'k' => v.cursor = (v.cursor + len - 1) % len,
            27 | b'<' | b'q' if self != Self::Home => v.home(),
            b'q' => return Action::Quit,
            b'f' | b'r' if self == Self::Home => return Action::Refresh,
            b's' | b'w' | b'g' if self == Self::Home => {
                v.cursor = match key {
                    b's' => 0,
                    b'w' => 1,
                    _ => 2,
                };
                return self.key(v, b'\r');
            }
            b'\r' | b'\n' if self != Self::Home && v.cursor == len - 1 => v.home(),
            b'\r' | b'\n' if self == Self::Home => {
                v.root_cursor = v.cursor;
                match v.cursor {
                    0 => return Action::Open(Mode::Manual),
                    1 => return Action::Open(Mode::Watch),
                    2 => return Action::Open(Mode::Preview),
                    3 => v.menu = Some(Self::Add),
                    4 => v.menu = Some(Self::Toggle),
                    5 => v.menu = Some(Self::Remove),
                    6 => v.menu = Some(Self::Theme),
                    _ => return Action::Quit,
                }
                v.cursor = 0;
            }
            b'\r' | b'\n' if self == Self::Theme && v.cursor == THEMES.len() => {
                v.motion = !v.motion;
                v.frame = if v.motion { 4 } else { 0 };
            }
            b'\r' | b'\n' => return Action::Manage(self),
            _ => {}
        }
        Action::Draw
    }

    // Run existing interactive prompts with ordinary terminal settings.
    pub(super) fn manage(self, v: &mut View, app: &App) -> Result<()> {
        match self {
            Self::Home => unreachable!(),
            Self::Add => {
                let sub = ["login", "add", "add-token"][v.cursor];
                let status = Command::new(std::env::current_exe()?).arg(sub).status()?;
                if !status.success() {
                    return Err(crate::error::Error::Validation("Add account did not finish".into()));
                }
            }
            Self::Theme => {
                settings::run_config(
                    &app.paths.root,
                    &["set".into(), "ui.theme".into(), THEMES[v.cursor].into()],
                    false,
                )?;
                v.theme = settings::Settings::load(&app.paths.root).get_string("ui.theme");
                style::set_theme(crate::appearance::resolve_theme(&v.theme).name());
            }
            Self::Toggle | Self::Remove => {
                let row = &v.rows[v.cursor];
                let num = row["number"].to_string();
                let expected = Some((text(&row["email"]), text(&row["organizationUuid"]), text(&row["uuid"])));
                if self == Self::Toggle {
                    accounts::set_disabled_checked(app, &num, row["disabled"] != true, expected)?;
                } else {
                    accounts::remove_checked(app, &num, false, expected)?;
                }
            }
        }
        Ok(())
    }
}
