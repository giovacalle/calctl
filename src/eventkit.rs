use std::collections::HashSet;

use block2::RcBlock;
use jiff::civil::{Date, Time, Weekday};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Span, Timestamp};
use objc2::AnyThread;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::Bool;
use objc2_core_graphics::{CGColor, CGColorRenderingIntent, CGColorSpace, kCGColorSpaceSRGB};
use objc2_event_kit::{
    EKAlarm, EKAuthorizationStatus, EKCalendar, EKEntityType, EKEvent, EKEventAvailability,
    EKEventStore, EKParticipant, EKParticipantStatus, EKRecurrenceDayOfWeek, EKRecurrenceEnd,
    EKRecurrenceFrequency, EKRecurrenceRule, EKSourceType, EKSpan, EKWeekday,
};
use objc2_foundation::{
    NSArray, NSDate, NSError, NSInteger, NSNumber, NSString, NSTimeZone, NSURL,
};

use crate::dates::date_midnight_in_tz;
use crate::protocol::ErrorBody;
use crate::rrule::{Freq, RRule, Until};
use crate::store::{
    Attendee, Availability, Calendar, CalendarStore, EventChanges, EventOccurrence, NewEvent,
    NewEventTiming, Organizer, StoreError, WriteSpan,
};

const PERMISSION_DENIED_MSG: &str = "Calendar full access is not granted. Run `calctl daemon install` and click Allow on the Mac's screen, or enable calctl in System Settings > Privacy & Security > Calendars.";
const TEST_CALENDAR_PREFIX: &str = "calctl-test-";
const MAX_PREDICATE_WINDOW_SECS: i64 = 365 * 86_400;

pub struct EventKitStore;

impl EventKitStore {
    pub fn new() -> Self {
        Self
    }

    fn auth_status() -> EKAuthorizationStatus {
        unsafe { EKEventStore::authorizationStatusForEntityType(EKEntityType::Event) }
    }

    fn check_permission() -> Result<(), StoreError> {
        if Self::auth_status() != EKAuthorizationStatus::FullAccess {
            return Err(StoreError::PermissionDenied(
                PERMISSION_DENIED_MSG.to_string(),
            ));
        }
        Ok(())
    }
}

pub fn request_access_if_not_determined() -> Option<Retained<EKEventStore>> {
    let status = EventKitStore::auth_status();
    if status != EKAuthorizationStatus::NotDetermined {
        return None;
    }

    // Create and return the store so the caller keeps it alive on the main
    // thread while the run loop pumps and the consent completion fires.
    let store = unsafe { EKEventStore::new() };
    let block = RcBlock::new(|_granted: Bool, _error: *mut NSError| {});
    unsafe {
        store.requestFullAccessToEventsWithCompletion(RcBlock::as_ptr(&block));
    }
    Some(store)
}

fn map_source_type(source_type: EKSourceType) -> &'static str {
    match source_type {
        EKSourceType::Local => "local",
        EKSourceType::Exchange => "exchange",
        EKSourceType::CalDAV => "caldav",
        EKSourceType::MobileMe => "mobileme",
        EKSourceType::Subscribed => "subscribed",
        EKSourceType::Birthdays => "birthdays",
        _ => "unknown",
    }
}

fn rgb_to_hex(r: f64, g: f64, b: f64) -> String {
    let to_u8 = |c: f64| -> u8 { (c.clamp(0.0, 1.0) * 255.0).round() as u8 };
    format!("#{:02X}{:02X}{:02X}", to_u8(r), to_u8(g), to_u8(b))
}

fn cg_color_to_hex(color: Option<&CGColor>) -> String {
    let Some(color) = color else {
        return "#000000".to_string();
    };

    let srgb = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }));
    let converted = unsafe {
        CGColor::new_copy_by_matching_to_color_space(
            srgb.as_deref(),
            CGColorRenderingIntent::RenderingIntentDefault,
            Some(color),
            None,
        )
    };
    let effective = converted.as_deref().unwrap_or(color);

    let count = CGColor::number_of_components(Some(effective));
    let components = CGColor::components(Some(effective));
    if components.is_null() {
        return "#000000".to_string();
    }

    if count >= 3 {
        let (r, g, b) = unsafe { (*components, *components.add(1), *components.add(2)) };
        rgb_to_hex(r, g, b)
    } else if count >= 1 {
        let gray = unsafe { *components };
        rgb_to_hex(gray, gray, gray)
    } else {
        "#000000".to_string()
    }
}

fn ns_error_to_store_error(context: &str, err: &NSError) -> StoreError {
    StoreError::Calendar(format!("{context}: {}", err.localizedDescription()))
}

fn timestamp_to_nsdate(ts: Timestamp) -> Retained<NSDate> {
    NSDate::dateWithTimeIntervalSince1970(ts.as_second() as f64)
}

fn nsdate_to_timestamp(date: &NSDate) -> Result<Timestamp, StoreError> {
    let secs = date.timeIntervalSince1970().round() as i64;
    Timestamp::from_second(secs)
        .map_err(|e| StoreError::Calendar(format!("invalid EventKit date ({secs}): {e}")))
}

fn normalize_all_day_bounds(
    raw_start: Timestamp,
    raw_end: Timestamp,
    display_tz: &TimeZone,
) -> Result<(Timestamp, Timestamp), StoreError> {
    let start_date = display_tz.to_datetime(raw_start).date();
    let end_dt = display_tz.to_datetime(raw_end);
    let end_date = if end_dt.time() == Time::MIN && end_dt.date() > start_date {
        end_dt.date()
    } else {
        let inclusive_last = end_dt.date().max(start_date);
        inclusive_last
            .tomorrow()
            .map_err(|e| StoreError::Calendar(format!("all-day end date overflow: {e}")))?
    };

    let start = date_midnight_in_tz(start_date, display_tz).map_err(StoreError::Calendar)?;
    let end = date_midnight_in_tz(end_date, display_tz).map_err(StoreError::Calendar)?;
    Ok((start, end))
}

fn map_calendar(cal: &EKCalendar, default_id: Option<&str>) -> Calendar {
    let id = unsafe { cal.calendarIdentifier() }.to_string();
    let title = unsafe { cal.title() }.to_string();
    let (source, source_type) = match unsafe { cal.source() } {
        Some(src) => (
            unsafe { src.title() }.to_string(),
            map_source_type(unsafe { src.sourceType() }).to_string(),
        ),
        None => (String::new(), "unknown".to_string()),
    };
    let color = cg_color_to_hex(unsafe { cal.CGColor() }.as_deref());
    let writable = unsafe { cal.allowsContentModifications() };
    let default = default_id == Some(id.as_str());

    Calendar {
        id,
        title,
        source,
        source_type,
        color,
        writable,
        default,
    }
}

fn extract_mailto(raw_url: &str) -> Option<String> {
    if raw_url.len() >= 7 && raw_url[..7].eq_ignore_ascii_case("mailto:") {
        let addr = raw_url[7..].trim();
        (!addr.is_empty()).then(|| addr.to_string())
    } else {
        None
    }
}

fn participant_email(p: &EKParticipant) -> Option<String> {
    let url = unsafe { p.URL() };
    let abs = url.absoluteString()?;
    extract_mailto(&abs.to_string())
}

fn map_participant_status(status: EKParticipantStatus) -> &'static str {
    match status {
        EKParticipantStatus::Accepted => "accepted",
        EKParticipantStatus::Tentative => "tentative",
        EKParticipantStatus::Pending => "pending",
        EKParticipantStatus::Declined => "declined",
        EKParticipantStatus::Delegated => "delegated",
        EKParticipantStatus::Completed => "completed",
        EKParticipantStatus::InProcess => "in_process",
        _ => "unknown",
    }
}

fn map_availability(avail: EKEventAvailability) -> Availability {
    match avail {
        EKEventAvailability::Busy => Availability::Busy,
        EKEventAvailability::Free => Availability::Free,
        EKEventAvailability::Tentative => Availability::Tentative,
        EKEventAvailability::Unavailable => Availability::Unavailable,
        _ => Availability::Busy,
    }
}

fn weekday_to_ek(wd: Weekday) -> EKWeekday {
    match wd {
        Weekday::Sunday => EKWeekday::Sunday,
        Weekday::Monday => EKWeekday::Monday,
        Weekday::Tuesday => EKWeekday::Tuesday,
        Weekday::Wednesday => EKWeekday::Wednesday,
        Weekday::Thursday => EKWeekday::Thursday,
        Weekday::Friday => EKWeekday::Friday,
        Weekday::Saturday => EKWeekday::Saturday,
    }
}

fn ek_to_weekday(wd: EKWeekday) -> Option<Weekday> {
    match wd {
        EKWeekday::Sunday => Some(Weekday::Sunday),
        EKWeekday::Monday => Some(Weekday::Monday),
        EKWeekday::Tuesday => Some(Weekday::Tuesday),
        EKWeekday::Wednesday => Some(Weekday::Wednesday),
        EKWeekday::Thursday => Some(Weekday::Thursday),
        EKWeekday::Friday => Some(Weekday::Friday),
        EKWeekday::Saturday => Some(Weekday::Saturday),
        _ => None,
    }
}

