//! #60: "this week", "next week", "last week", "this weekend" and "today" as calendar date ranges.
//!
//! "This week" is the calendar week that contains today, Monday to Sunday, past days included. It is
//! NOT the next seven days -- that is `upcoming`, and it keeps its forward window. The Mind reads the
//! range from the OS calendar (`events_between(from, to)`) and names the dates it covered.
//!
//! Pure: the day comes from a `Clock` and the person's UTC offset, so every edge is a fixed-clock test.

use chrono::{Datelike, Duration, FixedOffset, NaiveDate};
use mind_types::Clock;

/// An inclusive range of local calendar dates, with the words the answer names it by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DateRange {
    pub(crate) from: NaiveDate,
    pub(crate) to: NaiveDate,
    /// "Mon 30 Nov – Sun 6 Dec", or "Sat 5 Dec" for one day. The year is added when it is not this year.
    pub(crate) label: String,
}

/// The person's calendar day on `clock`, in their offset.
pub(crate) fn today_on(clock: &dyn Clock, offset: FixedOffset) -> NaiveDate {
    chrono::DateTime::from_timestamp_millis(clock.now_ms() as i64).map_or_else(|| chrono::Utc::now().with_timezone(&offset).date_naive(), |t| t.with_timezone(&offset).date_naive())
}

fn monday_of(day: NaiveDate) -> NaiveDate {
    day - Duration::days(i64::from(day.weekday().num_days_from_monday()))
}

/// The range a phrase names, or None when it names no calendar period ("upcoming", "next 3 days").
/// Understood: today, this/next/last week, this/next/last weekend (Saturday and Sunday of that week).
pub(crate) fn resolve(phrase: &str, clock: &dyn Clock, offset: FixedOffset) -> Option<DateRange> {
    let today = today_on(clock, offset);
    let p = phrase.to_lowercase().replace(['_', '-'], " ");
    let words: Vec<&str> = p.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let has = |w: &str| words.contains(&w);
    // Which week: "next" and "last" move by seven days; "this" (or nothing) stays.
    let shift = if has("next") {
        7
    } else if has("last") || has("previous") {
        -7
    } else {
        0
    };
    let monday = monday_of(today) + Duration::days(shift);
    let (from, to) = if has("weekend") {
        (monday + Duration::days(5), monday + Duration::days(6))
    } else if has("week") {
        (monday, monday + Duration::days(6))
    } else if has("today") && shift == 0 {
        (today, today)
    } else {
        return None;
    };
    Some(DateRange { label: label(from, to, today), from, to })
}

