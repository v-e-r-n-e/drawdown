//! The calendar people read: which local day or month an instant falls in, and when a local day
//! or month begins.
//!
//! Every period drawdown names by the calendar is drawn on the machine's local calendar through
//! this module: today and this month, the days of the day-by-day figures, the history by month,
//! the Budget's day of the month, renewal days and personal records. So no two of them can
//! disagree about which day an instant belongs to. Times are stored as instants (UTC); only the
//! grouping into days and months is local. Rolling windows (the last 7 and 30 days), limit windows
//! and reset times are instants and do not use it. The connectors (`src/connectors.rs`) keep the
//! UTC month on purpose: it is the period the providers bill and report in.
//!
//! The zone's rules are applied to each instant (chrono's `Local`), not one offset to all of
//! history, so a turn at 23:30 on a summer evening falls on that summer day whatever the offset is
//! when the reading is taken. The rule for a clock change:
//! - A local day runs from its first instant to the first instant of the next, so a day on which
//!   the clocks change is 23 or 25 hours long, and every instant is in exactly one day.
//! - Where the clocks jump forward over midnight (midnight does not exist that day), the day
//!   begins at the first local time that does exist, which is the instant the clocks jump.
//! - Where the clocks go back over midnight (midnight happens twice), the day begins at the first
//!   of the two.
//! - A month begins when its 1st begins.
//!
//! Tests pass a made-up zone (`test_zones`, or a `chrono::FixedOffset`), so none of them depends on
//! the time zone of the machine it runs on.

use chrono::{DateTime, Datelike, Duration, Local, LocalResult, NaiveDate, NaiveTime, TimeZone, Utc};
use std::collections::HashMap;

/// The calendar days are counted in: the machine's time zone, or a made-up one in tests.
pub trait Calendar {
    /// The local date of an instant (microseconds since the epoch); None when out of range.
    fn date_of(&self, us: i64) -> Option<NaiveDate>;
    /// The first instant of a local date, in microseconds since the epoch.
    fn start_of(&self, d: NaiveDate) -> i64;
}

impl<Tz: TimeZone> Calendar for Tz {
    fn date_of(&self, us: i64) -> Option<NaiveDate> {
        DateTime::from_timestamp_micros(us).map(|t| t.with_timezone(self).date_naive())
    }

    fn start_of(&self, d: NaiveDate) -> i64 {
        let midnight = d.and_time(NaiveTime::MIN);
        // A clock change can skip local midnight (the day then begins when the clocks jump
        // forward) or repeat it (the day begins at the first one).
        for minute in 0..24 * 60 {
            let t = midnight + Duration::minutes(minute);
            match self.from_local_datetime(&t) {
                LocalResult::Single(x) => return x.timestamp_micros(),
                LocalResult::Ambiguous(a, b) => return a.timestamp_micros().min(b.timestamp_micros()),
                LocalResult::None => {}
            }
        }
        midnight.and_utc().timestamp_micros()
    }
}

/// The machine's calendar: its time zone's rules, as chrono reads them for each instant.
pub fn machine() -> &'static (dyn Calendar + Sync) {
    &Local
}

/// Days since 1 January of year 1: how days are numbered here.
pub fn day_number(d: NaiveDate) -> i32 {
    d.num_days_from_ce()
}

pub fn date_of_number(n: i32) -> NaiveDate {
    NaiveDate::from_num_days_from_ce_opt(n).unwrap_or_default()
}

/// "2026-12-10"
pub fn ymd(n: i32) -> String {
    date_of_number(n).format("%Y-%m-%d").to_string()
}

/// The 1st of the month `d` is in.
pub fn first_of_month(d: NaiveDate) -> NaiveDate {
    d.with_day(1).unwrap_or(d)
}

/// The 1st of the month after the one `d` is in.
pub fn first_of_next_month(d: NaiveDate) -> NaiveDate {
    let next = if d.month() == 12 {
        NaiveDate::from_ymd_opt(d.year() + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(d.year(), d.month() + 1, 1)
    };
    next.unwrap_or(d)
}

/// "2026-12", the month `d` is in.
pub fn month_key(d: NaiveDate) -> String {
    d.format("%Y-%m").to_string()
}

/// The 1st of the month a "2026-12" key names.
pub fn parse_month(key: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(&format!("{key}-01"), "%Y-%m-%d").ok()
}

/// Day numbers and the instants they start at, remembered, on one calendar.
pub struct Days<'a, C: Calendar + ?Sized> {
    cal: &'a C,
    starts: HashMap<i32, i64>,
    /// The day found last, with its first instant and the next day's
    cur: Option<(i32, i64, i64)>,
}

impl<'a, C: Calendar + ?Sized> Days<'a, C> {
    pub fn new(cal: &'a C) -> Self {
        Days { cal, starts: HashMap::new(), cur: None }
    }

    /// The first instant of day number `day` (microseconds).
    pub fn start(&mut self, day: i32) -> i64 {
        let cal = self.cal;
        *self.starts.entry(day).or_insert_with(|| cal.start_of(date_of_number(day)))
    }

