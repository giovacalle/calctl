use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard};

use jiff::civil::{Date, DateTime, Time, Weekday};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Span, Timestamp};
use serde::{Deserialize, Serialize};

use crate::dates::{date_midnight_in_tz, process_timezone, today_in};
use crate::rrule::{RRule, Until};

use crate::protocol::ErrorBody;

#[derive(Debug, Clone, Serialize)]
pub struct Calendar {
    pub id: String,
    pub title: String,
    pub source: String,
    pub source_type: String,
    pub color: String,
    pub writable: bool,
    pub default: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Attendee {
    pub name: Option<String>,
    pub email: Option<String>,
    pub status: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Organizer {
    pub name: Option<String>,
    pub email: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Availability {
    Busy,
    Free,
    Tentative,
    Unavailable,
}

#[derive(Debug, Clone)]
pub struct EventOccurrence {
    pub series_id: String,
    pub occurrence_start: Option<Timestamp>,
    pub calendar_id: String,
    pub calendar_title: String,
    pub title: String,
    pub start: Timestamp,
    pub end: Timestamp,
    pub all_day: bool,
    pub timezone: Option<String>,
    pub location: Option<String>,
    pub notes: Option<String>,
    pub url: Option<String>,
    pub recurrence: Option<String>,
    pub alarms: Vec<i64>,
    pub attendees: Vec<Attendee>,
    pub organizer: Option<Organizer>,
    pub availability: Availability,
}

impl EventOccurrence {
    pub fn encoded_id(&self) -> String {
        match self.occurrence_start {
            Some(ts) => format!("{}@{ts}", self.series_id),
            None => self.series_id.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteSpan {
    This,
    Future,
    All,
}

/// A calendar source (account) as the store sees it, used to place temporary test calendars.
#[derive(Debug, Clone, Serialize)]
pub struct SourceInfo {
    pub title: String,
    pub source_type: String,
}

/// Source types that can hold a new calendar.
const CALENDAR_HOLDING_SOURCE_TYPES: [&str; 4] = ["local", "caldav", "exchange", "mobileme"];

/// Picks the source for a temporary `calctl-test-*` calendar and returns its index.
///
/// Without `requested`, only a `local` ("On My Mac") source qualifies: a synced source
/// (iCloud/CalDAV, Exchange) would push the calendar to every device on the account, and
/// other devices can miss its deletion. A synced source is used only when named explicitly.
pub fn pick_test_calendar_source(
    sources: &[SourceInfo],
    requested: Option<&str>,
) -> Result<usize, StoreError> {
    let available = || {
        let list: Vec<String> = sources
            .iter()
            .map(|s| format!("{} ({})", s.title, s.source_type))
            .collect();
        if list.is_empty() {
            "none".to_string()
        } else {
            list.join(", ")
        }
    };
    let can_hold = |s: &SourceInfo| CALENDAR_HOLDING_SOURCE_TYPES.contains(&s.source_type.as_str());

    match requested {
        None => sources
            .iter()
            .position(|s| s.source_type == "local")
            .ok_or_else(|| {
                StoreError::InvalidInput(format!(
                    "no local calendar source available for test calendars; pass `source` \
                     to name one explicitly (available: {})",
                    available()
                ))
            }),
        Some(name) => {
            if let Some(idx) = sources.iter().position(|s| s.title == name && can_hold(s)) {
                return Ok(idx);
            }
            let reason = if sources.iter().any(|s| s.title == name) {
                "cannot hold new calendars"
            } else {
                "not found"
            };
            Err(StoreError::InvalidInput(format!(
                "test calendar source `{name}` {reason} (available: {})",
                available()
            )))
        }
    }
}

#[derive(Debug, Clone)]
pub enum StoreError {
    NotFound(String),
    InvalidInput(String),
    #[cfg(any(target_os = "macos", test))]
    PermissionDenied(String),
    Calendar(String),
}

#[derive(Debug, Clone)]
pub enum NewEventTiming {
    Timed { start: Timestamp, end: Timestamp },
    AllDay { start_date: Date, day_count: i64 },
}

#[derive(Debug, Clone)]
pub struct NewEvent {
    pub calendar_id: String,
    pub title: String,
    pub timing: NewEventTiming,
    pub location: Option<String>,
    pub notes: Option<String>,
    pub url: Option<String>,
    pub recurrence: Option<String>,
    pub alarms: Vec<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct EventChanges {
    pub calendar_id: Option<String>,
    pub title: Option<String>,
    pub all_day: Option<bool>,
    pub start: Option<Timestamp>,
    pub end: Option<Timestamp>,
    pub duration: Option<SignedDuration>,
    pub start_date: Option<Date>,
    pub end_date: Option<Date>,
    pub location: Option<Option<String>>,
    pub notes: Option<Option<String>>,
    pub url: Option<Option<String>>,
    pub recurrence: Option<Option<String>>,
    pub alarms: Option<Vec<i64>>,
}

pub trait CalendarStore: Send + Sync {
    fn calendars(&self) -> Result<Vec<Calendar>, ErrorBody>;
    fn calendar_access(&self) -> &'static str;

    fn occurrences_in_range(
        &self,
        from: Timestamp,
        to: Timestamp,
        calendar_ids: Option<&[String]>,
        display_tz: &TimeZone,
    ) -> Result<Vec<EventOccurrence>, StoreError>;

    fn get_event(
        &self,
        series_id: &str,
        occurrence_start: Option<Timestamp>,
        display_tz: &TimeZone,
    ) -> Result<Option<EventOccurrence>, StoreError>;

    fn create_event(
        &self,
        event: NewEvent,
        display_tz: &TimeZone,
    ) -> Result<EventOccurrence, StoreError>;

    fn update_event(
        &self,
        series_id: &str,
        occurrence_start: Option<Timestamp>,
        changes: EventChanges,
        span: WriteSpan,
        display_tz: &TimeZone,
    ) -> Result<EventOccurrence, StoreError>;

    fn delete_event(
        &self,
        series_id: &str,
        occurrence_start: Option<Timestamp>,
        span: WriteSpan,
        display_tz: &TimeZone,
    ) -> Result<(), StoreError>;

    /// Lists the calendar sources (accounts), used to place seam-2 test calendars.
    fn calendar_sources(&self) -> Result<Vec<SourceInfo>, StoreError>;

    /// Creates a temporary test calendar (used by seam-2 integration tests) in the source
    /// chosen by [`pick_test_calendar_source`].
    fn create_calendar(&self, title: &str, source: Option<&str>) -> Result<Calendar, StoreError>;

    /// Deletes a temporary test calendar by id (used by seam-2 integration tests).
    fn delete_calendar(&self, id: &str) -> Result<(), StoreError>;
}

#[derive(Debug, Clone)]
enum EventSchedule {
    Timed {
        dtstart: DateTime,
        duration: SignedDuration,
        tz: TimeZone,
        tz_name: Option<String>,
    },
    AllDay {
        start_date: Date,
        day_count: i64,
    },
}

/// Parses a raw RRULE for an event with `schedule` and returns it with its canonical
/// text, with `UNTIL` fitted to the schedule by [`fit_until`].
fn canonical_rrule(
    raw: &str,
    schedule: &EventSchedule,
    display_tz: &TimeZone,
) -> Result<(RRule, String), StoreError> {
    let rule = RRule::parse(raw).map_err(StoreError::InvalidInput)?;
    let rule = fit_until(rule, schedule, schedule, display_tz)?;
    let text = rule.to_rrule_string();
    Ok((rule, text))
}

/// Gives `UNTIL` the value type of the event's start, as RFC 5545 requires and as
/// EventKit stores and renders it, keeping the series' last day. On a timed event a
/// date-only `UNTIL` becomes the last second of that day in `display_tz` (a UTC
/// date-time). On an all-day event a date-time `UNTIL` becomes the day of the last
/// occurrence of `bounded`, the schedule the rule was written for: the day before
/// `UNTIL`'s date when `UNTIL` falls earlier in the day than a timed `bounded` starts,
/// as after a future split.
fn fit_until(
    rule: RRule,
    schedule: &EventSchedule,
    bounded: &EventSchedule,
    display_tz: &TimeZone,
) -> Result<RRule, StoreError> {
    let fitted = match (rule.until, schedule) {
        (Some(Until::Date(day)), EventSchedule::Timed { .. }) => {
            let end_of_day = display_tz
                .to_timestamp(day.at(23, 59, 59, 0))
                .map_err(|e| {
                    StoreError::InvalidInput(format!("cannot resolve UNTIL date {day}: {e}"))
                })?;
            Until::Timestamp(end_of_day)
        }
        (Some(Until::Timestamp(ts)), EventSchedule::AllDay { .. }) => {
            let last_day = match bounded {
                EventSchedule::Timed { dtstart, tz, .. } => last_day_until(ts, dtstart.time(), tz),
                EventSchedule::AllDay { .. } => Some(display_tz.to_datetime(ts).date()),
            }
            .ok_or_else(|| {
                StoreError::InvalidInput(format!("cannot resolve the last day before UNTIL {ts}"))
            })?;
            Until::Date(last_day)
        }
        _ => return Ok(rule),
    };
    Ok(rule.with_until(fitted))
}

/// The day of the last occurrence on or before `until` of a series starting at
/// `start_time` in `tz`: `until`'s day when that day's start, resolved in `tz` as the
/// rule expansion resolves it (a start in a DST gap moves later), is not after
/// `until`, else the day before. `None` only when the day cannot be resolved.
pub(crate) fn last_day_until(until: Timestamp, start_time: Time, tz: &TimeZone) -> Option<Date> {
    let until_day = tz.to_datetime(until).date();
    let start_that_day = tz.to_timestamp(until_day.to_datetime(start_time)).ok()?;
    if start_that_day <= until {
        Some(until_day)
    } else {
        until_day.yesterday().ok()
    }
}

impl EventSchedule {
    fn bounds(&self, display_tz: &TimeZone) -> Option<(Timestamp, Timestamp)> {
        match self {
            EventSchedule::Timed {
                dtstart,
                duration,
                tz,
                ..
            } => {
                let start = tz.to_timestamp(*dtstart).ok()?;
                let end = start.checked_add(*duration).ok()?;
                Some((start, end))
            }
            EventSchedule::AllDay {
                start_date,
                day_count,
            } => {
                let start = date_midnight_in_tz(*start_date, display_tz).ok()?;
                let end_date = start_date.checked_add(Span::new().days(*day_count)).ok()?;
                let end = date_midnight_in_tz(end_date, display_tz).ok()?;
                Some((start, end))
            }
        }
    }

    fn shifted_to_occurrence(&self, occ_start: Timestamp, display_tz: &TimeZone) -> Self {
        match self {
            EventSchedule::Timed {
                duration,
                tz,
                tz_name,
                ..
            } => EventSchedule::Timed {
                dtstart: tz.to_datetime(occ_start),
                duration: *duration,
                tz: tz.clone(),
                tz_name: tz_name.clone(),
            },
            EventSchedule::AllDay { day_count, .. } => EventSchedule::AllDay {
                start_date: display_tz.to_datetime(occ_start).date(),
                day_count: *day_count,
            },
        }
    }

    fn weekday_of(&self, ts: Timestamp, display_tz: &TimeZone) -> Weekday {
        match self {
            EventSchedule::Timed { tz, .. } => tz.to_datetime(ts).weekday(),
            EventSchedule::AllDay { .. } => display_tz.to_datetime(ts).weekday(),
        }
    }
}

#[derive(Debug, Clone)]
struct OccurrenceOverride {
    calendar_id: String,
    title: String,
    schedule: EventSchedule,
    location: Option<String>,
    notes: Option<String>,
    url: Option<String>,
    alarms: Vec<i64>,
    attendees: Vec<Attendee>,
    organizer: Option<Organizer>,
    availability: Availability,
}

impl OccurrenceOverride {
    fn from_event_at(ev: &StoredEvent, occ_start: Timestamp, display_tz: &TimeZone) -> Self {
        Self {
            calendar_id: ev.calendar_id.clone(),
            title: ev.title.clone(),
            schedule: ev.schedule.shifted_to_occurrence(occ_start, display_tz),
            location: ev.location.clone(),
            notes: ev.notes.clone(),
            url: ev.url.clone(),
            alarms: ev.alarms.clone(),
            attendees: ev.attendees.clone(),
            organizer: ev.organizer.clone(),
            availability: ev.availability,
        }
    }

    fn materialize(
        &self,
        series_id: &str,
        calendar_title: String,
        recurrence: Option<String>,
        orig_occ_start: Timestamp,
        display_tz: &TimeZone,
    ) -> Option<EventOccurrence> {
        let (start, end) = self.schedule.bounds(display_tz)?;
        let (all_day, timezone) = match &self.schedule {
            EventSchedule::Timed { tz_name, .. } => (false, tz_name.clone()),
            EventSchedule::AllDay { .. } => (true, None),
        };
        Some(EventOccurrence {
            series_id: series_id.to_string(),
            occurrence_start: Some(orig_occ_start),
            calendar_id: self.calendar_id.clone(),
            calendar_title,
            title: self.title.clone(),
            start,
            end,
            all_day,
            timezone,
            location: self.location.clone(),
            notes: self.notes.clone(),
            url: self.url.clone(),
            recurrence,
            alarms: self.alarms.clone(),
            attendees: self.attendees.clone(),
            organizer: self.organizer.clone(),
            availability: self.availability,
        })
    }
}

#[derive(Debug, Clone)]
struct StoredEvent {
    id: String,
    calendar_id: String,
    title: String,
    schedule: EventSchedule,
    location: Option<String>,
    notes: Option<String>,
    url: Option<String>,
    recurrence: Option<String>,
    rrule: Option<RRule>,
    alarms: Vec<i64>,
    attendees: Vec<Attendee>,
    organizer: Option<Organizer>,
    availability: Availability,
    deleted_occurrences: BTreeSet<Timestamp>,
    overrides: BTreeMap<Timestamp, OccurrenceOverride>,
}

impl StoredEvent {
    fn materialize(
        &self,
        calendar_title: String,
        start: Timestamp,
        end: Timestamp,
        occurrence_start: Option<Timestamp>,
    ) -> EventOccurrence {
        let (all_day, timezone) = match &self.schedule {
            EventSchedule::Timed { tz_name, .. } => (false, tz_name.clone()),
            EventSchedule::AllDay { .. } => (true, None),
        };
        EventOccurrence {
            series_id: self.id.clone(),
            occurrence_start,
            calendar_id: self.calendar_id.clone(),
            calendar_title,
            title: self.title.clone(),
            start,
            end,
            all_day,
            timezone,
            location: self.location.clone(),
            notes: self.notes.clone(),
            url: self.url.clone(),
            recurrence: self.recurrence.clone(),
            alarms: self.alarms.clone(),
            attendees: self.attendees.clone(),
            organizer: self.organizer.clone(),
            availability: self.availability,
        }
    }

    fn single_bounds(&self, display_tz: &TimeZone) -> Option<(Timestamp, Timestamp)> {
        self.schedule.bounds(display_tz)
    }

    fn rule_first(&self, display_tz: &TimeZone) -> Option<(Timestamp, Timestamp)> {
        let rule = self.rrule.as_ref()?;
        match &self.schedule {
            EventSchedule::Timed {
                dtstart,
                duration,
                tz,
                ..
            } => rule.first_timed(*dtstart, tz, *duration),
            EventSchedule::AllDay {
                start_date,
                day_count,
            } => rule.first_all_day(*start_date, *day_count, display_tz),
        }
    }

    fn rule_first_remaining(&self, display_tz: &TimeZone) -> Option<(Timestamp, Timestamp)> {
        let rule = self.rrule.as_ref()?;
        match &self.schedule {
            EventSchedule::Timed {
                dtstart,
                duration,
                tz,
                ..
            } => rule.first_timed_not_in(*dtstart, tz, *duration, &self.deleted_occurrences),
            EventSchedule::AllDay {
                start_date,
                day_count,
            } => rule.first_all_day_not_in(
                *start_date,
                *day_count,
                display_tz,
                &self.deleted_occurrences,
            ),
        }
    }

    fn rule_find(
        &self,
        target: Timestamp,
        display_tz: &TimeZone,
    ) -> Option<(Timestamp, Timestamp)> {
        let rule = self.rrule.as_ref()?;
        match &self.schedule {
            EventSchedule::Timed {
                dtstart,
                duration,
                tz,
                ..
            } => rule.find_timed_occurrence(*dtstart, tz, *duration, target),
            EventSchedule::AllDay {
                start_date,
                day_count,
            } => rule.find_all_day_occurrence(*start_date, *day_count, display_tz, target),
        }
    }

    fn rule_count_before(&self, target: Timestamp, display_tz: &TimeZone) -> usize {
        let Some(rule) = self.rrule.as_ref() else {
            return 0;
        };
        match &self.schedule {
            EventSchedule::Timed { dtstart, tz, .. } => {
                rule.count_timed_before(*dtstart, tz, target)
            }
            EventSchedule::AllDay { start_date, .. } => {
                rule.count_all_day_before(*start_date, display_tz, target)
            }
        }
    }

    fn occurrence_exists(&self, target: Timestamp, display_tz: &TimeZone) -> bool {
        if self.deleted_occurrences.contains(&target) {
            return false;
        }
        self.overrides.contains_key(&target) || self.rule_find(target, display_tz).is_some()
    }

    fn resolve_target_occurrence(
        &self,
        occurrence_start: Option<Timestamp>,
        display_tz: &TimeZone,
    ) -> Result<Timestamp, StoreError> {
        match occurrence_start {
            Some(ts) => {
                if self.occurrence_exists(ts, display_tz) {
                    Ok(ts)
                } else {
                    Err(StoreError::NotFound(format!(
                        "event not found: {}@{ts}",
                        self.id
                    )))
                }
            }
            None => {
                let (first_ts, _) = self
                    .rule_first(display_tz)
                    .ok_or_else(|| StoreError::NotFound(format!("event not found: {}", self.id)))?;
                if self.deleted_occurrences.contains(&first_ts)
                    || self.overrides.contains_key(&first_ts)
                {
                    return Err(StoreError::InvalidInput(format!(
                        "ambiguous bare series id `{}`: first occurrence was deleted or detached; specify an occurrence id",
                        self.id
                    )));
                }
                Ok(first_ts)
            }
        }
    }

    fn truncate_before(
        &mut self,
        target: Timestamp,
        display_tz: &TimeZone,
    ) -> Result<(), StoreError> {
        let Some(rule) = &self.rrule else {
            return Ok(());
        };
        let until = match &self.schedule {
            EventSchedule::Timed { .. } => {
                let before = target
                    .checked_sub(SignedDuration::from_secs(1))
                    .map_err(|e| {
                        StoreError::InvalidInput(format!("cannot truncate series: {e}"))
                    })?;
                Until::Timestamp(before)
            }
            EventSchedule::AllDay { .. } => {
                let target_date = display_tz.to_datetime(target).date();
                let prev_date = target_date.yesterday().map_err(|e| {
                    StoreError::InvalidInput(format!("cannot truncate series: {e}"))
                })?;
                Until::Date(prev_date)
            }
        };
        let truncated = rule.with_until(until);
        self.recurrence = Some(truncated.to_rrule_string());
        self.rrule = Some(truncated);
        self.deleted_occurrences.retain(|&ts| ts < target);
        self.overrides.retain(|&ts, _| ts < target);
        Ok(())
    }
}

fn apply_schedule_changes(
    current: &EventSchedule,
    changes: &EventChanges,
    display_tz: &TimeZone,
) -> Result<EventSchedule, StoreError> {
    let want_all_day = changes
        .all_day
        .unwrap_or(matches!(current, EventSchedule::AllDay { .. }));

    if want_all_day {
        if changes.duration.is_some() {
            return Err(StoreError::InvalidInput(
                "`--duration` cannot be used with all-day events".to_string(),
            ));
        }
        let (cur_start_date, cur_day_count) = match current {
            EventSchedule::AllDay {
                start_date,
                day_count,
            } => (*start_date, *day_count),
            EventSchedule::Timed { dtstart, .. } => (dtstart.date(), 1),
        };
        let start_date = changes
            .start_date
            .or_else(|| changes.start.map(|ts| display_tz.to_datetime(ts).date()))
            .unwrap_or(cur_start_date);
        let day_count = if let Some(end_date) = changes.end_date {
            if end_date < start_date {
                return Err(StoreError::InvalidInput(
                    "`end` date must be on or after `start` date".to_string(),
                ));
            }
            let span = start_date
                .until(end_date)
                .map_err(|e| StoreError::InvalidInput(format!("invalid date span: {e}")))?;
            i64::from(span.get_days()) + 1
        } else if let Some(end_ts) = changes.end {
            let end_date = display_tz.to_datetime(end_ts).date();
            if end_date < start_date {
                return Err(StoreError::InvalidInput(
                    "`end` date must be on or after `start` date".to_string(),
                ));
            }
            let span = start_date
                .until(end_date)
                .map_err(|e| StoreError::InvalidInput(format!("invalid date span: {e}")))?;
            i64::from(span.get_days()) + 1
        } else {
            cur_day_count
        };

        Ok(EventSchedule::AllDay {
            start_date,
            day_count,
        })
    } else {
        let (cur_start, cur_duration, cur_tz, cur_tz_name) = match current {
            EventSchedule::Timed {
                dtstart,
                duration,
                tz,
                tz_name,
            } => {
                let start = tz
                    .to_timestamp(*dtstart)
                    .map_err(|e| StoreError::InvalidInput(format!("invalid event start: {e}")))?;
                (start, *duration, tz.clone(), tz_name.clone())
            }
            EventSchedule::AllDay { start_date, .. } => {
                let start = date_midnight_in_tz(*start_date, display_tz)
                    .map_err(StoreError::InvalidInput)?;
                (
                    start,
                    SignedDuration::from_hours(1),
                    display_tz.clone(),
                    display_tz.iana_name().map(str::to_string),
                )
            }
        };

        let new_start = changes.start.unwrap_or(cur_start);
        let new_duration = if let Some(dur) = changes.duration {
            if dur <= SignedDuration::ZERO {
                return Err(StoreError::InvalidInput(
                    "duration must be positive".to_string(),
                ));
            }
            dur
        } else if let Some(end_ts) = changes.end {
            let dur = end_ts.duration_since(new_start);
            if dur <= SignedDuration::ZERO {
                return Err(StoreError::InvalidInput(
                    "event end must be after start".to_string(),
                ));
            }
            dur
        } else {
            cur_duration
        };

        Ok(EventSchedule::Timed {
            dtstart: cur_tz.to_datetime(new_start),
            duration: new_duration,
            tz: cur_tz,
            tz_name: cur_tz_name,
        })
    }
}

fn apply_master_schedule_delta(
    master: &EventSchedule,
    ref_start: Timestamp,
    changes: &EventChanges,
    display_tz: &TimeZone,
) -> Result<(EventSchedule, Option<(Weekday, Weekday)>), StoreError> {
    let want_all_day = changes
        .all_day
        .unwrap_or(matches!(master, EventSchedule::AllDay { .. }));

    if want_all_day != matches!(master, EventSchedule::AllDay { .. }) {
        let shifted = apply_schedule_changes(master, changes, display_tz)?;
        return Ok((shifted, None));
    }

    match master {
        EventSchedule::Timed {
            dtstart,
            duration,
            tz,
            tz_name,
        } => {
            let ref_dt = tz.to_datetime(ref_start);
            let old_wd = ref_dt.weekday();

            let (new_dtstart, new_wd) = if let Some(new_ref_start) = changes.start {
                let new_ref_dt = tz.to_datetime(new_ref_start);
                let delta = ref_dt
                    .until(new_ref_dt)
                    .map_err(|e| StoreError::InvalidInput(format!("invalid time shift: {e}")))?;
                let shifted = dtstart.checked_add(delta).map_err(|e| {
                    StoreError::InvalidInput(format!("shifted start out of range: {e}"))
                })?;
                (shifted, new_ref_dt.weekday())
            } else {
                (*dtstart, old_wd)
            };

            let new_duration = if let Some(dur) = changes.duration {
                if dur <= SignedDuration::ZERO {
                    return Err(StoreError::InvalidInput(
                        "duration must be positive".to_string(),
                    ));
                }
                dur
            } else if let Some(new_ref_end) = changes.end {
                let eff_ref_start = changes.start.unwrap_or(ref_start);
                let dur = new_ref_end.duration_since(eff_ref_start);
                if dur <= SignedDuration::ZERO {
                    return Err(StoreError::InvalidInput(
                        "event end must be after start".to_string(),
                    ));
                }
                dur
            } else {
                *duration
            };

            let wd_shift = (new_wd != old_wd).then_some((old_wd, new_wd));
            Ok((
                EventSchedule::Timed {
                    dtstart: new_dtstart,
                    duration: new_duration,
                    tz: tz.clone(),
                    tz_name: tz_name.clone(),
                },
                wd_shift,
            ))
        }
        EventSchedule::AllDay {
            start_date,
            day_count,
        } => {
            if changes.duration.is_some() {
                return Err(StoreError::InvalidInput(
                    "`--duration` cannot be used with all-day events".to_string(),
                ));
            }
            let ref_date = display_tz.to_datetime(ref_start).date();
            let old_wd = ref_date.weekday();
            let new_ref_date = changes
                .start_date
                .or_else(|| changes.start.map(|ts| display_tz.to_datetime(ts).date()));

            let (new_start_date, new_wd) = if let Some(target_date) = new_ref_date {
                let delta = ref_date
                    .until(target_date)
                    .map_err(|e| StoreError::InvalidInput(format!("invalid date shift: {e}")))?;
                let shifted = start_date.checked_add(delta).map_err(|e| {
                    StoreError::InvalidInput(format!("shifted date out of range: {e}"))
                })?;
                (shifted, target_date.weekday())
            } else {
                (*start_date, old_wd)
            };

            let eff_ref_date = new_ref_date.unwrap_or(ref_date);
            let new_day_count = if let Some(end_date) = changes
                .end_date
                .or_else(|| changes.end.map(|ts| display_tz.to_datetime(ts).date()))
            {
                if end_date < eff_ref_date {
                    return Err(StoreError::InvalidInput(
                        "`end` date must be on or after `start` date".to_string(),
                    ));
                }
                let span = eff_ref_date
                    .until(end_date)
                    .map_err(|e| StoreError::InvalidInput(format!("invalid date span: {e}")))?;
                i64::from(span.get_days()) + 1
            } else {
                *day_count
            };

            let wd_shift = (new_wd != old_wd).then_some((old_wd, new_wd));
            Ok((
                EventSchedule::AllDay {
                    start_date: new_start_date,
                    day_count: new_day_count,
                },
                wd_shift,
            ))
        }
    }
}

fn shift_single_byday(rule: &mut RRule, shift: Option<(Weekday, Weekday)>) {
    if let Some((old_wd, new_wd)) = shift
        && rule.by_day.as_deref() == Some(&[old_wd])
    {
        rule.by_day = Some(vec![new_wd]);
    }
}

fn normalize_alarms(mut alarms: Vec<i64>) -> Vec<i64> {
    alarms.sort_unstable();
    alarms
}

struct StoreState {
    events: Vec<StoredEvent>,
    next_id: u64,
}

struct CalendarState {
    calendars: Vec<Calendar>,
    next_id: u64,
}

/// Simulated sources: a "Local" source plus the sources of the existing calendars.
fn simulated_sources(state: &CalendarState) -> Vec<SourceInfo> {
    let mut sources = vec![SourceInfo {
        title: "Local".to_string(),
        source_type: "local".to_string(),
    }];
    for cal in &state.calendars {
        if !sources.iter().any(|s| s.title == cal.source) {
            sources.push(SourceInfo {
                title: cal.source.clone(),
                source_type: cal.source_type.clone(),
            });
        }
    }
    sources
}

pub struct InMemoryStore {
    // Lock order: always acquire `state` before `calendars` when both are needed.
    calendars: Mutex<CalendarState>,
    state: Mutex<StoreState>,
}

impl InMemoryStore {
    pub fn seeded() -> Self {
        let calendars = vec![
            Calendar {
                id: "cal-home".to_string(),
                title: "Home".to_string(),
                source: "iCloud".to_string(),
                source_type: "caldav".to_string(),
                color: "#007AFF".to_string(),
                writable: true,
                default: true,
            },
            Calendar {
                id: "cal-work".to_string(),
                title: "Work".to_string(),
                source: "Work".to_string(),
                source_type: "exchange".to_string(),
                color: "#FF9500".to_string(),
                writable: true,
                default: false,
            },
            Calendar {
                id: "cal-holidays".to_string(),
                title: "Holidays".to_string(),
                source: "Subscribed Calendars".to_string(),
                source_type: "subscribed".to_string(),
                color: "#34C759".to_string(),
                writable: false,
                default: false,
            },
        ];

        let rome = TimeZone::get("Europe/Rome").expect("Europe/Rome timezone");
        let standup_rrule_str = "FREQ=WEEKLY;BYDAY=MO;COUNT=10";
        let standup_rrule = RRule::parse(standup_rrule_str).expect("valid standup RRULE");

        let local_tz = process_timezone();
        let today = today_in(&local_tz);
        let local_tz_name = local_tz.iana_name().map(str::to_string);
        let soon_date = today
            .checked_add(Span::new().days(3))
            .expect("today + 3d valid");
        let later_date = today
            .checked_add(Span::new().days(10))
            .expect("today + 10d valid");

        let events = vec![
            StoredEvent {
                id: "evt-standup".to_string(),
                calendar_id: "cal-work".to_string(),
                title: "Team standup".to_string(),
                schedule: EventSchedule::Timed {
                    dtstart: DateTime::constant(2030, 1, 7, 9, 0, 0, 0),
                    duration: SignedDuration::from_mins(15),
                    tz: rome.clone(),
                    tz_name: Some("Europe/Rome".to_string()),
                },
                location: Some("Room 4".to_string()),
                notes: None,
                url: None,
                recurrence: Some(standup_rrule_str.to_string()),
                rrule: Some(standup_rrule),
                alarms: vec![10],
                attendees: vec![
                    Attendee {
                        name: Some("Alice".to_string()),
                        email: Some("alice@example.com".to_string()),
                        status: "accepted".to_string(),
                    },
                    Attendee {
                        name: Some("Bob".to_string()),
                        email: Some("bob@example.com".to_string()),
                        status: "tentative".to_string(),
                    },
                ],
                organizer: Some(Organizer {
                    name: Some("Carol".to_string()),
                    email: Some("carol@example.com".to_string()),
                }),
                availability: Availability::Busy,
                deleted_occurrences: BTreeSet::new(),
                overrides: BTreeMap::new(),
            },
            StoredEvent {
                id: "evt-dentist".to_string(),
                calendar_id: "cal-home".to_string(),
                title: "Dentist appointment".to_string(),
                schedule: EventSchedule::Timed {
                    dtstart: DateTime::constant(2030, 1, 8, 14, 0, 0, 0),
                    duration: SignedDuration::from_hours(1),
                    tz: rome.clone(),
                    tz_name: Some("Europe/Rome".to_string()),
                },
                location: Some("Via Roma 1".to_string()),
                notes: Some("Bring X-rays".to_string()),
                url: Some("https://dentist.example.com".to_string()),
                recurrence: None,
                rrule: None,
                alarms: vec![],
                attendees: vec![],
                organizer: None,
                availability: Availability::Busy,
                deleted_occurrences: BTreeSet::new(),
                overrides: BTreeMap::new(),
            },
            StoredEvent {
                id: "evt-offsite".to_string(),
                calendar_id: "cal-work".to_string(),
                title: "Team offsite".to_string(),
                schedule: EventSchedule::AllDay {
                    start_date: Date::constant(2030, 1, 10),
                    day_count: 1,
                },
                location: None,
                notes: None,
                url: None,
                recurrence: None,
                rrule: None,
                alarms: vec![],
                attendees: vec![],
                organizer: None,
                availability: Availability::Busy,
                deleted_occurrences: BTreeSet::new(),
                overrides: BTreeMap::new(),
            },
            StoredEvent {
                id: "evt-free-a".to_string(),
                calendar_id: "cal-work".to_string(),
                title: "Morning block".to_string(),
                schedule: EventSchedule::Timed {
                    dtstart: DateTime::constant(2030, 1, 16, 9, 0, 0, 0),
                    duration: SignedDuration::from_hours(1),
                    tz: rome.clone(),
                    tz_name: Some("Europe/Rome".to_string()),
                },
                location: None,
                notes: None,
                url: None,
                recurrence: None,
                rrule: None,
                alarms: vec![],
                attendees: vec![],
                organizer: None,
                availability: Availability::Busy,
                deleted_occurrences: BTreeSet::new(),
                overrides: BTreeMap::new(),
            },
            StoredEvent {
                id: "evt-free-b".to_string(),
                calendar_id: "cal-home".to_string(),
                title: "Personal overlap".to_string(),
                schedule: EventSchedule::Timed {
                    dtstart: DateTime::constant(2030, 1, 16, 9, 30, 0, 0),
                    duration: SignedDuration::from_hours(1),
                    tz: rome.clone(),
                    tz_name: Some("Europe/Rome".to_string()),
                },
                location: None,
                notes: None,
                url: None,
                recurrence: None,
                rrule: None,
                alarms: vec![],
                attendees: vec![],
                organizer: None,
                availability: Availability::Busy,
                deleted_occurrences: BTreeSet::new(),
                overrides: BTreeMap::new(),
            },
            StoredEvent {
                id: "evt-free-c".to_string(),
                calendar_id: "cal-work".to_string(),
                title: "Back-to-back sync".to_string(),
                schedule: EventSchedule::Timed {
                    dtstart: DateTime::constant(2030, 1, 16, 10, 30, 0, 0),
                    duration: SignedDuration::from_mins(30),
                    tz: rome.clone(),
                    tz_name: Some("Europe/Rome".to_string()),
                },
                location: None,
                notes: None,
                url: None,
                recurrence: None,
                rrule: None,
                alarms: vec![],
                attendees: vec![],
                organizer: None,
                availability: Availability::Busy,
                deleted_occurrences: BTreeSet::new(),
                overrides: BTreeMap::new(),
            },
            StoredEvent {
                id: "evt-free-d".to_string(),
                calendar_id: "cal-work".to_string(),
                title: "Late morning review".to_string(),
                schedule: EventSchedule::Timed {
                    dtstart: DateTime::constant(2030, 1, 16, 11, 20, 0, 0),
                    duration: SignedDuration::from_mins(40),
                    tz: rome.clone(),
                    tz_name: Some("Europe/Rome".to_string()),
                },
                location: None,
                notes: None,
                url: None,
                recurrence: None,
                rrule: None,
                alarms: vec![],
                attendees: vec![],
                organizer: None,
                availability: Availability::Busy,
                deleted_occurrences: BTreeSet::new(),
                overrides: BTreeMap::new(),
            },
            StoredEvent {
                id: "evt-free-e".to_string(),
                calendar_id: "cal-work".to_string(),
                title: "Optional lunch hold".to_string(),
                schedule: EventSchedule::Timed {
                    dtstart: DateTime::constant(2030, 1, 16, 13, 0, 0, 0),
                    duration: SignedDuration::from_hours(1),
                    tz: rome,
                    tz_name: Some("Europe/Rome".to_string()),
                },
                location: None,
                notes: None,
                url: None,
                recurrence: None,
                rrule: None,
                alarms: vec![],
                attendees: vec![],
                organizer: None,
                availability: Availability::Free,
                deleted_occurrences: BTreeSet::new(),
                overrides: BTreeMap::new(),
            },
            StoredEvent {
                id: "evt-free-f".to_string(),
                calendar_id: "cal-work".to_string(),
                title: "All-day hold".to_string(),
                schedule: EventSchedule::AllDay {
                    start_date: Date::constant(2030, 1, 16),
                    day_count: 1,
                },
                location: None,
                notes: None,
                url: None,
                recurrence: None,
                rrule: None,
                alarms: vec![],
                attendees: vec![],
                organizer: None,
                availability: Availability::Busy,
                deleted_occurrences: BTreeSet::new(),
                overrides: BTreeMap::new(),
            },
            StoredEvent {
                id: "evt-today".to_string(),
                calendar_id: "cal-home".to_string(),
                title: "Today check-in".to_string(),
                schedule: EventSchedule::Timed {
                    dtstart: today.at(12, 0, 0, 0),
                    duration: SignedDuration::from_mins(30),
                    tz: local_tz.clone(),
                    tz_name: local_tz_name.clone(),
                },
                location: None,
                notes: None,
                url: None,
                recurrence: None,
                rrule: None,
                alarms: vec![],
                attendees: vec![],
                organizer: None,
                availability: Availability::Busy,
                deleted_occurrences: BTreeSet::new(),
                overrides: BTreeMap::new(),
            },
            StoredEvent {
                id: "evt-soon".to_string(),
                calendar_id: "cal-work".to_string(),
                title: "Soon".to_string(),
                schedule: EventSchedule::Timed {
                    dtstart: soon_date.at(12, 0, 0, 0),
                    duration: SignedDuration::from_mins(30),
                    tz: local_tz.clone(),
                    tz_name: local_tz_name.clone(),
                },
                location: None,
                notes: None,
                url: None,
                recurrence: None,
                rrule: None,
                alarms: vec![],
                attendees: vec![],
                organizer: None,
                availability: Availability::Busy,
                deleted_occurrences: BTreeSet::new(),
                overrides: BTreeMap::new(),
            },
            StoredEvent {
                id: "evt-later".to_string(),
                calendar_id: "cal-home".to_string(),
                title: "Later".to_string(),
                schedule: EventSchedule::Timed {
                    dtstart: later_date.at(12, 0, 0, 0),
                    duration: SignedDuration::from_mins(30),
                    tz: local_tz,
                    tz_name: local_tz_name,
                },
                location: None,
                notes: None,
                url: None,
                recurrence: None,
                rrule: None,
                alarms: vec![],
                attendees: vec![],
                organizer: None,
                availability: Availability::Busy,
                deleted_occurrences: BTreeSet::new(),
                overrides: BTreeMap::new(),
            },
        ];

        Self {
            calendars: Mutex::new(CalendarState {
                calendars,
                next_id: 1,
            }),
            state: Mutex::new(StoreState { events, next_id: 1 }),
        }
    }

    fn lock_calendars(&self) -> Result<MutexGuard<'_, CalendarState>, StoreError> {
        self.calendars
            .lock()
            .map_err(|_| StoreError::Calendar("in-memory store mutex poisoned".to_string()))
    }

    fn calendar_title(&self, calendar_id: &str) -> String {
        self.calendars
            .lock()
            .ok()
            .and_then(|guard| {
                guard
                    .calendars
                    .iter()
                    .find(|c| c.id == calendar_id)
                    .map(|c| c.title.clone())
            })
            .unwrap_or_default()
    }

    fn calendar_by_id(&self, calendar_id: &str) -> Result<Option<Calendar>, StoreError> {
        let guard = self.lock_calendars()?;
        Ok(guard
            .calendars
            .iter()
            .find(|c| c.id == calendar_id)
            .cloned())
    }

    fn ensure_writable_calendar(&self, calendar_id: &str) -> Result<Calendar, StoreError> {
        let cal = self
            .calendar_by_id(calendar_id)?
            .ok_or_else(|| StoreError::NotFound(format!("calendar not found: {calendar_id}")))?;
        if !cal.writable {
            return Err(StoreError::InvalidInput(format!(
                "calendar `{}` is read-only",
                cal.title
            )));
        }
        Ok(cal)
    }

    fn lock_state(&self) -> Result<MutexGuard<'_, StoreState>, StoreError> {
        self.state
            .lock()
            .map_err(|_| StoreError::Calendar("in-memory store mutex poisoned".to_string()))
    }
}

impl CalendarStore for InMemoryStore {
    fn calendars(&self) -> Result<Vec<Calendar>, ErrorBody> {
        let guard = self
            .calendars
            .lock()
            .map_err(|_| ErrorBody::new("calendar_error", "in-memory store mutex poisoned"))?;
        Ok(guard.calendars.clone())
    }

    fn calendar_access(&self) -> &'static str {
        "granted"
    }

    fn occurrences_in_range(
        &self,
        from: Timestamp,
        to: Timestamp,
        calendar_ids: Option<&[String]>,
        display_tz: &TimeZone,
    ) -> Result<Vec<EventOccurrence>, StoreError> {
        let state = self.lock_state()?;
        let mut out = Vec::new();

        let cal_allowed = |cal_id: &str| -> bool {
            calendar_ids.is_none_or(|allowed| allowed.iter().any(|id| id == cal_id))
        };

        for ev in &state.events {
            if let Some(rule) = &ev.rrule {
                if cal_allowed(&ev.calendar_id) {
                    let cal_title = self.calendar_title(&ev.calendar_id);
                    let instances = match &ev.schedule {
                        EventSchedule::Timed {
                            dtstart,
                            duration,
                            tz,
                            ..
                        } => rule.expand_timed(*dtstart, tz, *duration, from, to),
                        EventSchedule::AllDay {
                            start_date,
                            day_count,
                        } => rule.expand_all_day(*start_date, *day_count, display_tz, from, to),
                    };
                    for (start, end) in instances {
                        if ev.deleted_occurrences.contains(&start)
                            || ev.overrides.contains_key(&start)
                        {
                            continue;
                        }
                        out.push(ev.materialize(cal_title.clone(), start, end, Some(start)));
                    }
                }

                for (&orig_start, ov) in &ev.overrides {
                    if ev.deleted_occurrences.contains(&orig_start) || !cal_allowed(&ov.calendar_id)
                    {
                        continue;
                    }
                    let cal_title = self.calendar_title(&ov.calendar_id);
                    if let Some(occ) = ov.materialize(
                        &ev.id,
                        cal_title,
                        ev.recurrence.clone(),
                        orig_start,
                        display_tz,
                    ) && occ.start < to
                        && occ.end > from
                    {
                        out.push(occ);
                    }
                }
            } else if cal_allowed(&ev.calendar_id)
                && let Some((start, end)) = ev.single_bounds(display_tz)
                && start < to
                && end > from
            {
                let cal_title = self.calendar_title(&ev.calendar_id);
                out.push(ev.materialize(cal_title, start, end, None));
            }
        }

        Ok(out)
    }

    fn get_event(
        &self,
        series_id: &str,
        occurrence_start: Option<Timestamp>,
        display_tz: &TimeZone,
    ) -> Result<Option<EventOccurrence>, StoreError> {
        let state = self.lock_state()?;
        let Some(ev) = state.events.iter().find(|e| e.id == series_id) else {
            return Ok(None);
        };

        if ev.rrule.is_some() {
            match occurrence_start {
                Some(target) => {
                    if ev.deleted_occurrences.contains(&target) {
                        return Ok(None);
                    }
                    if let Some(ov) = ev.overrides.get(&target) {
                        let cal_title = self.calendar_title(&ov.calendar_id);
                        return Ok(ov.materialize(
                            &ev.id,
                            cal_title,
                            ev.recurrence.clone(),
                            target,
                            display_tz,
                        ));
                    }
                    let Some((start, end)) = ev.rule_find(target, display_tz) else {
                        return Ok(None);
                    };
                    let cal_title = self.calendar_title(&ev.calendar_id);
                    Ok(Some(ev.materialize(cal_title, start, end, Some(start))))
                }
                None => {
                    let Some((start, end)) = ev.rule_first_remaining(display_tz) else {
                        return Ok(None);
                    };
                    if let Some(ov) = ev.overrides.get(&start) {
                        let cal_title = self.calendar_title(&ov.calendar_id);
                        return Ok(ov.materialize(
                            &ev.id,
                            cal_title,
                            ev.recurrence.clone(),
                            start,
                            display_tz,
                        ));
                    }
                    let cal_title = self.calendar_title(&ev.calendar_id);
                    Ok(Some(ev.materialize(cal_title, start, end, Some(start))))
                }
            }
        } else {
            if occurrence_start.is_some() {
                return Ok(None);
            }
            let Some((start, end)) = ev.single_bounds(display_tz) else {
                return Ok(None);
            };
            let cal_title = self.calendar_title(&ev.calendar_id);
            Ok(Some(ev.materialize(cal_title, start, end, None)))
        }
    }

    fn create_event(
        &self,
        event: NewEvent,
        display_tz: &TimeZone,
    ) -> Result<EventOccurrence, StoreError> {
        let cal = self.ensure_writable_calendar(&event.calendar_id)?;

        let schedule = match event.timing {
            NewEventTiming::Timed { start, end } => {
                let duration = end.duration_since(start);
                if duration <= SignedDuration::ZERO {
                    return Err(StoreError::InvalidInput(
                        "event end must be after start".to_string(),
                    ));
                }
                EventSchedule::Timed {
                    dtstart: display_tz.to_datetime(start),
                    duration,
                    tz: display_tz.clone(),
                    tz_name: display_tz.iana_name().map(str::to_string),
                }
            }
            NewEventTiming::AllDay {
                start_date,
                day_count,
            } => {
                if day_count < 1 {
                    return Err(StoreError::InvalidInput(
                        "all-day event must span at least one day".to_string(),
                    ));
                }
                EventSchedule::AllDay {
                    start_date,
                    day_count,
                }
            }
        };

        let (rrule, recurrence) = match &event.recurrence {
            Some(raw) => {
                let (rule, text) = canonical_rrule(raw, &schedule, display_tz)?;
                (Some(rule), Some(text))
            }
            None => (None, None),
        };

        let mut state = self.lock_state()?;
        let id = format!("mem-{}", state.next_id);

        let stored = StoredEvent {
            id,
            calendar_id: cal.id.clone(),
            title: event.title,
            schedule,
            location: event.location,
            notes: event.notes,
            url: event.url,
            recurrence,
            rrule,
            alarms: normalize_alarms(event.alarms),
            attendees: vec![],
            organizer: None,
            availability: Availability::Busy,
            deleted_occurrences: BTreeSet::new(),
            overrides: BTreeMap::new(),
        };

        let occ = if stored.rrule.is_some() {
            let (start, end) = stored.rule_first(display_tz).ok_or_else(|| {
                StoreError::InvalidInput("recurrence rule produces no occurrences".to_string())
            })?;
            stored.materialize(cal.title.clone(), start, end, Some(start))
        } else {
            let (start, end) = stored.single_bounds(display_tz).ok_or_else(|| {
                StoreError::InvalidInput("cannot resolve event start/end bounds".to_string())
            })?;
            stored.materialize(cal.title.clone(), start, end, None)
        };

        state.next_id += 1;
        state.events.push(stored);
        Ok(occ)
    }

    fn update_event(
        &self,
        series_id: &str,
        occurrence_start: Option<Timestamp>,
        changes: EventChanges,
        span: WriteSpan,
        display_tz: &TimeZone,
    ) -> Result<EventOccurrence, StoreError> {
        if let Some(target_cal_id) = &changes.calendar_id {
            self.ensure_writable_calendar(target_cal_id)?;
        }

        let mut state = self.lock_state()?;
        let idx = state
            .events
            .iter()
            .position(|e| e.id == series_id)
            .ok_or_else(|| StoreError::NotFound(format!("event not found: {series_id}")))?;

        let source_cal_id = state.events[idx].calendar_id.clone();
        self.ensure_writable_calendar(&source_cal_id)?;

        // Non-recurring event: span is accepted and ignored.
        if state.events[idx].rrule.is_none() {
            if let Some(ts) = occurrence_start {
                return Err(StoreError::NotFound(format!(
                    "event not found: {series_id}@{ts}"
                )));
            }

            let new_schedule =
                apply_schedule_changes(&state.events[idx].schedule, &changes, display_tz)?;
            let new_recurrence = match &changes.recurrence {
                Some(Some(raw)) => Some(canonical_rrule(raw, &new_schedule, display_tz)?),
                Some(None) | None => None,
            };

            let mut candidate = state.events[idx].clone();
            if let Some(cal_id) = changes.calendar_id {
                candidate.calendar_id = cal_id;
            }
            if let Some(title) = changes.title {
                candidate.title = title;
            }
            candidate.schedule = new_schedule;
            if let Some(loc) = changes.location {
                candidate.location = loc;
            }
            if let Some(notes) = changes.notes {
                candidate.notes = notes;
            }
            if let Some(url) = changes.url {
                candidate.url = url;
            }
            if let Some(alarms) = changes.alarms {
                candidate.alarms = normalize_alarms(alarms);
            }
            if changes.recurrence.is_some() {
                let (rule, text) = new_recurrence.unzip();
                candidate.recurrence = text;
                candidate.rrule = rule;
            }

            let cal_title = self.calendar_title(&candidate.calendar_id);
            let occ = if candidate.rrule.is_some() {
                let (start, end) = candidate.rule_first(display_tz).ok_or_else(|| {
                    StoreError::InvalidInput("recurrence rule produces no occurrences".to_string())
                })?;
                candidate.materialize(cal_title, start, end, Some(start))
            } else {
                let (start, end) = candidate.single_bounds(display_tz).ok_or_else(|| {
                    StoreError::InvalidInput("cannot resolve event start/end bounds".to_string())
                })?;
                candidate.materialize(cal_title, start, end, None)
            };

            state.events[idx] = candidate;
            return Ok(occ);
        }

        // Recurring event.
        match span {
            WriteSpan::This => {
                if changes.recurrence.is_some() {
                    return Err(StoreError::InvalidInput(
                        "cannot change recurrence rule with `--span this`".to_string(),
                    ));
                }

                let target_ts =
                    state.events[idx].resolve_target_occurrence(occurrence_start, display_tz)?;

                let mut ov = match state.events[idx].overrides.get(&target_ts) {
                    Some(existing) => existing.clone(),
                    None => {
                        OccurrenceOverride::from_event_at(&state.events[idx], target_ts, display_tz)
                    }
                };

                self.ensure_writable_calendar(&ov.calendar_id)?;
                let new_schedule = apply_schedule_changes(&ov.schedule, &changes, display_tz)?;

                if let Some(cal_id) = changes.calendar_id {
                    ov.calendar_id = cal_id;
                }
                if let Some(title) = changes.title {
                    ov.title = title;
                }
                ov.schedule = new_schedule;
                if let Some(loc) = changes.location {
                    ov.location = loc;
                }
                if let Some(notes) = changes.notes {
                    ov.notes = notes;
                }
                if let Some(url) = changes.url {
                    ov.url = url;
                }
                if let Some(alarms) = changes.alarms {
                    ov.alarms = normalize_alarms(alarms);
                }

                let cal_title = self.calendar_title(&ov.calendar_id);
                let occ = ov
                    .materialize(
                        &state.events[idx].id,
                        cal_title,
                        state.events[idx].recurrence.clone(),
                        target_ts,
                        display_tz,
                    )
                    .ok_or_else(|| {
                        StoreError::InvalidInput("cannot resolve updated occurrence".to_string())
                    })?;

                state.events[idx].overrides.insert(target_ts, ov);
                Ok(occ)
            }
            WriteSpan::Future => {
                if matches!(changes.recurrence, Some(None)) {
                    return Err(StoreError::InvalidInput(
                        "`--no-repeat` requires `--span all`".to_string(),
                    ));
                }

                let target_ts =
                    state.events[idx].resolve_target_occurrence(occurrence_start, display_tz)?;
                let before_count = state.events[idx].rule_count_before(target_ts, display_tz);

                let base_at_target = state.events[idx]
                    .schedule
                    .shifted_to_occurrence(target_ts, display_tz);
                let old_wd = base_at_target.weekday_of(target_ts, display_tz);
                let new_schedule = apply_schedule_changes(&base_at_target, &changes, display_tz)?;
                let (new_first_ts, _) = new_schedule.bounds(display_tz).ok_or_else(|| {
                    StoreError::InvalidInput("cannot resolve updated start/end".to_string())
                })?;
                let new_wd = new_schedule.weekday_of(new_first_ts, display_tz);
                let wd_shift = (new_wd != old_wd).then_some((old_wd, new_wd));

                let orig_rule = state.events[idx]
                    .rrule
                    .as_ref()
                    .expect("checked recurring")
                    .clone();

                let (tail_rule, tail_rrule_str) = match &changes.recurrence {
                    Some(Some(raw)) => canonical_rrule(raw, &new_schedule, display_tz)?,
                    None => {
                        let mut rule = if let Some(total) = orig_rule.count {
                            let rem = total.saturating_sub(before_count);
                            if rem == 0 {
                                return Err(StoreError::InvalidInput(
                                    "no remaining occurrences for future span".to_string(),
                                ));
                            }
                            orig_rule.with_count(rem)
                        } else {
                            orig_rule.clone()
                        };
                        shift_single_byday(&mut rule, wd_shift);
                        let rule = fit_until(rule, &new_schedule, &base_at_target, display_tz)?;
                        let s = rule.to_rrule_string();
                        (rule, s)
                    }
                    Some(None) => unreachable!("handled above"),
                };

                if before_count == 0 {
                    let mut updated = state.events[idx].clone();
                    if let Some(cal_id) = changes.calendar_id {
                        updated.calendar_id = cal_id;
                    }
                    if let Some(title) = changes.title {
                        updated.title = title;
                    }
                    updated.schedule = new_schedule;
                    if let Some(loc) = changes.location {
                        updated.location = loc;
                    }
                    if let Some(notes) = changes.notes {
                        updated.notes = notes;
                    }
                    if let Some(url) = changes.url {
                        updated.url = url;
                    }
                    if let Some(alarms) = changes.alarms {
                        updated.alarms = normalize_alarms(alarms);
                    }
                    updated.recurrence = Some(tail_rrule_str);
                    updated.rrule = Some(tail_rule);
                    updated.deleted_occurrences.clear();
                    updated.overrides.clear();

                    let (start, end) = updated.rule_first(display_tz).ok_or_else(|| {
                        StoreError::InvalidInput(
                            "recurrence rule produces no occurrences".to_string(),
                        )
                    })?;
                    let cal_title = self.calendar_title(&updated.calendar_id);
                    let occ = updated.materialize(cal_title, start, end, Some(start));
                    state.events[idx] = updated;
                    return Ok(occ);
                }

                let new_id = format!("mem-{}", state.next_id);
                let orig = &state.events[idx];
                let tail = StoredEvent {
                    id: new_id,
                    calendar_id: changes
                        .calendar_id
                        .unwrap_or_else(|| orig.calendar_id.clone()),
                    title: changes.title.unwrap_or_else(|| orig.title.clone()),
                    schedule: new_schedule,
                    location: changes.location.unwrap_or_else(|| orig.location.clone()),
                    notes: changes.notes.unwrap_or_else(|| orig.notes.clone()),
                    url: changes.url.unwrap_or_else(|| orig.url.clone()),
                    recurrence: Some(tail_rrule_str),
                    rrule: Some(tail_rule),
                    alarms: changes
                        .alarms
                        .map(normalize_alarms)
                        .unwrap_or_else(|| orig.alarms.clone()),
                    attendees: orig.attendees.clone(),
                    organizer: orig.organizer.clone(),
                    availability: orig.availability,
                    deleted_occurrences: BTreeSet::new(),
                    overrides: BTreeMap::new(),
                };

                let (start, end) = tail.rule_first(display_tz).ok_or_else(|| {
                    StoreError::InvalidInput("recurrence rule produces no occurrences".to_string())
                })?;
                let cal_title = self.calendar_title(&tail.calendar_id);
                let occ = tail.materialize(cal_title, start, end, Some(start));

                // Truncate the original series strictly before target_ts.
                state.events[idx].truncate_before(target_ts, display_tz)?;
                state.next_id += 1;
                state.events.push(tail);
                Ok(occ)
            }
            WriteSpan::All => {
                let ref_start = match occurrence_start {
                    Some(ts) => {
                        if !state.events[idx].occurrence_exists(ts, display_tz) {
                            return Err(StoreError::NotFound(format!(
                                "event not found: {series_id}@{ts}"
                            )));
                        }
                        if let Some(ov) = state.events[idx].overrides.get(&ts) {
                            ov.schedule.bounds(display_tz).map(|(s, _)| s).unwrap_or(ts)
                        } else {
                            ts
                        }
                    }
                    None => state.events[idx]
                        .rule_first(display_tz)
                        .map(|(s, _)| s)
                        .ok_or_else(|| {
                            StoreError::NotFound(format!("event not found: {series_id}"))
                        })?,
                };

                let (new_schedule, wd_shift) = apply_master_schedule_delta(
                    &state.events[idx].schedule,
                    ref_start,
                    &changes,
                    display_tz,
                )?;

                let schedule_changed = changes.all_day.is_some()
                    || changes.start.is_some()
                    || changes.end.is_some()
                    || changes.duration.is_some()
                    || changes.start_date.is_some()
                    || changes.end_date.is_some();

                let mut candidate = state.events[idx].clone();
                if let Some(cal_id) = &changes.calendar_id {
                    candidate.calendar_id = cal_id.clone();
                }
                if let Some(title) = &changes.title {
                    candidate.title = title.clone();
                }
                candidate.schedule = new_schedule;
                if let Some(loc) = &changes.location {
                    candidate.location = loc.clone();
                }
                if let Some(notes) = &changes.notes {
                    candidate.notes = notes.clone();
                }
                if let Some(url) = &changes.url {
                    candidate.url = url.clone();
                }
                if let Some(alarms) = &changes.alarms {
                    candidate.alarms = normalize_alarms(alarms.clone());
                }

                match &changes.recurrence {
                    Some(None) => {
                        // Turn the series into a single event at the first occurrence.
                        if let Some((first_start, _)) = candidate.rule_first(display_tz) {
                            candidate.schedule = candidate
                                .schedule
                                .shifted_to_occurrence(first_start, display_tz);
                        }
                        candidate.recurrence = None;
                        candidate.rrule = None;
                        candidate.deleted_occurrences.clear();
                        candidate.overrides.clear();
                    }
                    Some(Some(raw)) => {
                        let (parsed, text) = canonical_rrule(raw, &candidate.schedule, display_tz)?;
                        candidate.recurrence = Some(text);
                        candidate.rrule = Some(parsed);
                        candidate.deleted_occurrences.clear();
                        candidate.overrides.clear();
                    }
                    None => {
                        if let Some(rule) = candidate.rrule.clone() {
                            let mut kept = fit_until(
                                rule.clone(),
                                &candidate.schedule,
                                &state.events[idx].schedule,
                                display_tz,
                            )?;
                            shift_single_byday(&mut kept, wd_shift);
                            if kept != rule {
                                candidate.recurrence = Some(kept.to_rrule_string());
                                candidate.rrule = Some(kept);
                            }
                        }
                        if schedule_changed {
                            candidate.deleted_occurrences.clear();
                            candidate.overrides.clear();
                        } else {
                            for ov in candidate.overrides.values_mut() {
                                if let Some(cal_id) = &changes.calendar_id {
                                    ov.calendar_id = cal_id.clone();
                                }
                                if let Some(title) = &changes.title {
                                    ov.title = title.clone();
                                }
                                if let Some(loc) = &changes.location {
                                    ov.location = loc.clone();
                                }
                                if let Some(notes) = &changes.notes {
                                    ov.notes = notes.clone();
                                }
                                if let Some(url) = &changes.url {
                                    ov.url = url.clone();
                                }
                                if let Some(alarms) = &changes.alarms {
                                    ov.alarms = normalize_alarms(alarms.clone());
                                }
                            }
                        }
                    }
                }

                let cal_title = self.calendar_title(&candidate.calendar_id);
                let occ = if candidate.rrule.is_some() {
                    let target_for_return = if occurrence_start.is_some() {
                        changes.start.or(occurrence_start)
                    } else {
                        None
                    };
                    let pair = match target_for_return {
                        Some(ts) => candidate
                            .rule_find(ts, display_tz)
                            .or_else(|| candidate.rule_first_remaining(display_tz)),
                        None => candidate.rule_first_remaining(display_tz),
                    };
                    let (start, end) = pair.ok_or_else(|| {
                        StoreError::InvalidInput(
                            "recurrence rule produces no occurrences".to_string(),
                        )
                    })?;
                    candidate.materialize(cal_title, start, end, Some(start))
                } else {
                    let (start, end) = candidate.single_bounds(display_tz).ok_or_else(|| {
                        StoreError::InvalidInput(
                            "cannot resolve event start/end bounds".to_string(),
                        )
                    })?;
                    candidate.materialize(cal_title, start, end, None)
                };

                state.events[idx] = candidate;
                Ok(occ)
            }
        }
    }

    fn delete_event(
        &self,
        series_id: &str,
        occurrence_start: Option<Timestamp>,
        span: WriteSpan,
        display_tz: &TimeZone,
    ) -> Result<(), StoreError> {
        let mut state = self.lock_state()?;
        let idx = state
            .events
            .iter()
            .position(|e| e.id == series_id)
            .ok_or_else(|| StoreError::NotFound(format!("event not found: {series_id}")))?;

        let source_cal_id = state.events[idx].calendar_id.clone();
        self.ensure_writable_calendar(&source_cal_id)?;

        // Non-recurring event: span is accepted and ignored.
        if state.events[idx].rrule.is_none() {
            if let Some(ts) = occurrence_start {
                return Err(StoreError::NotFound(format!(
                    "event not found: {series_id}@{ts}"
                )));
            }
            state.events.remove(idx);
            return Ok(());
        }

        // Recurring event.
        match span {
            WriteSpan::This => {
                let target_ts =
                    state.events[idx].resolve_target_occurrence(occurrence_start, display_tz)?;
                if let Some(ov) = state.events[idx].overrides.get(&target_ts) {
                    self.ensure_writable_calendar(&ov.calendar_id)?;
                }
                state.events[idx].overrides.remove(&target_ts);
                state.events[idx].deleted_occurrences.insert(target_ts);
                Ok(())
            }
            WriteSpan::Future => {
                let target_ts =
                    state.events[idx].resolve_target_occurrence(occurrence_start, display_tz)?;
                let before_count = state.events[idx].rule_count_before(target_ts, display_tz);
                if before_count == 0 {
                    state.events.remove(idx);
                } else {
                    state.events[idx].truncate_before(target_ts, display_tz)?;
                }
                Ok(())
            }
            WriteSpan::All => {
                if let Some(ts) = occurrence_start
                    && !state.events[idx].occurrence_exists(ts, display_tz)
                {
                    return Err(StoreError::NotFound(format!(
                        "event not found: {series_id}@{ts}"
                    )));
                }
                state.events.remove(idx);
                Ok(())
            }
        }
    }

    fn calendar_sources(&self) -> Result<Vec<SourceInfo>, StoreError> {
        Ok(simulated_sources(&*self.lock_calendars()?))
    }

    fn create_calendar(&self, title: &str, source: Option<&str>) -> Result<Calendar, StoreError> {
        let mut guard = self.lock_calendars()?;
        let mut sources = simulated_sources(&guard);
        let picked = sources.swap_remove(pick_test_calendar_source(&sources, source)?);

        let id = format!("mem-cal-{}", guard.next_id);
        guard.next_id += 1;
        let cal = Calendar {
            id,
            title: title.to_string(),
            source: picked.title,
            source_type: picked.source_type,
            color: "#007AFF".to_string(),
            writable: true,
            default: false,
        };
        guard.calendars.push(cal.clone());
        Ok(cal)
    }

    fn delete_calendar(&self, id: &str) -> Result<(), StoreError> {
        // Lock `state` before `calendars` to match the global lock order.
        let mut state = self.lock_state()?;
        let mut guard = self.lock_calendars()?;
        let Some(pos) = guard.calendars.iter().position(|c| c.id == id) else {
            return Err(StoreError::NotFound(format!("calendar not found: {id}")));
        };
        guard.calendars.remove(pos);
        state.events.retain(|ev| ev.calendar_id != id);
        for ev in &mut state.events {
            ev.overrides.retain(|_, ov| ov.calendar_id != id);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(title: &str, source_type: &str) -> SourceInfo {
        SourceInfo {
            title: title.to_string(),
            source_type: source_type.to_string(),
        }
    }

    fn err_message(err: StoreError) -> String {
        match err {
            StoreError::InvalidInput(msg) => msg,
            other => panic!("expected StoreError::InvalidInput, got {other:?}"),
        }
    }

    #[test]
    fn test_calendar_source_defaults_to_local() {
        let sources = [
            src("iCloud", "caldav"),
            src("On My Mac", "local"),
            src("Other", "birthdays"),
        ];
        assert_eq!(pick_test_calendar_source(&sources, None).unwrap(), 1);
    }

    #[test]
    fn test_calendar_source_never_falls_back_to_a_synced_source() {
        let sources = [
            src("iCloud", "caldav"),
            src("Work", "exchange"),
            src("Subscribed Calendars", "subscribed"),
        ];
        let msg = err_message(pick_test_calendar_source(&sources, None).unwrap_err());
        assert!(msg.contains("no local calendar source"), "{msg}");
        assert!(msg.contains("`source`"), "missing opt-in hint: {msg}");
        assert!(
            msg.contains("iCloud (caldav)"),
            "missing source list: {msg}"
        );
        assert!(
            msg.contains("Work (exchange)"),
            "missing source list: {msg}"
        );
    }

    #[test]
    fn test_calendar_source_honours_an_explicitly_named_source() {
        let sources = [src("On My Mac", "local"), src("iCloud", "caldav")];
        assert_eq!(
            pick_test_calendar_source(&sources, Some("iCloud")).unwrap(),
            1
        );
    }

    #[test]
    fn test_calendar_source_rejects_unknown_or_read_only_named_sources() {
        let sources = [
            src("iCloud", "caldav"),
            src("Subscribed Calendars", "subscribed"),
            src("Other", "birthdays"),
        ];
        let msg = err_message(pick_test_calendar_source(&sources, Some("Nope")).unwrap_err());
        assert!(msg.contains("`Nope`"), "{msg}");
        assert!(
            msg.contains("iCloud (caldav)"),
            "missing source list: {msg}"
        );

        for read_only in ["Subscribed Calendars", "Other"] {
            let msg =
                err_message(pick_test_calendar_source(&sources, Some(read_only)).unwrap_err());
            assert!(msg.contains(read_only), "{msg}");
        }
    }
}