fn label(from: NaiveDate, to: NaiveDate, today: NaiveDate) -> String {
    let day = |d: NaiveDate, year: bool| if year { d.format("%a %-d %b %Y").to_string() } else { d.format("%a %-d %b").to_string() };
    let year = from.year() != today.year() || to.year() != today.year();
    if from == to {
        day(from, year)
    } else {
        format!("{} \u{2013} {}", day(from, year), day(to, year))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use mind_types::TestClock as Fixed;

    fn at(y: i32, m: u32, d: u32, h: u32, min: u32) -> Fixed {
        Fixed::new(NaiveDate::from_ymd_opt(y, m, d).unwrap().and_hms_opt(h, min, 0).unwrap().and_utc().timestamp_millis() as u64)
    }

    fn range(phrase: &str, clock: &Fixed) -> Option<(String, String, String)> {
        resolve(phrase, clock, FixedOffset::east_opt(0).unwrap()).map(|r| (r.from.to_string(), r.to.to_string(), r.label))
    }

    fn r(from: &str, to: &str, label: &str) -> Option<(String, String, String)> {
        Some((from.to_string(), to.to_string(), label.to_string()))
    }

    /// The battery's day, Saturday 5 Dec 2026: Monday 30 Nov to Sunday 6 Dec, past days included.
    #[test]
    fn this_week_on_a_saturday_includes_the_days_already_gone() {
        let sat = at(2026, 12, 5, 21, 0);
        assert_eq!(range("this week", &sat), r("2026-11-30", "2026-12-06", "Mon 30 Nov \u{2013} Sun 6 Dec"));
        assert_eq!(range("next week", &sat), r("2026-12-07", "2026-12-13", "Mon 7 Dec \u{2013} Sun 13 Dec"));
        assert_eq!(range("last week", &sat), r("2026-11-23", "2026-11-29", "Mon 23 Nov \u{2013} Sun 29 Nov"));
        assert_eq!(range("this weekend", &sat), r("2026-12-05", "2026-12-06", "Sat 5 Dec \u{2013} Sun 6 Dec"));
        assert_eq!(range("today", &sat), r("2026-12-05", "2026-12-05", "Sat 5 Dec"));
    }

    /// Sunday is the LAST day of its week, not the first of the next.
    #[test]
    fn a_sunday_belongs_to_the_week_that_ends_on_it() {
        let sun = at(2026, 12, 6, 9, 0);
        assert_eq!(range("this week", &sun), r("2026-11-30", "2026-12-06", "Mon 30 Nov \u{2013} Sun 6 Dec"));
        assert_eq!(range("next week", &sun), r("2026-12-07", "2026-12-13", "Mon 7 Dec \u{2013} Sun 13 Dec"));
        assert_eq!(range("last week", &sun), r("2026-11-23", "2026-11-29", "Mon 23 Nov \u{2013} Sun 29 Nov"));
        assert_eq!(range("this weekend", &sun), r("2026-12-05", "2026-12-06", "Sat 5 Dec \u{2013} Sun 6 Dec"));
    }

    /// Monday is the FIRST day of its week: nothing of last week is "this week".
    #[test]
    fn a_monday_starts_its_week() {
        let mon = at(2026, 11, 30, 0, 0);
        assert_eq!(range("this week", &mon), r("2026-11-30", "2026-12-06", "Mon 30 Nov \u{2013} Sun 6 Dec"));
        assert_eq!(range("last week", &mon), r("2026-11-23", "2026-11-29", "Mon 23 Nov \u{2013} Sun 29 Nov"));
        assert_eq!(range("this weekend", &mon), r("2026-12-05", "2026-12-06", "Sat 5 Dec \u{2013} Sun 6 Dec"));
        assert_eq!(range("today", &mon), r("2026-11-30", "2026-11-30", "Mon 30 Nov"));
        // The last second of Sunday is still Sunday.
        let late = at(2026, 11, 29, 23, 59);
        assert_eq!(range("this week", &late), r("2026-11-23", "2026-11-29", "Mon 23 Nov \u{2013} Sun 29 Nov"));
    }

    #[test]
    fn the_persons_offset_decides_which_day_it_is() {
        // 23:30 UTC on Sunday is already Monday for someone at UTC+2.
        let clock = at(2026, 12, 6, 23, 30);
        let plus2 = FixedOffset::east_opt(2 * 3600).unwrap();
        assert_eq!(resolve("this week", &clock, plus2).unwrap().from.to_string(), "2026-12-07");
        assert_eq!(resolve("this week", &clock, FixedOffset::east_opt(0).unwrap()).unwrap().from.to_string(), "2026-11-30");
    }

    #[test]
    fn a_week_across_new_year_names_its_years() {
        let wed = at(2026, 12, 30, 12, 0);
        assert_eq!(range("this week", &wed), r("2026-12-28", "2027-01-03", "Mon 28 Dec 2026 \u{2013} Sun 3 Jan 2027"));
    }

    #[test]
    fn spellings_and_non_periods() {
        let sat = at(2026, 12, 5, 12, 0);
        assert_eq!(range("This_Week", &sat), range("this week", &sat));
        assert_eq!(range("the week", &sat), range("this week", &sat));
        assert_eq!(range("this-weekend", &sat), range("this weekend", &sat));
        for not in ["", "upcoming", "next 3 days", "tomorrow", "last today"] {
            assert_eq!(range(not, &sat), None, "{not}");
        }
    }
}
