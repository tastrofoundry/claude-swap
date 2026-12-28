//! Shared account cards and compact summaries. Only the final pass adds colour.
use super::*;
use crate::display::bars::tui::meter;
use Tone::*;

#[derive(Default)]
struct Line(Vec<(Tone, String)>);
impl Line {
    fn add(&mut self, t: Tone, s: impl AsRef<str>) {
        self.0.push((t, fit(s.as_ref(), 240)));
    }
    fn width(&self) -> usize {
        self.0.iter().map(|(_, s)| cell_width(s)).sum()
    }
    fn render(&self, mut budget: usize) -> String {
        let mut out = String::new();
        for (tone, s) in &self.0 {
            if budget == 0 {
                break;
            }
            let clipped = cell_width(s) > budget;
            let mut part = fit(s, budget - usize::from(clipped));
            if clipped {
                part.push('…');
            }
            budget -= cell_width(&part);
            out.push_str(&paint(*tone, &part));
            if clipped {
                break;
            }
        }
        out
    }
}

fn at(value: &Value) -> Option<f64> {
    value.as_str().and_then(timefmt::parse_iso)
}
fn duration(s: f64) -> String {
    if s < 60. {
        return format!("{}s", s.max(0.) as u64);
    }
    let value = timefmt::format_countdown(s);
    value.trim_end_matches(" 0m").trim_end_matches(" 0h").to_string()
}
fn age(row: &Value, now: f64) -> Option<f64> {
    at(&row["usageFetchedAt"])
        .or_else(|| at(&row["lastGoodFetchedAt"]))
        .map(|ts| now - ts)
        .or_else(|| row["usageAgeSeconds"].as_f64())
        .or_else(|| row["lastGoodAgeSeconds"].as_f64())
}
fn stale(row: &Value, now: f64) -> bool {
    row["usage"].is_null() || age(row, now).is_some_and(|s| s > crate::usage_store::STALE_OK_S)
}

fn identity(row: &Value, compact: bool, room: usize) -> String {
    let mut id = Line::default();
    id.add(if compact { Subtle } else { Number }, format!("{:>2}  ", row["number"].to_string()));
    let email = text(&row["email"]);
    if let Some(alias) = row["alias"].as_str() {
        id.add(Alias, alias);
        if id.width() + cell_width(email) + 3 <= room {
            id.add(Plain, format!(" ({email})"));
        }
    } else {
        id.add(Plain, email);
    }
    let org = text(&row["organizationName"]);
    if !org.is_empty() && id.width() + cell_width(org) + 4 <= room {
        id.add(Muted, format!("  [{org}]"));
    }
    id.render(room)
}

fn badges(row: &Value, compact: bool, now: f64) -> Line {
    let mut line = Line::default();
    let gap = if compact { "  " } else { "   " };
    if row["active"] == true {
        line.add(Alias, "   ● active");
    }
    if row["disabled"] == true {
        line.add(Muted, format!("{gap}(disabled)"));
    }
    if let Some(t) = row["threshold"].as_f64() {
        line.add(Muted, format!("{gap}th {}%", usage::fmt_g(t)));
    }
    let plan = &row["plan"];
    if let Some(label) = plan["label"].as_str() {
        line.add(Muted, format!("{gap}· "));
        line.add(if plan["expired"] == true { Warn } else { Muted }, label);
        if let Some(t) = at(&plan["fetchedAt"]).filter(|t| now - t >= display::PLAN_STALE_S) {
            line.add(Muted, format!(" ({})", display::ago(now - t)));
        }
    }
    if !compact {
        if let Some(age) = age(row, now).filter(|s| *s >= crate::usage_store::SERVE_TTL_S) {
            line.add(Muted, format!("{gap}· {} ago", duration(age)));
        }
    }
    if row["usageStatus"] != "relogin_required" {
        if let Some(left) = at(&row["loginExpiresAt"]).map(|t| t - now).filter(|s| *s <= display::LOGIN_DUE_WITHIN_S) {
            let note = if left <= 0. {
                "re-login needed".into()
            } else {
                format!("re-login in {}", timefmt::format_countdown(left))
            };
            line.add(Warn, format!("{gap}{note}"));
        }
    }
    line
}

