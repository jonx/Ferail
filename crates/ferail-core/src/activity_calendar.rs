//! Day-by-day activity of a listing: how many entries were last modified on
//! each local day, and the year-long window the calendar band draws
//! (docs/features/ACTIVITY_CALENDAR.md).
//!
//! Pure and platform-neutral. A day is a count of local days since
//! 1970-01-01, computed with the same fixed zone offset the filter's
//! `mod:` token uses, so a clicked cell and the filter it writes always
//! agree on where a day starts and ends.

use std::collections::HashMap;

const DAY: i64 = 86_400;
/// Columns a year takes: 52 full weeks and the current, partial one. The
/// band never shows fewer; a wide pane shows more.
pub const WEEKS: i32 = 53;
/// How far one step of the year arrows moves. A whole number of weeks, so
/// every cell keeps its weekday row.
pub const YEAR_STEP_DAYS: i32 = 364;
/// Tint steps above "nothing that day".
pub const LEVELS: u8 = 4;

/// Local day of a unix time.
pub fn day_of(unix: i64, tz_offset_secs: i64) -> i32 {
    (unix + tz_offset_secs).div_euclid(DAY) as i32
}

/// Row of a day in the band: 0 is Monday, 6 is Sunday.
pub fn weekday(day: i32) -> u8 {
    // 1970-01-01 was a Thursday.
    (day + 3).rem_euclid(7) as u8
}

/// Year, month (1 to 12) and day of the month.
pub fn civil(day: i32) -> (i32, u32, u32) {
    crate::ymd(i64::from(day) * DAY)
}

/// `YYYY-MM-DD`, the form the `mod:` filter token reads.
pub fn iso(day: i32) -> String {
    let (y, m, d) = civil(day);
    format!("{y:04}-{m:02}-{d:02}")
}

fn parse_iso(text: &str) -> Option<i32> {
    let mut parts = text.split('-');
    let y: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let d: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    i32::try_from(era * 146_097 + doe - 719_468).ok()
}

/// Entries per local day. One number per day that has any, so its size
/// follows the span of dates in a listing, never the number of entries.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DayCounts {
    days: HashMap<i32, u32>,
}

impl DayCounts {
    /// Count one entry. A zero time is "unknown" and is left out.
    pub fn add(&mut self, mtime_unix: i64, tz_offset_secs: i64) {
        if mtime_unix != 0 {
            let count = self.days.entry(day_of(mtime_unix, tz_offset_secs)).or_default();
            *count = count.saturating_add(1);
        }
    }

    pub fn clear(&mut self) {
        self.days.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.days.is_empty()
    }

    pub fn get(&self, day: i32) -> u32 {
        self.days.get(&day).copied().unwrap_or(0)
    }
}

/// The days the band shows: whole weeks, Monday first, ending on `last`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    /// The Monday of the first column.
    pub first: i32,
    /// The last day drawn; the cells after it in its column stay empty.
    pub last: i32,
}

impl Window {
    /// The window of `weeks` columns ending `years_back` steps before
    /// `today`.
    pub fn ending(today: i32, years_back: u32, weeks: i32) -> Self {
        let back = i32::try_from(years_back).unwrap_or(i32::MAX / YEAR_STEP_DAYS);
        let last = today.saturating_sub(back.saturating_mul(YEAR_STEP_DAYS));
        let monday = last - i32::from(weekday(last));
        Self {
            first: monday - (weeks.max(1) - 1) * 7,
            last,
        }
    }

    pub fn contains(&self, day: i32) -> bool {
        (self.first..=self.last).contains(&day)
    }

    /// The day in column `week`, row `weekday`, when the window has one.
    pub fn day_at(&self, week: i32, weekday: i32) -> Option<i32> {
        let day = self.first + week * 7 + weekday;
        self.contains(day).then_some(day)
    }
}

/// What the band needs for one window: totals, and the scale that turns a
/// day's count into a tint.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Summary {
    /// Entries inside the window.
    pub inside: u64,
    /// Entries older than the window.
    pub older: u64,
    /// Entries newer than the window.
    pub newer: u64,
    /// Counts of the window's active days, ascending.
    ranked: Vec<u32>,
}

impl Summary {
    pub fn new(counts: &DayCounts, window: Window) -> Self {
        let mut summary = Self::default();
        for (&day, &count) in &counts.days {
            let count64 = u64::from(count);
            if day < window.first {
                summary.older += count64;
            } else if day > window.last {
                summary.newer += count64;
            } else {
                summary.inside += count64;
                summary.ranked.push(count);
            }
        }
        summary.ranked.sort_unstable();
        summary
    }

    /// Tint of a day, 0 (nothing) to [`LEVELS`].
    ///
    /// The scale is relative: a day is ranked among the active days of the
    /// window, and each quarter of them gets one tint. A folder with two
    /// hundred entries and one with two million both use the whole range,
    /// and a single huge day cannot flatten the others.
    pub fn level(&self, count: u32) -> u8 {
        if count == 0 || self.ranked.is_empty() {
            return 0;
        }
        let at_or_below = self.ranked.partition_point(|&c| c <= count);
        let levels = usize::from(LEVELS);
        (at_or_below * levels).div_ceil(self.ranked.len()).clamp(1, levels) as u8
    }
}

/// The inclusive day range a filter text's `mod:` token selects, when it
/// is one this module writes: `mod:2026-03-12` or
/// `mod:2026-03-01..2026-03-12`.
pub fn mod_range(filter: &str) -> Option<(i32, i32)> {
    let value = filter
        .split_whitespace()
        .find_map(|token| token.strip_prefix("mod:"))?;
    match value.split_once("..") {
        Some((lo, hi)) => Some((parse_iso(lo)?, parse_iso(hi)?)),
        None => parse_iso(value).map(|day| (day, day)),
    }
}