fn rrule_to_ek_rule(
    rrule: &RRule,
    display_tz: &TimeZone,
) -> Result<Retained<EKRecurrenceRule>, StoreError> {
    let freq = match rrule.freq {
        Freq::Daily => EKRecurrenceFrequency::Daily,
        Freq::Weekly => EKRecurrenceFrequency::Weekly,
        Freq::Monthly => EKRecurrenceFrequency::Monthly,
        Freq::Yearly => EKRecurrenceFrequency::Yearly,
    };

    let interval = NSInteger::try_from(rrule.interval).map_err(|_| {
        StoreError::InvalidInput(format!("RRULE interval out of range: {}", rrule.interval))
    })?;

    let days_of_week: Option<Retained<NSArray<EKRecurrenceDayOfWeek>>> =
        rrule.by_day.as_ref().map(|days| {
            let items: Vec<Retained<EKRecurrenceDayOfWeek>> = days
                .iter()
                .map(|&wd| unsafe { EKRecurrenceDayOfWeek::dayOfWeek(weekday_to_ek(wd)) })
                .collect();
            NSArray::from_retained_slice(&items)
        });

    let days_of_month: Option<Retained<NSArray<NSNumber>>> =
        rrule.by_monthday.as_ref().map(|mdays| {
            let items: Vec<Retained<NSNumber>> = mdays
                .iter()
                .map(|&d| NSNumber::numberWithInteger(NSInteger::from(d)))
                .collect();
            NSArray::from_retained_slice(&items)
        });

    let end: Option<Retained<EKRecurrenceEnd>> = if let Some(count) = rrule.count {
        Some(unsafe { EKRecurrenceEnd::recurrenceEndWithOccurrenceCount(count) })
    } else if let Some(until) = rrule.until {
        let end_ts = match until {
            Until::Timestamp(ts) => ts,
            Until::Date(d) => display_tz.to_timestamp(d.at(23, 59, 59, 0)).map_err(|e| {
                StoreError::InvalidInput(format!("cannot resolve UNTIL date {d}: {e}"))
            })?,
        };
        let ns_end = timestamp_to_nsdate(end_ts);
        Some(unsafe { EKRecurrenceEnd::recurrenceEndWithEndDate(&ns_end) })
    } else {
        None
    };

    let rule = unsafe {
        EKRecurrenceRule::initRecurrenceWithFrequency_interval_daysOfTheWeek_daysOfTheMonth_monthsOfTheYear_weeksOfTheYear_daysOfTheYear_setPositions_end(
            EKRecurrenceRule::alloc(),
            freq,
            interval,
            days_of_week.as_deref(),
            days_of_month.as_deref(),
            None,
            None,
            None,
            None,
            end.as_deref(),
        )
    };
    Ok(rule)
}

fn ek_rule_to_rrule_string(
    rule: &EKRecurrenceRule,
    all_day: bool,
    display_tz: &TimeZone,
) -> Option<String> {
    let freq = match unsafe { rule.frequency() } {
        EKRecurrenceFrequency::Daily => Freq::Daily,
        EKRecurrenceFrequency::Weekly => Freq::Weekly,
        EKRecurrenceFrequency::Monthly => Freq::Monthly,
        EKRecurrenceFrequency::Yearly => Freq::Yearly,
        _ => return None,
    };

    let interval = u32::try_from(unsafe { rule.interval() }.max(1)).unwrap_or(1);

    let by_day = unsafe { rule.daysOfTheWeek() }.and_then(|arr| {
        let mut days = Vec::new();
        for item in arr.to_vec() {
            if let Some(wd) = ek_to_weekday(unsafe { item.dayOfTheWeek() })
                && !days.contains(&wd)
            {
                days.push(wd);
            }
        }
        if days.is_empty() {
            None
        } else {
            days.sort_by_key(|wd| wd.to_monday_zero_offset());
            Some(days)
        }
    });

    let by_monthday = unsafe { rule.daysOfTheMonth() }.and_then(|arr| {
        let mut mdays = Vec::new();
        for num in arr.to_vec() {
            let val = num.integerValue();
            if let Ok(d) = i8::try_from(val)
                && d != 0
                && (-31..=31).contains(&d)
                && !mdays.contains(&d)
            {
                mdays.push(d);
            }
        }
        (!mdays.is_empty()).then_some(mdays)
    });

    let (count, until) = match unsafe { rule.recurrenceEnd() } {
        Some(end) => {
            let occ_count = unsafe { end.occurrenceCount() };
            if occ_count > 0 {
                (Some(occ_count), None)
            } else if let Some(end_date) = unsafe { end.endDate() } {
                let ts = nsdate_to_timestamp(&end_date).ok()?;
                if all_day {
                    (None, Some(Until::Date(display_tz.to_datetime(ts).date())))
                } else {
                    (None, Some(Until::Timestamp(ts)))
                }
            } else {
                (None, None)
            }
        }
        None => (None, None),
    };

    Some(
        RRule {
            freq,
            interval,
            count,
            until,
            by_day,
            by_monthday,
        }
        .to_rrule_string(),
    )
}

fn ek_event_occurrence_start(
    ev: &EKEvent,
    all_day: bool,
    display_tz: &TimeZone,
) -> Result<Option<Timestamp>, StoreError> {
    let is_recurring = unsafe { ev.hasRecurrenceRules() } || unsafe { ev.isDetached() };
    if !is_recurring {
        return Ok(None);
    }
    let occ_ns = unsafe { ev.occurrenceDate() }.unwrap_or_else(|| unsafe { ev.startDate() });
    let raw_occ = nsdate_to_timestamp(&occ_ns)?;
    if all_day {
        let d = display_tz.to_datetime(raw_occ).date();
        let midnight = date_midnight_in_tz(d, display_tz).map_err(StoreError::Calendar)?;
        Ok(Some(midnight))
    } else {
        Ok(Some(raw_occ))
    }
}

fn strip_detached_rid(raw_id: &str) -> &str {
    if let Some((base, rid)) = raw_id.rsplit_once("/RID=")
        && !base.is_empty()
        && !rid.is_empty()
        && rid
            .strip_prefix('-')
            .unwrap_or(rid)
            .bytes()
            .all(|b| b.is_ascii_digit())
    {
        base
    } else {
        raw_id
    }
}

fn ek_event_series_id(ev: &EKEvent) -> Option<String> {
    let raw = unsafe { ev.eventIdentifier() }?.to_string();
    if unsafe { ev.isDetached() } {
        Some(strip_detached_rid(&raw).to_string())
    } else {
        Some(raw)
    }
}

fn ek_event_matches_series(ev: &EKEvent, series_id: &str) -> bool {
    let Some(raw) = (unsafe { ev.eventIdentifier() }).map(|s| s.to_string()) else {
        return false;
    };
    if raw == series_id {
        return true;
    }
    let is_detached = unsafe { ev.isDetached() };
    is_detached && strip_detached_rid(&raw) == series_id
}

fn ek_event_to_occurrence(
    store: &EKEventStore,
    ev: &EKEvent,
    display_tz: &TimeZone,
) -> Result<EventOccurrence, StoreError> {
    let series_id = ek_event_series_id(ev)
        .ok_or_else(|| StoreError::Calendar("EventKit event has no eventIdentifier".to_string()))?;

    let all_day = unsafe { ev.isAllDay() };
    let occurrence_start = ek_event_occurrence_start(ev, all_day, display_tz)?;

    let (calendar_id, calendar_title) = match unsafe { ev.calendar() } {
        Some(cal) => (
            unsafe { cal.calendarIdentifier() }.to_string(),
            unsafe { cal.title() }.to_string(),
        ),
        None => (String::new(), String::new()),
    };

    let title = unsafe { ev.title() }.to_string();
    let start_ns = unsafe { ev.startDate() };
    let end_ns = unsafe { ev.endDate() };
    let raw_start = nsdate_to_timestamp(&start_ns)?;
    let raw_end = nsdate_to_timestamp(&end_ns)?;

    let (start, end, timezone) = if all_day {
        let (s, e) = normalize_all_day_bounds(raw_start, raw_end, display_tz)?;
        (s, e, None)
    } else {
        let tz_name = unsafe { ev.timeZone() }.map(|tz| tz.name().to_string());
        (raw_start, raw_end, tz_name)
    };

    let location = unsafe { ev.location() }
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty());
    let notes = unsafe { ev.notes() }
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty());
    let url = unsafe { ev.URL() }
        .and_then(|u| u.absoluteString())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty());

    let mut recurrence = unsafe { ev.recurrenceRules() }.and_then(|rules| {
        rules
            .to_vec()
            .into_iter()
            .next()
            .and_then(|rule| ek_rule_to_rrule_string(&rule, all_day, display_tz))
    });
    if recurrence.is_none() && unsafe { ev.isDetached() } {
        let ns_id = NSString::from_str(&series_id);
        if let Some(master) = unsafe { store.eventWithIdentifier(&ns_id) } {
            recurrence = unsafe { master.recurrenceRules() }.and_then(|rules| {
                rules
                    .to_vec()
                    .into_iter()
                    .next()
                    .and_then(|rule| ek_rule_to_rrule_string(&rule, all_day, display_tz))
            });
        }
    }

    let mut alarms = Vec::new();
    if let Some(ek_alarms) = unsafe { ev.alarms() } {
        for alarm in ek_alarms.to_vec() {
            if unsafe { alarm.absoluteDate() }.is_some() {
                continue;
            }
            let offset_secs = unsafe { alarm.relativeOffset() };
            let minutes = (-offset_secs / 60.0).round() as i64;
            alarms.push(minutes);
        }
    }
    // EventKit stores alarms in an unordered set (Core Data / NSSet), so consecutive
    // reads of the same event can return alarms in different orders. Sort canonically
    // so read-back output is deterministic.
    alarms.sort_unstable();

    let mut attendees = Vec::new();
    if let Some(ek_attendees) = unsafe { ev.attendees() } {
        for att in ek_attendees.to_vec() {
            let name = unsafe { att.name() }
                .map(|s| s.to_string())
                .filter(|s| !s.is_empty());
            let email = participant_email(&att);
            let status = map_participant_status(unsafe { att.participantStatus() }).to_string();
            attendees.push(Attendee {
                name,
                email,
                status,
            });
        }
    }

    let organizer = unsafe { ev.organizer() }.map(|org| Organizer {
        name: unsafe { org.name() }
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty()),
        email: participant_email(&org),
    });

    let availability = map_availability(unsafe { ev.availability() });

    Ok(EventOccurrence {
        series_id,
        occurrence_start,
        calendar_id,
        calendar_title,
        title,
        start,
        end,
        all_day,
        timezone,
        location,
        notes,
        url,
        recurrence,
        alarms,
        attendees,
        organizer,
        availability,
    })
}