    /// The day an instant falls in: the one whose first instant is at or before it and whose
    /// next day's first instant is after it.
    pub fn day_of(&mut self, us: i64) -> Option<i32> {
        if let Some((d, a, b)) = self.cur {
            if us >= a && us < b {
                return Some(d);
            }
        }
        let mut d = day_number(self.cal.date_of(us)?);
        for _ in 0..3 {
            if us < self.start(d) {
                d -= 1;
            } else if us >= self.start(d + 1) {
                d += 1;
            } else {
                break;
            }
        }
        let (a, b) = (self.start(d), self.start(d + 1));
        if us < a || us >= b {
            return None;
        }
        self.cur = Some((d, a, b));
        Some(d)
    }

    /// The local date at `t`. The UTC date only for an instant the calendar cannot place (out of
    /// chrono's range).
    pub fn date_at(&mut self, t: DateTime<Utc>) -> NaiveDate {
        self.day_of(t.timestamp_micros()).map(date_of_number).unwrap_or_else(|| t.date_naive())
    }

    /// The 1st of the local month an instant falls in.
    pub fn month_of(&mut self, us: i64) -> Option<NaiveDate> {
        self.day_of(us).map(|d| first_of_month(date_of_number(d)))
    }

    /// The first instant of the month whose 1st is `first` (microseconds).
    pub fn month_start(&mut self, first: NaiveDate) -> i64 {
        self.start(day_number(first))
    }
}

/// The machine's local date at `t`.
pub fn local_date(t: DateTime<Utc>) -> NaiveDate {
    Days::new(machine()).date_at(t)
}

/* ------------------------------------------------------------------ tests */

/// Made-up time zones for tests: real-world rules, fixed in the code, so a test gives the same
/// answer on every machine.
#[cfg(test)]
pub mod test_zones {
    use chrono::{DateTime, FixedOffset, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};

    pub fn utc_us(s: &str) -> i64 {
        DateTime::parse_from_rfc3339(s).unwrap().timestamp_micros()
    }

    /// Offsets (seconds east of UTC) that apply from each instant (microseconds) on.
    pub fn offset_at(rules: &[(i64, i32)], us: i64) -> i32 {
        let mut o = rules[0].1;
        for &(from, off) in rules {
            if us >= from {
                o = off;
            }
        }
        o
    }

    pub fn local_candidates(rules: &[(i64, i32)], local: &NaiveDateTime) -> LocalResult<FixedOffset> {
        let mut offs: Vec<i32> = rules.iter().map(|r| r.1).collect();
        offs.sort();
        offs.dedup();
        let mut hits: Vec<(i64, i32)> = offs
            .iter()
            .filter_map(|&o| {
                let us = local.and_utc().timestamp_micros() - i64::from(o) * 1_000_000;
                (offset_at(rules, us) == o).then_some((us, o))
            })
            .collect();
        hits.sort();
        match hits.as_slice() {
            [] => LocalResult::None,
            [(_, o)] => LocalResult::Single(FixedOffset::east_opt(*o).unwrap()),
            [(_, a), .., (_, b)] => LocalResult::Ambiguous(FixedOffset::east_opt(*a).unwrap(), FixedOffset::east_opt(*b).unwrap()),
        }
    }

    macro_rules! test_zone {
        ($name:ident, $rules:expr) => {
            #[derive(Clone, Copy, Debug)]
            pub struct $name;
            impl $name {
                fn rules() -> Vec<(i64, i32)> {
                    $rules
                }
            }
            impl TimeZone for $name {
                type Offset = FixedOffset;
                fn from_offset(_: &FixedOffset) -> Self {
                    $name
                }
                fn offset_from_local_date(&self, local: &NaiveDate) -> LocalResult<FixedOffset> {
                    local_candidates(&Self::rules(), &local.and_time(NaiveTime::MIN))
                }
                fn offset_from_local_datetime(&self, local: &NaiveDateTime) -> LocalResult<FixedOffset> {
                    local_candidates(&Self::rules(), local)
                }
                fn offset_from_utc_date(&self, utc: &NaiveDate) -> FixedOffset {
                    self.offset_from_utc_datetime(&utc.and_time(NaiveTime::MIN))
                }
                fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> FixedOffset {
                    FixedOffset::east_opt(offset_at(&Self::rules(), utc.and_utc().timestamp_micros())).unwrap()
                }
            }
        };
    }

    // New York in 2026: clocks go forward at 02:00 on 8 March and back at 02:00 on 1 November.
    test_zone!(NewYork, vec![
        (i64::MIN, -5 * 3600),
        (utc_us("2026-03-08T07:00:00Z"), -4 * 3600),
        (utc_us("2026-11-01T06:00:00Z"), -5 * 3600),
    ]);

    // Clocks changed at midnight (as Santiago does): back from Saturday 24:00 to 23:00 on
    // 4 April, so 23:00-24:00 happens twice; forward from 00:00 to 01:00 on 6 September, so that
    // day begins at 01:00.
    test_zone!(Midnight, vec![
        (i64::MIN, -3 * 3600),
        (utc_us("2026-04-05T03:00:00Z"), -4 * 3600),
        (utc_us("2026-09-06T04:00:00Z"), -3 * 3600),
    ]);

