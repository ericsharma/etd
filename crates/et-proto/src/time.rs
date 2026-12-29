//! Times and dates as text, without a date library.
const DAY: u64 = 24 * 3600;

/// `2026-12-18T22:00:00.512+00:00` (or `Z`) to seconds since 1970.
pub fn parse_time(s: &str) -> Option<u64> {
    let s = s.trim();
    let (date, rest) = s.split_once(['T', ' '])?;
    let mut d = date.splitn(3, '-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let time_end = rest.find(['Z', 'z', '+', '-']).unwrap_or(rest.len());
    let (time, zone) = rest.split_at(time_end);
    let mut t = time.splitn(3, ':');
    let (h, min) = (t.next()?.parse::<i64>().ok()?, t.next()?.parse::<i64>().ok()?);
    let sec = t.next().map(|s| s.split('.').next().unwrap_or("0").parse::<i64>().ok()).unwrap_or(Some(0))?;
    let offset = match zone.chars().next() {
        None | Some('Z' | 'z') => 0,
        Some(sign) => {
            let digits: String = zone[1..].chars().filter(|c| c.is_ascii_digit()).collect();
            let (oh, om) = (digits.get(..2)?.parse::<i64>().ok()?, digits.get(2..4).unwrap_or("00").parse::<i64>().ok()?);
            let o = oh * 3600 + om * 60;
            if sign == '-' {
                -o
            } else {
                o
            }
        }
    };
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) {
        return None;
    }
    // Days from 1970-01-01 (Howard Hinnant's days_from_civil).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    u64::try_from(days * 86400 + h * 3600 + min * 60 + sec - offset).ok()
}

/// `2027-01-05`: the end of that day (UTC), for an approval's `until`.
pub fn end_of_day(date: &str) -> Option<u64> {
    parse_time(&format!("{}T00:00:00Z", date.trim())).map(|t| t + DAY)
}

/// The UTC day of `secs`: year, month, day.
pub(crate) fn civil(secs: u64) -> (i64, u32, u32) {
    // Howard Hinnant's civil_from_days.
    let z = (secs / 86400) as i64 + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    (yoe + era * 400 + i64::from(month <= 2), month as u32, day as u32)
}

/// The UTC day of `secs`: `2027-01-05`.
pub fn date(secs: u64) -> String {
    let (year, month, day) = civil(secs);
    format!("{year:04}-{month:02}-{day:02}")
}

/// `2027-01-05 13:07 UTC`.
pub fn utc(secs: u64) -> String {
    format!("{} {:02}:{:02} UTC", date(secs), secs % DAY / 3600, secs % 3600 / 60)
}

/// `2027-01-05T13:07:09Z`.
pub fn iso(secs: u64) -> String {
    format!("{}T{:02}:{:02}:{:02}Z", date(secs), secs % DAY / 3600, secs % 3600 / 60, secs % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_parse() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_time("2026-12-18T22:00:00.512345+00:00"), Some(1_797_631_200));
        assert_eq!(parse_time("2026-12-18T17:00:00-05:00"), Some(1_797_631_200));
        assert_eq!(parse_time("2026-12-19T03:30:00+05:30"), Some(1_797_631_200));
        assert_eq!(parse_time("soon"), None);
        assert_eq!(iso(1_797_631_209), "2026-12-18T22:00:09Z");
        assert_eq!(end_of_day("2027-01-05"), Some(1_799_107_200 + 86400));
    }

    #[test]
    fn utc_dates() {
        assert_eq!(utc(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc(1_761_670_500), "2025-10-28 16:55 UTC");
        assert_eq!(utc(951_782_400), "2000-02-29 00:00 UTC");
    }
}
