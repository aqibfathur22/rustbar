// holidays.rs — online public-holiday feed (iCalendar / ICS) with offline disk cache.
//
// Default source: Google Calendar's public "Holidays in Indonesia" feed, which carries
// national holidays, lunar/Islamic dates and joint leave days (cuti bersama) for several years.
// Flow: cached ICS (instant, offline) -> background refresh over WinHTTP -> calendar::set_remote_holidays.
// When a year is not covered by the feed, calendar.rs falls back to its built-in table.
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, SystemTime};

use crate::calendar;
use crate::config::CalendarConfig;

const RETRY_SECS: u64 = 10 * 60;
const MAX_EVENT_DAYS: i64 = 14;

/// Start the background holiday refresher. No-op when `holidays_url` is empty.
pub fn start(cfg: CalendarConfig) {
    let url = cfg.holidays_url.trim().to_string();
    if url.is_empty() {
        return;
    }
    let Some((https, host, port, path)) = split_url(&url) else {
        return;
    };
    let refresh = Duration::from_secs(cfg.holidays_refresh_hours.max(1) * 3600);
    let cache = cache_path(&url);

    thread::spawn(move || {
        // 1. Instant offline data from the last successful download.
        let mut have_cache = false;
        if let Ok(raw) = std::fs::read_to_string(&cache) {
            let map = parse_ics(&raw);
            if !map.is_empty() {
                calendar::set_remote_holidays(map);
                have_cache = true;
            }
        }

        // 2. Refresh loop: only hit the network when the cache is missing or stale.
        loop {
            let age = if have_cache { cache_age(&cache) } else { None };
            let wait = match age {
                Some(a) if a < refresh => refresh - a,
                _ => match crate::weather::http_get(&host, port, &path, https) {
                    Some(body) if is_complete_ics(&body) => {
                        let map = parse_ics(&body);
                        if map.is_empty() {
                            Duration::from_secs(RETRY_SECS)
                        } else {
                            calendar::set_remote_holidays(map);
                            if let Some(dir) = cache.parent() {
                                let _ = std::fs::create_dir_all(dir);
                            }
                            have_cache = std::fs::write(&cache, &body).is_ok();
                            refresh
                        }
                    }
                    _ => Duration::from_secs(RETRY_SECS),
                },
            };
            thread::sleep(wait);
        }
    });
}

fn cache_age(cache: &PathBuf) -> Option<Duration> {
    let modified = std::fs::metadata(cache).and_then(|m| m.modified()).ok()?;
    // A future mtime (clock change) counts as fresh.
    Some(SystemTime::now().duration_since(modified).unwrap_or_default())
}

fn cache_path(url: &str) -> PathBuf {
    // FNV-1a of the URL so switching feeds (e.g. another country) never reuses a stale cache.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in url.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(base)
        .join("rustbar")
        .join(format!("holidays-{h:016x}.ics"))
}

fn is_complete_ics(body: &str) -> bool {
    body.contains("BEGIN:VCALENDAR") && body.contains("END:VCALENDAR")
}

/// "https://host[:port]/path?query" -> (https, host, port, "/path?query")
pub fn split_url(url: &str) -> Option<(bool, String, u16, String)> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return None;
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().ok()?),
        None => (authority, if https { 443 } else { 80 }),
    };
    if host.is_empty() {
        return None;
    }
    Some((https, host.to_string(), port, path.to_string()))
}

