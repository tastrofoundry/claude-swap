//! Time helpers: timestamps, ISO-8601 parsing, countdowns and clock strings.

use chrono::{DateTime, Datelike, Local, NaiveDateTime, TimeZone, Utc};

pub fn now_epoch() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn utc(epoch: f64) -> DateTime<Utc> {
    let secs = epoch.floor() as i64;
    let nanos = ((epoch - epoch.floor()) * 1e9) as u32;
    Utc.timestamp_opt(secs, nanos.min(999_999_999)).single().unwrap_or_default()
}

/// Current UTC time as `2026-06-22T23:29:59Z`.
pub fn timestamp() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Current UTC time as `20260622T232959` (for ids and directory names).
pub fn compact_utc_now() -> String {
    Utc::now().format("%Y%m%dT%H%M%S").to_string()
}

/// Epoch seconds as `2026-06-22T23:29:59Z`.
pub fn iso_z(epoch: f64) -> String {
    utc(epoch).format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Parse an ISO-8601 timestamp to epoch seconds. A value without an offset
/// is read as UTC.
pub fn parse_iso(value: &str) -> Option<f64> {
    let s = value.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp() as f64 + dt.timestamp_subsec_nanos() as f64 / 1e9);
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(s, fmt) {
            let dt = naive.and_utc();
            return Some(dt.timestamp() as f64 + dt.timestamp_subsec_nanos() as f64 / 1e9);
        }
    }
    None
}

/// `1d 4h`, `3h 12m` or `45m`: the two largest units.
pub fn format_countdown(seconds: f64) -> String {
    let total = if seconds.is_finite() { seconds.max(0.0) as i64 } else { 0 };
    let days = total / 86400;
    let hours = (total % 86400) / 3600;
    let minutes = (total % 3600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// A reset time on the local clock: `08:59` when it falls today, otherwise
/// `Jul 5 08:59`.
pub fn clock_string(at_epoch: f64, now_epoch: f64) -> String {
    let at = utc(at_epoch).with_timezone(&Local);
    let now = utc(now_epoch).with_timezone(&Local);
    if at.date_naive() == now.date_naive() {
        at.format("%H:%M").to_string()
    } else {
        format!("{} {} {}", MONTHS[at.month0() as usize], at.day(), at.format("%H:%M"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn countdown_uses_two_largest_units() {
        assert_eq!(format_countdown(0.0), "0m");
        assert_eq!(format_countdown(59.0), "0m");
        assert_eq!(format_countdown(45.0 * 60.0), "45m");
        assert_eq!(format_countdown(3.0 * 3600.0 + 12.0 * 60.0), "3h 12m");
        assert_eq!(format_countdown(86400.0 + 4.0 * 3600.0 + 59.0), "1d 4h");
        assert_eq!(format_countdown(-5.0), "0m");
    }

    #[test]
    fn iso_round_trip() {
        assert_eq!(parse_iso("2026-06-22T23:29:59Z"), Some(1_782_170_999.0));
        assert_eq!(parse_iso("2026-06-22T23:29:59+00:00"), Some(1_782_170_999.0));
        assert_eq!(parse_iso("2026-06-23T01:29:59+02:00"), Some(1_782_170_999.0));
        assert_eq!(parse_iso("2026-06-22T23:29:59"), Some(1_782_170_999.0));
        assert_eq!(parse_iso("not a date"), None);
        assert_eq!(iso_z(1_782_170_999.0), "2026-06-22T23:29:59Z");
    }
}
