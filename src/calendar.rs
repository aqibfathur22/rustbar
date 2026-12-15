// calendar.rs — date math + calendar formatting and holidays (English)
// No date crate: days-from-civil (Hinnant) is all we need.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::RwLock;

pub const MONTHS: [&str; 12] = [
    "January", "February", "March", "April", "May", "June",
    "July", "August", "September", "October", "November", "December",
];
pub const MONTHS_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
/// Monday-first day abbreviations
pub const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
pub const DAYS_FULL: [&str; 7] = [
    "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday",
];

/// days since 1970-01-01
pub fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y } as i64;
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = ((m as i64 + 9) % 12) as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    ((if m <= 2 { y + 1 } else { y }) as i32, m, d)
}

/// 0 = Monday .. 6 = Sunday
pub fn weekday_mon0(z: i64) -> u32 {
    (((z % 7 + 7) % 7 + 3) % 7) as u32
}

pub fn days_in_month(y: i32, m: u32) -> u32 {
    let first = days_from_civil(y, m, 1);
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    (days_from_civil(ny, nm, 1) - first) as u32
}

pub fn today() -> (i32, u32, u32, i64) {
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let y = st.wYear as i32;
    let m = st.wMonth as u32;
    let d = st.wDay as u32;
    (y, m, d, days_from_civil(y, m, d))
}

pub fn fmt_short(m: u32, d: u32, y: i32) -> String {
    format!("{} {}, {}", MONTHS_SHORT[(m - 1) as usize], d, y)
}

pub fn fmt_full(y: i32, m: u32, d: u32) -> String {
    let wd = weekday_mon0(days_from_civil(y, m, d)) as usize;
    format!("{}, {} {}, {}", DAYS_FULL[wd], MONTHS[(m - 1) as usize], d, y)
}

/// Built-in fallback: Indonesian national holidays 2026 (used when the online feed is unavailable)
pub const HOLIDAYS_2026: [(u32, u32, &str); 14] = [
    (1, 1, "New Year's Day 2026"),
    (1, 16, "Isra and Mi'raj"),
    (2, 17, "Chinese New Year 2577"),
    (3, 19, "Nyepi (Day of Silence)"),
    (3, 21, "Eid al-Fitr 1447 H"),
    (3, 22, "Eid al-Fitr 1447 H"),
    (4, 3, "Good Friday"),
    (4, 5, "Easter Sunday"),
    (5, 14, "Ascension Day"),
    (5, 27, "Eid al-Adha 1447 H"),
    (5, 31, "Vesak Day 2570 BE"),
    (6, 16, "Islamic New Year 1448 H"),
    (8, 25, "Mawlid al-Nabi"),
    (12, 25, "Christmas Day"),
];

/// Online holiday feed (see holidays.rs). Years present in the feed are served from it;
/// other years fall back to the built-in table.
struct RemoteHolidays {
    days: BTreeMap<i64, String>,
    years: BTreeSet<i32>,
}

static REMOTE: RwLock<RemoteHolidays> = RwLock::new(RemoteHolidays {
    days: BTreeMap::new(),
    years: BTreeSet::new(),
});

pub fn set_remote_holidays(days: BTreeMap<i64, String>) {
    let years = days.keys().map(|&z| civil_from_days(z).0).collect();
    if let Ok(mut r) = REMOTE.write() {
        *r = RemoteHolidays { days, years };
    }
}

pub fn holiday(y: i32, m: u32, d: u32) -> Option<String> {
    if let Ok(r) = REMOTE.read() {
        if r.years.contains(&y) {
            return r.days.get(&days_from_civil(y, m, d)).cloned();
        }
    }
    builtin_holiday(y, m, d).map(str::to_string)
}

fn builtin_holiday(y: i32, m: u32, d: u32) -> Option<&'static str> {
    if y == 2026 {
        if let Some((_, _, name)) = HOLIDAYS_2026
            .iter()
            .find(|(hm, hd, _)| *hm == m && *hd == d)
        {
            return Some(name);
        }
    }
    // Fixed-date holidays
    match (m, d) {
        (1, 1) => Some("New Year's Day"),
        (5, 1) => Some("International Workers' Day"),
        (6, 1) => Some("Pancasila Day"),
        (8, 17) => Some("Independence Day"),
        (12, 25) => Some("Christmas Day"),
        _ => None,
    }
}

/// next holiday strictly after `from_days`
pub fn next_holiday(from_days: i64) -> Option<(i32, u32, u32, i64, String)> {
    for k in 1..=400i64 {
        let z = from_days + k;
        let (y, m, d) = civil_from_days(z);
        if let Some(name) = holiday(y, m, d) {
            return Some((y, m, d, k, name));
        }
    }
    None
}