/// Parse an iCalendar feed into `days_from_civil -> holiday name(s)`.
/// Events whose DESCRIPTION starts with "Observance" (Google's non-holiday entries) are skipped.
pub fn parse_ics(raw: &str) -> BTreeMap<i64, String> {
    // RFC 5545 line unfolding: CRLF followed by a space/tab continues the previous line.
    let mut lines: Vec<String> = Vec::new();
    for l in raw.lines() {
        let l = l.trim_end_matches('\r');
        if let Some(cont) = l.strip_prefix(' ').or_else(|| l.strip_prefix('\t')) {
            if let Some(last) = lines.last_mut() {
                last.push_str(cont);
                continue;
            }
        }
        lines.push(l.to_string());
    }

    let mut out: BTreeMap<i64, String> = BTreeMap::new();
    let mut in_event = false;
    let (mut start, mut end): (Option<i64>, Option<i64>) = (None, None);
    let (mut summary, mut desc) = (String::new(), String::new());

    for line in &lines {
        if line == "BEGIN:VEVENT" {
            in_event = true;
            start = None;
            end = None;
            summary.clear();
            desc.clear();
            continue;
        }
        if line == "END:VEVENT" {
            in_event = false;
            let Some(s) = start else { continue };
            if summary.is_empty() || desc.trim_start().starts_with("Observance") {
                continue;
            }
            let span = end.map(|e| (e - s).clamp(1, MAX_EVENT_DAYS)).unwrap_or(1);
            for z in s..s + span {
                out.entry(z)
                    .and_modify(|v| {
                        if !v.split(" · ").any(|n| n == summary) {
                            v.push_str(" · ");
                            v.push_str(&summary);
                        }
                    })
                    .or_insert_with(|| summary.clone());
            }
            continue;
        }
        if !in_event {
            continue;
        }
        let Some((key, val)) = line.split_once(':') else { continue };
        let name = key.split(';').next().unwrap_or("");
        match name {
            "DTSTART" => start = parse_ics_date(val),
            "DTEND" => end = parse_ics_date(val),
            "SUMMARY" => summary = unescape(val),
            "DESCRIPTION" => desc = unescape(val),
            _ => {}
        }
    }
    out
}

fn parse_ics_date(v: &str) -> Option<i64> {
    let v = v.trim();
    if v.len() < 8 || !v.as_bytes()[..8].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let y: i32 = v[0..4].parse().ok()?;
    let m: u32 = v[4..6].parse().ok()?;
    let d: u32 = v[6..8].parse().ok()?;
    if !(1..=12).contains(&m) || d == 0 || d > calendar::days_in_month(y, m) {
        return None;
    }
    Some(calendar::days_from_civil(y, m, d))
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('n') | Some('N') => out.push(' '),
                Some(o) => out.push(o),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\n\
DTSTART;VALUE=DATE:20270310\r\n\
DTEND;VALUE=DATE:20270311\r\n\
DESCRIPTION:Public holiday\\nDate is tentative and may change.\r\n\
SUMMARY:Idul Fitri (tentative)\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
DTSTART;VALUE=DATE:20270209\r\n\
DTEND;VALUE=DATE:20270210\r\n\
DESCRIPTION:Observance\\nTo hide observances\\, go to Google Calendar Setting\r\n\
SUMMARY:Ramadan Start (tentative)\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
DTSTART;VALUE=DATE:20270519\r\n\
DTEND;VALUE=DATE:20270521\r\n\
DESCRIPTION:Public holiday\r\n\
SUMMARY:Joint Holiday for Waisak \r\n \
Day\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
DTSTART;VALUE=DATE:20270520\r\n\
DESCRIPTION:Public holiday\r\n\
SUMMARY:Waisak Day\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";

    #[test]
    fn parses_google_holiday_ics() {
        let map = parse_ics(SAMPLE);
        let day = |y, m, d| calendar::days_from_civil(y, m, d);
        assert_eq!(map.get(&day(2027, 3, 10)).map(String::as_str), Some("Idul Fitri (tentative)"));
        assert!(!map.contains_key(&day(2027, 2, 9)), "observances must be skipped");
        // Folded summary + 2-day span (DTEND exclusive) + merged same-day names
        assert_eq!(map.get(&day(2027, 5, 19)).map(String::as_str), Some("Joint Holiday for Waisak Day"));
        assert_eq!(
            map.get(&day(2027, 5, 20)).map(String::as_str),
            Some("Joint Holiday for Waisak Day · Waisak Day")
        );
        assert!(!map.contains_key(&day(2027, 5, 21)));
        assert!(is_complete_ics(SAMPLE));
        assert!(!is_complete_ics("<html>404</html>"));
    }

    #[test]
    fn splits_feed_urls() {
        assert_eq!(
            split_url("https://calendar.google.com/calendar/ical/x%40y/public/basic.ics"),
            Some((
                true,
                "calendar.google.com".into(),
                443,
                "/calendar/ical/x%40y/public/basic.ics".into()
            ))
        );
        assert_eq!(
            split_url("http://127.0.0.1:8080"),
            Some((false, "127.0.0.1".into(), 8080, "/".into()))
        );
        assert_eq!(split_url("ftp://x"), None);
    }
}
