use std::collections::{BTreeSet, HashSet};

use jiff::civil::{Date, DateTime, Weekday};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Span, Timestamp};

use crate::dates::date_midnight_in_tz;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freq {
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Until {
    Date(Date),
    Timestamp(Timestamp),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RRule {
    pub freq: Freq,
    pub interval: u32,
    pub count: Option<usize>,
    pub until: Option<Until>,
    pub by_day: Option<Vec<Weekday>>,
    pub by_monthday: Option<Vec<i8>>,
}

impl RRule {
    /// Parses the supported v1 RRULE subset (without leading `RRULE:` prefix):
    /// `FREQ` (`DAILY`|`WEEKLY`|`MONTHLY`|`YEARLY`), `INTERVAL`, `COUNT`,
    /// `UNTIL` (`YYYYMMDD` or `YYYYMMDDTHHMMSSZ`), `BYDAY` (plain `MO`..`SU`),
    /// `BYMONTHDAY` (`-31..-1` or `1..31`).
    pub fn parse(input: &str) -> Result<Self, String> {
        if input.is_empty() {
            return Err("empty RRULE".to_string());
        }
        if input.starts_with("RRULE:") || input.starts_with("rrule:") {
            return Err("RRULE must not include `RRULE:` prefix".to_string());
        }

        let mut seen_keys = HashSet::new();
        let mut freq: Option<Freq> = None;
        let mut interval: u32 = 1;
        let mut count: Option<usize> = None;
        let mut until: Option<Until> = None;
        let mut by_day: Option<Vec<Weekday>> = None;
        let mut by_monthday: Option<Vec<i8>> = None;

        for part in input.split(';') {
            if part.is_empty() {
                return Err(format!("empty segment in RRULE `{input}`"));
            }
            let Some((key, val)) = part.split_once('=') else {
                return Err(format!("malformed RRULE part `{part}`"));
            };
            if key.is_empty() || val.is_empty() {
                return Err(format!("malformed RRULE part `{part}`"));
            }
            if !seen_keys.insert(key) {
                return Err(format!("duplicate RRULE key `{key}`"));
            }

            match key {
                "FREQ" => {
                    freq = Some(match val {
                        "DAILY" => Freq::Daily,
                        "WEEKLY" => Freq::Weekly,
                        "MONTHLY" => Freq::Monthly,
                        "YEARLY" => Freq::Yearly,
                        _ => return Err(format!("unsupported RRULE FREQ `{val}`")),
                    });
                }
                "INTERVAL" => {
                    let n: u32 = val
                        .parse()
                        .map_err(|_| format!("invalid RRULE INTERVAL `{val}`"))?;
                    if n == 0 {
                        return Err("RRULE INTERVAL must be >= 1".to_string());
                    }
                    interval = n;
                }
                "COUNT" => {
                    let n: usize = val
                        .parse()
                        .map_err(|_| format!("invalid RRULE COUNT `{val}`"))?;
                    if n == 0 {
                        return Err("RRULE COUNT must be >= 1".to_string());
                    }
                    count = Some(n);
                }
                "UNTIL" => {
                    until = Some(parse_until(val)?);
                }
                "BYDAY" => {
                    let mut days = Vec::new();
                    for tok in val.split(',') {
                        let wd = match tok {
                            "MO" => Weekday::Monday,
                            "TU" => Weekday::Tuesday,
                            "WE" => Weekday::Wednesday,
                            "TH" => Weekday::Thursday,
                            "FR" => Weekday::Friday,
                            "SA" => Weekday::Saturday,
                            "SU" => Weekday::Sunday,
                            _ => return Err(format!("unsupported RRULE BYDAY value `{tok}`")),
                        };
                        if !days.contains(&wd) {
                            days.push(wd);
                        }
                    }
                    days.sort_by_key(|wd| wd.to_monday_zero_offset());
                    by_day = Some(days);
                }
                "BYMONTHDAY" => {
                    let mut mdays = Vec::new();
                    for tok in val.split(',') {
                        let n: i8 = tok
                            .parse()
                            .map_err(|_| format!("invalid RRULE BYMONTHDAY value `{tok}`"))?;
                        if n == 0 || !(-31..=31).contains(&n) {
                            return Err(format!("out-of-range RRULE BYMONTHDAY value `{tok}`"));
                        }
                        if !mdays.contains(&n) {
                            mdays.push(n);
                        }
                    }
                    by_monthday = Some(mdays);
                }
                other => {
                    return Err(format!("unsupported RRULE key `{other}`"));
                }
            }
        }

        let freq = freq.ok_or_else(|| "RRULE is missing required FREQ".to_string())?;
        if count.is_some() && until.is_some() {
            return Err("RRULE cannot specify both COUNT and UNTIL".to_string());
        }

        Ok(Self {
            freq,
            interval,
            count,
            until,
            by_day,
            by_monthday,
        })
    }

    /// Serializes this rule back to canonical RRULE text (without `RRULE:` prefix).
    pub fn to_rrule_string(&self) -> String {
        let mut parts = Vec::new();
        let freq_str = match self.freq {
            Freq::Daily => "DAILY",
            Freq::Weekly => "WEEKLY",
            Freq::Monthly => "MONTHLY",
            Freq::Yearly => "YEARLY",
        };
        parts.push(format!("FREQ={freq_str}"));

        if self.interval > 1 {
            parts.push(format!("INTERVAL={}", self.interval));
        }

        if let Some(days) = &self.by_day {
            let toks: Vec<&str> = days
                .iter()
                .map(|wd| match wd {
                    Weekday::Monday => "MO",
                    Weekday::Tuesday => "TU",
                    Weekday::Wednesday => "WE",
                    Weekday::Thursday => "TH",
                    Weekday::Friday => "FR",
                    Weekday::Saturday => "SA",
                    Weekday::Sunday => "SU",
                })
                .collect();
            parts.push(format!("BYDAY={}", toks.join(",")));
        }

        if let Some(mdays) = &self.by_monthday {
            let toks: Vec<String> = mdays.iter().map(i8::to_string).collect();
            parts.push(format!("BYMONTHDAY={}", toks.join(",")));
        }

        if let Some(count) = self.count {
            parts.push(format!("COUNT={count}"));
        } else if let Some(until) = self.until {
            match until {
                Until::Date(d) => {
                    parts.push(format!(
                        "UNTIL={:04}{:02}{:02}",
                        d.year(),
                        d.month(),
                        d.day()
                    ));
                }
                Until::Timestamp(ts) => {
                    let dt = TimeZone::UTC.to_datetime(ts);
                    parts.push(format!(
                        "UNTIL={:04}{:02}{:02}T{:02}{:02}{:02}Z",
                        dt.year(),
                        dt.month(),
                        dt.day(),
                        dt.hour(),
                        dt.minute(),
                        dt.second()
                    ));
                }
            }
        }

        parts.join(";")
    }

    /// Returns a copy of this rule truncated at `until` (replacing any `COUNT` or `UNTIL`).
    pub fn with_until(&self, until: Until) -> Self {
        let mut clone = self.clone();
        clone.count = None;
        clone.until = Some(until);
        clone
    }

    /// Returns a copy of this rule with `COUNT = count` (replacing any `UNTIL`).
    pub fn with_count(&self, count: usize) -> Self {
        let mut clone = self.clone();
        clone.until = None;
        clone.count = Some(count);
        clone
    }

    /// Counts how many timed rule occurrences occur strictly before `target_start`.
    pub fn count_timed_before(
        &self,
        dtstart: DateTime,
        event_tz: &TimeZone,
        target_start: Timestamp,
    ) -> usize {
        let mut count = 0;
        let target_end_date = event_tz
            .to_datetime(target_start)
            .date()
            .checked_add(Span::new().days(2))
            .unwrap_or_else(|_| Date::constant(9999, 12, 31));
        let max_date = self.effective_max_date(event_tz, Some(target_end_date));

        self.for_each_candidate_date(dtstart.date(), max_date, |occ_date| {
            let Ok(start_ts) = event_tz.to_timestamp(occ_date.to_datetime(dtstart.time())) else {
                return LoopControl::Stop;
            };
            if !self.within_until(occ_date, start_ts) || start_ts >= target_start {
                return LoopControl::Stop;
            }
            count += 1;
            LoopControl::Continue
        });
        count
    }

    /// Counts how many all-day rule occurrences occur strictly before `target_start`.
    pub fn count_all_day_before(
        &self,
        start_date: Date,
        display_tz: &TimeZone,
        target_start: Timestamp,
    ) -> usize {
        let mut count = 0;
        let target_end_date = display_tz
            .to_datetime(target_start)
            .date()
            .checked_add(Span::new().days(2))
            .unwrap_or_else(|_| Date::constant(9999, 12, 31));
        let max_date = self.effective_max_date(display_tz, Some(target_end_date));

        self.for_each_candidate_date(start_date, max_date, |occ_date| {
            let Ok(start_ts) = date_midnight_in_tz(occ_date, display_tz) else {
                return LoopControl::Stop;
            };
            if !self.within_until(occ_date, start_ts) || start_ts >= target_start {
                return LoopControl::Stop;
            }
            count += 1;
            LoopControl::Continue
        });
        count
    }

    /// Returns the first timed rule occurrence not present in `deleted`.
    pub fn first_timed_not_in(
        &self,
        dtstart: DateTime,
        event_tz: &TimeZone,
        duration: SignedDuration,
        deleted: &BTreeSet<Timestamp>,
    ) -> Option<(Timestamp, Timestamp)> {
        let mut found = None;
        let max_date = self.effective_max_date(
            event_tz,
            Some(
                Date::new((dtstart.year().saturating_add(400)).min(9999), 12, 31)
                    .unwrap_or_else(|_| Date::constant(9999, 12, 31)),
            ),
        );

        self.for_each_candidate_date(dtstart.date(), max_date, |occ_date| {
            let Ok(start_ts) = event_tz.to_timestamp(occ_date.to_datetime(dtstart.time())) else {
                return LoopControl::Stop;
            };
            if !self.within_until(occ_date, start_ts) {
                return LoopControl::Stop;
            }
            if deleted.contains(&start_ts) {
                return LoopControl::Continue;
            }
            let end_ts = start_ts.checked_add(duration).unwrap_or(start_ts);
            found = Some((start_ts, end_ts));
            LoopControl::Stop
        });

        found
    }

    /// Returns the first all-day rule occurrence not present in `deleted`.
    pub fn first_all_day_not_in(
        &self,
        start_date: Date,
        day_count: i64,
        display_tz: &TimeZone,
        deleted: &BTreeSet<Timestamp>,
    ) -> Option<(Timestamp, Timestamp)> {
        let mut found = None;
        let max_date = self.effective_max_date(
            display_tz,
            Some(
                Date::new((start_date.year().saturating_add(400)).min(9999), 12, 31)
                    .unwrap_or_else(|_| Date::constant(9999, 12, 31)),
            ),
        );

        self.for_each_candidate_date(start_date, max_date, |occ_date| {
            let Ok(start_ts) = date_midnight_in_tz(occ_date, display_tz) else {
                return LoopControl::Stop;
            };
            if !self.within_until(occ_date, start_ts) {
                return LoopControl::Stop;
            }
            if deleted.contains(&start_ts) {
                return LoopControl::Continue;
            }
            let Ok(end_date) = occ_date.checked_add(Span::new().days(day_count)) else {
                return LoopControl::Stop;
            };
            let Ok(end_ts) = date_midnight_in_tz(end_date, display_tz) else {
                return LoopControl::Stop;
            };
            found = Some((start_ts, end_ts));
            LoopControl::Stop
        });

        found
    }

    /// Expands a timed recurring event into `(start, end)` instants overlapping `[range_start, range_end)`.
    pub fn expand_timed(
        &self,
        dtstart: DateTime,
        event_tz: &TimeZone,
        duration: SignedDuration,
        range_start: Timestamp,
        range_end: Timestamp,
    ) -> Vec<(Timestamp, Timestamp)> {
        let mut out = Vec::new();
        let range_end_date = event_tz
            .to_datetime(range_end)
            .date()
            .checked_add(Span::new().days(2))
            .unwrap_or_else(|_| Date::constant(9999, 12, 31));
        let max_date = self.effective_max_date(event_tz, Some(range_end_date));

        self.for_each_candidate_date(dtstart.date(), max_date, |occ_date| {
            let Ok(start_ts) = event_tz.to_timestamp(occ_date.to_datetime(dtstart.time())) else {
                return LoopControl::Stop;
            };

            if !self.within_until(occ_date, start_ts) {
                return LoopControl::Stop;
            }
            if start_ts >= range_end {
                return LoopControl::Stop;
            }

            let end_ts = start_ts.checked_add(duration).unwrap_or(start_ts);
            if start_ts < range_end && end_ts > range_start {
                out.push((start_ts, end_ts));
            }
            LoopControl::Continue
        });

        out
    }

    /// Returns the first occurrence `(start, end)` of a timed recurring event.
    pub fn first_timed(
        &self,
        dtstart: DateTime,
        event_tz: &TimeZone,
        duration: SignedDuration,
    ) -> Option<(Timestamp, Timestamp)> {
        let mut found = None;
        let max_date = self.effective_max_date(
            event_tz,
            Some(
                Date::new((dtstart.year().saturating_add(400)).min(9999), 12, 31)
                    .unwrap_or_else(|_| Date::constant(9999, 12, 31)),
            ),
        );

        self.for_each_candidate_date(dtstart.date(), max_date, |occ_date| {
            let Ok(start_ts) = event_tz.to_timestamp(occ_date.to_datetime(dtstart.time())) else {
                return LoopControl::Stop;
            };
            if !self.within_until(occ_date, start_ts) {
                return LoopControl::Stop;
            }
            let end_ts = start_ts.checked_add(duration).unwrap_or(start_ts);
            found = Some((start_ts, end_ts));
            LoopControl::Stop
        });

        found
    }

    /// Finds a specific occurrence of a timed recurring event matching `target_start`.
    pub fn find_timed_occurrence(
        &self,
        dtstart: DateTime,
        event_tz: &TimeZone,
        duration: SignedDuration,
        target_start: Timestamp,
    ) -> Option<(Timestamp, Timestamp)> {
        let mut found = None;
        let target_end_date = event_tz
            .to_datetime(target_start)
            .date()
            .checked_add(Span::new().days(2))
            .unwrap_or_else(|_| Date::constant(9999, 12, 31));
        let max_date = self.effective_max_date(event_tz, Some(target_end_date));

        self.for_each_candidate_date(dtstart.date(), max_date, |occ_date| {
            let Ok(start_ts) = event_tz.to_timestamp(occ_date.to_datetime(dtstart.time())) else {
                return LoopControl::Stop;
            };
            if !self.within_until(occ_date, start_ts) {
                return LoopControl::Stop;
            }
            if start_ts == target_start {
                let end_ts = start_ts.checked_add(duration).unwrap_or(start_ts);
                found = Some((start_ts, end_ts));
                return LoopControl::Stop;
            }
            if start_ts > target_start {
                return LoopControl::Stop;
            }
            LoopControl::Continue
        });

        found
    }

    /// Expands an all-day recurring event into `(start, end)` instants in `display_tz`
    /// overlapping `[range_start, range_end)`.
    pub fn expand_all_day(
        &self,
        start_date: Date,
        day_count: i64,
        display_tz: &TimeZone,
        range_start: Timestamp,
        range_end: Timestamp,
    ) -> Vec<(Timestamp, Timestamp)> {
        let mut out = Vec::new();
        let range_end_date = display_tz
            .to_datetime(range_end)
            .date()
            .checked_add(Span::new().days(2))
            .unwrap_or_else(|_| Date::constant(9999, 12, 31));
        let max_date = self.effective_max_date(display_tz, Some(range_end_date));

        self.for_each_candidate_date(start_date, max_date, |occ_date| {
            let Ok(start_ts) = date_midnight_in_tz(occ_date, display_tz) else {
                return LoopControl::Stop;
            };
            if !self.within_until(occ_date, start_ts) {
                return LoopControl::Stop;
            }
            if start_ts >= range_end {
                return LoopControl::Stop;
            }
            let Ok(end_date) = occ_date.checked_add(Span::new().days(day_count)) else {
                return LoopControl::Stop;
            };
            let Ok(end_ts) = date_midnight_in_tz(end_date, display_tz) else {
                return LoopControl::Stop;
            };
            if start_ts < range_end && end_ts > range_start {
                out.push((start_ts, end_ts));
            }
            LoopControl::Continue
        });

        out
    }

    /// Returns the first occurrence `(start, end)` of an all-day recurring event.
    pub fn first_all_day(
        &self,
        start_date: Date,
        day_count: i64,
        display_tz: &TimeZone,
    ) -> Option<(Timestamp, Timestamp)> {
        let mut found = None;
        let max_date = self.effective_max_date(
            display_tz,
            Some(
                Date::new((start_date.year().saturating_add(400)).min(9999), 12, 31)
                    .unwrap_or_else(|_| Date::constant(9999, 12, 31)),
            ),
        );

        self.for_each_candidate_date(start_date, max_date, |occ_date| {
            let Ok(start_ts) = date_midnight_in_tz(occ_date, display_tz) else {
                return LoopControl::Stop;
            };
            if !self.within_until(occ_date, start_ts) {
                return LoopControl::Stop;
            }
            let Ok(end_date) = occ_date.checked_add(Span::new().days(day_count)) else {
                return LoopControl::Stop;
            };
            let Ok(end_ts) = date_midnight_in_tz(end_date, display_tz) else {
                return LoopControl::Stop;
            };
            found = Some((start_ts, end_ts));
            LoopControl::Stop
        });

        found
    }

    /// Finds a specific occurrence of an all-day recurring event matching `target_start`.
    pub fn find_all_day_occurrence(
        &self,
        start_date: Date,
        day_count: i64,
        display_tz: &TimeZone,
        target_start: Timestamp,
    ) -> Option<(Timestamp, Timestamp)> {
        let mut found = None;
        let target_end_date = display_tz
            .to_datetime(target_start)
            .date()
            .checked_add(Span::new().days(2))
            .unwrap_or_else(|_| Date::constant(9999, 12, 31));
        let max_date = self.effective_max_date(display_tz, Some(target_end_date));

        self.for_each_candidate_date(start_date, max_date, |occ_date| {
            let Ok(start_ts) = date_midnight_in_tz(occ_date, display_tz) else {
                return LoopControl::Stop;
            };
            if !self.within_until(occ_date, start_ts) {
                return LoopControl::Stop;
            }
            if start_ts == target_start {
                let Ok(end_date) = occ_date.checked_add(Span::new().days(day_count)) else {
                    return LoopControl::Stop;
                };
                let Ok(end_ts) = date_midnight_in_tz(end_date, display_tz) else {
                    return LoopControl::Stop;
                };
                found = Some((start_ts, end_ts));
                return LoopControl::Stop;
            }
            if start_ts > target_start {
                return LoopControl::Stop;
            }
            LoopControl::Continue
        });

        found
    }

    fn within_until(&self, occ_date: Date, occ_start: Timestamp) -> bool {
        match self.until {
            None => true,
            Some(Until::Date(d)) => occ_date <= d,
            Some(Until::Timestamp(ts)) => occ_start <= ts,
        }
    }

    fn effective_max_date(&self, tz: &TimeZone, caller_max: Option<Date>) -> Date {
        let mut max_d = caller_max.unwrap_or_else(|| Date::constant(9999, 12, 31));
        if let Some(until) = self.until {
            let until_bound = match until {
                Until::Date(d) => d,
                Until::Timestamp(ts) => tz
                    .to_datetime(ts)
                    .date()
                    .checked_add(Span::new().days(2))
                    .unwrap_or_else(|_| Date::constant(9999, 12, 31)),
            };
            if until_bound < max_d {
                max_d = until_bound;
            }
        }
        max_d
    }

    fn for_each_candidate_date<F>(&self, dtstart_date: Date, max_date: Date, mut visit: F)
    where
        F: FnMut(Date) -> LoopControl,
    {
        let mut emitted: usize = 0;
        let interval = i64::from(self.interval);

        match self.freq {
            Freq::Daily => {
                let mut k: i64 = 0;
                while let Some(offset_days) = k.checked_mul(interval) {
                    let Ok(d) = dtstart_date.checked_add(Span::new().days(offset_days)) else {
                        break;
                    };
                    if d > max_date {
                        break;
                    }
                    if self.matches_day_filters(d) {
                        if let Some(limit) = self.count
                            && emitted >= limit
                        {
                            break;
                        }
                        emitted += 1;
                        if visit(d) == LoopControl::Stop {
                            break;
                        }
                    }
                    k += 1;
                }
            }
            Freq::Weekly => {
                let monday_offset = i64::from(dtstart_date.weekday().to_monday_zero_offset());
                let Ok(week0_monday) = dtstart_date.checked_sub(Span::new().days(monday_offset))
                else {
                    return;
                };
                let weekdays: Vec<Weekday> = match &self.by_day {
                    Some(days) => days.clone(),
                    None => vec![dtstart_date.weekday()],
                };
                let mut k: i64 = 0;
                while let Some(week_days) = k.checked_mul(interval).and_then(|v| v.checked_mul(7)) {
                    let Ok(week_monday) = week0_monday.checked_add(Span::new().days(week_days))
                    else {
                        break;
                    };
                    if week_monday > max_date {
                        break;
                    }
                    for &wd in &weekdays {
                        let wd_off = i64::from(wd.to_monday_zero_offset());
                        let Ok(d) = week_monday.checked_add(Span::new().days(wd_off)) else {
                            continue;
                        };
                        if d < dtstart_date {
                            continue;
                        }
                        if d > max_date {
                            return;
                        }
                        if let Some(mdays) = &self.by_monthday
                            && !matches_monthday(d, mdays)
                        {
                            continue;
                        }
                        if let Some(limit) = self.count
                            && emitted >= limit
                        {
                            return;
                        }
                        emitted += 1;
                        if visit(d) == LoopControl::Stop {
                            return;
                        }
                    }
                    k += 1;
                }
            }
            Freq::Monthly => {
                let mut k: i64 = 0;
                while let Some(delta_months) = k.checked_mul(interval) {
                    let Some((year, month)) =
                        add_months(dtstart_date.year(), dtstart_date.month(), delta_months)
                    else {
                        break;
                    };
                    let Ok(month_start) = Date::new(year, month, 1) else {
                        break;
                    };
                    if month_start > max_date {
                        break;
                    }
                    for d in self.month_candidates(year, month, dtstart_date.day()) {
                        if d < dtstart_date {
                            continue;
                        }
                        if d > max_date {
                            return;
                        }
                        if let Some(limit) = self.count
                            && emitted >= limit
                        {
                            return;
                        }
                        emitted += 1;
                        if visit(d) == LoopControl::Stop {
                            return;
                        }
                    }
                    k += 1;
                }
            }
            Freq::Yearly => {
                let mut k: i64 = 0;
                while let Some(delta_years) = k.checked_mul(interval) {
                    let Some(year_i64) = i64::from(dtstart_date.year()).checked_add(delta_years)
                    else {
                        break;
                    };
                    if !(1..=9999).contains(&year_i64) {
                        break;
                    }
                    let year = year_i64 as i16;
                    let Ok(year_start) = Date::new(year, 1, 1) else {
                        break;
                    };
                    if year_start > max_date {
                        break;
                    }
                    let candidates = self.year_candidates(year, dtstart_date);
                    for d in candidates {
                        if d < dtstart_date {
                            continue;
                        }
                        if d > max_date {
                            return;
                        }
                        if let Some(limit) = self.count
                            && emitted >= limit
                        {
                            return;
                        }
                        emitted += 1;
                        if visit(d) == LoopControl::Stop {
                            return;
                        }
                    }
                    k += 1;
                }
            }
        }
    }

    fn matches_day_filters(&self, d: Date) -> bool {
        if let Some(mdays) = &self.by_monthday
            && !matches_monthday(d, mdays)
        {
            return false;
        }
        if let Some(days) = &self.by_day
            && !days.contains(&d.weekday())
        {
            return false;
        }
        true
    }

    fn month_candidates(&self, year: i16, month: i8, default_day: i8) -> Vec<Date> {
        let Ok(first) = Date::new(year, month, 1) else {
            return Vec::new();
        };
        let dim = first.days_in_month();
        let mut dates = Vec::new();

        if let Some(mdays) = &self.by_monthday {
            for &md in mdays {
                let day = if md > 0 { md } else { dim + 1 + md };
                if (1..=dim).contains(&day)
                    && let Ok(d) = Date::new(year, month, day)
                {
                    if let Some(days) = &self.by_day
                        && !days.contains(&d.weekday())
                    {
                        continue;
                    }
                    dates.push(d);
                }
            }
            dates.sort();
            dates.dedup();
        } else if let Some(days) = &self.by_day {
            for day in 1..=dim {
                if let Ok(d) = Date::new(year, month, day)
                    && days.contains(&d.weekday())
                {
                    dates.push(d);
                }
            }
        } else if default_day <= dim
            && let Ok(d) = Date::new(year, month, default_day)
        {
            dates.push(d);
        }

        dates
    }

    fn year_candidates(&self, year: i16, dtstart_date: Date) -> Vec<Date> {
        if self.by_monthday.is_some() {
            return self.month_candidates(year, dtstart_date.month(), dtstart_date.day());
        }
        if let Some(days) = &self.by_day {
            let mut dates = Vec::new();
            for month in 1..=12 {
                let Ok(first) = Date::new(year, month, 1) else {
                    continue;
                };
                let dim = first.days_in_month();
                for day in 1..=dim {
                    if let Ok(d) = Date::new(year, month, day)
                        && days.contains(&d.weekday())
                    {
                        dates.push(d);
                    }
                }
            }
            return dates;
        }
        match Date::new(year, dtstart_date.month(), dtstart_date.day()) {
            Ok(d) => vec![d],
            Err(_) => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopControl {
    Continue,
    Stop,
}

fn add_months(year: i16, month: i8, delta_months: i64) -> Option<(i16, i8)> {
    let total = (i64::from(year) * 12 + i64::from(month - 1)).checked_add(delta_months)?;
    let new_year = total.div_euclid(12);
    let new_month = total.rem_euclid(12) + 1;
    if !(1..=9999).contains(&new_year) {
        return None;
    }
    Some((new_year as i16, new_month as i8))
}

fn matches_monthday(d: Date, mdays: &[i8]) -> bool {
    let dim = d.days_in_month();
    mdays.iter().any(|&md| {
        let target = if md > 0 { md } else { dim + 1 + md };
        d.day() == target
    })
}

fn parse_until(val: &str) -> Result<Until, String> {
    let b = val.as_bytes();
    if b.len() == 8 && b.iter().all(u8::is_ascii_digit) {
        let year: i16 = val[0..4]
            .parse()
            .map_err(|_| format!("invalid UNTIL `{val}`"))?;
        let month: i8 = val[4..6]
            .parse()
            .map_err(|_| format!("invalid UNTIL `{val}`"))?;
        let day: i8 = val[6..8]
            .parse()
            .map_err(|_| format!("invalid UNTIL `{val}`"))?;
        let date =
            Date::new(year, month, day).map_err(|e| format!("invalid UNTIL date `{val}`: {e}"))?;
        return Ok(Until::Date(date));
    }

    if b.len() == 16
        && b[8] == b'T'
        && b[15] == b'Z'
        && b[0..8].iter().all(u8::is_ascii_digit)
        && b[9..15].iter().all(u8::is_ascii_digit)
    {
        let year: i16 = val[0..4]
            .parse()
            .map_err(|_| format!("invalid UNTIL `{val}`"))?;
        let month: i8 = val[4..6]
            .parse()
            .map_err(|_| format!("invalid UNTIL `{val}`"))?;
        let day: i8 = val[6..8]
            .parse()
            .map_err(|_| format!("invalid UNTIL `{val}`"))?;
        let hour: i8 = val[9..11]
            .parse()
            .map_err(|_| format!("invalid UNTIL `{val}`"))?;
        let min: i8 = val[11..13]
            .parse()
            .map_err(|_| format!("invalid UNTIL `{val}`"))?;
        let sec: i8 = val[13..15]
            .parse()
            .map_err(|_| format!("invalid UNTIL `{val}`"))?;
        let dt = DateTime::new(year, month, day, hour, min, sec, 0)
            .map_err(|e| format!("invalid UNTIL timestamp `{val}`: {e}"))?;
        let ts = TimeZone::UTC
            .to_timestamp(dt)
            .map_err(|e| format!("invalid UNTIL timestamp `{val}`: {e}"))?;
        return Ok(Until::Timestamp(ts));
    }

    Err(format!(
        "invalid RRULE UNTIL `{val}` (expected YYYYMMDD or YYYYMMDDTHHMMSSZ)"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tz(name: &str) -> TimeZone {
        TimeZone::get(name).expect("valid timezone")
    }

    #[test]
    fn rejects_unsupported_and_malformed_rrules() {
        for bad in [
            "",
            "RRULE:FREQ=DAILY",
            "FREQ=HOURLY",
            "FREQ=WEEKLY;BYSETPOS=1",
            "FREQ=WEEKLY;BYDAY=MO;WKST=SU",
            "FREQ=YEARLY;BYYEARDAY=100",
            "FREQ=YEARLY;BYWEEKNO=20",
            "FREQ=YEARLY;BYMONTH=3",
            "FREQ=WEEKLY;BYDAY=2TU",
            "FREQ=WEEKLY;BYDAY=-1FR",
            "FREQ=DAILY;COUNT=3;UNTIL=20300110",
            "FREQ=DAILY;INTERVAL=0",
            "FREQ=DAILY;COUNT=0",
            "FREQ=MONTHLY;BYMONTHDAY=0",
            "FREQ=MONTHLY;BYMONTHDAY=32",
            "FREQ=WEEKLY;UNTIL=2030-01-10",
            "FREQ=WEEKLY;FREQ=DAILY",
            "BYDAY=MO",
        ] {
            assert!(
                RRule::parse(bad).is_err(),
                "expected RRULE `{bad}` to be rejected"
            );
        }
    }

    #[test]
    fn expands_daily_with_interval_and_count() {
        let rule = RRule::parse("FREQ=DAILY;INTERVAL=2;COUNT=3").unwrap();
        let rome = tz("Europe/Rome");
        let dtstart = DateTime::constant(2030, 1, 1, 10, 0, 0, 0);
        let from = rome
            .to_timestamp(DateTime::constant(2030, 1, 1, 0, 0, 0, 0))
            .unwrap();
        let to = rome
            .to_timestamp(DateTime::constant(2030, 2, 1, 0, 0, 0, 0))
            .unwrap();

        let occs = rule.expand_timed(dtstart, &rome, SignedDuration::from_hours(1), from, to);
        let starts: Vec<String> = occs.iter().map(|(s, _)| s.to_string()).collect();
        assert_eq!(
            starts,
            vec![
                "2030-01-01T09:00:00Z",
                "2030-01-03T09:00:00Z",
                "2030-01-05T09:00:00Z",
            ]
        );
    }

    #[test]
    fn expands_weekly_until_date_and_utc_inclusive() {
        let rome = tz("Europe/Rome");
        let dtstart = DateTime::constant(2030, 1, 8, 9, 0, 0, 0); // Tuesday
        let from = rome
            .to_timestamp(DateTime::constant(2030, 1, 1, 0, 0, 0, 0))
            .unwrap();
        let to = rome
            .to_timestamp(DateTime::constant(2030, 2, 1, 0, 0, 0, 0))
            .unwrap();

        let rule_date = RRule::parse("FREQ=WEEKLY;BYDAY=TU;UNTIL=20300122").unwrap();
        let occs_date =
            rule_date.expand_timed(dtstart, &rome, SignedDuration::from_mins(30), from, to);
        assert_eq!(
            occs_date
                .iter()
                .map(|(s, _)| s.to_string())
                .collect::<Vec<_>>(),
            vec![
                "2030-01-08T08:00:00Z",
                "2030-01-15T08:00:00Z",
                "2030-01-22T08:00:00Z",
            ]
        );

        let rule_ts = RRule::parse("FREQ=WEEKLY;BYDAY=TU;UNTIL=20300122T080000Z").unwrap();
        let occs_ts = rule_ts.expand_timed(dtstart, &rome, SignedDuration::from_mins(30), from, to);
        assert_eq!(
            occs_ts
                .iter()
                .map(|(s, _)| s.to_string())
                .collect::<Vec<_>>(),
            vec![
                "2030-01-08T08:00:00Z",
                "2030-01-15T08:00:00Z",
                "2030-01-22T08:00:00Z",
            ]
        );
    }

    #[test]
    fn monthly_bymonthday_31_skips_short_months() {
        let rome = tz("Europe/Rome");
        let rule = RRule::parse("FREQ=MONTHLY;BYMONTHDAY=31;COUNT=3").unwrap();
        let dtstart = DateTime::constant(2030, 1, 31, 10, 0, 0, 0);
        let from = rome
            .to_timestamp(DateTime::constant(2030, 1, 1, 0, 0, 0, 0))
            .unwrap();
        let to = rome
            .to_timestamp(DateTime::constant(2030, 12, 31, 0, 0, 0, 0))
            .unwrap();

        let occs = rule.expand_timed(dtstart, &rome, SignedDuration::from_hours(1), from, to);
        let dates: Vec<Date> = occs
            .iter()
            .map(|(s, _)| rome.to_datetime(*s).date())
            .collect();
        assert_eq!(
            dates,
            vec![
                Date::constant(2030, 1, 31),
                Date::constant(2030, 3, 31),
                Date::constant(2030, 5, 31),
            ]
        );
    }

    #[test]
    fn yearly_expands_across_years() {
        let rome = tz("Europe/Rome");
        let rule = RRule::parse("FREQ=YEARLY;COUNT=3").unwrap();
        let dtstart = DateTime::constant(2030, 6, 15, 10, 0, 0, 0);
        let from = rome
            .to_timestamp(DateTime::constant(2030, 1, 1, 0, 0, 0, 0))
            .unwrap();
        let to = rome
            .to_timestamp(DateTime::constant(2035, 1, 1, 0, 0, 0, 0))
            .unwrap();

        let occs = rule.expand_timed(dtstart, &rome, SignedDuration::from_hours(1), from, to);
        let dates: Vec<Date> = occs
            .iter()
            .map(|(s, _)| rome.to_datetime(*s).date())
            .collect();
        assert_eq!(
            dates,
            vec![
                Date::constant(2030, 6, 15),
                Date::constant(2031, 6, 15),
                Date::constant(2032, 6, 15),
            ]
        );
    }

    #[test]
    fn weekly_crossing_rome_dst_keeps_local_time_and_shifts_utc() {
        // Europe/Rome springs forward on Sunday 2030-03-31 (CET +01:00 -> CEST +02:00).
        let rome = tz("Europe/Rome");
        let rule = RRule::parse("FREQ=WEEKLY;BYDAY=MO;COUNT=3").unwrap();
        let dtstart = DateTime::constant(2030, 3, 25, 9, 0, 0, 0);
        let from = rome
            .to_timestamp(DateTime::constant(2030, 3, 1, 0, 0, 0, 0))
            .unwrap();
        let to = rome
            .to_timestamp(DateTime::constant(2030, 5, 1, 0, 0, 0, 0))
            .unwrap();

        let occs = rule.expand_timed(dtstart, &rome, SignedDuration::from_mins(15), from, to);
        let utc_starts: Vec<String> = occs.iter().map(|(s, _)| s.to_string()).collect();
        assert_eq!(
            utc_starts,
            vec![
                "2030-03-25T08:00:00Z", // +01:00
                "2030-04-01T07:00:00Z", // +02:00
                "2030-04-08T07:00:00Z", // +02:00
            ]
        );
        for (s, _) in &occs {
            let local = rome.to_datetime(*s);
            assert_eq!(local.hour(), 9);
            assert_eq!(local.minute(), 0);
        }
    }

    #[test]
    fn to_rrule_string_round_trips_and_counts_before() {
        for raw in [
            "FREQ=DAILY;INTERVAL=2;COUNT=3",
            "FREQ=WEEKLY;BYDAY=MO,WE,FR;UNTIL=20300430",
            "FREQ=WEEKLY;BYDAY=TU;UNTIL=20300121T075959Z",
            "FREQ=MONTHLY;BYMONTHDAY=1,15,-1;COUNT=6",
            "FREQ=YEARLY",
        ] {
            let parsed = RRule::parse(raw).unwrap();
            let serialized = parsed.to_rrule_string();
            assert_eq!(serialized, raw);
            assert_eq!(RRule::parse(&serialized).unwrap(), parsed);
        }

        let rome = tz("Europe/Rome");
        let rule = RRule::parse("FREQ=WEEKLY;BYDAY=MO;COUNT=10").unwrap();
        let dtstart = DateTime::constant(2030, 1, 7, 9, 0, 0, 0);
        let third_start = rome
            .to_timestamp(DateTime::constant(2030, 1, 21, 9, 0, 0, 0))
            .unwrap();
        assert_eq!(rule.count_timed_before(dtstart, &rome, third_start), 2);
    }
}