fn query_ek_events_windowed(
    store: &EKEventStore,
    from: Timestamp,
    to: Timestamp,
    calendars: Option<&NSArray<EKCalendar>>,
) -> Vec<Retained<EKEvent>> {
    let mut all = Vec::new();
    let mut cursor = from;
    while cursor < to {
        let window_end = cursor
            .checked_add(SignedDuration::from_secs(MAX_PREDICATE_WINDOW_SECS))
            .map_or(to, |w| w.min(to));
        let ns_start = timestamp_to_nsdate(cursor);
        let ns_end = timestamp_to_nsdate(window_end);
        let pred = unsafe {
            store.predicateForEventsWithStartDate_endDate_calendars(&ns_start, &ns_end, calendars)
        };
        let matches = unsafe { store.eventsMatchingPredicate(&pred) };
        all.extend(matches.to_vec());
        if window_end <= cursor {
            break;
        }
        cursor = window_end;
    }
    all
}

fn find_ek_occurrence_in_window(
    store: &EKEventStore,
    series_id: &str,
    target: Timestamp,
    window_days: i64,
    display_tz: &TimeZone,
) -> Result<Option<Retained<EKEvent>>, StoreError> {
    let delta = SignedDuration::from_secs(window_days * 86_400);
    let from = target.checked_sub(delta).unwrap_or(Timestamp::MIN);
    let to = target.checked_add(delta).unwrap_or(Timestamp::MAX);

    for ev in query_ek_events_windowed(store, from, to, None) {
        if !ek_event_matches_series(&ev, series_id) {
            continue;
        }
        let all_day = unsafe { ev.isAllDay() };
        if ek_event_occurrence_start(&ev, all_day, display_tz)? == Some(target) {
            return Ok(Some(ev));
        }
    }
    Ok(None)
}

fn find_ek_occurrence(
    store: &EKEventStore,
    series_id: &str,
    target: Timestamp,
    display_tz: &TimeZone,
) -> Result<Option<Retained<EKEvent>>, StoreError> {
    if let Some(ev) = find_ek_occurrence_in_window(store, series_id, target, 1, display_tz)? {
        return Ok(Some(ev));
    }
    find_ek_occurrence_in_window(store, series_id, target, 366, display_tz)
}

fn find_first_remaining_ek_occurrence(
    store: &EKEventStore,
    series_id: &str,
    master: &EKEvent,
    display_tz: &TimeZone,
) -> Result<Option<Retained<EKEvent>>, StoreError> {
    let anchor_ns =
        unsafe { master.occurrenceDate() }.unwrap_or_else(|| unsafe { master.startDate() });
    let anchor = nsdate_to_timestamp(&anchor_ns)?;
    let search_start = anchor
        .checked_sub(SignedDuration::from_secs(86_400))
        .unwrap_or(anchor);
    for years in [1_i64, 4_i64] {
        let search_end = anchor
            .checked_add(SignedDuration::from_secs(years * 366 * 86_400))
            .unwrap_or(Timestamp::MAX);
        let mut best: Option<(Option<Timestamp>, Retained<EKEvent>)> = None;
        for ev in query_ek_events_windowed(store, search_start, search_end, None) {
            if !ek_event_matches_series(&ev, series_id) {
                continue;
            }
            let all_day = unsafe { ev.isAllDay() };
            let occ_start = ek_event_occurrence_start(&ev, all_day, display_tz)?;
            let is_earlier = match &best {
                None => true,
                Some((prev_start, _)) => occ_start < *prev_start,
            };
            if is_earlier {
                best = Some((occ_start, ev));
            }
        }
        if let Some((_, ev)) = best {
            return Ok(Some(ev));
        }
    }
    Ok(None)
}

enum EkSchedule {
    Timed {
        start: Timestamp,
        duration: SignedDuration,
        tz: TimeZone,
        has_explicit_tz: bool,
    },
    AllDay {
        start_date: Date,
        day_count: i64,
    },
}

impl EkSchedule {
    fn start_timestamp(&self, display_tz: &TimeZone) -> Result<Timestamp, StoreError> {
        match self {
            EkSchedule::Timed { start, .. } => Ok(*start),
            EkSchedule::AllDay { start_date, .. } => {
                date_midnight_in_tz(*start_date, display_tz).map_err(StoreError::InvalidInput)
            }
        }
    }

    fn weekday(&self, display_tz: &TimeZone) -> Weekday {
        match self {
            EkSchedule::Timed { start, tz, .. } => tz.to_datetime(*start).weekday(),
            EkSchedule::AllDay { start_date, .. } => {
                let _ = display_tz;
                start_date.weekday()
            }
        }
    }
}

fn read_ek_schedule(ev: &EKEvent, display_tz: &TimeZone) -> Result<EkSchedule, StoreError> {
    let all_day = unsafe { ev.isAllDay() };
    let start_ns = unsafe { ev.startDate() };
    let end_ns = unsafe { ev.endDate() };
    let raw_start = nsdate_to_timestamp(&start_ns)?;
    let raw_end = nsdate_to_timestamp(&end_ns)?;
    if all_day {
        let (norm_start, norm_end) = normalize_all_day_bounds(raw_start, raw_end, display_tz)?;
        let start_date = display_tz.to_datetime(norm_start).date();
        let end_date_excl = display_tz.to_datetime(norm_end).date();
        let span = start_date
            .until(end_date_excl)
            .map_err(|e| StoreError::Calendar(format!("invalid all-day span: {e}")))?;
        let day_count = i64::from(span.get_days()).max(1);
        Ok(EkSchedule::AllDay {
            start_date,
            day_count,
        })
    } else {
        let duration = raw_end.duration_since(raw_start);
        let (tz, has_explicit_tz) = match unsafe { ev.timeZone() } {
            Some(ns_tz) => (
                TimeZone::get(&ns_tz.name().to_string()).unwrap_or_else(|_| display_tz.clone()),
                true,
            ),
            None => (display_tz.clone(), false),
        };
        Ok(EkSchedule::Timed {
            start: raw_start,
            duration,
            tz,
            has_explicit_tz,
        })
    }
}