/// `filter` with its `mod:` / `modified:` tokens replaced by one that
/// selects `range` (inclusive, either order), or removed for `None`. The
/// other terms keep their text and order.
pub fn with_mod_range(filter: &str, range: Option<(i32, i32)>) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    // Same splitting as the filter parser: quotes keep a phrase together.
    for ch in filter.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
        }
        if ch.is_whitespace() && !in_quotes {
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out.retain(|token| {
        let lower = token.to_lowercase();
        !(lower.starts_with("mod:") || lower.starts_with("modified:"))
    });
    if let Some((a, b)) = range {
        let (lo, hi) = (a.min(b), a.max(b));
        out.push(if lo == hi {
            format!("mod:{}", iso(lo))
        } else {
            format!("mod:{}..{}", iso(lo), iso(hi))
        });
    }
    out.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2026-12-26, a Saturday.
    const TODAY: i32 = 20_813;

    #[test]
    fn days_follow_the_local_zone() {
        assert_eq!(iso(TODAY), "2026-12-26");
        assert_eq!(weekday(TODAY), 5);
        assert_eq!(parse_iso("2026-12-26"), Some(TODAY));
        let midnight_utc = i64::from(TODAY) * DAY;
        // 23:30 UTC the day before is already the 26th one hour east.
        assert_eq!(day_of(midnight_utc - 1_800, 3_600), TODAY);
        assert_eq!(day_of(midnight_utc - 1_800, 0), TODAY - 1);
        assert_eq!(day_of(-1, 0), -1);
    }

    #[test]
    fn the_window_is_whole_weeks_ending_today() {
        let window = Window::ending(TODAY, 0, WEEKS);
        assert_eq!(weekday(window.first), 0);
        assert_eq!(window.last, TODAY);
        assert_eq!(window.day_at(WEEKS - 1, 5), Some(TODAY));
        assert_eq!(window.day_at(WEEKS - 1, 6), None);
        assert_eq!(window.day_at(0, 0), Some(window.first));
        let earlier = Window::ending(TODAY, 1, WEEKS);
        assert_eq!(earlier.last, TODAY - YEAR_STEP_DAYS);
        assert_eq!(weekday(earlier.last), weekday(TODAY));
        // A wider band reaches further back and ends on the same day.
        let wide = Window::ending(TODAY, 0, 80);
        assert_eq!(wide.last, TODAY);
        assert_eq!(wide.first, window.first - 27 * 7);
        assert_eq!(wide.day_at(79, 5), Some(TODAY));
    }

    #[test]
    fn totals_split_around_the_window() {
        let mut counts = DayCounts::default();
        let at = |day: i32| i64::from(day) * DAY + 100;
        for _ in 0..3 {
            counts.add(at(TODAY), 0);
        }
        counts.add(at(TODAY - 2_000), 0);
        counts.add(at(TODAY + 5), 0);
        counts.add(0, 0);
        let summary = Summary::new(&counts, Window::ending(TODAY, 0, WEEKS));
        assert_eq!((summary.inside, summary.older, summary.newer), (3, 1, 1));
        assert_eq!(counts.get(TODAY), 3);
        // One step back, today's entries are the newer ones.
        let summary = Summary::new(&counts, Window::ending(TODAY, 1, WEEKS));
        assert_eq!((summary.inside, summary.newer), (0, 4));
    }

    #[test]
    fn tints_are_relative_to_the_active_days() {
        let window = Window::ending(TODAY, 0, WEEKS);
        let fill = |per_day: &[u32]| {
            let mut counts = DayCounts::default();
            for (i, &n) in per_day.iter().enumerate() {
                for _ in 0..n {
                    counts.add(i64::from(TODAY - i as i32) * DAY, 0);
                }
            }
            Summary::new(&counts, window)
        };
        // One enormous day does not push the others to the bottom tint.
        let spiky = fill(&[1, 2, 3, 4, 5, 6, 7, 600]);
        assert_eq!(spiky.level(0), 0);
        assert_eq!(spiky.level(1), 1);
        assert_eq!(spiky.level(4), 2);
        assert_eq!(spiky.level(6), 3);
        assert_eq!(spiky.level(600), 4);
        // The same shape a thousand times larger tints the same way.
        let small = fill(&[1, 2, 3, 4]);
        assert_eq!(
            [1, 2, 3, 4].map(|c| small.level(c)),
            [1, 2, 3, 4],
        );
        // A lone active day is the busiest one there is.
        assert_eq!(fill(&[9]).level(9), 4);
    }

    #[test]
    fn the_filter_token_round_trips() {
        assert_eq!(
            with_mod_range("ext:rs", Some((TODAY, TODAY))),
            "ext:rs mod:2026-12-26"
        );
        assert_eq!(
            with_mod_range("mod:today \"a b\" Modified:>2020-01-01", Some((TODAY, TODAY - 3))),
            "\"a b\" mod:2026-12-23..2026-12-26"
        );
        assert_eq!(with_mod_range("ext:rs mod:2026-12-26", None), "ext:rs");
        assert_eq!(mod_range("ext:rs mod:2026-12-26"), Some((TODAY, TODAY)));
        assert_eq!(
            mod_range("mod:2026-12-23..2026-12-26"),
            Some((TODAY - 3, TODAY))
        );
        assert_eq!(mod_range("mod:week"), None);
        assert_eq!(mod_range("report"), None);
    }
}
