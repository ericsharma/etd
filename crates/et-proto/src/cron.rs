//! When a routine is due (Board #320): the five fields of cron, in UTC as the
//! Board's other dates.
use crate::time::civil;

const DAY: u64 = 24 * 3600;
/// February 29 comes at least once in this many days (none in 2100).
const LOOK: u64 = 8 * 366;

/// `minute hour day-of-month month day-of-week`: each `*`, a number, a range
/// `a-b`, any of them with a step `/n`, or a list of these. Sunday is 0 or 7.
/// As cron has it: when both days are given, either one is enough.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cron {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    /// One of the two days is `*`: both must fit.
    both: bool,
}

/// One field as a set of bits.
fn field(name: &str, text: &str, min: u32, max: u32) -> Result<u64, String> {
    let bad = |why: &str| format!("{text}: not a valid {name} ({why})");
    let number = |s: &str| {
        let digits = !s.is_empty() && s.len() <= 2 && s.chars().all(|c| c.is_ascii_digit());
        let n = digits.then(|| s.parse::<u32>().ok()).flatten().ok_or_else(|| bad("a number, *, a-b or */n"))?;
        if n < min || n > max {
            return Err(bad(&format!("{min} to {max}")));
        }
        Ok(n)
    };
    let mut bits = 0;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (range, step.parse::<u32>().ok().filter(|n| *n > 0).ok_or_else(|| bad("a step of 1 or more"))?),
            None => (part, 1),
        };
        let (from, to) = match range.split_once('-') {
            _ if range == "*" => (min, max),
            Some((from, to)) => (number(from)?, number(to)?),
            // `5/10`: from 5 on.
            None if part.contains('/') => (number(range)?, max),
            None => (number(range)?, number(range)?),
        };
        if from > to {
            return Err(bad("the first is after the last"));
        }
        (from..=to).step_by(step as usize).for_each(|n| bits |= 1 << n);
    }
    Ok(bits)
}

impl std::str::FromStr for Cron {
    type Err = String;

    fn from_str(s: &str) -> Result<Cron, String> {
        let fields: Vec<&str> = s.split_whitespace().collect();
        let [minutes, hours, days, months, weekdays] = fields.as_slice() else {
            return Err(format!("{s}: not five fields (minute hour day-of-month month day-of-week, as \"0 3 * * *\")"));
        };
        let mut week = field("day of the week", weekdays, 0, 7)?;
        if week & (1 << 7) != 0 {
            week |= 1;
        }
        let cron = Cron {
            minutes: field("minute", minutes, 0, 59)?,
            hours: field("hour", hours, 0, 23)?,
            days: field("day of the month", days, 1, 31)?,
            months: field("month", months, 1, 12)?,
            weekdays: week,
            both: days.starts_with('*') || weekdays.starts_with('*'),
        };
        match cron.next(0) {
            Some(_) => Ok(cron),
            None => Err(format!("{s}: that day never comes")),
        }
    }
}

impl Cron {
    /// The first time after `after`, in seconds since 1970.
    pub fn next(&self, after: u64) -> Option<u64> {
        let has = |bits: u64, n: u64| bits & (1 << n) != 0;
        let from = after / 60 * 60 + 60;
        let on = |day: u64| {
            let (_, month, date) = civil(day * DAY);
            // 1970-01-01 was a Thursday.
            let (date, week) = (has(self.days, date.into()), has(self.weekdays, (day + 4) % 7));
            has(self.months, month.into()) && if self.both { date && week } else { date || week }
        };
        for day in (from / DAY..=from / DAY + LOOK).filter(|day| on(*day)) {
            let first = if day == from / DAY { from % DAY / 60 } else { 0 };
            if let Some(minute) = (first..DAY / 60).find(|m| has(self.hours, m / 60) && has(self.minutes, m % 60)) {
                return Some(day * DAY + minute * 60);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::{parse_time, utc};

    fn after(cron: &str, from: &str) -> String {
        utc(cron.parse::<Cron>().unwrap().next(parse_time(from).unwrap()).unwrap())
    }

    #[test]
    fn the_next_time() {
        // 2026-12-29 is a Tuesday.
        for (cron, from, next) in [
            ("0 3 * * *", "2026-12-29T02:59:59Z", "2026-12-29 03:00 UTC"),
            ("0 3 * * *", "2026-12-29T03:00:00Z", "2026-12-30 03:00 UTC"),
            ("*/15 * * * *", "2026-12-29T23:46:00Z", "2026-12-30 00:00 UTC"),
            ("5/20 9-17/4 * * *", "2026-12-29T13:26:00Z", "2026-12-29 13:45 UTC"),
            ("30 4 * * 1", "2026-12-29T00:00:00Z", "2027-01-04 04:30 UTC"),
            ("30 4 * * 0", "2026-12-29T00:00:00Z", "2027-01-03 04:30 UTC"),
            ("30 4 * * 7", "2026-12-29T00:00:00Z", "2027-01-03 04:30 UTC"),
            ("0 0 1 1,7 *", "2026-12-29T00:00:00Z", "2027-01-01 00:00 UTC"),
            ("0 0 1 1,7 *", "2027-01-01T00:00:00Z", "2027-07-01 00:00 UTC"),
            ("0 0 29 2 *", "2096-03-01T00:00:00Z", "2104-02-29 00:00 UTC"),
            // Both days: either one. With a `*` in one: both.
            ("0 0 13 * 5", "2026-12-29T00:00:00Z", "2027-01-01 00:00 UTC"),
            ("0 0 */10 * 5", "2026-12-29T00:00:00Z", "2027-01-01 00:00 UTC"),
        ] {
            assert_eq!(after(cron, from), next, "{cron} after {from}");
        }
    }

    #[test]
    fn what_is_no_time_says_why() {
        for (cron, why) in [
            ("nightly", "not five fields"),
            ("0 3 * *", "not five fields"),
            ("60 3 * * *", "60: not a valid minute (0 to 59)"),
            ("0 24 * * *", "not a valid hour"),
            ("0 3 0 * *", "1 to 31"),
            ("0 3 * jan *", "not a valid month"),
            ("0 3 * * 8", "0 to 7"),
            ("0 5-3 * * *", "the first is after the last"),
            ("*/0 3 * * *", "a step of 1 or more"),
            ("0 3, * * *", "not a valid hour"),
            ("0 -3 * * *", "not a valid hour"),
            ("0 0 31 2 *", "that day never comes"),
        ] {
            let error = cron.parse::<Cron>().unwrap_err();
            assert!(error.contains(why), "{cron}: {error}");
        }
    }
}