fn state(row: &Value) -> String {
    let mut notes = vec![];
    if row["limitHits"].is_array() {
        notes.push("limit reached".to_owned());
    }
    match text(&row["usageStatus"]) {
        "" | "ok" => {}
        "api_key" => notes.push("API key".to_owned()),
        "unavailable" if row["lastGoodUsage"].is_object() => {}
        "unavailable" => notes.push("usage unavailable".to_owned()),
        "relogin_required" => notes.push("re-login needed".to_owned()),
        s => notes.push(s.replace('_', " ")),
    }
    if row["usage"].is_null() && row["lastGoodUsage"].is_object() {
        notes.push("last known".into());
    }
    notes.join(" · ")
}

fn pct(window: &Value, now: f64) -> Option<f64> {
    if at(&window["resetsAt"]).is_some_and(|t| t <= now) {
        None
    } else {
        window["pct"].as_f64()
    }
}

// The snapshot computes pace at fetch time. Never infer it from the current
// time or a rounded percentage, and never carry it across a window reset.
fn ahead(window: &Value, now: f64) -> bool {
    window["aheadOfPace"] == true && pct(window, now).is_some()
}

/// The mini `$$ 95%` of an account's spend, or None when it reports none.
fn spend_mini(row: &Value, now: f64) -> Option<Line> {
    let value = pct(&reading(row)["spend"], now)?;
    let mut line = Line::default();
    line.add(Muted, "$$ ");
    line.add(Percentage(value, stale(row, now)), format!("{value:.0}%"));
    Some(line)
}

fn compact_usage(row: &Value, now: f64, full: bool) -> Line {
    let mut line = Line::default();
    let data = reading(row);
    let note = state(row);
    if !note.is_empty() {
        line.add(Warn, note);
    }
    let stale = stale(row, now);
    for (key, label) in [("fiveHour", "5h"), ("sevenDay", "7d")] {
        let window = &data[key];
        if !window.is_object() {
            continue;
        }
        if !line.0.is_empty() {
            line.add(Rule, " · ");
        }
        line.add(Muted, format!("{label} "));
        let Some(value) = pct(window, now) else {
            line.add(Muted, "?");
            continue;
        };
        line.add(Percentage(value, stale), format!("{value:.0}%"));
        if value >= 100. {
            if let Some(t) = at(&window["resetsAt"]).filter(|_| full) {
                line.add(Muted, format!(" (resets {})", duration(t - now)));
            }
        } else if key == "sevenDay" && ahead(window, now) {
            line.add(Warn, " (ahead)");
        }
    }
    let scoped = data["scoped"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| pct(m, now).is_some_and(|p| p >= 100.))
        .map(|m| text(&m["name"]));
    for name in scoped.chain(data["rejected"].is_object().then_some("rejected")) {
        if !line.0.is_empty() {
            line.add(Rule, " · ");
        }
        line.add(Critical, format!("{name} (!)"));
    }
    // Spend ends the usage as its percentage alone (`$$ 95%`).
    if let Some(spend) = spend_mini(row, now) {
        if !line.0.is_empty() {
            line.add(Rule, " · ");
        }
        line.0.extend(spend.0);
    }
    if line.0.is_empty() {
        line.add(Muted, "usage unknown");
    }
    line
}

pub(super) fn mini(row: &Value, w: usize) -> String {
    let now = timefmt::now_epoch();
    let mut stats = compact_usage(row, now, true);
    if stats.width() + 16 > w {
        stats = compact_usage(row, now, false);
    }
    let budget = w - 6;
    let stats_width = stats.width().min(budget - 7);
    let header = budget - stats_width;
    let tags = badges(row, true, now);
    let tags_width = tags.width().min(header.saturating_sub(12));
    format!(
        "   {}{}   {}",
        identity(row, true, header - tags_width),
        tags.render(tags_width),
        stats.render(stats_width)
    )
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Spend,
    Five,
    Week,
    Model,
    Probe,
}
struct Window<'a> {
    label: &'a str,
    value: &'a Value,
    kind: Kind,
}