    // Five hours behind UTC all year (as Bogotá is), and nine ahead (as Tokyo is).
    test_zone!(Minus5, vec![(i64::MIN, -5 * 3600)]);
    test_zone!(Plus9, vec![(i64::MIN, 9 * 3600)]);
}

#[cfg(test)]
mod tests {
    use super::test_zones::{utc_us, Midnight, Minus5, NewYork, Plus9};
    use super::*;
    use chrono::FixedOffset;

    const H: i64 = 3_600_000_000;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn hours_in<C: Calendar>(cal: &C, day: &str) -> f64 {
        let a = cal.start_of(d(day));
        let b = cal.start_of(d(day).succ_opt().unwrap());
        (b - a) as f64 / H as f64
    }

    fn date_at<C: Calendar>(cal: &C, at: &str) -> String {
        let t = DateTime::parse_from_rfc3339(at).unwrap().with_timezone(&Utc);
        Days::new(cal).date_at(t).format("%Y-%m-%d").to_string()
    }

    #[test]
    fn days_start_at_local_midnight_and_clock_changes_make_23_and_25_hour_days() {
        assert_eq!(NewYork.start_of(d("2026-03-07")), utc_us("2026-03-07T05:00:00Z"));
        assert_eq!(NewYork.start_of(d("2026-03-09")), utc_us("2026-03-09T04:00:00Z"));
        assert_eq!(hours_in(&NewYork, "2026-03-08"), 23.0);
        assert_eq!(hours_in(&NewYork, "2026-11-01"), 25.0);
        assert_eq!(hours_in(&NewYork, "2026-06-01"), 24.0);
        // Midnight skipped: the day begins when the clocks jump, at 01:00.
        assert_eq!(Midnight.start_of(d("2026-09-06")), utc_us("2026-09-06T04:00:00Z"));
        assert_eq!(hours_in(&Midnight, "2026-09-06"), 23.0);
        // The hour before midnight happens twice: Saturday is 25 hours long, Sunday starts once.
        assert_eq!(hours_in(&Midnight, "2026-04-04"), 25.0);
        assert_eq!(Midnight.start_of(d("2026-04-05")), utc_us("2026-04-05T04:00:00Z"));
        // Every instant lands in the day whose bounds hold it, on both sides of each change.
        for cal in [&NewYork as &dyn Calendar, &Midnight as &dyn Calendar] {
            let mut days = Days::new(cal);
            for day in ["2026-03-08", "2026-11-01", "2026-04-04", "2026-04-05", "2026-09-06"] {
                let n = day_number(d(day));
                let (a, b) = (cal.start_of(d(day)), cal.start_of(d(day).succ_opt().unwrap()));
                assert_eq!(days.day_of(a), Some(n), "{day} start");
                assert_eq!(days.day_of(b - 1), Some(n), "{day} last microsecond");
                assert_eq!(days.day_of(a - 1), Some(n - 1), "{day} before");
                assert_eq!(days.day_of(b), Some(n + 1), "{day} after");
            }
        }
    }

    #[test]
    fn half_past_midnight_utc_is_the_evening_before_west_of_greenwich_and_morning_east_of_it() {
        let at = "2026-12-11T00:30:00Z";
        assert_eq!(date_at(&Utc, at), "2026-12-11");
        assert_eq!(date_at(&Minus5, at), "2026-12-10");
        assert_eq!(date_at(&NewYork, at), "2026-12-10");
        assert_eq!(date_at(&Plus9, at), "2026-12-11");
        // A plain fixed offset is a calendar too.
        assert_eq!(date_at(&FixedOffset::west_opt(5 * 3600).unwrap(), at), "2026-12-10");
        // A summer evening is on its summer day, whatever the offset in December.
        assert_eq!(date_at(&NewYork, "2026-07-15T03:30:00Z"), "2026-07-14");
        assert_eq!(date_at(&NewYork, "2026-07-15T04:00:00Z"), "2026-07-15");
        assert_eq!(date_at(&NewYork, "2026-12-15T04:30:00Z"), "2026-12-14");
    }

    #[test]
    fn months_begin_when_their_first_day_does() {
        let mut days = Days::new(&Minus5);
        let dec = d("2026-12-01");
        assert_eq!(days.month_start(dec), utc_us("2026-12-01T05:00:00Z"));
        assert_eq!(days.month_of(utc_us("2026-12-01T04:59:59Z")), Some(d("2026-11-01")));
        assert_eq!(days.month_of(utc_us("2026-12-01T05:00:00Z")), Some(dec));
        assert_eq!(first_of_next_month(d("2026-12-31")), d("2027-01-01"));
        assert_eq!(first_of_next_month(d("2026-02-14")), d("2026-03-01"));
        assert_eq!(month_key(dec), "2026-12");
        assert_eq!(parse_month("2026-12"), Some(dec));
        // In Tokyo the month has already turned at 15:00 UTC on the 30th.
        let mut tokyo = Days::new(&Plus9);
        assert_eq!(tokyo.month_of(utc_us("2026-11-30T15:00:00Z")), Some(dec));
    }
}