fn apply_ek_schedule_changes(
    current: &EkSchedule,
    changes: &EventChanges,
    display_tz: &TimeZone,
) -> Result<EkSchedule, StoreError> {
    let want_all_day = changes
        .all_day
        .unwrap_or(matches!(current, EkSchedule::AllDay { .. }));

    if want_all_day {
        if changes.duration.is_some() {
            return Err(StoreError::InvalidInput(
                "`--duration` cannot be used with all-day events".to_string(),
            ));
        }
        let (cur_start_date, cur_day_count) = match current {
            EkSchedule::AllDay {
                start_date,
                day_count,
            } => (*start_date, *day_count),
            EkSchedule::Timed { start, tz, .. } => (tz.to_datetime(*start).date(), 1),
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

        Ok(EkSchedule::AllDay {
            start_date,
            day_count,
        })
    } else {
        let (cur_start, cur_duration, cur_tz, has_explicit_tz) = match current {
            EkSchedule::Timed {
                start,
                duration,
                tz,
                has_explicit_tz,
            } => (*start, *duration, tz.clone(), *has_explicit_tz),
            EkSchedule::AllDay { start_date, .. } => {
                let start = date_midnight_in_tz(*start_date, display_tz)
                    .map_err(StoreError::InvalidInput)?;
                (
                    start,
                    SignedDuration::from_hours(1),
                    display_tz.clone(),
                    true,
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

        Ok(EkSchedule::Timed {
            start: new_start,
            duration: new_duration,
            tz: cur_tz,
            has_explicit_tz,
        })
    }
}

fn apply_ek_master_schedule_delta(
    master: &EkSchedule,
    ref_start: Timestamp,
    changes: &EventChanges,
    display_tz: &TimeZone,
) -> Result<(EkSchedule, Option<(Weekday, Weekday)>), StoreError> {
    let want_all_day = changes
        .all_day
        .unwrap_or(matches!(master, EkSchedule::AllDay { .. }));

    if want_all_day != matches!(master, EkSchedule::AllDay { .. }) {
        let shifted = apply_ek_schedule_changes(master, changes, display_tz)?;
        return Ok((shifted, None));
    }

    match master {
        EkSchedule::Timed {
            start,
            duration,
            tz,
            has_explicit_tz,
        } => {
            let ref_dt = tz.to_datetime(ref_start);
            let master_dt = tz.to_datetime(*start);
            let old_wd = ref_dt.weekday();

            let (new_start, new_wd) = if let Some(new_ref_start) = changes.start {
                let new_ref_dt = tz.to_datetime(new_ref_start);
                let delta = ref_dt
                    .until(new_ref_dt)
                    .map_err(|e| StoreError::InvalidInput(format!("invalid time shift: {e}")))?;
                let shifted_dt = master_dt.checked_add(delta).map_err(|e| {
                    StoreError::InvalidInput(format!("shifted start out of range: {e}"))
                })?;
                let shifted_ts = tz.to_timestamp(shifted_dt).map_err(|e| {
                    StoreError::InvalidInput(format!("cannot resolve shifted start: {e}"))
                })?;
                (shifted_ts, new_ref_dt.weekday())
            } else {
                (*start, old_wd)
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
                EkSchedule::Timed {
                    start: new_start,
                    duration: new_duration,
                    tz: tz.clone(),
                    has_explicit_tz: *has_explicit_tz,
                },
                wd_shift,
            ))
        }
        EkSchedule::AllDay {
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
                EkSchedule::AllDay {
                    start_date: new_start_date,
                    day_count: new_day_count,
                },
                wd_shift,
            ))
        }
    }
}

fn write_ek_schedule(
    ev: &EKEvent,
    sched: &EkSchedule,
    display_tz: &TimeZone,
) -> Result<(), StoreError> {
    match sched {
        EkSchedule::Timed {
            start,
            duration,
            tz,
            has_explicit_tz,
        } => {
            if *duration <= SignedDuration::ZERO {
                return Err(StoreError::InvalidInput(
                    "event end must be after start".to_string(),
                ));
            }
            let end = start
                .checked_add(*duration)
                .map_err(|e| StoreError::InvalidInput(format!("event end overflow: {e}")))?;
            unsafe {
                ev.setAllDay(false);
                if *has_explicit_tz {
                    let ns_tz = tz
                        .iana_name()
                        .and_then(|name| NSTimeZone::timeZoneWithName(&NSString::from_str(name)))
                        .unwrap_or_else(NSTimeZone::localTimeZone);
                    ev.setTimeZone(Some(&ns_tz));
                }
                ev.setStartDate(Some(&timestamp_to_nsdate(*start)));
                ev.setEndDate(Some(&timestamp_to_nsdate(end)));
            }
            Ok(())
        }
        EkSchedule::AllDay {
            start_date,
            day_count,
        } => {
            if *day_count < 1 {
                return Err(StoreError::InvalidInput(
                    "all-day event must span at least one day".to_string(),
                ));
            }
            let start_ts =
                date_midnight_in_tz(*start_date, display_tz).map_err(StoreError::InvalidInput)?;
            let last_date = start_date
                .checked_add(Span::new().days(*day_count - 1))
                .map_err(|e| StoreError::InvalidInput(format!("invalid date span: {e}")))?;
            let end_ts = display_tz
                .to_timestamp(last_date.at(23, 59, 59, 0))
                .map_err(|e| {
                    StoreError::InvalidInput(format!("cannot resolve end date {last_date}: {e}"))
                })?;
            unsafe {
                ev.setAllDay(true);
                ev.setTimeZone(None);
                ev.setStartDate(Some(&timestamp_to_nsdate(start_ts)));
                ev.setEndDate(Some(&timestamp_to_nsdate(end_ts)));
            }
            Ok(())
        }
    }
}

fn apply_ek_field_changes(
    ev: &EKEvent,
    target_cal: Option<&EKCalendar>,
    changes: &EventChanges,
) -> Result<(), StoreError> {
    if let Some(cal) = target_cal {
        unsafe { ev.setCalendar(Some(cal)) };
    }
    if let Some(title) = &changes.title {
        unsafe { ev.setTitle(Some(&NSString::from_str(title))) };
    }
    if let Some(loc_opt) = &changes.location {
        match loc_opt {
            Some(s) if !s.is_empty() => unsafe { ev.setLocation(Some(&NSString::from_str(s))) },
            _ => unsafe { ev.setLocation(None) },
        }
    }
    if let Some(notes_opt) = &changes.notes {
        match notes_opt {
            Some(s) if !s.is_empty() => unsafe { ev.setNotes(Some(&NSString::from_str(s))) },
            _ => unsafe { ev.setNotes(None) },
        }
    }
    if let Some(url_opt) = &changes.url {
        match url_opt {
            Some(s) if !s.is_empty() => {
                let ns_url = NSURL::URLWithString(&NSString::from_str(s))
                    .ok_or_else(|| StoreError::InvalidInput(format!("invalid URL `{s}`")))?;
                unsafe { ev.setURL(Some(&ns_url)) };
            }
            _ => unsafe { ev.setURL(None) },
        }
    }
    if let Some(mins_list) = &changes.alarms {
        if mins_list.is_empty() {
            unsafe { ev.setAlarms(None) };
        } else {
            let ek_alarms: Vec<Retained<EKAlarm>> = mins_list
                .iter()
                .map(|&m| unsafe { EKAlarm::alarmWithRelativeOffset(-(m as f64) * 60.0) })
                .collect();
            let arr = NSArray::from_retained_slice(&ek_alarms);
            unsafe { ev.setAlarms(Some(&arr)) };
        }
    }
    Ok(())
}

fn set_ek_recurrence(
    ev: &EKEvent,
    rule: Option<&RRule>,
    display_tz: &TimeZone,
) -> Result<(), StoreError> {
    unsafe { ev.setRecurrenceRules(None) };
    if let Some(r) = rule {
        let ek_rule = rrule_to_ek_rule(r, display_tz)?;
        unsafe { ev.addRecurrenceRule(&ek_rule) };
    }
    Ok(())
}

fn read_ek_rrule(ev: &EKEvent, display_tz: &TimeZone) -> Option<RRule> {
    let all_day = unsafe { ev.isAllDay() };
    let rules = unsafe { ev.recurrenceRules() }?;
    let first = rules.to_vec().into_iter().next()?;
    let raw = ek_rule_to_rrule_string(&first, all_day, display_tz)?;
    RRule::parse(&raw).ok()
}

fn shift_single_byday(rule: &mut RRule, shift: Option<(Weekday, Weekday)>) {
    if let Some((old_wd, new_wd)) = shift
        && rule.by_day.as_deref() == Some(&[old_wd])
    {
        rule.by_day = Some(vec![new_wd]);
    }
}

fn count_rule_occurrences_before(
    rule: &RRule,
    master_sched: &EkSchedule,
    target_ts: Timestamp,
    display_tz: &TimeZone,
) -> usize {
    match master_sched {
        EkSchedule::Timed { start, tz, .. } => {
            let dtstart = tz.to_datetime(*start);
            rule.count_timed_before(dtstart, tz, target_ts)
        }
        EkSchedule::AllDay { start_date, .. } => {
            rule.count_all_day_before(*start_date, display_tz, target_ts)
        }
    }
}

fn resolve_writable_calendar(
    store: &EKEventStore,
    cal_id: &str,
) -> Result<Retained<EKCalendar>, StoreError> {
    let ns_cal_id = NSString::from_str(cal_id);
    let cal = unsafe { store.calendarWithIdentifier(&ns_cal_id) }
        .ok_or_else(|| StoreError::NotFound(format!("calendar not found: {cal_id}")))?;
    if !unsafe { cal.allowsContentModifications() } {
        let cal_title = unsafe { cal.title() }.to_string();
        return Err(StoreError::InvalidInput(format!(
            "calendar `{cal_title}` is read-only"
        )));
    }
    Ok(cal)
}

fn ensure_event_calendar_writable(ev: &EKEvent) -> Result<(), StoreError> {
    if let Some(cal) = unsafe { ev.calendar() }
        && !unsafe { cal.allowsContentModifications() }
    {
        let title = unsafe { cal.title() }.to_string();
        return Err(StoreError::InvalidInput(format!(
            "calendar `{title}` is read-only"
        )));
    }
    Ok(())
}

fn resolve_target_ek_occurrence(
    store: &EKEventStore,
    series_id: &str,
    master: &EKEvent,
    occurrence_start: Option<Timestamp>,
    display_tz: &TimeZone,
) -> Result<Retained<EKEvent>, StoreError> {
    match occurrence_start {
        Some(ts) => find_ek_occurrence(store, series_id, ts, display_tz)?
            .ok_or_else(|| StoreError::NotFound(format!("event not found: {series_id}@{ts}"))),
        None => {
            let ambiguous = || {
                StoreError::InvalidInput(format!(
                    "ambiguous bare series id `{series_id}`: first occurrence was deleted or detached; specify an occurrence id"
                ))
            };
            if unsafe { master.isDetached() } {
                return Err(ambiguous());
            }
            let all_day = unsafe { master.isAllDay() };
            let Some(first_ts) = ek_event_occurrence_start(master, all_day, display_tz)? else {
                return Err(StoreError::NotFound(format!(
                    "event not found: {series_id}"
                )));
            };
            let Some(found) = find_ek_occurrence(store, series_id, first_ts, display_tz)? else {
                return Err(ambiguous());
            };
            if unsafe { found.isDetached() } {
                return Err(ambiguous());
            }
            Ok(found)
        }
    }
}

impl CalendarStore for EventKitStore {
    fn calendar_access(&self) -> &'static str {
        match Self::auth_status() {
            EKAuthorizationStatus::FullAccess => "granted",
            EKAuthorizationStatus::Denied => "denied",
            EKAuthorizationStatus::NotDetermined => "not_determined",
            EKAuthorizationStatus::Restricted => "restricted",
            EKAuthorizationStatus::WriteOnly => "write_only",
            _ => "unknown",
        }
    }

    fn calendars(&self) -> Result<Vec<Calendar>, ErrorBody> {
        if Self::auth_status() != EKAuthorizationStatus::FullAccess {
            return Err(ErrorBody::new("permission_denied", PERMISSION_DENIED_MSG));
        }

        let calendars = autoreleasepool(|_| {
            let store = unsafe { EKEventStore::new() };
            let default_id = unsafe { store.defaultCalendarForNewEvents() }
                .map(|c| unsafe { c.calendarIdentifier() }.to_string());
            let ek_calendars = unsafe { store.calendarsForEntityType(EKEntityType::Event) };

            ek_calendars
                .to_vec()
                .into_iter()
                .map(|cal| map_calendar(&cal, default_id.as_deref()))
                .collect()
        });

        Ok(calendars)
    }

    fn occurrences_in_range(
        &self,
        from: Timestamp,
        to: Timestamp,
        calendar_ids: Option<&[String]>,
        display_tz: &TimeZone,
    ) -> Result<Vec<EventOccurrence>, StoreError> {
        Self::check_permission()?;

        autoreleasepool(|_| {
            let store = unsafe { EKEventStore::new() };
            let ek_calendars: Option<Retained<NSArray<EKCalendar>>> = match calendar_ids {
                None => None,
                Some(ids) => {
                    if ids.is_empty() {
                        return Ok(Vec::new());
                    }
                    let mut resolved = Vec::with_capacity(ids.len());
                    for id in ids {
                        let ns_id = NSString::from_str(id);
                        if let Some(cal) = unsafe { store.calendarWithIdentifier(&ns_id) } {
                            resolved.push(cal);
                        }
                    }
                    if resolved.is_empty() {
                        return Ok(Vec::new());
                    }
                    Some(NSArray::from_retained_slice(&resolved))
                }
            };

            let raw_events = query_ek_events_windowed(&store, from, to, ek_calendars.as_deref());
            let mut seen = HashSet::new();
            let mut out = Vec::with_capacity(raw_events.len());

            for ev in raw_events {
                let occ = ek_event_to_occurrence(&store, &ev, display_tz)?;
                if occ.start < to && occ.end > from && seen.insert(occ.encoded_id()) {
                    out.push(occ);
                }
            }

            Ok(out)
        })
    }

    fn get_event(
        &self,
        series_id: &str,
        occurrence_start: Option<Timestamp>,
        display_tz: &TimeZone,
    ) -> Result<Option<EventOccurrence>, StoreError> {
        Self::check_permission()?;

        autoreleasepool(|_| {
            let store = unsafe { EKEventStore::new() };
            let ns_id = NSString::from_str(series_id);
            let Some(master) = (unsafe { store.eventWithIdentifier(&ns_id) }) else {
                return Ok(None);
            };

            let is_recurring =
                unsafe { master.hasRecurrenceRules() } || unsafe { master.isDetached() };

            match occurrence_start {
                Some(target) => {
                    if !is_recurring {
                        return Ok(None);
                    }
                    match find_ek_occurrence(&store, series_id, target, display_tz)? {
                        Some(ev) => Ok(Some(ek_event_to_occurrence(&store, &ev, display_tz)?)),
                        None => Ok(None),
                    }
                }
                None => {
                    if !is_recurring {
                        return Ok(Some(ek_event_to_occurrence(&store, &master, display_tz)?));
                    }

                    // Match seam 1: return the first remaining occurrence, searching
                    // across all calendars so detached/moved occurrences are found.
                    if let Some(first) =
                        find_first_remaining_ek_occurrence(&store, series_id, &master, display_tz)?
                    {
                        return Ok(Some(ek_event_to_occurrence(&store, &first, display_tz)?));
                    }

                    Ok(None)
                }
            }
        })
    }

    fn create_event(
        &self,
        event: NewEvent,
        display_tz: &TimeZone,
    ) -> Result<EventOccurrence, StoreError> {
        Self::check_permission()?;

        autoreleasepool(|_| {
            let store = unsafe { EKEventStore::new() };
            let ns_cal_id = NSString::from_str(&event.calendar_id);
            let cal = unsafe { store.calendarWithIdentifier(&ns_cal_id) }.ok_or_else(|| {
                StoreError::NotFound(format!("calendar not found: {}", event.calendar_id))
            })?;
            if !unsafe { cal.allowsContentModifications() } {
                let cal_title = unsafe { cal.title() }.to_string();
                return Err(StoreError::InvalidInput(format!(
                    "calendar `{cal_title}` is read-only"
                )));
            }

            let ek_ev = unsafe { EKEvent::eventWithEventStore(&store) };
            unsafe {
                ek_ev.setCalendar(Some(&cal));
                ek_ev.setTitle(Some(&NSString::from_str(&event.title)));
            }

            match event.timing {
                NewEventTiming::Timed { start, end } => {
                    if end <= start {
                        return Err(StoreError::InvalidInput(
                            "event end must be after start".to_string(),
                        ));
                    }
                    let ns_tz = display_tz
                        .iana_name()
                        .and_then(|name| NSTimeZone::timeZoneWithName(&NSString::from_str(name)))
                        .unwrap_or_else(NSTimeZone::localTimeZone);
                    unsafe {
                        ek_ev.setAllDay(false);
                        ek_ev.setTimeZone(Some(&ns_tz));
                        ek_ev.setStartDate(Some(&timestamp_to_nsdate(start)));
                        ek_ev.setEndDate(Some(&timestamp_to_nsdate(end)));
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
                    let start_ts = date_midnight_in_tz(start_date, display_tz)
                        .map_err(StoreError::InvalidInput)?;
                    let last_date = start_date
                        .checked_add(Span::new().days(day_count - 1))
                        .map_err(|e| StoreError::InvalidInput(format!("invalid date span: {e}")))?;
                    let end_ts = display_tz
                        .to_timestamp(last_date.at(23, 59, 59, 0))
                        .map_err(|e| {
                            StoreError::InvalidInput(format!(
                                "cannot resolve end date {last_date}: {e}"
                            ))
                        })?;
                    unsafe {
                        ek_ev.setAllDay(true);
                        ek_ev.setTimeZone(None);
                        ek_ev.setStartDate(Some(&timestamp_to_nsdate(start_ts)));
                        ek_ev.setEndDate(Some(&timestamp_to_nsdate(end_ts)));
                    }
                }
            }

            if let Some(loc) = &event.location
                && !loc.is_empty()
            {
                unsafe { ek_ev.setLocation(Some(&NSString::from_str(loc))) };
            }
            if let Some(notes) = &event.notes
                && !notes.is_empty()
            {
                unsafe { ek_ev.setNotes(Some(&NSString::from_str(notes))) };
            }
            if let Some(url_str) = &event.url
                && !url_str.is_empty()
            {
                let ns_url = NSURL::URLWithString(&NSString::from_str(url_str))
                    .ok_or_else(|| StoreError::InvalidInput(format!("invalid URL `{url_str}`")))?;
                unsafe { ek_ev.setURL(Some(&ns_url)) };
            }

            for &mins in &event.alarms {
                let alarm = unsafe { EKAlarm::alarmWithRelativeOffset(-(mins as f64) * 60.0) };
                unsafe { ek_ev.addAlarm(&alarm) };
            }

            if let Some(raw_rrule) = &event.recurrence {
                let parsed = RRule::parse(raw_rrule).map_err(StoreError::InvalidInput)?;
                let ek_rule = rrule_to_ek_rule(&parsed, display_tz)?;
                unsafe { ek_ev.addRecurrenceRule(&ek_rule) };
            }

            unsafe { store.saveEvent_span_commit_error(&ek_ev, EKSpan::ThisEvent, true) }
                .map_err(|e| ns_error_to_store_error("failed to save event", &e))?;

            ek_event_to_occurrence(&store, &ek_ev, display_tz)
        })
    }

    fn update_event(
        &self,
        series_id: &str,
        occurrence_start: Option<Timestamp>,
        changes: EventChanges,
        span: WriteSpan,
        display_tz: &TimeZone,
    ) -> Result<EventOccurrence, StoreError> {
        Self::check_permission()?;

        // Returns `(series_id_to_read, preferred_occ_start, fallback_to_first)`.
        let (read_series_id, read_occ_start, allow_fallback): (String, Option<Timestamp>, bool) =
            autoreleasepool(|_| {
                let store = unsafe { EKEventStore::new() };
                let target_cal = match &changes.calendar_id {
                    Some(cal_id) => Some(resolve_writable_calendar(&store, cal_id)?),
                    None => None,
                };

                let ns_id = NSString::from_str(series_id);
                let Some(master) = (unsafe { store.eventWithIdentifier(&ns_id) }) else {
                    return Err(StoreError::NotFound(format!(
                        "event not found: {series_id}"
                    )));
                };
                ensure_event_calendar_writable(&master)?;

                let is_recurring =
                    unsafe { master.hasRecurrenceRules() } || unsafe { master.isDetached() };

                if !is_recurring {
                    if let Some(ts) = occurrence_start {
                        return Err(StoreError::NotFound(format!(
                            "event not found: {series_id}@{ts}"
                        )));
                    }
                    let cur_sched = read_ek_schedule(&master, display_tz)?;
                    let new_sched = apply_ek_schedule_changes(&cur_sched, &changes, display_tz)?;
                    let new_rule = match &changes.recurrence {
                        Some(Some(raw)) => {
                            Some(Some(RRule::parse(raw).map_err(StoreError::InvalidInput)?))
                        }
                        Some(None) => Some(None),
                        None => None,
                    };

                    write_ek_schedule(&master, &new_sched, display_tz)?;
                    apply_ek_field_changes(&master, target_cal.as_deref(), &changes)?;
                    if let Some(rule_opt) = new_rule {
                        set_ek_recurrence(&master, rule_opt.as_ref(), display_tz)?;
                    }

                    unsafe { store.saveEvent_span_commit_error(&master, EKSpan::ThisEvent, true) }
                        .map_err(|e| ns_error_to_store_error("failed to update event", &e))?;

                    let saved_id = unsafe { master.eventIdentifier() }
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| series_id.to_string());
                    return Ok((saved_id, None, true));
                }

                match span {
                    WriteSpan::This => {
                        if changes.recurrence.is_some() {
                            return Err(StoreError::InvalidInput(
                                "cannot change recurrence rule with `--span this`".to_string(),
                            ));
                        }
                        let target = resolve_target_ek_occurrence(
                            &store,
                            series_id,
                            &master,
                            occurrence_start,
                            display_tz,
                        )?;
                        ensure_event_calendar_writable(&target)?;

                        let target_all_day = unsafe { target.isAllDay() };
                        let orig_occ_start =
                            ek_event_occurrence_start(&target, target_all_day, display_tz)?;
                        let cur_sched = read_ek_schedule(&target, display_tz)?;
                        let new_sched =
                            apply_ek_schedule_changes(&cur_sched, &changes, display_tz)?;

                        write_ek_schedule(&target, &new_sched, display_tz)?;
                        apply_ek_field_changes(&target, target_cal.as_deref(), &changes)?;

                        unsafe {
                            store.saveEvent_span_commit_error(&target, EKSpan::ThisEvent, true)
                        }
                        .map_err(|e| ns_error_to_store_error("failed to update occurrence", &e))?;

                        Ok((series_id.to_string(), orig_occ_start, false))
                    }
                    WriteSpan::Future => {
                        if matches!(changes.recurrence, Some(None)) {
                            return Err(StoreError::InvalidInput(
                                "`--no-repeat` requires `--span all`".to_string(),
                            ));
                        }
                        let target = resolve_target_ek_occurrence(
                            &store,
                            series_id,
                            &master,
                            occurrence_start,
                            display_tz,
                        )?;
                        ensure_event_calendar_writable(&target)?;

                        let target_all_day = unsafe { target.isAllDay() };
                        let target_occ_start =
                            ek_event_occurrence_start(&target, target_all_day, display_tz)?
                                .ok_or_else(|| {
                                    StoreError::Calendar(
                                        "recurring occurrence missing occurrenceDate".to_string(),
                                    )
                                })?;

                        let master_sched = read_ek_schedule(&master, display_tz)?;
                        let target_sched = read_ek_schedule(&target, display_tz)?;
                        let old_wd = target_sched.weekday(display_tz);
                        let new_sched =
                            apply_ek_schedule_changes(&target_sched, &changes, display_tz)?;
                        let new_wd = new_sched.weekday(display_tz);
                        let wd_shift = (new_wd != old_wd).then_some((old_wd, new_wd));

                        let orig_rule = read_ek_rrule(&master, display_tz);
                        let tail_rule = match &changes.recurrence {
                            Some(Some(raw)) => {
                                Some(RRule::parse(raw).map_err(StoreError::InvalidInput)?)
                            }
                            None => match &orig_rule {
                                Some(rule) => {
                                    let mut r = if let Some(total) = rule.count {
                                        let before_count = count_rule_occurrences_before(
                                            rule,
                                            &master_sched,
                                            target_occ_start,
                                            display_tz,
                                        );
                                        let rem = total.saturating_sub(before_count);
                                        if rem == 0 {
                                            return Err(StoreError::InvalidInput(
                                                "no remaining occurrences for future span"
                                                    .to_string(),
                                            ));
                                        }
                                        rule.with_count(rem)
                                    } else {
                                        rule.clone()
                                    };
                                    shift_single_byday(&mut r, wd_shift);
                                    Some(r)
                                }
                                None => None,
                            },
                            Some(None) => unreachable!("handled above"),
                        };

                        write_ek_schedule(&target, &new_sched, display_tz)?;
                        apply_ek_field_changes(&target, target_cal.as_deref(), &changes)?;
                        if let Some(ref rule) = tail_rule {
                            set_ek_recurrence(&target, Some(rule), display_tz)?;
                        }

                        unsafe {
                            store.saveEvent_span_commit_error(&target, EKSpan::FutureEvents, true)
                        }
                        .map_err(|e| {
                            ns_error_to_store_error("failed to update future occurrences", &e)
                        })?;

                        let new_series_id = unsafe { target.eventIdentifier() }
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| series_id.to_string());

                        // Verify the split tail carries the expected recurrence rule (e.g.
                        // remaining COUNT); if EventKit rewrote it during the split, fix it up.
                        if let Some(ref expected_rule) = tail_rule {
                            let expected_str = expected_rule.to_rrule_string();
                            let fresh = unsafe { EKEventStore::new() };
                            let ns_new_id = NSString::from_str(&new_series_id);
                            if let Some(new_master) =
                                unsafe { fresh.eventWithIdentifier(&ns_new_id) }
                            {
                                let actual_str = read_ek_rrule(&new_master, display_tz)
                                    .map(|r| r.to_rrule_string());
                                if actual_str.as_deref() != Some(expected_str.as_str()) {
                                    set_ek_recurrence(
                                        &new_master,
                                        Some(expected_rule),
                                        display_tz,
                                    )?;
                                    unsafe {
                                        fresh.saveEvent_span_commit_error(
                                            &new_master,
                                            EKSpan::FutureEvents,
                                            true,
                                        )
                                    }
                                    .map_err(|e| {
                                        ns_error_to_store_error(
                                            "failed to normalize split series recurrence",
                                            &e,
                                        )
                                    })?;
                                }
                            }
                        }

                        let new_first_ts = new_sched.start_timestamp(display_tz)?;
                        Ok((new_series_id, Some(new_first_ts), true))
                    }
                    WriteSpan::All => {
                        let ref_start = match occurrence_start {
                            Some(ts) => {
                                let ref_ev = find_ek_occurrence(&store, series_id, ts, display_tz)?
                                    .ok_or_else(|| {
                                        StoreError::NotFound(format!(
                                            "event not found: {series_id}@{ts}"
                                        ))
                                    })?;
                                read_ek_schedule(&ref_ev, display_tz)?
                                    .start_timestamp(display_tz)?
                            }
                            None => read_ek_schedule(&master, display_tz)?
                                .start_timestamp(display_tz)?,
                        };

                        let master_sched = read_ek_schedule(&master, display_tz)?;
                        let (new_master_sched, wd_shift) = apply_ek_master_schedule_delta(
                            &master_sched,
                            ref_start,
                            &changes,
                            display_tz,
                        )?;

                        let new_rule_change: Option<Option<RRule>> = match &changes.recurrence {
                            Some(None) => Some(None),
                            Some(Some(raw)) => {
                                Some(Some(RRule::parse(raw).map_err(StoreError::InvalidInput)?))
                            }
                            None => {
                                if wd_shift.is_some() {
                                    read_ek_rrule(&master, display_tz).map(|mut r| {
                                        shift_single_byday(&mut r, wd_shift);
                                        Some(r)
                                    })
                                } else {
                                    None
                                }
                            }
                        };

                        write_ek_schedule(&master, &new_master_sched, display_tz)?;
                        apply_ek_field_changes(&master, target_cal.as_deref(), &changes)?;
                        if let Some(rule_opt) = new_rule_change {
                            set_ek_recurrence(&master, rule_opt.as_ref(), display_tz)?;
                        }

                        unsafe {
                            store.saveEvent_span_commit_error(&master, EKSpan::FutureEvents, true)
                        }
                        .map_err(|e| {
                            ns_error_to_store_error("failed to update event series", &e)
                        })?;

                        let saved_id = unsafe { master.eventIdentifier() }
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| series_id.to_string());

                        if matches!(changes.recurrence, Some(None)) {
                            Ok((saved_id, None, true))
                        } else if occurrence_start.is_some() {
                            let target_return = changes
                                .start
                                .or_else(|| {
                                    changes
                                        .start_date
                                        .and_then(|d| date_midnight_in_tz(d, display_tz).ok())
                                })
                                .or(occurrence_start);
                            Ok((saved_id, target_return, true))
                        } else {
                            Ok((saved_id, None, true))
                        }
                    }
                }
            })?;

        if let Some(occ) = self.get_event(&read_series_id, read_occ_start, display_tz)? {
            return Ok(occ);
        }
        if allow_fallback
            && read_occ_start.is_some()
            && let Some(occ) = self.get_event(&read_series_id, None, display_tz)?
        {
            return Ok(occ);
        }
        Err(StoreError::Calendar(format!(
            "updated event `{read_series_id}` could not be read back from EventKit"
        )))
    }

    fn delete_event(
        &self,
        series_id: &str,
        occurrence_start: Option<Timestamp>,
        span: WriteSpan,
        display_tz: &TimeZone,
    ) -> Result<(), StoreError> {
        Self::check_permission()?;

        autoreleasepool(|_| {
            let store = unsafe { EKEventStore::new() };
            let ns_id = NSString::from_str(series_id);
            let Some(master) = (unsafe { store.eventWithIdentifier(&ns_id) }) else {
                return Err(StoreError::NotFound(format!(
                    "event not found: {series_id}"
                )));
            };
            ensure_event_calendar_writable(&master)?;

            let is_recurring =
                unsafe { master.hasRecurrenceRules() } || unsafe { master.isDetached() };

            if !is_recurring {
                if let Some(ts) = occurrence_start {
                    return Err(StoreError::NotFound(format!(
                        "event not found: {series_id}@{ts}"
                    )));
                }
                unsafe { store.removeEvent_span_commit_error(&master, EKSpan::ThisEvent, true) }
                    .map_err(|e| ns_error_to_store_error("failed to delete event", &e))?;
                return Ok(());
            }

            match span {
                WriteSpan::This => {
                    let target = resolve_target_ek_occurrence(
                        &store,
                        series_id,
                        &master,
                        occurrence_start,
                        display_tz,
                    )?;
                    ensure_event_calendar_writable(&target)?;
                    unsafe {
                        store.removeEvent_span_commit_error(&target, EKSpan::ThisEvent, true)
                    }
                    .map_err(|e| ns_error_to_store_error("failed to delete occurrence", &e))?;
                    Ok(())
                }
                WriteSpan::Future => {
                    let target = resolve_target_ek_occurrence(
                        &store,
                        series_id,
                        &master,
                        occurrence_start,
                        display_tz,
                    )?;
                    ensure_event_calendar_writable(&target)?;
                    unsafe {
                        store.removeEvent_span_commit_error(&target, EKSpan::FutureEvents, true)
                    }
                    .map_err(|e| {
                        ns_error_to_store_error("failed to delete future occurrences", &e)
                    })?;
                    Ok(())
                }
                WriteSpan::All => {
                    if let Some(ts) = occurrence_start
                        && find_ek_occurrence(&store, series_id, ts, display_tz)?.is_none()
                    {
                        return Err(StoreError::NotFound(format!(
                            "event not found: {series_id}@{ts}"
                        )));
                    }
                    unsafe {
                        store.removeEvent_span_commit_error(&master, EKSpan::FutureEvents, true)
                    }
                    .map_err(|e| ns_error_to_store_error("failed to delete event series", &e))?;
                    Ok(())
                }
            }
        })
    }

    fn create_calendar(&self, title: &str) -> Result<Calendar, StoreError> {
        Self::check_permission()?;
        let Some(suffix) = title.strip_prefix(TEST_CALENDAR_PREFIX) else {
            return Err(StoreError::InvalidInput(format!(
                "test calendar title must start with `{TEST_CALENDAR_PREFIX}`"
            )));
        };
        if suffix.is_empty() {
            return Err(StoreError::InvalidInput(format!(
                "test calendar title must include a suffix after `{TEST_CALENDAR_PREFIX}`"
            )));
        }

        autoreleasepool(|_| {
            let store = unsafe { EKEventStore::new() };
            let source = unsafe { store.defaultCalendarForNewEvents() }
                .and_then(|c| unsafe { c.source() })
                .or_else(|| {
                    unsafe { store.sources() }.to_vec().into_iter().find(|s| {
                        matches!(
                            unsafe { s.sourceType() },
                            EKSourceType::CalDAV | EKSourceType::Local | EKSourceType::MobileMe
                        )
                    })
                })
                .ok_or_else(|| {
                    StoreError::Calendar(
                        "no writable calendar source available for test calendar".to_string(),
                    )
                })?;

            let cal = unsafe {
                EKCalendar::calendarForEntityType_eventStore(EKEntityType::Event, &store)
            };
            unsafe {
                cal.setTitle(&NSString::from_str(title));
                cal.setSource(Some(&source));
            }
            unsafe { store.saveCalendar_commit_error(&cal, true) }
                .map_err(|e| ns_error_to_store_error("failed to create test calendar", &e))?;

            Ok(map_calendar(&cal, None))
        })
    }

    fn delete_calendar(&self, id: &str) -> Result<(), StoreError> {
        Self::check_permission()?;

        autoreleasepool(|_| {
            let store = unsafe { EKEventStore::new() };
            let ns_id = NSString::from_str(id);
            let Some(cal) = (unsafe { store.calendarWithIdentifier(&ns_id) }) else {
                return Err(StoreError::NotFound(format!("calendar not found: {id}")));
            };

            let title = unsafe { cal.title() }.to_string();
            if !title.starts_with(TEST_CALENDAR_PREFIX) {
                return Err(StoreError::InvalidInput(format!(
                    "refusing to delete non-test calendar `{title}`"
                )));
            }

            unsafe { store.removeCalendar_commit_error(&cal, true) }
                .map_err(|e| ns_error_to_store_error("failed to delete test calendar", &e))?;

            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use objc2_event_kit::EKErrorDomain;

    use super::*;
    use crate::core::{self, SocketKind};
    use crate::protocol::exit_code;

    #[test]
    fn ns_error_maps_to_calendar_error_with_localized_description() {
        autoreleasepool(|_| {
            let domain = unsafe { EKErrorDomain }.expect("EKErrorDomain static");
            let err = unsafe { NSError::errorWithDomain_code_userInfo(domain, 1, None) };
            let desc = err.localizedDescription().to_string();
            assert!(!desc.is_empty(), "expected non-empty localizedDescription");

            let mapped = ns_error_to_store_error("failed to save event", &err);
            match mapped {
                StoreError::Calendar(msg) => {
                    assert!(
                        msg.contains("failed to save event"),
                        "missing context in message: {msg:?}"
                    );
                    assert!(
                        msg.contains(&desc),
                        "missing localizedDescription {desc:?} in {msg:?}"
                    );
                }
                other => panic!("expected StoreError::Calendar, got {other:?}"),
            }
        });
    }

    #[test]
    fn strip_detached_rid_removes_numeric_rid_suffix_only() {
        assert_eq!(strip_detached_rid("CAL:EVT/RID=916300800"), "CAL:EVT");
        assert_eq!(strip_detached_rid("CAL:EVT/RID=-42"), "CAL:EVT");
        assert_eq!(strip_detached_rid("CAL:EVT"), "CAL:EVT");
        assert_eq!(strip_detached_rid("CAL:EVT/RID=abc"), "CAL:EVT/RID=abc");
        assert_eq!(strip_detached_rid("/RID=123"), "/RID=123");
    }

    #[test]
    fn rgb_to_hex_formats_uppercase_and_clamps() {
        assert_eq!(rgb_to_hex(0.0, 0.47843137, 1.0), "#007AFF");
        assert_eq!(rgb_to_hex(-0.2, 0.5, 1.5), "#0080FF");
        assert_eq!(rgb_to_hex(0.0, 0.0, 0.0), "#000000");
        assert_eq!(rgb_to_hex(1.0, 1.0, 1.0), "#FFFFFF");
    }

    #[test]
    fn extract_mailto_strips_scheme_case_insensitively() {
        assert_eq!(
            extract_mailto("mailto:alice@example.com"),
            Some("alice@example.com".to_string())
        );
        assert_eq!(
            extract_mailto("MAILTO:bob@example.com"),
            Some("bob@example.com".to_string())
        );
        assert_eq!(extract_mailto("mailto:"), None);
        assert_eq!(extract_mailto("https://example.com"), None);
    }

    #[test]
    fn normalize_all_day_bounds_handles_same_day_2359_and_next_midnight() {
        let rome = TimeZone::get("Europe/Rome").unwrap();
        let start = rome
            .to_timestamp(jiff::civil::DateTime::constant(2030, 1, 10, 0, 0, 0, 0))
            .unwrap();
        let expected_end = rome
            .to_timestamp(jiff::civil::DateTime::constant(2030, 1, 11, 0, 0, 0, 0))
            .unwrap();

        let end_2359 = rome
            .to_timestamp(jiff::civil::DateTime::constant(2030, 1, 10, 23, 59, 59, 0))
            .unwrap();
        assert_eq!(
            normalize_all_day_bounds(start, end_2359, &rome).unwrap(),
            (start, expected_end)
        );

        assert_eq!(
            normalize_all_day_bounds(start, start, &rome).unwrap(),
            (start, expected_end)
        );
        assert_eq!(
            normalize_all_day_bounds(start, expected_end, &rome).unwrap(),
            (start, expected_end)
        );

        let end_3day = rome
            .to_timestamp(jiff::civil::DateTime::constant(2030, 1, 12, 23, 59, 59, 0))
            .unwrap();
        let expected_3day_end = rome
            .to_timestamp(jiff::civil::DateTime::constant(2030, 1, 13, 0, 0, 0, 0))
            .unwrap();
        assert_eq!(
            normalize_all_day_bounds(start, end_3day, &rome).unwrap(),
            (start, expected_3day_end)
        );
    }

    #[test]
    fn ungranted_eventkit_ops_return_permission_denied() {
        let store = EventKitStore::new();
        if store.calendar_access() == "granted" {
            return;
        }

        let (op, resp) = core::handle(
            br#"{"v":1,"id":"p1","op":"events","params":{"from":"2030-01-01T00:00:00Z","to":"2030-01-02T00:00:00Z"}}"#,
            &store,
            SocketKind::Read,
        );
        assert_eq!(op, "events");
        assert!(!resp.ok);
        let err = resp.error.expect("error body");
        assert_eq!(err.code, "permission_denied");
        assert_eq!(exit_code(&err.code), 11);

        let (op, resp) = core::handle(
            br#"{"v":1,"id":"p2","op":"get","params":{"id":"evt-1"}}"#,
            &store,
            SocketKind::Read,
        );
        assert_eq!(op, "get");
        assert!(!resp.ok);
        let err = resp.error.expect("error body");
        assert_eq!(err.code, "permission_denied");
        assert_eq!(exit_code(&err.code), 11);
    }

    #[test]
    fn ek_rule_to_rrule_string_preserves_full_rrule_components() {
        autoreleasepool(|_| {
            let rome = TimeZone::get("Europe/Rome").unwrap();

            // Monthly on the first Monday: BYDAY=1MO
            let first_mon =
                unsafe { EKRecurrenceDayOfWeek::dayOfWeek_weekNumber(EKWeekday::Monday, 1) };
            let days = NSArray::from_retained_slice(&[first_mon]);
            let rule_1mo = unsafe {
                EKRecurrenceRule::initRecurrenceWithFrequency_interval_daysOfTheWeek_daysOfTheMonth_monthsOfTheYear_weeksOfTheYear_daysOfTheYear_setPositions_end(
                    EKRecurrenceRule::alloc(),
                    EKRecurrenceFrequency::Monthly,
                    1,
                    Some(&days),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
            };
            assert_eq!(
                ek_rule_to_rrule_string(&rule_1mo, false, &rome).as_deref(),
                Some("FREQ=MONTHLY;BYDAY=1MO")
            );

            // Yearly on 3rd Thursday of November: BYDAY=3TH;BYMONTH=11
            let third_thu =
                unsafe { EKRecurrenceDayOfWeek::dayOfWeek_weekNumber(EKWeekday::Thursday, 3) };
            let days_thu = NSArray::from_retained_slice(&[third_thu]);
            let nov = NSArray::from_retained_slice(&[NSNumber::numberWithInteger(11)]);
            let rule_thanksgiving = unsafe {
                EKRecurrenceRule::initRecurrenceWithFrequency_interval_daysOfTheWeek_daysOfTheMonth_monthsOfTheYear_weeksOfTheYear_daysOfTheYear_setPositions_end(
                    EKRecurrenceRule::alloc(),
                    EKRecurrenceFrequency::Yearly,
                    1,
                    Some(&days_thu),
                    None,
                    Some(&nov),
                    None,
                    None,
                    None,
                    None,
                )
            };
            assert_eq!(
                ek_rule_to_rrule_string(&rule_thanksgiving, false, &rome).as_deref(),
                Some("FREQ=YEARLY;BYDAY=3TH;BYMONTH=11")
            );

            // Monthly on last weekday using BYSETPOS=-1
            let weekdays = NSArray::from_retained_slice(&[
                unsafe { EKRecurrenceDayOfWeek::dayOfWeek(EKWeekday::Monday) },
                unsafe { EKRecurrenceDayOfWeek::dayOfWeek(EKWeekday::Tuesday) },
                unsafe { EKRecurrenceDayOfWeek::dayOfWeek(EKWeekday::Wednesday) },
                unsafe { EKRecurrenceDayOfWeek::dayOfWeek(EKWeekday::Thursday) },
                unsafe { EKRecurrenceDayOfWeek::dayOfWeek(EKWeekday::Friday) },
            ]);
            let last_pos = NSArray::from_retained_slice(&[NSNumber::numberWithInteger(-1)]);
            let rule_setpos = unsafe {
                EKRecurrenceRule::initRecurrenceWithFrequency_interval_daysOfTheWeek_daysOfTheMonth_monthsOfTheYear_weeksOfTheYear_daysOfTheYear_setPositions_end(
                    EKRecurrenceRule::alloc(),
                    EKRecurrenceFrequency::Monthly,
                    1,
                    Some(&weekdays),
                    None,
                    None,
                    None,
                    None,
                    Some(&last_pos),
                    None,
                )
            };
            assert_eq!(
                ek_rule_to_rrule_string(&rule_setpos, false, &rome).as_deref(),
                Some("FREQ=MONTHLY;BYDAY=MO,TU,WE,TH,FR;BYSETPOS=-1")
            );

            // Yearly with BYWEEKNO and BYYEARDAY
            let weeks = NSArray::from_retained_slice(&[
                NSNumber::numberWithInteger(1),
                NSNumber::numberWithInteger(-1),
            ]);
            let rule_weekno = unsafe {
                EKRecurrenceRule::initRecurrenceWithFrequency_interval_daysOfTheWeek_daysOfTheMonth_monthsOfTheYear_weeksOfTheYear_daysOfTheYear_setPositions_end(
                    EKRecurrenceRule::alloc(),
                    EKRecurrenceFrequency::Yearly,
                    1,
                    None,
                    None,
                    None,
                    Some(&weeks),
                    None,
                    None,
                    None,
                )
            };
            assert_eq!(
                ek_rule_to_rrule_string(&rule_weekno, false, &rome).as_deref(),
                Some("FREQ=YEARLY;BYWEEKNO=1,-1")
            );

            let ydays = NSArray::from_retained_slice(&[
                NSNumber::numberWithInteger(1),
                NSNumber::numberWithInteger(-1),
            ]);
            let rule_yearday = unsafe {
                EKRecurrenceRule::initRecurrenceWithFrequency_interval_daysOfTheWeek_daysOfTheMonth_monthsOfTheYear_weeksOfTheYear_daysOfTheYear_setPositions_end(
                    EKRecurrenceRule::alloc(),
                    EKRecurrenceFrequency::Yearly,
                    1,
                    None,
                    None,
                    None,
                    None,
                    Some(&ydays),
                    None,
                    None,
                )
            };
            assert_eq!(
                ek_rule_to_rrule_string(&rule_yearday, false, &rome).as_deref(),
                Some("FREQ=YEARLY;BYYEARDAY=1,-1")
            );
        });
    }
}