impl Window<'_> {
    fn tail(&self, now: f64, room: usize) -> String {
        let window = self.value;
        let reset = at(&window["resetsAt"]);
        let expired = reset.is_some_and(|t| t <= now);
        let (marker, short, tone) = if self.kind == Kind::Probe {
            ("rejected (!)", "rejected", Critical)
        } else if self.kind == Kind::Model && pct(window, now).is_some_and(|p| p >= 100.) {
            ("(!)", "(!)", Critical)
        } else if matches!(self.kind, Kind::Week | Kind::Model) && ahead(window, now) {
            ("(ahead of pace)", "(ahead)", Warn)
        } else {
            ("", "", Muted)
        };
        let amounts = if self.kind == Kind::Spend {
            let currency = text(&window["currency"]);
            let amount = |key: &str| {
                let value = window[key].as_f64().unwrap_or_default();
                if currency.is_empty() || currency == "USD" {
                    display::money(value)
                } else {
                    format!("{value:.2} {currency}")
                }
            };
            format!("{} / {}", amount("used"), amount("limit"))
        } else {
            String::new()
        };
        let mut time = String::new();
        let mut clock = String::new();
        if let Some(t) = reset {
            time = if expired {
                format!("reset {} ago", duration(now - t))
            } else {
                format!("resets {}", duration(t - now))
            };
            clock = format!("{time} · {}", timefmt::clock_string(t, now));
        }
        let marker = if amounts.is_empty() { marker } else { &amounts };
        let short = if amounts.is_empty() { short } else { &amounts };
        for (when, tag) in [(clock.as_str(), marker), (time.as_str(), marker), (time.as_str(), short), ("", short)] {
            let mut line = Line::default();
            if !when.is_empty() {
                line.add(Muted, when);
            }
            if !tag.is_empty() {
                if !when.is_empty() {
                    line.add(Muted, "  ");
                }
                line.add(tone, tag);
            }
            if line.width() <= room {
                return line.render(room);
            }
        }
        fit(short, room)
    }
}

impl View {
    pub(super) fn card(&self, row: &Value, w: usize, selected: bool) -> Vec<String> {
        let w = w - usize::from(selected && style::color_enabled());
        let now = timefmt::now_epoch();
        let tags = badges(row, false, now);
        let tag_width = tags.width().min(w - 14);
        let header = format!("{}{}", identity(row, false, w - 3 - tag_width), tags.render(tag_width));
        let mut out = vec![format!("   {header}")];
        let note = state(row);
        if !note.is_empty() {
            out.push(format!("   {}", paint(Warn, &fit(&format!("    {note}"), w - 3))));
        }
        let data = reading(row);
        let mut windows = vec![
            Window { label: "$$", value: &data["spend"], kind: Kind::Spend },
            Window { label: "5h", value: &data["fiveHour"], kind: Kind::Five },
            Window { label: "7d", value: &data["sevenDay"], kind: Kind::Week },
        ];
        for m in data["scoped"].as_array().into_iter().flatten() {
            windows.push(Window { label: text(&m["name"]), value: m, kind: Kind::Model });
        }
        windows.push(Window { label: "probe", value: &data["rejected"], kind: Kind::Probe });
        windows.retain(|r| r.value.is_object());
        let label_width = windows.iter().map(|r| cell_width(r.label)).max().unwrap_or(2).clamp(2, 10);
        let high = windows.iter().any(|r| matches!(r.kind, Kind::Model | Kind::Week) && ahead(r.value, now));
        let bar = w
            .saturating_sub((if high { 47 } else { 42 }) + label_width)
            .clamp(5, 30)
            .min(w.saturating_sub(15 + label_width));
        let threshold = row["threshold"].as_f64().unwrap_or(self.adjusting.unwrap_or(self.threshold));
        let stale = stale(row, now);
        for r in windows {
            let line =
                if matches!(r.kind, Kind::Five | Kind::Spend) { threshold } else { self.weekly.unwrap_or(threshold) };
            let value = if r.kind == Kind::Probe { Some(100.) } else { pct(r.value, now) };
            let label = fit(r.label, label_width);
            let pad = " ".repeat(1 + label_width - cell_width(&label));
            let room = w.saturating_sub(15 + label_width + bar);
            let tail = r.tail(now, room);
            let verbose = room >= 10 + cell_width(&fit(&tail, 240));
            let gauge = meter(value, bar, stale, line, verbose);
            out.push(format!("       {}{pad}{gauge}  {tail}", paint(Muted, &label)));
        }
        if selected {
            for (i, line) in out.iter_mut().enumerate() {
                if i == 0 || style::color_enabled() {
                    *line = super::layout::highlight(
                        line.strip_prefix("   ").unwrap_or(line),
                        w + usize::from(style::color_enabled()),
                    );
                }
            }
        }
        out
    }
}

impl View {
    // Same limiting window and policy scale as the engine. The ranking is a
    // headroom comparison, not a prediction of non-headroom strategies.
    pub(super) fn candidates(&self, w: usize, limit: usize) -> Vec<String> {
        let now = timefmt::now_epoch();
        let scale = self.adjusting.unwrap_or(self.threshold);
        let mut ranked = vec![];
        for row in self.rows.iter().filter(|r| r["active"] != true && r["disabled"] != true) {
            let policy = row["threshold"].as_f64();
            let lines = usage::Lines { threshold: policy.unwrap_or(scale), weekly: self.weekly, scale };
            let mut windows = usage::relevant_windows(&row["rotationUsage"], &self.models);
            windows.retain(|v| v.resets_at.as_deref().and_then(timefmt::parse_iso).is_none_or(|t| t > now));
            let mut stats = Line::default();
            let mut score = f64::NEG_INFINITY;
            let note = state(row);
            if !note.is_empty() && note != "last known" {
                stats.add(Warn, note);
            } else if let Some(binding) = usage::binding_window(&windows, &lines) {
                score = binding.line_headroom;
                stats.add(
                    Percentage(binding.pct, stale(row, now)),
                    format!("{} {:3.0}% used", binding.label, binding.pct),
                );
                if policy.is_some() || self.weekly.is_some() {
                    stats.add(Muted, format!(" (line {}%)", usage::fmt_g(binding.line)));
                }
                if !note.is_empty() {
                    stats.add(Muted, " · last known");
                }
            } else if let Some(spend) = spend_mini(row, now) {
                stats.0.extend(spend.0);
            } else {
                stats.add(Muted, "usage unknown");
            }
            ranked.push((score, row, stats));
        }
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1["number"].as_i64().cmp(&b.1["number"].as_i64())));
        ranked
            .into_iter()
            .take(limit)
            .map(|(_, row, stats)| {
                let room = stats.width().min(w - 13);
                format!("   {}  {}", identity(row, true, w - 5 - room), stats.render(room))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn plain(s: &str) -> String {
        fit(s, usize::MAX)
    }

    #[test]
    fn matches_python_pace_labels_from_a_real_snapshot() {
        let now = timefmt::now_epoch();
        let reset = timefmt::iso_z(now + 5. * 86400.);
        let usage = display::usage_json(
            &json!({
                "five_hour":{"pct":90.,"resets_at":timefmt::iso_z(now+3600.)},
                "seven_day":{"pct":62.,"resets_at":reset},
                "scoped":[{"name":"Fable","pct":64.,"resets_at":reset},{"name":"Other","pct":100.,"resets_at":reset}]
            }),
            Some(now),
            now,
        );
        let row = json!({"number":1,"email":"one@example.com","usage":usage,"plan":{"label":"Max"},"threshold":80});
        let v = View::new(Mode::Watch, 90.);
        let compact = plain(&mini(&row, 110));
        assert!(compact.contains("7d 62% (ahead)"), "{compact}");
        assert!(compact.contains("Other (!)"));
        let card = v.card(&row, 120, false);
        assert!(plain(&card[0]).contains("th 80%   · Max"));
        assert!(!plain(&card[1]).contains("ahead"));
        assert!(plain(&card[2]).contains(" · "));
        assert!(plain(&card[2]).contains("(ahead of pace)"));
        assert!(plain(&card[3]).contains("(ahead of pace)"));
        assert!(plain(&card[4]).ends_with("(!)"));
        assert!(plain(&v.card(&row, 79, false)[2]).contains("(ahead of pace)"));
    }

    #[test]
    fn expired_and_fresh_windows_do_not_warn() {
        let now = timefmt::now_epoch();
        let expired = json!({"pct":81,"resetsAt":timefmt::iso_z(now-60.),"aheadOfPace":true});
        let fresh = display::usage_json(
            &json!({"seven_day":{"pct":85,"resets_at":timefmt::iso_z(now+6.9*86400.)}}),
            Some(now),
            now,
        );
        for win in [expired, fresh["sevenDay"].clone()] {
            let row = json!({"number":2,"email":"a@example.com","usage":{"sevenDay":win}});
            assert!(!plain(&mini(&row, 100)).contains("ahead"));
            assert!(!plain(&View::new(Mode::Watch, 90.).card(&row, 100, false).join(" ")).contains("ahead"));
        }
    }

    #[test]
    fn auto_compares_each_accounts_own_line() {
        let mut v = View::new(Mode::Preview, 90.);
        v.rows = vec![
            json!({"number":1,"email":"one","threshold":50,"rotationUsage":{"five_hour":{"pct":49}}}),
            json!({"number":2,"email":"two","rotationUsage":{"seven_day":{"pct":60}}}),
        ];
        let ranked = v.candidates(80, 2);
        assert!(plain(&ranked[0]).contains("two"));
        assert!(plain(&ranked[1]).contains("(line 50%)"));
        v.weekly = Some(55.);
        assert!(plain(&v.candidates(80, 2)[0]).contains("one"));
    }

    fn spend(pct: f64, now: f64) -> Value {
        // A monthly budget `pct` percent used, with a reset still to come.
        json!({"used": pct, "limit": 100.0, "pct": pct, "currency": "USD", "resets_at": timefmt::iso_z(now + 9. * 86400.)})
    }

    fn usage_with(api: Value, now: f64) -> Value {
        display::usage_json(&api, Some(now), now)
    }

    #[test]
    fn spend_percentage_ends_the_compact_usage() {
        let now = timefmt::now_epoch();
        let reset = timefmt::iso_z(now + 3600.);
        let cases: [(Value, &str); 4] = [
            (
                json!({"five_hour": {"pct": 30., "resets_at": reset}, "seven_day": {"pct": 50., "resets_at": reset}, "spend": spend(95., now)}),
                "5h 30% · 7d 50% · $$ 95%",
            ),
            (
                json!({"five_hour": {"pct": 30., "resets_at": reset}, "scoped": [{"name": "Fable", "pct": 100., "resets_at": reset}], "spend": spend(95., now)}),
                "5h 30% · Fable (!) · $$ 95%",
            ),
            (json!({"spend": spend(95., now)}), "$$ 95%"),
            (json!({"spend": spend(100., now)}), "$$ 100%"),
        ];
        for (api, usage) in cases {
            let row = json!({"number": 1, "email": "one@example.com", "usage": usage_with(api, now)});
            let text = plain(&compact_usage(&row, now, true).render(240));
            assert_eq!(text.trim(), usage);
            assert!(!plain(&mini(&row, 110)).contains("usage unknown"));
        }
    }

    #[test]
    fn stale_spend_percentage_is_dimmed() {
        let now = timefmt::now_epoch();
        let row = json!({
            "number": 1, "email": "one@example.com",
            "usage": usage_with(json!({"spend": spend(95., now)}), now),
            "usageFetchedAt": timefmt::iso_z(now - crate::usage_store::STALE_OK_S - 1.),
        });
        let line = spend_mini(&row, now).unwrap();
        assert!(
            line.0.iter().any(|(tone, s)| s == "95%" && matches!(tone, Tone::Percentage(_, true))),
            "{:?}",
            line.0.iter().map(|(_, s)| s.as_str()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn candidates_show_the_spend_of_a_budget_only_account() {
        let now = timefmt::now_epoch();
        let mut v = View::new(Mode::Preview, 90.);
        v.rows = vec![
            json!({"number": 1, "email": "user1@example.com", "active": true, "rotationUsage": {"five_hour": {"pct": 10}}}),
            json!({
                "number": 2, "email": "user2@example.com", "rotationUsage": {},
                "usage": usage_with(json!({"spend": spend(95., now)}), now),
            }),
            json!({
                "number": 3, "email": "user3@example.com",
                "rotationUsage": {"five_hour": {"pct": 42}, "seven_day": {"pct": 10}},
                "usage": usage_with(json!({"spend": spend(60., now)}), now),
            }),
        ];
        let ranked: Vec<String> = v.candidates(100, 3).iter().map(|l| plain(l)).collect();
        // Ranked last, as an account without a binding window is.
        assert!(ranked[0].trim_end().ends_with("user3@example.com  5h  42% used"), "{ranked:?}");
        assert!(ranked[1].trim_end().ends_with("user2@example.com  $$ 95%"), "{ranked:?}");
    }

    #[test]
    fn selected_cards_fit_narrow_terminals() {
        let v = View::new(Mode::Manual, 90.);
        let row = json!({"number":1,"email":"long@example.com","active":true,"alias":"東京","disabled":true,"usageStatus":"token_expired","lastGoodUsage":{"scoped":[{"name":"a very long name","pct":null}],"sevenDay":{"pct":88,"aheadOfPace":true},"spend":{"used":20.1,"limit":1234.56,"pct":2}}});
        for w in 31..112 {
            for line in v.card(&row, w, true).into_iter().chain([mini(&row, w)]) {
                assert!(cell_width(&plain(&line)) <= w, "{w} {line}");
            }
        }
    }
}
